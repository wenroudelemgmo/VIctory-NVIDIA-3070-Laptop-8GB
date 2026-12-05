//! Host memory for the textures the title fills, and for their staging
//! buffers, cut from blocks made once.
//!
//! Each such texture had an allocation of its own and its staging buffer
//! another. On an RX 7900 XTX an allocation takes about 310 microseconds
//! whatever its size, on one thread (`texture::allocation_costs`), and a
//! texture cut from a block 6: the pass that makes the textures shaders
//! pick by index (`draw.rs` `heap_textures`) got through 350-500 of the
//! 24,000 queued when the world loads in each of its 250 ms turns, some
//! forty seconds of a world without its textures.
//! `VICTORY_TEXTURE_POOL=0` makes every one an allocation of its own again.
//!
//! A piece given back rests for `VICTORY_POOL_REST_MS` (1,500 ms by default)
//! before it is used again, and by then no list names it (the owners' rule,
//! as for allocations of their own): a texture's piece comes back when the
//! last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Bytes of a block; pieces of more than half of one are not pooled (with
/// blocks made ahead, [`ahead`]: of more than one).
const BLOCK: u64 = 64 << 20;

/// Size of a texture pool block (`VICTORY_TEXTURE_BLOCK_MB`, fallback alias
/// `VICTORY_POOL_BLOCK_MB`: power of two from 4 to 64 MiB; 64 MiB unless set).
/// A block returns to Windows only when wholly empty; 16 MiB blocks cut
/// fragmented free holes inside active blocks from ~1.3 GiB to ~200-350 MiB
/// on 8 GiB cards while keeping kept-block byte budgets constant via
/// [`Pool::scale`].
fn parse_texture_block_mb(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|mb| (4..=64).contains(mb) && mb.is_power_of_two())
        .map_or(BLOCK, |mb| mb << 20)
}

fn texture_block() -> u64 {
    static SIZE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SIZE.get_or_init(|| {
        let raw = std::env::var("VICTORY_TEXTURE_BLOCK_MB")
            .ok()
            .or_else(|| std::env::var("VICTORY_POOL_BLOCK_MB").ok());
        let bytes = parse_texture_block_mb(raw.as_deref());
        if bytes != BLOCK {
            tracing::info!(
                block_mb = bytes >> 20,
                "texture pool block size configured (VICTORY_TEXTURE_BLOCK_MB)"
            );
        }
        bytes
    })
}

const GROWTH_BACKOFF_MS: u64 = 500;
/// Blocks with nothing in them that are kept. This and the other counts of
/// kept blocks ([`SPARE_KEPT`], [`DEFAULT_RIPE_BLOCKS`], [`SPARES`]) are in
/// units of 64 MiB ([`BLOCK`]); pools of smaller blocks keep the same bytes
/// via [`Pool::scale`].
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory. Keep
/// this cache to 128 MiB of host RAM while idle;
/// host-memory pressure reduces it further to one block or none.
const STAGING_KEPT: usize = 2;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
// CPU-visible pools must never inherit the texture/VRAM spare budget on
// their allocation path. Publish these even if a pool is busy during room().
static STAGING_SPARES: AtomicUsize = AtomicUsize::new(SPARE);
static BUFFER_SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let host_low = crate::residency::host_room_low();
    let limit = if host_low { SPARE } else { spares(memory, crate::host::keep_freed() && !pressure) };
    let texture_limit = texture_spares(memory, limit, spare_scale().then(ahead));
    SPARES.store(texture_limit, Ordering::Relaxed);
    let critical = crate::residency::critical_commit();
    let (staging_limit, buffers_limit) = host_spares(limit, pressure, host_low, critical);
    STAGING_SPARES.store(staging_limit, Ordering::Relaxed);
    BUFFER_SPARES.store(buffers_limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    for textures in [&TEXTURES, &SMALL] {
        if let Ok(mut pool) = textures.try_lock() {
            pool.reclaim(tick, texture_limit, true);
        }
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        pool.reclaim(tick, staging_limit, true);
    }
    for buffers in [&UPLOADS, &SHARED] {
        if let Ok(mut pool) = buffers.try_lock() {
            pool.reclaim(tick, buffers_limit, true);
        }
    }
    if park_on() {
        park::sweep(memory, pressure || host_low || critical, tick);
    }
    static LAST_GROWTH_LOG: AtomicU64 = AtomicU64::new(0);
    let last = LAST_GROWTH_LOG.load(Ordering::Relaxed);
    if tick.saturating_sub(last) >= 5000
        && LAST_GROWTH_LOG.compare_exchange(last, tick, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    {
        log_local_growth();
    }
    if stats_on() {
        static ASKED: AtomicU64 = AtomicU64::new(0);
        if ASKED.fetch_add(1, Ordering::Relaxed).is_multiple_of(5) {
            stats();
        }
    }
}

/// Caps empty texture blocks by the DXGI budget only with VICTORY_SPARE_SCALE=1.
fn spare_scale() -> bool {
    static SCALE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SCALE.get_or_init(|| std::env::var_os("VICTORY_SPARE_SCALE").is_some_and(|v| v == "1"))
}

fn texture_spares(memory: Option<[u64; 4]>, limit: usize, ripe_ahead: Option<usize>) -> usize {
    match (memory, ripe_ahead) {
        (Some([budget, ..]), Some(ripe_ahead)) => {
            // Ripe::now and Pool::rested share SPARES. Keep the ripe target and the
            // staging ceiling; the upload and shared buffer ceilings are lower still.
            let scaled = (budget / 32 / BLOCK)
                .max(ripe_ahead as u64)
                .max(STAGING_KEPT as u64)
                .min(SPARE_KEPT as u64);
            limit.min(scaled as usize)
        }
        _ => limit,
    }
}

/// The independent idle-block budgets for CPU-visible storage. No live
/// allocations or pieces still within REST are affected.
fn host_spares(texture_limit: usize, pressure: bool, host_low: bool, critical: bool) -> (usize, usize) {
    if critical {
        (0, 0)
    } else if pressure || host_low {
        (1, 1)
    } else if crate::residency::limited_host_ram() {
        (2.min(texture_limit.min(STAGING_KEPT)), BUFFERS_KEPT)
    } else {
        (texture_limit.min(STAGING_KEPT), BUFFERS_KEPT)
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    match memory {
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => spare_kept(),
        _ => SPARE,
    }
}

/// Empty blocks let go to Windows, and their bytes, since the start (both
/// pools: a texture block and a staging block are the PC's memory alike).
static LET_GO: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn let_go() -> [u64; 2] {
    [LET_GO[0].load(Ordering::Relaxed), LET_GO[1].load(Ordering::Relaxed)]
}

/// [`SPARE_KEPT`], or `VICTORY_SPARE_BLOCKS` (from [`SPARE`] to it): the
/// empty blocks of textures kept while the card has room. They are the
/// card's memory, which the system counts against the PC's commit: 64 of
/// them are 4 GiB.
fn spare_kept() -> usize {
    static KEPT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *KEPT.get_or_init(|| {
        std::env::var("VICTORY_SPARE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map_or(SPARE_KEPT, |n| n.clamp(SPARE, SPARE_KEPT))
    })
}

/// How many empty blocks of textures are kept now, for the log.
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn spares_now() -> usize {
    SPARES.load(Ordering::Relaxed)
}

const REST: u64 = 1500;

fn parse_rest_ms(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(REST)
        .clamp(250, 10_000)
}

/// Keep queued lists clear of recycled pieces while retaining recently
/// given-back pieces long enough for the free-block refill pass to use them.
fn rest_ms() -> u64 {
    static MS: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MS.get_or_init(|| parse_rest_ms(std::env::var("VICTORY_POOL_REST_MS").ok().as_deref()))
}

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

const DEFAULT_RIPE_BLOCKS: usize = 12;

/// Whether textures' uploads take their memory from the staging pool
/// (`VICTORY_STAGING_POOL`; default on, even with `VICTORY_TEXTURE_POOL=0`;
/// `0`: as the texture pool is). With the texture pool off it was off too, and
/// every upload made a committed upload buffer of its own in system memory and
/// waited for it to be resident: on a 16 GB PC 157,000-175,000 residency waits
/// (52 s) against 31,000 (25 s) in the same room, 34.6 s of making staging
/// buffers against 0.3 s, and 18,000-21,000 hard faults a second against 2,600
/// (runs t1, t2, t4, 2026-11-29). The staging pool's pieces are only buffers;
/// the aliasing of textures cut from blocks stays with [`on`].
pub(crate) fn staging_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_STAGING_POOL").as_deref() {
        Ok("0") => on(),
        _ => true,
    })
}

/// How many blocks of textures are made ahead, so that one has been there
/// for a while when its first piece is taken (`VICTORY_RIPE_BLOCKS`, 12;
/// 0: none, and new blocks are used at once, as before).
///
/// A page fault of lists already on the card, in a texture made the same
/// tenth of a second as the first piece of a block made for it, lost the
/// device in runs n08 and n11 (2026-11-25): the title gives a slot that
/// those lists read by index a new texture. Why the card does not have the
/// new block's addresses yet is not known (n11 waited for `MakeResident`;
/// `indirect::tests::new_blocks_under_readers` never loses it). A block that
/// every submission begun before its making has left behind ([`Ripe`]) has
/// no such lists: pieces are cut from those first.
fn ahead() -> usize {
    static AHEAD: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *AHEAD.get_or_init(|| {
        std::env::var("VICTORY_RIPE_BLOCKS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_RIPE_BLOCKS)
    })
}

/// Submissions begun and finished ([`crate::host::submissions`]), and how
/// many blocks to make ahead (0: every block is ripe at once).
#[derive(Clone, Copy)]
struct Ripe {
    started: u64,
    finished: u64,
    ahead: usize,
}

impl Ripe {
    const ALL: Ripe = Ripe { started: 0, finished: 0, ahead: 0 };

    fn now() -> Ripe {
        let (started, finished) = crate::host::submissions();
        // Not more than are kept ([`room`]): they would go and be made again.
        Ripe { started, finished, ahead: ahead().min(SPARES.load(Ordering::Relaxed)) }
    }

    fn is<B>(self, block: &Block<B>) -> bool {
        self.ahead == 0 || block.made <= self.finished
    }
}

/// Pieces cut from blocks that were not ripe, for want of a ripe one.
static UNRIPE: AtomicU64 = AtomicU64::new(0);

/// The free ranges of a block: start and length, never two that touch.
struct Ranges(BTreeMap<u64, u64>);

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges(BTreeMap::from([(0, size)]))
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.0.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.0.remove(&start);
        if at > start {
            self.0.insert(start, at - start);
        }
        if at + len < start + size {
            self.0.insert(at + len, start + size - at - len);
        }
        Some(at)
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        if let Some((&before, &size)) = self.0.range(..start).next_back()
            && before + size == start
        {
            self.0.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.0.remove(&(start + len)) {
            len += size;
        }
        self.0.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.0.get(&0) == Some(&size)
    }
}

/// A part of a block.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Piece {
    block: usize,
    start: u64,
    len: u64,
}

struct Block<B> {
    memory: B,
    free: Ranges,
    size: u64,
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
    /// Bytes of its pieces taken and not free again (resting ones count).
    held: u64,
    /// Draining blocks take no new pieces. `reclaim` returns them whole.
    draining_since: Option<u64>,
    draining_held: u64,
    drain_retry_at: u64,
}

struct Pool<B> {
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Bytes in the free ranges of retained blocks.
    free_bytes: u64,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    budget: &'static AtomicUsize,
    retry_growth_at: u64,
    /// Blocks being made ahead by a thread outside the lock ([`take_from`]),
    /// counted as empty ones so that no two threads make the same one.
    making_ahead: usize,
    /// Size of this pool's blocks (`0` means [`BLOCK`]).
    block: u64,
}

impl<B: Clone> Pool<B> {
    const fn new(most: usize) -> Pool<B> {
        Self::with_budget(most, &SPARES)
    }

    const fn with_budget(most: usize, budget: &'static AtomicUsize) -> Pool<B> {
        Pool {
            blocks: Vec::new(),
            free_bytes: 0,
            resting: VecDeque::new(),
            spare: 0,
            most,
            budget,
            retry_growth_at: 0,
            making_ahead: 0,
            block: 0,
        }
    }

    fn size(&self) -> u64 {
        if self.block == 0 { BLOCK } else { self.block }
    }

    /// Blocks of this pool per 64 MiB [`BLOCK`]: kept-block counts are in
    /// units of [`BLOCK`] so smaller blocks keep the same byte budgets.
    fn scale(&self) -> usize {
        (BLOCK / self.size()).max(1) as usize
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    /// (`make` runs with the pool borrowed; the pools of the process are
    /// taken from with [`take_from`], which makes blocks with their lock let go.)
    #[cfg(test)]
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    #[cfg(test)]
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        self.take_sized(len, align, now, ripe, || make().map(|memory| (memory, BLOCK)))
    }

    #[cfg(test)]
    fn take_sized(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<(B, u64)>,
    ) -> Option<(Piece, B, bool)> {
        let (i, start) = match self.cut(len, align, now, ripe)? {
            Some(found) => found,
            None => {
                if only_free() || !self.may_grow(now) {
                    return None;
                }
                let Some((memory, size)) = make() else {
                    self.failed_growth(now);
                    return None;
                };
                self.add_and_cut(memory, size, ripe.started, len, align)?
            }
        };
        if !only_free() && self.short_ahead(now, ripe) {
            match make() {
                Some((memory, size)) => {
                    self.add(memory, size, ripe.started);
                }
                None => self.failed_growth(now),
            }
        }
        self.taken(i, start, len, ripe)
    }

