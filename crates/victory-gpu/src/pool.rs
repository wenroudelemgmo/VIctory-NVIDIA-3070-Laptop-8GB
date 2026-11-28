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
//! A piece given back is used again only two seconds later (nothing the card
//! was told before that is still running: Windows resets a card that takes
//! that long over one submission), and by then no list names it (the owners' rule, as for allocations of their own): a
//! texture's piece comes back when the last reference to the host texture
//! goes (an object of ours the texture holds says so), a staging buffer's
//! when the last list that recorded its copy is reset.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// Default bytes of a block on large-VRAM GPUs; unit tests also use this size.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) const BLOCK: u64 = 64 << 20;

/// Bytes of a texture/staging pool block (`VICTORY_POOL_BLOCK_MB=4..64`).
/// On <= 9 GiB GPUs (e.g. 8 GB RTX 3070), defaults to 16 MiB so free holes
/// trapped inside live blocks stay ~4x smaller than with 64 MiB blocks.
pub(crate) fn block_bytes() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        if let Some(mb) = std::env::var("VICTORY_POOL_BLOCK_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            let clamped = mb.clamp(4, 64);
            tracing::info!(block_mb = clamped, "texture pool block size (VICTORY_POOL_BLOCK_MB)");
            return clamped << 20;
        }
        const SMALL_BUDGET: u64 = 9 << 30;
        let small = crate::host::host()
            .and_then(|h| h.video_memory())
            .is_some_and(|[budget, ..]| budget >= (1 << 30) && budget <= SMALL_BUDGET);
        if small {
            tracing::info!(block_mb = 16, "texture pool block size auto-tuned for <=9 GiB GPU (VICTORY_POOL_BLOCK_MB)");
            16 << 20
        } else {
            BLOCK
        }
    })
}
/// Blocks with nothing in them that are kept.
const SPARE: usize = 2;
/// The same while the card has room ([`room`]): 4 GiB of them.
const SPARE_KEPT: usize = 64;
/// The same of blocks of staging buffers, which are the PC's memory: run
/// crash-1 held 5.2 GB of them.
const STAGING_KEPT: usize = 8;
/// How many are kept now.
static SPARES: AtomicUsize = AtomicUsize::new(SPARE);
static STAGING_SPARES: AtomicUsize = AtomicUsize::new(SPARE);

/// Sets how many empty blocks stay, by the card's memory (budget and use):
/// [`SPARE_KEPT`] below 85 % ([`crate::host::keep_freed`]), else [`SPARE`].
/// Asked once a second.
pub(crate) fn room(memory: Option<[u64; 4]>) {
    let pressure = crate::residency::pressured();
    let limit = spares(memory, crate::host::keep_freed() && !pressure);
    let staging_limit = if crate::residency::critical_commit() {
        0
    } else if pressure {
        1
    } else {
        limit
    };
    SPARES.store(limit, Ordering::Relaxed);
    STAGING_SPARES.store(staging_limit, Ordering::Relaxed);
    let tick = now();
    // A full pool can become idle while another subsystem needs the VRAM.
    // A busy allocator observes the new limit on its next allocation or tick.
    if let Ok(mut pool) = TEXTURES.try_lock() {
        pool.reclaim(tick, limit, true);
    }
    if let Ok(mut pool) = STAGING.try_lock() {
        pool.reclaim(tick, staging_limit, true);
    }
    // VICTORY_POOL_STATS=1 logs the texture and staging census every five
    // seconds, whichever pool is free to inspect on the submit thread.
    static STATS: OnceLock<bool> = OnceLock::new();
    static ASKED: AtomicU64 = AtomicU64::new(0);
    if *STATS.get_or_init(|| crate::switch::on("VICTORY_POOL_STATS"))
        && ASKED.fetch_add(1, Ordering::Relaxed).is_multiple_of(5)
    {
        if let Ok(pool) = TEXTURES.try_lock() {
            let census = pool.census();
            drop(pool);
            census.log("texture", limit);
        }
        if let Ok(pool) = STAGING.try_lock() {
            let census = pool.census();
            drop(pool);
            census.log("staging", staging_limit);
        }
        let [evicted, evicted_bytes, remade, remade_bytes] = crate::resource::eviction_counts();
        tracing::info!(
            evicted, evicted_mib = evicted_bytes >> 20, remade, remade_mib = remade_bytes >> 20,
            "idle texture copies released and made again since start"
        );
    }
}

