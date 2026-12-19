use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::source::ComparisonTarget;

/// Safety cap on individual non-recursive directory watches registered for a single Git
/// repository so huge trees cannot exhaust OS `inotify` descriptors silently (`FR-19`).
const MAX_WATCHED_DIRS: usize = 16_384;

/// Outcome of starting a live-reload filesystem watcher (`FR-19`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchStatus {
    Active,
    /// OS watch limit exceeded or unsupported path; manual refresh stays operational.
    Degraded(String),
}

/// Debounced change notification emitted to the UI coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchSignal {
    ReloadNeeded,
}

enum WatcherMsg {
    Event(notify::Result<Event>),
    Stop,
}

/// Background debounced filesystem and Git-ref watcher (`FR-19`).
pub struct DiffWatcher {
    stop_tx: Option<mpsc::Sender<WatcherMsg>>,
    pub status: WatchStatus,
}

impl Drop for DiffWatcher {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(WatcherMsg::Stop);
        }
    }
}

impl DiffWatcher {
    /// Starts watching relevant paths for `target`, coalescing burst writes over `debounce`.
    pub fn start(
        target: &ComparisonTarget,
        debounce: Duration,
    ) -> (Self, Receiver<WatchSignal>) {
        let (signal_tx, signal_rx) = mpsc::channel();
        let (msg_tx, msg_rx) = mpsc::channel::<WatcherMsg>();
        let event_tx = msg_tx.clone();

        let mut watcher = match notify::recommended_watcher(move |res| {
            let _ = event_tx.send(WatcherMsg::Event(res));
        }) {
            Ok(w) => w,
            Err(e) => {
                return (
                    Self {
                        stop_tx: None,
                        status: WatchStatus::Degraded(format!("File watching unavailable: {e}")),
                    },
                    signal_rx,
                );
            }
        };

        let mut status = WatchStatus::Active;
        let mut git_sync: Option<GitWorktreeSync> = None;

        match target {
            ComparisonTarget::GitPending { repo_root, .. } => {
                for (path, mode) in collect_git_metadata_watches(repo_root) {
                    if let Err(e) = watcher.watch(&path, mode) {
                        status = WatchStatus::Degraded(format!(
                            "Live reload partially disabled ({}): {e}",
                            path.display()
                        ));
                        if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
                            break;
                        }
                    }
                }
                let mut sync = GitWorktreeSync::new(repo_root.clone(), MAX_WATCHED_DIRS);
                let sync_status = sync.sync(&mut watcher);
                if status == WatchStatus::Active {
                    status = sync_status;
                }
                git_sync = Some(sync);
            }
            ComparisonTarget::GitCommit { repo_root, .. }
            | ComparisonTarget::GitRange { repo_root, .. } => {
                for (path, mode) in collect_git_metadata_watches(repo_root) {
                    if let Err(e) = watcher.watch(&path, mode) {
                        status = WatchStatus::Degraded(format!(
                            "Live reload partially disabled ({}): {e}",
                            path.display()
                        ));
                        if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
                            break;
                        }
                    }
                }
            }
            ComparisonTarget::FilePair { left, right } => {
                let mut paths = Vec::new();
                // Watch parent directories so atomic rename-saves are caught cleanly.
                if let Some(p) = left.parent().filter(|p| p.exists()) {
                    paths.push((p.to_path_buf(), RecursiveMode::NonRecursive));
                }
                if let Some(p) = right.parent().filter(|p| p.exists())
                    && !paths.iter().any(|(existing, _)| existing == p)
                {
                    paths.push((p.to_path_buf(), RecursiveMode::NonRecursive));
                }
                for (path, mode) in paths {
                    if let Err(e) = watcher.watch(&path, mode) {
                        status = WatchStatus::Degraded(format!(
                            "Live reload partially disabled ({}): {e}",
                            path.display()
                        ));
                        if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
                            break;
                        }
                    }
                }
            }
            ComparisonTarget::DirPair { left, right, .. } => {
                for dir in [left, right] {
                    if dir.exists()
                        && let Err(e) = watcher.watch(dir, RecursiveMode::Recursive)
                    {
                        status = WatchStatus::Degraded(format!(
                            "Live reload partially disabled ({}): {e}",
                            dir.display()
                        ));
                        if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) {
                            break;
                        }
                    }
                }
            }
        }

        // Background debouncer & dynamic directory-watch coordinator coalescing rapid write
        // bursts (e.g. builds, formatters, AI agents) while keeping new subdirectories watched.
        thread::spawn(move || {
            let mut watcher = watcher;
            let mut git_sync = git_sync;
            let mut pending_since: Option<Instant> = None;
            let mut resync_on_flush = false;

            loop {
                if let Some(since) = pending_since
                    && since.elapsed() >= debounce
                {
                    pending_since = None;
                    if resync_on_flush {
                        resync_on_flush = false;
                        if let Some(sync) = git_sync.as_mut() {
                            let _ = sync.sync(&mut watcher);
                        }
                    }
                    if signal_tx.send(WatchSignal::ReloadNeeded).is_err() {
                        break;
                    }
                }

                let timeout = match pending_since {
                    Some(since) => debounce.saturating_sub(since.elapsed()),
                    None => Duration::from_secs(60),
                };

                match msg_rx.recv_timeout(timeout) {
                    Ok(WatcherMsg::Stop) => break,
                    Ok(WatcherMsg::Event(Ok(event))) => {
                        if is_relevant_event(&event) {
                            if let Some(sync) = git_sync.as_mut()
                                && should_resync_watches(&event)
                            {
                                let _ = sync.sync(&mut watcher);
                                resync_on_flush = true;
                            }
                            if pending_since.is_none() {
                                pending_since = Some(Instant::now());
                            }
                        }
                    }
                    Ok(WatcherMsg::Event(Err(_))) => {}
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        (
            Self {
                stop_tx: Some(msg_tx),
                status,
            },
            signal_rx,
        )
    }
}

/// Maintains non-recursive OS watches on every non-`.gitignore`d directory inside a Git
/// repository so edits and additions in both existing and newly created subdirectories are
/// detected without watching ignored build/dependency trees (`target/`, `node_modules/`).
struct GitWorktreeSync {
    repo_root: PathBuf,
    watched_dirs: HashSet<PathBuf>,
    max_dirs: usize,
}

impl GitWorktreeSync {
    fn new(repo_root: PathBuf, max_dirs: usize) -> Self {
        Self {
            repo_root,
            watched_dirs: HashSet::new(),
            max_dirs,
        }
    }

    fn sync(&mut self, watcher: &mut RecommendedWatcher) -> WatchStatus {
        let (desired, truncated) = walk_non_ignored_dirs(&self.repo_root, self.max_dirs);

        // Unwatch directories that were deleted or became gitignored.
        let stale: Vec<PathBuf> = self
            .watched_dirs
            .iter()
            .filter(|dir| !desired.contains(*dir))
            .cloned()
            .collect();
        for dir in stale {
            let _ = watcher.unwatch(&dir);
            self.watched_dirs.remove(&dir);
        }

        let mut status = WatchStatus::Active;

        // Register watches for new or newly un-ignored directories.
        for dir in desired {
            if self.watched_dirs.contains(&dir) {
                continue;
            }
            match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.watched_dirs.insert(dir);
                }
                Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => {
                    status = WatchStatus::Degraded(format!(
                        "Live reload partially disabled ({}): {e}",
                        dir.display()
                    ));
                    break;
                }
                Err(e) if matches!(e.kind, notify::ErrorKind::PathNotFound) => {
                    // Transient directory vanished between walk and watch registration.
                    continue;
                }
                Err(e) => {
                    if status == WatchStatus::Active {
                        status = WatchStatus::Degraded(format!(
                            "Live reload partially disabled ({}): {e}",
                            dir.display()
                        ));
                    }
                }
            }
        }

        if truncated && status == WatchStatus::Active {
            status = WatchStatus::Degraded(format!(
                "Live reload partially disabled: repository exceeds {} watched directories",
                self.max_dirs
            ));
        }

        status
    }
}