    /// Where a piece of `len` bytes was cut from a block there is: `None`
    /// if it is never pooled, `Some(None)` if no block has room.
    fn cut(&mut self, len: u64, align: u64, now: u64, ripe: Ripe) -> Option<Option<(usize, u64)>> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        let size = self.size();
        let max = if ripe.ahead > 0 { size } else { size / 2 };
        // Oversized parked copies can take a dedicated, budgeted L0 block.
        let existing_large = ONLY_FREE.get() == 2 && reuse_holes() && len <= size;
        if len == 0 || len > max && !existing_large && !std::ptr::eq(self.budget, &park::SPARES) {
            return None;
        }
        self.rested(now);
        let free_only = ONLY_FREE.with(|flag| flag.get() == 1);
        let mut found = None;
        // Blocks in use first, empty blocks second (never empty blocks under
        // `only_free`): cutting from an empty spare block triggers `short_ahead`
        // growth. Within in-use blocks, the fullest block with room comes first
        // (`fullest_first`) so sparse blocks drain and return to Windows.
        let mut order: Vec<usize> = (0..self.blocks.len()).collect();
        if fullest_first() {
            order.sort_by_key(|&i| std::cmp::Reverse(self.blocks[i].as_ref().map_or(0, |b| b.held)));
        }
        'look: for empty in [false, true] {
            if empty && free_only {
                break;
            }
            for &i in &order {
                if let Some(block) = self.blocks[i].as_mut()
                    && block.draining_since.is_none()
                    && ripe.is(block)
                    && block.free.whole(block.size) == empty
                    && let Some(start) = block.free.take(len, align)
                {
                    found = Some((i, start));
                    break 'look;
                }
            }
        }
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest (in-use blocks before empty ones).
            let mut unripe: Vec<(bool, u64, usize)> = self
                .blocks
                .iter()
                .enumerate()
                .filter_map(|(i, b)| {
                    let b = b.as_ref()?;
                    let empty = b.free.whole(b.size);
                    if b.draining_since.is_some() {
                        return None;
                    }
                    (!free_only || !empty).then_some((empty, b.made, i))
                })
                .collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, _, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        // Required allocations may reuse a quarantined hole before asking
        // DXGI for another block. Compaction and hole-only uploads leave it alone.
        if found.is_none() && !only_free() && (!reuse_holes() || REQUIRED_TEXTURE.get()) {
            found = order.iter().find_map(|&i| {
                let block = self.blocks[i].as_mut()?;
                if block.draining_since.is_none() || (!ripe.is(block) && ripe.ahead == 0) {
                    return None;
                }
                let at = block.free.take(len, align)?;
                block.draining_since = None;
                block.drain_retry_at = now.saturating_add(DRAIN_RETRY_MS);
                Some((i, at))
            });
        }
        if found.is_some() {
            self.free_bytes -= len;
        }
        Some(found)
    }

    /// Whether a block may be made now: a failed 64 MiB block must not
    /// trigger another driver call for each small texture. Existing free
    /// ranges remain usable during backoff.
    fn may_grow(&self, now: u64) -> bool {
        now >= self.retry_growth_at
    }

    fn failed_growth(&mut self, now: u64) {
        self.retry_growth_at = now.saturating_add(GROWTH_BACKOFF_MS);
    }

    /// Adds a block just made and cuts the piece from it.
    fn add_and_cut(&mut self, memory: B, size: u64, made: u64, len: u64, align: u64) -> Option<(usize, u64)> {
        let i = self.add(memory, size, made);
        let start = self.blocks[i].as_mut()?.free.take(len, align)?;
        self.free_bytes -= len;
        Some((i, start))
    }

    /// Whether a block is to be made ahead: fewer are empty (or being made)
    /// than are wanted.
    fn short_ahead(&self, now: u64, ripe: Ripe) -> bool {
        ripe.ahead > 0
            && !only_free()
            && self.may_grow(now)
            && self.blocks.iter().flatten().filter(|b| b.free.whole(b.size)).count() + self.making_ahead
                < ripe.ahead * self.scale()
    }

    /// The piece cut at `start` of block `i`, its memory, and whether it was
    /// used before.
    fn taken(&mut self, i: usize, start: u64, len: u64, ripe: Ripe) -> Option<(Piece, B, bool)> {
        let block = self.blocks[i].as_mut()?;
        if ripe.ahead > 0 && !ripe.is(block) {
            let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
            }
        }
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        block.held += len;
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn add(&mut self, memory: B, size: u64, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(size), size, used_to: 0, made, since: crate::host::now_ms(), held: 0, draining_since: None, draining_held: 0, drain_retry_at: 0 });
        self.free_bytes += size;
        i
    }

    fn give(&mut self, piece: Piece, now: u64, rest: u64) {
        self.resting.push_back((now.saturating_add(rest), piece));
    }

    /// Makes the pieces that rested long enough free, and lets go of empty
    /// blocks past [`SPARE`].
    fn rested(&mut self, now: u64) {
        self.reclaim(now, self.budget.load(Ordering::Relaxed), false);
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let mut any = false;
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                self.free_bytes += piece.len;
                block.held = block.held.saturating_sub(piece.len);
                any |= block.free.whole(block.size);
            }
        }
        // (Without a piece given back too, once there is less room.)
        let most = limit.min(self.most) * self.scale();
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || any || most < previous {
            let mut spare = 0;
            for block in &mut self.blocks {
                if let Some(empty) = block.as_ref().filter(|b| b.free.whole(b.size)) {
                    let drained = empty.draining_since.is_some();
                    spare += usize::from(!drained);
                    if drained || spare > most {
                        let bytes = empty.size;
                        if drained {
                            DRAINED[0].fetch_add(1, Ordering::Relaxed);
                        }
                        self.free_bytes -= bytes;
                        LET_GO[0].fetch_add(1, Ordering::Relaxed);
                        LET_GO[1].fetch_add(bytes, Ordering::Relaxed);
                        if std::ptr::eq(self.budget, &SPARES) {
                            LOCAL_RETURNED[0].fetch_add(1, Ordering::Relaxed);
                            LOCAL_RETURNED[1].fetch_add(bytes, Ordering::Relaxed);
                        }
                        *block = None;
                        if std::ptr::eq(self.budget, &park::SPARES) {
                            park::block_freed(bytes);
                        }
                    }
                }
            }
        }
    }

    #[cfg(test)]
    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    /// What the blocks hold now, for [`stats`].
    fn census(&self) -> Census {
        let mut c = Census::default();
        for block in self.blocks.iter().flatten() {
            c.blocks += 1;
            c.bytes += block.size;
            c.empty += u64::from(block.free.whole(block.size));
            let mut free = 0;
            for &len in block.free.0.values() {
                free += len;
                c.ranges += 1;
                c.largest = c.largest.max(len);
                if len >= 1 << 20 {
                    c.wide += len;
                }
            }
            c.free += free;
            // (Pieces that rest count as taken: they are not free yet.)
            c.full[((block.size - free) * 4 / block.size).min(3) as usize] += 1;
        }
        c.resting = self.resting.iter().map(|(_, piece)| piece.len).sum();
        c
    }

    /// The blocks by how full they are: under a quarter, a quarter to a
    /// half, a half to three quarters, and more.
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    fn fullness(&self) -> [u64; 4] {
        let mut n = [0u64; 4];
        for block in self.blocks.iter().flatten() {
            n[((block.held * 4 / block.size) as usize).min(3)] += 1;
        }
        n
    }
}

/// Whether a piece is cut from the fullest block that has room for it
/// (`VICTORY_POOL_FULLEST=0`: from the first one, as before). Cut from the
/// first one, new textures filled the holes old ones left in every block, so
/// that a block was seldom empty and let go: in run f-s1 the texture blocks
/// held 9.3 GB with 0.6 to 1.9 GB of them free. Cut from the fullest, the
/// sparse ones empty as their textures go and are let go
/// ([`Pool::reclaim`]).
fn fullest_first() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_FULLEST").is_none_or(|v| v != "0"))
}

/// A pool's blocks at one moment: how many there are and how many of them
/// are empty; the bytes free in them now, in how many ranges, the largest of
/// those, and the bytes in ranges of 1 MiB and more; the bytes of pieces
/// given back that rest; and the blocks by how full they are, in quarters.
#[derive(Default)]
struct Census {
    blocks: u64,
    bytes: u64,
    empty: u64,
    free: u64,
    ranges: u64,
    largest: u64,
    wide: u64,
    resting: u64,
    full: [u64; 4],
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));
/// Blocks of their own for the textures placed at multiples of 4 KiB
/// ([`small_placement`], [`small_apart`]).
static SMALL: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT));

mod park {
    use super::*;

    const MIB: u64 = 1 << 20;
    const SPARE: usize = 1;
    pub(super) static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
    pub(super) static NORMAL: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(SPARE, &SPARES));
    pub(super) static SMALL: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(SPARE, &SPARES));
    static BYTES: AtomicU64 = AtomicU64::new(0);
    // Serialize budget sampling and block creation, including a block that
    // has been allocated but has not yet been installed in its pool.
    static GROW: Mutex<()> = Mutex::new(());

    fn enabled(value: Option<&str>) -> bool {
        matches!(value.map(str::trim), Some("1" | "2"))
    }

    pub(crate) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = super::on() && enabled(std::env::var("VICTORY_TEX_PARK").ok().as_deref());
            if on {
                tracing::info!("texture parking enabled (VICTORY_TEX_PARK): whole copies can reside in bounded system memory");
            }
            on
        })
    }

    #[derive(Clone, Copy)]
    struct Limits {
        max: Option<u64>,
        shared_keep: Option<u64>,
        physical_floor: u64,
        commit_floor: u64,
    }

    fn limits() -> Limits {
        static LIMITS: std::sync::OnceLock<Limits> = std::sync::OnceLock::new();
        *LIMITS.get_or_init(|| {
            let mb = |key| std::env::var(key).ok().and_then(|v| v.trim().parse::<u64>().ok())
                .map(|v| v.saturating_mul(MIB));
            Limits {
                max: mb("VICTORY_TEX_PARK_MAX_MB"),
                shared_keep: mb("VICTORY_TEX_PARK_SHARED_KEEP_FREE_MB"),
                physical_floor: mb("VICTORY_TEX_PARK_PHYS_FLOOR_MB").unwrap_or(1024 * MIB).max(1024 * MIB),
                commit_floor: mb("VICTORY_TEX_PARK_COMMIT_FLOOR_MB").unwrap_or(2048 * MIB).max(2048 * MIB),
            }
        })
    }

    fn default_shared_keep(budget: u64) -> u64 {
        (budget / 4).clamp(1536 * MIB, 3072 * MIB).min(budget / 2)
    }

    fn headroom(
        memory: Option<[u64; 4]>, status: Option<(u64, u64)>, charged: u64, limit: Limits, critical: bool,
    ) -> u64 {
        let (Some([_, _, budget, shared]), Some((physical, commit))) = (memory, status) else { return 0 };
        if critical {
            return 0;
        }
        let reserve = limit.shared_keep.unwrap_or_else(|| default_shared_keep(budget));
        budget.saturating_sub(reserve).saturating_sub(shared.max(charged))
            .min(physical.saturating_sub(limit.physical_floor))
            .min(commit.saturating_sub(limit.commit_floor))
            .min(limit.max.map_or(u64::MAX, |cap| cap.saturating_sub(charged)))
    }

    pub(super) fn available(memory: Option<[u64; 4]>) -> u64 {
        let status = crate::residency::memory_status().map(|s| (s.ullAvailPhys, s.ullAvailPageFile));
        headroom(memory, status, BYTES.load(Ordering::Relaxed), limits(), crate::residency::critical_commit())
    }

    fn keep_spares(pressure: bool, room: u64) -> usize {
        if pressure || room < BLOCK { 0 } else { SPARE }
    }

    pub(super) fn sweep(memory: Option<[u64; 4]>, pressure: bool, tick: u64) {
        let limit = keep_spares(pressure, available(memory));
        SPARES.store(limit, Ordering::Relaxed);
        for pool in [&NORMAL, &SMALL] {
            if let Ok(mut pool) = pool.try_lock() {
                pool.reclaim(tick, limit, true);
            }
        }
    }

    pub(super) fn block_freed(bytes: u64) {
        BYTES.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub(super) fn grow(device: &ID3D12Device, bytes: u64, parked: bool) -> BlockGrowth<ID3D12Heap> {
        let _one = GROW.lock().unwrap_or_else(|e| e.into_inner());
        let memory = crate::host::host().and_then(|h| h.video_memory());
        let room = if parked { available(memory) } else { crate::resource::park_card_headroom(memory) };
        if bytes > room {
            return BlockGrowth::Deferred;
        }
        let made = texture_heap(device, bytes, parked, true);
        if parked && matches!(&made, BlockGrowth::Attempted(Some(_))) {
            let total = BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes;
            if total == bytes || (total / BLOCK).is_power_of_two() {
                tracing::info!(parked_mb = total >> 20, "parked texture blocks in shared GPU memory");
            }
        }
        made
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn park_requires_an_explicit_mode() {
            assert!(!enabled(None));
            assert!(!enabled(Some("0")));
            assert!(!enabled(Some("yes")));
            assert!(enabled(Some("1")));
            assert!(enabled(Some("2")));
        }

        #[test]
        fn park_preserves_shared_physical_and_commit_reserves() {
            assert_eq!(default_shared_keep(7200 * MIB), 1800 * MIB);
            assert_eq!(default_shared_keep(15_167 * MIB), 3072 * MIB);
            assert_eq!(default_shared_keep(2000 * MIB), 1000 * MIB);
            let lim = Limits { max: None, shared_keep: None, physical_floor: 1024 * MIB, commit_floor: 2048 * MIB };
            let mem = |used| Some([8192 * MIB, 7000 * MIB, 15_167 * MIB, used * MIB]);
            let host = |physical, commit| Some((physical * MIB, commit * MIB));
            let healthy = host(8000, 8000);
            assert_eq!(headroom(mem(8600), healthy, 3008 * MIB, lim, false), 3495 * MIB);
            assert_eq!(headroom(mem(12_100), healthy, 3008 * MIB, lim, false), 0);
            assert_eq!(headroom(mem(8600), host(1056, 8000), 3008 * MIB, lim, false), 32 * MIB);
            assert_eq!(headroom(mem(8600), host(8000, 2048), 3008 * MIB, lim, false), 0);
            assert_eq!(headroom(mem(8600), healthy, 3008 * MIB, lim, true), 0);
            assert_eq!(headroom(None, healthy, 3008 * MIB, lim, false), 0);
            assert_eq!(headroom(mem(8600), None, 3008 * MIB, lim, false), 0);
            let capped = Limits { max: Some(3072 * MIB), ..lim };
            assert_eq!(headroom(mem(8600), healthy, 3008 * MIB, capped, false), 64 * MIB);
            assert_eq!(keep_spares(false, BLOCK), SPARE);
            assert_eq!(keep_spares(true, BLOCK), 0);
            assert_eq!(keep_spares(false, BLOCK - 1), 0);
        }
    }
}

pub(crate) use park::on as park_on;

/// Whether the textures placed at multiples of 4 KiB are cut from blocks of
/// their own, never beside a texture of 64 KiB multiples
/// (`VICTORY_POOL_SMALL_APART=0`: from the same blocks, as before).
///
/// Run f-ps1 (`VICTORY_POOL_SMALL=1`, the same blocks): the house's walls
/// black from their first frame, every time, and no line in the log. A probe
/// on the card (RTX 4070 Ti SUPER) placed ten kinds of the title's small
/// textures side by side at 4 KiB, eight of a kind and one of each, and all
/// kept their own bytes: the card lays them out where they were placed. What is left is a small texture in the same 64 KiB of a
/// block as a texture of 64 KiB multiples (the card maps a block's memory
/// in pages of one size or the other); apart, none is.
fn small_apart() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL_APART").is_none_or(|v| v != "0"))
}

/// The pool a texture of `alignment` is cut from, and whether it is the
/// one of small textures.
fn pool_for(alignment: u64, apart: bool) -> (&'static Mutex<Pool<ID3D12Heap>>, bool) {
    let small = apart && alignment < 64 << 10;
    (if small { &SMALL } else { &TEXTURES }, small)
}
static STAGING: Mutex<Pool<Upload>> = Mutex::new(Pool::with_budget(STAGING_KEPT, &STAGING_SPARES));
static UPLOADS: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));
static SHARED: Mutex<Pool<ID3D12Heap>> = Mutex::new(Pool::with_budget(BUFFERS_KEPT, &BUFFER_SPARES));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A growth callback can defer before making a driver allocation. Only
/// an allocation actually tried and refused starts the growth backoff.
enum BlockGrowth<B> {
    Deferred,
    Attempted(Option<(B, u64)>),
}