fn spares(memory: Option<[u64; 4]>, keep: bool) -> usize {
    /// On <= 9 GiB GPUs (e.g. 8 GB RTX 3070), hoarding 64 empty 64 MiB blocks (4 GiB)
    /// starves new textures and triggers WDDM PCIe thrashing; keep at most 4 (256 MiB)
    /// below 78% of budget and drop to SPARE (2) above 78%.
    const SMALL_BUDGET: u64 = 9 << 30;
    const SPARE_SMALL: usize = 4;
    match memory {
        Some([budget, used, ..]) if keep && budget >= (1 << 30) && budget <= SMALL_BUDGET => {
            if u128::from(used) * 100 < u128::from(budget) * 78 { SPARE_SMALL } else { SPARE }
        }
        Some([budget, used, ..]) if keep && u128::from(used) * 100 < u128::from(budget) * 85 => SPARE_KEPT,
        _ => SPARE,
    }
}

/// Milliseconds until a piece given back is used again. (It was three
/// frames, a tenth of a second while the title shows a loading screen at 30
/// a second, with up to 18 submissions in the air.)
const REST: u64 = 2500;

fn now() -> u64 {
    crate::host::now_ms()
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TEXTURE_POOL").is_none_or(|v| v != "0"))
}

/// `VICTORY_POOL_GATE=1`: the NVIDIA launcher enables budget admission
/// at heap growth. Existing ranges are still looked at first.
pub(crate) fn gate() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_POOL_GATE"))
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
    *AHEAD.get_or_init(|| std::env::var("VICTORY_RIPE_BLOCKS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(12))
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

/// The free ranges of a block: start and length, never two that touch, and
/// their total in bytes.
struct Ranges {
    spans: BTreeMap<u64, u64>,
    bytes: u64,
}

impl Ranges {
    fn new(size: u64) -> Ranges {
        Ranges { spans: BTreeMap::from([(0, size)]), bytes: size }
    }

    /// The lowest place for `len` bytes at a multiple of `align`.
    fn take(&mut self, len: u64, align: u64) -> Option<u64> {
        let (start, size, at) = self.spans.iter().find_map(|(&start, &size)| {
            let at = start.next_multiple_of(align);
            (at + len <= start + size).then_some((start, size, at))
        })?;
        self.cut(start, size, at, len);
        Some(at)
    }

    /// The start of the fitting range with the least bytes left over, and
    /// those bytes. An alignment prefix remains free too.
    fn best(&self, len: u64, align: u64) -> Option<(u64, u64)> {
        self.spans
            .iter()
            .filter_map(|(&start, &size)| {
                let at = start.next_multiple_of(align);
                (at + len <= start + size).then(|| (start, size - len))
            })
            .min_by_key(|&(_, left)| left)
    }

    fn take_in(&mut self, start: u64, len: u64, align: u64) -> Option<u64> {
        let size = *self.spans.get(&start)?;
        let at = start.next_multiple_of(align);
        if at + len > start + size {
            return None;
        }
        self.cut(start, size, at, len);
        Some(at)
    }

    fn cut(&mut self, start: u64, size: u64, at: u64, len: u64) {
        self.bytes -= len;
        self.spans.remove(&start);
        if at > start {
            self.spans.insert(start, at - start);
        }
        if at + len < start + size {
            self.spans.insert(at + len, start + size - at - len);
        }
    }

    fn give(&mut self, mut start: u64, mut len: u64) {
        self.bytes += len;
        if let Some((&before, &size)) = self.spans.range(..start).next_back()
            && before + size == start
        {
            self.spans.remove(&before);
            (start, len) = (before, len + size);
        }
        if let Some(size) = self.spans.remove(&(start + len)) {
            len += size;
        }
        self.spans.insert(start, len);
    }

    fn whole(&self, size: u64) -> bool {
        self.spans.get(&0) == Some(&size)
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
    /// The end of the highest piece ever taken: above it the memory is as
    /// it was made (zeros).
    used_to: u64,
    /// The newest submission begun when it was made ([`Ripe`]).
    made: u64,
    /// When that was (ms).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    since: u64,
}

struct Pool<'a, B> {
    limit: &'a AtomicUsize,
    /// `None`: a block let go, its place to be used again.
    blocks: Vec<Option<Block<B>>>,
    /// Pieces given back, and when each may be used again.
    resting: VecDeque<(u64, Piece)>,
    /// The empty blocks it was last told to keep, and the most it keeps.
    spare: usize,
    most: usize,
    retry_growth_at: u64,
}

impl<'a, B: Clone> Pool<'a, B> {
    const fn new(most: usize, limit: &'a AtomicUsize) -> Self {
        Pool { limit, blocks: Vec::new(), resting: VecDeque::new(), spare: 0, most, retry_growth_at: 0 }
    }

    /// A piece of `len` bytes and the memory it lies in, and whether that
    /// part was ever used before; `make` makes a block when none has room.
    fn take(&mut self, len: u64, align: u64, now: u64, make: impl FnMut() -> Option<B>) -> Option<(Piece, B, bool)> {
        self.take_ripe(len, align, now, Ripe::ALL, make)
    }

    /// The same from a block that is ripe, if one has room; `make` makes one
    /// ahead too, when few are empty.
    fn take_ripe(
        &mut self,
        len: u64,
        align: u64,
        now: u64,
        ripe: Ripe,
        mut make: impl FnMut() -> Option<B>,
    ) -> Option<(Piece, B, bool)> {
        // With blocks made ahead, what would be an allocation of its own (and
        // new when the card first reads it) lies in one of those too.
        let block = block_bytes();
        if len == 0 || len > if ripe.ahead > 0 { block } else { block / 2 } {
            return None;
        }
        let limit = self.limit.load(Ordering::Relaxed);
        let became_empty = self.release_ready(now);
        if limit != 0 {
            self.trim(limit, became_empty);
        }
        let mut found = self.fit_ripe(len, align, ripe, best_fit());
        if found.is_none() && ripe.ahead > 0 {
            // The one that has been there the longest.
            let mut unripe: Vec<(u64, usize)> =
                self.blocks.iter().enumerate().filter_map(|(i, b)| Some((b.as_ref()?.made, i))).collect();
            unripe.sort_unstable();
            found = unripe.into_iter().find_map(|(_, i)| Some((i, self.blocks[i].as_mut()?.free.take(len, align)?)));
        }
        // Even with a zero idle budget, a newly returned block can serve
        // this request. Release the empty ones once its range is reserved.
        if limit == 0 {
            self.trim(0, became_empty);
        }
        // A failed block must not trigger another driver call for each
        // small texture. Existing free ranges remain usable during backoff.
        let (i, start) = match found {
            Some(found) => found,
            None => {
                let memory = self.grow(now, &mut make)?;
                let i = self.add(memory, ripe.started);
                (i, self.blocks[i].as_mut()?.free.take(len, align)?)
            }
        };
        if ripe.ahead > 0 {
            if !ripe.is(self.blocks[i].as_ref()?) {
                let n = UNRIPE.fetch_add(1, Ordering::Relaxed) + 1;
                if n.is_power_of_two() {
                    tracing::info!("textures cut from blocks made while lists ran that still run: {n}");
                }
            }
            let empty = self.blocks.iter().flatten().filter(|b| b.free.whole(block)).count();
            if empty < ripe.ahead
                && let Some(memory) = self.grow(now, &mut make)
            {
                self.add(memory, ripe.started);
            }
        }
        let block = self.blocks[i].as_mut()?;
        let again = start < block.used_to;
        block.used_to = block.used_to.max(start + len);
        Some((Piece { block: i, start, len }, block.memory.clone(), again))
    }

    fn fit_ripe(&mut self, len: u64, align: u64, ripe: Ripe, best_fit: bool) -> Option<(usize, u64)> {
        if !best_fit {
            return self.blocks.iter_mut().enumerate().find_map(|(i, b)| {
                let block = b.as_mut().filter(|b| ripe.is(b))?;
                Some((i, block.free.take(len, align)?))
            });
        }
        // Among the fence-eligible blocks, pack the fullest that fits.
        // Only compare ranges within blocks that can improve that choice.
        let mut best: Option<((u64, u64), usize, u64)> = None;
        for (i, block) in self.blocks.iter().enumerate() {
            let Some(block) = block.as_ref().filter(|b| ripe.is(b)) else { continue };
            let free = block.free.bytes;
            if best.is_some_and(|((best_free, _), ..)| free > best_free) {
                continue;
            }
            if let Some((start, left)) = block.free.best(len, align) {
                let score = (free, left);
                if best.is_none_or(|(old, ..)| score < old) {
                    best = Some((score, i, start));
                }
            }
        }
        let (_, i, start) = best?;
        Some((i, self.blocks[i].as_mut()?.free.take_in(start, len, align)?))
    }

    fn grow(&mut self, now: u64, make: &mut impl FnMut() -> Option<B>) -> Option<B> {
        if now < self.retry_growth_at {
            return None;
        }
        let block = make();
        if block.is_none() {
            self.retry_growth_at = now.saturating_add(500);
        }
        block
    }

    fn add(&mut self, memory: B, made: u64) -> usize {
        let i = match self.blocks.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.blocks.push(None);
                self.blocks.len() - 1
            }
        };
        self.blocks[i] = Some(Block { memory, free: Ranges::new(block_bytes()), used_to: 0, made, since: crate::host::now_ms() });
        i
    }

    fn give(&mut self, piece: Piece, now: u64) {
        self.resting.push_back((now + REST, piece));
    }

    fn reclaim(&mut self, now: u64, limit: usize, sweep: bool) {
        let became_empty = self.release_ready(now);
        self.trim(limit, sweep || became_empty);
    }

    fn release_ready(&mut self, now: u64) -> bool {
        let mut any = false;
        let block_sz = block_bytes();
        while let Some(&(ready, piece)) = self.resting.front()
            && ready <= now
        {
            self.resting.pop_front();
            if let Some(block) = self.blocks[piece.block].as_mut() {
                block.free.give(piece.start, piece.len);
                any |= block.free.whole(block_sz);
            }
        }
        any
    }

    fn trim(&mut self, limit: usize, sweep: bool) {
        let most = limit.min(self.most);
        let previous = std::mem::replace(&mut self.spare, most);
        if sweep || most < previous {
            let block_sz = block_bytes();
            let mut spare = 0;
            for block in &mut self.blocks {
                if block.as_ref().is_some_and(|b| b.free.whole(block_sz)) {
                    spare += 1;
                    if spare > most {
                        *block = None;
                    }
                }
            }
        }
    }

    fn blocks(&self) -> usize {
        self.blocks.iter().flatten().count()
    }

    fn block_held(&self) -> Vec<u64> {
        let bytes = block_bytes();
        let mut held: Vec<_> = self.blocks.iter().map(|b| b.as_ref().map_or(0, |b| bytes - b.free.bytes)).collect();
        for &(_, piece) in &self.resting {
            held[piece.block] -= piece.len;
        }
        held
    }

    fn census(&self) -> Census {
        let bytes = block_bytes();
        let mut census = Census::default();
        for block in self.blocks.iter().flatten() {
            census.blocks += 1;
            census.empty += usize::from(block.free.whole(bytes));
            census.free += block.free.bytes;
            census.ranges += block.free.spans.len();
            for &len in block.free.spans.values() {
                census.largest_range = census.largest_range.max(len);
                if len >= 1 << 20 {
                    census.in_large_ranges += len;
                }
            }
        }
        census.resting = self.resting.iter().map(|(_, piece)| piece.len).sum();
        census
    }
}

