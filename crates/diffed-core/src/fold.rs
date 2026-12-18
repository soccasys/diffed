use crate::diff::TextDiff;
use crate::types::{AlignedRowIndex, DisplayRowIndex};

/// Contiguous segment in the folding projection over an immutable `Vec<AlignedRow>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldSegment {
    Visible { start: usize, len: usize },
    Collapsed { start: usize, len: usize },
}

impl FoldSegment {
    pub fn display_len(&self) -> usize {
        match self {
            Self::Visible { len, .. } => *len,
            Self::Collapsed { .. } => 1,
        }
    }

    pub fn aligned_start(&self) -> usize {
        match self {
            Self::Visible { start, .. } | Self::Collapsed { start, .. } => *start,
        }
    }

    pub fn aligned_len(&self) -> usize {
        match self {
            Self::Visible { len, .. } | Self::Collapsed { len, .. } => *len,
        }
    }
}

/// One row presented by the virtualized diff viewport after applying context folding (`FR-11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayRow {
    Aligned(AlignedRowIndex),
    FoldBanner {
        segment_idx: usize,
        start_aligned: AlignedRowIndex,
        hidden_lines: usize,
    },
}

/// Lightweight projection mapping between full [`AlignedRowIndex`] coordinates and
/// visible [`DisplayRowIndex`] coordinates in $O(\log K)$ time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FoldProjection {
    total_aligned: usize,
    segments: Vec<FoldSegment>,
    /// Prefix sums of `segment.display_len()`, length `segments.len() + 1`.
    display_offsets: Vec<usize>,
}

impl FoldProjection {
    /// Builds an unfolded projection showing all rows.
    pub fn unfolded(total_aligned: usize) -> Self {
        let segments = if total_aligned == 0 {
            Vec::new()
        } else {
            vec![FoldSegment::Visible {
                start: 0,
                len: total_aligned,
            }]
        };
        Self::from_segments(total_aligned, segments)
    }

    /// Builds a folded projection collapsing unchanged runs outside `context_lines`
    /// around every hunk (`FR-11`).
    ///
    /// Minimum collapsed run length is 4 lines so we never replace 1–3 lines with a banner.
    pub fn from_diff(diff: &TextDiff, context_lines: usize, fold_enabled: bool) -> Self {
        let total = diff.rows.len();
        if !fold_enabled || total == 0 || diff.hunks.is_empty() {
            return Self::unfolded(total);
        }

        const MIN_COLLAPSE_LINES: usize = 4;

        // Compute merged visible intervals around hunks.
        let mut visible_ranges: Vec<(usize, usize)> = Vec::new();
        for hunk in &diff.hunks {
            let start = hunk.start_row.0.saturating_sub(context_lines);
            let end = (hunk.end_row() + context_lines).min(total);
            if let Some(last) = visible_ranges.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
                continue;
            }
            visible_ranges.push((start, end));
        }

        let mut segments = Vec::new();
        let mut cursor = 0usize;

        for (v_start, v_end) in visible_ranges {
            if v_start > cursor {
                let gap = v_start - cursor;
                if gap >= MIN_COLLAPSE_LINES {
                    segments.push(FoldSegment::Collapsed {
                        start: cursor,
                        len: gap,
                    });
                } else {
                    segments.push(FoldSegment::Visible {
                        start: cursor,
                        len: gap,
                    });
                }
            }
            if v_end > v_start {
                segments.push(FoldSegment::Visible {
                    start: v_start,
                    len: v_end - v_start,
                });
            }
            cursor = v_end;
        }

        if cursor < total {
            let gap = total - cursor;
            if gap >= MIN_COLLAPSE_LINES {
                segments.push(FoldSegment::Collapsed {
                    start: cursor,
                    len: gap,
                });
            } else {
                segments.push(FoldSegment::Visible {
                    start: cursor,
                    len: gap,
                });
            }
        }

