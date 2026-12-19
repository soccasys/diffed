use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use gix::bstr::ByteSlice;
use gix::object::tree::diff::ChangeDetached;
use gix::status::index_worktree::RewriteSource;

use crate::source::{
    ChangedFileEntry, CommitContext, CommitInfo, ComparisonTarget, DiffSnapshot, DiffSource,
    FileContentPair, GitRefInfo, GitRefKind, PendingScope, RangeSemantics, RangeViewMode, SideRef,
    TargetError,
};
use crate::types::{ChangeStatus, ContentDigest, FileIdentity, RelPath};

/// Strictly read-only Git comparison provider powered by `gix` (`FR-1`–`FR-3`, `NFR-4`).
///
/// Holds a [`gix::ThreadSafeRepository`] so background workers can materialize a
/// thread-local [`gix::Repository`] without ever locking or mutating `.git/`.
pub struct GitDiffSource {
    repo: gix::ThreadSafeRepository,
    workdir: PathBuf,
}

impl GitDiffSource {
    /// Opens or discovers the Git repository containing `path` strictly read-only.
    pub fn open(path: &Path) -> Result<Self, TargetError> {
        let repo = gix::ThreadSafeRepository::discover(path)
            .map_err(|_| TargetError::NotAGitRepo(path.to_path_buf()))?;
        let local = repo.to_thread_local();
        let workdir = local
            .workdir()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| local.git_dir().to_path_buf());
        Ok(Self { repo, workdir })
    }

    pub fn workdir(&self) -> &Path {
        &self.workdir
    }

    /// Discovers the repository root directory for `path`, if inside a Git repo.
    pub fn discover_repo_root(path: &Path) -> Option<PathBuf> {
        let repo = gix::ThreadSafeRepository::discover(path).ok()?;
        let local = repo.to_thread_local();
        Some(
            local
                .workdir()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| local.git_dir().to_path_buf()),
        )
    }

    /// Lists up to `limit` recent commits reachable from `HEAD` for the in-app picker (`FR-2`, `FR-6`).
    pub fn list_recent_commits(&self, limit: usize) -> Result<Vec<CommitInfo>, TargetError> {
        let repo = self.repo.to_thread_local();
        let Ok(head_id) = repo.head_id() else {
            return Ok(Vec::new());
        };
        let walk = repo
            .rev_walk([head_id.detach()])
            .all()
            .map_err(|e| TargetError::Git(e.to_string()))?;

        let mut commits = Vec::new();
        for info in walk.take(limit) {
            let info = info.map_err(|e| TargetError::Git(e.to_string()))?;
            if let Ok(commit) = repo.find_commit(info.id) {
                commits.push(commit_to_info(&commit));
            }
        }
        Ok(commits)
    }

    /// Lists `HEAD`, tags, local branches, and remote branches peeled to commits for the in-app picker (`FR-2`, `FR-6`).
    ///
    /// Strictly read-only (`NFR-4`). Ordered with `HEAD` first, followed by newest timestamp descending
    /// (tagger date for annotated tags when present, otherwise committer/author date), tie-broken by name.
    pub fn list_refs(&self) -> Result<Vec<GitRefInfo>, TargetError> {
        let repo = self.repo.to_thread_local();
        let mut refs = Vec::new();

        if let Ok(head_id) = repo.head_id()
            && let Ok(head_obj) = head_id.object()
            && let Ok(commit) = head_obj.peel_to_commit()
        {
            let (subject, timestamp) = commit_subject_and_timestamp(&commit);
            let id_full = commit.id.to_string();
            let short_id = id_full.chars().take(8).collect();
            refs.push(GitRefInfo {
                name: "HEAD".to_string(),
                full_name: "HEAD".to_string(),
                kind: GitRefKind::Head,
                target_commit_id: id_full,
                short_id,
                subject,
                timestamp,
                formatted_time: format_unix_timestamp(timestamp),
                is_annotated: false,
            });
        }

        let platform = repo
            .references()
            .map_err(|e| TargetError::Git(e.to_string()))?;
        let iter = platform
            .all()
            .map_err(|e| TargetError::Git(e.to_string()))?;

        for reference in iter {
            let Ok(reference) = reference else {
                continue;
            };
            let full_name = reference.name().as_bstr().to_str_lossy().into_owned();
            let (kind, short_name) = if let Some(tag) = full_name.strip_prefix("refs/tags/") {
                (GitRefKind::Tag, tag.to_string())
            } else if let Some(branch) = full_name.strip_prefix("refs/heads/") {
                (GitRefKind::LocalBranch, branch.to_string())
            } else if let Some(remote) = full_name.strip_prefix("refs/remotes/") {
                // Skip symbolic remote HEAD pointers (e.g. `origin/HEAD -> origin/main`).
                if matches!(reference.target(), gix::refs::TargetRef::Symbolic(_))
                    || remote.ends_with("/HEAD")
                {
                    continue;
                }
                (GitRefKind::RemoteBranch, remote.to_string())
            } else {
                continue;
            };

            // Inspect immediate ref target before peeling so annotated tag metadata is preserved
            // without looking up the reference twice.
            let mut is_annotated = false;
            let mut tag_subject: Option<String> = None;
            let mut tag_timestamp: Option<i64> = None;

            if kind == GitRefKind::Tag
                && let Some(raw_id) = reference.try_id()
                && let Ok(raw_obj) = raw_id.object()
                && raw_obj.kind == gix::object::Kind::Tag
                && let Ok(tag_obj) = raw_obj.try_into_tag()
            {
                is_annotated = true;
                if let Ok(tag_ref) = tag_obj.decode() {
                    if let Ok(Some(tagger)) = tag_ref.tagger()
                        && let Ok(time) = tagger.time()
                    {
                        tag_timestamp = Some(time.seconds);
                    }
                    let msg = tag_ref.message.to_str_lossy();
                    let first_line = msg
                        .lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .map(ToOwned::to_owned);
                    tag_subject = first_line;
                }
            }

            let Ok(direct_id) = reference.into_fully_peeled_id().or_else(|_| {
                repo.rev_parse_single(full_name.as_str())
                    .map_err(|e| e.to_string())
            }) else {
                continue;
            };

            let Ok(peeled_obj) = direct_id.object() else {
                continue;
            };
            // Skip tags or refs that point to non-commit objects (e.g., blob or tree tags).
            let Ok(commit) = peeled_obj.peel_to_commit() else {
                continue;
            };

            let (commit_subject, commit_ts) = commit_subject_and_timestamp(&commit);
            let timestamp = tag_timestamp.unwrap_or(commit_ts);
            let subject = tag_subject.unwrap_or(commit_subject);
            let id_full = commit.id.to_string();
            let short_id = id_full.chars().take(8).collect();

            refs.push(GitRefInfo {
                name: short_name,
                full_name,
                kind,
                target_commit_id: id_full,
                short_id,
                subject,
                timestamp,
                formatted_time: format_unix_timestamp(timestamp),
                is_annotated,
            });
        }

        refs.sort_by(|a, b| {
            let a_head = a.kind == GitRefKind::Head;
            let b_head = b.kind == GitRefKind::Head;
            b_head
                .cmp(&a_head)
                .then_with(|| b.timestamp.cmp(&a.timestamp))
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.full_name.cmp(&b.full_name))
        });

        Ok(refs)
    }
}

