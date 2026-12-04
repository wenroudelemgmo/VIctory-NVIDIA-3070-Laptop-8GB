//! Single-call submission of joined flight parts (`VICTORY_PARTS_ONE_CALL`).
//!
//! When enabled and the device supports D3D12 Enhanced Barriers, interior part
//! boundaries within an ahead submission are separated by pooled global-barrier
//! command lists so all parts run in one `ExecuteCommandLists` call without
//! inter-call GPU queue idle gaps, while still keeping any `card.check` pass
//! isolated in its own `ExecuteCommandLists` call (`check_cut`) so implicit
//! `COPY_DEST` promotions decay before root SRV reads.
//!
//! Adapted from `lobomfz/VIctory-xmem` PR #330 (`294219a`, `d192205`, GPL-3.0)
//! and MiniVI PR #403.

use super::*;

/// Whether joined parts of a submission go to the queue in one
/// `ExecuteCommandLists` call separated by pooled enhanced global-barrier
/// command lists (`VICTORY_PARTS_ONE_CALL=1`; off by default). Requires
/// D3D12 Enhanced Barriers (`place::enhanced_barriers`).
fn parts_in_one_call() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = crate::switch::on("VICTORY_PARTS_ONE_CALL");
        let on = asked && host().is_some_and(place::enhanced_barriers);
        if asked {
            tracing::info!(
                on,
                "joined parts of submissions go to the queue in one call with global barriers \
                 (VICTORY_PARTS_ONE_CALL; requires enhanced barriers)"
            );
        }
        on
    })
}

/// Since the last frame-rate line, for ahead submissions: `ExecuteCommandLists`
/// calls made, joined-part cut boundaries inside a submission, and boundaries
/// merged into one call behind a barrier ([`parts_in_one_call`]).
static PART_CALLS: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];
const CALLS_MADE: usize = 0;
const CALLS_CUTS: usize = 1;
const CALLS_BEHIND: usize = 2;

/// Unique interior cut positions in `len` command lists where a barrier goes
/// between parts (strictly `0 < c < limit`, sorted and deduplicated).
fn barriers_at(limit: usize, cuts: &[usize]) -> Vec<usize> {
    let mut at: Vec<usize> = cuts.iter().copied().filter(|&c| c > 0 && c < limit).collect();
    at.sort_unstable();
    at.dedup();
    at
}

/// Returns `lists` with `barrier()` inserted immediately before each index in
/// `at` (strictly increasing indices `< lists.len()`).
fn with_barriers<T>(lists: Vec<T>, at: &[usize], mut barrier: impl FnMut() -> T) -> Vec<T> {
    let mut out = Vec::with_capacity(lists.len() + at.len());
    let mut next = at.iter().peekable();
    for (i, list) in lists.into_iter().enumerate() {
        while next.next_if(|&&c| c == i).is_some() {
            out.push(barrier());
        }
        out.push(list);
    }
    out
}

/// Prepared submission batch ready for [`Host::execute_part_lists`].
pub(super) struct PreparedParts {
    lists: Vec<Option<ID3D12CommandList>>,
    /// Remaining `ExecuteCommandLists` split indices inside `lists` (empty if
    /// merged into one call, or containing the shifted `card.check` cut or
    /// fallback cuts).
    exec_cuts: Vec<usize>,
    /// Number of interior part cuts merged behind enhanced global barriers.
    merged_barriers: usize,
}

/// Emits the per-frame ahead submission queue-call summary for [`super::late_line`].
pub(super) fn parts_line(frames: f64, submissions: f64) {
    let [calls, cuts, behind] = [CALLS_MADE, CALLS_CUTS, CALLS_BEHIND]
        .map(|i| PART_CALLS[i].swap(0, Ordering::Relaxed) as f64 / frames);
    if calls > 0.0 || parts_in_one_call() {
        tracing::info!(
            "calls to the queue per frame by submissions sent ahead: {calls:.1} ({submissions:.1} submissions, \
             {cuts:.1} joined parts begin inside one, {behind:.1} sent behind a barrier; VICTORY_PARTS_ONE_CALL {})",
            if parts_in_one_call() { "on" } else { "off" },
        );
    }
}

/// Pre-recorded static global enhanced-barrier command list + its allocator.
/// Recorded once and never reset; each instance is owned exclusively by one
/// in-flight GPU submission until its fence completes, then returned to
/// [`BARRIER_POOL`].
type StaticBarrier = (ID3D12CommandAllocator, ID3D12CommandList);

