use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use ignore::WalkBuilder;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::source::ComparisonTarget;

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

/// Background debounced filesystem and Git-ref watcher (`FR-19`).
pub struct DiffWatcher {
    _watcher: Option<RecommendedWatcher>,
    _stop_tx: Option<mpsc::Sender<()>>,
    pub status: WatchStatus,
}

impl DiffWatcher {
    /// Starts watching relevant paths for `target`, coalescing burst writes over `debounce`.
    pub fn start(
        target: &ComparisonTarget,
        debounce: Duration,
    ) -> (Self, Receiver<WatchSignal>) {
        let (signal_tx, signal_rx) = mpsc::channel();
        let (raw_tx, raw_rx) = mpsc::channel::<notify::Result<Event>>();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let mut watcher = match notify::recommended_watcher(move |res| {
            let _ = raw_tx.send(res);
        }) {
            Ok(w) => w,
            Err(e) => {
                return (
                    Self {
                        _watcher: None,
                        _stop_tx: None,
                        status: WatchStatus::Degraded(format!("File watching unavailable: {e}")),
                    },
                    signal_rx,
                );
            }
        };

        let watch_paths = collect_watch_paths(target);
        let mut status = WatchStatus::Active;

        for (path, mode) in watch_paths {
            if let Err(e) = watcher.watch(&path, mode) {
                status = WatchStatus::Degraded(format!(
                    "Live reload partially disabled ({}): {e}",
                    path.display()
                ));
                break;
            }
        }

        // Background debouncer thread coalescing rapid write bursts (e.g. builds, formatters, AI agents).
        thread::spawn(move || {
            let mut pending_since: Option<Instant> = None;
            loop {
                if stop_rx.try_recv().is_ok() {
                    break;
                }
                let timeout = match pending_since {
                    Some(since) => debounce.saturating_sub(since.elapsed()),
                    None => Duration::from_millis(250),
                };

                match raw_rx.recv_timeout(timeout) {
                    Ok(Ok(event)) => {
                        if is_relevant_event(&event) && pending_since.is_none() {
                            pending_since = Some(Instant::now());
                        }
                    }
                    Ok(Err(_)) => {}
                    Err(RecvTimeoutError::Timeout) => {
                        if let Some(since) = pending_since
                            && since.elapsed() >= debounce
                        {
                            pending_since = None;
                            if signal_tx.send(WatchSignal::ReloadNeeded).is_err() {
                                break;
                            }
                        }
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        });

        (
            Self {
                _watcher: Some(watcher),
                _stop_tx: Some(stop_tx),
                status,
            },
            signal_rx,
        )
    }
}

fn is_relevant_event(event: &Event) -> bool {
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return false;
    }
    event.paths.iter().any(|p| !should_ignore_event_path(p))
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

/// Collects OS watch registrations while skipping `.gitignore`-matched directories (e.g. `target/`, `node_modules/`)
/// so Linux `inotify` limits are respected (`FR-19`).
fn collect_watch_paths(target: &ComparisonTarget) -> Vec<(PathBuf, RecursiveMode)> {
    const MAX_WATCHED_DIRS: usize = 512;
    let mut paths = Vec::new();

    match target {
        ComparisonTarget::GitPending { repo_root, .. } => {
            add_git_metadata_watches(repo_root, &mut paths);
            // Walk non-ignored directories using `ignore::WalkBuilder`.
            let walker = WalkBuilder::new(repo_root)
                .hidden(false)
                .git_ignore(true)
                .git_global(true)
                .git_exclude(true)
                .filter_entry(|e| e.file_name() != ".git")
                .build();
            for entry in walker.flatten() {
                if paths.len() >= MAX_WATCHED_DIRS {
                    break;
                }
                if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                    paths.push((entry.into_path(), RecursiveMode::NonRecursive));
                }
            }
        }
        ComparisonTarget::GitCommit { repo_root, .. }
        | ComparisonTarget::GitRange { repo_root, .. } => {
            add_git_metadata_watches(repo_root, &mut paths);
        }
        ComparisonTarget::FilePair { left, right } => {
            // Watch parent directories so atomic rename-saves are caught cleanly.
            if let Some(p) = left.parent().filter(|p| p.exists()) {
                paths.push((p.to_path_buf(), RecursiveMode::NonRecursive));
            }
            if let Some(p) = right.parent().filter(|p| p.exists())
                && !paths.iter().any(|(existing, _)| existing == p)
            {
                paths.push((p.to_path_buf(), RecursiveMode::NonRecursive));
            }
        }
        ComparisonTarget::DirPair { left, right, .. } => {
            if left.exists() {
                paths.push((left.clone(), RecursiveMode::Recursive));
            }
            if right.exists() {
                paths.push((right.clone(), RecursiveMode::Recursive));
            }
        }
    }

    paths
}

fn add_git_metadata_watches(repo_root: &Path, out: &mut Vec<(PathBuf, RecursiveMode)>) {
    let git_dir = repo_root.join(".git");
    if git_dir.is_dir() {
        out.push((git_dir.clone(), RecursiveMode::NonRecursive));
        let refs_dir = git_dir.join("refs");
        if refs_dir.is_dir() {
            out.push((refs_dir, RecursiveMode::Recursive));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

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
}
