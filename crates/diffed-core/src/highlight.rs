use std::ops::Range;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use syntect::highlighting::{
    Color, FontStyle, HighlightIterator, HighlightState, Highlighter, Theme, ThemeSet,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

use crate::diff::TextDiff;
use crate::types::{ByteSpan, DiffOptions, RelPath};

/// Theme variant for syntax palette selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ThemeKind {
    #[default]
    Dark,
    Light,
}

/// RGB color produced by syntax highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl From<Color> for RgbColor {
    fn from(c: Color) -> Self {
        Self {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

/// A single syntax-highlighted byte span within a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxSpan {
    pub range: ByteSpan,
    pub fg: RgbColor,
    pub bold: bool,
    pub italic: bool,
}

/// Search match highlight span inside a line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSpan {
    pub range: ByteSpan,
    pub is_active: bool,
}

/// Final disjoint, UTF-8-boundary-safe styled slice produced by [`merge_styled_runs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledRun {
    pub range: ByteSpan,
    pub fg: Option<RgbColor>,
    pub bold: bool,
    pub italic: bool,
    pub intraline: bool,
    pub search_match: bool,
    pub active_search_match: bool,
}

/// Cached per-line syntax spans for both sides of a [`TextDiff`].
#[derive(Debug, Clone, Default)]
pub struct HighlightedDiff {
    /// Indexed by 0-based line number on the left side (`left_line.number.to_zero_based()`).
    pub left_lines: Vec<Vec<SyntaxSpan>>,
    /// Indexed by 0-based line number on the right side (`right_line.number.to_zero_based()`).
    pub right_lines: Vec<Vec<SyntaxSpan>>,
    pub skipped_large_file: bool,
    pub skipped_long_lines: bool,
}

struct SyntectAssets {
    syntax_set: SyntaxSet,
    dark_theme: Theme,
    light_theme: Theme,
}

static SYNTECT_ASSETS: OnceLock<SyntectAssets> = OnceLock::new();

fn assets() -> &'static SyntectAssets {
    SYNTECT_ASSETS.get_or_init(|| {
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let theme_set = ThemeSet::load_defaults();
        let dark_theme = theme_set
            .themes
            .get("base16-ocean.dark")
            .or_else(|| theme_set.themes.values().next())
            .cloned()
            .expect("syntect ships default themes");
        let light_theme = theme_set
            .themes
            .get("InspiredGitHub")
            .or_else(|| theme_set.themes.get("base16-ocean.light"))
            .or_else(|| theme_set.themes.values().next())
            .cloned()
            .expect("syntect ships default themes");
        SyntectAssets {
            syntax_set,
            dark_theme,
            light_theme,
        }
    })
}

fn find_syntax<'a>(set: &'a SyntaxSet, path: &RelPath) -> &'a SyntaxReference {
    let file_name = path.file_name();
    if let Some(syn) = set.find_syntax_by_extension(file_name) {
        return syn;
    }
    if let Some(ext) = path.extension()
        && let Some(syn) = set.find_syntax_by_extension(ext)
    {
        return syn;
    }
    // Common filename aliases not always in syntect defaults.
    match file_name {
        "Cargo.toml" | "Cargo.lock" => set
            .find_syntax_by_extension("toml")
            .or_else(|| set.find_syntax_by_extension("ini"))
            .unwrap_or_else(|| set.find_syntax_plain_text()),
        "Dockerfile" => set
            .find_syntax_by_extension("sh")
            .unwrap_or_else(|| set.find_syntax_plain_text()),
        _ => set.find_syntax_plain_text(),
    }
}

/// Pre-warms `syntect`'s compressed syntax and theme definitions on a background thread
/// so the first opened file never pays cold deserialization latency.
pub fn warm_syntax_assets() {
    let _ = assets();
}

/// Highlights left and right lines of a [`TextDiff`] using `syntect` with explicit size
/// and line-length guardrails (`FR-9`, `NFR-5`).
pub fn highlight_text_diff(
    path: &RelPath,
    diff: &TextDiff,
    theme_kind: ThemeKind,
    options: &DiffOptions,
) -> HighlightedDiff {
    let never_cancel = AtomicBool::new(false);
    highlight_text_diff_cancellable(path, diff, theme_kind, options, &never_cancel)
        .unwrap_or_default()
}