/// [`Pool::take_ripe`] of a pool behind a lock, with blocks made while the
/// lock is let go. Making one is a 64 MiB heap or upload buffer, made
/// resident and waited for until it is mapped (`crate::host::resident`,
/// `crate::host::mapped`): a tenth of a millisecond to some, but over a
/// second near the card's budget (`MakeResident` waits for the system to
/// evict first). Under the lock every thread that took a texture, or gave
/// one back, waited for that.
///
/// `ripe` is asked again once a block is made: a block is ripe once the
/// submissions begun before it was made have finished, so its mark is
/// taken after the making (a mark taken before would be too low).
///
/// Two threads that both find no room may each make a block; the second
/// is a block made ahead, or a spare that [`Pool::reclaim`] lets go.
fn take_from<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> Option<B>,
) -> Option<(Piece, B, bool)> {
    take_from_with_growth(pool, len, align, ripe, || BlockGrowth::Attempted(make().map(|memory| (memory, BLOCK))))
}

fn take_from_with_growth<B: Clone + 'static>(
    pool: &'static Mutex<Pool<B>>,
    len: u64,
    align: u64,
    ripe: impl Fn() -> Ripe,
    mut make: impl FnMut() -> BlockGrowth<B>,
) -> Option<(Piece, B, bool)> {
    let first = ripe();
    let mut p = lock(pool);
    let (i, start) = match p.cut(len, align, now(), first)? {
        Some(found) => found,
        None => {
            if only_free() || !p.may_grow(now()) {
                return None;
            }
            drop(p);
            let made = make();
            let mark = ripe().started;
            p = lock(pool);
            let (memory, size) = match made {
                BlockGrowth::Deferred => return None,
                BlockGrowth::Attempted(Some(memory)) => memory,
                BlockGrowth::Attempted(None) => {
                    p.failed_growth(now());
                    return None;
                }
            };
            p.add_and_cut(memory, size, mark, len, align)?
        }
    };
    let ahead = !only_free() && p.short_ahead(now(), first);
    if ahead {
        p.making_ahead += 1;
    }
    let taken = p.taken(i, start, len, first);
    drop(p);
    if ahead {
        /// Counts the block as made (or not) even if `make` unwinds.
        struct Making<B: Clone + 'static>(&'static Mutex<Pool<B>>);
        impl<B: Clone + 'static> Drop for Making<B> {
            fn drop(&mut self) {
                let mut p = lock(self.0);
                p.making_ahead = p.making_ahead.saturating_sub(1);
            }
        }
        let making = Making(pool);
        let made = make();
        let mark = ripe().started;
        let mut p = lock(pool);
        // Counted off under the same lock the block is added under.
        std::mem::forget(making);
        p.making_ahead = p.making_ahead.saturating_sub(1);
        match made {
            BlockGrowth::Deferred => {}
            BlockGrowth::Attempted(Some((memory, size))) => {
                p.add(memory, size, mark);
            }
            BlockGrowth::Attempted(None) => p.failed_growth(now()),
        }
    }
    taken
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Free bytes available for placement in existing texture blocks.
/// Returned pieces begin contributing when reclaim makes their ranges reusable.
pub(crate) fn texture_room() -> u64 {
    lock(&TEXTURES).free_bytes + lock(&SMALL).free_bytes
}

thread_local! {
    /// While set ([`only_free_pieces`]), textures on this thread are cut only
    /// from free ranges of already-in-use texture blocks: no new block is made
    /// (nor any ahead), and `resource.rs` makes no committed texture in place
    /// of a piece the pool did not have.
    static ONLY_FREE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

/// Textures made on this thread until the guard drops take zero new VRAM:
/// see [`ONLY_FREE`].
pub(crate) fn only_free_pieces() -> OnlyFree {
    OnlyFree(ONLY_FREE.with(|f| f.replace(1)))
}

/// Existing local heaps including empty spares, without growing the pool.
pub(crate) fn existing_pieces() -> OnlyFree {
    OnlyFree(ONLY_FREE.with(|flag| {
        let previous = flag.get();
        if previous == 0 {
            flag.set(2);
        }
        previous
    }))
}

/// Whether an existing-pieces guard holds on this thread.
pub(crate) fn only_free() -> bool {
    ONLY_FREE.with(|flag| flag.get() != 0)
}

/// Guard restoring the previous [`ONLY_FREE`] flag on drop.
pub(crate) struct OnlyFree(u8);

impl Drop for OnlyFree {
    fn drop(&mut self) {
        ONLY_FREE.with(|f| f.set(self.0));
    }
}

fn fits_free_in(pool: &'static Mutex<Pool<ID3D12Heap>>, len: u64, align: u64) -> bool {
    let mut p = lock(pool);
    p.rested(now());
    p.blocks.iter().flatten().filter(|b| b.draining_since.is_none() && !b.free.whole(b.size)).any(|b| {
        b.free
            .0
            .iter()
            .any(|(&start, &size)| start.next_multiple_of(align).saturating_add(len) <= start + size)
    })
}

/// Whether a texture of `len` bytes fits in a free range of an already-in-use
/// texture block (never counting empty spare blocks): made there, it consumes
/// zero additional VRAM.
pub(crate) fn fits_free(len: u64) -> bool {
    const ALIGN: u64 = 64 << 10;
    const SMALL_ALIGN: u64 = 4 << 10;
    if len == 0 {
        return false;
    }
    if fits_free_in(&TEXTURES, len, ALIGN) {
        return true;
    }
    len <= ALIGN && small_placement() && small_apart() && fits_free_in(&SMALL, len, SMALL_ALIGN)
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(any(test, feature = "diagnostics"))]
pub(crate) fn memory() -> [u64; 2] {
    fn sum<B>(p: &Pool<B>) -> u64 {
        p.blocks.iter().flatten().map(|block| block.size).sum()
    }
    let textures = sum(&lock(&TEXTURES)) + sum(&lock(&SMALL));
    let staging = sum(&lock(&STAGING));
    [textures >> 20, staging >> 20]
}

/// Whether the texture blocks are counted in the log every five seconds
/// (`VICTORY_POOL_STATS=1`; off by default): how full the blocks are, how
/// their free bytes lie, the textures by the size of their pieces, and what
/// the small ones would hold at multiples of 4 KiB ([`small_placement`]),
/// which costs one more question of the host for each texture made.
///
/// What it showed on an RTX 4070 Laptop (8 GiB), Series S profile,
/// 2026-11-27, five minutes into a run with `VICTORY_POOL_SMALL=0`: 57
/// blocks (3,648 MB) for 2,387 MB of textures, 1,260 MB of them free in 1,655
/// ranges, 25 blocks less than half full and none empty; 13,363 of 15,836
/// textures in pieces of 64 KiB, and 13,748 that would hold 222 MB at
/// multiples of 4 KiB where they held 907 MB.
fn stats_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_STATS").is_some_and(|v| v == "1"))
}

/// The live textures by their piece's bytes (64 KiB and less, to 256 KiB, to
/// 1 MiB, to 4 MiB, more): how many, and the bytes.
static LIVE: [[AtomicU64; 2]; 5] = [const { [const { AtomicU64::new(0) }; 2] }; 5];
/// The live textures that could lie at multiples of 4 KiB and do not: how
/// many, the bytes their pieces hold, and the bytes they would hold there.
static SMALLER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn class(len: u64) -> usize {
    match len {
        0..=0x1_0000 => 0,
        0x1_0001..=0x4_0000 => 1,
        0x4_0001..=0x10_0000 => 2,
        0x10_0001..=0x40_0000 => 3,
        _ => 4,
    }
}

/// A texture took `piece` (`made`) or gave it back; `small`: the bytes it
/// would hold at multiples of 4 KiB, 0 if it could not lie there or was not
/// asked ([`stats_on`]).
fn counted(piece: Piece, small: u64, made: bool) {
    let step = |counter: &AtomicU64, by: u64| {
        if made {
            counter.fetch_add(by, Ordering::Relaxed);
        } else {
            counter.fetch_sub(by, Ordering::Relaxed);
        }
    };
    let live = &LIVE[class(piece.len)];
    step(&live[0], 1);
    step(&live[1], piece.len);
    if small != 0 {
        step(&SMALLER[0], 1);
        step(&SMALLER[1], piece.len);
        step(&SMALLER[2], small);
    }
}

/// The log's line of [`stats_on`].
fn stats() {
    let c = lock(&TEXTURES).census();
    let live: [[u64; 2]; 5] = std::array::from_fn(|i| std::array::from_fn(|j| LIVE[i][j].load(Ordering::Relaxed)));
    let smaller: [u64; 3] = std::array::from_fn(|i| SMALLER[i].load(Ordering::Relaxed));
    let mb = |bytes: u64| bytes >> 20;
    tracing::info!(
        "texture blocks (VICTORY_POOL_STATS=1): {} of them ({} MB), {} MB held by {} textures, {} MB free now in {} ranges (the largest \
         {} KB; {} MB of it in ranges of 1 MiB and more), {} MB resting, {} blocks empty; blocks by how full: {} under a quarter, {} \
         under a half, {} under three quarters, {} above; textures by their piece: {} of 64 KiB ({} MB), {} to 256 KiB ({} MB), {} to \
         1 MiB ({} MB), {} to 4 MiB ({} MB), {} larger ({} MB); {} of them could lie at multiples of 4 KiB and would hold {} MB where \
         they hold {} MB",
        c.blocks,
        mb(c.bytes),
        mb(HELD.load(Ordering::Relaxed)),
        live.iter().map(|l| l[0]).sum::<u64>(),
        mb(c.free),
        c.ranges,
        c.largest >> 10,
        mb(c.wide),
        mb(c.resting),
        c.empty,
        c.full[0],
        c.full[1],
        c.full[2],
        c.full[3],
        live[0][0],
        mb(live[0][1]),
        live[1][0],
        mb(live[1][1]),
        live[2][0],
        mb(live[2][1]),
        live[3][0],
        mb(live[3][1]),
        live[4][0],
        mb(live[4][1]),
        smaller[0],
        mb(smaller[2]),
        mb(smaller[1]),
    );
}

/// For the memory line: texture blocks by how full they are ([`Pool::fullness`]).
#[cfg(feature = "diagnostics")]
pub(crate) fn texture_fullness() -> [u64; 4] {
    lock(&TEXTURES).fullness()
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now(), rest_ms());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct StagingGrowth {
    preferred: u64,
    retry_full_at: u64,
}

impl StagingGrowth {
    /// Reuse a successful smaller size during the pool's backoff interval.
    /// Below 16 MiB, try just the rounded request to bound driver calls.
    fn make<T>(
        &mut self,
        bytes: u64,
        now: u64,
        make: impl FnMut(u64) -> windows::core::Result<T>,
    ) -> Result<(T, u64), (u64, windows::core::Error)> {
        self.make_from(bytes, now, staging_block_bytes(), make)
    }

    fn make_from<T>(
        &mut self,
        bytes: u64,
        now: u64,
        base: u64,
        mut make: impl FnMut(u64) -> windows::core::Result<T>,
    ) -> Result<(T, u64), (u64, windows::core::Error)> {
        let minimum = bytes.next_multiple_of(64 << 10);
        let mut size = if now >= self.retry_full_at {
            base.max(minimum)
        } else if self.preferred >= minimum {
            self.preferred
        } else {
            minimum.next_power_of_two()
        };
        let starting_size = size;
        loop {
            match make(size) {
                Ok(memory) => {
                    if size < starting_size {
                        self.preferred = size;
                        self.retry_full_at = now.saturating_add(GROWTH_BACKOFF_MS);
                    }
                    return Ok((memory, size));
                }
                Err(error) if error.code() == windows::Win32::Foundation::E_OUTOFMEMORY && size > minimum => {
                    size = if size > (16 << 20) { (size / 2).max(minimum) } else { minimum };
                }
                Err(error) => return Err((size, error)),
            }
        }
    }
}

pub(crate) fn staging_block_bytes() -> u64 {
    if crate::residency::small_host_ram() {
        16 << 20
    } else if crate::residency::limited_host_ram() {
        32 << 20
    } else {
        BLOCK
    }
}

static STAGING_GROWTH: Mutex<StagingGrowth> = Mutex::new(StagingGrowth { preferred: BLOCK, retry_full_at: 0 });

/// `bytes` of upload memory, all zeros: the buffer it lies in, where in
/// that buffer, and its mapping. `None`: not pooled.
pub(crate) fn staging(host: &crate::host::Host, bytes: u64, speculative: bool) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8)> {
    if !staging_on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.checked_next_multiple_of(512)?;
    let (piece, memory, again) = take_from_with_growth(&STAGING, bytes, 512, || Ripe::ALL, || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        if speculative && !crate::residency::allow_staging_growth(false) {
            return BlockGrowth::Deferred;
        }
        // Copy the growth preference so neither lock is held across D3D12 calls.
        let previous = *lock(&STAGING_GROWTH);
        let mut growth = previous;
        BlockGrowth::Attempted(match growth.make(bytes, now(), |size| host.try_upload_buffer_own(size)) {
            Ok(((buffer, data), size)) => {
                if growth != previous {
                    growth.retry_full_at = now().saturating_add(GROWTH_BACKOFF_MS);
                    *lock(&STAGING_GROWTH) = growth;
                }
                crate::host::name(&buffer, || "staging of textures (a block)".into());
                Some((Upload(buffer, data), size))
            }
            Err((size, error)) => {
                crate::host::Host::report_upload_error(size, &error);
                None
            }
        })
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
    relocated: std::sync::atomic::AtomicBool,
    /// What [`counted`] was told of it.
    small: u64,
    /// The pool the piece goes back to.
    to: &'static Mutex<Pool<ID3D12Heap>>,
}

struct Methods([*const (); 3]);
// SAFETY: function addresses only.
unsafe impl Sync for Methods {}

static RECLAIM: Methods = Methods([query as *const (), add_ref as *const (), release as *const ()]);

unsafe extern "system" fn query(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
    const E_NOINTERFACE: HRESULT = HRESULT(0x8000_4002_u32 as i32);
    // SAFETY: COM's arguments.
    unsafe {
        if out.is_null() {
            return HRESULT(0x8000_4003_u32 as i32);
        }
        if iid.as_ref().is_some_and(|iid| *iid == IUnknown::IID) {
            add_ref(this);
            *out = this;
            return HRESULT(0);
        }
        *out = std::ptr::null_mut();
    }
    E_NOINTERFACE
}

unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
    // SAFETY: one of ours, alive while a reference to it is.
    unsafe { (*this.cast::<Reclaim>()).references.fetch_add(1, Ordering::Relaxed) + 1 }
}

