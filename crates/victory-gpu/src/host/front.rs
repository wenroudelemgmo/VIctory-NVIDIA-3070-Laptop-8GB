//! Per-list incremental front-refresh folding ([`FrontAcc`]) and zero-alloc
//! submission-wide span joining ([`fold_copies`]).
//!
//! Maintained on [`Deferred`] during parallel command-list recording so
//! `Batch::copy_spans` and `Batch::refresh_front` on `victory-submit` merge
//! O(unique copies) summaries instead of rescanning thousands of raw steps.

use super::{ByCopy, Step};

/// Maximum retained scratch capacity in [`FrontAcc::clear`].
const CAP_MOST: usize = 512;

/// Incremental per-list summary of `Step::Refresh`, `Step::GpuWrite`, and
/// `Step::Texture` maintained during recording.
pub(super) struct FrontAcc {
    /// Per touched copy in order of first touch:
    /// `(copy_key, pre_write_from, pre_write_to, written_by_shaders)`.
    copies: Vec<(usize, usize, usize, bool)>,
    copies_at: ByCopy<usize>,
    copies_last: usize,
    /// Per refreshed copy in order of first refresh:
    /// `(shadow, min_from, max_to)` across all refreshes (before or after writes).
    whole: Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, usize)>,
    whole_at: ByCopy<usize>,
    whole_last: usize,
    /// Staged texture uploads in order.
    textures: Vec<std::sync::Arc<crate::texture::Staging>>,
    /// Set when steps are spliced out of order (e.g. `take_coming`); rebuilt
    /// lazily from `&[Step]` on submission.
    pub(super) dirty: bool,
}

impl Default for FrontAcc {
    fn default() -> Self {
        Self {
            copies: Vec::new(),
            copies_at: ByCopy::default(),
            copies_last: usize::MAX,
            whole: Vec::new(),
            whole_at: ByCopy::default(),
            whole_last: usize::MAX,
            textures: Vec::new(),
            dirty: false,
        }
    }
}

impl FrontAcc {
    #[inline]
    pub(super) fn on_refresh(&mut self, shadow: &std::sync::Arc<crate::shadow::Shadow>, from: usize, len: usize) {
        if self.dirty {
            return;
        }
        let to = from + len;
        let key = std::sync::Arc::as_ptr(shadow) as usize;
        let wi = if self
            .whole
            .get(self.whole_last)
            .is_some_and(|w| std::sync::Arc::as_ptr(&w.0) as usize == key)
        {
            self.whole_last
        } else {
            *self.whole_at.entry(key).or_insert_with(|| {
                self.whole.push((shadow.clone(), usize::MAX, 0));
                self.whole.len() - 1
            })
        };
        self.whole_last = wi;
        let w = &mut self.whole[wi];
        (w.1, w.2) = (w.1.min(from), w.2.max(to));

        let ci = if self.copies.get(self.copies_last).is_some_and(|c| c.0 == key) {
            self.copies_last
        } else {
            *self.copies_at.entry(key).or_insert_with(|| {
                self.copies.push((key, usize::MAX, 0, false));
                self.copies.len() - 1
            })
        };
        self.copies_last = ci;
        let c = &mut self.copies[ci];
        if !c.3 {
            (c.1, c.2) = (c.1.min(from), c.2.max(to));
        }
    }

    #[inline]
    pub(super) fn on_gpu_write(&mut self, key: usize) {
        if self.dirty {
            return;
        }
        let ci = if self.copies.get(self.copies_last).is_some_and(|c| c.0 == key) {
            self.copies_last
        } else {
            *self.copies_at.entry(key).or_insert_with(|| {
                self.copies.push((key, usize::MAX, 0, false));
                self.copies.len() - 1
            })
        };
        self.copies_last = ci;
        self.copies[ci].3 = true;
    }

    #[inline]
    pub(super) fn on_texture(&mut self, staging: &std::sync::Arc<crate::texture::Staging>) {
        if !self.dirty {
            self.textures.push(staging.clone());
        }
    }

    pub(super) fn clear(&mut self) {
        self.copies.clear();
        if self.copies.capacity() > CAP_MOST {
            self.copies.shrink_to(CAP_MOST);
        }
        self.copies_at.clear();
        if self.copies_at.capacity() > CAP_MOST {
            self.copies_at.shrink_to(CAP_MOST);
        }
        self.copies_last = usize::MAX;
        self.whole.clear();
        if self.whole.capacity() > CAP_MOST {
            self.whole.shrink_to(CAP_MOST);
        }
        self.whole_at.clear();
        if self.whole_at.capacity() > CAP_MOST {
            self.whole_at.shrink_to(CAP_MOST);
        }
        self.whole_last = usize::MAX;
        self.textures.clear();
        if self.textures.capacity() > CAP_MOST {
            self.textures.shrink_to(CAP_MOST);
        }
        self.dirty = false;
    }

