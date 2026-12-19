//! Headless domain engine for `diffed`.
//!
//! Strictly free of GUI or display-server dependencies so all diffing,
//! alignment, highlighting, Git inspection, directory walking, and review-state
//! logic runs deterministically in headless CI.

pub mod context;
pub mod diff;
pub mod fold;
pub mod highlight;
pub mod image;
pub mod review;
pub mod search;
pub mod source;
pub mod tree;
pub mod types;
pub mod watcher;

pub use context::fold_context_header;
pub use diff::{
    AlignedRow, AlignedRowKind, BinaryDiffSummary, DiffHunk, DiffWarnings, FileDiffBody,
    OverviewBand, SideLine, SourceLine, TextDiff, compute_file_diff, compute_file_diff_with_path,
    compute_intraline_spans, compute_intraline_spans_bounded, is_likely_binary, split_lines,
};
pub use fold::{DisplayRow, FoldProjection, FoldSegment};
pub use highlight::{
    HighlightedDiff, RgbColor, SearchSpan, StyledRun, SyntaxSpan, ThemeKind, highlight_text_diff,
    highlight_text_diff_cancellable, merge_styled_runs, warm_syntax_assets,
};
pub use image::{
    IMAGE_PANE_PADDING, IMAGE_ZOOM_STEP, ImageBackdrop, ImageDiffData, ImageDimensions,
    ImageFormatKind, ImagePairClassification, ImageSide, ImageSideData, ImageViewportState,
    ImageZoomMode, MAX_IMAGE_ZOOM, MIN_IMAGE_ZOOM, classify_image_pair, compute_shared_fit_scale,
    detect_image_format, is_svg_pair, probe_image_dimensions, shared_reference_dimensions,
};
pub use review::{FileReviewStatus, ReviewProgress, ReviewState};
pub use search::{DiffSearchState, SearchMatch, find_matches_in_line};
pub use source::{
    ChangedFileEntry, CommitContext, CommitInfo, ComparisonTarget, DiffSnapshot, DiffSource,
    FileContentPair, GitRefInfo, GitRefKind, PendingScope, RangeSemantics, RangeViewMode, SideRef,
    TargetError, fs::FsDiffSource, git::GitDiffSource, open_source_for_target,
    parse_git_spec_target,
};
pub use tree::{FileTreeRow, ancestor_dir_prefixes, build_file_tree, tree_file_order};
pub use types::{
    AlignedRowIndex, ByteSpan, ChangeStatus, ContentDigest, DiffOptions, DisplayRowIndex, EolKind,
    FileIdentity, GenerationId, LineNumber, LineStats, RelPath, Side, StableLineAnchor,
    WhitespaceMode,
};
pub use watcher::{DiffWatcher, WatchSignal, WatchStatus};