/// Cancellable variant of [`highlight_text_diff`] that checks `cancel` between lines
/// and reuses identical leading unchanged lines between left and right sides.
pub fn highlight_text_diff_cancellable(
    path: &RelPath,
    diff: &TextDiff,
    theme_kind: ThemeKind,
    options: &DiffOptions,
    cancel: &AtomicBool,
) -> Option<HighlightedDiff> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }

    let left_bytes: usize = diff
        .rows
        .iter()
        .filter_map(|r| r.left.as_ref().map(|l| l.text.len() + 1))
        .sum();
    let right_bytes: usize = diff
        .rows
        .iter()
        .filter_map(|r| r.right.as_ref().map(|l| l.text.len() + 1))
        .sum();

    if left_bytes > options.max_syntax_bytes || right_bytes > options.max_syntax_bytes {
        return Some(HighlightedDiff {
            left_lines: Vec::new(),
            right_lines: Vec::new(),
            skipped_large_file: true,
            skipped_long_lines: false,
        });
    }

    let assets = assets();
    let syntax = find_syntax(&assets.syntax_set, path);
    let theme = match theme_kind {
        ThemeKind::Dark => &assets.dark_theme,
        ThemeKind::Light => &assets.light_theme,
    };

    let mut skipped_long = false;
    let left_texts: Vec<&str> = diff
        .rows
        .iter()
        .filter_map(|r| r.left.as_ref().map(|l| l.text.as_str()))
        .collect();
    let right_texts: Vec<&str> = diff
        .rows
        .iter()
        .filter_map(|r| r.right.as_ref().map(|l| l.text.as_str()))
        .collect();

    // Common unchanged prefix has identical parser state on both sides — highlight once!
    let common_prefix = left_texts
        .iter()
        .zip(right_texts.iter())
        .take_while(|(l, r)| l == r)
        .count();

    let highlighter = Highlighter::new(theme);
    let mut shared_parse = ParseState::new(syntax);
    let mut shared_hl = HighlightState::new(&highlighter, ScopeStack::new());

    let prefix_spans = highlight_slice(
        &left_texts[..common_prefix],
        &mut shared_parse,
        &mut shared_hl,
        &highlighter,
        &assets.syntax_set,
        options.max_syntax_line_bytes,
        &mut skipped_long,
        cancel,
    )?;

    let mut left_parse = shared_parse.clone();
    let mut left_hl = shared_hl.clone();
    let mut right_parse = shared_parse;
    let mut right_hl = shared_hl;

    let mut left_lines = Vec::with_capacity(left_texts.len());
    left_lines.extend(prefix_spans.iter().cloned());
    let left_tail = highlight_slice(
        &left_texts[common_prefix..],
        &mut left_parse,
        &mut left_hl,
        &highlighter,
        &assets.syntax_set,
        options.max_syntax_line_bytes,
        &mut skipped_long,
        cancel,
    )?;
    left_lines.extend(left_tail);

    let mut right_lines = Vec::with_capacity(right_texts.len());
    right_lines.extend(prefix_spans);
    let right_tail = highlight_slice(
        &right_texts[common_prefix..],
        &mut right_parse,
        &mut right_hl,
        &highlighter,
        &assets.syntax_set,
        options.max_syntax_line_bytes,
        &mut skipped_long,
        cancel,
    )?;
    right_lines.extend(right_tail);

    Some(HighlightedDiff {
        left_lines,
        right_lines,
        skipped_large_file: false,
        skipped_long_lines: skipped_long,
    })
}

#[allow(clippy::too_many_arguments)]
fn highlight_slice(
    lines: &[&str],
    parse_state: &mut ParseState,
    hl_state: &mut HighlightState,
    highlighter: &Highlighter<'_>,
    syntax_set: &SyntaxSet,
    max_line_bytes: usize,
    skipped_long: &mut bool,
    cancel: &AtomicBool,
) -> Option<Vec<Vec<SyntaxSpan>>> {
    let mut out = Vec::with_capacity(lines.len());
    let mut buf = String::new();

    for &line in lines {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if line.len() > max_line_bytes {
            *skipped_long = true;
            out.push(Vec::new());
            continue;
        }
        buf.clear();
        buf.push_str(line);
        buf.push('\n');

        let mut spans = Vec::new();
        if let Ok(ops) = parse_state.parse_line(&buf, syntax_set) {
            let mut cursor = 0usize;
            for (style, slice) in HighlightIterator::new(hl_state, &ops[..], &buf, highlighter) {
                let slice_len = slice.len();
                let start = cursor.min(line.len());
                let end = (cursor + slice_len).min(line.len());
                cursor += slice_len;
                if start < end && line.is_char_boundary(start) && line.is_char_boundary(end) {
                    spans.push(SyntaxSpan {
                        range: start..end,
                        fg: style.foreground.into(),
                        bold: style.font_style.contains(FontStyle::BOLD),
                        italic: style.font_style.contains(FontStyle::ITALIC),
                    });
                }
            }
        }
        out.push(spans);
    }

    Some(out)
}

