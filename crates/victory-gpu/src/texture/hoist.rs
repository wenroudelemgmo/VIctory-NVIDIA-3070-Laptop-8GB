//! Uploads of textures picked by index put in the order lists are submitted,
//! not the order they were translated (`VICTORY_THIN_UPLOAD_ORDER`, on unless
//! `0`, with thin lists, `crate::list::thin`).
//!
//! Adapted cleanly from `TrustNo1/Darner` commit `623f176` / MiniVI `83961cd91` (GPL-3.0).
//! Submission watermarks follow Darner 3c8469ce6.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::PreludeUpload;

/// Whether `VICTORY_THIN_UPLOAD_ORDER` is enabled (on unless `0`).
fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_THIN_UPLOAD_ORDER").is_none_or(|v| v != "0"))
}

/// Whether uploads recorded by texture passes are claimed by the next submission ([`take`]).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = wanted() && crate::list::thin::on();
        if on {
            tracing::info!(
                limit_us = wait_limit().as_micros() as u64,
                "thin lists: uploads recorded by texture passes are claimed by the next submission (VICTORY_THIN_UPLOAD_ORDER)"
            );
        }
        on
    })
}

/// Maximum microseconds a submission waits for its in-flight passes
/// (`VICTORY_THIN_UPLOAD_WAIT_US`, defaults to 50,000 us).
pub(crate) fn wait_limit() -> Duration {
    static US: OnceLock<u64> = OnceLock::new();
    Duration::from_micros(*US.get_or_init(|| {
        std::env::var("VICTORY_THIN_UPLOAD_WAIT_US")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(50_000)
    }))
}

thread_local! {
    /// Guards this thread holds so [`Hoist::take`] does not wait on itself.
    static HELD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Queue paired with monotonically numbered in-flight passes.
struct Hoist<T> {
    queue: Mutex<Vec<T>>,
    opened: AtomicU64,
    live: Mutex<BTreeSet<u64>>,
    ended: Condvar,
}

struct Taken<T> {
    items: Vec<T>,
    waited: Duration,
    timed_out: bool,
}

/// Keeps a pass visible to submissions until its uploads are queued.
pub(crate) struct Open<'a, T> {
    hoist: &'a Hoist<T>,
    number: u64,
}

impl<T> Hoist<T> {
    const fn new() -> Self {
        Self {
            queue: Mutex::new(Vec::new()),
            opened: AtomicU64::new(0),
            live: Mutex::new(BTreeSet::new()),
            ended: Condvar::new(),
        }
    }

    fn opened(&self) -> u64 {
        self.opened.load(SeqCst)
    }

    fn open(&self) -> Open<'_, T> {
        // A list that sees this number at close must also see the live pass.
        let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
        let number = self.opened() + 1;
        live.insert(number);
        self.opened.store(number, SeqCst);
        HELD.set(HELD.get() + 1);
        Open { hoist: self, number }
    }

    fn push(&self, item: T) {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).push(item);
    }

    /// Waits up to `limit` for open passes through the lists' latest close.
    /// An unknown list waits for every pass open when the take begins.
    fn take(&self, before: Option<u64>, limit: Duration) -> Taken<T> {
        let before = before.unwrap_or_else(|| self.opened());
        let mut waited = Duration::ZERO;
        let mut timed_out = false;
        if HELD.get() == 0 {
            let mut live = self.live.lock().unwrap_or_else(|e| e.into_inner());
            if live.first().is_some_and(|&n| n <= before) {
                let started = Instant::now();
                while live.first().is_some_and(|&n| n <= before) {
                    let left = limit.saturating_sub(started.elapsed());
                    if left.is_zero() {
                        timed_out = true;
                        break;
                    }
                    live = self.ended.wait_timeout(live, left).unwrap_or_else(|e| e.into_inner()).0;
                }
                waited = started.elapsed();
            }
        }
        let items = std::mem::take(&mut *self.queue.lock().unwrap_or_else(|e| e.into_inner()));
        Taken { items, waited, timed_out }
    }
}

impl<T> Drop for Open<'_, T> {
    fn drop(&mut self) {
        HELD.set(HELD.get().saturating_sub(1));
        self.hoist.live.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.number);
        self.hoist.ended.notify_all();
    }
}

static HOISTED: Hoist<PreludeUpload> = Hoist::new();

static STATS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];

pub(crate) fn open() -> Open<'static, PreludeUpload> {
    HOISTED.open()
}

pub(crate) fn push(upload: PreludeUpload) {
    STATS[0].fetch_add(1, Relaxed);
    HOISTED.push(upload);
}

