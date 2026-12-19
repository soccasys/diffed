pub mod fs;
pub mod git;

use std::path::PathBuf;

use thiserror::Error;

use crate::types::{ChangeStatus, ContentDigest, FileIdentity, LineStats, RelPath};

/// Typed errors returned when resolving or opening a comparison target.
#[derive(Debug, Error)]
pub enum TargetError {
    #[error("not a Git repository: {0}")]
    NotAGitRepo(PathBuf),
    #[error("invalid Git revision '{spec}': {reason}")]
    InvalidRevision { spec: String, reason: String },
    #[error("path does not exist: {0}")]
    PathNotFound(PathBuf),
    #[error("cannot compare a file with a directory: {left} vs {right}")]
    MismatchedPathKinds { left: PathBuf, right: PathBuf },
    #[error("Git read error: {0}")]
    Git(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Which pending working-tree / index scope to inspect in a Git repository (`FR-1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PendingScope {
    /// `HEAD` vs. working tree (including untracked non-ignored files when enabled).
    #[default]
    AllPending,
    /// Index vs. working tree (optionally including untracked non-ignored files).
    Unstaged,
    /// `HEAD` vs. index (staged changes only).
    Staged,
}

impl PendingScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::AllPending => "All Pending",
            Self::Unstaged => "Unstaged",
            Self::Staged => "Staged",
        }
    }
}

/// Standard Git range comparison semantics (`FR-2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RangeSemantics {
    /// `A..B`: direct tree diff from `A` to `B`.
    #[default]
    TwoDot,
    /// `A...B`: diff from `merge-base(A, B)` to `B`.
    ThreeDot,
}

impl RangeSemantics {
    pub fn separator(self) -> &'static str {
        match self {
            Self::TwoDot => "..",
            Self::ThreeDot => "...",
        }
    }
}

/// Combined vs. commit-by-commit inspection mode for a contiguous commit range (`FR-3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RangeViewMode {
    #[default]
    Combined,
    CommitStep(usize),
}

/// Unified comparison target covering all four v1 sources (`FR-1`–`FR-6`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComparisonTarget {
    GitPending {
        repo_root: PathBuf,
        scope: PendingScope,
        include_untracked: bool,
    },
    GitCommit {
        repo_root: PathBuf,
        rev_spec: String,
    },
    GitRange {
        repo_root: PathBuf,
        base_spec: String,
        tip_spec: String,
        semantics: RangeSemantics,
        view: RangeViewMode,
    },
    FilePair {
        left: PathBuf,
        right: PathBuf,
    },
    DirPair {
        left: PathBuf,
        right: PathBuf,
        show_identical: bool,
    },
}

impl ComparisonTarget {
    pub fn short_title(&self) -> String {
        match self {
            Self::GitPending {
                repo_root, scope, ..
            } => {
                let name = repo_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| repo_root.display().to_string());
                format!("{name} — {}", scope.label())
            }
            Self::GitCommit {
                repo_root,
                rev_spec,
            } => {
                let name = repo_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| repo_root.display().to_string());
                format!("{name} @ {rev_spec}")
            }
            Self::GitRange {
                repo_root,
                base_spec,
                tip_spec,
                semantics,
                ..
            } => {
                let name = repo_root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| repo_root.display().to_string());
                format!("{name} ({base_spec}{}{tip_spec})", semantics.separator())
            }
            Self::FilePair { left, right } => {
                let l = left
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| left.display().to_string());
                let r = right
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| right.display().to_string());
                format!("{l} ↔ {r}")
            }
            Self::DirPair { left, right, .. } => {
                let l = left
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| left.display().to_string());
                let r = right
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| right.display().to_string());
                format!("{l}/ ↔ {r}/")
            }
        }
    }

    pub fn is_single_file(&self) -> bool {
        matches!(self, Self::FilePair { .. })
    }

    pub fn repo_root(&self) -> Option<&PathBuf> {
        match self {
            Self::GitPending { repo_root, .. }
            | Self::GitCommit { repo_root, .. }
            | Self::GitRange { repo_root, .. } => Some(repo_root),
            Self::FilePair { .. } | Self::DirPair { .. } => None,
        }
    }
}

/// Metadata for a single Git commit (`FR-20`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitInfo {
    pub id: String,
    pub short_id: String,
    pub subject: String,
    pub body: String,
    pub author: String,
    pub formatted_time: String,
}

/// Classification of a Git reference surfaced in the in-app target picker (`FR-2`, `FR-6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GitRefKind {
    Head,
    Tag,
    LocalBranch,
    RemoteBranch,
}

impl GitRefKind {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Head => "HEAD",
            Self::Tag => "TAG",
            Self::LocalBranch => "BRANCH",
            Self::RemoteBranch => "REMOTE",
        }
    }
}