unsafe extern "system" fn release(this: *mut c_void) -> u32 {
    // SAFETY: as above; the last reference frees the box it was made as.
    unsafe {
        let left = (*this.cast::<Reclaim>()).references.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            let gone = Box::from_raw(this.cast::<Reclaim>());
            if std::ptr::eq(gone.to, &TEXTURES) || std::ptr::eq(gone.to, &SMALL) {
                HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
                counted(gone.piece, gone.small, false);
            }
            lock(gone.to).give(gone.piece, now(), rest_ms());
        }
        left
    }
}

fn small_wanted(value: &str, discrete_nvidia: bool) -> bool {
    match value.trim() {
        "" | "auto" => discrete_nvidia,
        "0" => false,
        _ => true,
    }
}

/// Whether textures of 64 KiB and less are placed at multiples of 4 KiB in
/// their block, where the host allows it (as before; `VICTORY_POOL_SMALL=0`:
/// at multiples of 64 KiB, as every other texture).
///
/// Ported from Belobug/VIctory-Belobug-AMD c278f0d, where 64 KiB multiples
/// are the default: the two device losses of the night of 2026-11-25 with
/// the pool in that fork's report (runs steps-ab2 and start-3) faulted in
/// the same kind of texture: 256x256, block-compressed, 7 levels, placed at
/// a 4 KiB multiple that is no 64 KiB one (offsets 0x406000 and 0x3fe6000 of
/// their blocks), never used before, read by the card the moment its slot
/// was made; the descriptor's base of both lies 0xa000 into the piece, on a
/// 64 KiB multiple, and its first level of 32 KiB from there ends 0x2000
/// past the piece. Why the card faulted there is not proven; textures at
/// 64 KiB multiples have none of that, for some memory (at most 60 KiB a
/// small texture). On an RTX 2060 (driver 621.14) the descriptor's base
/// moved with the offset and no further. The same build, Series S, the
/// switch alone: 13,259 textures of 64 KiB and less held 152 MB, 5,021 MB
/// in use against 5,839 MB with it off, the settled frame 12.5-13 fps
/// (77-80 ms, the card about 93 % busy) against about 10 fps and 100 ms.
/// No device loss. The texture queue was still just over its line (5,044
/// against 4,579). Logs victory-nvidia-play-20261128-202800 and
/// victory-nvidia-play-20261128-194556.
fn small_placement() -> bool {
    // `VICTORY_HOT_AB` file: new placements only (each piece keeps the alignment it was made with).
    if let Some(v) = crate::hot::over("VICTORY_POOL_SMALL") {
        return small_wanted(&v, crate::host::made_host().is_some_and(|host| host.discrete_nvidia()));
    }
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let set = std::env::var("VICTORY_POOL_SMALL").unwrap_or_default();
        small_wanted(&set, crate::host::made_host().is_some_and(|host| host.discrete_nvidia()))
    })
}

/// Diagnostics: whether the card reads a pooled texture inside the piece it
/// was placed in. A block's address is taken as the lowest of its textures'
/// descriptor bases less their pieces' starts (a texture's first level may
/// lie past its piece's start, never before it); a texture whose first level
/// the card would read from past its piece's end is said loudly. (Ported
/// from Belobug/VIctory-Belobug-AMD c278f0d.)
#[cfg(feature = "diagnostics")]
fn where_the_card_reads(heap: &ID3D12Heap, texture: &ID3D12Resource, piece: Piece) {
    static BLOCKS: Mutex<Vec<(usize, u64)>> = Mutex::new(Vec::new());
    static SAID: AtomicU64 = AtomicU64::new(0);
    let Some(base) = crate::book::address(texture) else { return };
    let Some(seen) = base.checked_sub(piece.start) else { return };
    let raw = heap.as_raw() as usize;
    let block = {
        let mut blocks = BLOCKS.lock().unwrap_or_else(|e| e.into_inner());
        match blocks.iter_mut().find(|b| b.0 == raw) {
            Some(b) => {
                b.1 = b.1.min(seen);
                b.1
            }
            None => {
                if blocks.len() >= 4096 {
                    blocks.remove(0);
                }
                blocks.push((raw, seen));
                seen
            }
        }
    };
    let into = base - block - piece.start;
    // SAFETY: a live texture.
    let desc = unsafe { texture.GetDesc() };
    // The first level's bytes, as a copy would have them.
    let mut level = 0u64;
    if let Some(host) = crate::host::made_host() {
        // SAFETY: plain query of a valid description.
        unsafe { host.device.GetCopyableFootprints(&desc, 0, 1, 0, None, None, None, Some(&raw mut level)) };
    }
    if into + level > piece.len {
        let n = SAID.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 50 || n.is_power_of_two() {
            tracing::error!(
                times = n,
                base = format_args!("{base:#x}"),
                piece_start = format_args!("{:#x}", piece.start),
                piece_len = format_args!("{:#x}", piece.len),
                into = format_args!("{into:#x}"),
                first_level_bytes = format_args!("{level:#x}"),
                width = desc.Width,
                height = desc.Height,
                levels = desc.MipLevels,
                format = desc.Format.0,
                "POOL: the card reads a pooled texture's first level past the end of the piece it was placed in"
            );
        }
    }
    // Every placement offset and where the first level lies, a few of them.
    static SHOWN: AtomicU64 = AtomicU64::new(0);
    if into > 0 && SHOWN.fetch_add(1, Ordering::Relaxed) < 40 {
        tracing::info!(
            into = format_args!("{into:#x}"),
            piece_start = format_args!("{:#x}", piece.start),
            piece_len = format_args!("{:#x}", piece.len),
            width = desc.Width,
            height = desc.Height,
            levels = desc.MipLevels,
            format = desc.Format.0,
            alignment = desc.Alignment,
            "pool: a texture's first level lies past its piece's start"
        );
    }
}

/// Textures made in the last second ([`fresh`]), and when.
static RECENT: Mutex<VecDeque<(usize, u64)>> = Mutex::new(VecDeque::new());

/// Whether `texture` was made in a block in the last second.
pub(crate) fn fresh(texture: &ID3D12Resource) -> bool {
    let raw = texture.as_raw() as usize;
    let since = now().saturating_sub(1000);
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().take_while(|r| r.1 >= since).any(|r| r.0 == raw)
}

fn made_now(texture: &ID3D12Resource) {
    let now = now();
    let raw = texture.as_raw() as usize;
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        while recent.front().is_some_and(|r| r.1 + 1000 < now) {
            recent.pop_front();
        }
        recent.push_back((raw, now));
    }
    if !crate::descriptor::host::show_new_later() {
        return;
    }
    let begun = crate::host::submissions().0;
    NEWEST_BEGUN.fetch_max(begun, Ordering::Relaxed);
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let finished = crate::host::submissions().1;
    // Those every submission begun before them has left behind are no
    // one's concern any more (and a raw pointer may come again).
    unseen.retain(|_, b| *b > finished);
    unseen.insert(raw, begun);
}

/// Pooled textures made while submissions begun before them may still run:
/// the submissions begun when each was made (with
/// `crate::descriptor::host::show_new_later` only). Ported from
/// Belobug/VIctory-Belobug-AMD 4cd2d13.
static UNSEEN: std::sync::LazyLock<Mutex<std::collections::HashMap<usize, u64>>> = std::sync::LazyLock::new(Default::default);
/// The newest of those numbers (nothing to look up once it has finished).
static NEWEST_BEGUN: AtomicU64 = AtomicU64::new(0);

/// Whether a texture was made in a block while a submission begun before
/// it may still run ([`begun_before`]).
fn any_unseen() -> bool {
    NEWEST_BEGUN.load(Ordering::Relaxed) > crate::host::submissions().1
}

/// The submissions begun when `texture` was made in a block, if one of
/// those may still be on the card: lists already sent then must not find it
/// in a slot they read by index (`crate::descriptor::host::show_new_later`).
/// Every device loss with the pool in the report of
/// Belobug/VIctory-Belobug-AMD (runs n08, n11, n15, steps-ab2, start-3 and a
/// user's play-1125-2107) was a page fault at the first byte of a texture
/// made that very millisecond, its title slot changed "at once" while lists
/// sent before it read that slot by index.
pub(crate) fn begun_before(texture: &ID3D12Resource) -> Option<u64> {
    if !any_unseen() {
        return None;
    }
    let finished = crate::host::submissions().1;
    let raw = texture.as_raw() as usize;
    let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    unseen.get(&raw).copied().filter(|&begun| begun > finished)
}

/// The private data a resource cut from a block holds ([`Reclaim`]).
const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);

/// Whether `resource` was cut from a block of this module's.
#[cfg(test)]
fn in_block(resource: &ID3D12Resource) -> bool {
    let mut size = 0u32;
    // SAFETY: asks only the size of the private data, if there is any.
    unsafe { resource.GetPrivateData(&KEY, &mut size, None) }.is_ok() && size > 0
}

/// Whether `texture` was placed inside a pool block (so D3D12 aliasing
/// barriers are legal on it; committed fallback textures > `TEXTURE_BLOCK`
/// must not receive aliasing barriers or `Close()` fails with `E_INVALIDARG`).
pub(crate) fn is_pooled(texture: &ID3D12Resource) -> bool {
    if !on() {
        return false;
    }
    let mut size = 0u32;
    // SAFETY: querying presence with `None` writes only `size` and does not AddRef.
    unsafe { texture.GetPrivateData(&KEY, &mut size, None).is_ok() }
}

/// The block `texture` was cut from, as `(pool_addr, block_index)`; `None` if
/// not cut from a block. Used by [`sparse_texture_blocks`] without locking any
/// pool.
pub(crate) fn block_of(texture: &ID3D12Resource) -> Option<(usize, usize)> {
    with_reclaim(texture, |r| (std::ptr::from_ref(r.to) as usize, r.piece.block))
}

pub(crate) fn mark_relocated(texture: &ID3D12Resource) {
    let _ = with_reclaim(texture, |r| r.relocated.store(true, Ordering::Release));
}

pub(crate) fn was_relocated(texture: &ID3D12Resource) -> bool {
    with_reclaim(texture, |r| r.relocated.load(Ordering::Acquire)).unwrap_or(false)
}

fn with_reclaim<T>(texture: &ID3D12Resource, read: impl FnOnce(&Reclaim) -> T) -> Option<T> {
    let mut size = std::mem::size_of::<*mut c_void>() as u32;
    let mut unknown: *mut c_void = std::ptr::null_mut();
    // SAFETY: private data under `KEY` is always our `Reclaim` COM object;
    // `GetPrivateData` AddRefs it and `release` drops that temporary reference
    // while `texture` retains its own reference.
    unsafe {
        texture
            .GetPrivateData(&KEY, &mut size, Some((&raw mut unknown).cast()))
            .ok()?;
        if unknown.is_null() {
            return None;
        }
        let reclaim = &*unknown.cast::<Reclaim>();
        let value = read(reclaim);
        release(unknown);
        Some(value)
    }
}

type TextureBlocks = std::collections::HashSet<(usize, usize)>;
static DRAINED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static DRAINS_ACTIVE: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn has_drains() -> bool {
    DRAINS_ACTIVE.load(Ordering::Relaxed) != 0
}
const DRAIN_LIMIT: u64 = 128 << 20;
const DRAIN_TIMEOUT_MS: u64 = 30_000;
const DRAIN_RETRY_MS: u64 = 120_000;

pub(crate) fn compact_on() -> bool {
    crate::asked_for!("VICTORY_TEXTURE_COMPACT")
}

impl<B: Clone> Pool<B> {
    fn draining_blocks(
        &mut self,
        now: u64,
        pressure: bool,
        pool_id: usize,
        pinned: &TextureBlocks,
        allowance: &mut u64,
        selected: &mut TextureBlocks,
    ) {
        let mut free = 0u64;
        let mut moving = 0u64;
        let mut candidates = Vec::new();
        for (i, block) in self.blocks.iter_mut().enumerate() {
            let Some(block) = block else { continue };
            let pinned = pinned.contains(&(pool_id, i));
            if let Some(mut since) = block.draining_since {
                // Returning pieces may lag the relocation by several fences.
                // Give a progressing drain another interval to finish.
                if block.held < block.draining_held {
                    block.draining_held = block.held;
                    since = now;
                    block.draining_since = Some(now);
                }
                if pinned || now.saturating_sub(since) >= DRAIN_TIMEOUT_MS {
                    block.draining_since = None;
                    block.drain_retry_at = now.saturating_add(DRAIN_RETRY_MS);
                    DRAINED[1].fetch_add(1, Ordering::Relaxed);
                } else {
                    *allowance = allowance.saturating_sub(block.size);
                    moving += block.held;
                    selected.insert((pool_id, i));
                    continue;
                }
            }
            // Relocation only uses holes in another live block of this class.
            if block.held == 0 {
                continue;
            }
            free += block.size - block.held;
            if pressure && !pinned && now >= block.drain_retry_at && block.held < block.size / 2 {
                candidates.push((block.held, std::cmp::Reverse(i), block.size));
            }
        }
        candidates.sort_unstable();
        for (held, std::cmp::Reverse(i), size) in candidates {
            let left = free.saturating_sub(size - held);
            if size > *allowance || moving.saturating_add(held).saturating_mul(2) > left {
                continue;
            }
            let Some(block) = &mut self.blocks[i] else { continue };
            block.draining_since = Some(now);
            block.draining_held = held;
            *allowance -= size;
            moving += held;
            free = left;
            selected.insert((pool_id, i));
        }
    }
}

/// Start with the sparsest local blocks. Existing drains are allowed to
/// finish below the pressure line and expire if their live pieces stay pinned.
pub(crate) fn drain_texture_blocks(now: u64, pressure: bool, pinned: &TextureBlocks) -> TextureBlocks {
    let mut selected = TextureBlocks::new();
    for pool in [&TEXTURES, &SMALL] {
        let mut allowance = DRAIN_LIMIT / 2;
        // Half the cap per alignment class, including its existing drains.
        let id = std::ptr::from_ref(pool) as usize;
        let mut locked = lock(pool);
        locked.rested(now);
        locked.draining_blocks(now, pressure, id, pinned, &mut allowance, &mut selected);
    }
    DRAINS_ACTIVE.store(selected.len(), Ordering::Relaxed);
    selected
}

/// Holes in all texture heaps, including any backed by system memory.
pub(crate) fn compaction_room() -> u64 {
    let local = texture_room();
    if park_on() {
        local + lock(&park::NORMAL).free_bytes + lock(&park::SMALL).free_bytes
    } else {
        local
    }
}

pub(crate) fn park_under_pressure(memory: Option<[u64; 4]>) -> bool {
    park_on() && park::available(memory) < BLOCK
}

/// In-use texture blocks less than `per_mille` thousandths full, as
/// `(pool_addr, block_index)`.
pub(crate) fn sparse_texture_blocks(per_mille: u64) -> std::collections::HashSet<(usize, usize)> {
    let mut sparse = std::collections::HashSet::new();
    let parked = [&park::NORMAL, &park::SMALL];
    for pool in [&TEXTURES, &SMALL].into_iter().chain(parked.into_iter().filter(|_| park_on())) {
        let at = std::ptr::from_ref(pool) as usize;
        let pool = lock(pool);
        for (i, block) in pool.blocks.iter().enumerate() {
            if let Some(block) = block
                && block.held > 0
                && block.held.saturating_mul(1000) < block.size.saturating_mul(per_mille)
            {
                sparse.insert((at, i));
            }
        }
    }
    sparse
}

