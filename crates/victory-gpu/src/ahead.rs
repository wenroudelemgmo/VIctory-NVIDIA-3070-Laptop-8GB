//! Buffers of 64 KiB made ahead of the title's need for them.
//!
//! Every title buffer gets a copy of the host's, rounded up to 64 KiB, and with
//! `VICTORY_CARD_BUFFERS` a second one in the card's memory. Making one pair takes about
//! 0.8 ms (two committed resources, each waited for until its memory is there), and the title
//! asks for thousands in the frame a scene starts in: the first frame with a 3D scene of a new
//! game made 3,450 of them and stood for 2.8 s of its 4 s over them alone (run full1,
//! 2026-11-27, RTX 4070 SUPER + Ryzen 7 7800X3D), and while a scene streams in about a
//! thousand a second are made by the threads a frame waits for.
//!
//! A thread of low priority makes them while the title shows its logos and keeps some in
//! store afterwards (`VICTORY_BUFFERS_AHEAD=<n>`: that many at first, at most 1024 kept
//! afterwards; default 4096; `0`: none, every buffer is made when it is asked for, as before).
//! A buffer taken from here is what [`crate::host::Host::shared_buffer`] or
//! [`crate::host::Host::uav_buffer`] would have made then: new, zeroed, its memory there.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

/// The size of the buffers made ahead: what a title buffer of up to 64 KiB is rounded to.
pub(crate) const SIZE: u64 = 1 << 16;

/// Kept in store once the first lot is made.
const KEPT: usize = 1024;
/// Warm floor kept in [`SHARED`] under host memory pressure when plenty of
/// physical RAM is free (`crate::host::keeps_under_pressure`, 16 MiB).
const SHARED_PRESSURE_FLOOR: usize = 256;
/// VRAM budget percentage up to which [`CARD`] refills.
const CARD_FILL_PERCENT: u128 = 70;
/// VRAM budget percentage at or above which idle [`CARD`] buffers are
/// reclaimed, leaving a 15-point hysteresis band above [`CARD_FILL_PERCENT`].
const CARD_TRIM_PERCENT: u128 = 85;
/// Initial and maximum backoff after a failed pre-allocation in [`fill`].
const FAIL_BACKOFF_START_MS: u64 = 100;
const FAIL_BACKOFF_MAX_MS: u64 = 1_000;
/// Pause while host memory is pressured or commit headroom is critical.
const PRESSURE_PAUSE_MS: u64 = 200;

/// A buffer the CPU maps, and where.
struct Shared(ID3D12Resource, usize);

// SAFETY: D3D12 objects are free-threaded; the address is of the buffer's own mapping, which
// lives as long as it does.
unsafe impl Send for Shared {}

struct Card(ID3D12Resource);

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Card {}

static SHARED: Mutex<Vec<Shared>> = Mutex::new(Vec::new());
static CARD: Mutex<Vec<Card>> = Mutex::new(Vec::new());
/// Whether the title's buffers get a side in the card's memory (seen by `crate::shadow`).
static CARD_WANTED: AtomicBool = AtomicBool::new(false);
/// Taken from the store: buffers the CPU maps, buffers on the card.
static TAKEN: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

fn first() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        std::env::var("VICTORY_BUFFERS_AHEAD").ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(4096).min(16384)
    })
}

/// Starts the thread that makes the buffers, once. Called when the first title buffer of any
/// size gets a copy in the card's memory ([`want_card`]), which is in a run's first second:
/// the store is full long before the first frame with a scene (started at the first buffer of
/// [`SIZE`], as until run v1q of 2026-11-27, it was 46 s into the run and 2 s before that
/// frame: 1,806 of its 3,674 buffers were still made when asked for).
///
/// Not at the first buffer of ours of any kind: the tools make such buffers too, and `victory
/// warm` starts a process for every 40 pipelines. With 4,096 buffers made in each of them it
/// compiled 18 pipelines a second in place of 350 (2026-11-27, 88,604 pipelines).
pub(crate) fn start() {
    if first() == 0 {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if std::thread::Builder::new().name("victory-ahead".into()).spawn(fill).is_err() {
            tracing::warn!("no thread for the buffers made ahead: each is made when it is asked for");
        }
    });
}

