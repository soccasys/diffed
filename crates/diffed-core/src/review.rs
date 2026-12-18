use std::collections::HashMap;

use crate::types::{ContentDigest, FileIdentity};

/// Per-file review status within the active window session (`FR-17`, `FR-18`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileReviewStatus {
    Unreviewed,
    Reviewed,
    ChangedSinceReviewed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReviewRecord {
    Reviewed { digest: ContentDigest },
    ChangedSinceReviewed,
}

/// Summary progress metrics for the active multi-file comparison (`FR-17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReviewProgress {
    pub reviewed: usize,
    pub total: usize,
    pub changed_since_reviewed: usize,
}

/// Session-scoped, in-memory review state (`FR-17`, `FR-18`, Core Invariant 5).
///
/// Never persists files to disk in v1.
#[derive(Debug, Clone, Default)]
pub struct ReviewState {
    records: HashMap<FileIdentity, ReviewRecord>,
}

impl ReviewState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.records.clear();
    }

    pub fn status(&self, id: &FileIdentity) -> FileReviewStatus {
        match self.records.get(id) {
            Some(ReviewRecord::Reviewed { .. }) => FileReviewStatus::Reviewed,
            Some(ReviewRecord::ChangedSinceReviewed) => FileReviewStatus::ChangedSinceReviewed,
            None => FileReviewStatus::Unreviewed,
        }
    }

    pub fn mark_reviewed(&mut self, id: FileIdentity, digest: ContentDigest) {
        self.records.insert(id, ReviewRecord::Reviewed { digest });
    }

    pub fn unmark_reviewed(&mut self, id: &FileIdentity) {
        self.records.remove(id);
    }

    pub fn toggle_reviewed(&mut self, id: FileIdentity, digest: ContentDigest) -> FileReviewStatus {
        match self.status(&id) {
            FileReviewStatus::Reviewed => {
                self.records.remove(&id);
                FileReviewStatus::Unreviewed
            }
            FileReviewStatus::Unreviewed | FileReviewStatus::ChangedSinceReviewed => {
                self.records.insert(id, ReviewRecord::Reviewed { digest });
                FileReviewStatus::Reviewed
            }
        }
    }

    /// Reconciles reviewed records against refreshed file digests (`FR-18`, Core Invariant 5).
    ///
    /// Any file previously marked reviewed whose `ContentDigest` changed is automatically
    /// un-reviewed and flagged `ChangedSinceReviewed`. Identical digests retain `Reviewed`.
    pub fn reconcile<'a, I>(&mut self, entries: I)
    where
        I: IntoIterator<Item = (&'a FileIdentity, ContentDigest)>,
    {
        for (id, new_digest) in entries {
            if let Some(ReviewRecord::Reviewed { digest }) = self.records.get(id).copied()
                && digest != new_digest
            {
                self.records
                    .insert(id.clone(), ReviewRecord::ChangedSinceReviewed);
            }
        }
    }

    /// Computes review progress across the currently visible snapshot entries.
    pub fn progress<'a, I>(&self, entry_ids: I) -> ReviewProgress
    where
        I: IntoIterator<Item = &'a FileIdentity>,
    {
        let mut p = ReviewProgress::default();
        for id in entry_ids {
            p.total += 1;
            match self.status(id) {
                FileReviewStatus::Reviewed => p.reviewed += 1,
                FileReviewStatus::ChangedSinceReviewed => p.changed_since_reviewed += 1,
                FileReviewStatus::Unreviewed => {}
            }
        }
        p
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ChangeStatus, RelPath};

    #[test]
    fn stale_review_invalidation_clears_only_changed_files() {
        let mut state = ReviewState::new();
        let f1 = FileIdentity::new(RelPath::new("src/a.rs"));
        let f2 = FileIdentity::new(RelPath::new("src/b.rs"));

        let d1 = ContentDigest::from_sides(Some(b"old"), Some(b"new1"), ChangeStatus::Modified, None, None);
        let d2 = ContentDigest::from_sides(Some(b"old"), Some(b"new2"), ChangeStatus::Modified, None, None);

        state.mark_reviewed(f1.clone(), d1);
        state.mark_reviewed(f2.clone(), d2);
        assert_eq!(state.progress([&f1, &f2]), ReviewProgress { reviewed: 2, total: 2, changed_since_reviewed: 0 });

        // f1 changes on disk; f2 stays identical.
        let d1_changed = ContentDigest::from_sides(Some(b"old"), Some(b"new1-edited"), ChangeStatus::Modified, None, None);
        state.reconcile([(&f1, d1_changed), (&f2, d2)]);

        assert_eq!(state.status(&f1), FileReviewStatus::ChangedSinceReviewed);
        assert_eq!(state.status(&f2), FileReviewStatus::Reviewed);
        assert_eq!(
            state.progress([&f1, &f2]),
            ReviewProgress {
                reviewed: 1,
                total: 2,
                changed_since_reviewed: 1,
            }
        );

        // Re-marking f1 reviewed clears the stale badge.
        assert_eq!(state.toggle_reviewed(f1.clone(), d1_changed), FileReviewStatus::Reviewed);
        assert_eq!(state.status(&f1), FileReviewStatus::Reviewed);
    }
}
