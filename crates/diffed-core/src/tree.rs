use std::collections::{BTreeMap, HashSet};

use crate::review::{FileReviewStatus, ReviewState};
use crate::source::ChangedFileEntry;
use crate::types::ChangeStatus;

/// One flattened visible row in the sidebar file tree, ready for virtualized rendering (`FR-13`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileTreeRow {
    Dir {
        /// Canonical forward-slash directory path (key for expand/collapse state).
        path: String,
        /// Compacted display segment (e.g. `crates/diffed-core/src`).
        label: String,
        /// Optional moved-directory annotation (e.g. `old_dir → new_dir` or `← legacy/dir`).
        renamed_hint: Option<String>,
        /// Indentation depth (0 = top level).
        depth: usize,
        /// Whether this directory is currently collapsed.
        collapsed: bool,
        /// True if every changed descendant file inside this directory was deleted.
        all_deleted: bool,
        /// True if every changed descendant file inside this directory was renamed/copied.
        all_renamed: bool,
        /// Aggregated review rollup across all descendant files (`ChangedSinceReviewed` > `Unreviewed` > `Reviewed`).
        review_status: FileReviewStatus,
        reviewed_count: usize,
        total_count: usize,
    },
    File {
        /// Index into the input `entries` slice passed to [`build_file_tree`].
        entry_index: usize,
        /// File display label (e.g. `git.rs` or `old.rs → new.rs` for same-directory renames).
        label: String,
        /// Optional origin hint for cross-directory single-file renames (e.g. `← old/dir`).
        origin_hint: Option<String>,
        /// Indentation depth (0 = top-level file).
        depth: usize,
    },
}

#[derive(Default)]
struct RawDir {
    subdirs: BTreeMap<String, RawDir>,
    /// Indices into the input `entries` slice.
    files: Vec<usize>,
}

struct CompactDir {
    path: String,
    label: String,
    subdirs: Vec<CompactDir>,
    files: Vec<usize>,
    renamed_from: Option<String>,
    all_deleted: bool,
    all_renamed: bool,
    review_status: FileReviewStatus,
    reviewed_count: usize,
    total_count: usize,
}

/// Builds a flattened, compacted directory tree from `entries` (`FR-13`).
///
/// - Collapses single-child directory chains (`a/b/c`) into one row.
/// - Detects whole-directory renames (2+ files moved from the same old directory prefix)
///   and annotates the folder row cleanly while avoiding duplicate entries.
/// - Marks wholly-deleted subtrees (`all_deleted = true`) and computes per-directory
///   review rollups (`Reviewed` / `ChangedSinceReviewed` / `Unreviewed`).
/// - Sorts directories before files lexicographically at every level.
/// - When `force_expand` is `true` (e.g., while filtering by path), ignores `collapsed_dirs`
///   so matching files are never hidden.
pub fn build_file_tree(
    entries: &[&ChangedFileEntry],
    review_state: &ReviewState,
    collapsed_dirs: &HashSet<String>,
    force_expand: bool,
) -> Vec<FileTreeRow> {
    let mut root = RawDir::default();

    for (idx, entry) in entries.iter().enumerate() {
        let mut parts: Vec<&str> = entry.path.as_str().split('/').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            root.files.push(idx);
            continue;
        }
        parts.pop(); // drop file name
        let mut cur = &mut root;
        for dir_seg in parts {
            cur = cur.subdirs.entry(dir_seg.to_string()).or_default();
        }
        cur.files.push(idx);
    }

    let mut top_dirs = Vec::new();
    for (name, child) in root.subdirs {
        top_dirs.push(compact_dir(name.clone(), name, child, entries, review_state, false));
    }

    let mut top_files = root.files;
    top_files.sort_by(|&a, &b| entries[a].path.cmp(&entries[b].path));

    let mut rows = Vec::new();
    for dir in &top_dirs {
        flatten_dir(dir, 0, entries, collapsed_dirs, force_expand, false, &mut rows);
    }
    for &entry_index in &top_files {
        let (label, origin_hint) = format_file_label(entries[entry_index], false);
        rows.push(FileTreeRow::File {
            entry_index,
            label,
            origin_hint,
            depth: 0,
        });
    }

    rows
}

/// Returns the canonical visual traversal order of `entries` indices (directories before files,
/// matching the tree layout) so keyboard `[`/`]` and `Mark Reviewed →` auto-advance match the
/// sidebar order even when some directories are collapsed.
pub fn tree_file_order(entries: &[&ChangedFileEntry], review_state: &ReviewState) -> Vec<usize> {
    let empty_collapsed = HashSet::new();
    build_file_tree(entries, review_state, &empty_collapsed, true)
        .into_iter()
        .filter_map(|row| match row {
            FileTreeRow::File { entry_index, .. } => Some(entry_index),
            FileTreeRow::Dir { .. } => None,
        })
        .collect()
}