/// `VICTORY_POOL_FIT=best`: pack the fullest ripe block that fits, then
/// choose its tightest range. This helps other blocks empty and return to
/// the system. With the switch unset or `first`, use the first fitting range.
fn best_fit() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_POOL_FIT").is_ok_and(|v| v.trim() == "best"))
}

#[derive(Default)]
struct Census {
    blocks: usize,
    empty: usize,
    free: u64,
    ranges: usize,
    largest_range: u64,
    in_large_ranges: u64,
    resting: u64,
}

impl Census {
    fn log(self, pool: &str, spare_limit: usize) {
        let Self { blocks, empty, free, ranges, largest_range, in_large_ranges, resting } = self;
        let bytes = block_bytes();
        tracing::info!(
            pool, blocks, empty, spare_limit, block_mib = bytes >> 20, ranges,
            held_mib = (blocks as u64 * bytes - free - resting) >> 20,
            trapped_free_mib = (free - empty as u64 * bytes) >> 20,
            free_mib = free >> 20, largest_range_kib = largest_range >> 10,
            free_in_large_ranges_mib = in_large_ranges >> 20, resting_mib = resting >> 20,
            "pool census"
        );
    }
}

/// A mapped upload buffer's memory.
#[derive(Clone)]
struct Upload(ID3D12Resource, *mut u8);
// SAFETY: the mapping is written by the owners of its pieces, each its own.
unsafe impl Send for Upload {}

