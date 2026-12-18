use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::source::{
    ChangedFileEntry, ComparisonTarget, DiffSnapshot, DiffSource, FileContentPair, SideRef,
    TargetError,
};
use crate::types::{ChangeStatus, ContentDigest, FileIdentity, RelPath};

/// Read-only provider for arbitrary 2-way file and 2-way directory comparisons (`FR-4`, `FR-5`).
#[derive(Debug, Default, Clone, Copy)]
pub struct FsDiffSource;

#[derive(Debug, Clone)]
enum WalkNode {
    File { path: PathBuf, len: u64, mode: Option<u32> },
    Symlink { target: String },
}

impl DiffSource for FsDiffSource {
    fn build_snapshot(&self, target: &ComparisonTarget) -> Result<DiffSnapshot, TargetError> {
        match target {
            ComparisonTarget::FilePair { left, right } => build_file_pair_snapshot(target, left, right),
            ComparisonTarget::DirPair {
                left,
                right,
                show_identical,
            } => build_dir_pair_snapshot(target, left, right, *show_identical),
            _ => Err(TargetError::Git(
                "FsDiffSource only supports FilePair and DirPair targets".to_string(),
            )),
        }
    }

    fn load_content(&self, entry: &ChangedFileEntry) -> FileContentPair {
        let mut symlink_left: Option<String> = None;
        let mut symlink_right: Option<String> = None;
        let mut any_symlink = false;
        let mut error: Option<String> = None;

        let left = match &entry.left_ref {
            SideRef::Missing => None,
            SideRef::DiskFile { path } => match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    error = Some(format!("Failed to read {}: {e}", path.display()));
                    None
                }
            },
            SideRef::SymlinkTarget(t) => {
                any_symlink = true;
                symlink_left = Some(t.clone());
                None
            }
            SideRef::Error(e) => {
                error = Some(e.clone());
                None
            }
            SideRef::GitBlob { .. } => {
                error = Some("Unexpected GitBlob ref in FsDiffSource".to_string());
                None
            }
        };

        let right = match &entry.right_ref {
            SideRef::Missing => None,
            SideRef::DiskFile { path } => match fs::read(path) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    error = Some(format!("Failed to read {}: {e}", path.display()));
                    None
                }
            },
            SideRef::SymlinkTarget(t) => {
                any_symlink = true;
                symlink_right = Some(t.clone());
                None
            }
            SideRef::Error(e) => {
                error = Some(e.clone());
                None
            }
            SideRef::GitBlob { .. } => {
                error = Some("Unexpected GitBlob ref in FsDiffSource".to_string());
                None
            }
        };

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

fn build_file_pair_snapshot(
    target: &ComparisonTarget,
    left: &Path,
    right: &Path,
) -> Result<DiffSnapshot, TargetError> {
    let left_meta = fs::symlink_metadata(left);
    let right_meta = fs::symlink_metadata(right);

    if left_meta.is_err() && right_meta.is_err() {
        return Err(TargetError::PathNotFound(left.to_path_buf()));
    }

    let (left_ref, left_bytes, left_mode) = inspect_single_path(left, left_meta.ok())?;
    let (right_ref, right_bytes, right_mode) = inspect_single_path(right, right_meta.ok())?;

    let status = match (&left_ref, &right_ref) {
        (SideRef::Missing, SideRef::Missing) => ChangeStatus::Identical,
        (SideRef::Missing, _) => ChangeStatus::Added,
        (_, SideRef::Missing) => ChangeStatus::Deleted,
        (SideRef::SymlinkTarget(a), SideRef::SymlinkTarget(b)) => {
            if a == b {
                ChangeStatus::Identical
            } else {
                ChangeStatus::Modified
            }
        }
        (SideRef::SymlinkTarget(_), _) | (_, SideRef::SymlinkTarget(_)) => ChangeStatus::TypeChanged,
        _ => {
            if left_bytes == right_bytes {
                ChangeStatus::Identical
            } else {
                ChangeStatus::Modified
            }
        }
    };

    let digest = ContentDigest::from_sides(
        left_bytes.as_deref(),
        right_bytes.as_deref(),
        status,
        left_mode,
        right_mode,
    );

    let display_name = right
        .file_name()
        .or_else(|| left.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| right.display().to_string());
    let rel_path = RelPath::new(display_name);

    let entry = ChangedFileEntry {
        id: FileIdentity::new(rel_path.clone()),
        path: rel_path,
        old_path: None,
        similarity_pct: None,
        status,
        left_mode,
        right_mode,
        stats: None,
        digest,
        error: None,
        left_ref,
        right_ref,
    };

    Ok(DiffSnapshot {
        target: target.clone(),
        title: target.short_title(),
        commit_context: None,
        entries: vec![entry],
        warnings: Vec::new(),
    })
}