/// Returns every ancestor directory path of `rel_path` (including compacted paths when checked
/// against `collapsed_dirs`), useful for auto-expanding collapsed folders when navigating to a file.
pub fn ancestor_dir_prefixes(rel_path: &str) -> Vec<String> {
    let parts: Vec<&str> = rel_path.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 1 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(parts.len() - 1);
    let mut acc = String::new();
    for part in &parts[..parts.len() - 1] {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        out.push(acc.clone());
    }
    out
}

fn compact_dir(
    mut path: String,
    mut label: String,
    mut raw: RawDir,
    entries: &[&ChangedFileEntry],
    review_state: &ReviewState,
    ancestor_renamed: bool,
) -> CompactDir {
    // Collapse single-child directory chains (`a` -> `b` -> `c` becomes `a/b/c`).
    while raw.files.is_empty() && raw.subdirs.len() == 1 {
        let (child_name, child_dir) = raw.subdirs.into_iter().next().unwrap();
        path.push('/');
        path.push_str(&child_name);
        label.push('/');
        label.push_str(&child_name);
        raw = child_dir;
    }

    let mut descendants = Vec::new();
    collect_raw_descendants(&raw, &mut descendants);

    let renamed_from = if !ancestor_renamed {
        detect_directory_rename(&path, &descendants, entries)
    } else {
        None
    };
    let child_ancestor_renamed = ancestor_renamed || renamed_from.is_some();

    let mut subdirs = Vec::with_capacity(raw.subdirs.len());
    for (child_name, child_raw) in raw.subdirs {
        let child_path = format!("{path}/{child_name}");
        subdirs.push(compact_dir(
            child_path,
            child_name,
            child_raw,
            entries,
            review_state,
            child_ancestor_renamed,
        ));
    }

    let mut files = raw.files;
    files.sort_by(|&a, &b| entries[a].path.file_name().cmp(entries[b].path.file_name()));

    let mut total_count = 0usize;
    let mut reviewed_count = 0usize;
    let mut any_stale = false;
    let mut all_deleted = !descendants.is_empty();
    let mut all_renamed = !descendants.is_empty();

    for &idx in &descendants {
        let entry = entries[idx];
        total_count += 1;
        if entry.status != ChangeStatus::Deleted {
            all_deleted = false;
        }
        if !matches!(entry.status, ChangeStatus::Renamed | ChangeStatus::Copied) {
            all_renamed = false;
        }
        match review_state.status(&entry.id) {
            FileReviewStatus::Reviewed => reviewed_count += 1,
            FileReviewStatus::ChangedSinceReviewed => any_stale = true,
            FileReviewStatus::Unreviewed => {}
        }
    }

    let review_status = if any_stale {
        FileReviewStatus::ChangedSinceReviewed
    } else if total_count > 0 && reviewed_count == total_count {
        FileReviewStatus::Reviewed
    } else {
        FileReviewStatus::Unreviewed
    };

    CompactDir {
        path,
        label,
        subdirs,
        files,
        renamed_from,
        all_deleted,
        all_renamed,
        review_status,
        reviewed_count,
        total_count,
    }
}

fn collect_raw_descendants(raw: &RawDir, out: &mut Vec<usize>) {
    out.extend_from_slice(&raw.files);
    for child in raw.subdirs.values() {
        collect_raw_descendants(child, out);
    }
}

/// Detects a whole-directory move/rename: requires at least 2 descendant files, all of which
/// are `Renamed` from the exact same old directory prefix (`old_dir/<rel>` -> `dir_path/<rel>`).
fn detect_directory_rename(
    dir_path: &str,
    descendants: &[usize],
    entries: &[&ChangedFileEntry],
) -> Option<String> {
    if descendants.len() < 2 {
        return None;
    }
    let dir_prefix = format!("{dir_path}/");
    let mut inferred_old_dir: Option<String> = None;

    for &idx in descendants {
        let entry = entries[idx];
        if entry.status != ChangeStatus::Renamed {
            return None;
        }
        let old = entry.old_path.as_ref()?.as_str();
        let rel_suffix = entry.path.as_str().strip_prefix(&dir_prefix)?;
        let expected_tail = format!("/{rel_suffix}");
        let old_dir = if let Some(prefix) = old.strip_suffix(&expected_tail) {
            prefix.to_string()
        } else if old == rel_suffix {
            String::new()
        } else {
            return None;
        };
        if old_dir == dir_path {
            return None;
        }
        match &inferred_old_dir {
            None => inferred_old_dir = Some(old_dir),
            Some(prev) if prev == &old_dir => {}
            Some(_) => return None,
        }
    }

    let old_dir = inferred_old_dir?;
    if old_dir.is_empty() {
        Some("← <root>".to_string())
    } else {
        // If old and new share the same parent directory, show concise `old_leaf → new_leaf`.
        let new_parent = dir_path.rsplit_once('/').map(|(p, _)| p);
        let old_parent = old_dir.rsplit_once('/').map(|(p, _)| p);
        if new_parent == old_parent {
            let old_leaf = old_dir.rsplit('/').next().unwrap_or(&old_dir);
            Some(format!("← {old_leaf}"))
        } else {
            Some(format!("← {old_dir}"))
        }
    }
}

