//! Intersections of submission writes with ranges already refreshed in front.

pub(super) fn on() -> bool {
    crate::toggled!("VICTORY_TITLE_SPANS")
}

/// The hull of `[from, to)`'s intersections with `written`, if it meets any.
pub(super) fn hull(from: usize, to: usize, written: &[(usize, usize)]) -> Option<(usize, usize)> {
    written
        .iter()
        .map(|w| (w.0.max(from), w.1.min(to)))
        .filter(|w| w.0 < w.1)
        .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
}