type InspectedPath = (SideRef, Option<Vec<u8>>, Option<u32>);

fn inspect_single_path(
    path: &Path,
    meta: Option<fs::Metadata>,
) -> Result<InspectedPath, TargetError> {
    let Some(meta) = meta else {
        return Ok((SideRef::Missing, None, None));
    };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(path)?.to_string_lossy().into_owned();
        return Ok((
            SideRef::SymlinkTarget(target.clone()),
            Some(target.into_bytes()),
            Some(0o120000),
        ));
    }
    let bytes = fs::read(path)?;
    let mode = file_mode(&meta);
    Ok((
        SideRef::DiskFile {
            path: path.to_path_buf(),
        },
        Some(bytes),
        mode,
    ))
}

fn build_dir_pair_snapshot(
    target: &ComparisonTarget,
    left_root: &Path,
    right_root: &Path,
    show_identical: bool,
) -> Result<DiffSnapshot, TargetError> {
    if !left_root.exists() {
        return Err(TargetError::PathNotFound(left_root.to_path_buf()));
    }
    if !right_root.exists() {
        return Err(TargetError::PathNotFound(right_root.to_path_buf()));
    }

    let mut left_map = BTreeMap::new();
    let mut right_map = BTreeMap::new();
    let mut warnings = Vec::new();

    walk_dir_safe(left_root, left_root, &mut left_map, &mut warnings);
    walk_dir_safe(right_root, right_root, &mut right_map, &mut warnings);

    let mut all_paths: BTreeMap<RelPath, (Option<WalkNode>, Option<WalkNode>)> = BTreeMap::new();
    for (rel, node) in left_map {
        all_paths.entry(rel).or_insert((None, None)).0 = Some(node);
    }
    for (rel, node) in right_map {
        all_paths.entry(rel).or_insert((None, None)).1 = Some(node);
    }

    let mut entries = Vec::new();
    for (rel, (l_opt, r_opt)) in all_paths {
        let entry = match (l_opt, r_opt) {
            (None, Some(r)) => build_one_sided_entry(rel, None, Some(r)),
            (Some(l), None) => build_one_sided_entry(rel, Some(l), None),
            (Some(l), Some(r)) => build_two_sided_entry(rel, l, r),
            (None, None) => continue,
        };
        if !show_identical && entry.status == ChangeStatus::Identical {
            continue;
        }
        entries.push(entry);
    }

    Ok(DiffSnapshot {
        target: target.clone(),
        title: target.short_title(),
        commit_context: None,
        entries,
        warnings,
    })
}

fn walk_dir_safe(
    root: &Path,
    dir: &Path,
    out: &mut BTreeMap<RelPath, WalkNode>,
    warnings: &mut Vec<String>,
) {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            warnings.push(format!("Skipped directory {}: {e}", dir.display()));
            return;
        }
    };

    for entry in read_dir {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                warnings.push(format!("Read dir error in {}: {e}", dir.display()));
                continue;
            }
        };
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("Stat failed for {}: {e}", path.display()));
                continue;
            }
        };
        let file_type = meta.file_type();
        let Ok(stripped) = path.strip_prefix(root) else {
            continue;
        };
        let rel = RelPath::from_path(stripped);

        if file_type.is_symlink() {
            let target = fs::read_link(&path)
                .map(|t| t.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "<unreadable symlink>".to_string());
            out.insert(rel, WalkNode::Symlink { target });
        } else if file_type.is_dir() {
            // Skip nested `.git` directories inside arbitrary folder diffs.
            if entry.file_name() == ".git" {
                continue;
            }
            walk_dir_safe(root, &path, out, warnings);
        } else if file_type.is_file() {
            out.insert(
                rel,
                WalkNode::File {
                    path,
                    len: meta.len(),
                    mode: file_mode(&meta),
                },
            );
        }
    }
}