fn flatten_dir(
    dir: &CompactDir,
    depth: usize,
    entries: &[&ChangedFileEntry],
    collapsed_dirs: &HashSet<String>,
    force_expand: bool,
    inherited_dir_rename: bool,
    out: &mut Vec<FileTreeRow>,
) {
    let collapsed = !force_expand && collapsed_dirs.contains(&dir.path);
    out.push(FileTreeRow::Dir {
        path: dir.path.clone(),
        label: dir.label.clone(),
        renamed_hint: dir.renamed_from.clone(),
        depth,
        collapsed,
        all_deleted: dir.all_deleted,
        all_renamed: dir.all_renamed,
        review_status: dir.review_status,
        reviewed_count: dir.reviewed_count,
        total_count: dir.total_count,
    });

    if collapsed {
        return;
    }

    let child_dir_renamed = inherited_dir_rename || dir.renamed_from.is_some();
    for sub in &dir.subdirs {
        flatten_dir(
            sub,
            depth + 1,
            entries,
            collapsed_dirs,
            force_expand,
            child_dir_renamed,
            out,
        );
    }

    for &entry_index in &dir.files {
        let (label, origin_hint) = format_file_label(entries[entry_index], child_dir_renamed);
        out.push(FileTreeRow::File {
            entry_index,
            label,
            origin_hint,
            depth: depth + 1,
        });
    }
}