impl DiffSource for GitDiffSource {
    fn build_snapshot(&self, target: &ComparisonTarget) -> Result<DiffSnapshot, TargetError> {
        let repo = self.repo.to_thread_local();
        match target {
            ComparisonTarget::GitPending {
                scope,
                include_untracked,
                ..
            } => build_pending_snapshot(&repo, &self.workdir, target, *scope, *include_untracked),
            ComparisonTarget::GitCommit { rev_spec, .. } => {
                build_single_commit_snapshot(&repo, target, rev_spec)
            }
            ComparisonTarget::GitRange {
                base_spec,
                tip_spec,
                semantics,
                view,
                ..
            } => build_range_snapshot(&repo, target, base_spec, tip_spec, *semantics, *view),
            _ => Err(TargetError::Git(
                "GitDiffSource only supports Git targets".to_string(),
            )),
        }
    }

    fn load_content(&self, entry: &ChangedFileEntry) -> FileContentPair {
        let repo = self.repo.to_thread_local();
        let mut symlink_left = None;
        let mut symlink_right = None;
        let mut any_symlink = false;
        let mut error = entry.error.clone();

        let left = load_side_ref(&repo, &entry.left_ref, &mut symlink_left, &mut any_symlink, &mut error);
        let right = load_side_ref(&repo, &entry.right_ref, &mut symlink_right, &mut any_symlink, &mut error);

        FileContentPair {
            left,
            right,
            symlink: any_symlink.then_some((symlink_left, symlink_right)),
            left_mode: entry.left_mode,
            right_mode: entry.right_mode,
            error,
        }
    }
}

fn load_side_ref(
    repo: &gix::Repository,
    side_ref: &SideRef,
    symlink_out: &mut Option<String>,
    any_symlink: &mut bool,
    error_out: &mut Option<String>,
) -> Option<Vec<u8>> {
    match side_ref {
        SideRef::Missing => None,
        SideRef::GitBlob {
            oid_hex,
            is_symlink,
        } => match gix::ObjectId::from_str(oid_hex)
            .ok()
            .and_then(|id| repo.find_blob(id).ok())
        {
            Some(blob) => {
                if *is_symlink {
                    *any_symlink = true;
                    *symlink_out = Some(String::from_utf8_lossy(&blob.data).into_owned());
                    None
                } else {
                    Some(blob.data.clone())
                }
            }
            None => {
                if error_out.is_none() {
                    *error_out = Some(format!("Unable to read Git blob {oid_hex}"));
                }
                None
            }
        },
        SideRef::DiskFile { path } => match fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                *any_symlink = true;
                *symlink_out = fs::read_link(path)
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned());
                None
            }
            Ok(_) => match fs::read(path) {
                Ok(data) => Some(data),
                Err(e) => {
                    if error_out.is_none() {
                        *error_out = Some(format!("Failed to read {}: {e}", path.display()));
                    }
                    None
                }
            },
            Err(e) => {
                if error_out.is_none() {
                    *error_out = Some(format!("Failed to inspect {}: {e}", path.display()));
                }
                None
            }
        },
        SideRef::SymlinkTarget(t) => {
            *any_symlink = true;
            *symlink_out = Some(t.clone());
            None
        }
        SideRef::Error(e) => {
            if error_out.is_none() {
                *error_out = Some(e.clone());
            }
            None
        }
    }
}

fn build_single_commit_snapshot(
    repo: &gix::Repository,
    target: &ComparisonTarget,
    rev_spec: &str,
) -> Result<DiffSnapshot, TargetError> {
    let commit = resolve_commit(repo, rev_spec)?;
    let info = commit_to_info(&commit);
    let new_tree = commit.tree().map_err(|e| TargetError::Git(e.to_string()))?;

    let old_tree = if let Some(parent_id) = commit.parent_ids().next() {
        let parent = repo
            .find_commit(parent_id)
            .map_err(|e| TargetError::Git(e.to_string()))?;
        Some(parent.tree().map_err(|e| TargetError::Git(e.to_string()))?)
    } else {
        None
    };

    let entries = diff_trees_to_entries(repo, old_tree.as_ref(), Some(&new_tree))?;

    Ok(DiffSnapshot {
        target: target.clone(),
        title: target.short_title(),
        commit_context: Some(CommitContext {
            headline: format!("{} — {}", info.short_id, info.subject),
            active_commit: Some(info),
            range_commits: Vec::new(),
            step_index: None,
        }),
        entries,
        warnings: Vec::new(),
    })
}

fn build_range_snapshot(
    repo: &gix::Repository,
    target: &ComparisonTarget,
    base_spec: &str,
    tip_spec: &str,
    semantics: RangeSemantics,
    view: RangeViewMode,
) -> Result<DiffSnapshot, TargetError> {
    let tip_commit = resolve_commit(repo, tip_spec)?;
    let base_commit_id = resolve_optional_range_base(repo, base_spec)?;

    let effective_base_id = match (semantics, base_commit_id) {
        (RangeSemantics::TwoDot, id) => id,
        (RangeSemantics::ThreeDot, Some(base_id)) => Some(
            repo.merge_base(base_id, tip_commit.id)
                .map_err(|e| TargetError::Git(format!("merge-base failed: {e}")))?
                .ok_or_else(|| TargetError::Git("no common merge-base found".to_string()))?
                .detach(),
        ),
        (RangeSemantics::ThreeDot, None) => None,
    };

    // Enumerate commits in `effective_base_id..tip_commit.id` (oldest first for step-through).
    let range_commits = collect_range_commits(repo, effective_base_id, tip_commit.id)?;

    match view {
        RangeViewMode::Combined => {
            let base_tree = match effective_base_id {
                Some(base_id) => Some(
                    repo.find_commit(base_id)
                        .map_err(|e| TargetError::Git(e.to_string()))?
                        .tree()
                        .map_err(|e| TargetError::Git(e.to_string()))?,
                ),
                None => None,
            };
            let tip_tree = tip_commit
                .tree()
                .map_err(|e| TargetError::Git(e.to_string()))?;
            let entries = diff_trees_to_entries(repo, base_tree.as_ref(), Some(&tip_tree))?;
            let count = range_commits.len();
            let headline = format!(
                "{base_spec}{}{tip_spec} ({count} commit{})",
                semantics.separator(),
                if count == 1 { "" } else { "s" }
            );
            Ok(DiffSnapshot {
                target: target.clone(),
                title: target.short_title(),
                commit_context: Some(CommitContext {
                    headline,
                    active_commit: None,
                    range_commits,
                    step_index: None,
                }),
                entries,
                warnings: Vec::new(),
            })
        }
        RangeViewMode::CommitStep(idx) => {
            if range_commits.is_empty() {
                return Ok(DiffSnapshot {
                    target: target.clone(),
                    title: target.short_title(),
                    commit_context: Some(CommitContext {
                        headline: format!(
                            "{base_spec}{}{tip_spec} (0 commits)",
                            semantics.separator()
                        ),
                        active_commit: None,
                        range_commits,
                        step_index: None,
                    }),
                    entries: Vec::new(),
                    warnings: Vec::new(),
                });
            }
            let clamped = idx.min(range_commits.len() - 1);
            let active = range_commits[clamped].clone();
            let commit_oid = gix::ObjectId::from_str(&active.id)
                .map_err(|e| TargetError::Git(e.to_string()))?;
            let commit = repo
                .find_commit(commit_oid)
                .map_err(|e| TargetError::Git(e.to_string()))?;
            let new_tree = commit.tree().map_err(|e| TargetError::Git(e.to_string()))?;
            let old_tree = if let Some(parent_id) = commit.parent_ids().next() {
                let parent = repo
                    .find_commit(parent_id)
                    .map_err(|e| TargetError::Git(e.to_string()))?;
                Some(parent.tree().map_err(|e| TargetError::Git(e.to_string()))?)
            } else {
                None
            };
            let entries = diff_trees_to_entries(repo, old_tree.as_ref(), Some(&new_tree))?;
            let headline = format!(
                "Commit {} of {} — {} {}",
                clamped + 1,
                range_commits.len(),
                active.short_id,
                active.subject
            );
            Ok(DiffSnapshot {
                target: target.clone(),
                title: target.short_title(),
                commit_context: Some(CommitContext {
                    headline,
                    active_commit: Some(active),
                    range_commits,
                    step_index: Some(clamped),
                }),
                entries,
                warnings: Vec::new(),
            })
        }
    }
}