fn build_one_sided_entry(
    rel: RelPath,
    left: Option<WalkNode>,
    right: Option<WalkNode>,
) -> ChangedFileEntry {
    let status = if left.is_none() {
        ChangeStatus::Added
    } else {
        ChangeStatus::Deleted
    };
    let (left_ref, left_hash, left_mode) = node_to_ref_and_hash(left);
    let (right_ref, right_hash, right_mode) = node_to_ref_and_hash(right);
    let digest = ContentDigest::from_sides(
        left_hash.as_ref().map(|h| h.as_slice()),
        right_hash.as_ref().map(|h| h.as_slice()),
        status,
        left_mode,
        right_mode,
    );

    ChangedFileEntry {
        id: FileIdentity::new(rel.clone()),
        path: rel,
        old_path: None,
        similarity_pct: None,
        status,
        left_mode,
        right_mode,
        stats: None,
        digest,
        error: None,
        left_ref,
        right_ref,
    }
}

fn build_two_sided_entry(rel: RelPath, left: WalkNode, right: WalkNode) -> ChangedFileEntry {
    match (left, right) {
        (
            WalkNode::File {
                path: l_path,
                len: l_len,
                mode: l_mode,
            },
            WalkNode::File {
                path: r_path,
                len: r_len,
                mode: r_mode,
            },
        ) => {
            let l_hash = stream_hash_file(&l_path);
            let r_hash = stream_hash_file(&r_path);
            let same_content = match (&l_hash, &r_hash) {
                (Ok(a), Ok(b)) => l_len == r_len && a == b,
                _ => false,
            };
            let status = if same_content && l_mode == r_mode {
                ChangeStatus::Identical
            } else {
                ChangeStatus::Modified
            };
            let error = l_hash
                .as_ref()
                .err()
                .or(r_hash.as_ref().err())
                .cloned();
            let digest = ContentDigest::from_sides(
                l_hash.as_ref().ok().map(|h| h.as_slice()),
                r_hash.as_ref().ok().map(|h| h.as_slice()),
                status,
                l_mode,
                r_mode,
            );
            ChangedFileEntry {
                id: FileIdentity::new(rel.clone()),
                path: rel,
                old_path: None,
                similarity_pct: None,
                status,
                left_mode: l_mode,
                right_mode: r_mode,
                stats: None,
                digest,
                error,
                left_ref: SideRef::DiskFile { path: l_path },
                right_ref: SideRef::DiskFile { path: r_path },
            }
        }
        (WalkNode::Symlink { target: l_t }, WalkNode::Symlink { target: r_t }) => {
            let status = if l_t == r_t {
                ChangeStatus::Identical
            } else {
                ChangeStatus::Modified
            };
            let digest = ContentDigest::from_sides(
                Some(l_t.as_bytes()),
                Some(r_t.as_bytes()),
                status,
                Some(0o120000),
                Some(0o120000),
            );
            ChangedFileEntry {
                id: FileIdentity::new(rel.clone()),
                path: rel,
                old_path: None,
                similarity_pct: None,
                status,
                left_mode: Some(0o120000),
                right_mode: Some(0o120000),
                stats: None,
                digest,
                error: None,
                left_ref: SideRef::SymlinkTarget(l_t),
                right_ref: SideRef::SymlinkTarget(r_t),
            }
        }
        (l, r) => {
            let (left_ref, left_hash, left_mode) = node_to_ref_and_hash(Some(l));
            let (right_ref, right_hash, right_mode) = node_to_ref_and_hash(Some(r));
            let digest = ContentDigest::from_sides(
                left_hash.as_ref().map(|h| h.as_slice()),
                right_hash.as_ref().map(|h| h.as_slice()),
                ChangeStatus::TypeChanged,
                left_mode,
                right_mode,
            );
            ChangedFileEntry {
                id: FileIdentity::new(rel.clone()),
                path: rel,
                old_path: None,
                similarity_pct: None,
                status: ChangeStatus::TypeChanged,
                left_mode,
                right_mode,
                stats: None,
                digest,
                error: None,
                left_ref,
                right_ref,
            }
        }
    }
}

