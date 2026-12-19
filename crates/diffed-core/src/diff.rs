use std::borrow::Cow;
use std::ops::Range;

use imara_diff::{Algorithm, Diff, InternedInput, TokenSource};

use crate::image::{ImageDiffData, ImagePairClassification, classify_image_pair};
use crate::types::{
    AlignedRowIndex, ByteSpan, DiffOptions, EolKind, LineNumber, LineStats, RelPath, WhitespaceMode,
};

/// Number of initial bytes inspected for NUL-byte binary classification.
const BINARY_SNIFF_LEN: usize = 8 * 1024;

/// A single source line with its original EOL marker preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLine {
    pub number: LineNumber,
    pub text: String,
    pub eol: EolKind,
}

/// Content rendered on one side of an [`AlignedRow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideLine {
    pub number: LineNumber,
    pub text: String,
    pub eol: EolKind,
    /// Sorted, non-overlapping UTF-8 byte ranges highlighted as intraline edits.
    pub intraline: Vec<ByteSpan>,
}

/// Semantic role of a single aligned side-by-side row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlignedRowKind {
    Unchanged,
    Added,
    Deleted,
    Modified,
}

impl AlignedRowKind {
    /// Colorblind-safe gutter marker for the left and right panes.
    pub fn gutter_markers(self) -> (&'static str, &'static str) {
        match self {
            Self::Unchanged => (" ", " "),
            Self::Added => (" ", "+"),
            Self::Deleted => ("-", " "),
            Self::Modified => ("~", "~"),
        }
    }
}

/// One horizontally aligned row in the side-by-side diff table (`FR-7`).
///
/// `None` on either side represents a virtual filler row inserted to keep
/// corresponding unchanged lines horizontally locked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlignedRow {
    pub index: AlignedRowIndex,
    pub kind: AlignedRowKind,
    pub left: Option<SideLine>,
    pub right: Option<SideLine>,
    /// When `true`, this modified row's intraline spans were deferred past the eager
    /// upfront budget so large refactors open immediately and compute intraline lazily
    /// per visible viewport row.
    pub intraline_pending: bool,
}

/// Contiguous changed region inside `TextDiff.rows`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffHunk {
    pub start_row: AlignedRowIndex,
    pub row_count: usize,
    pub kind: AlignedRowKind,
}

impl DiffHunk {
    pub fn end_row(&self) -> usize {
        self.start_row.0 + self.row_count
    }
}

/// Precomputed normalized `[start_ratio, end_ratio]` interval for $O(H)$ overview bar painting (`FR-10`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverviewBand {
    pub start_ratio: f32,
    pub end_ratio: f32,
    pub start_row: AlignedRowIndex,
    pub kind: AlignedRowKind,
}

/// Binary file summary (`FR-12`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryDiffSummary {
    pub left_bytes: Option<usize>,
    pub right_bytes: Option<usize>,
    pub identical: bool,
}

/// Degradation notices surfaced honestly to the user (`FR-12`, `NFR-5`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiffWarnings {
    pub left_non_utf8: bool,
    pub right_non_utf8: bool,
    /// Set when a modified line's differing region (after trimming identical prefix/suffix)
    /// exceeded `max_intraline_line_bytes` (e.g. a minified single-line bundle).
    pub intraline_skipped_long_line: bool,
    pub syntax_skipped_large_file: bool,
    pub syntax_skipped_long_lines: bool,
}

/// Computed text diff ready for syntax highlighting, folding, search, and virtualized rendering.
#[derive(Debug, Clone)]
pub struct TextDiff {
    pub rows: Vec<AlignedRow>,
    pub hunks: Vec<DiffHunk>,
    pub overview_bands: Vec<OverviewBand>,
    pub stats: LineStats,
    pub left_line_count: usize,
    pub right_line_count: usize,
    pub warnings: DiffWarnings,
}

/// Complete computed diff payload for a single file pair.
#[derive(Debug, Clone)]
pub enum FileDiffBody {
    Text(TextDiff),
    Image(ImageDiffData),
    Binary(BinaryDiffSummary),
    Symlink {
        left_target: Option<String>,
        right_target: Option<String>,
    },
    TooLarge {
        left_bytes: usize,
        right_bytes: usize,
        limit_bytes: usize,
        reason: Option<String>,
    },
    Error(String),
}