fn format_file_label(entry: &ChangedFileEntry, under_renamed_dir: bool) -> (String, Option<String>) {
    let new_name = entry.path.file_name().to_string();
    let Some(old) = &entry.old_path else {
        return (new_name, None);
    };

    let new_dir = entry.path.as_str().rsplit_once('/').map(|(d, _)| d);
    let old_dir = old.as_str().rsplit_once('/').map(|(d, _)| d);
    let old_name = old.file_name();

    if new_dir == old_dir {
        // Same-directory rename: `old.rs → new.rs`
        (format!("{old_name} → {new_name}"), None)
    } else if under_renamed_dir && old_name == new_name {
        // Parent folder already shows the directory move; keep child file label uncluttered.
        (new_name, None)
    } else if old_name == new_name {
        // Single file moved from another directory without renaming filename.
        let from_dir = old_dir.unwrap_or("<root>");
        (new_name, Some(format!("← {from_dir}")))
    } else {
        // Moved across directories AND renamed filename.
        (new_name, Some(format!("← {}", old.as_str())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SideRef;
    use crate::types::{ContentDigest, FileIdentity, RelPath};

    fn make_entry(path: &str, old_path: Option<&str>, status: ChangeStatus) -> ChangedFileEntry {
        let rel = RelPath::new(path);
        ChangedFileEntry {
            id: FileIdentity::new(rel.clone()),
            path: rel,
            old_path: old_path.map(RelPath::new),
            similarity_pct: old_path.map(|_| 100),
            status,
            left_mode: None,
            right_mode: None,
            stats: None,
            digest: ContentDigest::from_sides(Some(path.as_bytes()), Some(b"x"), status, None, None),
            error: None,
            left_ref: SideRef::Missing,
            right_ref: SideRef::Missing,
        }
    }

    #[test]
    fn compacts_single_child_directories_and_rolls_up_review_and_deletions() {
        let e1 = make_entry("crates/core/src/a.rs", None, ChangeStatus::Modified);
        let e2 = make_entry("crates/core/src/b.rs", None, ChangeStatus::Modified);
        let e3 = make_entry("old_removed/x.rs", None, ChangeStatus::Deleted);
        let e4 = make_entry("README.md", None, ChangeStatus::Modified);
        let entries: Vec<&ChangedFileEntry> = vec![&e1, &e2, &e3, &e4];

        let mut review = ReviewState::new();
        review.mark_reviewed(e1.id.clone(), e1.digest);
        review.mark_reviewed(e2.id.clone(), e2.digest);

        let rows = build_file_tree(&entries, &review, &HashSet::new(), false);

        // Expect: `crates/core/src` (compacted, Reviewed 2/2), `a.rs`, `b.rs`,
        // `old_removed` (all_deleted = true), `x.rs`, then top-level `README.md`.
        assert!(matches!(
            &rows[0],
            FileTreeRow::Dir {
                path,
                label,
                depth: 0,
                all_deleted: false,
                review_status: FileReviewStatus::Reviewed,
                reviewed_count: 2,
                total_count: 2,
                ..
            } if path == "crates/core/src" && label == "crates/core/src"
        ));
        assert!(matches!(&rows[1], FileTreeRow::File { label, depth: 1, .. } if label == "a.rs"));
        assert!(matches!(&rows[2], FileTreeRow::File { label, depth: 1, .. } if label == "b.rs"));
        assert!(matches!(
            &rows[3],
            FileTreeRow::Dir {
                label,
                all_deleted: true,
                ..
            } if label == "old_removed"
        ));
        assert!(matches!(&rows[5], FileTreeRow::File { label, depth: 0, .. } if label == "README.md"));
    }

    #[test]
    fn detects_moved_directory_and_formats_single_file_renames_cleanly() {
        let m1 = make_entry("crates/new_pkg/a.rs", Some("crates/old_pkg/a.rs"), ChangeStatus::Renamed);
        let m2 = make_entry("crates/new_pkg/b.rs", Some("crates/old_pkg/b.rs"), ChangeStatus::Renamed);
        let same_dir = make_entry("src/new_name.rs", Some("src/old_name.rs"), ChangeStatus::Renamed);
        let cross_single = make_entry("lib/moved.rs", Some("other/moved.rs"), ChangeStatus::Renamed);
        let entries: Vec<&ChangedFileEntry> = vec![&m1, &m2, &same_dir, &cross_single];

        let rows = build_file_tree(&entries, &ReviewState::new(), &HashSet::new(), false);

        // `crates/new_pkg` has 2 files both moved from `crates/old_pkg` -> folder annotated `← old_pkg`.
        assert!(matches!(
            &rows[0],
            FileTreeRow::Dir {
                label,
                renamed_hint: Some(hint),
                all_renamed: true,
                ..
            } if label == "crates/new_pkg" && hint == "← old_pkg"
        ));
        // Child files inside annotated moved dir stay uncluttered (`a.rs`, `origin_hint: None`).
        assert!(matches!(
            &rows[1],
            FileTreeRow::File {
                label,
                origin_hint: None,
                ..
            } if label == "a.rs"
        ));

        // Single moved file under `lib` keeps `lib` normal and puts `← other` on the file row.
        let lib_dir = rows.iter().find(|r| matches!(r, FileTreeRow::Dir { label, .. } if label == "lib")).unwrap();
        assert!(matches!(lib_dir, FileTreeRow::Dir { renamed_hint: None, .. }));
        let moved_file = rows.iter().find(|r| matches!(r, FileTreeRow::File { label, .. } if label == "moved.rs")).unwrap();
        assert!(matches!(
            moved_file,
            FileTreeRow::File {
                origin_hint: Some(h),
                ..
            } if h == "← other"
        ));

        // Same-directory rename displays `old_name.rs → new_name.rs`.
        assert!(rows.iter().any(|r| matches!(
            r,
            FileTreeRow::File {
                label,
                origin_hint: None,
                ..
            } if label == "old_name.rs → new_name.rs"
        )));
    }

    #[test]
    fn collapse_hides_children_unless_force_expand_is_active() {
        let e1 = make_entry("src/a.rs", None, ChangeStatus::Modified);
        let e2 = make_entry("src/b.rs", None, ChangeStatus::Modified);
        let entries: Vec<&ChangedFileEntry> = vec![&e1, &e2];

        let mut collapsed = HashSet::new();
        collapsed.insert("src".to_string());

        let collapsed_rows = build_file_tree(&entries, &ReviewState::new(), &collapsed, false);
        assert_eq!(collapsed_rows.len(), 1);
        assert!(matches!(&collapsed_rows[0], FileTreeRow::Dir { collapsed: true, .. }));

        let forced_rows = build_file_tree(&entries, &ReviewState::new(), &collapsed, true);
        assert_eq!(forced_rows.len(), 3);
    }
}