static BARRIER_POOL: Mutex<Vec<StaticBarrier>> = Mutex::new(Vec::new());

/// Maximum idle pre-recorded static barrier lists retained in [`BARRIER_POOL`].
const BARRIERS_KEPT: usize = 64;

/// Owns static barrier lists across an in-flight GPU submission so their
/// command allocators remain alive until the fence finishes.
#[derive(Default)]
pub(super) struct PooledBarriers(Vec<StaticBarrier>);

impl PooledBarriers {
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Returns static barrier lists to [`BARRIER_POOL`] after their GPU submission
/// has completed (dropping overflow or under critical commit pressure).
pub(super) fn give_barriers(mut list: PooledBarriers) {
    let items = std::mem::take(&mut list.0);
    if items.is_empty() {
        return;
    }
    if crate::residency::critical_commit() {
        sweep_free::drop_aside_all(items);
        return;
    }
    let mut overflow = Vec::new();
    {
        let mut pool = BARRIER_POOL.lock().unwrap_or_else(|e| e.into_inner());
        for item in items {
            if pool.len() < BARRIERS_KEPT {
                pool.push(item);
            } else {
                overflow.push(item);
            }
        }
    }
    if !overflow.is_empty() {
        sweep_free::drop_aside_all(overflow);
    }
}

/// Releases all idle static barrier lists under critical memory pressure.
pub(super) fn trim_barriers() {
    let dropped: Vec<StaticBarrier> = {
        let mut pool = BARRIER_POOL.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *pool)
    };
    if !dropped.is_empty() {
        sweep_free::drop_aside_all(dropped);
    }
}

fn make_static_barrier(host: &Host) -> Option<StaticBarrier> {
    // SAFETY: plain COM creation + single static global enhanced barrier record + close.
    let made: windows::core::Result<StaticBarrier> = unsafe {
        (|| {
            let allocator: ID3D12CommandAllocator =
                host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                host.device
                    .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            let _list7: ID3D12GraphicsCommandList7 = list.cast()?;
            place::wait_for_all_list(host, &list);
            list.Close()?;
            let cmd: ID3D12CommandList = list.cast()?;
            Ok((allocator, cmd))
        })()
    };
    match made {
        Ok(b) => Some(b),
        Err(e) => {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| {
                tracing::warn!(
                    error = %e,
                    "a barrier between joined parts did not record: they go in calls of their own"
                );
            });
            None
        }
    }
}

fn take_static_barrier(host: &Host) -> Option<StaticBarrier> {
    if let Some(b) = BARRIER_POOL.lock().unwrap_or_else(|e| e.into_inner()).pop() {
        return Some(b);
    }
    make_static_barrier(host)
}

impl Host {
    /// Borrows pre-recorded static global enhanced-barrier command lists before
    /// each interior part cut in `at` when `VICTORY_PARTS_ONE_CALL=1`, returning
    /// `Ok(merged)` on success or `Err(lists)` to fall back to separate
    /// `ExecuteCommandLists` calls.
    fn parts_in_one(
        &self,
        lists: Vec<Option<ID3D12CommandList>>,
        at: &[usize],
        barriers_out: &mut PooledBarriers,
    ) -> Result<Vec<Option<ID3D12CommandList>>, Vec<Option<ID3D12CommandList>>> {
        if !place::enhanced_barriers(self) {
            return Err(lists);
        }
        let mut barrier_lists = Vec::with_capacity(at.len());
        for _ in at {
            let Some(barrier) = take_static_barrier(self) else {
                give_barriers(std::mem::take(barriers_out));
                return Err(lists);
            };
            barrier_lists.push(barrier.1.clone());
            barriers_out.0.push(barrier);
        }
        let mut iter = barrier_lists.into_iter();
        Ok(with_barriers(lists, at, || iter.next()))
    }