/// Returns true if `bytes` appears to be binary (contains a NUL byte in the first 8 KiB).
pub fn is_likely_binary(bytes: &[u8]) -> bool {
    let probe = &bytes[..bytes.len().min(BINARY_SNIFF_LEN)];
    probe.contains(&0)
}

/// Splits raw text into lines, preserving original [`EolKind`] without retaining `\r` or `\n` in `text`.
pub fn split_lines(input: &str) -> Vec<SourceLine> {
    if input.is_empty() {
        return Vec::new();
    }

    let mut lines = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(SourceLine {
                    number: LineNumber::from_zero_based(lines.len()),
                    text: input[start..i].to_string(),
                    eol: EolKind::Lf,
                });
                i += 1;
                start = i;
            }
            b'\r' => {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    lines.push(SourceLine {
                        number: LineNumber::from_zero_based(lines.len()),
                        text: input[start..i].to_string(),
                        eol: EolKind::CrLf,
                    });
                    i += 2;
                    start = i;
                } else {
                    lines.push(SourceLine {
                        number: LineNumber::from_zero_based(lines.len()),
                        text: input[start..i].to_string(),
                        eol: EolKind::Cr,
                    });
                    i += 1;
                    start = i;
                }
            }
            _ => i += 1,
        }
    }

    if start < bytes.len() {
        lines.push(SourceLine {
            number: LineNumber::from_zero_based(lines.len()),
            text: input[start..].to_string(),
            eol: EolKind::None,
        });
    }

    lines
}

/// Normalizes a source line for comparison according to `mode`.
fn normalize_line(line: &SourceLine, mode: WhitespaceMode) -> String {
    match mode {
        WhitespaceMode::Exact => {
            let mut s = String::with_capacity(line.text.len() + 2);
            s.push_str(&line.text);
            s.push_str(line.eol.as_str());
            s
        }
        WhitespaceMode::IgnoreTrailingEol => line.text.trim_end_matches([' ', '\t']).to_string(),
        WhitespaceMode::IgnoreAll => line.text.chars().filter(|c| !c.is_whitespace()).collect(),
    }
}

struct SliceTokenSource<'a, T> {
    items: &'a [T],
}

impl<'a, T: Eq + std::hash::Hash + 'a> TokenSource for SliceTokenSource<'a, T> {
    type Token = &'a T;
    type Tokenizer = std::slice::Iter<'a, T>;

    fn tokenize(&self) -> Self::Tokenizer {
        self.items.iter()
    }

    fn estimate_tokens(&self) -> u32 {
        self.items.len().min(u32::MAX as usize) as u32
    }
}

/// Computes a full [`FileDiffBody`] from optional left/right raw byte buffers.
pub fn compute_file_diff(
    left_bytes: Option<&[u8]>,
    right_bytes: Option<&[u8]>,
    options: &DiffOptions,
) -> FileDiffBody {
    compute_file_diff_with_path(None, left_bytes, right_bytes, options)
}

