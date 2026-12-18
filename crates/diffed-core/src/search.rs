use crate::diff::TextDiff;
use crate::highlight::SearchSpan;
use crate::types::{AlignedRowIndex, ByteSpan, Side};

/// Single search match inside a [`TextDiff`] (`FR-15`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchMatch {
    pub aligned_row: AlignedRowIndex,
    pub side: Side,
    pub byte_range: ByteSpan,
}

/// Active search query and computed match index across the active file diff.
#[derive(Debug, Clone, Default)]
pub struct DiffSearchState {
    pub query: String,
    pub case_sensitive: bool,
    pub matches: Vec<SearchMatch>,
    pub active_index: Option<usize>,
}

impl DiffSearchState {
    pub fn recompute(&mut self, diff: &TextDiff) {
        self.matches.clear();
        self.active_index = None;

        if self.query.is_empty() {
            return;
        }

        for row in &diff.rows {
            if let Some(left) = &row.left {
                for range in find_matches_in_line(&left.text, &self.query, self.case_sensitive) {
                    self.matches.push(SearchMatch {
                        aligned_row: row.index,
                        side: Side::Left,
                        byte_range: range,
                    });
                }
            }
            if let Some(right) = &row.right {
                for range in find_matches_in_line(&right.text, &self.query, self.case_sensitive) {
                    self.matches.push(SearchMatch {
                        aligned_row: row.index,
                        side: Side::Right,
                        byte_range: range,
                    });
                }
            }
        }

        if !self.matches.is_empty() {
            self.active_index = Some(0);
        }
    }

    pub fn active_match(&self) -> Option<&SearchMatch> {
        self.active_index.and_then(|i| self.matches.get(i))
    }

    pub fn next_match(&mut self) -> Option<&SearchMatch> {
        if self.matches.is_empty() {
            return None;
        }
        let next = match self.active_index {
            Some(i) => (i + 1) % self.matches.len(),
            None => 0,
        };
        self.active_index = Some(next);
        self.matches.get(next)
    }

    pub fn prev_match(&mut self) -> Option<&SearchMatch> {
        if self.matches.is_empty() {
            return None;
        }
        let prev = match self.active_index {
            Some(0) | None => self.matches.len() - 1,
            Some(i) => i - 1,
        };
        self.active_index = Some(prev);
        self.matches.get(prev)
    }

    /// Returns highlight spans for a specific `(aligned_row, side)` suitable for [`crate::highlight::merge_styled_runs`].
    pub fn spans_for(&self, aligned_row: AlignedRowIndex, side: Side) -> Vec<SearchSpan> {
        if self.matches.is_empty() {
            return Vec::new();
        }
        let start = self
            .matches
            .partition_point(|m| m.aligned_row < aligned_row);
        let mut out = Vec::new();
        for (offset, m) in self.matches[start..].iter().enumerate() {
            if m.aligned_row != aligned_row {
                break;
            }
            if m.side == side {
                out.push(SearchSpan {
                    range: m.byte_range.clone(),
                    is_active: self.active_index == Some(start + offset),
                });
            }
        }
        out
    }
}

/// Finds all non-overlapping matches of `query` in `line`, returning UTF-8 byte ranges
/// guaranteed to sit on valid character boundaries in `line` (Core Invariant 3).
pub fn find_matches_in_line(line: &str, query: &str, case_sensitive: bool) -> Vec<ByteSpan> {
    if query.is_empty() || line.is_empty() {
        return Vec::new();
    }

    if case_sensitive {
        let mut out = Vec::new();
        let mut pos = 0usize;
        while let Some(rel) = line[pos..].find(query) {
            let start = pos + rel;
            let end = start + query.len();
            out.push(start..end);
            pos = end;
        }
        return out;
    }

    // Unicode-safe case-insensitive matching preserving exact byte offsets in `line`.
    let needle_chars: Vec<char> = query.chars().flat_map(|c| c.to_lowercase()).collect();
    if needle_chars.is_empty() {
        return Vec::new();
    }

    // Build lowered char stream mapped back to original byte spans in `line`.
    let mut lowered: Vec<(char, usize, usize)> = Vec::with_capacity(line.len());
    for (byte_idx, ch) in line.char_indices() {
        let char_end = byte_idx + ch.len_utf8();
        for lc in ch.to_lowercase() {
            lowered.push((lc, byte_idx, char_end));
        }
    }

    let mut out = Vec::new();
    let n = needle_chars.len();
    let mut i = 0usize;
    while i + n <= lowered.len() {
        let matched = (0..n).all(|k| lowered[i + k].0 == needle_chars[k]);
        if matched {
            let start = lowered[i].1;
            let end = lowered[i + n - 1].2;
            if start < end && line.is_char_boundary(start) && line.is_char_boundary(end) {
                out.push(start..end);
            }
            i += n;
        } else {
            i += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{FileDiffBody, compute_file_diff};
    use crate::types::DiffOptions;

    #[test]
    fn case_insensitive_unicode_search_returns_valid_byte_ranges() {
        let line = "Straße Café STRASSE";
        let spans = find_matches_in_line(line, "café", false);
        assert_eq!(spans.len(), 1);
        assert_eq!(&line[spans[0].clone()], "Café");

        // German sharp-s expands to "ss" under to_lowercase() — offsets stay valid UTF-8 boundaries.
        let ss = find_matches_in_line("İfoo", "foo", false);
        assert_eq!(ss.len(), 1);
        assert_eq!(&"İfoo"[ss[0].clone()], "foo");
    }

    #[test]
    fn diff_search_cycles_matches_and_tracks_active_span() {
        let left = b"alpha\nbeta\nalpha\n";
        let right = b"alpha\nALPHA\n";
        let FileDiffBody::Text(diff) = compute_file_diff(Some(left), Some(right), &DiffOptions::default()) else {
            panic!();
        };
        let mut search = DiffSearchState {
            query: "alpha".to_string(),
            case_sensitive: false,
            ..Default::default()
        };
        search.recompute(&diff);
        assert_eq!(search.matches.len(), 4);
        assert_eq!(search.active_index, Some(0));
        search.next_match();
        assert_eq!(search.active_index, Some(1));
        search.prev_match();
        assert_eq!(search.active_index, Some(0));
        search.prev_match();
        assert_eq!(search.active_index, Some(3));
    }
}