    pub(super) fn rebuild(&mut self, steps: &[Step]) {
        self.clear();
        for step in steps {
            match step {
                Step::Refresh(shadow, from, len) => self.on_refresh(shadow, *from, *len),
                Step::GpuWrite(shadow, ..) => self.on_gpu_write(std::sync::Arc::as_ptr(shadow) as usize),
                Step::Texture(staging) => self.on_texture(staging),
                _ => {}
            }
        }
    }

    #[inline]
    pub(super) fn copies(&self) -> &[(usize, usize, usize, bool)] {
        &self.copies
    }

    #[inline]
    pub(super) fn whole(&self) -> &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)] {
        &self.whole
    }

    #[inline]
    pub(super) fn textures(&self) -> &[std::sync::Arc<crate::texture::Staging>] {
        &self.textures
    }
}

/// Folds one list's pre-folded `copies` summary into submission-wide front
/// spans for submission part `part` (1-based; incremented at each `Touch::Part`).
/// Produces the exact same spans in the exact same order as `front_spans_into`.
#[inline]
pub(super) fn fold_copies(
    copies: &[(usize, usize, usize, bool)],
    part: u32,
    at: &mut ByCopy<usize>,
    spans: &mut Vec<(usize, usize, usize)>,
    given: &mut Vec<u32>,
) {
    for &(key, from, to, written) in copies {
        let i = *at.entry(key).or_insert_with(|| {
            spans.push((key, usize::MAX, 0));
            given.push(0);
            spans.len() - 1
        });
        if given[i] != part && from < to {
            let span = &mut spans[i];
            (span.1, span.2) = (span.1.min(from), span.2.max(to));
        }
        if written {
            given[i] = part;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{Touch, front_spans};
    use crate::shadow::Shadow;
    use std::sync::Arc;

    #[test]
    fn incremental_front_fold_matches_sequential_front_spans_across_parts() {
        let a = Shadow::unbacked(0x1000, std::ptr::null_mut(), 4096, true);
        let b = Shadow::unbacked(0x2000, std::ptr::null_mut(), 4096, true);
        let c = Shadow::unbacked(0x3000, std::ptr::null_mut(), 4096, true);
        let ka = Arc::as_ptr(&a) as usize;
        let kb = Arc::as_ptr(&b) as usize;
        let kc = Arc::as_ptr(&c) as usize;

        // List 0: refresh a [10,20), write a, refresh a [30,40) (post-write), refresh b [5,15)
        let mut l0 = FrontAcc::default();
        l0.on_refresh(&a, 10, 10);
        l0.on_gpu_write(ka);
        l0.on_refresh(&a, 30, 10);
        l0.on_refresh(&b, 5, 10);

        // List 1 (same part 1): refresh a [0,5) (suppressed by part 1 write), refresh b [12,25), write b
        let mut l1 = FrontAcc::default();
        l1.on_refresh(&a, 0, 5);
        l1.on_refresh(&b, 12, 13);
        l1.on_gpu_write(kb);

        // List 2 (new part 2): refresh a [100,120) (counted in part 2!), refresh c [0,8), write c, refresh c [16,24)
        let mut l2 = FrontAcc::default();
        l2.on_refresh(&a, 100, 20);
        l2.on_refresh(&c, 0, 8);
        l2.on_gpu_write(kc);
        l2.on_refresh(&c, 16, 8);

        let expected = front_spans(
            [
                Touch::Refresh(ka, 10, 20),
                Touch::Write(ka),
                Touch::Refresh(ka, 30, 40),
                Touch::Refresh(kb, 5, 15),
                Touch::Refresh(ka, 0, 5),
                Touch::Refresh(kb, 12, 25),
                Touch::Write(kb),
                Touch::Part,
                Touch::Refresh(ka, 100, 120),
                Touch::Refresh(kc, 0, 8),
                Touch::Write(kc),
                Touch::Refresh(kc, 16, 24),
            ]
            .into_iter(),
        );

        let lists = [&l0, &l1, &l2];
        let parts = [2usize];
        let mut at = ByCopy::default();
        let mut spans = Vec::new();
        let mut given = Vec::new();
        let mut part = 1u32;
        for (n, f) in lists.iter().enumerate() {
            if parts.contains(&n) {
                part += 1;
            }
            fold_copies(f.copies(), part, &mut at, &mut spans, &mut given);
        }
        spans.retain(|s| s.1 < s.2);
        assert_eq!(spans, expected);

        // Also verify dirty rebuild matches incremental state for l0.
        let steps = vec![
            Step::Refresh(a.clone(), 10, 10),
            Step::GpuWrite(a.clone(), 10, 10),
            Step::Refresh(a.clone(), 30, 10),
            Step::Refresh(b.clone(), 5, 10),
        ];
        let mut rebuilt = FrontAcc::default();
        rebuilt.dirty = true;
        rebuilt.rebuild(&steps);
        assert_eq!(rebuilt.copies(), l0.copies());
        assert_eq!(rebuilt.whole().len(), 2);
        assert_eq!((rebuilt.whole()[0].1, rebuilt.whole()[0].2), (10, 40));
        assert_eq!((rebuilt.whole()[1].1, rebuilt.whole()[1].2), (5, 15));
    }
}
