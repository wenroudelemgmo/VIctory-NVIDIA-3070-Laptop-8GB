//! Leaner gather reuse for the stand-in of indirect light (`VICTORY_AMBIENT_LEAN=<bits>`).
//!
//! Bit 4 (`REUSE`): skip redundant `place` + `gather` dispatches when the previous
//! gather in the same command list used the identical depth view and size with no
//! intervening `keep` (`Role::Radiance`).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::host::HostList;

pub(super) const REUSE: u32 = 4;
const ALL: u32 = REUSE;

pub(super) fn parse(set: &str) -> u32 {
    set.trim().parse::<u32>().map_or(0, |bits| bits & ALL)
}

pub(super) fn lean() -> u32 {
    static BITS: OnceLock<u32> = OnceLock::new();
    *BITS.get_or_init(|| parse(&std::env::var("VICTORY_AMBIENT_LEAN").unwrap_or_default()))
}

pub(super) fn has(bit: u32) -> bool {
    lean() & bit != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Points {
    pub(super) list: usize,
    pub(super) depth: u64,
    pub(super) size: [u32; 2],
    pub(super) keeps: u64,
}

pub(super) fn reuses(last: Option<Points>, now: Points, in_list: bool) -> bool {
    in_list && last == Some(now)
}

static LAST: Mutex<Option<Points>> = Mutex::new(None);
static KEEPS: AtomicU64 = AtomicU64::new(0);
pub(super) static COUNTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

const GATHERED: usize = usize::MAX - 0xa3b;

pub(super) fn kept() {
    KEEPS.fetch_add(1, Ordering::Relaxed);
}

pub(super) fn gather_needed(list: &HostList, depth: u64, size: [u32; 2]) -> bool {
    if !has(REUSE) {
        return true;
    }
    let now = Points {
        list: std::ptr::from_ref(list) as usize,
        depth,
        size,
        keeps: KEEPS.load(Ordering::Relaxed),
    };
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if reuses(*last, now, list.used(GATHERED)) {
        COUNTS[0].fetch_add(1, Ordering::Relaxed);
        return false;
    }
    list.first_use(GATHERED);
    *last = Some(now);
    COUNTS[1].fetch_add(1, Ordering::Relaxed);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gather_is_left_out_only_after_the_same_one_in_the_same_list() {
        let a = Points { list: 1, depth: 0x100, size: [1280, 720], keeps: 4 };
        assert!(reuses(Some(a), a, true));
        assert!(!reuses(Some(a), a, false));
        assert!(!reuses(None, a, true));
        for other in [
            Points { list: 2, ..a },
            Points { depth: 0x140, ..a },
            Points { size: [640, 360], ..a },
            Points { keeps: 5, ..a },
        ] {
            assert!(!reuses(Some(a), other, true), "{other:?}");
        }
    }
}