/// Merges syntax, intraline, and search highlight spans into disjoint, sorted [`StyledRun`]s
/// covering `0..line.len()` strictly on valid UTF-8 character boundaries (Core Invariant 3).
///
/// Complexity: $O((S_{\text{syn}} + S_{\text{intra}} + S_{\text{search}}) \log B)$ with
/// typically very small boundary counts per line.
pub fn merge_styled_runs(
    line: &str,
    syntax: &[SyntaxSpan],
    intraline: &[ByteSpan],
    search: &[SearchSpan],
) -> Vec<StyledRun> {
    let len = line.len();
    if len == 0 {
        return Vec::new();
    }

    let mut boundaries = Vec::with_capacity(2 + (syntax.len() + intraline.len() + search.len()) * 2);
    boundaries.push(0);
    boundaries.push(len);

    let push_clamped = |bounds: &mut Vec<usize>, r: &Range<usize>| {
        let s = clamp_char_boundary(line, r.start);
        let e = clamp_char_boundary(line, r.end);
        if s < e {
            bounds.push(s);
            bounds.push(e);
        }
    };

    for s in syntax {
        push_clamped(&mut boundaries, &s.range);
    }
    for r in intraline {
        push_clamped(&mut boundaries, r);
    }
    for m in search {
        push_clamped(&mut boundaries, &m.range);
    }

    boundaries.sort_unstable();
    boundaries.dedup();

    let mut runs = Vec::with_capacity(boundaries.len().saturating_sub(1));
    let mut syn_idx = 0usize;
    let mut intra_idx = 0usize;
    let mut search_idx = 0usize;

    for pair in boundaries.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if start >= end {
            continue;
        }

        while syn_idx < syntax.len() && syntax[syn_idx].range.end <= start {
            syn_idx += 1;
        }
        let syn_match = syntax
            .get(syn_idx)
            .filter(|s| s.range.start <= start && s.range.end >= end);

        while intra_idx < intraline.len() && intraline[intra_idx].end <= start {
            intra_idx += 1;
        }
        let is_intra = intraline
            .get(intra_idx)
            .is_some_and(|r| r.start <= start && r.end >= end);

        while search_idx < search.len() && search[search_idx].range.end <= start {
            search_idx += 1;
        }
        let mut is_search = false;
        let mut is_active_search = false;
        for m in &search[search_idx..] {
            if m.range.start >= end {
                break;
            }
            if m.range.start <= start && m.range.end >= end {
                is_search = true;
                if m.is_active {
                    is_active_search = true;
                }
            }
        }

        runs.push(StyledRun {
            range: start..end,
            fg: syn_match.map(|s| s.fg),
            bold: syn_match.is_some_and(|s| s.bold),
            italic: syn_match.is_some_and(|s| s.italic),
            intraline: is_intra,
            search_match: is_search,
            active_search_match: is_active_search,
        });
    }

    runs
}

fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{FileDiffBody, compute_file_diff};

    #[test]
    fn highlights_rust_and_guards_long_lines() {
        let left = b"fn main() {\n    let x = 42;\n}\n";
        let long_line = "a".repeat(5000);
        let right = format!("fn main() {{\n    let x = 99;\n{long_line}\n}}\n");
        let opts = DiffOptions::default();
        let FileDiffBody::Text(diff) = compute_file_diff(Some(left), Some(right.as_bytes()), &opts) else {
            panic!("expected text diff");
        };

        let hl = highlight_text_diff(&RelPath::new("src/main.rs"), &diff, ThemeKind::Dark, &opts);
        assert!(!hl.skipped_large_file);
        assert!(hl.skipped_long_lines);
        assert!(!hl.left_lines[0].is_empty());
        // Line index 2 on right is the 5000-byte line -> skipped cleanly.
        assert!(hl.right_lines[2].is_empty());
    }

    #[test]
    fn merge_styled_runs_partitions_utf8_cleanly() {
        let line = "let emoji = \"🌍🚀\";";
        let syn = vec![
            SyntaxSpan {
                range: 0..3,
                fg: RgbColor { r: 200, g: 100, b: 50 },
                bold: true,
                italic: false,
            },
            SyntaxSpan {
                range: 12..line.len() - 1,
                fg: RgbColor { r: 100, g: 200, b: 100 },
                bold: false,
                italic: false,
            },
        ];
        #[allow(clippy::single_range_in_vec_init)]
        let intra = vec![13..17]; // "🌍"
        let search = vec![SearchSpan {
            range: 17..21, // "🚀"
            is_active: true,
        }];

        let runs = merge_styled_runs(line, &syn, &intra, &search);
        assert_eq!(runs.first().unwrap().range.start, 0);
        assert_eq!(runs.last().unwrap().range.end, line.len());

        let mut prev_end = 0usize;
        for run in &runs {
            assert_eq!(run.range.start, prev_end);
            assert!(line.is_char_boundary(run.range.start));
            assert!(line.is_char_boundary(run.range.end));
            prev_end = run.range.end;
        }
        assert!(runs.iter().any(|r| r.intraline && &line[r.range.clone()] == "🌍"));
        assert!(runs.iter().any(|r| r.active_search_match && &line[r.range.clone()] == "🚀"));
    }

    #[test]
    fn cancellable_highlighter_aborts_immediately_when_cancelled() {
        let left = b"fn a() {}\nfn b() {}\n";
        let right = b"fn a() {}\nfn c() {}\n";
        let opts = DiffOptions::default();
        let FileDiffBody::Text(diff) = compute_file_diff(Some(left), Some(right), &opts) else {
            panic!();
        };
        let cancel = AtomicBool::new(true);
        assert!(
            highlight_text_diff_cancellable(&RelPath::new("x.rs"), &diff, ThemeKind::Dark, &opts, &cancel)
                .is_none()
        );
    }
}