/// Says that the title's buffers get a side in the card's memory, so such buffers are made
/// ahead from now on.
pub(crate) fn want_card() {
    CARD_WANTED.store(true, Ordering::Relaxed);
    start();
}

/// A buffer of [`SIZE`] the CPU maps, if one is in store.
pub(crate) fn shared() -> Option<(ID3D12Resource, *mut u8)> {
    if first() == 0 {
        return None;
    }
    let made = SHARED.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[0].fetch_add(1, Ordering::Relaxed);
    Some((made.0, made.1 as *mut u8))
}

/// A buffer of [`SIZE`] in the card's memory, if one is in store. Asking says that the
/// title's buffers get such a side, so they are made ahead from now on.
pub(crate) fn card() -> Option<ID3D12Resource> {
    if first() == 0 {
        return None;
    }
    CARD_WANTED.store(true, Ordering::Relaxed);
    let made = CARD.lock().unwrap_or_else(|e| e.into_inner()).pop()?;
    TAKEN[1].fetch_add(1, Ordering::Relaxed);
    Some(made.0)
}

fn card_has_room(memory: Option<[u64; 4]>) -> bool {
    memory.is_none_or(|[budget, used, ..]| {
        budget > 0 && u128::from(used.saturating_add(SIZE)) * 100 <= u128::from(budget) * CARD_FILL_PERCENT
    })
}

fn card_trim_limit(memory: Option<[u64; 4]>, critical: bool) -> Option<usize> {
    if critical {
        return Some(0);
    }
    let tight = memory.is_some_and(|[budget, used, ..]| {
        budget > 0 && u128::from(used) * 100 >= u128::from(budget) * CARD_TRIM_PERCENT
    });
    tight.then_some(0)
}