/// Computes a full [`FileDiffBody`] from optional left/right raw byte buffers, using `path`
/// as an optional format hint (e.g. for `.svg` and `.pnm` detection).
pub fn compute_file_diff_with_path(
    path: Option<&RelPath>,
    left_bytes: Option<&[u8]>,
    right_bytes: Option<&[u8]>,
    options: &DiffOptions,
) -> FileDiffBody {
    match classify_image_pair(path, left_bytes, right_bytes, options) {
        ImagePairClassification::Image(img) => return FileDiffBody::Image(img),
        ImagePairClassification::TooLarge {
            left_bytes,
            right_bytes,
            limit_bytes,
            reason,
        } => {
            return FileDiffBody::TooLarge {
                left_bytes,
                right_bytes,
                limit_bytes,
                reason: Some(reason),
            };
        }
        ImagePairClassification::NotImage | ImagePairClassification::SvgPreferSource => {}
    }

    let left_len = left_bytes.map_or(0, |b| b.len());
    let right_len = right_bytes.map_or(0, |b| b.len());

    // Binary detection runs before UTF-8 decoding or size gating so binary files
    // always present a clean binary summary.
    let left_bin = left_bytes.is_some_and(is_likely_binary);
    let right_bin = right_bytes.is_some_and(is_likely_binary);
    if left_bin || right_bin {
        let identical = left_bytes == right_bytes;
        return FileDiffBody::Binary(BinaryDiffSummary {
            left_bytes: left_bytes.map(|b| b.len()),
            right_bytes: right_bytes.map(|b| b.len()),
            identical,
        });
    }

    // Guardrail for oversized text files unless user opted in (`NFR-5`).
    if !options.force_large && (left_len > options.max_full_diff_bytes || right_len > options.max_full_diff_bytes) {
        return FileDiffBody::TooLarge {
            left_bytes: left_len,
            right_bytes: right_len,
            limit_bytes: options.max_full_diff_bytes,
            reason: None,
        };
    }

    let mut warnings = DiffWarnings::default();
    let left_str = match left_bytes {
        Some(b) => match std::str::from_utf8(b) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => {
                warnings.left_non_utf8 = true;
                String::from_utf8_lossy(b)
            }
        },
        None => Cow::Borrowed(""),
    };
    let right_str = match right_bytes {
        Some(b) => match std::str::from_utf8(b) {
            Ok(s) => Cow::Borrowed(s),
            Err(_) => {
                warnings.right_non_utf8 = true;
                String::from_utf8_lossy(b)
            }
        },
        None => Cow::Borrowed(""),
    };

    let left_lines = split_lines(&left_str);
    let right_lines = split_lines(&right_str);

    let text_diff = compute_text_diff_from_lines(&left_lines, &right_lines, options, warnings);
    FileDiffBody::Text(text_diff)
}