/// Walks all non-ignored directories inside `repo_root`, honoring Git's ignore rules
/// (`.gitignore` at root and nested levels, `.git/info/exclude`, and global excludes)
/// while skipping `.git`.
fn walk_non_ignored_dirs(repo_root: &Path, max_dirs: usize) -> (HashSet<PathBuf>, bool) {
    let mut dirs = HashSet::new();
    let mut truncated = false;

    let walker = WalkBuilder::new(repo_root)
        .hidden(false)
        .ignore(false)
        .parents(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(true)
        .filter_entry(|e| e.file_name() != ".git")
        .build();

    for entry in walker.flatten() {
        if entry.file_type().is_some_and(|ft| ft.is_dir()) {
            if dirs.len() >= max_dirs {
                truncated = true;
                break;
            }
            dirs.insert(entry.into_path());
        }
    }

    (dirs, truncated)
}

fn is_relevant_event(event: &Event) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    if event.paths.is_empty() {
        return matches!(event.kind, EventKind::Other);
    }
    event.paths.iter().any(|p| !should_ignore_event_path(p))
}

/// Returns `true` when an event may have added, moved, removed, or un-ignored a directory
/// so our non-recursive worktree watches should be synchronized.
fn should_resync_watches(event: &Event) -> bool {
    if matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder | CreateKind::Any | CreateKind::Other)
            | EventKind::Remove(RemoveKind::Folder | RemoveKind::Any | RemoveKind::Other)
            | EventKind::Modify(ModifyKind::Name(_))
            | EventKind::Other
    ) {
        return true;
    }

    event.paths.iter().any(|p| {
        p.file_name() == Some(OsStr::new(".gitignore"))
            || (p.file_name() == Some(OsStr::new("exclude"))
                && p.parent().and_then(Path::file_name) == Some(OsStr::new("info")))
    })
}