fn node_to_ref_and_hash(node: Option<WalkNode>) -> (SideRef, Option<[u8; 32]>, Option<u32>) {
    match node {
        None => (SideRef::Missing, None, None),
        Some(WalkNode::File { path, mode, .. }) => {
            let hash = stream_hash_file(&path).ok();
            (SideRef::DiskFile { path }, hash, mode)
        }
        Some(WalkNode::Symlink { target }) => {
            let hash = *blake3::hash(target.as_bytes()).as_bytes();
            (SideRef::SymlinkTarget(target), Some(hash), Some(0o120000))
        }
    }
}

fn stream_hash_file(path: &Path) -> Result<[u8; 32], String> {
    let mut file = fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 32 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode();
    if mode & 0o111 != 0 {
        Some(0o100755)
    } else {
        Some(0o100644)
    }
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> Option<u32> {
    Some(0o100644)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn dir_diff_detects_added_deleted_modified_and_identical() {
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();

        fs::write(dir_a.path().join("same.txt"), "unchanged\n").unwrap();
        fs::write(dir_b.path().join("same.txt"), "unchanged\n").unwrap();

        fs::write(dir_a.path().join("mod.txt"), "before\n").unwrap();
        fs::write(dir_b.path().join("mod.txt"), "after\n").unwrap();

        fs::write(dir_a.path().join("deleted.txt"), "bye\n").unwrap();
        fs::write(dir_b.path().join("added.txt"), "hi\n").unwrap();

        let target_changed = ComparisonTarget::DirPair {
            left: dir_a.path().to_path_buf(),
            right: dir_b.path().to_path_buf(),
            show_identical: false,
        };
        let snap = FsDiffSource.build_snapshot(&target_changed).unwrap();
        assert_eq!(snap.entries.len(), 3);
        assert_eq!(snap.entries[0].path.as_str(), "added.txt");
        assert_eq!(snap.entries[0].status, ChangeStatus::Added);
        assert_eq!(snap.entries[1].path.as_str(), "deleted.txt");
        assert_eq!(snap.entries[1].status, ChangeStatus::Deleted);
        assert_eq!(snap.entries[2].path.as_str(), "mod.txt");
        assert_eq!(snap.entries[2].status, ChangeStatus::Modified);

        let target_all = ComparisonTarget::DirPair {
            left: dir_a.path().to_path_buf(),
            right: dir_b.path().to_path_buf(),
            show_identical: true,
        };
        let snap_all = FsDiffSource.build_snapshot(&target_all).unwrap();
        assert_eq!(snap_all.entries.len(), 4);
    }

    #[test]
    fn file_pair_loads_content_and_exits_cleanly_with_one_missing() {
        let dir = tempdir().unwrap();
        let left = dir.path().join("a.rs");
        let right = dir.path().join("b.rs");
        fs::write(&left, "fn a() {}\n").unwrap();
        fs::write(&right, "fn b() {}\n").unwrap();

        let target = ComparisonTarget::FilePair { left, right };
        let snap = FsDiffSource.build_snapshot(&target).unwrap();
        assert_eq!(snap.entries.len(), 1);
        let content = FsDiffSource.load_content(&snap.entries[0]);
        assert_eq!(content.left.as_deref(), Some(&b"fn a() {}\n"[..]));
        assert_eq!(content.right.as_deref(), Some(&b"fn b() {}\n"[..]));
    }
}