/// Computes a row-aligned [`TextDiff`] from pre-split left and right source lines.
pub fn compute_text_diff_from_lines(
    left_lines: &[SourceLine],
    right_lines: &[SourceLine],
    options: &DiffOptions,
    mut warnings: DiffWarnings,
) -> TextDiff {
    let left_norm: Vec<String> = left_lines
        .iter()
        .map(|l| normalize_line(l, options.whitespace))
        .collect();
    let right_norm: Vec<String> = right_lines
        .iter()
        .map(|l| normalize_line(l, options.whitespace))
        .collect();

    let input = InternedInput::new(
        SliceTokenSource { items: &left_norm },
        SliceTokenSource { items: &right_norm },
    );
    let mut diff = Diff::compute(Algorithm::Histogram, &input);
    diff.postprocess_no_heuristic(&input);

    let mut rows = Vec::with_capacity(left_lines.len().max(right_lines.len()));
    let mut hunks = Vec::new();
    let mut stats = LineStats::default();

    let mut left_cursor = 0usize;
    let mut right_cursor = 0usize;
    let mut upfront_intraline_pairs = 0usize;

    for hunk in diff.hunks() {
        let before_start = hunk.before.start as usize;
        let before_end = hunk.before.end as usize;
        let after_start = hunk.after.start as usize;
        let after_end = hunk.after.end as usize;

        // Emit unchanged lines preceding this hunk.
        let unchanged_left = before_start.saturating_sub(left_cursor);
        let unchanged_right = after_start.saturating_sub(right_cursor);
        debug_assert_eq!(unchanged_left, unchanged_right);
        for offset in 0..unchanged_left {
            let l = &left_lines[left_cursor + offset];
            let r = &right_lines[right_cursor + offset];
            rows.push(AlignedRow {
                index: AlignedRowIndex(rows.len()),
                kind: AlignedRowKind::Unchanged,
                left: Some(SideLine {
                    number: l.number,
                    text: l.text.clone(),
                    eol: l.eol,
                    intraline: Vec::new(),
                }),
                right: Some(SideLine {
                    number: r.number,
                    text: r.text.clone(),
                    eol: r.eol,
                    intraline: Vec::new(),
                }),
                intraline_pending: false,
            });
        }

        let n_left = before_end - before_start;
        let n_right = after_end - after_start;
        stats.deleted += n_left;
        stats.added += n_right;

        let hunk_start_row = AlignedRowIndex(rows.len());
        let hunk_kind = match (n_left > 0, n_right > 0) {
            (false, true) => AlignedRowKind::Added,
            (true, false) => AlignedRowKind::Deleted,
            _ => AlignedRowKind::Modified,
        };

        let max_len = n_left.max(n_right);

        for offset in 0..max_len {
            let l_opt = (offset < n_left).then(|| &left_lines[before_start + offset]);
            let r_opt = (offset < n_right).then(|| &right_lines[after_start + offset]);

            let (left_intra, right_intra, intraline_pending) = match (l_opt, r_opt) {
                (Some(l), Some(r)) => {
                    if upfront_intraline_pairs < options.max_intraline_hunk_lines {
                        upfront_intraline_pairs += 1;
                        match compute_intraline_spans_bounded(
                            &l.text,
                            &r.text,
                            options.max_intraline_line_bytes,
                        ) {
                            Some((li, ri)) => (li, ri, false),
                            None => {
                                warnings.intraline_skipped_long_line = true;
                                (Vec::new(), Vec::new(), false)
                            }
                        }
                    } else {
                        // Defer past the eager upfront budget so huge refactors open instantly
                        // while still computing full intraline lazily per visible viewport row.
                        (Vec::new(), Vec::new(), true)
                    }
                }
                _ => (Vec::new(), Vec::new(), false),
            };

            let row_kind = match (l_opt, r_opt) {
                (Some(_), Some(_)) => AlignedRowKind::Modified,
                (Some(_), None) => AlignedRowKind::Deleted,
                (None, Some(_)) => AlignedRowKind::Added,
                (None, None) => unreachable!(),
            };

            rows.push(AlignedRow {
                index: AlignedRowIndex(rows.len()),
                kind: row_kind,
                left: l_opt.map(|l| SideLine {
                    number: l.number,
                    text: l.text.clone(),
                    eol: l.eol,
                    intraline: left_intra,
                }),
                right: r_opt.map(|r| SideLine {
                    number: r.number,
                    text: r.text.clone(),
                    eol: r.eol,
                    intraline: right_intra,
                }),
                intraline_pending,
            });
        }

        hunks.push(DiffHunk {
            start_row: hunk_start_row,
            row_count: max_len,
            kind: hunk_kind,
        });

        left_cursor = before_end;
        right_cursor = after_end;
    }

    // Emit trailing unchanged lines.
    let trailing_left = left_lines.len().saturating_sub(left_cursor);
    let trailing_right = right_lines.len().saturating_sub(right_cursor);
    debug_assert_eq!(trailing_left, trailing_right);
    for offset in 0..trailing_left {
        let l = &left_lines[left_cursor + offset];
        let r = &right_lines[right_cursor + offset];
        rows.push(AlignedRow {
            index: AlignedRowIndex(rows.len()),
            kind: AlignedRowKind::Unchanged,
            left: Some(SideLine {
                number: l.number,
                text: l.text.clone(),
                eol: l.eol,
                intraline: Vec::new(),
            }),
            right: Some(SideLine {
                number: r.number,
                text: r.text.clone(),
                eol: r.eol,
                intraline: Vec::new(),
            }),
            intraline_pending: false,
        });
    }

    let overview_bands = build_overview_bands(&hunks, rows.len());

    TextDiff {
        rows,
        hunks,
        overview_bands,
        stats,
        left_line_count: left_lines.len(),
        right_line_count: right_lines.len(),
        warnings,
    }
}

fn build_overview_bands(hunks: &[DiffHunk], total_rows: usize) -> Vec<OverviewBand> {
    if total_rows == 0 || hunks.is_empty() {
        return Vec::new();
    }
    let denom = total_rows as f32;
    hunks
        .iter()
        .map(|h| OverviewBand {
            start_ratio: (h.start_row.0 as f32) / denom,
            end_ratio: ((h.start_row.0 + h.row_count) as f32) / denom,
            start_row: h.start_row,
            kind: h.kind,
        })
        .collect()
}