/// Makes `texture` (a texture or a buffer) give `piece` back to `to` when
/// the last reference to it goes.
fn give_back_to(texture: &ID3D12Resource, piece: Piece, small: u64, to: &'static Mutex<Pool<ID3D12Heap>>) {
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece, small, to, relocated: Default::default() }));
    // SAFETY: a COM object of ours with one reference, which this takes and
    // drops at the end; the texture takes its own.
    unsafe {
        let object = IUnknown::from_raw(made.cast());
        if texture.SetPrivateDataInterface(&KEY, &object).is_err() {
            // Never given back: the piece stays taken, nothing is reused
            // under a texture that may be alive.
            std::mem::forget(object);
        }
    }
}

/// Leila 0004: the queue credits holes in existing heaps, but new local
/// allocations must fit against raw DXGI usage, including capacity still
/// needed for card buffers and render targets.
static GROWTH_REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static GROWTH_REQUIRED: AtomicU64 = AtomicU64::new(0);
static LOCAL_RETURNED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static LOCAL_GROWTH: Mutex<()> = Mutex::new(());

thread_local! {
    static REQUIRED_TEXTURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The one-shot bake or GPU copy writes content that cannot be streamed
/// again from title memory. If necessary it may commit its own texture.
pub(crate) fn required_texture<T>(make: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            REQUIRED_TEXTURE.set(self.0);
        }
    }
    let _restore = Restore(REQUIRED_TEXTURE.replace(true));
    make()
}

fn growth_fits(ceiling: u64, used: u64, bytes: u64, buffers: u64, targets: u64) -> bool {
    let available = ceiling.saturating_sub(used).saturating_sub(buffers).saturating_sub(targets);
    bytes <= available && bytes != 0
}

/// Keep the sample, driver allocation and synchronous residency in one
/// order across both texture pools and the committed fallback. Placements
/// in existing heaps never acquire this lock.
pub(crate) struct LocalGrowth(Option<std::sync::MutexGuard<'static, ()>>);

impl LocalGrowth {
    pub(crate) fn ordered(&self) -> bool {
        self.0.is_some()
    }
}

pub(crate) fn gate_on() -> bool {
    crate::toggled!("VICTORY_POOL_GATE")
}

pub(crate) fn reuse_holes() -> bool {
    crate::toggled!("VICTORY_POOL_REUSE_HOLES")
}

/// The ordinary queue can reuse resident heaps even when a single new
/// allocation would violate the allocator's line. Use the same reserves here.
pub(crate) fn growth_headroom(memory: Option<[u64; 4]>) -> Option<u64> {
    let [budget, used, ..] = memory?;
    Some(crate::resource::local_growth_ceiling(budget).saturating_sub(used)
        .saturating_sub(crate::shadow::card_room_kept())
        .saturating_sub(crate::resource::targets_room_kept(memory)))
}

pub(crate) fn local_growth(bytes: u64, committed: bool) -> Option<LocalGrowth> {
    if !gate_on() {
        return Some(LocalGrowth(None));
    }
    let guard = lock(&LOCAL_GROWTH);
    let memory = crate::host::made_host().and_then(|h| h.video_memory());
    if let Some([budget, used, ..]) = memory
        && !growth_fits(
            crate::resource::local_growth_ceiling(budget),
            used,
            bytes,
            crate::shadow::card_room_kept(),
            crate::resource::targets_room_kept(memory),
        )
    {
        if committed && REQUIRED_TEXTURE.get() {
            GROWTH_REQUIRED.fetch_add(1, Ordering::Relaxed);
        } else {
            GROWTH_REFUSED[usize::from(committed)].fetch_add(1, Ordering::Relaxed);
            return None;
        }
    }
    Some(LocalGrowth(Some(guard)))
}

fn log_local_growth() {
    let Some(host) = crate::host::made_host() else { return };
    let Some([[raw_budget, used, ..], _]) = host.video_memory_groups() else { return };
    let budget = crate::host::effective_video_budget(raw_budget);
    let [blocks_returned, returned_bytes] = LOCAL_RETURNED.each_ref().map(|n| n.load(Ordering::Relaxed));
    let class = |pool: &'static Mutex<Pool<ID3D12Heap>>| {
        let pool = lock(pool);
        let resident = pool.blocks.iter().flatten().map(|block| block.size).sum::<u64>();
        (resident >> 20, pool.free_bytes)
    };
    let (normal, normal_free) = class(&TEXTURES);
    let (small, small_free) = class(&SMALL);
    tracing::info!(
        dxgi_local_usage_mib = used >> 20,
        dxgi_local_budget_mib = raw_budget >> 20,
        growth_ceiling_mib = crate::resource::pool_gate_ceiling(budget) >> 20,
        pool_free_mib = (normal_free + small_free) >> 20,
        normal_pool_mib = normal,
        normal_free_mib = normal_free >> 20,
        small_pool_mib = small,
        small_free_mib = small_free >> 20,
        block_growth_refusals = GROWTH_REFUSED[0].load(Ordering::Relaxed),
        committed_growth_refusals = GROWTH_REFUSED[1].load(Ordering::Relaxed),
        required_committed = GROWTH_REQUIRED.load(Ordering::Relaxed),
        blocks_returned,
        returned_mib = returned_bytes >> 20,
        draining_blocks = DRAINS_ACTIVE.load(Ordering::Relaxed),
        drained_blocks_returned = DRAINED[0].load(Ordering::Relaxed),
        abandoned_drains = DRAINED[1].load(Ordering::Relaxed),
        "texture pool local memory (cumulative allocation and return counters)"
    );
}

/// Result of trying the texture pools before a committed allocation.
pub(crate) enum Pooled {
    Made(ID3D12Resource),
    StaticLimit,
    /// Both placements are at their bounds. Leave the texture due for retry.
    Deferred,
    Unpooled,
}

#[cfg(test)]
impl Pooled {
    fn into_option(self) -> Option<ID3D12Resource> {
        match self {
            Self::Made(texture) => Some(texture),
            Self::StaticLimit | Self::Deferred | Self::Unpooled => None,
        }
    }
}

fn texture_heap(device: &ID3D12Device, size: u64, parked: bool, bounded: bool) -> BlockGrowth<ID3D12Heap> {
    // The callback is reached only after a miss or to replenish spares
    // after a hit. A refusal cannot undo the piece already cut on a hit.
    let permit = if parked {
        LocalGrowth(None)
    } else if let Some(permit) = local_growth(size, false) {
        permit
    } else {
        return BlockGrowth::Deferred;
    };
    let heap = make_texture_heap(device, size, parked, bounded || permit.ordered());
    BlockGrowth::Attempted(heap.map(|heap| (heap, size)))
}

fn make_texture_heap(device: &ID3D12Device, size: u64, parked: bool, bounded: bool) -> Option<ID3D12Heap> {
    let properties = if parked {
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        }
    } else {
        D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }
    };
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: size,
        Properties: properties,
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::fresh(1),
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: valid heap properties and a writable output pointer.
    if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
        if !bounded {
            crate::residency::allocation_error(&e);
        }
        tracing::warn!(error = %e, block_mb = size >> 20, parked, "no block of texture memory");
        return None;
    }
    let heap = heap?;
    // Account for a bounded allocation in the next DXGI sample even when
    // the ordinary texture path requests asynchronous residency.
    let resident = if bounded {
        crate::host::resident(device, &heap).and_then(|()| crate::host::mapped(device))
    } else {
        crate::host::resident_soon(device, &heap, true)
    };
    if let Err(e) = resident {
        tracing::warn!(error = %e, parked, "a block of texture memory is not resident");
        return None;
    }
    Some(heap)
}

/// Queries the requested texture layout once using the same rules for
/// admission and placement. Only a driver-confirmed 4 KiB result enters SMALL.
pub(crate) fn texture_allocation(
    device: &ID3D12Device,
    mut desc: D3D12_RESOURCE_DESC,
    pooled: bool,
) -> Option<(D3D12_RESOURCE_DESC, D3D12_RESOURCE_ALLOCATION_INFO)> {
    if pooled && small_placement() && desc.SampleDesc.Count <= 1 {
        desc.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
        // SAFETY: read-only query on a valid resource description.
        let small = unsafe { device.GetResourceAllocationInfo(0, &[desc]) };
        if small.Alignment == desc.Alignment && small.SizeInBytes != 0 && small.SizeInBytes != u64::MAX {
            return Some((desc, small));
        }
    }
    desc.Alignment = 0;
    // SAFETY: the default alignment is valid for this description.
    let info = unsafe { device.GetResourceAllocationInfo(0, &[desc]) };
    (info.SizeInBytes != 0 && info.SizeInBytes != u64::MAX).then_some((desc, info))
}

pub(crate) struct TextureRequest {
    pub(crate) bytes: u64,
    pub(crate) growth: u64,
    pub(crate) fits: bool,
}

pub(crate) fn request(
    device: &ID3D12Device,
    desc: D3D12_RESOURCE_DESC,
    eligible: bool,
) -> Option<TextureRequest> {
    let pooled = eligible && on();
    let (_, info) = texture_allocation(device, desc, pooled)?;
    let bytes = info.SizeInBytes;
    let align = info.Alignment.max(1);
    let block = texture_block();
    let (pool, separate_small) = pool_for(align, small_apart());
    let fits = pooled && fitting_existing(pool, bytes, align, block);
    let growth = if pooled && !fits && info.Alignment < u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT) {
        let (_, committed) = texture_allocation(device, desc, false)?;
        if reuse_holes() && separate_small
            && fitting_existing(&TEXTURES, committed.SizeInBytes, committed.Alignment.max(1), block)
        {
            return Some(TextureRequest { bytes: committed.SizeInBytes, growth: 0, fits: true });
        }
        let max = if ahead() > 0 { block } else { block / 2 };
        if bytes <= max { block.min(committed.SizeInBytes) } else { committed.SizeInBytes }
    } else {
        bytes
    };
    Some(TextureRequest { bytes, growth, fits })
}

fn fitting_existing(pool: &'static Mutex<Pool<ID3D12Heap>>, len: u64, align: u64, block: u64) -> bool {
    let ripe = Ripe::now();
    let max = if reuse_holes() || ripe.ahead > 0 { block } else { block / 2 };
    if len > max {
        return false;
    }
    let mut pool = lock(pool);
    pool.rested(now());
    fitting_piece(&pool, len, align, ripe)
}

fn fitting_piece<B: Clone>(pool: &Pool<B>, len: u64, align: u64, ripe: Ripe) -> bool {
    pool.blocks.iter().flatten().any(|block| {
        block.draining_since.is_none()
            && (ripe.is(block) || ripe.ahead > 0)
            && block.free.0.iter().any(|(&start, &size)| {
                start.next_multiple_of(align).saturating_add(len) <= start.saturating_add(size)
            })
    })
}

/// A texture of `desc` (no target, depth or unordered access) in a block.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
) -> Pooled {
    if !on() {
        return Pooled::Unpooled;
    }
    // SAFETY: the caller supplies a valid resource description.
    let Some((d, info)) = texture_allocation(device, unsafe { *desc }, true) else {
        return Pooled::Unpooled;
    };
    // For the census ([`stats_on`]): what its piece would be at multiples of
    // 4 KiB, if it does not lie at those and the host would have it there.
    let small = if stats_on() && info.Alignment > u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) {
        // SAFETY: the caller's description.
        let mut at = unsafe { *desc };
        at.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
        // SAFETY: a plain query.
        let there = unsafe { device.GetResourceAllocationInfo(0, &[at]) };
        if there.SizeInBytes != u64::MAX && there.Alignment == at.Alignment { there.SizeInBytes } else { 0 }
    } else {
        0
    };
    let (mut len, align) = (info.SizeInBytes, info.Alignment.max(1));
    if !crate::resource::texture_budget_allows_allocation(len) {
        return Pooled::StaticLimit;
    }
    let (mut card, is_small) = pool_for(align, small_apart());
    let mut d = d;
    let block = texture_block();
    {
        let mut p = lock(card);
        if p.block == 0 {
            p.block = block;
        }
    }
    let parking = park_on();
    let mut local = take_from_with_growth(card, len, align, Ripe::now, || {
        if parking {
            park::grow(device, block, false)
        } else {
            texture_heap(device, block, false, false)
        }
    });
    // APART still keeps the two hardware placement classes separate. When
    // the small pool has no piece, ask for the ordinary D3D12 layout and
    // spend already-resident normal space, with no growth or drain cancel.
    if local.is_none() && is_small && ONLY_FREE.get() == 2 && reuse_holes()
        && let Some((ordinary, info)) = texture_allocation(device, d, false)
        && crate::resource::texture_budget_allows_allocation(info.SizeInBytes)
        && let Some(piece) = take_from_with_growth(&TEXTURES, info.SizeInBytes, info.Alignment.max(1), Ripe::now, || BlockGrowth::Deferred)
    {
        (card, d, len, local) = (&TEXTURES, ordinary, info.SizeInBytes, Some(piece));
    }
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let (pool, (piece, heap, again), parked) = match local {
        Some(piece) => (card, piece, false),
        None if parking && !only_free() => {
            let pool = if is_small { &park::SMALL } else { &park::NORMAL };
            let Some(rounded) = len.checked_next_multiple_of(64 << 10) else { return Pooled::Unpooled };
            let parked_size = BLOCK.max(rounded);
            let ripe = || {
                let base = Ripe::now();
                let ahead = if parked_size == BLOCK { base.ahead.min(park::SPARES.load(Ordering::Relaxed)) } else { 0 };
                Ripe { ahead, ..base }
            };
            let Some(piece) = take_from_with_growth(pool, len, align, ripe, || park::grow(device, parked_size, true)) else {
                return Pooled::Deferred;
            };
            (pool, piece, true)
        }
        None => return Pooled::Unpooled,
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    match (result, made) {
        (Ok(()), Some(made)) => {
            if !parked {
                HELD.fetch_add(piece.len, Ordering::Relaxed);
                counted(piece, small, true);
            }
            give_back_to(&made, piece, small, pool);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                // SAFETY: the heap is live for this placement.
                let heap_bytes = unsafe { heap.GetDesc() }.SizeInBytes;
                crate::book::block(&heap, &made, piece.start, heap_bytes);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(pool).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
                    let (submission, since) = block.unwrap_or_default();
                    format!(
                        "; piece {:#x}+{:#x} of block {} {:#x} made {:.1} s before it at submission {submission}, used before: {again}, made at submissions {:?}",
                        piece.start,
                        piece.len,
                        piece.block,
                        heap.as_raw() as usize,
                        now().saturating_sub(since) as f64 / 1e3,
                        crate::host::submissions()
                    )
                });
            }
            Pooled::Made(made)
        }
        _ => {
            lock(pool).give(piece, now(), rest_ms());
            if parking { Pooled::Deferred } else { Pooled::Unpooled }
        }
    }
}