/// Resolves the base revision of a commit range, returning `Ok(None)` (empty tree)
/// when `base_spec` has the form `<root>^` and `<root>` is a root commit with no parent.
fn resolve_optional_range_base(
    repo: &gix::Repository,
    base_spec: &str,
) -> Result<Option<gix::ObjectId>, TargetError> {
    match resolve_commit(repo, base_spec) {
        Ok(commit) => Ok(Some(commit.id)),
        Err(err) => {
            if let Some(stem) = base_spec.strip_suffix('^')
                && let Ok(commit) = resolve_commit(repo, stem)
                && commit.parent_ids().next().is_none()
            {
                return Ok(None);
            }
            Err(err)
        }
    }
}

fn collect_range_commits(
    repo: &gix::Repository,
    base_id: Option<gix::ObjectId>,
    tip_id: gix::ObjectId,
) -> Result<Vec<CommitInfo>, TargetError> {
    if base_id == Some(tip_id) {
        return Ok(Vec::new());
    }
    let walk = match base_id {
        Some(base) => repo
            .rev_walk([tip_id])
            .with_hidden([base])
            .all()
            .map_err(|e| TargetError::Git(e.to_string()))?,
        None => repo
            .rev_walk([tip_id])
            .all()
            .map_err(|e| TargetError::Git(e.to_string()))?,
    };

    let mut commits = Vec::new();
    for item in walk.take(500) {
        let item = item.map_err(|e| TargetError::Git(e.to_string()))?;
        if let Ok(commit) = repo.find_commit(item.id) {
            commits.push(commit_to_info(&commit));
        }
    }
    // Reverse so commit stepping progresses chronologically oldest -> newest.
    commits.reverse();
    Ok(commits)
}

fn build_pending_snapshot(
    repo: &gix::Repository,
    workdir: &Path,
    target: &ComparisonTarget,
    scope: PendingScope,
    include_untracked: bool,
) -> Result<DiffSnapshot, TargetError> {
    let mut warnings = Vec::new();

    // Never call `Outcome::write_changes()` — strictly read-only (`NFR-4`).
    // Explicitly configure dirwalk with `EmissionMode::Matching` so files inside newly created
    // subdirectories are emitted individually (rather than collapsed into a single directory
    // entry) and so `include_untracked: true` works even if `status.showUntrackedFiles = no`
    // in Git config, while `gix` still enforces `.gitignore`, `.git/info/exclude`, and global excludes.
    let mut status = repo
        .status(gix::progress::Discard)
        .map_err(|e| TargetError::Git(e.to_string()))?;
    if include_untracked && scope != PendingScope::Staged {
        let mut dirwalk_opts = repo
            .dirwalk_options()
            .map_err(|e| TargetError::Git(e.to_string()))?;
        dirwalk_opts.set_emit_untracked(gix::dir::walk::EmissionMode::Matching);
        status = status.index_worktree_options_mut(|opts| {
            opts.dirwalk_options = Some(dirwalk_opts);
        });
    } else {
        status = status.untracked_files(gix::status::UntrackedFiles::None);
    }
    let iter = status
        .into_iter(Vec::<gix::bstr::BString>::new())
        .map_err(|e| TargetError::Git(e.to_string()))?;

    let mut staged_map: BTreeMap<RelPath, ChangedFileEntry> = BTreeMap::new();
    let mut unstaged_map: BTreeMap<RelPath, ChangedFileEntry> = BTreeMap::new();

    for item in iter {
        let item = match item {
            Ok(i) => i,
            Err(e) => {
                warnings.push(format!("Skipped status entry: {e}"));
                continue;
            }
        };

        match item {
            gix::status::Item::TreeIndex(change) => {
                if let Some(entry) = tree_index_change_to_entry(change) {
                    staged_map.insert(entry.path.clone(), entry);
                }
            }
            gix::status::Item::IndexWorktree(iw_item) => {
                if let Some(entry) = index_worktree_item_to_entry(workdir, iw_item, include_untracked) {
                    unstaged_map.insert(entry.path.clone(), entry);
                }
            }
        }
    }

    let entries = match scope {
        PendingScope::Staged => staged_map.into_values().collect(),
        PendingScope::Unstaged => unstaged_map.into_values().collect(),
        PendingScope::AllPending => {
            // Combine HEAD -> Working Tree cleanly:
            // - If a path is only in staged_map, keep HEAD -> index (which equals working tree).
            // - If a path is only in unstaged_map, keep index (= HEAD) -> working tree.
            // - If in both, merge left_ref from HEAD (staged_map.left_ref) and right_ref from working tree (unstaged_map.right_ref).
            let mut merged: BTreeMap<RelPath, ChangedFileEntry> = staged_map;
            for (path, wt_entry) in unstaged_map {
                if let Some(existing) = merged.get_mut(&path) {
                    existing.right_ref = wt_entry.right_ref;
                    existing.right_mode = wt_entry.right_mode;
                    existing.status = match (&existing.left_ref, &existing.right_ref) {
                        (SideRef::Missing, SideRef::Missing) => continue,
                        (SideRef::Missing, _) => ChangeStatus::Added,
                        (_, SideRef::Missing) => ChangeStatus::Deleted,
                        _ => ChangeStatus::Modified,
                    };
                    existing.digest = digest_from_refs(
                        &existing.left_ref,
                        &existing.right_ref,
                        existing.status,
                        existing.left_mode,
                        existing.right_mode,
                    );
                } else {
                    merged.insert(path, wt_entry);
                }
            }
            merged
                .into_values()
                .filter(|e| !(e.left_ref == SideRef::Missing && e.right_ref == SideRef::Missing))
                .collect()
        }
    };

    Ok(DiffSnapshot {
        target: target.clone(),
        title: target.short_title(),
        commit_context: None,
        entries,
        warnings,
    })
}