/// Watermark recorded after a list's texture reads have all been recorded.
pub(crate) fn opened() -> u64 {
    HOISTED.opened()
}

pub(crate) fn take(before: Option<u64>) -> Vec<PreludeUpload> {
    let taken = HOISTED.take(before, wait_limit());
    let us = taken.waited.as_micros() as u64;
    if us > 0 {
        STATS[5].fetch_add(1, Relaxed);
        STATS[6].fetch_add(us, Relaxed);
        STATS[7].fetch_max(us, Relaxed);
    }
    STATS[8].fetch_add(u64::from(taken.timed_out), Relaxed);
    taken.items
}

pub(crate) fn claimed(claimed: usize, idle: usize) {
    STATS[1].fetch_add(claimed as u64, Relaxed);
    STATS[2].fetch_add(idle as u64, Relaxed);
}

pub(crate) fn own_list(again: bool) {
    STATS[if again { 4 } else { 3 }].fetch_add(1, Relaxed);
}

pub(crate) fn line() {
    if !on() {
        return;
    }
    let [pushed, moved, idle, skipped, again, waits, wait_us, longest, timeouts] =
        STATS.each_ref().map(|s| s.swap(0, Relaxed));
    tracing::info!(
        "thin upload order: {pushed} uploads queued, {moved} claimed ahead ({idle} idle), \
         {skipped} skipped by own list ({again} uploaded again); waited {waits} times ({wait_us} us total, max {longest} us, {timeouts} timeouts)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn take_drains_without_waiting() {
        let hoist = Hoist::<u32>::new();
        hoist.push(1);
        hoist.push(2);
        let taken = hoist.take(None, Duration::from_secs(5));
        assert!(!taken.timed_out);
        assert_eq!(taken.items, vec![1, 2]);
        assert!(hoist.take(None, Duration::from_secs(5)).items.is_empty());
    }

    #[test]
    fn take_waits_for_open_pass_until_pushed() {
        let hoist = Arc::new(Hoist::<u32>::new());
        let (opened_tx, opened_rx) = std::sync::mpsc::channel();
        let pass = {
            let hoist = hoist.clone();
            std::thread::spawn(move || {
                let open = hoist.open();
                opened_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(30));
                hoist.push(7);
                drop(open);
            })
        };
        opened_rx.recv().unwrap();
        let taken = hoist.take(Some(hoist.opened()), Duration::from_secs(10));
        assert!(!taken.timed_out);
        assert_eq!(taken.items, vec![7]);
        pass.join().unwrap();
    }

    #[test]
    fn take_times_out() {
        let hoist = Arc::new(Hoist::<u32>::new());
        let release = Arc::new(AtomicBool::new(false));
        let (opened_tx, opened_rx) = std::sync::mpsc::channel();
        let pass = {
            let (hoist, release) = (hoist.clone(), release.clone());
            std::thread::spawn(move || {
                let open = hoist.open();
                opened_tx.send(()).unwrap();
                while !release.load(SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                hoist.push(9);
                drop(open);
            })
        };
        opened_rx.recv().unwrap();
        let taken = hoist.take(None, Duration::from_millis(20));
        assert!(taken.timed_out);
        assert!(taken.items.is_empty());
        assert!(taken.waited >= Duration::from_millis(15));
        release.store(true, SeqCst);
        pass.join().unwrap();
        let taken = hoist.take(None, Duration::from_secs(5));
        assert_eq!(taken.items, vec![9]);
    }

    #[test]
    fn take_inside_a_pass_does_not_wait_for_itself() {
        let hoist = Hoist::<u32>::new();
        let _open = hoist.open();
        let taken = hoist.take(None, Duration::from_secs(5));
        assert!(!taken.timed_out);
        assert!(taken.waited < Duration::from_secs(1));
    }

    #[test]
    fn a_close_mark_ignores_later_passes_but_an_unknown_list_waits() {
        let hoist = Hoist::<u32>::new();
        hoist.push(1);
        let mark = hoist.opened();
        std::thread::scope(|scope| {
            let _late = hoist.open();
            scope.spawn(|| {
                let quick = hoist.take(Some(mark), Duration::ZERO);
                assert_eq!(quick.items, vec![1]);
                assert_eq!(quick.waited, Duration::ZERO);
                assert!(!quick.timed_out);
                assert!(hoist.take(None, Duration::ZERO).timed_out);
            }).join().unwrap();
            hoist.push(2);
        });
        assert_eq!(hoist.take(None, Duration::ZERO).items, vec![2]);
    }
}
