//! Periodic background idle-memory sweeping (`VICTORY_SWEEP_ASYNC=1`: off the submit thread)
//! and submission retirement lag tuning (`VICTORY_BURY_LAG`, `VICTORY_LANDED_LAG`).

use super::*;

/// Parses `VICTORY_SWEEP_ASYNC` (default inline, `"1"` enables the worker).
fn parse_sweep_async(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| v.trim() == "1")
}

pub(super) fn sweep_async_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_sweep_async(std::env::var("VICTORY_SWEEP_ASYNC").ok().as_deref()))
}

/// Once a second, runs idle-memory sweeping on the submission thread or on the worker.
/// (copies of windows of title memory, staging buffers, host copies of
/// textures the title fills, empty pool blocks, and spare chunks).
/// `VICTORY_SWEEP=0` keeps everything; `VICTORY_SWEEP_ASYNC=1` runs off-thread.
pub(super) fn trigger_sweep() {
    // The in-place probe and census, if asked for (`VICTORY_INPLACE_PROBE`).
    crate::inplace::tick();
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_SWEEP").is_none_or(|v| v != "0")) {
        return;
    }
    // Slot eviction chosen off this thread since the last sweep: carried out
    // here, at every submission's sweep (`VICTORY_SLOT_EVICT_ASIDE`).
    crate::resource::slot_evict_ready();
    let urgent = crate::draw::take_idle_reclaim_request();
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = now_ms();
    let last = LAST.load(Ordering::Relaxed);
    let due = now >= last.saturating_add(1000)
        && LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();
    if !due && !urgent {
        return;
    }
    if !sweep_async_on() {
        if urgent && !due {
            crate::resource::let_go_idle();
        } else {
            sweep_once(now);
        }
        return;
    }
    type WorkerSignal = std::sync::Arc<(Mutex<bool>, std::sync::Condvar)>;
    static WORKER: OnceLock<Option<WorkerSignal>> = OnceLock::new();
    let signal = WORKER.get_or_init(|| {
        let pair = std::sync::Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let worker_pair = pair.clone();
        let spawned = std::thread::Builder::new().name("victory-sweep".into()).spawn(move || {
            #[cfg(windows)]
            // SAFETY: sets this background sweep thread's own scheduling priority to normal.
            unsafe {
                use windows_sys::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_NORMAL,
                };
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL);
            }
            let (lock, cv) = &*worker_pair;
            loop {
                {
                    let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while !*pending {
                        pending = cv.wait(pending).unwrap_or_else(|e| e.into_inner());
                    }
                    *pending = false;
                }
                let tick = now_ms();
                if let Err(payload) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sweep_once(tick)))
                {
                    let msg = payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("non-string panic payload");
                    tracing::warn!(error = msg, "victory-sweep iteration panicked");
                }
            }
        });
        match spawned {
            Ok(_) => Some(pair),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "could not spawn victory-sweep thread; falling back to inline sweep"
                );
                None
            }
        }
    });
    match signal {
        Some(pair) => {
            let (lock, cv) = &**pair;
            if let Ok(mut pending) = lock.try_lock() {
                *pending = true;
                cv.notify_one();
            }
        }
        None => sweep_once(now),
    }
}

fn sweep_once(now: u64) {
    let _aside = sweep_free::During::begin();
    #[cfg(feature = "diagnostics")]
    crate::book::check();
    crate::residency::refresh();
    #[cfg(windows)]
    crate::descriptor::release_stale_slots();
    // (Every sweep: the send memory in use lately, which its trim keeps.)
    send::tick();
    let pressured = crate::residency::pressured();
    let critical = crate::residency::critical_commit();
    if pressured {
        if idle_reclaim() && (critical || !keep_host_buffers() || card_over_budget_lately()) {
            crate::list::trim_idle(now);
        }
        trim_preludes_on_pressure(critical);
        if critical {
            parts::trim_barriers();
        }
        trim_spare_uploads();
        trim_spare_chunks();
        crate::texback::sweep_read_backs();
        send::trim();
        crate::texture::trim_spare_linear();
    }
    crate::shadow::trim_snapshot_pool(pressured);
    uav_pool::sweep_uav_spare();
    let video = host().and_then(|h| h.video_memory());
    crate::ahead::trim_buffer_pools(pressured, video);
    crate::pool::room(video);
    memory_now(video);
    crate::pipeline::trim_library();
    crate::shadow::let_go_idle();
    crate::texture::let_go_idle();
    crate::resource::let_go_idle();
}