/// Whether upload buffers and shared buffers (the PC's memory, which the
/// CPU maps) of up to [`BUFFER_MOST`] are cut from blocks
/// (`VICTORY_BUFFER_POOL=0`: each an allocation of its own, as before).
///
/// Each was a committed resource made resident on the thread that asked
/// for it, about a millisecond each and up to 22 ms while the system pages.
/// A play log of 2026-11-28 02:20
/// counted in each 5 seconds of play 300 to 441 upload buffers made (355 to
/// 693 ms of waiting) and 220 to 382 shared buffers (180 to 790 ms), on the
/// threads that translate and submit the title's lists; the card's own
/// buffers were 44 to 51 (about 30 ms). Cut from a block, a buffer is one
/// placement and one mapping; the block's residency is waited for once per
/// 64 MiB.
///
/// A piece used before is zeroed by the CPU before it is handed out: a
/// committed buffer starts as zeros, and callers count on that (the host
/// copies of title buffers are compared against their card side, which
/// began as zeros). The card's own buffers are not pooled: no CPU can zero
/// them.
pub(crate) fn buffers_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // Off on a small host by default: the pool's 64 MiB L0 blocks sit
        // there until they are empty whole (a single cached piece pins one),
        // and with under 24 GiB of RAM the L0 caches of ours add up past
        // the 8 GiB Windows gives the card (issue #1520). A switch decides
        // as before.
        std::env::var_os("VICTORY_BUFFER_POOL").map_or_else(|| !crate::residency::small_host_ram(), |v| v != "0")
    })
}

/// The largest buffer [`cpu_buffer`] cuts from a block; larger ones are
/// allocations of their own.
const BUFFER_MOST: u64 = 4 << 20;

/// Empty blocks of buffers kept ([`room`]): they are the PC's memory, and
/// commit charge (a log of 2026-11-28 had 674 MB of it left).
const BUFFERS_KEPT: usize = 2;

/// The piece a buffer of `size` bytes takes in a block: buffers lie at
/// multiples of 64 KiB. `None`: larger than [`BUFFER_MOST`], not cut from
/// a block.
fn buffer_piece(size: u64) -> Option<u64> {
    (size <= BUFFER_MOST).then(|| size.max(1).next_multiple_of(u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT)))
}

/// Where a buffer of [`cpu_buffer`] lies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum CpuBuffer {
    /// An upload buffer (`crate::host::Host::upload_buffer`): the card
    /// reads it, the CPU writes it (write-combined).
    Upload,
    /// A shared buffer (`crate::host::Host::shared_buffer_now`): the PC's
    /// memory, cached, which shaders may read and write.
    Shared,
}