fn tree_index_change_to_entry(change: gix::diff::index::Change) -> Option<ChangedFileEntry> {
    match change {
        gix::diff::index::Change::Addition {
            location,
            entry_mode,
            id,
            ..
        } => {
            let path = RelPath::new(location.to_str_lossy());
            let mode = entry_mode.bits();
            let is_symlink = mode == 0o120000;
            let right_ref = SideRef::GitBlob {
                oid_hex: id.to_hex().to_string(),
                is_symlink,
            };
            let digest = digest_from_refs(&SideRef::Missing, &right_ref, ChangeStatus::Added, None, Some(mode));
            Some(ChangedFileEntry {
                id: FileIdentity::new(path.clone()),
                path,
                old_path: None,
                similarity_pct: None,
                status: ChangeStatus::Added,
                left_mode: None,
                right_mode: Some(mode),
                stats: None,
                digest,
                error: None,
                left_ref: SideRef::Missing,
                right_ref,
            })
        }
        gix::diff::index::Change::Deletion {
            location,
            entry_mode,
            id,
            ..
        } => {
            let path = RelPath::new(location.to_str_lossy());
            let mode = entry_mode.bits();
            let is_symlink = mode == 0o120000;
            let left_ref = SideRef::GitBlob {
                oid_hex: id.to_hex().to_string(),
                is_symlink,
            };
            let digest = digest_from_refs(&left_ref, &SideRef::Missing, ChangeStatus::Deleted, Some(mode), None);
            Some(ChangedFileEntry {
                id: FileIdentity::new(path.clone()),
                path,
                old_path: None,
                similarity_pct: None,
                status: ChangeStatus::Deleted,
                left_mode: Some(mode),
                right_mode: None,
                stats: None,
                digest,
                error: None,
                left_ref,
                right_ref: SideRef::Missing,
            })
        }
        gix::diff::index::Change::Modification {
            location,
            previous_entry_mode,
            previous_id,
            entry_mode,
            id,
            ..
        } => {
            let path = RelPath::new(location.to_str_lossy());
            let l_mode = previous_entry_mode.bits();
            let r_mode = entry_mode.bits();
            let left_ref = SideRef::GitBlob {
                oid_hex: previous_id.to_hex().to_string(),
                is_symlink: l_mode == 0o120000,
            };
            let right_ref = SideRef::GitBlob {
                oid_hex: id.to_hex().to_string(),
                is_symlink: r_mode == 0o120000,
            };
            let status = if (l_mode == 0o120000) != (r_mode == 0o120000) {
                ChangeStatus::TypeChanged
            } else {
                ChangeStatus::Modified
            };
            let digest = digest_from_refs(&left_ref, &right_ref, status, Some(l_mode), Some(r_mode));
            Some(ChangedFileEntry {
                id: FileIdentity::new(path.clone()),
                path,
                old_path: None,
                similarity_pct: None,
                status,
                left_mode: Some(l_mode),
                right_mode: Some(r_mode),
                stats: None,
                digest,
                error: None,
                left_ref,
                right_ref,
            })
        }
        gix::diff::index::Change::Rewrite {
            source_location,
            source_entry_mode,
            source_id,
            location,
            entry_mode,
            id,
            copy,
            ..
        } => {
            let path = RelPath::new(location.to_str_lossy());
            let old_path = Some(RelPath::new(source_location.to_str_lossy()));
            let l_mode = source_entry_mode.bits();
            let r_mode = entry_mode.bits();
            let left_ref = SideRef::GitBlob {
                oid_hex: source_id.to_hex().to_string(),
                is_symlink: l_mode == 0o120000,
            };
            let right_ref = SideRef::GitBlob {
                oid_hex: id.to_hex().to_string(),
                is_symlink: r_mode == 0o120000,
            };
            let status = if copy {
                ChangeStatus::Copied
            } else {
                ChangeStatus::Renamed
            };
            let digest = digest_from_refs(&left_ref, &right_ref, status, Some(l_mode), Some(r_mode));
            Some(ChangedFileEntry {
                id: FileIdentity::new(path.clone()),
                path,
                old_path,
                similarity_pct: Some(100),
                status,
                left_mode: Some(l_mode),
                right_mode: Some(r_mode),
                stats: None,
                digest,
                error: None,
                left_ref,
                right_ref,
            })
        }
    }
}