fn parse_bury_lag(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse().ok()).unwrap_or(64)
}

/// How many submissions later than it could (the last one that may use it
/// has finished) an object let go is dropped, and a host list that has run
/// is reset. With async submit and `VICTORY_PRESENT_RELEASE=2`, the title
/// recorded up to 53 lists ahead of the sender in V17-B2. Let go at least
/// 64 submissions later by default so those lists can still name the objects.
/// `VICTORY_BURY_LAG=0`: retire as soon as the last known submission finishes.
pub(crate) fn bury_lag() -> u64 {
    static LAG: OnceLock<u64> = OnceLock::new();
    *LAG.get_or_init(|| parse_bury_lag(std::env::var("VICTORY_BURY_LAG").ok().as_deref()))
}

fn parse_landed_lag(raw: Option<&str>, bury_lag: u64) -> usize {
    raw.and_then(|v| v.trim().parse().ok())
        .unwrap_or(32usize)
        .min(usize::try_from(bury_lag).unwrap_or(usize::MAX))
}

/// Completed submissions held in `line.landed` before `list::recycle` resets
/// their `HostList`s, releases dynamic descriptor slots, and returns pooled
/// scratch/upload chunks. Defaults to `32` (bounded by [`bury_lag`]; override
/// with `VICTORY_LANDED_LAG`).
pub(super) fn landed_lag() -> usize {
    static LAG: OnceLock<usize> = OnceLock::new();
    *LAG.get_or_init(|| {
        parse_landed_lag(std::env::var("VICTORY_LANDED_LAG").ok().as_deref(), bury_lag())
    })
}

fn parse_spare_warm_bytes(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(SPARE_MOST >> 20)
        .min(SPARE_MOST >> 20) << 20
}

/// Keep this much scratch memory in the spare pools when a sweep sees
/// memory pressure and commit is still available (`VICTORY_SPARE_WARM_MB`).
/// Emptying them each second makes the next lists allocate the same chunks.
pub(super) fn spare_warm_bytes() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| parse_spare_warm_bytes(std::env::var("VICTORY_SPARE_WARM_MB").ok().as_deref()))
}

#[cfg(test)]
mod tests {
    use super::{parse_bury_lag, parse_landed_lag, parse_spare_warm_bytes, parse_sweep_async};

    #[test]
    fn sweep_async_defaults_off_and_honors_one_override() {
        assert!(!parse_sweep_async(None));
        assert!(!parse_sweep_async(Some("")));
        assert!(parse_sweep_async(Some(" 1 ")));
        assert!(parse_sweep_async(Some("1")));
        assert!(!parse_sweep_async(Some("0")));
        assert!(!parse_sweep_async(Some(" 0 ")));
    }

    #[test]
    fn bury_and_landed_lag_defaults_and_clamping() {
        assert_eq!(parse_bury_lag(None), 64);
        assert_eq!(parse_bury_lag(Some("32")), 32);
        assert_eq!(parse_bury_lag(Some("bad")), 64);
        assert_eq!(parse_landed_lag(None, 64), 32);
        assert_eq!(parse_landed_lag(Some("12"), 64), 12);
        assert_eq!(parse_landed_lag(Some("72"), 64), 64);
        assert_eq!(parse_landed_lag(None, 4), 4);
        assert_eq!(parse_landed_lag(None, 0), 0);
    }

    #[test]
    fn spare_warm_defaults_to_the_scratch_pool_limit() {
        assert_eq!(parse_spare_warm_bytes(None), 128 << 20);
        assert_eq!(parse_spare_warm_bytes(Some("512")), 128 << 20);
        assert_eq!(parse_spare_warm_bytes(Some(" 64 ")), 64 << 20);
        assert_eq!(parse_spare_warm_bytes(Some("0")), 0);
    }
}