static TEXTURES: Mutex<Pool<'static, ID3D12Heap>> = Mutex::new(Pool::new(SPARE_KEPT, &SPARES));
static STAGING: Mutex<Pool<'static, Upload>> = Mutex::new(Pool::new(STAGING_KEPT, &STAGING_SPARES));

fn lock<T>(m: &'static Mutex<T>) -> std::sync::MutexGuard<'static, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bytes of the pieces textures hold now.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes of the texture blocks no texture holds: the card's memory in use
/// by us that new textures take first.
pub(crate) fn texture_room() -> u64 {
    (lock(&TEXTURES).blocks() as u64 * block_bytes()).saturating_sub(HELD.load(Ordering::Relaxed))
}

/// Live bytes in each texture block. Resting pieces do not keep the block
/// occupied once they are reusable. The pool lock is released before
/// ordering evictions through the title's texture table.
pub(crate) fn block_held() -> Option<Vec<u64>> {
    TEXTURES.try_lock().ok().map(|pool| pool.block_held())
}

/// For the memory line: blocks of textures and of staging buffers, in MiB.
#[cfg(feature = "diagnostics")]
pub(crate) fn memory() -> [u64; 2] {
    let mb = block_bytes() >> 20;
    [lock(&TEXTURES).blocks() as u64 * mb, lock(&STAGING).blocks() as u64 * mb]
}

/// Part of a block of mapped upload memory, back in the pool when dropped.
pub(crate) struct StagingPiece(Piece);

impl Drop for StagingPiece {
    fn drop(&mut self) {
        lock(&STAGING).give(self.0, now());
    }
}

/// Whether a staging piece the detiling is known to write whole may be
/// handed out as it is, its zeros left to the detiling or to a fill where
/// a copy from it is recorded (`VICTORY_STAGING_NO_ZERO=1`, off by
/// default; see `crate::texture::Staging::zero_if_unwritten`). Without it
/// every piece cut from a part of a block used before is zero-filled when
/// it is handed out, and the detiling then writes the same bytes again:
/// upload memory written twice per texture byte (46-75 MB a frame with the
/// title's ray tracing while the world streams in), on the thread that
/// makes the staging buffer and under the texture module's staging lock.
/// It saves thread time of the texture pass and bytes written, not frame
/// time: most passes stop at their time cap, so judge it by microseconds
/// per upload, not by the totals.
pub(crate) fn no_zero() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STAGING_NO_ZERO").is_some_and(|v| v == "1"))
}