fn index_worktree_item_to_entry(
    workdir: &Path,
    item: gix::status::index_worktree::Item,
    include_untracked: bool,
) -> Option<ChangedFileEntry> {
    match item {
        gix::status::index_worktree::Item::Modification {
            entry,
            rela_path,
            status,
            ..
        } => {
            use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};
            let path = RelPath::new(rela_path.to_str_lossy());
            let disk_path = workdir.join(path.as_str());
            let l_mode = entry.mode.bits();
            let left_ref = SideRef::GitBlob {
                oid_hex: entry.id.to_string(),
                is_symlink: l_mode == 0o120000,
            };

            match status {
                EntryStatus::NeedsUpdate(_) | EntryStatus::IntentToAdd => None,
                EntryStatus::Change(Change::Removed) => {
                    let digest = digest_from_refs(
                        &left_ref,
                        &SideRef::Missing,
                        ChangeStatus::Deleted,
                        Some(l_mode),
                        None,
                    );
                    Some(ChangedFileEntry {
                        id: FileIdentity::new(path.clone()),
                        path,
                        old_path: None,
                        similarity_pct: None,
                        status: ChangeStatus::Deleted,
                        left_mode: Some(l_mode),
                        right_mode: None,
                        stats: None,
                        digest,
                        error: None,
                        left_ref,
                        right_ref: SideRef::Missing,
                    })
                }
                EntryStatus::Change(Change::Type { .. }) => {
                    let right_ref = SideRef::DiskFile { path: disk_path };
                    let digest = digest_from_refs(
                        &left_ref,
                        &right_ref,
                        ChangeStatus::TypeChanged,
                        Some(l_mode),
                        None,
                    );
                    Some(ChangedFileEntry {
                        id: FileIdentity::new(path.clone()),
                        path,
                        old_path: None,
                        similarity_pct: None,
                        status: ChangeStatus::TypeChanged,
                        left_mode: Some(l_mode),
                        right_mode: None,
                        stats: None,
                        digest,
                        error: None,
                        left_ref,
                        right_ref,
                    })
                }
                EntryStatus::Change(Change::Modification { .. })
                | EntryStatus::Change(Change::SubmoduleModification(_))
                | EntryStatus::Conflict { .. } => {
                    let right_ref = SideRef::DiskFile { path: disk_path };
                    let digest = digest_from_refs(
                        &left_ref,
                        &right_ref,
                        ChangeStatus::Modified,
                        Some(l_mode),
                        Some(l_mode),
                    );
                    Some(ChangedFileEntry {
                        id: FileIdentity::new(path.clone()),
                        path,
                        old_path: None,
                        similarity_pct: None,
                        status: ChangeStatus::Modified,
                        left_mode: Some(l_mode),
                        right_mode: Some(l_mode),
                        stats: None,
                        digest,
                        error: None,
                        left_ref,
                        right_ref,
                    })
                }
            }
        }
        gix::status::index_worktree::Item::DirectoryContents { entry, .. } => {
            if !include_untracked {
                return None;
            }
            if !matches!(entry.status, gix::dir::entry::Status::Untracked) {
                return None;
            }
            // Skip bare directory or nested-repo placeholders; only show files/symlinks.
            if matches!(
                entry.disk_kind,
                Some(gix::dir::entry::Kind::Directory | gix::dir::entry::Kind::Repository)
            ) {
                return None;
            }
            let path = RelPath::new(entry.rela_path.to_str_lossy());
            let disk_path = workdir.join(path.as_str());
            if fs::symlink_metadata(&disk_path).is_ok_and(|m| m.file_type().is_dir()) {
                return None;
            }
            let right_ref = SideRef::DiskFile { path: disk_path };
            let digest = digest_from_refs(&SideRef::Missing, &right_ref, ChangeStatus::Untracked, None, None);
            Some(ChangedFileEntry {
                id: FileIdentity::new(path.clone()),
                path,
                old_path: None,
                similarity_pct: None,
                status: ChangeStatus::Untracked,
                left_mode: None,
                right_mode: None,
                stats: None,
                digest,
                error: None,
                left_ref: SideRef::Missing,
                right_ref,
            })
        }
        gix::status::index_worktree::Item::Rewrite {
            source,
            dirwalk_entry,
            similarity,
            copy,
            ..
        } => {
            let path = RelPath::new(dirwalk_entry.rela_path.to_str_lossy());
            let disk_path = workdir.join(path.as_str());
            let (old_path, left_ref, l_mode) = match source {
                RewriteSource::RewriteFromIndex {
                    source_entry,
                    source_rela_path,
                    ..
                } => {
                    let m = source_entry.mode.bits();
                    (
                        Some(RelPath::new(source_rela_path.to_str_lossy())),
                        SideRef::GitBlob {
                            oid_hex: source_entry.id.to_string(),
                            is_symlink: m == 0o120000,
                        },
                        Some(m),
                    )
                }
                RewriteSource::CopyFromDirectoryEntry {
                    source_dirwalk_entry,
                    ..
                } => {
                    let old_rel = RelPath::new(source_dirwalk_entry.rela_path.to_str_lossy());
                    let old_disk = workdir.join(old_rel.as_str());
                    (Some(old_rel), SideRef::DiskFile { path: old_disk }, None)
                }
            };
            let right_ref = SideRef::DiskFile { path: disk_path };
            let status = if copy {
                ChangeStatus::Copied
            } else {
                ChangeStatus::Renamed
            };
            let similarity_pct = similarity.map(|s| s.percentage()).or(Some(100));
            let digest = digest_from_refs(&left_ref, &right_ref, status, l_mode, l_mode);
            Some(ChangedFileEntry {
                id: FileIdentity::new(path.clone()),
                path,
                old_path,
                similarity_pct,
                status,
                left_mode: l_mode,
                right_mode: l_mode,
                stats: None,
                digest,
                error: None,
                left_ref,
                right_ref,
            })
        }
    }
}

fn diff_trees_to_entries(
    repo: &gix::Repository,
    old_tree: Option<&gix::Tree<'_>>,
    new_tree: Option<&gix::Tree<'_>>,
) -> Result<Vec<ChangedFileEntry>, TargetError> {
    let changes = repo
        .diff_tree_to_tree(old_tree, new_tree, None)
        .map_err(|e| TargetError::Git(e.to_string()))?;

    let mut entries = Vec::new();
    for change in changes {
        match change {
            ChangeDetached::Addition {
                location,
                entry_mode,
                id,
                ..
            } => {
                if entry_mode.is_tree() {
                    continue;
                }
                let path = RelPath::new(location.to_str_lossy());
                let mode = u32::from(entry_mode.value());
                let right_ref = SideRef::GitBlob {
                    oid_hex: id.to_string(),
                    is_symlink: entry_mode.is_link(),
                };
                let digest =
                    digest_from_refs(&SideRef::Missing, &right_ref, ChangeStatus::Added, None, Some(mode));
                entries.push(ChangedFileEntry {
                    id: FileIdentity::new(path.clone()),
                    path,
                    old_path: None,
                    similarity_pct: None,
                    status: ChangeStatus::Added,
                    left_mode: None,
                    right_mode: Some(mode),
                    stats: None,
                    digest,
                    error: None,
                    left_ref: SideRef::Missing,
                    right_ref,
                });
            }
            ChangeDetached::Deletion {
                location,
                entry_mode,
                id,
                ..
            } => {
                if entry_mode.is_tree() {
                    continue;
                }
                let path = RelPath::new(location.to_str_lossy());
                let mode = u32::from(entry_mode.value());
                let left_ref = SideRef::GitBlob {
                    oid_hex: id.to_string(),
                    is_symlink: entry_mode.is_link(),
                };
                let digest =
                    digest_from_refs(&left_ref, &SideRef::Missing, ChangeStatus::Deleted, Some(mode), None);
                entries.push(ChangedFileEntry {
                    id: FileIdentity::new(path.clone()),
                    path,
                    old_path: None,
                    similarity_pct: None,
                    status: ChangeStatus::Deleted,
                    left_mode: Some(mode),
                    right_mode: None,
                    stats: None,
                    digest,
                    error: None,
                    left_ref,
                    right_ref: SideRef::Missing,
                });
            }
            ChangeDetached::Modification {
                location,
                previous_entry_mode,
                previous_id,
                entry_mode,
                id,
                ..
            } => {
                if entry_mode.is_tree() && previous_entry_mode.is_tree() {
                    continue;
                }
                let path = RelPath::new(location.to_str_lossy());
                let l_mode = u32::from(previous_entry_mode.value());
                let r_mode = u32::from(entry_mode.value());
                let left_ref = SideRef::GitBlob {
                    oid_hex: previous_id.to_string(),
                    is_symlink: previous_entry_mode.is_link(),
                };
                let right_ref = SideRef::GitBlob {
                    oid_hex: id.to_string(),
                    is_symlink: entry_mode.is_link(),
                };
                let status = if previous_entry_mode.is_link() != entry_mode.is_link() {
                    ChangeStatus::TypeChanged
                } else {
                    ChangeStatus::Modified
                };
                let digest =
                    digest_from_refs(&left_ref, &right_ref, status, Some(l_mode), Some(r_mode));
                entries.push(ChangedFileEntry {
                    id: FileIdentity::new(path.clone()),
                    path,
                    old_path: None,
                    similarity_pct: None,
                    status,
                    left_mode: Some(l_mode),
                    right_mode: Some(r_mode),
                    stats: None,
                    digest,
                    error: None,
                    left_ref,
                    right_ref,
                });
            }
            ChangeDetached::Rewrite {
                source_location,
                source_entry_mode,
                source_id,
                similarity,
                entry_mode,
                id,
                location,
                copy,
                ..
            } => {
                if entry_mode.is_tree() {
                    continue;
                }
                let path = RelPath::new(location.to_str_lossy());
                let old_path = Some(RelPath::new(source_location.to_str_lossy()));
                let l_mode = u32::from(source_entry_mode.value());
                let r_mode = u32::from(entry_mode.value());
                let left_ref = SideRef::GitBlob {
                    oid_hex: source_id.to_string(),
                    is_symlink: source_entry_mode.is_link(),
                };
                let right_ref = SideRef::GitBlob {
                    oid_hex: id.to_string(),
                    is_symlink: entry_mode.is_link(),
                };
                let status = if copy {
                    ChangeStatus::Copied
                } else {
                    ChangeStatus::Renamed
                };
                let similarity_pct = similarity.map(|s| s.percentage()).or(Some(100));
                let digest =
                    digest_from_refs(&left_ref, &right_ref, status, Some(l_mode), Some(r_mode));
                entries.push(ChangedFileEntry {
                    id: FileIdentity::new(path.clone()),
                    path,
                    old_path,
                    similarity_pct,
                    status,
                    left_mode: Some(l_mode),
                    right_mode: Some(r_mode),
                    stats: None,
                    digest,
                    error: None,
                    left_ref,
                    right_ref,
                });
            }
        }
    }

    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

fn resolve_commit<'a>(
    repo: &'a gix::Repository,
    spec: &str,
) -> Result<gix::Commit<'a>, TargetError> {
    let parsed = repo
        .rev_parse_single(spec)
        .map_err(|e| TargetError::InvalidRevision {
            spec: spec.to_string(),
            reason: e.to_string(),
        })?;
    let object = parsed
        .object()
        .map_err(|e| TargetError::InvalidRevision {
            spec: spec.to_string(),
            reason: e.to_string(),
        })?;
    object
        .peel_to_commit()
        .map_err(|e| TargetError::InvalidRevision {
            spec: spec.to_string(),
            reason: e.to_string(),
        })
}