        Self::from_segments(total, segments)
    }

    fn from_segments(total_aligned: usize, raw: Vec<FoldSegment>) -> Self {
        let mut segments: Vec<FoldSegment> = Vec::with_capacity(raw.len());
        for seg in raw {
            if seg.aligned_len() == 0 {
                continue;
            }
            if let (
                Some(FoldSegment::Visible {
                    start: prev_start,
                    len: prev_len,
                }),
                FoldSegment::Visible { start, len },
            ) = (segments.last_mut(), &seg)
                && *prev_start + *prev_len == *start
            {
                *prev_len += *len;
                continue;
            }
            segments.push(seg);
        }

        let mut display_offsets = Vec::with_capacity(segments.len() + 1);
        let mut acc = 0usize;
        display_offsets.push(0);
        for seg in &segments {
            acc += seg.display_len();
            display_offsets.push(acc);
        }

        Self {
            total_aligned,
            segments,
            display_offsets,
        }
    }

    pub fn display_len(&self) -> usize {
        *self.display_offsets.last().unwrap_or(&0)
    }

    pub fn segments(&self) -> &[FoldSegment] {
        &self.segments
    }

    /// Maps a `DisplayRowIndex` to its [`DisplayRow`] in $O(\log K)$ time.
    pub fn display_to_row(&self, display_idx: DisplayRowIndex) -> Option<DisplayRow> {
        if display_idx.0 >= self.display_len() {
            return None;
        }
        let seg_idx = match self.display_offsets.binary_search(&display_idx.0) {
            Ok(i) => i,
            Err(i) => i - 1,
        };
        let local = display_idx.0 - self.display_offsets[seg_idx];
        match self.segments[seg_idx] {
            FoldSegment::Visible { start, .. } => Some(DisplayRow::Aligned(AlignedRowIndex(start + local))),
            FoldSegment::Collapsed { start, len } => Some(DisplayRow::FoldBanner {
                segment_idx: seg_idx,
                start_aligned: AlignedRowIndex(start),
                hidden_lines: len,
            }),
        }
    }

    /// Maps an `AlignedRowIndex` to the `DisplayRowIndex` containing it (either its exact
    /// visible row or its enclosing collapsed banner) in $O(\log K)$ time.
    pub fn aligned_to_display(&self, aligned: AlignedRowIndex) -> Option<DisplayRowIndex> {
        if aligned.0 >= self.total_aligned || self.segments.is_empty() {
            return None;
        }
        let seg_idx = self
            .segments
            .binary_search_by(|seg| {
                let start = seg.aligned_start();
                let end = start + seg.aligned_len();
                if aligned.0 < start {
                    std::cmp::Ordering::Greater
                } else if aligned.0 >= end {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .ok()?;

        match self.segments[seg_idx] {
            FoldSegment::Visible { start, .. } => {
                Some(DisplayRowIndex(self.display_offsets[seg_idx] + (aligned.0 - start)))
            }
            FoldSegment::Collapsed { .. } => Some(DisplayRowIndex(self.display_offsets[seg_idx])),
        }
    }

    /// Expands `count` lines from the top of a collapsed segment (`FR-11`).
    pub fn expand_down(&mut self, segment_idx: usize, count: usize) {
        let Some(FoldSegment::Collapsed { start, len }) = self.segments.get(segment_idx).copied() else {
            return;
        };
        if count >= len {
            self.expand_segment(segment_idx);
            return;
        }
        let mut next = Vec::with_capacity(self.segments.len() + 1);
        next.extend_from_slice(&self.segments[..segment_idx]);
        next.push(FoldSegment::Visible { start, len: count });
        next.push(FoldSegment::Collapsed {
            start: start + count,
            len: len - count,
        });
        next.extend_from_slice(&self.segments[segment_idx + 1..]);
        *self = Self::from_segments(self.total_aligned, next);
    }

    /// Expands `count` lines from the bottom of a collapsed segment (`FR-11`).
    pub fn expand_up(&mut self, segment_idx: usize, count: usize) {
        let Some(FoldSegment::Collapsed { start, len }) = self.segments.get(segment_idx).copied() else {
            return;
        };
        if count >= len {
            self.expand_segment(segment_idx);
            return;
        }
        let mut next = Vec::with_capacity(self.segments.len() + 1);
        next.extend_from_slice(&self.segments[..segment_idx]);
        next.push(FoldSegment::Collapsed {
            start,
            len: len - count,
        });
        next.push(FoldSegment::Visible {
            start: start + (len - count),
            len: count,
        });
        next.extend_from_slice(&self.segments[segment_idx + 1..]);
        *self = Self::from_segments(self.total_aligned, next);
    }

    /// Expands an entire collapsed segment.
    pub fn expand_segment(&mut self, segment_idx: usize) {
        let Some(FoldSegment::Collapsed { start, len }) = self.segments.get(segment_idx).copied() else {
            return;
        };
        let mut next = self.segments.clone();
        next[segment_idx] = FoldSegment::Visible { start, len };
        *self = Self::from_segments(self.total_aligned, next);
    }

    /// Expands every collapsed segment in the file.
    pub fn expand_all(&mut self) {
        *self = Self::unfolded(self.total_aligned);
    }

    /// Guarantees `aligned` is directly visible (expanding its enclosing collapsed segment if needed)
    /// and returns its resulting [`DisplayRowIndex`] (Core Invariant 4, `FR-15`).
    pub fn ensure_aligned_row_visible(&mut self, aligned: AlignedRowIndex) -> Option<DisplayRowIndex> {
        if aligned.0 >= self.total_aligned {
            return None;
        }
        if let Some(seg_idx) = self.segments.iter().position(|seg| {
            matches!(seg, FoldSegment::Collapsed { start, len } if aligned.0 >= *start && aligned.0 < *start + *len)
        }) {
            self.expand_segment(seg_idx);
        }
        self.aligned_to_display(aligned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::{FileDiffBody, compute_file_diff};
    use crate::types::DiffOptions;

    #[test]
    fn fold_projection_maps_and_expands_monotonically() {
        let mut left = Vec::new();
        let mut right = Vec::new();
        for i in 0..60 {
            left.push(format!("line {i}"));
            if i == 30 {
                right.push("CHANGED LINE 30".to_string());
            } else {
                right.push(format!("line {i}"));
            }
        }
        let l = left.join("\n");
        let r = right.join("\n");
        let FileDiffBody::Text(diff) = compute_file_diff(Some(l.as_bytes()), Some(r.as_bytes()), &DiffOptions::default()) else {
            panic!();
        };

        let mut fold = FoldProjection::from_diff(&diff, 3, true);
        // Leading collapsed (0..27), visible (27..34), trailing collapsed (34..60).
        assert_eq!(fold.display_len(), 1 + 7 + 1);
        assert!(matches!(
            fold.display_to_row(DisplayRowIndex(0)),
            Some(DisplayRow::FoldBanner { hidden_lines: 27, .. })
        ));

        // Expand 10 lines down from leading gap.
        fold.expand_down(0, 10);
        assert_eq!(fold.display_len(), 10 + 1 + 7 + 1);

        // Ensure hidden line 50 becomes directly visible (Core Invariant 4).
        let disp = fold.ensure_aligned_row_visible(AlignedRowIndex(50)).unwrap();
        assert_eq!(
            fold.display_to_row(disp),
            Some(DisplayRow::Aligned(AlignedRowIndex(50)))
        );

        // Monotonicity check across all aligned rows.
        let mut prev_disp = 0usize;
        for row in 0..diff.rows.len() {
            let d = fold.aligned_to_display(AlignedRowIndex(row)).unwrap().0;
            assert!(d >= prev_disp);
            prev_disp = d;
        }
    }
}