fn should_ignore_event_path(path: &Path) -> bool {
    let mut prev_git = false;
    for comp in path.components() {
        let name = comp.as_os_str().to_string_lossy();
        if prev_git {
            // Skip `.git/objects/` and `.git/logs/` noise while keeping `HEAD`, `index`, `refs`, `packed-refs`.
            if matches!(name.as_ref(), "objects" | "logs" | "hooks") {
                return true;
            }
        }
        prev_git = name == ".git";
    }
    false
}

/// Resolves `.git` metadata directories to watch (supporting both normal repos and linked
/// Git worktrees/submodules where `.git` is a `gitdir:` file).
fn collect_git_metadata_watches(repo_root: &Path) -> Vec<(PathBuf, RecursiveMode)> {
    let mut out = Vec::new();
    let Some((git_dir, common_dir)) = resolve_git_dirs(repo_root) else {
        return out;
    };

    push_unique_watch(&mut out, git_dir.clone(), RecursiveMode::NonRecursive);
    let git_refs = git_dir.join("refs");
    if git_refs.is_dir() {
        push_unique_watch(&mut out, git_refs, RecursiveMode::Recursive);
    }
    let git_info = git_dir.join("info");
    if git_info.is_dir() {
        push_unique_watch(&mut out, git_info, RecursiveMode::NonRecursive);
    }

    if let Some(common) = common_dir
        && common != git_dir
    {
        push_unique_watch(&mut out, common.clone(), RecursiveMode::NonRecursive);
        let common_refs = common.join("refs");
        if common_refs.is_dir() {
            push_unique_watch(&mut out, common_refs, RecursiveMode::Recursive);
        }
        let common_info = common.join("info");
        if common_info.is_dir() {
            push_unique_watch(&mut out, common_info, RecursiveMode::NonRecursive);
        }
    }

    out
}

fn push_unique_watch(
    out: &mut Vec<(PathBuf, RecursiveMode)>,
    path: PathBuf,
    mode: RecursiveMode,
) {
    if !out.iter().any(|(existing, _)| existing == &path) {
        out.push((path, mode));
    }
}