fn commit_subject_and_timestamp(commit: &gix::Commit<'_>) -> (String, i64) {
    let message = commit
        .message_raw()
        .map(|m| m.to_str_lossy().into_owned())
        .unwrap_or_default();
    let subject = message.lines().next().unwrap_or("").trim().to_string();
    let timestamp = commit
        .committer()
        .ok()
        .map(|s| s.seconds())
        .or_else(|| commit.author().ok().map(|s| s.seconds()))
        .unwrap_or(0);
    (subject, timestamp)
}

fn commit_to_info(commit: &gix::Commit<'_>) -> CommitInfo {
    let id_full = commit.id.to_string();
    let short_id = id_full.chars().take(8).collect();
    let message = commit
        .message_raw()
        .map(|m| m.to_str_lossy().into_owned())
        .unwrap_or_default();
    let mut lines = message.lines();
    let subject = lines.next().unwrap_or("").trim().to_string();
    let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();

    let (author, formatted_time) = match commit.author() {
        Ok(sig) => {
            let name = sig.name.to_str_lossy().into_owned();
            let secs = sig.seconds();
            let formatted = format_unix_timestamp(secs);
            (name, formatted)
        }
        Err(_) => ("Unknown".to_string(), String::new()),
    };

    CommitInfo {
        id: id_full,
        short_id,
        subject,
        body,
        author,
        formatted_time,
    }
}

fn format_unix_timestamp(secs: i64) -> String {
    let Ok(dt) = time::OffsetDateTime::from_unix_timestamp(secs) else {
        return secs.to_string();
    };
    let fmt = time::format_description::parse_borrowed::<2>("[year]-[month]-[day] [hour]:[minute] UTC");
    match fmt {
        Ok(desc) => dt.format(&desc).unwrap_or_else(|_| secs.to_string()),
        Err(_) => secs.to_string(),
    }
}

/// Computes a deterministic [`ContentDigest`] from `SideRef`s (hashing disk files directly
/// so working-tree edits invalidate stale reviewed marks immediately per `FR-18`).
fn digest_from_refs(
    left: &SideRef,
    right: &SideRef,
    status: ChangeStatus,
    left_mode: Option<u32>,
    right_mode: Option<u32>,
) -> ContentDigest {
    let l_bytes = side_ref_fingerprint(left);
    let r_bytes = side_ref_fingerprint(right);
    ContentDigest::from_sides(
        l_bytes.as_deref(),
        r_bytes.as_deref(),
        status,
        left_mode,
        right_mode,
    )
}

