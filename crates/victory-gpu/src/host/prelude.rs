//! Shared `HostList` prelude command allocator/list pooling (`VICTORY_PRELUDE_SHARED`).
//!
//! Adapted from `ReZOnGithub/VIctory-lap@133b952` and MiniVI PR #403 (GPL-3.0).

use super::*;

pub(super) static PRELUDES: Mutex<Vec<(Prelude, u64)>> = Mutex::new(Vec::new());

/// The most preludes [`PRELUDES`] keeps (tighter on `< 24 GiB` RAM hosts).
const PRELUDES_KEPT: usize = 256;
const PRELUDES_KEPT_SMALL: usize = 64;

fn preludes_kept() -> usize {
    if crate::residency::small_host_ram() {
        PRELUDES_KEPT_SMALL
    } else {
        PRELUDES_KEPT
    }
}

fn prelude_pressure_keep(critical: bool) -> usize {
    if critical { 0 } else { 16 }
}

/// Drops excess idle prelude command allocators/lists under host RAM pressure
/// and releases them off-thread via [`sweep_free::drop_aside_all`].
pub(crate) fn trim_preludes_on_pressure(critical: bool) {
    let keep = prelude_pressure_keep(critical);
    let dropped: Vec<(Prelude, u64)> = {
        let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
        let excess = kept.len().saturating_sub(keep);
        if excess == 0 {
            return;
        }
        kept.drain(..excess).collect()
    };
    let n = dropped.len() as u64;
    PRELUDES_ALIVE.fetch_sub(n, Ordering::Relaxed);
    PRELUDES_GONE.fetch_add(n, Ordering::Relaxed);
    sweep_free::drop_aside_all(dropped);
}

pub(super) fn prelude_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_PRELUDE_POOL").is_none_or(|v| v != "0")
            && std::env::var_os("VICTORY_PRELUDE_SHARED").is_none_or(|v| v != "0")
    })
}

/// Preludes alive (held by a list or kept), for the memory line.
pub(crate) static PRELUDES_ALIVE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Preludes taken from [`PRELUDES`] (shared pool hits) since the start.
pub(crate) static PRELUDES_TAKEN: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Preludes dropped (let go) since the start.
pub(crate) static PRELUDES_GONE: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// How many preludes wait in [`PRELUDES`] to be reused.
#[cfg(feature = "diagnostics")]
pub(crate) fn preludes_spare() -> usize {
    PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Pops a reusable prelude from [`PRELUDES`] if pooling is enabled.
pub(super) fn take_prelude_from_pool() -> Option<(Prelude, u64)> {
    if !prelude_pool() {
        return None;
    }
    let taken = PRELUDES.lock().unwrap_or_else(|e| e.into_inner()).pop();
    if taken.is_some() {
        PRELUDES_TAKEN.fetch_add(1, Ordering::Relaxed);
    }
    taken
}

/// Takes a prelude from [`PRELUDES`] or creates a fresh one on `host`.
pub(super) fn take_prelude(host: &Host) -> Option<(Prelude, u64)> {
    take_prelude_from_pool().or_else(|| host.make_prelude().map(|p| (p, now_ms())))
}

/// Returns a single prelude back to [`PRELUDES`] (or drops overflow outside the lock).
pub(super) fn give_prelude_one(prelude: (Prelude, u64)) {
    if !prelude_pool() {
        drop(prelude);
        PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
        PRELUDES_GONE.fetch_add(1, Ordering::Relaxed);
        return;
    }
    let cap = if crate::residency::pressured() {
        prelude_pressure_keep(false)
    } else {
        preludes_kept()
    };
    let mut kept = PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
    if kept.len() < cap {
        kept.push(prelude);
    } else {
        drop(kept);
        drop(prelude);
        PRELUDES_ALIVE.fetch_sub(1, Ordering::Relaxed);
        PRELUDES_GONE.fetch_add(1, Ordering::Relaxed);
    }
}

/// Owns pooled barrier preludes across an in-flight GPU submission so their
/// command allocators remain alive until the fence finishes, and guarantees
/// [`PRELUDES_ALIVE`]/[`PRELUDES_GONE`] accounting if dropped early.
#[derive(Default)]
pub(super) struct PooledPreludes(pub(super) Vec<(Prelude, u64)>);

impl PooledPreludes {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn push(&mut self, item: (Prelude, u64)) {
        self.0.push(item);
    }
}

impl Drop for PooledPreludes {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let n = self.0.len() as u64;
            PRELUDES_ALIVE.fetch_sub(n, Ordering::Relaxed);
            PRELUDES_GONE.fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// Returns barrier preludes after their GPU submission has completed.
pub(super) fn give_preludes(mut list: PooledPreludes) {
    for prelude in std::mem::take(&mut list.0) {
        give_prelude_one(prelude);
    }
}