/// Tokenizes a line into contiguous runs of word characters, whitespace runs, or single punctuation characters.
/// Every returned byte range is guaranteed to sit on valid UTF-8 character boundaries.
fn tokenize_intraline(line: &str) -> Vec<(&str, Range<usize>)> {
    let mut tokens = Vec::new();
    let mut iter = line.char_indices().peekable();

    while let Some((start, ch)) = iter.next() {
        if ch.is_alphanumeric() || ch == '_' {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if next_ch.is_alphanumeric() || next_ch == '_' {
                    end = next_idx + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            tokens.push((&line[start..end], start..end));
        } else if ch.is_whitespace() {
            let mut end = start + ch.len_utf8();
            while let Some(&(next_idx, next_ch)) = iter.peek() {
                if next_ch.is_whitespace() {
                    end = next_idx + next_ch.len_utf8();
                    iter.next();
                } else {
                    break;
                }
            }
            tokens.push((&line[start..end], start..end));
        } else {
            let end = start + ch.len_utf8();
            tokens.push((&line[start..end], start..end));
        }
    }

    tokens
}

/// Computes sorted, coalesced, UTF-8-boundary-safe intraline change spans for a modified line pair (`FR-8`).
pub fn compute_intraline_spans(left: &str, right: &str) -> (Vec<ByteSpan>, Vec<ByteSpan>) {
    compute_intraline_spans_bounded(left, right, usize::MAX).unwrap_or_default()
}

/// Computes intraline change spans after trimming identical word-aligned leading/trailing context.
///
/// Trimming common prefix/suffix in $O(N)$ means localized edits inside very long lines (e.g. a
/// 10 KiB JSON or SVG line with a small tweak) still receive exact intraline highlights. Returns
/// `None` only when the *differing middle* itself exceeds `max_changed_bytes` (e.g. a wholesale
/// minified bundle rewrite where token-diffing thousands of tokens would add noise and latency).
pub fn compute_intraline_spans_bounded(
    left: &str,
    right: &str,
    max_changed_bytes: usize,
) -> Option<(Vec<ByteSpan>, Vec<ByteSpan>)> {
    if left == right {
        return Some((Vec::new(), Vec::new()));
    }
    if left.is_empty() {
        return if right.len() <= max_changed_bytes {
            #[allow(clippy::single_range_in_vec_init)]
            Some((Vec::new(), vec![0..right.len()]))
        } else {
            None
        };
    }
    if right.is_empty() {
        return if left.len() <= max_changed_bytes {
            #[allow(clippy::single_range_in_vec_init)]
            Some((vec![0..left.len()], Vec::new()))
        } else {
            None
        };
    }

    let (prefix, left_end, right_end) = trim_common_prefix_suffix_word_aligned(left, right);
    let left_mid = &left[prefix..left_end];
    let right_mid = &right[prefix..right_end];

    if left_mid.len() > max_changed_bytes || right_mid.len() > max_changed_bytes {
        return None;
    }

    let left_tokens = tokenize_intraline(left_mid);
    let right_tokens = tokenize_intraline(right_mid);

    let left_slices: Vec<&str> = left_tokens.iter().map(|(s, _)| *s).collect();
    let right_slices: Vec<&str> = right_tokens.iter().map(|(s, _)| *s).collect();

    let input = InternedInput::new(
        SliceTokenSource { items: &left_slices },
        SliceTokenSource { items: &right_slices },
    );
    let diff = Diff::compute(Algorithm::Histogram, &input);

    let mut left_spans: Vec<ByteSpan> = Vec::new();
    let mut right_spans: Vec<ByteSpan> = Vec::new();

    for hunk in diff.hunks() {
        if !hunk.before.is_empty() {
            let start = prefix + left_tokens[hunk.before.start as usize].1.start;
            let end = prefix + left_tokens[(hunk.before.end as usize) - 1].1.end;
            push_coalesced(&mut left_spans, start..end);
        }
        if !hunk.after.is_empty() {
            let start = prefix + right_tokens[hunk.after.start as usize].1.start;
            let end = prefix + right_tokens[(hunk.after.end as usize) - 1].1.end;
            push_coalesced(&mut right_spans, start..end);
        }
    }

    let left_spans = bridge_intraline_gaps(left, left_spans);
    let right_spans = bridge_intraline_gaps(right, right_spans);

    // If two paired lines are almost completely unrelated rewrites (e.g. >75% of
    // non-whitespace bytes changed on both sides across multiple fragmented spans),
    // suppress noisy intraline confetti and let the uniform row tint speak cleanly.
    if is_unrelated_rewrite(left, &left_spans) && is_unrelated_rewrite(right, &right_spans) {
        return Some((Vec::new(), Vec::new()));
    }

    Some((left_spans, right_spans))
}

#[inline]
fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Finds `(prefix, left_end, right_end)` byte offsets on valid UTF-8 boundaries such that
/// `left[..prefix] == right[..prefix]` and `left[left_end..] == right[right_end..]`,
/// backing boundaries out of any partially matched identifier so whole-word token diffs remain intact.
fn trim_common_prefix_suffix_word_aligned(left: &str, right: &str) -> (usize, usize, usize) {
    let lb = left.as_bytes();
    let rb = right.as_bytes();
    let min_len = lb.len().min(rb.len());

    // 1. Common byte prefix, then step back onto a valid UTF-8 char boundary.
    let mut prefix = 0usize;
    while prefix < min_len && lb[prefix] == rb[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!left.is_char_boundary(prefix) || !right.is_char_boundary(prefix)) {
        prefix -= 1;
    }
    // Never split an identifier/word in half at the prefix boundary.
    while prefix > 0 {
        let Some(prev_ch) = left[..prefix].chars().next_back() else {
            break;
        };
        if is_word_char(prev_ch) {
            prefix -= prev_ch.len_utf8();
        } else {
            break;
        }
    }

    // 2. Common byte suffix strictly after `prefix`, snapped to UTF-8 and word boundaries.
    let max_suffix = (lb.len() - prefix).min(rb.len() - prefix);
    let mut suffix = 0usize;
    while suffix < max_suffix && lb[lb.len() - 1 - suffix] == rb[rb.len() - 1 - suffix] {
        suffix += 1;
    }
    let mut left_end = lb.len() - suffix;
    let mut right_end = rb.len() - suffix;
    while left_end < lb.len()
        && right_end < rb.len()
        && (!left.is_char_boundary(left_end) || !right.is_char_boundary(right_end))
    {
        left_end += 1;
        right_end += 1;
    }
    while left_end < lb.len() && right_end < rb.len() {
        let Some(next_ch) = left[left_end..].chars().next() else {
            break;
        };
        if is_word_char(next_ch) {
            let len = next_ch.len_utf8();
            left_end += len;
            right_end += len;
        } else {
            break;
        }
    }

    (prefix, left_end, right_end)
}

/// Bridges trivial unchanged gaps (pure whitespace, or short <= 3-byte punctuation/space
/// connectors) between adjacent intraline spans so multi-word edits highlight as clean
/// continuous blocks rather than disconnected word-by-word confetti.
fn bridge_intraline_gaps(line: &str, spans: Vec<ByteSpan>) -> Vec<ByteSpan> {
    if spans.len() <= 1 {
        return spans;
    }
    let mut merged: Vec<ByteSpan> = Vec::with_capacity(spans.len());
    for span in spans {
        if let Some(prev) = merged.last_mut()
            && prev.end <= span.start
            && line.is_char_boundary(prev.end)
            && line.is_char_boundary(span.start)
        {
            let gap = &line[prev.end..span.start];
            let is_trivial_gap = gap.chars().all(char::is_whitespace)
                || (gap.len() <= 3 && !gap.chars().any(char::is_alphanumeric));
            if is_trivial_gap {
                prev.end = span.end;
                continue;
            }
        }
        merged.push(span);
    }
    merged
}

/// Returns true when a line's intraline spans cover almost all non-whitespace content (>= 75%),
/// indicating a full-line replacement where intraline boxes add visual noise rather than clarity.
fn is_unrelated_rewrite(line: &str, spans: &[ByteSpan]) -> bool {
    if spans.is_empty() {
        return false;
    }
    let total_non_ws = line.bytes().filter(|b| !b.is_ascii_whitespace()).count();
    if total_non_ws < 12 {
        return false;
    }
    let changed_non_ws: usize = spans
        .iter()
        .map(|r| {
            line[r.clone()]
                .bytes()
                .filter(|b| !b.is_ascii_whitespace())
                .count()
        })
        .sum();
    changed_non_ws * 100 >= total_non_ws * 75
}

fn push_coalesced(spans: &mut Vec<ByteSpan>, next: ByteSpan) {
    if next.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.end >= next.start
    {
        last.end = last.end.max(next.end);
        return;
    }
    spans.push(next);
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn row_alignment_preserves_exact_line_sequences() {
        let left = b"alpha\nbeta\ngamma\ndelta\n";
        let right = b"alpha\nBETA\nGAMMA\nextra\ndelta\n";
        let FileDiffBody::Text(diff) = compute_file_diff(Some(left), Some(right), &DiffOptions::default()) else {
            panic!("expected text diff");
        };

        assert_eq!(diff.left_line_count, 4);
        assert_eq!(diff.right_line_count, 5);
        assert_eq!(diff.stats, LineStats { added: 3, deleted: 2 });

        let recon_left: Vec<&str> = diff
            .rows
            .iter()
            .filter_map(|r| r.left.as_ref().map(|l| l.text.as_str()))
            .collect();
        let recon_right: Vec<&str> = diff
            .rows
            .iter()
            .filter_map(|r| r.right.as_ref().map(|l| l.text.as_str()))
            .collect();
        assert_eq!(recon_left, vec!["alpha", "beta", "gamma", "delta"]);
        assert_eq!(recon_right, vec!["alpha", "BETA", "GAMMA", "extra", "delta"]);
    }

    #[test]
    fn binary_and_non_utf8_and_large_guards() {
        let bin = b"PNG\x00\x01\x02";
        assert!(matches!(
            compute_file_diff(Some(bin), Some(b"hello"), &DiffOptions::default()),
            FileDiffBody::Binary(_)
        ));

        let invalid_utf8 = b"hello \xff world\n";
        let FileDiffBody::Text(diff) =
            compute_file_diff(Some(invalid_utf8), Some(b"hello world\n"), &DiffOptions::default())
        else {
            panic!("expected lossy text diff");
        };
        assert!(diff.warnings.left_non_utf8);
        assert!(!diff.warnings.right_non_utf8);

        let opts = DiffOptions {
            max_full_diff_bytes: 16,
            ..Default::default()
        };
        assert!(matches!(
            compute_file_diff(Some(b"01234567890123456789"), Some(b"a"), &opts),
            FileDiffBody::TooLarge { .. }
        ));
    }

    #[test]
    fn whitespace_modes_filter_expected_changes() {
        let left = b"let x = 1;  \r\n";
        let right = b"let   x=1;\n";

        let exact = compute_file_diff(Some(left), Some(right), &DiffOptions::default());
        let FileDiffBody::Text(exact) = exact else { panic!() };
        assert_eq!(exact.hunks.len(), 1);

        let ignore_all = compute_file_diff(
            Some(left),
            Some(right),
            &DiffOptions {
                whitespace: WhitespaceMode::IgnoreAll,
                ..Default::default()
            },
        );
        let FileDiffBody::Text(ignore_all) = ignore_all else { panic!() };
        assert!(ignore_all.hunks.is_empty());
    }

    #[test]
    fn intraline_handles_multibyte_utf8() {
        let left = "let greeting = \"héllo 🌍 world\";";
        let right = "let greeting = \"héllo 🚀 world\";";
        let (l_spans, r_spans) = compute_intraline_spans(left, right);
        assert_eq!(l_spans.len(), 1);
        assert_eq!(r_spans.len(), 1);
        assert_eq!(&left[l_spans[0].clone()], "🌍");
        assert_eq!(&right[r_spans[0].clone()], "🚀");
    }

    #[test]
    fn intraline_bridges_spaces_and_suppresses_unrelated_rewrites() {
        // Multi-word phrase change bridges internal spaces into one contiguous highlight span.
        let left = "pub fn render_header(title: &str) -> impl IntoElement";
        let right = "pub fn render_unified_bar(window: &Window, title: &str) -> impl IntoElement";
        let (l_spans, r_spans) = compute_intraline_spans(left, right);
        assert_eq!(l_spans.len(), 1);
        assert_eq!(r_spans.len(), 1);
        assert_eq!(&right[r_spans[0].clone()], "render_unified_bar(window: &Window, ");

        // Completely unrelated prose lines suppress choppy intraline confetti.
        let unrelated_l = "A full client-side title bar with draggable title region";
        let unrelated_r = "Every single word in this replacement sentence differs completely";
        let (ul, ur) = compute_intraline_spans(unrelated_l, unrelated_r);
        assert!(ul.is_empty());
        assert!(ur.is_empty());
    }

    #[test]
    fn intraline_trims_long_lines_and_defers_large_hunks_without_warning() {
        // 1. A 10 KiB line with a small localized change in the middle still highlights accurately.
        let pad = "x".repeat(5_000);
        let long_left = format!("{pad} width=\"100\" {pad}");
        let long_right = format!("{pad} width=\"200\" {pad}");
        let (l_spans, r_spans) =
            compute_intraline_spans_bounded(&long_left, &long_right, 4_096).unwrap();
        assert_eq!(l_spans.len(), 1);
        assert_eq!(r_spans.len(), 1);
        assert_eq!(&long_left[l_spans[0].clone()], "100");
        assert_eq!(&long_right[r_spans[0].clone()], "200");

        // 2. A genuinely minified line whose differing region exceeds 4 KiB safely returns None.
        let minified_l: String = (0..6_000).map(|i| if i % 2 == 0 { 'a' } else { 'b' }).collect();
        let minified_r: String = (0..6_000).map(|i| if i % 2 == 0 { 'c' } else { 'd' }).collect();
        assert!(compute_intraline_spans_bounded(&minified_l, &minified_r, 4_096).is_none());

        // 3. A large hunk (300 paired modified lines) defers rows past the eager budget
        // without raising a false-positive warning, and deferred rows compute cleanly on demand.
        let left_block: String = (0..300)
            .map(|i| format!("let value_{i} = old_fn({i});\n"))
            .collect();
        let right_block: String = (0..300)
            .map(|i| format!("let value_{i} = new_fn({i});\n"))
            .collect();
        let FileDiffBody::Text(diff) = compute_file_diff(
            Some(left_block.as_bytes()),
            Some(right_block.as_bytes()),
            &DiffOptions::default(),
        ) else {
            panic!("expected text diff");
        };
        assert!(!diff.warnings.intraline_skipped_long_line);
        assert!(!diff.rows[0].intraline_pending);
        assert!(!diff.rows[0].left.as_ref().unwrap().intraline.is_empty());
        assert!(diff.rows[250].intraline_pending);
        let (lazy_l, lazy_r) = compute_intraline_spans_bounded(
            &diff.rows[250].left.as_ref().unwrap().text,
            &diff.rows[250].right.as_ref().unwrap().text,
            4_096,
        )
        .unwrap();
        assert_eq!(
            &diff.rows[250].left.as_ref().unwrap().text[lazy_l[0].clone()],
            "old_fn"
        );
        assert_eq!(
            &diff.rows[250].right.as_ref().unwrap().text[lazy_r[0].clone()],
            "new_fn"
        );
    }

    proptest! {
        // Core Invariant 2: Aligned Row Monotonicity & Lossless Reconstruction
        #[test]
        fn prop_alignment_reconstructs_both_sides(
            left in prop::collection::vec("[a-zA-Z0-9 _🌍é]{0,24}", 0..40),
            right in prop::collection::vec("[a-zA-Z0-9 _🚀é]{0,24}", 0..40),
        ) {
            let left_text = left.join("\n");
            let right_text = right.join("\n");
            let FileDiffBody::Text(diff) = compute_file_diff(
                Some(left_text.as_bytes()),
                Some(right_text.as_bytes()),
                &DiffOptions::default(),
            ) else {
                panic!("expected text diff");
            };

            prop_assert!(diff.rows.len() <= diff.left_line_count + diff.right_line_count);

            let mut expected_left = 1u32;
            let mut expected_right = 1u32;
            let mut recon_left = Vec::new();
            let mut recon_right = Vec::new();

            for (idx, row) in diff.rows.iter().enumerate() {
                prop_assert_eq!(row.index.0, idx);
                if let Some(l) = &row.left {
                    prop_assert_eq!(l.number.0, expected_left);
                    expected_left += 1;
                    for span in &l.intraline {
                        prop_assert!(span.start < span.end && span.end <= l.text.len());
                        prop_assert!(l.text.is_char_boundary(span.start));
                        prop_assert!(l.text.is_char_boundary(span.end));
                    }
                    recon_left.push(l.text.clone());
                }
                if let Some(r) = &row.right {
                    prop_assert_eq!(r.number.0, expected_right);
                    expected_right += 1;
                    for span in &r.intraline {
                        prop_assert!(span.start < span.end && span.end <= r.text.len());
                        prop_assert!(r.text.is_char_boundary(span.start));
                        prop_assert!(r.text.is_char_boundary(span.end));
                    }
                    recon_right.push(r.text.clone());
                }
            }

            let orig_left: Vec<String> = split_lines(&left_text).into_iter().map(|l| l.text).collect();
            let orig_right: Vec<String> = split_lines(&right_text).into_iter().map(|l| l.text).collect();
            prop_assert_eq!(recon_left, orig_left);
            prop_assert_eq!(recon_right, orig_right);
        }
    }
}