/// `bytes` of upload memory: the buffer it lies in, where in that buffer,
/// its mapping, and whether the piece was used before. All zeros, unless
/// `leave` and it was used before ([`no_zero`]): then it holds what it held,
/// and the caller sees to every byte a copy reads from it. `None`: not
/// pooled.
pub(crate) fn staging(
    host: &crate::host::Host,
    bytes: u64,
    leave: bool,
) -> Option<(StagingPiece, ID3D12Resource, u64, *mut u8, bool)> {
    if !on() {
        return None;
    }
    // Copies from a buffer begin at multiples of 512.
    let bytes = bytes.next_multiple_of(512);
    let (piece, memory, again) = lock(&STAGING).take(bytes, 512, now(), || {
        // Only gate speculative bindless prefetch on staging-pool growth
        // headroom; table-bound textures and decoration bakes are sampled
        // immediately and would otherwise read uninitialized/reused VRAM.
        let speculative = crate::texture::PICKING.get().is_some() && !crate::texture::BAKING.get();
        if speculative && !crate::residency::allow_staging_growth(false) {
            return None;
        }
        let (buffer, data) = host.upload_buffer(block_bytes())?;
        crate::host::name(&buffer, || "staging of textures (a block)".into());
        Some(Upload(buffer, data))
    })?;
    let owned = StagingPiece(piece);
    // SAFETY: the piece lies in the block's mapping.
    let data = unsafe { memory.1.add(piece.start as usize) };
    if again && !leave {
        // What is not detiled into it (an unmapped texture) uploads zeros,
        // as from a buffer of its own.
        // SAFETY: the piece is ours alone.
        unsafe { std::ptr::write_bytes(data, 0, bytes as usize) };
    }
    Some((owned, memory.0, piece.start, data, again))
}

