//! `VICTORY_LONG_FRAMES=1` (off by default) breaks down individual frames of
//! 50 ms or more. Set a threshold in milliseconds to focus on larger hitches.
//!
//! Port of lobomfz/VIctory-xmem PR #258 (author Jojonobody2). Run totals
//! include the amounts taken by the once-a-second meter, so a meter sample
//! cannot hide a long frame's work.

use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::host::{PREPARING, SUBMISSION_US};

/// A frame at least this long gets a line.
const LONG_MS: f32 = 50.0;
/// At most this many lines in a run.
const MAX_LINES: u64 = 5000;
/// Counters read: submission preparing and GPU wait (microseconds), title copies (microseconds,
/// bytes), texture refreshes (microseconds, bytes hashed).
const N: usize = 6;
static SUBMISSION_TAKEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static PREPARING_TAKEN: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

fn parse_threshold(value: Option<&str>) -> Option<f32> {
    match value.map(str::trim)? {
        "1" => Some(LONG_MS),
        value => value.parse::<f32>().ok().filter(|ms| ms.is_finite() && *ms > 0.0),
    }
}

fn threshold() -> Option<f32> {
    static THRESHOLD: OnceLock<Option<f32>> = OnceLock::new();
    *THRESHOLD.get_or_init(|| parse_threshold(std::env::var("VICTORY_LONG_FRAMES").ok().as_deref()))
}

fn due(ms: f32, threshold: f32, told: u64) -> bool {
    ms >= threshold && told < MAX_LINES
}

/// What a counter's total grew by. The totals wrap, and submitting threads take time back from
/// `PREPARING[0]` and `[2]`, so a total can go down between two frames: that reads as 0.
fn spent(now: u64, before: u64) -> u64 {
    let d = now.wrapping_sub(before);
    if d > u64::MAX / 2 { 0 } else { d }
}

fn total(live: &AtomicU64, taken: &AtomicU64) -> u64 {
    live.load(Ordering::Relaxed).wrapping_add(taken.load(Ordering::Relaxed))
}

fn totals() -> [u64; N] {
    [
        total(&SUBMISSION_US[0], &SUBMISSION_TAKEN[0]),
        total(&SUBMISSION_US[1], &SUBMISSION_TAKEN[1]),
        total(&PREPARING[0], &PREPARING_TAKEN[0]),
        total(&PREPARING[1], &PREPARING_TAKEN[1]),
        total(&PREPARING[2], &PREPARING_TAKEN[2]),
        total(&PREPARING[3], &PREPARING_TAKEN[3]),
    ]
}

fn take(live: &AtomicU64, taken: &AtomicU64) -> u64 {
    let value = live.swap(0, Ordering::Relaxed);
    taken.fetch_add(value, Ordering::Relaxed);
    value
}

pub(in crate::host) fn take_submission(index: usize) -> u64 {
    take(&SUBMISSION_US[index], &SUBMISSION_TAKEN[index])
}

pub(in crate::host) fn take_preparing(index: usize) -> u64 {
    take(&PREPARING[index], &PREPARING_TAKEN[index])
}

fn round(x: f64) -> f64 {
    (x * 100.0).round() / 100.0
}

/// A frame was presented, `interval_ms` after the one before.
pub(crate) fn frame(interval_ms: f32) {
    let Some(threshold) = threshold() else { return };
    static LAST: Mutex<Option<[u64; N]>> = Mutex::new(None);
    static TOLD: AtomicU64 = AtomicU64::new(0);
    let now = totals();
    let before = LAST.lock().unwrap_or_else(|e| e.into_inner()).replace(now);
    let Some(before) = before else { return };
    if !due(interval_ms, threshold, TOLD.load(Ordering::Relaxed)) {
        return;
    }
    TOLD.fetch_add(1, Ordering::Relaxed);
    let d: [u64; N] = std::array::from_fn(|i| spent(now[i], before[i]));
    tracing::info!(
        ms = round(f64::from(interval_ms)),
        preparing_ms = round(d[0] as f64 / 1e3),
        gpu_wait_ms = round(d[1] as f64 / 1e3),
        copy_ms = round(d[2] as f64 / 1e3),
        copy_mb = round(d[3] as f64 / 1e6),
        texture_ms = round(d[4] as f64 / 1e3),
        texture_mb = round(d[5] as f64 / 1e6),
        "long frame"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_long_from_fifty_ms() {
        assert!(!due(49.9, LONG_MS, 0));
        assert!(due(50.0, LONG_MS, 0));
        assert!(due(400.0, LONG_MS, 0));
    }

    #[test]
    fn the_cap_stops_the_lines() {
        assert!(due(60.0, LONG_MS, MAX_LINES - 1));
        assert!(!due(60.0, LONG_MS, MAX_LINES));
    }

    #[test]
    fn the_switch_accepts_default_and_explicit_thresholds() {
        assert_eq!(parse_threshold(None), None);
        assert_eq!(parse_threshold(Some("0")), None);
        assert_eq!(parse_threshold(Some("1")), Some(50.0));
        assert_eq!(parse_threshold(Some("150.5")), Some(150.5));
        assert_eq!(parse_threshold(Some("NaN")), None);
        assert!(!due(150.0, 150.5, 0));
        assert!(due(150.5, 150.5, 0));
    }

    #[test]
    fn sampling_a_live_counter_preserves_its_run_total() {
        let live = AtomicU64::new(115);
        let taken = AtomicU64::new(82);
        assert_eq!(take(&live, &taken), 115);
        assert_eq!(live.load(Ordering::Relaxed), 0);
        assert_eq!(total(&live, &taken), 197);
    }

    #[test]
    fn a_total_that_went_back_or_wrapped_reads_right() {
        assert_eq!(spent(130, 100), 30);
        assert_eq!(spent(100, 130), 0);
        assert_eq!(spent(5, u64::MAX - 4), 10);
    }
}