    pub(super) fn prepare_part_barriers(
        &self,
        lists: Vec<Option<ID3D12CommandList>>,
        part_cuts: &[usize],
        card_check: Option<&ID3D12CommandList>,
        barriers: &mut PooledBarriers,
    ) -> PreparedParts {
        let check_at = check_cut::card_check_cut(&lists, card_check);
        // Only merge interior part cuts strictly ahead of `card_check` so
        // `card_check` always begins a fresh `ExecuteCommandLists` call.
        let merge_limit = check_at.unwrap_or(lists.len());
        let inside = barriers_at(merge_limit, part_cuts);
        let inside_len = inside.len();
        PART_CALLS[CALLS_CUTS].fetch_add(inside_len as u64, Ordering::Relaxed);
        if !inside.is_empty() && parts_in_one_call() {
            match self.parts_in_one(lists, &inside, barriers) {
                Ok(merged) => {
                    let mut exec_cuts = Vec::new();
                    if let Some(at) = check_at {
                        exec_cuts.push(at + inside_len);
                    }
                    // Any part cuts after `check_at` (defensive; card.check is normally last).
                    for &c in part_cuts {
                        if let Some(at) = check_at
                            && c > at
                            && c < merged.len() - inside_len
                        {
                            exec_cuts.push(c + inside_len);
                        }
                    }
                    exec_cuts.sort_unstable();
                    exec_cuts.dedup();
                    return PreparedParts {
                        lists: merged,
                        exec_cuts,
                        merged_barriers: inside_len,
                    };
                }
                Err(fallback) => {
                    let mut cuts = barriers_at(fallback.len(), part_cuts);
                    if let Some(at) = check_at
                        && !cuts.contains(&at)
                    {
                        cuts.push(at);
                        cuts.sort_unstable();
                    }
                    return PreparedParts {
                        lists: fallback,
                        exec_cuts: cuts,
                        merged_barriers: 0,
                    };
                }
            }
        }
        let mut cuts = barriers_at(lists.len(), part_cuts);
        if let Some(at) = check_at
            && !cuts.contains(&at)
        {
            cuts.push(at);
            cuts.sort_unstable();
        }
        PreparedParts {
            lists,
            exec_cuts: cuts,
            merged_barriers: 0,
        }
    }

    /// Executes `prepared` on `self.queue`.
    ///
    /// # Safety
    /// All command lists in `prepared` must be closed and valid for `self.queue`.
    pub(super) unsafe fn execute_part_lists(&self, prepared: &PreparedParts) {
        if prepared.merged_barriers > 0 {
            PART_CALLS[CALLS_BEHIND].fetch_add(prepared.merged_barriers as u64, Ordering::Relaxed);
        }
        // SAFETY: caller guarantees closed command lists on `self.queue`.
        unsafe {
            let mut from = 0;
            for to in prepared.exec_cuts.iter().copied().chain([prepared.lists.len()]) {
                PART_CALLS[CALLS_MADE].fetch_add(1, Ordering::Relaxed);
                before_send(&self.queue);
                self.queue.ExecuteCommandLists(&prepared.lists[from..to]);
                from = to;
            }
        }
    }
}

#[cfg(test)]
mod part_call_tests {
    use super::{barriers_at, with_barriers};

    #[test]
    fn barriers_go_between_parts_only() {
        assert_eq!(barriers_at(10, &[3, 7]), [3, 7]);
        assert_eq!(barriers_at(10, &[0, 3, 3, 10]), [3]);
        assert_eq!(barriers_at(10, &[]), [] as [usize; 0]);
        assert_eq!(barriers_at(0, &[0]), [] as [usize; 0]);
        assert_eq!(barriers_at(4, &[2, 1]), [1, 2]);
    }

    #[test]
    fn barriers_stand_in_front_of_each_part() {
        let lists: Vec<String> = (0..6).map(|i| i.to_string()).collect();
        let mut made = 0;
        let out = with_barriers(lists.clone(), &barriers_at(6, &[2, 5, 5]), || {
            made += 1;
            format!("b{made}")
        });
        assert_eq!(out, ["0", "1", "b1", "2", "3", "4", "b2", "5"]);
        assert_eq!(with_barriers(lists.clone(), &[], || unreachable!()), lists);
        let calls: Vec<String> = out.into_iter().filter(|l| !l.starts_with('b')).collect();
        assert_eq!(calls, lists);
    }

    #[test]
    fn card_check_limit_excludes_check_boundary_from_barrier_merge() {
        // Lists 0..5 with part cuts at 2 and 4 and card_check at index 4:
        // only cut 2 is merged behind a barrier; cut 4 remains an ExecuteCommandLists boundary
        // (shifted to 4 + 1 = 5 after inserting 1 barrier).
        let check_at = 4usize;
        let inside = barriers_at(check_at, &[2, 4]);
        assert_eq!(inside, [2]);
        assert_eq!(check_at + inside.len(), 5);
    }
}