fn resolve_git_dirs(repo_root: &Path) -> Option<(PathBuf, Option<PathBuf>)> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some((dot_git, None));
    }
    if dot_git.is_file() {
        let content = fs::read_to_string(&dot_git).ok()?;
        let raw = content.trim().strip_prefix("gitdir:")?.trim();
        let git_dir = {
            let p = PathBuf::from(raw);
            if p.is_absolute() {
                p
            } else {
                repo_root.join(p)
            }
        };
        if !git_dir.is_dir() {
            return None;
        }
        let common_dir = fs::read_to_string(git_dir.join("commondir"))
            .ok()
            .map(|c| {
                let p = PathBuf::from(c.trim());
                if p.is_absolute() { p } else { git_dir.join(p) }
            })
            .filter(|p| p.is_dir());
        return Some((git_dir, common_dir));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::PendingScope;
    use std::process::Command;
    use tempfile::tempdir;

    fn init_git_repo(root: &Path) {
        let out = Command::new("git")
            .current_dir(root)
            .args(["init", "-b", "main"])
            .output()
            .expect("git init should run");
        assert!(
            out.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn drain_signals(rx: &Receiver<WatchSignal>) {
        while rx.try_recv().is_ok() {}
    }

    #[test]
    fn watcher_debounces_burst_edits_into_reload_signal() {
        let dir = tempdir().unwrap();
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        fs::write(&left, "a\n").unwrap();
        fs::write(&right, "b\n").unwrap();

        let target = ComparisonTarget::FilePair {
            left: left.clone(),
            right: right.clone(),
        };
        let (_watcher, rx) = DiffWatcher::start(&target, Duration::from_millis(80));
        assert_eq!(_watcher.status, WatchStatus::Active);

        // Rapidly write 3 times within the debounce window.
        for i in 0..3 {
            fs::write(&right, format!("b-{i}\n")).unwrap();
        }

        let sig = rx.recv_timeout(Duration::from_secs(2));
        assert_eq!(sig, Ok(WatchSignal::ReloadNeeded));
    }

    #[test]
    fn git_pending_watcher_detects_existing_and_newly_created_subdirectories_and_respects_gitignore() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        init_git_repo(root);

        fs::write(root.join(".gitignore"), "ignored_dir/\n").unwrap();
        fs::create_dir_all(root.join("src/existing")).unwrap();
        fs::write(root.join("src/existing/lib.rs"), "fn v1() {}\n").unwrap();
        fs::create_dir_all(root.join("ignored_dir/deep")).unwrap();
        fs::write(root.join("ignored_dir/deep/build.out"), "initial\n").unwrap();

        let target = ComparisonTarget::GitPending {
            repo_root: root.to_path_buf(),
            scope: PendingScope::AllPending,
            include_untracked: true,
        };
        let (watcher, rx) = DiffWatcher::start(&target, Duration::from_millis(60));
        assert_eq!(watcher.status, WatchStatus::Active);

        // 1. Updating a file in an existing nested subdirectory triggers reload.
        fs::write(root.join("src/existing/lib.rs"), "fn v2() {}\n").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(WatchSignal::ReloadNeeded)
        );
        drain_signals(&rx);

        // 2. Updating/adding files inside a gitignored subdirectory must NOT trigger reload.
        fs::write(root.join("ignored_dir/deep/build.out"), "rebuilt\n").unwrap();
        fs::write(root.join("ignored_dir/deep/extra.o"), "obj\n").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_millis(250)),
            Err(RecvTimeoutError::Timeout)
        );

        // 3. Creating a brand-new nested subdirectory dynamically registers watches on it,
        // so subsequent additions AND updates inside that new subdirectory are detected.
        fs::create_dir_all(root.join("new_pkg/nested/deep")).unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(WatchSignal::ReloadNeeded)
        );
        drain_signals(&rx);

        // Add a new file inside the newly created nested subdirectory.
        fs::write(root.join("new_pkg/nested/deep/added.rs"), "fn one() {}\n").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(WatchSignal::ReloadNeeded)
        );
        drain_signals(&rx);

        // Update that file in the newly created nested subdirectory.
        fs::write(root.join("new_pkg/nested/deep/added.rs"), "fn two() {}\n").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(WatchSignal::ReloadNeeded)
        );
        drain_signals(&rx);

        // 4. Editing `.gitignore` to un-ignore `ignored_dir/` dynamically starts watching it.
        fs::write(root.join(".gitignore"), "").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(WatchSignal::ReloadNeeded)
        );
        drain_signals(&rx);

        fs::write(root.join("ignored_dir/deep/build.out"), "now tracked\n").unwrap();
        assert_eq!(
            rx.recv_timeout(Duration::from_secs(2)),
            Ok(WatchSignal::ReloadNeeded)
        );
    }

    #[test]
    fn walk_non_ignored_dirs_ignores_ripgrep_dot_ignore_and_reports_truncation() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        init_git_repo(root);

        fs::write(root.join(".gitignore"), "git_ignored/\n").unwrap();
        // `.ignore` is for ripgrep/fd, NOT git; git still tracks files inside `rg_ignored/`.
        fs::write(root.join(".ignore"), "rg_ignored/\n").unwrap();
        fs::create_dir_all(root.join("git_ignored/sub")).unwrap();
        fs::create_dir_all(root.join("rg_ignored/sub")).unwrap();
        fs::create_dir_all(root.join("normal/sub")).unwrap();

        let (dirs, truncated) = walk_non_ignored_dirs(root, 100);
        assert!(!truncated);
        assert!(dirs.contains(root));
        assert!(dirs.contains(&root.join("normal")));
        assert!(dirs.contains(&root.join("normal/sub")));
        assert!(dirs.contains(&root.join("rg_ignored")));
        assert!(dirs.contains(&root.join("rg_ignored/sub")));
        assert!(!dirs.contains(&root.join("git_ignored")));
        assert!(!dirs.contains(&root.join("git_ignored/sub")));

        // Verify truncation flag is set when `max_dirs` cap is exceeded.
        let (capped, was_truncated) = walk_non_ignored_dirs(root, 2);
        assert!(was_truncated);
        assert_eq!(capped.len(), 2);
    }
}