/// Metadata for a Git reference (`HEAD`, tag, local branch, or remote branch) peeled to its commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRefInfo {
    /// Short display name (e.g. `HEAD`, `v1.2.0`, `main`, `origin/main`).
    pub name: String,
    /// Full Git reference name (e.g. `HEAD`, `refs/tags/v1.2.0`, `refs/heads/main`).
    pub full_name: String,
    pub kind: GitRefKind,
    /// Full hex OID of the peeled target commit.
    pub target_commit_id: String,
    /// Abbreviated 8-character hex OID of the peeled target commit.
    pub short_id: String,
    /// Annotated tag summary (if present) or peeled commit subject line.
    pub subject: String,
    /// Unix timestamp in seconds (tagger date for annotated tags when present, else commit date).
    pub timestamp: i64,
    /// Human-readable UTC timestamp (`YYYY-MM-DD HH:MM UTC`).
    pub formatted_time: String,
    /// `true` when this ref points to an annotated Git tag object.
    pub is_annotated: bool,
}

/// Active commit or commit-range context header (`FR-3`, `FR-20`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitContext {
    pub headline: String,
    pub active_commit: Option<CommitInfo>,
    /// Ordered oldest-to-newest list of commits inside a contiguous range.
    pub range_commits: Vec<CommitInfo>,
    /// Present when viewing `RangeViewMode::CommitStep(idx)`.
    pub step_index: Option<usize>,
}

/// Backing reference used to lazily load one side of a file entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideRef {
    Missing,
    GitBlob { oid_hex: String, is_symlink: bool },
    DiskFile { path: PathBuf },
    SymlinkTarget(String),
    Error(String),
}

/// Manifest entry for one changed (or identical) file in a [`DiffSnapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFileEntry {
    pub id: FileIdentity,
    pub path: RelPath,
    pub old_path: Option<RelPath>,
    pub similarity_pct: Option<u8>,
    pub status: ChangeStatus,
    pub left_mode: Option<u32>,
    pub right_mode: Option<u32>,
    pub stats: Option<LineStats>,
    pub digest: ContentDigest,
    pub error: Option<String>,
    pub left_ref: SideRef,
    pub right_ref: SideRef,
}

/// Loaded content pair for one [`ChangedFileEntry`].
#[derive(Debug, Clone)]
pub struct FileContentPair {
    pub left: Option<Vec<u8>>,
    pub right: Option<Vec<u8>>,
    pub symlink: Option<(Option<String>, Option<String>)>,
    pub left_mode: Option<u32>,
    pub right_mode: Option<u32>,
    pub error: Option<String>,
}

/// Immutable read-only snapshot produced by any [`DiffSource`].
#[derive(Debug, Clone)]
pub struct DiffSnapshot {
    pub target: ComparisonTarget,
    pub title: String,
    pub commit_context: Option<CommitContext>,
    pub entries: Vec<ChangedFileEntry>,
    pub warnings: Vec<String>,
}

/// Read-only comparison source abstraction unifying Git and arbitrary file/directory diffs.
pub trait DiffSource: Send + Sync {
    fn build_snapshot(&self, target: &ComparisonTarget) -> Result<DiffSnapshot, TargetError>;
    fn load_content(&self, entry: &ChangedFileEntry) -> FileContentPair;
}

/// Parses a Git revision or range string (`A...B`, `A..B`, or single `<rev>`) into a [`ComparisonTarget`].
pub fn parse_git_spec_target(repo_root: PathBuf, spec: &str) -> ComparisonTarget {
    if let Some((base, tip)) = spec.split_once("...") {
        let base_spec = if base.is_empty() { "HEAD" } else { base }.to_string();
        let tip_spec = if tip.is_empty() { "HEAD" } else { tip }.to_string();
        ComparisonTarget::GitRange {
            repo_root,
            base_spec,
            tip_spec,
            semantics: RangeSemantics::ThreeDot,
            view: RangeViewMode::Combined,
        }
    } else if let Some((base, tip)) = spec.split_once("..") {
        let base_spec = if base.is_empty() { "HEAD" } else { base }.to_string();
        let tip_spec = if tip.is_empty() { "HEAD" } else { tip }.to_string();
        ComparisonTarget::GitRange {
            repo_root,
            base_spec,
            tip_spec,
            semantics: RangeSemantics::TwoDot,
            view: RangeViewMode::Combined,
        }
    } else {
        ComparisonTarget::GitCommit {
            repo_root,
            rev_spec: spec.to_string(),
        }
    }
}

/// Convenience helper dispatching any [`ComparisonTarget`] to the matching read-only [`DiffSource`].
pub fn open_source_for_target(target: &ComparisonTarget) -> Result<Box<dyn DiffSource>, TargetError> {
    match target {
        ComparisonTarget::GitPending { repo_root, .. }
        | ComparisonTarget::GitCommit { repo_root, .. }
        | ComparisonTarget::GitRange { repo_root, .. } => {
            Ok(Box::new(git::GitDiffSource::open(repo_root)?))
        }
        ComparisonTarget::FilePair { .. } | ComparisonTarget::DirPair { .. } => {
            Ok(Box::new(fs::FsDiffSource))
        }
    }
}