fn shared_trim_limit(pressured: bool, critical: bool, keeps_under_pressure: bool) -> Option<usize> {
    if critical {
        Some(0)
    } else if pressured {
        Some(if keeps_under_pressure { SHARED_PRESSURE_FLOOR } else { 0 })
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FillEvent {
    /// Host memory is pressured or commit headroom is critical (including the
    /// 500 ms `residency::allocation_error` window after an OOM).
    PressurePause,
    /// Neither store needs more buffers right now.
    Idle,
    /// Allocation attempt succeeded.
    Allocated,
    /// Allocation attempt failed while the device is still live.
    Failed,
}

/// Updates `backoff_ms` and returns `(next_backoff_ms, sleep_ms)` for a step
/// of [`fill`]. `PressurePause` preserves `backoff_ms` so sustained OOMs still
/// escalate `100 -> 200 -> 400 -> 800 -> 1000 ms` across intervening 500 ms
/// `critical_commit()` windows; only `Allocated` or `Idle` resets it to `0`.
fn step_backoff_ms(current_ms: u64, event: FillEvent) -> (u64, u64) {
    match event {
        FillEvent::PressurePause => (current_ms, PRESSURE_PAUSE_MS.max(current_ms)),
        FillEvent::Idle | FillEvent::Allocated => (0, 0),
        FillEvent::Failed => {
            let next = if current_ms == 0 {
                FAIL_BACKOFF_START_MS
            } else {
                current_ms.saturating_mul(2).min(FAIL_BACKOFF_MAX_MS)
            };
            (next, next)
        }
    }
}

fn trim_vec<T>(store: &Mutex<Vec<T>>, keep: usize) -> usize {
    let dropped: Vec<T> = {
        let mut vec = store.lock().unwrap_or_else(|e| e.into_inner());
        if vec.len() <= keep {
            return 0;
        }
        vec.drain(keep..).collect()
    };
    let count = dropped.len();
    // Drop COM resources outside the store mutex.
    drop(dropped);
    count
}

/// Releases idle pre-allocated buffers when VRAM or host memory is tight.
/// Called by the once-per-second host sweep.
pub(crate) fn trim(memory: Option<[u64; 4]>) {
    if first() == 0 {
        return;
    }
    let critical = crate::residency::critical_commit();
    let pressured = crate::residency::pressured();
    let keeps = crate::host::keeps_under_pressure();
    let freed_shared = shared_trim_limit(pressured, critical, keeps).map_or(0, |keep| trim_vec(&SHARED, keep));
    let freed_card = card_trim_limit(memory, critical).map_or(0, |keep| trim_vec(&CARD, keep));
    if freed_shared > 0 || freed_card > 0 {
        tracing::info!(
            freed_shared,
            freed_card,
            freed_shared_mb = (freed_shared as u64 * SIZE) >> 20,
            freed_card_mb = (freed_card as u64 * SIZE) >> 20,
            pressured,
            critical,
            "reclaimed idle 64 KiB ahead buffers"
        );
    }
}

/// Releases all idle pre-allocated buffers (hard flush or device removal).
pub(crate) fn drop_all() {
    let freed_shared = trim_vec(&SHARED, 0);
    let freed_card = trim_vec(&CARD, 0);
    if freed_shared > 0 || freed_card > 0 {
        tracing::info!(
            freed_shared,
            freed_card,
            freed_shared_mb = (freed_shared as u64 * SIZE) >> 20,
            freed_card_mb = (freed_card as u64 * SIZE) >> 20,
            "dropped all idle 64 KiB ahead buffers"
        );
    }
}

fn fill() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
        // SAFETY: this thread's own priority.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    }
    // (The first buffer may be asked for while the host is still being set up.)
    let mut waited = 0;
    let host = loop {
        if let Some(host) = crate::host::host() {
            break host;
        }
        waited += 1;
        if waited > 1200 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let began = std::time::Instant::now();
    let mut want = first();
    let mut said = false;
    let mut backoff_ms = 0u64;
    loop {
        if crate::residency::pressured() || crate::residency::critical_commit() {
            let (next, sleep_ms) = step_backoff_ms(backoff_ms, FillEvent::PressurePause);
            backoff_ms = next;
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
            continue;
        }
        let shared = SHARED.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card = CARD.lock().unwrap_or_else(|e| e.into_inner()).len();
        let card_wanted = CARD_WANTED.load(Ordering::Relaxed);
        // On the card only while it has room to spare: a store there must not take what
        // textures need (seven tenths of the budget; the title's own copies stop at eight).
        let card_room = card_wanted && card_has_room(host.video_memory());
        let (more_shared, more_card) = (shared < want, card < want && card_room);
        if !more_shared && !more_card {
            (backoff_ms, _) = step_backoff_ms(backoff_ms, FillEvent::Idle);
            if !said && shared >= want && (card >= want || !card_room) && card_wanted {
                said = true;
                tracing::info!(
                    "buffers of 64 KiB made ahead (VICTORY_BUFFERS_AHEAD={}): {} the CPU maps, {} on the card, in store {:.1} s after \
                     the first title buffer got its copy on the card; taken meanwhile {} and {}; from now on {} are kept",
                    first(),
                    shared,
                    card,
                    began.elapsed().as_secs_f64(),
                    TAKEN[0].load(Ordering::Relaxed),
                    TAKEN[1].load(Ordering::Relaxed),
                    first().min(KEPT)
                );
                want = first().min(KEPT);
            }
            std::thread::sleep(std::time::Duration::from_millis(if said { 20 } else { 50 }));
            continue;
        }
        let mut failed = false;
        if more_shared {
            match host.shared_buffer_now(SIZE) {
                Some((buffer, data)) => {
                    SHARED.lock().unwrap_or_else(|e| e.into_inner()).push(Shared(buffer, data as usize));
                }
                None => failed = true,
            }
        }
        if more_card && !failed {
            match host.uav_buffer(SIZE) {
                Some(buffer) => {
                    CARD.lock().unwrap_or_else(|e| e.into_inner()).push(Card(buffer));
                }
                None => failed = true,
            }
        }
        if failed {
            // SAFETY: plain query on a live D3D12 device.
            if unsafe { host.device.GetDeviceRemovedReason() }.is_err() {
                drop_all();
                tracing::info!("buffers of 64 KiB made ahead stopped: host device removed");
                return;
            }
            let (next, sleep_ms) = step_backoff_ms(backoff_ms, FillEvent::Failed);
            backoff_ms = next;
            std::thread::sleep(std::time::Duration::from_millis(sleep_ms));
        } else {
            (backoff_ms, _) = step_backoff_ms(backoff_ms, FillEvent::Allocated);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_room_and_trim_leave_a_hysteresis_band() {
        const BUDGET: u64 = 5000 << 20;
        let fill_edge = (BUDGET * CARD_FILL_PERCENT as u64) / 100;
        let trim_edge = (BUDGET * CARD_TRIM_PERCENT as u64) / 100;

        // Below 70%: refill allowed, no trim.
        assert!(card_has_room(Some([BUDGET, fill_edge - SIZE, 0, 0])));
        assert_eq!(card_trim_limit(Some([BUDGET, fill_edge - SIZE, 0, 0]), false), None);

        // Just past 70% up to below 85%: stop refilling, do not trim yet.
        assert!(!card_has_room(Some([BUDGET, fill_edge - SIZE + 1, 0, 0])));
        assert_eq!(card_trim_limit(Some([BUDGET, fill_edge + (100 << 20), 0, 0]), false), None);
        assert_eq!(card_trim_limit(Some([BUDGET, trim_edge - 1, 0, 0]), false), None);

        // At or above 85% (and over budget): reclaim all idle VRAM buffers.
        assert!(!card_has_room(Some([BUDGET, trim_edge, 0, 0])));
        assert_eq!(card_trim_limit(Some([BUDGET, trim_edge, 0, 0]), false), Some(0));
        assert_eq!(card_trim_limit(Some([BUDGET, BUDGET + (300 << 20), 0, 0]), false), Some(0));

        // Critical commit/OOM reclaims even when VRAM looks low or unknown.
        assert_eq!(card_trim_limit(Some([BUDGET, 500 << 20, 0, 0]), true), Some(0));
        assert_eq!(card_trim_limit(None, true), Some(0));

        // Zero budget refuses refill; missing DXGI stats on a live device still allow refill.
        assert!(!card_has_room(Some([0, 0, 0, 0])));
        assert_eq!(card_trim_limit(Some([0, 0, 0, 0]), false), None);
        assert!(card_has_room(None));
        assert_eq!(card_trim_limit(None, false), None);
    }

    #[test]
    fn shared_trim_tracks_pressure_physical_ram_and_critical_commit() {
        assert_eq!(shared_trim_limit(false, false, false), None);
        assert_eq!(shared_trim_limit(false, false, true), None);
        assert_eq!(shared_trim_limit(true, false, true), Some(SHARED_PRESSURE_FLOOR));
        assert_eq!(shared_trim_limit(true, false, false), Some(0));
        assert_eq!(shared_trim_limit(false, true, true), Some(0));
        assert_eq!(shared_trim_limit(true, true, true), Some(0));
        assert_eq!(shared_trim_limit(true, true, false), Some(0));
    }

    #[test]
    fn allocation_failure_backoff_doubles_to_cap_and_resets_on_success() {
        let mut backoff = 0;
        let mut seen = Vec::new();
        for _ in 0..6 {
            let (next, sleep) = step_backoff_ms(backoff, FillEvent::Failed);
            assert_eq!(next, sleep);
            backoff = next;
            seen.push(backoff);
        }
        assert_eq!(seen, [100, 200, 400, 800, 1_000, 1_000]);
        assert_eq!(step_backoff_ms(backoff, FillEvent::Allocated), (0, 0));
        assert_eq!(step_backoff_ms(backoff, FillEvent::Idle), (0, 0));
    }

    #[test]
    fn sustained_oom_escalates_across_critical_commit_pauses_and_resets_on_recovery() {
        // Without prior failure, a pressure pause sleeps PRESSURE_PAUSE_MS and keeps backoff at 0.
        assert_eq!(step_backoff_ms(0, FillEvent::PressurePause), (0, PRESSURE_PAUSE_MS));

        // Simulate repeated OOM failures interspersed with 500 ms `critical_commit()` pauses:
        // backoff must still climb 100 -> 200 -> 400 -> 800 -> 1000 ms rather than resetting.
        let mut backoff = 0;
        let mut failure_sleeps = Vec::new();
        let mut pause_sleeps = Vec::new();
        for _ in 0..6 {
            let (next, fail_sleep) = step_backoff_ms(backoff, FillEvent::Failed);
            backoff = next;
            failure_sleeps.push(fail_sleep);

            // Two pressure-pause iterations during the 500 ms OOM window preserve `backoff`.
            for _ in 0..2 {
                let (kept, pause_sleep) = step_backoff_ms(backoff, FillEvent::PressurePause);
                assert_eq!(kept, backoff);
                backoff = kept;
                pause_sleeps.push(pause_sleep);
            }
        }
        assert_eq!(failure_sleeps, [100, 200, 400, 800, 1_000, 1_000]);
        assert_eq!(
            pause_sleeps,
            [200, 200, 200, 200, 400, 400, 800, 800, 1_000, 1_000, 1_000, 1_000]
        );

        // Once memory recovers and an allocation succeeds, backoff resets immediately.
        assert_eq!(step_backoff_ms(backoff, FillEvent::Allocated), (0, 0));
    }

    #[test]
    fn trim_vec_reclaims_excess_and_drops_outside_the_lock() {
        use std::sync::Arc;

        struct Probe {
            store: Arc<Mutex<Vec<Probe>>>,
            dropped_unlocked: Arc<AtomicUsize>,
        }

        impl Drop for Probe {
            fn drop(&mut self) {
                assert!(self.store.try_lock().is_ok(), "reclaimed buffer dropped while store mutex was held");
                self.dropped_unlocked.fetch_add(1, Ordering::Relaxed);
            }
        }

        let store = Arc::new(Mutex::new(Vec::new()));
        let dropped_unlocked = Arc::new(AtomicUsize::new(0));
        {
            let mut vec = store.lock().unwrap();
            for _ in 0..10 {
                vec.push(Probe { store: Arc::clone(&store), dropped_unlocked: Arc::clone(&dropped_unlocked) });
            }
        }

        assert_eq!(trim_vec(&store, 12), 0);
        assert_eq!(store.lock().unwrap().len(), 10);
        assert_eq!(dropped_unlocked.load(Ordering::Relaxed), 0);

        assert_eq!(trim_vec(&store, 4), 6);
        assert_eq!(store.lock().unwrap().len(), 4);
        assert_eq!(dropped_unlocked.load(Ordering::Relaxed), 6);

        assert_eq!(trim_vec(&store, 0), 4);
        assert_eq!(store.lock().unwrap().len(), 0);
        assert_eq!(dropped_unlocked.load(Ordering::Relaxed), 10);
    }

    #[test]
    fn trim_vec_drops_real_d3d12_buffers_cleanly() {
        let Some(host) = crate::host::host() else { return };
        let (s0, p0) = host.shared_buffer_own(SIZE).expect("first shared ahead buffer");
        let (s1, p1) = host.shared_buffer_own(SIZE).expect("second shared ahead buffer");
        let c0 = host.uav_buffer(SIZE).expect("first card ahead buffer");
        let c1 = host.uav_buffer(SIZE).expect("second card ahead buffer");

        let shared = Mutex::new(vec![Shared(s0, p0 as usize), Shared(s1, p1 as usize)]);
        let card = Mutex::new(vec![Card(c0), Card(c1)]);

        assert_eq!(trim_vec(&shared, 1), 1);
        assert_eq!(shared.lock().unwrap().len(), 1);
        assert_eq!(trim_vec(&shared, 0), 1);
        assert!(shared.lock().unwrap().is_empty());

        assert_eq!(trim_vec(&card, 0), 2);
        assert!(card.lock().unwrap().is_empty());

        // SAFETY: plain query on a live D3D12 device.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
    }
}