fn side_ref_fingerprint(r: &SideRef) -> Option<Vec<u8>> {
    match r {
        SideRef::Missing => None,
        SideRef::GitBlob {
            oid_hex,
            is_symlink,
        } => {
            let mut v = Vec::with_capacity(oid_hex.len() + 2);
            v.push(if *is_symlink { b'L' } else { b'B' });
            v.extend_from_slice(oid_hex.as_bytes());
            Some(v)
        }
        SideRef::DiskFile { path } => match fs::read(path) {
            Ok(bytes) => Some(blake3::hash(&bytes).as_bytes().to_vec()),
            Err(_) => Some(format!("ERR:{}", path.display()).into_bytes()),
        },
        SideRef::SymlinkTarget(t) => Some(t.as_bytes().to_vec()),
        SideRef::Error(e) => Some(e.as_bytes().to_vec()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::tempdir;

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .expect("git command should run");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn snapshot_tree_digests(root: &Path) -> BTreeMap<String, Vec<u8>> {
        let mut map = BTreeMap::new();
        fn visit(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let p = entry.path();
                let meta = fs::symlink_metadata(&p).unwrap();
                let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                if meta.is_dir() {
                    visit(root, &p, out);
                } else if meta.is_file() {
                    out.insert(rel, blake3::hash(&fs::read(&p).unwrap()).as_bytes().to_vec());
                }
            }
        }
        visit(root, root, &mut map);
        map
    }

    #[test]
    fn git_pending_single_commit_and_range_step_are_strictly_read_only() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        run_git(root, &["init", "-b", "main"]);
        fs::write(root.join("a.rs"), "fn one() {}\n").unwrap();
        run_git(root, &["add", "a.rs"]);
        run_git(root, &["commit", "-m", "init: add a.rs"]);

        fs::write(root.join("a.rs"), "fn one() { /* v2 */ }\n").unwrap();
        fs::write(root.join("b.rs"), "fn two() {}\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "feat: update a.rs and add b.rs"]);

        fs::write(root.join("c.rs"), "fn three() {}\n").unwrap();
        run_git(root, &["add", "c.rs"]);
        run_git(root, &["commit", "-m", "feat: add c.rs"]);

        // Create staged, unstaged, and untracked changes.
        fs::write(root.join("b.rs"), "fn two() { /* staged */ }\n").unwrap();
        run_git(root, &["add", "b.rs"]);
        fs::write(root.join("a.rs"), "fn one() { /* unstaged */ }\n").unwrap();
        fs::write(root.join("untracked.txt"), "hello untracked\n").unwrap();

        // Capture full repo digest (including `.git/`) before inspecting (Core Invariant 1).
        let before = snapshot_tree_digests(root);

        let source = GitDiffSource::open(root).unwrap();

        // 1. Staged scope
        let staged = source
            .build_snapshot(&ComparisonTarget::GitPending {
                repo_root: root.to_path_buf(),
                scope: PendingScope::Staged,
                include_untracked: true,
            })
            .unwrap();
        assert_eq!(staged.entries.len(), 1);
        assert_eq!(staged.entries[0].path.as_str(), "b.rs");

        // 2. Unstaged scope (includes untracked)
        let unstaged = source
            .build_snapshot(&ComparisonTarget::GitPending {
                repo_root: root.to_path_buf(),
                scope: PendingScope::Unstaged,
                include_untracked: true,
            })
            .unwrap();
        let unstaged_paths: Vec<&str> = unstaged.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(unstaged_paths.contains(&"a.rs"));
        assert!(unstaged_paths.contains(&"untracked.txt"));

        // 3. AllPending scope
        let all_pending = source
            .build_snapshot(&ComparisonTarget::GitPending {
                repo_root: root.to_path_buf(),
                scope: PendingScope::AllPending,
                include_untracked: true,
            })
            .unwrap();
        assert_eq!(all_pending.entries.len(), 3);

        // 4. Single commit diff
        let single = source
            .build_snapshot(&ComparisonTarget::GitCommit {
                repo_root: root.to_path_buf(),
                rev_spec: "HEAD".to_string(),
            })
            .unwrap();
        assert_eq!(single.entries.len(), 1);
        assert_eq!(single.entries[0].path.as_str(), "c.rs");
        assert!(single.commit_context.unwrap().active_commit.unwrap().subject.contains("add c.rs"));

        // 5. Contiguous range combined vs. step-through
        let combined = source
            .build_snapshot(&ComparisonTarget::GitRange {
                repo_root: root.to_path_buf(),
                base_spec: "HEAD~2".to_string(),
                tip_spec: "HEAD".to_string(),
                semantics: RangeSemantics::TwoDot,
                view: RangeViewMode::Combined,
            })
            .unwrap();
        assert_eq!(combined.entries.len(), 3); // a.rs, b.rs, c.rs
        let ctx = combined.commit_context.unwrap();
        assert_eq!(ctx.range_commits.len(), 2);

        let step0 = source
            .build_snapshot(&ComparisonTarget::GitRange {
                repo_root: root.to_path_buf(),
                base_spec: "HEAD~2".to_string(),
                tip_spec: "HEAD".to_string(),
                semantics: RangeSemantics::TwoDot,
                view: RangeViewMode::CommitStep(0),
            })
            .unwrap();
        assert_eq!(step0.entries.len(), 2); // a.rs and b.rs in commit 1 of 2

        let step1 = source
            .build_snapshot(&ComparisonTarget::GitRange {
                repo_root: root.to_path_buf(),
                base_spec: "HEAD~2".to_string(),
                tip_spec: "HEAD".to_string(),
                semantics: RangeSemantics::TwoDot,
                view: RangeViewMode::CommitStep(1),
            })
            .unwrap();
        assert_eq!(step1.entries.len(), 1); // c.rs in commit 2 of 2

        // Load content for an entry.
        let pair = source.load_content(&step1.entries[0]);
        assert!(pair.left.is_none());
        assert_eq!(pair.right.as_deref(), Some(&b"fn three() {}\n"[..]));

        // Core Invariant 1: ZERO mutations anywhere in repo or `.git/`.
        let after = snapshot_tree_digests(root);
        assert_eq!(before, after, "GitDiffSource must never mutate repository or .git files");
    }

    #[test]
    fn git_three_dot_merge_base_and_recent_commits() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        run_git(root, &["init", "-b", "main"]);
        fs::write(root.join("base.txt"), "base\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "base commit"]);

        run_git(root, &["checkout", "-b", "feature"]);
        fs::write(root.join("feat.txt"), "feature work\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "feature commit"]);

        run_git(root, &["checkout", "main"]);
        fs::write(root.join("main_only.txt"), "main diverged\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "main diverged commit"]);

        let source = GitDiffSource::open(root).unwrap();
        let three_dot = source
            .build_snapshot(&ComparisonTarget::GitRange {
                repo_root: root.to_path_buf(),
                base_spec: "main".to_string(),
                tip_spec: "feature".to_string(),
                semantics: RangeSemantics::ThreeDot,
                view: RangeViewMode::Combined,
            })
            .unwrap();
        // Three-dot diff (`main...feature`) must only show `feat.txt`, NOT `main_only.txt`.
        assert_eq!(three_dot.entries.len(), 1);
        assert_eq!(three_dot.entries[0].path.as_str(), "feat.txt");

        let recent = source.list_recent_commits(10).unwrap();
        assert_eq!(recent.len(), 2);
        assert!(recent[0].subject.contains("main diverged"));

        // Inclusive range starting at the root commit (`<root>^..HEAD`) includes both commits.
        let root_short = &recent[1].short_id;
        let tip_short = &recent[0].short_id;
        let inclusive_from_root = source
            .build_snapshot(&ComparisonTarget::GitRange {
                repo_root: root.to_path_buf(),
                base_spec: format!("{root_short}^"),
                tip_spec: tip_short.clone(),
                semantics: RangeSemantics::TwoDot,
                view: RangeViewMode::Combined,
            })
            .unwrap();
        let ctx = inclusive_from_root.commit_context.unwrap();
        assert_eq!(ctx.range_commits.len(), 2);
        assert_eq!(inclusive_from_root.entries.len(), 2);
    }

    #[test]
    fn list_refs_handles_tags_branches_remotes_and_is_strictly_read_only() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        let run_git_at = |args: &[&str], date: &str| {
            let out = Command::new("git")
                .current_dir(root)
                .args(args)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date)
                .output()
                .expect("git command should run");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };

        run_git_at(&["init", "-b", "main"], "2026-01-01T10:00:00Z");
        fs::write(root.join("app.rs"), "fn v1() {}\n").unwrap();
        run_git_at(&["add", "."], "2026-01-01T10:00:00Z");
        run_git_at(&["commit", "-m", "init v1"], "2026-01-01T10:00:00Z");
        // Lightweight tag
        run_git_at(&["tag", "v0.1.0"], "2026-01-01T10:00:00Z");

        // Tag pointing directly to a blob (non-commit object) should be skipped safely.
        let blob_hash = String::from_utf8(
            Command::new("git")
                .current_dir(root)
                .args(["rev-parse", "HEAD:app.rs"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        run_git_at(&["tag", "blob-tag", blob_hash.trim()], "2026-01-02T10:00:00Z");

        fs::write(root.join("app.rs"), "fn v2() {}\n").unwrap();
        run_git_at(&["add", "."], "2026-02-01T10:00:00Z");
        run_git_at(&["commit", "-m", "release v2"], "2026-02-01T10:00:00Z");
        // Annotated tag with a newer tagger date and custom message
        run_git_at(
            &["tag", "-a", "v1.0.0", "-m", "Release 1.0.0\n\nFull changelog"],
            "2026-03-01T12:00:00Z",
        );

        // Local feature branch + simulated remote branch + symbolic remote HEAD
        run_git_at(&["branch", "feature/ui"], "2026-02-01T10:00:00Z");
        run_git_at(
            &["update-ref", "refs/remotes/origin/main", "HEAD"],
            "2026-02-01T10:00:00Z",
        );
        run_git_at(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            "2026-02-01T10:00:00Z",
        );

        let before = snapshot_tree_digests(root);
        let source = GitDiffSource::open(root).unwrap();
        let refs = source.list_refs().unwrap();

        // HEAD is always pinned first.
        assert_eq!(refs[0].kind, GitRefKind::Head);
        assert_eq!(refs[0].name, "HEAD");

        // Annotated tag v1.0.0 has the newest timestamp (2026-03-01) so it comes right after HEAD.
        assert_eq!(refs[1].kind, GitRefKind::Tag);
        assert_eq!(refs[1].name, "v1.0.0");
        assert!(refs[1].is_annotated);
        assert_eq!(refs[1].subject, "Release 1.0.0");

        // Lightweight tag v0.1.0 is present and non-annotated.
        let v01 = refs.iter().find(|r| r.name == "v0.1.0").unwrap();
        assert_eq!(v01.kind, GitRefKind::Tag);
        assert!(!v01.is_annotated);
        assert_eq!(v01.subject, "init v1");

        // Non-commit blob tag was skipped cleanly.
        assert!(!refs.iter().any(|r| r.name == "blob-tag"));

        // Local branches present.
        assert!(refs.iter().any(|r| r.kind == GitRefKind::LocalBranch && r.name == "main"));
        assert!(
            refs.iter()
                .any(|r| r.kind == GitRefKind::LocalBranch && r.name == "feature/ui")
        );

        // Remote branch present, symbolic origin/HEAD skipped.
        assert!(
            refs.iter()
                .any(|r| r.kind == GitRefKind::RemoteBranch && r.name == "origin/main")
        );
        assert!(!refs.iter().any(|r| r.name == "origin/HEAD"));

        // Tag-to-tag range diff (`v0.1.0..v1.0.0`) works cleanly.
        let tag_diff = source
            .build_snapshot(&ComparisonTarget::GitRange {
                repo_root: root.to_path_buf(),
                base_spec: "v0.1.0".to_string(),
                tip_spec: "v1.0.0".to_string(),
                semantics: RangeSemantics::TwoDot,
                view: RangeViewMode::Combined,
            })
            .unwrap();
        assert_eq!(tag_diff.entries.len(), 1);
        assert_eq!(tag_diff.entries[0].path.as_str(), "app.rs");

        // Core Invariant 1: strictly read-only.
        let after = snapshot_tree_digests(root);
        assert_eq!(before, after, "list_refs must never mutate repository or .git");
    }

    #[test]
    fn git_pending_detects_subdirectory_changes_and_respects_gitignore() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        run_git(root, &["init", "-b", "main"]);
        // Even if user/repo config disables untracked files, `include_untracked: true` must honor our flag.
        run_git(root, &["config", "status.showUntrackedFiles", "no"]);

        fs::write(root.join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::write(root.join("src/.gitignore"), "generated/\n").unwrap();
        fs::write(root.join("src/nested/tracked.rs"), "fn v1() {}\n").unwrap();
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-m", "init with nested tracked file and gitignores"]);

        // 1. Update tracked file in nested subdirectory.
        fs::write(root.join("src/nested/tracked.rs"), "fn v2() {}\n").unwrap();
        // 2. Add untracked file in existing tracked subdirectory.
        fs::write(root.join("src/extra.rs"), "fn extra() {}\n").unwrap();
        // 3. Add untracked files inside a brand-new multi-level untracked subdirectory.
        fs::create_dir_all(root.join("brand_new/deep/leaf")).unwrap();
        fs::write(root.join("brand_new/top.txt"), "top\n").unwrap();
        fs::write(root.join("brand_new/deep/leaf/added.rs"), "fn added() {}\n").unwrap();
        // 4. Add ignored files in root-ignored and nested-ignored subdirectories.
        fs::create_dir_all(root.join("ignored_dir/sub")).unwrap();
        fs::write(root.join("ignored_dir/sub/skip.txt"), "ignored\n").unwrap();
        fs::create_dir_all(root.join("src/generated/sub")).unwrap();
        fs::write(root.join("src/generated/sub/out.rs"), "ignored by nested gitignore\n").unwrap();
        fs::write(root.join("brand_new/deep/debug.log"), "ignored by glob\n").unwrap();

        let before = snapshot_tree_digests(root);
        let source = GitDiffSource::open(root).unwrap();

        let all_pending = source
            .build_snapshot(&ComparisonTarget::GitPending {
                repo_root: root.to_path_buf(),
                scope: PendingScope::AllPending,
                include_untracked: true,
            })
            .unwrap();
        let paths: Vec<&str> = all_pending.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "brand_new/deep/leaf/added.rs",
                "brand_new/top.txt",
                "src/extra.rs",
                "src/nested/tracked.rs",
            ]
        );

        let added = all_pending
            .entries
            .iter()
            .find(|e| e.path.as_str() == "brand_new/deep/leaf/added.rs")
            .unwrap();
        assert_eq!(added.status, ChangeStatus::Untracked);
        let pair = source.load_content(added);
        assert!(pair.left.is_none());
        assert_eq!(pair.right.as_deref(), Some(&b"fn added() {}\n"[..]));

        // With `include_untracked: false`, only the modified tracked file remains.
        let tracked_only = source
            .build_snapshot(&ComparisonTarget::GitPending {
                repo_root: root.to_path_buf(),
                scope: PendingScope::AllPending,
                include_untracked: false,
            })
            .unwrap();
        let tracked_paths: Vec<&str> = tracked_only.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(tracked_paths, vec!["src/nested/tracked.rs"]);

        let after = snapshot_tree_digests(root);
        assert_eq!(before, after, "pending snapshot must remain strictly read-only");
    }
}