/// An object the host texture holds and releases when it goes: its piece
/// is free then.
#[repr(C)]
struct Reclaim {
    methods: &'static [*const (); 3],
    references: AtomicU32,
    piece: Piece,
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
            HELD.fetch_sub(gone.piece.len, Ordering::Relaxed);
            lock(&TEXTURES).give(gone.piece, now());
        }
        left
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
/// small texture).
fn small_placement() -> bool {
    #[cfg(feature = "diagnostics")]
    if let Some(on) = crate::ab::pick("VICTORY_POOL_SMALL") {
        return on;
    }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_POOL_SMALL").is_none_or(|v| v != "0"))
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

/// Makes `texture` give `piece` back when the last reference to it goes.
fn give_back_with(texture: &ID3D12Resource, piece: Piece) {
    const KEY: GUID = GUID::from_u128(0x6f0e2f0c_5a59_4b1e_9a3f_7f4d2c9be713);
    let made = Box::into_raw(Box::new(Reclaim { methods: &RECLAIM.0, references: AtomicU32::new(1), piece }));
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

/// A texture of `desc` (no target, depth or unordered access) and its pool
/// block index. The reclaim object's live piece prevents that block's
/// index from being reused. `None`: not pooled, or the host refused.
///
/// # Safety
/// `desc` is a valid description.
pub(crate) unsafe fn texture(
    device: &ID3D12Device,
    desc: *const D3D12_RESOURCE_DESC,
    state: D3D12_RESOURCE_STATES,
    can_wait: bool,
) -> Result<Option<(ID3D12Resource, usize)>, crate::resource::NoTextureRoom> {
    if !on() {
        return Ok(None);
    }
    // Small textures lie at multiples of 4 KiB where the host allows it
    // (the top mip is 64 KiB at most) and [`small_placement`] says so: 64 KiB
    // each otherwise.
    // SAFETY: the caller's description.
    let mut d = unsafe { *desc };
    d.Alignment = if small_placement() { u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT) } else { 0 };
    // SAFETY: plain queries.
    let mut info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    if info.SizeInBytes == u64::MAX || info.Alignment != d.Alignment {
        d.Alignment = 0;
        info = unsafe { device.GetResourceAllocationInfo(0, &[d]) };
    }
    if info.SizeInBytes == u64::MAX {
        return Ok(None);
    }
    let mut blocked = false;
    let mut ripe = Ripe::now();
    if gate() {
        ripe.ahead = ripe.ahead.min(SPARES.load(Ordering::Relaxed));
    }
    let block = block_bytes();
    let pooled = info.SizeInBytes > 0 && info.SizeInBytes <= if ripe.ahead > 0 { block } else { block / 2 };
    let placed = lock(&TEXTURES).take_ripe(info.SizeInBytes, info.Alignment.max(1), now(), ripe, || {
        // DXGI counts the entire heap, including its unused pieces. This
        // closure runs under the texture pool lock only when growing it.
        if gate() && !crate::resource::texture_growth_room(block, can_wait) {
            blocked = true;
            return None;
        }
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: block,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_NON_RT_DS_TEXTURES | crate::host::not_resident(),
        };
        let mut heap: Option<ID3D12Heap> = None;
        // SAFETY: plain creation.
        if let Err(e) = unsafe { device.CreateHeap(&desc, &mut heap) } {
            crate::residency::allocation_error(&e);
            tracing::warn!(error = %e, "no block of texture memory");
        }
        if let Some(h) = &heap
            && let Err(e) = crate::host::resident(device, h).and_then(|()| crate::host::mapped(device))
        {
            tracing::warn!(error = %e, "a block of texture memory is not resident");
            return None;
        }
        heap
    });
    #[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
    let Some((piece, heap, again)) = placed else {
        // For speculative bindless textures (`can_wait`), refuse rather than
        // bypassing the pool budget gate. For required immediate draws and
        // decoration bakes (`!can_wait`), fall through to a small committed
        // allocation (still checked by `texture_growth_room(bytes, false)`)
        // instead of failing a 1 MiB face texture because a full 16/64 MiB
        // pool block could not grow.
        return if can_wait && (blocked || (gate() && pooled && !crate::resource::texture_growth_room(block, can_wait))) {
            Err(crate::resource::NoTextureRoom)
        } else {
            Ok(None)
        };
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: the piece is no one else's; the heap lives while a piece of
    // it is taken.
    let result = unsafe { device.CreatePlacedResource(&heap, piece.start, &d, state, None, &mut made) };
    Ok(match (result, made) {
        (Ok(()), Some(made)) => {
            HELD.fetch_add(piece.len, Ordering::Relaxed);
            give_back_with(&made, piece);
            made_now(&made);
            #[cfg(feature = "diagnostics")]
            {
                crate::book::made(&made, || "a texture in a block".into());
                where_the_card_reads(&heap, &made, piece);
                crate::book::block(&heap, &made, piece.start, block);
                crate::book::note(made.as_raw() as usize, || {
                    let block = lock(&TEXTURES).blocks.get(piece.block).and_then(Option::as_ref).map(|b| (b.made, b.since));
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
            Some((made, piece.block))
        }
        _ => {
            lock(&TEXTURES).give(piece, now());
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_budget_blocks_heap_growth_but_allows_existing_free_ranges() {
        let b = block_bytes();
        let mut pool = Pool::<u64>::new(4, &SPARES);
        let mut attempts = 0;
        let (first, _, _) = pool.take(b / 2, 65536, 0, || Some(1)).unwrap();
        let mut denied = || {
            attempts += 1;
            None
        };
        let (second, _, _) = pool.take(b / 2, 65536, 0, &mut denied).unwrap();
        assert_eq!(first.block, second.block);
        assert!(pool.take(b / 2, 65536, 0, &mut denied).is_none());
        assert_eq!(attempts, 1);
        assert_eq!(pool.blocks(), 1);
    }

    #[test]
    fn best_range_counts_all_leftover_bytes_and_preserves_alignment_prefixes() {
        let mut ranges = Ranges::new(1024);
        assert_eq!(ranges.take(1024, 1), Some(0));
        ranges.give(0, 100);
        ranges.give(257, 150);
        assert_eq!(ranges.bytes, 250);
        // The second range has less room after the aligned cut, but it
        // would leave more free bytes in two ranges.
        assert_eq!(ranges.best(64, 64), Some((0, 36)));
        assert_eq!(ranges.take_in(257, 64, 64), Some(320));
        assert_eq!(ranges.bytes, 186);
        assert_eq!(ranges.spans.get(&257), Some(&63));
        assert_eq!(ranges.spans.get(&384), Some(&23));
        assert_eq!(ranges.best(1000, 1), None);
        ranges.give(320, 64);
        ranges.give(100, 157);
        ranges.give(407, 617);
        assert!(ranges.whole(1024));
        assert_eq!(ranges.bytes, 1024);
    }

    #[test]
    fn best_fit_uses_the_fullest_eligible_block_and_its_tightest_range() {
        let b = block_bytes();
        let unit = b / 8;
        let mut pool = Pool::new(2, &SPARES);
        let empty = pool.add((), 0);
        let full = pool.add((), 5);
        let ranges = &mut pool.blocks[full].as_mut().unwrap().free;
        assert_eq!(ranges.take(7 * unit, 1), Some(0));
        ranges.give(0, 2 * unit);
        let limits = |finished| Ripe { started: 6, finished, ahead: 2 };
        assert_eq!(pool.fit_ripe(unit, 1, limits(4), true), Some((empty, 0)));
        assert_eq!(pool.fit_ripe(unit, 1, limits(5), true), Some((full, 7 * unit)));
    }

    #[test]
    fn census_separates_reusable_resting_and_live_ranges() {
        let b = block_bytes();
        let mut pool = Pool::new(2, &SPARES);
        let (kept, ..) = pool.take(b / 2, 512, 0, || Some(())).unwrap();
        let (given, ..) = pool.take(1 << 20, 512, 0, || Some(())).unwrap();
        let spare = pool.add((), 0);
        pool.give(given, 0);
        let census = pool.census();
        assert_eq!(census.blocks, 2);
        assert_eq!(census.empty, 1);
        assert_eq!(census.free, 2 * b - kept.len - given.len);
        assert_eq!(census.resting, given.len);
        assert_eq!(census.largest_range, b);
        assert_eq!(pool.block_held()[kept.block], kept.len);
        assert_eq!(pool.block_held()[spare], 0);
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

    #[test]
    fn empty_blocks_stay_while_the_card_has_room() {
        assert_eq!(spares(Some([100, 84, 0, 0]), true), SPARE_KEPT);
        assert_eq!(spares(Some([100, 85, 0, 0]), true), SPARE);
        assert_eq!(spares(Some([100, 10, 0, 0]), false), SPARE);
        assert_eq!(spares(None, true), SPARE);
        // 8 GB GPU (~7.2 GiB DXGI budget): cap spare pool blocks tightly.
        let b8 = 7_198u64 << 20;
        assert_eq!(spares(Some([b8, b8 * 70 / 100, 0, 0]), true), 4);
        assert_eq!(spares(Some([b8, b8 * 80 / 100, 0, 0]), true), SPARE);
    }

    #[test]
    fn a_failed_block_is_not_retried_for_each_small_upload() {
        let mut pool: Pool<u32> = Pool::new(2, &SPARES);
        let calls = std::cell::Cell::new(0);
        let refuse = || { calls.set(calls.get() + 1); None };
        for size in [704008, 179720, 179720, 24080, 48648, 524288, 89616, 351760] {
            assert!(pool.take(size, 512, 12, refuse).is_none());
        }
        assert_eq!(calls.get(), 1);
        assert!(pool.take(24080, 512, 1012, || Some(1)).is_some());
    }

    #[test]
    fn budget_tick_reclaims_idle_blocks_without_reusing_live_or_resting_pieces() {
        let b = block_bytes();
        let mut pool = Pool::new(STAGING_KEPT, &SPARES);
        let (held, _, _) = pool.take(b / 2, 1, 0, || Some(1)).unwrap();
        let (resting, _, _) = pool.take(b / 2, 1, 0, || Some(2)).unwrap();
        pool.give(resting, 0);
        for i in 0..12 {
            pool.add(i, 0);
        }
        pool.reclaim(0, SPARE_KEPT, true);
        assert_eq!(pool.blocks(), STAGING_KEPT + 1);
        pool.reclaim(REST - 1, SPARE, true);
        assert_eq!(pool.blocks(), SPARE + 1);
        assert_eq!(pool.resting.len(), 1);
        pool.reclaim(REST, 0, true);
        assert_eq!(pool.blocks(), 1);
        assert!(pool.resting.is_empty());
        pool.give(held, REST);
        pool.reclaim(2 * REST, 0, true);
        assert_eq!(pool.blocks(), 0);
    }

    #[test]
    fn pieces_never_overlap_and_rest_before_they_are_used_again() {
        let mut pool: Pool<u32> = Pool::new(SPARE, &SPARES);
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
        pool.give(first, 10);
        let (p, _, _) = pool.take(first.len, 65536, 10 + REST - 1, make).unwrap();
        assert_ne!((p.block, p.start), (first.block, first.start));
        let (q, _, again) = pool.take(first.len, 65536, 10 + REST, make).unwrap();
        assert_eq!((q.block, q.start, again), (first.block, first.start, true));
        // Everything back: the empty blocks past the spare ones go.
        for p in taken.drain(1..).chain([p, q]) {
            pool.give(p, 20);
        }
        pool.reclaim(20 + REST, SPARE, true);
        assert_eq!(pool.blocks(), blocks.min(SPARE));
        // Too big for a block, and a block that cannot be made.
        assert!(pool.take(BLOCK, 65536, 30, make).is_none());
        let mut none: Pool<u32> = Pool::new(SPARE, &SPARES);
        assert!(none.take(65536, 65536, 0, || None).is_none());
    }

    #[test]
    fn pieces_come_from_blocks_older_than_the_lists_that_run() {
        let b = block_bytes();
        let mut pool: Pool<u64> = Pool::new(SPARE_KEPT, &SPARES);
        let made = std::cell::Cell::new(0);
        let make = || {
            made.set(made.get() + 1);
            Some(made.get())
        };
        let at = |started, finished| Ripe { started, finished, ahead: 2 };
        let take = |pool: &mut Pool<u64>, ripe| pool.take_ripe(b / 2, 65536, 0, ripe, make).unwrap().1;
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
        assert_eq!(take(&mut pool, at(7, 5)), 4);
        // A whole block's worth too.
        assert_eq!(pool.take_ripe(b, 65536, 0, at(8, 7), make).unwrap().1, 5);
        // Off: the first with room, whatever its age, none ahead.
        let n = made.get();
        assert_eq!(pool.take(b / 2, 65536, 0, make).unwrap().1, 6);
        assert_eq!(made.get(), n);
        assert!(pool.take(b, 65536, 0, make).is_none());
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
        let Ok(Some((t, _))) = (unsafe { texture(&host.device, &desc, D3D12_RESOURCE_STATE_COMMON, false) }) else { return };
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
            let (piece, _, at, data, _) = staging(host, 4096, false).unwrap();
            assert!(at.is_multiple_of(512));
            std::ptr::write_bytes(data, 0xAB, 4096);
            drop(piece);
            lock(&STAGING).reclaim(u64::MAX, STAGING_KEPT, true);
            let (piece, _, _, data, again) = staging(host, 4096, false).unwrap();
            assert!(again);
            assert!((0..4096).all(|i| *data.add(i) == 0));
            // Left as it was (`VICTORY_STAGING_NO_ZERO`): what it held, and
            // said to have been used before.
            std::ptr::write_bytes(data, 0xCD, 4096);
            drop(piece);
            lock(&STAGING).reclaim(u64::MAX, STAGING_KEPT, true);
            let (_piece, _, _, data, again) = staging(host, 4096, true).unwrap();
            assert!(again);
            assert!((0..4096).all(|i| *data.add(i) == 0xCD));
            // SAFETY: plain query.
            assert!(host.device.GetDeviceRemovedReason().is_ok());
        }
    }

    #[test]
    fn staging_reuse_releases_idle_blocks_at_the_published_limit() {
        let limit = AtomicUsize::new(SPARE);
        let mut pool = Pool::new(STAGING_KEPT, &limit);
        let half = block_bytes() / 2;
        let pieces: Vec<_> = (0..8).map(|_| pool.take(half, 512, 0, || Some(())).unwrap().0).collect();
        // Keep the first half of the first block live.
        for &piece in &pieces[1..] {
            pool.give(piece, 0);
        }
        limit.store(0, Ordering::Relaxed);
        pool.reclaim(REST - 1, 0, true);
        assert_eq!(pool.blocks(), 4);
        let (piece, _, reused) = pool.take(half, 512, REST, || None).unwrap();
        assert_eq!(piece, pieces[1]);
        assert!(reused);
        assert_eq!(pool.blocks(), 1);
        assert_eq!(pool.census().empty, 0);
    }

    #[test]
    fn staging_at_zero_budget_reuses_one_empty_block_and_keeps_spares_after_recovery() {
        let limit = AtomicUsize::new(2);
        let mut pool = Pool::new(STAGING_KEPT, &limit);
        let half = block_bytes() / 2;
        let pieces: Vec<_> = (0..6).map(|_| pool.take(half, 512, 0, || Some(())).unwrap().0).collect();
        for piece in pieces {
            pool.give(piece, 0);
        }
        // A pressure tick publishes its cap without getting the pool lock.
        limit.store(0, Ordering::Relaxed);
        let (used, _, reused) = pool.take(half, 512, REST, || None).unwrap();
        assert!(reused);
        assert_eq!(pool.blocks(), 1);
        pool.give(used, REST);
        limit.store(2, Ordering::Relaxed);
        let pieces: Vec<_> = (0..6).map(|_| pool.take(half, 512, 2 * REST, || Some(())).unwrap().0).collect();
        for piece in pieces {
            pool.give(piece, 2 * REST);
        }
        assert!(pool.take(half, 512, 3 * REST, || None).is_some());
        assert_eq!(pool.blocks(), 2);
    }
}