/// Buffers cut from blocks since the start, by kind (upload, shared).
pub(crate) static CUT_BUFFERS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A buffer of `size` bytes in a block of `kind`, mapped, all zeros: what
/// `Host::upload_buffer` or `Host::shared_buffer_now` would have made.
/// `None`: not pooled (switched off, or larger than [`BUFFER_MOST`]) or the
/// host refused; the caller makes an allocation of its own then.
pub(crate) fn cpu_buffer(device: &ID3D12Device, kind: CpuBuffer, size: u64) -> Option<(ID3D12Resource, *mut u8)> {
    if !buffers_on() {
        return None;
    }
    const ALIGN: u64 = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
    let len = buffer_piece(size)?;
    let pool = match kind {
        CpuBuffer::Upload => &UPLOADS,
        CpuBuffer::Shared => &SHARED,
    };
    let (piece, heap, again) = take_from(pool, len, ALIGN, || Ripe::ALL, || {
        let properties = match kind {
            CpuBuffer::Upload => D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() },
            CpuBuffer::Shared => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
        };
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: BLOCK,
            Properties: properties,
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | crate::host::buffer_not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, ?kind, "no block of buffers");
            return None;
        }
        let heap = heap?;
        let waited = crate::host::buffer_resident(device, &heap).and_then(|()| match kind {
            CpuBuffer::Upload => Ok(()),
            CpuBuffer::Shared => crate::host::buffer_mapped(device),
        });
        if let Err(e) = waited {
            tracing::warn!(error = %e, ?kind, "a block of buffers is not resident");
            return None;
        }
        Some(heap)
    })?;
    let (flags, state) = match kind {
        CpuBuffer::Upload => (D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_STATE_GENERIC_READ),
        CpuBuffer::Shared => (D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON),
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let placed = unsafe { device.CreatePlacedResource(&heap, piece.start, &desc, state, None, &mut made) };
    let Some(made) = placed.ok().and(made) else {
        lock(pool).give(piece, now(), rest_ms());
        return None;
    };
    let mut data = std::ptr::null_mut();
    // SAFETY: the whole of a CPU-visible buffer.
    if unsafe { made.Map(0, None, Some(&mut data)) }.is_err() || data.is_null() {
        lock(pool).give(piece, now(), rest_ms());
        return None;
    }
    if again {
        // SAFETY: the mapping holds `size` bytes, ours alone.
        unsafe { std::ptr::write_bytes(data.cast::<u8>(), 0, size as usize) };
    }
    give_back_to(&made, piece, 0, pool);
    CUT_BUFFERS[kind as usize].fetch_add(1, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    crate::book::made(&made, || match kind {
        CpuBuffer::Upload => "an upload buffer in a block".into(),
        CpuBuffer::Shared => "a shared buffer in a block".into(),
    });
    Some((made, data.cast()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v20_texture_uses_a_large_resident_piece_without_block_growth() {
        let size = 16 << 20;
        let mut pool = Pool::new(1);
        pool.block = size;
        pool.add((), size, 0);
        let len = 12 << 20;
        assert!(fitting_piece(&pool, len, 64 << 10, Ripe::ALL));
        assert!(pool.cut(len, 64 << 10, 0, Ripe::ALL).is_none());
        let _resident = existing_pieces();
        assert_eq!(pool.cut(len, 64 << 10, 0, Ripe::ALL), Some(Some((0, 0))));
        assert!(!fitting_piece(&pool, len, 64 << 10, Ripe::ALL));
    }

    #[test]
    fn v20_texture_ordinary_streaming_leaves_a_draining_block_to_retire() {
        let mut pool = Pool::new(0);
        let size = 16 << 20;
        pool.block = size;
        pool.add((), size, 0);
        pool.blocks[0].as_mut().unwrap().draining_since = Some(1);
        assert_eq!(pool.cut(64 << 10, 64 << 10, 1, Ripe::ALL), Some(None));
        assert!(!fitting_piece(&pool, 64 << 10, 64 << 10, Ripe::ALL));
        assert!(required_texture(|| pool.cut(64 << 10, 64 << 10, 1, Ripe::ALL)).flatten().is_some());
    }

    #[test]
    fn pool_small_auto_and_matching_alignment() {
        assert!(small_wanted("auto", true));
        assert!(!small_wanted("auto", false));
        assert!(!small_wanted("0", true));
        assert!(small_wanted("1", false));
        let mut pool = Pool::new(0);
        pool.block = 64 << 10;
        pool.add((), 64 << 10, 0);
        assert!(matches!(pool.cut(4096, 4096, 0, Ripe::ALL), Some(Some(_))));
        assert!(fitting_piece(&pool, 4096, 4096, Ripe::ALL));
        assert!(!fitting_piece(&pool, 4096, 64 << 10, Ripe::ALL));
    }

    #[test]
    fn pool_gate_checks_growth_without_denial_of_an_existing_piece() {
        const MIB: u64 = 1 << 20;
        const SIZE: u64 = 16 * MIB;
        const CEILING: u64 = 6950 * MIB;
        const BUFFERS: u64 = 128 * MIB;
        const TARGETS: u64 = 256 * MIB;
        static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(SPARE));
        lock(&POOL).block = SIZE;
        let used = std::cell::Cell::new(CEILING - BUFFERS - TARGETS - SIZE);
        let refused = std::cell::Cell::new(0);
        let ripe = || Ripe { ahead: 1, ..Ripe::ALL };
        let take = || take_from_with_growth(&POOL, SIZE / 2, 64 << 10, ripe, || {
            if growth_fits(CEILING, used.get(), SIZE, BUFFERS, TARGETS) {
                used.set(used.get() + SIZE);
                BlockGrowth::Attempted(Some((1, SIZE)))
            } else {
                refused.set(refused.get() + 1);
                BlockGrowth::Deferred
            }
        });
        assert!(take().is_some(), "growth fits exactly");
        used.set(CEILING + 1);
        assert!(take().is_some(), "a hit succeeds even when pre-growth is refused");
        assert!(take().is_none(), "a miss does not grow when over budget");
        assert_eq!(lock(&POOL).blocks(), 1);
        assert_eq!(refused.get(), 3, "two pre-growth attempts and one miss");
        assert!(!growth_fits(CEILING, u64::MAX, SIZE, BUFFERS, TARGETS));
    }

    #[test]
    fn parse_texture_block_mb_accepts_powers_of_two_4_to_64() {
        assert_eq!(parse_texture_block_mb(None), 64 << 20);
        assert_eq!(parse_texture_block_mb(Some("16")), 16 << 20);
        assert_eq!(parse_texture_block_mb(Some(" 8 ")), 8 << 20);
        assert_eq!(parse_texture_block_mb(Some("4")), 4 << 20);
        assert_eq!(parse_texture_block_mb(Some("32")), 32 << 20);
        assert_eq!(parse_texture_block_mb(Some("64")), 64 << 20);
        assert_eq!(parse_texture_block_mb(Some("12")), BLOCK);
        assert_eq!(parse_texture_block_mb(Some("2")), BLOCK);
        assert_eq!(parse_texture_block_mb(Some("128")), BLOCK);
        assert_eq!(parse_texture_block_mb(Some("bad")), BLOCK);
    }

    #[test]
    fn smaller_blocks_keep_as_many_bytes_empty() {
        for mb in [64u64, 32, 16, 4] {
            let block_bytes = mb << 20;
            let mut pool: Pool<u32> = Pool::new(SPARE_KEPT);
            pool.block = block_bytes;
            for i in 0..1100 {
                pool.add(i, block_bytes, 0);
            }
            pool.reclaim(0, SPARE_KEPT, true);
            assert_eq!(pool.blocks() as u64 * pool.size(), SPARE_KEPT as u64 * BLOCK);
            pool.reclaim(0, SPARE, true);
            assert_eq!(pool.blocks() as u64 * pool.size(), SPARE as u64 * BLOCK);
        }
        let mut pool: Pool<u32> = Pool::new(SPARE_KEPT);
        pool.block = texture_block();
        assert_eq!(pool.scale() as u64 * texture_block(), BLOCK);
    }

    #[test]
    fn only_free_pieces_never_grows_or_cuts_from_empty_blocks() {
        let block_bytes = 16 << 20;
        let mut pool: Pool<u32> = Pool::new(SPARE);
        pool.block = block_bytes;
        pool.add(1, block_bytes, 0);
        let mut grew = 0u32;
        {
            let _guard = only_free_pieces();
            // Only empty block exists: must not cut from it or grow.
            let got = pool.take_sized(64 << 10, 64 << 10, 0, Ripe::ALL, || {
                grew += 1;
                Some((99, block_bytes))
            });
            assert!(got.is_none());
            assert_eq!(grew, 0);
        }
        // Now occupy one piece in block 0 normally, and add an empty block 1.
        let (first, _, _) = pool
            .take_sized(64 << 10, 64 << 10, 0, Ripe::ALL, || Some((2, block_bytes)))
            .expect("normal cut");
        assert_eq!(first.block, 0);
        pool.add(3, block_bytes, 0);
        {
            let _guard = only_free_pieces();
            // Cuts into the free range of in-use block 0 without growing.
            let (second, _, _) = pool
                .take_sized(64 << 10, 64 << 10, 0, Ripe::ALL, || {
                    grew += 1;
                    Some((100, block_bytes))
                })
                .expect("free-piece cut from in-use block");
            assert_eq!(second.block, 0);
            assert_eq!(grew, 0);
            // Request too large for block 0's remaining free space (fits empty block 1):
            // must refuse rather than consuming empty block 1 or growing.
            let too_big = pool.take_sized(block_bytes, 64 << 10, 0, Ripe::ALL, || {
                grew += 1;
                Some((101, block_bytes))
            });
            assert!(too_big.is_none());
            assert_eq!(grew, 0);
        }
    }

    #[test]
    fn pool_rest_ms_defaults_and_clamps() {
        assert_eq!(parse_rest_ms(None), 1500);
        assert_eq!(parse_rest_ms(Some("bad")), 1500);
        assert_eq!(parse_rest_ms(Some("0")), 250);
        assert_eq!(parse_rest_ms(Some(" 700 ")), 700);
        assert_eq!(parse_rest_ms(Some("15000")), 10_000);
    }

    /// What size of buffer is cut from a block, and the piece it takes.
    #[test]
    fn buffers_up_to_four_mib_are_cut_at_multiples_of_64_kib() {
        assert_eq!(buffer_piece(0), Some(64 << 10));
        assert_eq!(buffer_piece(1), Some(64 << 10));
        assert_eq!(buffer_piece(64 << 10), Some(64 << 10));
        assert_eq!(buffer_piece((64 << 10) + 1), Some(128 << 10));
        assert_eq!(buffer_piece(BUFFER_MOST), Some(BUFFER_MOST));
        assert_eq!(buffer_piece(BUFFER_MOST + 1), None);
        assert_eq!(buffer_piece(64 << 20), None);
    }

    /// Upload and shared buffers cut from blocks: apart, mapped, all zeros
    /// (also a piece used again after its rest), known as cut from a block,
    /// and their pieces back in the pool once they go.
    #[test]
    fn buffers_cut_from_blocks_start_as_zeros_and_come_back() {
        let Some(host) = crate::host::host() else { return };
        if !buffers_on() {
            return;
        }
        for kind in [CpuBuffer::Upload, CpuBuffer::Shared] {
            let a = cpu_buffer(&host.device, kind, 1000).expect("a buffer");
            let b = cpu_buffer(&host.device, kind, 70_000).expect("a buffer");
            assert!(in_block(&a.0) && in_block(&b.0));
            // SAFETY: plain queries of live buffers.
            let (at_a, at_b) = unsafe { (a.0.GetGPUVirtualAddress(), b.0.GetGPUVirtualAddress()) };
            assert!(at_a.abs_diff(at_b) >= 1000, "{kind:?}: the buffers overlap");
            // SAFETY: the buffers' mappings.
            unsafe {
                assert!(std::slice::from_raw_parts(a.1, 1000).iter().all(|&x| x == 0));
                std::ptr::write_bytes(a.1, 0xab, 1000);
                std::ptr::write_bytes(b.1, 0xcd, 70_000);
            }
            drop((a, b));
        }
        // Let the real buffers in both pools rest in parallel. Allocator
        // tests below exercise reclamation with explicit timestamps.
        std::thread::sleep(std::time::Duration::from_millis(rest_ms() + 100));
        for kind in [CpuBuffer::Upload, CpuBuffer::Shared] {
            let mut again = Vec::new();
            for _ in 0..4 {
                let c = cpu_buffer(&host.device, kind, 70_000).expect("a buffer");
                // SAFETY: the buffer's mapping.
                assert!(unsafe { std::slice::from_raw_parts(c.1, 70_000) }.iter().all(|&x| x == 0), "{kind:?}: not zeros");
                again.push(c);
            }
        }
        // A committed buffer is not one.
        let (own, _) = host.upload_buffer_own(4096).expect("a buffer");
        assert!(!in_block(&own));
    }

    /// The card reads what the CPU wrote into an upload buffer cut from a
    /// block, and writes a shared buffer cut from a block where the CPU
    /// reads it: buffers at other places than a block's start, beside
    /// others in the same block.
    #[test]
    fn the_card_reads_and_writes_buffers_cut_from_blocks() {
        let Some(host) = crate::host::host() else { return };
        if !buffers_on() {
            return;
        }
        const LEN: usize = 100_000;
        let device = &host.device;
        // Two of each, so that the second lies past the first in its block.
        let _first_upload = cpu_buffer(device, CpuBuffer::Upload, LEN as u64).expect("an upload buffer");
        let _first_shared = cpu_buffer(device, CpuBuffer::Shared, LEN as u64).expect("a shared buffer");
        let (from, from_data) = cpu_buffer(device, CpuBuffer::Upload, LEN as u64).expect("an upload buffer");
        let (to, to_data) = cpu_buffer(device, CpuBuffer::Shared, LEN as u64).expect("a shared buffer");
        let pattern: Vec<u8> = (0..LEN).map(|i| (i * 7 + i / 251) as u8).collect();
        // SAFETY: the buffers' mappings, `LEN` bytes each.
        unsafe {
            std::ptr::copy_nonoverlapping(pattern.as_ptr(), from_data, LEN);
            std::ptr::write_bytes(to_data, 0xee, LEN);
        }
        // SAFETY: plain object creation and a copy between two live
        // buffers, waited for before they go.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .expect("a queue");
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).expect("a list");
            list.CopyBufferRegion(&to, 0, &from, 0, LEN as u64);
            list.Close().expect("the list closed");
            queue.ExecuteCommandLists(&[Some(list.cast().expect("a command list"))]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
            queue.Signal(&fence, 1).expect("a signal");
            let started = std::time::Instant::now();
            while fence.GetCompletedValue() < 1 {
                assert!(started.elapsed() < std::time::Duration::from_secs(10), "the copy never ran");
                std::thread::yield_now();
            }
            assert!(std::slice::from_raw_parts(to_data, LEN) == pattern.as_slice(), "the card's copy differs");
        }
    }

    /// Acceptance: buffers of 64 KiB, the size most are, cut from a block
    /// against made each as an allocation of its own (what the threads that
    /// translate and submit lists made 60 to 90 a second of, each kind, in
    /// a play log of 2026-11-28). Prints both times; with
    /// `VICTORY_ACCEPTANCE=1`, in a release build and a run of its own
    /// (`cargo test --release -p victory-gpu --lib acceptance_buffers --
    /// --test-threads=1`), fails unless the pool is at least five times as
    /// fast. Measured 118 to 139 times on an RTX 5070 Ti.
    #[test]
    fn acceptance_buffers_cut_from_blocks() {
        let Some(host) = crate::host::host() else { return };
        if !buffers_on() {
            return;
        }
        const N: usize = 256;
        const SIZE: u64 = 64 << 10;
        let best_of = |work: &mut dyn FnMut()| {
            (0..3)
                .map(|_| {
                    let began = std::time::Instant::now();
                    work();
                    began.elapsed()
                })
                .min()
                .unwrap_or_default()
        };
        for kind in [CpuBuffer::Upload, CpuBuffer::Shared] {
            let own = best_of(&mut || {
                let made: Vec<_> = (0..N)
                    .map(|_| match kind {
                        CpuBuffer::Upload => host.upload_buffer_own(SIZE),
                        CpuBuffer::Shared => host.shared_buffer_own(SIZE),
                    })
                    .collect();
                assert!(made.iter().all(Option::is_some));
            });
            // The block is made first, once, as a frame's first buffer
            // would make it; what is timed is a frame's buffers after it.
            drop(cpu_buffer(&host.device, kind, SIZE));
            let cut = best_of(&mut || {
                let made: Vec<_> = (0..N).map(|_| cpu_buffer(&host.device, kind, SIZE)).collect();
                assert!(made.iter().all(Option::is_some));
            });
            let ratio = own.as_secs_f64() / cut.as_secs_f64().max(1e-9);
            eprintln!(
                "acceptance: {N} {kind:?} buffers of 64 KiB: own allocations {:.3} ms, cut from a block {:.3} ms, {ratio:.1} times as fast",
                own.as_secs_f64() * 1e3,
                cut.as_secs_f64() * 1e3
            );
            let checked = std::env::var_os("VICTORY_ACCEPTANCE").is_some_and(|v| v == "1");
            assert!(!checked || cfg!(debug_assertions) || ratio >= 5.0, "{kind:?}: {ratio:.2} times as fast, asked for 5");
        }
    }

    /// Textures of 4 KiB multiples go to blocks of their own when kept
    /// apart; everything else, and everything when not, to the others.
    #[test]
    fn small_textures_are_cut_from_blocks_of_their_own() {
        let small = |alignment: u64, apart: bool| pool_for(alignment, apart).1;
        assert!(small(4096, true));
        assert!(!small(64 << 10, true));
        assert!(!small(4 << 20, true));
        assert!(!small(4096, false));
        assert!(std::ptr::eq(pool_for(4096, true).0, &SMALL));
        assert!(std::ptr::eq(pool_for(64 << 10, true).0, &TEXTURES));
    }

    #[test]
    fn ranges_are_cut_aligned_and_join_again() {
        let mut r = Ranges::new(1024);
        assert_eq!(r.take(100, 64), Some(0));
        assert_eq!(r.take(100, 64), Some(128));
        assert_eq!(r.take(28, 4), Some(100));
        assert_eq!(r.take(2000, 4), None);
        r.give(128, 100);
        r.give(0, 100);
        assert!(!r.whole(1024));
        r.give(100, 28);
        assert!(r.whole(1024));
    }

    /// A piece is cut from the fullest block with room, so that a sparse
    /// block empties as its pieces go and is let go.
    #[test]
    fn pieces_are_cut_from_the_fullest_block_with_room() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        // Two blocks: a quarter of each taken in eight pieces.
        let mut pieces = Vec::new();
        for _ in 0..16 {
            pieces.push(pool.take(BLOCK / 32, 65536, 0, make).unwrap().0);
        }
        let first = pieces[0].block;
        let mut more = Vec::new();
        while more.len() < 32 {
            let (p, _, _) = pool.take(BLOCK / 32, 65536, 0, make).unwrap();
            more.push(p);
        }
        assert!(pool.blocks() >= 2);
        // Every piece of the first block but one back: it is the sparse one.
        let (sparse, dense): (Vec<Piece>, Vec<Piece>) = pieces.into_iter().chain(more).partition(|p| p.block == first);
        let kept = sparse[0];
        for p in sparse.into_iter().skip(1) {
            pool.give(p, 0, REST);
        }
        pool.rested(REST);
        let (p, _, _) = pool.take(BLOCK / 32, 65536, REST, make).unwrap();
        assert_ne!(p.block, kept.block, "a new piece goes to a fuller block");
        assert!(dense.iter().any(|d| d.block == p.block));
        // The last piece of the sparse block back: the block goes.
        let blocks = pool.blocks();
        pool.give(kept, REST, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), blocks - 1);
        assert_eq!(pool.fullness().iter().sum::<u64>(), pool.blocks() as u64);
    }

    #[test]
    fn the_census_counts_what_is_free_resting_and_how_full_blocks_are() {
        let mut pool: Pool<u32> = Pool::new(2);
        let (kept, ..) = pool.take(BLOCK / 2, 64 << 10, 0, || Some(1)).unwrap();
        let (given, ..) = pool.take(1 << 20, 64 << 10, 0, || Some(1)).unwrap();
        assert_eq!((kept.start, given.start), (0, BLOCK / 2));
        let c = pool.census();
        assert_eq!((c.blocks, c.empty, c.ranges, c.resting), (1, 0, 1, 0));
        assert_eq!(c.free, BLOCK / 2 - (1 << 20));
        assert_eq!(c.full, [0, 0, 1, 0]);
        // A piece given back rests: neither held nor free.
        pool.give(given, 0, REST);
        let c = pool.census();
        assert_eq!((c.resting, c.free, c.full), (1 << 20, BLOCK / 2 - (1 << 20), [0, 0, 1, 0]));
        pool.reclaim(REST, 2, false);
        let c = pool.census();
        assert_eq!((c.resting, c.free, c.ranges, c.largest, c.wide), (0, BLOCK / 2, 1, BLOCK / 2, BLOCK / 2));
        assert_eq!(c.full, [0, 0, 1, 0]);
    }

    #[test]
    fn budget_room_tracks_free_ranges_through_release_reuse_and_trim() {
        let mut pool = Pool::new(2);
        let (first, ..) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (second, ..) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        assert_eq!(pool.free_bytes, 0);
        pool.give(first, 0, REST);
        pool.reclaim(REST - 1, 2, false);
        assert_eq!(pool.free_bytes, 0);
        assert!(pool.take(1, 1, REST - 1, || None).is_none());
        assert_eq!(pool.free_bytes, 0);

        pool.reclaim(REST, 2, false);
        assert_eq!(pool.free_bytes, BLOCK / 2);
        let (reused, ..) = pool.take(BLOCK / 2, 1, REST, || None).unwrap();
        assert_eq!(reused, first);
        assert_eq!(pool.free_bytes, 0);
        pool.give(reused, REST, REST);
        pool.give(second, REST, REST);
        pool.reclaim(2 * REST, 2, true);
        assert_eq!(pool.free_bytes, BLOCK);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.free_bytes, 0);
    }

    #[test]
    fn rejected_texture_placement_stays_charged_until_reclaim() {
        static POOL: Mutex<Pool<u32>> = Mutex::new(Pool::new(2));
        let (piece, ..) = take_from(&POOL, BLOCK / 4, 1, || Ripe::ALL, || Some(1)).unwrap();
        let mut pool = lock(&POOL);
        assert_eq!(pool.free_bytes, 3 * BLOCK / 4);
        // CreatePlacedResource failed. Return the reservation without a live texture.
        pool.give(piece, 0, REST);
        pool.reclaim(REST - 1, 2, false);
        assert_eq!(pool.free_bytes, 3 * BLOCK / 4);
        assert_eq!(pool.free_bytes, pool.census().free);
        pool.reclaim(REST, 2, false);
        assert_eq!(pool.free_bytes, BLOCK);
    }

    #[test]
    fn textures_are_counted_by_their_piece() {
        assert_eq!([0x1_0000, 0x1_0001, 0x4_0000, 0x10_0000, 0x40_0000, 0x40_0001].map(class), [0, 1, 1, 2, 3, 4]);
    }

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
    }

    #[test]
    fn empty_texture_blocks_scale_only_when_opted_in() {
        for (gib, without_ripe, with_ripe) in [
            // Without a ripe target: a 32nd of the card, at least STAGING_KEPT (2 since 62c13818).
            (1u64, 2, 12),
            (8, 4, 12),
            (12, 6, 12),
            (16, 8, 12),
            (24, 12, 12),
            (32, 16, 16),
            (256, SPARE_KEPT, SPARE_KEPT),
        ] {
            let budget = gib << 30;
            for (percent, legacy) in [(84, SPARE_KEPT), (85, SPARE), (86, SPARE)] {
                let memory = Some([budget, (budget * percent).div_ceil(100), 0, 0]);
                let limit = spares(memory, true);
                for (ripe_ahead, expected) in [
                    (None, legacy),
                    (Some(0), legacy.min(without_ripe)),
                    (Some(DEFAULT_RIPE_BLOCKS), legacy.min(with_ripe)),
                    (Some(16), legacy.min(without_ripe.max(16))),
                ] {
                    let texture_limit = texture_spares(memory, limit, ripe_ahead);
                    assert_eq!(texture_limit, expected, "{gib} GiB at {percent}%, ripe={ripe_ahead:?}");
                    if let Some(ripe) = ripe_ahead {
                        assert_eq!(ripe.min(texture_limit), ripe.min(limit));
                    }
                }
                // room() selects SPARE under host pressure even when the card has room.
                assert_eq!(texture_spares(memory, SPARE, Some(DEFAULT_RIPE_BLOCKS)), SPARE);
            }
        }
        assert_eq!(texture_spares(None, SPARE, Some(DEFAULT_RIPE_BLOCKS)), SPARE);
        assert_eq!(
            texture_spares(Some([8 << 30, 1 << 30, 0, 0]), SPARE_KEPT, Some(SPARE_KEPT + 1)),
            SPARE_KEPT
        );
    }

    #[test]
    fn texture_scaling_does_not_trim_more_staging_or_buffer_blocks() {
        let memory = Some([8 << 30, 1 << 30, 0, 0]);
        let limit = spares(memory, true);
        let scaled = texture_spares(memory, limit, Some(0)); // Lowest cap with room.
        for (most, expected) in [(SPARE_KEPT, scaled), (STAGING_KEPT, STAGING_KEPT), (BUFFERS_KEPT, BUFFERS_KEPT)] {
            let mut pool = Pool::new(most);
            for i in 0..SPARE_KEPT {
                pool.add(i, BLOCK, 0);
            }
            pool.reclaim(0, limit, true);
            assert_eq!(pool.blocks(), most);
            // The per-allocation rested() path passes the shared limit to reclaim.
            pool.reclaim(0, scaled, false);
            assert_eq!(pool.blocks(), expected);
        }
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn staging_reuses_a_smaller_block_after_out_of_memory() {
        use windows::Win32::Foundation::E_OUTOFMEMORY;

        let mib = 1 << 20;
        let mut attempts = Vec::new();
        let mut pool = Pool::new(0);
        let mut growth = StagingGrowth { preferred: BLOCK, retry_full_at: 0 };
        let (first, size, _) = pool.take_sized(8 * mib, 512, 0, Ripe::ALL, || {
            growth.make_from(8 * mib, 0, BLOCK, |size| {
                attempts.push(size);
                if size > 16 * mib { Err(E_OUTOFMEMORY.into()) } else { Ok(size) }
            }).ok()
        }).unwrap();
        assert_eq!(attempts, [64 * mib, 32 * mib, 16 * mib]);
        assert_eq!(size, 16 * mib);
        let (second, _, _) = pool.take_sized(8 * mib, 512, 0, Ripe::ALL, || panic!("reuse the smaller block")).unwrap();
        assert_eq!(first.block, second.block);
        assert_eq!(second.start, 8 * mib);
        assert_eq!(pool.census().full, [0, 0, 0, 1]);
        assert_eq!(pool.fullness(), [0, 0, 0, 1]);
        assert_eq!(pool.free_bytes, 0);
        pool.give(first, 0, REST);
        pool.give(second, 0, REST);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 0);
        assert_eq!(pool.free_bytes, 0);
        assert_eq!(growth.make_from(8 * mib, 100, BLOCK, Ok).unwrap().1, 16 * mib);
        assert_eq!(growth.make_from(8 * mib, 500, BLOCK, Ok).unwrap().1, BLOCK);
    }

    #[test]
    fn staging_only_retries_out_of_memory_and_keeps_room_for_the_request() {
        use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY};

        let mib = 1 << 20;
        let mut attempts = Vec::new();
        let mut growth = StagingGrowth { preferred: BLOCK, retry_full_at: 0 };
        let (size, error) = growth.make_from::<()>(17 * mib, 0, BLOCK, |size| {
            attempts.push(size);
            Err(E_OUTOFMEMORY.into())
        }).unwrap_err();
        assert_eq!((size, error.code()), (17 * mib, E_OUTOFMEMORY));
        assert_eq!(attempts, [64 * mib, 32 * mib, 17 * mib]);

        attempts.clear();
        let (size, error) = growth.make_from::<()>(mib, 0, BLOCK, |size| {
            attempts.push(size);
            Err(E_INVALIDARG.into())
        }).unwrap_err();
        assert_eq!((size, error.code()), (64 * mib, E_INVALIDARG));
        assert_eq!(attempts, [64 * mib]);
    }

    #[test]
    fn host_spare_budget_is_independent_of_vram_and_recovers() {
        assert_eq!(host_spares(SPARE_KEPT, false, false, false), (STAGING_KEPT, BUFFERS_KEPT));
        assert_eq!(host_spares(SPARE_KEPT, false, true, false), (1, 1));
        assert_eq!(host_spares(SPARE_KEPT, true, false, false), (1, 1));
        assert_eq!(host_spares(SPARE_KEPT, false, false, true), (0, 0));
        assert_eq!(host_spares(SPARE, false, false, false), (SPARE, BUFFERS_KEPT));
    }

    #[test]
    fn host_budget_survives_four_hundred_allocation_cycles() {
        // Independent fixture budgets: no modifications to production globals.
        static BUDGET: AtomicUsize = AtomicUsize::new(0);
        BUDGET.store(0, Ordering::Relaxed);
        let mut pool = Pool::with_budget(STAGING_KEPT, &BUDGET);
        // Hold half a block across all cycles. A resting piece cannot be
        // reclaimed or reused until REST has elapsed.
        let (live, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1u32)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0, REST);
        pool.rested(REST - 1);
        assert_eq!(pool.resting.len(), 1);
        assert_eq!(pool.blocks(), 1);
        for i in 0..400u64 {
            let tick = REST + i * (REST + 1);
            // Fill the free half of the live block, then force one new
            // block. Returning both must leave no entirely idle blocks.
            let (half, _, _) = pool.take(BLOCK / 2, 1, tick, || Some(3)).unwrap();
            assert_eq!(half.block, live.block);
            let (piece, _, _) = pool.take(BLOCK / 2, 1, tick, || Some(4)).unwrap();
            assert_ne!(piece.block, live.block);
            pool.give(half, tick, REST);
            pool.give(piece, tick, REST);
            pool.rested(tick + REST);
            assert_eq!(pool.census().empty, 0);
            assert_eq!(pool.blocks(), 1);
            assert!(pool.blocks[live.block].is_some());
            assert!(pool.blocks[piece.block].is_none());
        }
        // Recovery restores a bounded spare budget on the allocation path.
        BUDGET.store(2, Ordering::Relaxed);
        for i in 0..4 {
            pool.add(i, BLOCK, 0);
        }
        pool.reclaim(1_000_000, BUDGET.load(Ordering::Relaxed), true);
        assert_eq!(pool.census().empty, 2);
        assert_eq!(pool.blocks(), 3);
        BUDGET.store(0, Ordering::Relaxed);
        pool.rested(1_000_001);
        assert_eq!(pool.blocks(), 1);
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let mut pool = Pool::new(STAGING_KEPT);
        let (held, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(BLOCK / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0, REST);
        for i in 0..12 {
            pool.add(i, BLOCK, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let mut taken: Vec<Piece> = Vec::new();
        for i in 0..500u64 {
            let (p, _, again) = pool.take(65536 * (1 + i % 7), 65536, 0, make).unwrap();
            assert!(!again);
            assert!(taken.iter().all(|q| q.block != p.block || p.start + p.len <= q.start || q.start + q.len <= p.start));
            taken.push(p);
        }
        let blocks = pool.blocks();
        assert!(blocks >= 2);
        // Given back at 10: not used again before 10 + REST.
        let first = taken[0];
        pool.give(first, 10, REST);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20, REST);
        }
        pool.rested(20 + REST);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn speculative_staging_deferral_leaves_required_growth_available() {
        static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(STAGING_KEPT));
        let deferred = take_from_with_growth(&POOL, 512, 512, || Ripe::ALL, || BlockGrowth::Deferred);
        assert!(deferred.is_none());
        assert_eq!(lock(&POOL).retry_growth_at, 0);

        let (_, block, reused) = take_from(&POOL, 512, 512, || Ripe::ALL, || Some(7)).unwrap();
        assert_eq!(block, 7);
        assert!(!reused);
    }

    /// A block is made with the pool's lock let go (making one waits for
    /// residency, up to a second near the card's budget), it is marked with
    /// the submissions begun after its making, and a block made ahead is
    /// counted off again whether it was made or not.
    #[test]
    fn blocks_are_made_with_the_pool_let_go() {
        static POOL: Mutex<Pool<u64>> = Mutex::new(Pool::new(SPARE_KEPT));
        let made = std::cell::Cell::new(0u64);
        let make = || {
            assert!(POOL.try_lock().is_ok(), "a block was made with the pool's lock held");
            made.set(made.get() + 1);
            Some(made.get())
        };
        // Ten more submissions begun for every block made: a mark taken
        // before a making would be ten lower.
        let ripe = || Ripe { started: made.get() * 10, finished: 0, ahead: 2 };
        let (piece, memory, again) = take_from(&POOL, BLOCK / 2, 65536, ripe, make).unwrap();
        assert_eq!((piece.start, memory, again), (0, 1, false));
        assert_eq!(made.get(), 2, "one more made ahead");
        {
            let p = lock(&POOL);
            let marks: Vec<u64> = p.blocks.iter().flatten().map(|b| b.made).collect();
            assert_eq!(marks, [10, 20]);
            assert_eq!(p.making_ahead, 0);
            assert_eq!(p.free_bytes, BLOCK + BLOCK / 2);
        }
        // Block 2 is empty, so one more is made ahead; then that one fails.
        assert_eq!(take_from(&POOL, BLOCK / 2, 65536, ripe, make).unwrap().1, 1);
        assert_eq!(made.get(), 3);
        let refuse = || {
            assert!(POOL.try_lock().is_ok(), "a block was made with the pool's lock held");
            None
        };
        let full = || Ripe { started: 100, finished: 100, ahead: 4 };
        assert!(take_from(&POOL, BLOCK / 2, 65536, full, refuse).is_some(), "cut from a block there is");
        let p = lock(&POOL);
        assert_eq!(p.making_ahead, 0, "a block not made is counted off");
        assert!(!p.may_grow(now()), "and blocks are not asked for again at once");
        assert_eq!(p.free_bytes, p.census().free);
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(BLOCK / 2, 65536, 0, ripe, make).unwrap().1;
        // Nothing runs: at once, and two are made ahead, one a time.
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 2);
        assert_eq!(take(&mut pool, at(0, 0)), 1);
        assert_eq!(made.get(), 3);
        // 4 is made while submission 5 runs.
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(made.get(), 4);
        assert_eq!(take(&mut pool, at(5, 4)), 2);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        assert_eq!(take(&mut pool, at(6, 4)), 3);
        // None is ripe: the oldest; it is ripe once 5 has finished.
        assert_eq!(take(&mut pool, at(7, 4)), 4);
        assert_eq!(pool.free_bytes, pool.census().free);
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(BLOCK, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(BLOCK / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(BLOCK, 65536, 0, make).is_none());
    }

    /// Milliseconds calls took, summed up: mean, median, 99th percentile,
    /// longest.
    fn spread(mut ms: Vec<f64>) -> String {
        ms.sort_by(f64::total_cmp);
        let at = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
        format!(
            "{} calls: mean {:.3} ms, median {:.3}, 99th {:.3}, longest {:.3}",
            ms.len(),
            ms.iter().sum::<f64>() / ms.len() as f64,
            at(0.5),
            at(0.99),
            ms[ms.len() - 1]
        )
    }

    /// A texture of `side` x `side` RGBA8, one level: 4 x side^2 bytes.
    fn square(side: u64) -> D3D12_RESOURCE_DESC {
        D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: side,
            Height: side as u32,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        }
    }

    /// Bench (`--ignored --nocapture`, with `VICTORY_RIPE_BLOCKS=0`): a
    /// thread places textures of 256 KiB, which blocks with pieces have
    /// room for, while another places textures of 24 MiB, which need a new
    /// block every second one.
    #[test]
    #[ignore]
    fn bench_textures_placed_while_another_thread_makes_blocks() {
        let Some(host) = crate::host::host() else { return };
        let (small, big) = (square(256), square(2560));
        let stop = std::sync::atomic::AtomicBool::new(false);
        // SAFETY: valid descriptions, here and below.
        let mut keep: Vec<ID3D12Resource> = (0..4).filter_map(|_| unsafe { texture(&host.device, &small, D3D12_RESOURCE_STATE_COMMON).into_option() }).collect();
        let mut ms = Vec::new();
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut held = std::collections::VecDeque::new();
                while !stop.load(Ordering::Relaxed) {
                    held.extend(unsafe { texture(&host.device, &big, D3D12_RESOURCE_STATE_COMMON).into_option() });
                    if held.len() > 16 {
                        held.pop_front();
                    }
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            for _ in 0..1000 {
                let began = std::time::Instant::now();
                keep.extend(unsafe { texture(&host.device, &small, D3D12_RESOURCE_STATE_COMMON).into_option() });
                ms.push(began.elapsed().as_secs_f64() * 1e3);
            }
            stop.store(true, Ordering::Relaxed);
        });
        eprintln!(
            "textures of 256 KiB placed while another thread makes blocks: {}",
            spread(ms)
        );
    }



    /// Bench (`--ignored --nocapture`): a thread stages pieces of 64 KiB
    /// while another stages pieces of 8 MiB and keeps them, so that new
    /// staging blocks are made.
    #[test]
    #[ignore]
    fn bench_staging_while_another_thread_makes_blocks() {
        let Some(host) = crate::host::host() else { return };
        let stop = std::sync::atomic::AtomicBool::new(false);
        let mut ms = Vec::new();
        let mut keep = Vec::new();
        keep.extend(staging(host, 64 << 10, false));
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut held = std::collections::VecDeque::new();
                while !stop.load(Ordering::Relaxed) {
                    held.extend(staging(host, 8 << 20, false));
                    if held.len() > 64 {
                        held.pop_front();
                    }
                }
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            for _ in 0..1000 {
                let began = std::time::Instant::now();
                keep.extend(staging(host, 64 << 10, false));
                ms.push(began.elapsed().as_secs_f64() * 1e3);
            }
            stop.store(true, Ordering::Relaxed);
        });
        eprintln!(
            "staging of 64 KiB while another thread makes staging blocks: {}",
            spread(ms)
        );
    }

    /// Threads that place textures at once, some of them making new blocks
    /// (outside the pool's lock, [`take_from`]), get every texture,
    /// each in a piece of its own.
    #[test]
    fn threads_that_place_textures_at_once_make_blocks_and_keep_their_pieces_apart() {
        let Some(host) = crate::host::host() else { return };
        // 4 MiB each: 16 to a block, so 8 threads of 24 need new blocks
        // while others place theirs.
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 1024,
            Height: 1024,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        let made: Vec<ID3D12Resource> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        (0..24)
                            // SAFETY: a valid description.
                            .filter_map(|_| unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON).into_option() })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            threads.into_iter().flat_map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(made.len(), 8 * 24, "every texture was placed");
        // Each texture's piece is its own: no two of a block overlap.
        let pool = lock(&TEXTURES);
        let mut taken: Vec<(usize, u64, u64)> = Vec::new();
        for (i, block) in pool.blocks.iter().enumerate() {
            let Some(block) = block else { continue };
            let mut at = 0;
            for (&start, &len) in &block.free.0 {
                if start > at {
                    taken.push((i, at, start));
                }
                at = start + len;
            }
            if at < BLOCK {
                taken.push((i, at, BLOCK));
            }
        }
        let held: u64 = taken.iter().map(|&(_, a, b)| b - a).sum();
        drop(pool);
        assert!(held >= 8 * 24 * (4 << 20), "the pieces held cover every texture");
        drop(made);
        // SAFETY: plain query.
        assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
        assert_eq!(host.log_messages(), None, "the debug layer found an error");
    }

    /// Threads that stage at once, some making new staging blocks (outside
    /// the pool's lock), each get pieces of their own that begin as zeros.
    #[test]
    fn threads_that_stage_at_once_get_zeroed_pieces_of_their_own() {
        let Some(host) = crate::host::host() else { return };
        const BYTES: usize = 8 << 20;
        // Bytes looked at: upload memory is write-combined, and the CPU
        // reads it slowly. One in every 4 KiB, and the last.
        let looked = |data: *mut u8| (0..BYTES).step_by(4096).chain([BYTES - 1]).map(move |i| unsafe { *data.add(i) });
        std::thread::scope(|s| {
            for t in 0..8u8 {
                s.spawn(move || {
                    // 8 of 8 MiB a thread: 64 MiB each, so new blocks are made.
                    let pieces: Vec<_> = (0..8).filter_map(|_| staging(host, BYTES as u64, false)).collect();
                    assert_eq!(pieces.len(), 8);
                    for (_, _, _, data) in &pieces {
                        // SAFETY: the piece's mapping, ours alone.
                        unsafe {
                            assert!(looked(*data).all(|b| b == 0), "a piece is not zeros");
                            std::ptr::write_bytes(*data, t + 1, BYTES);
                        }
                    }
                    for (_, _, _, data) in &pieces {
                        assert!(looked(*data).all(|b| b == t + 1), "another thread wrote this piece");
                    }
                });
            }
        });
    }

    /// A pooled texture's piece comes back when its last reference goes, not
    /// before; its staging piece begins as zeros.
    #[test]
    fn a_texture_gives_its_piece_back_when_it_goes() {
        let Some(host) = crate::host::host() else { return };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Width: 256,
            Height: 256,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            ..Default::default()
        };
        // SAFETY: a valid description.
        let Some(t) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON).into_option() }) else { return };
        assert_eq!(crate::host::references(&t), 1, "what the texture holds is no reference to it");
        let resting = || lock(&TEXTURES).resting.len();
        let before = resting();
        let other = t.clone();
        drop(t);
        assert_eq!(resting(), before);
        drop(other);
        assert_eq!(resting(), before + 1);
        // SAFETY: the piece's mapping, 4096 bytes of it ours.
        unsafe {
            let (piece, _, at, data) = staging(host, 4096, false).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).rested(u64::MAX);
            let (_piece, _, _, data) = staging(host, 4096, false).unwrap();
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }
}
