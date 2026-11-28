//! What goes up to copies in the card's memory goes up as it was when its
//! submission was prepared (`VICTORY_SEND_OWN`, on by default; `0`: as
//! before).
//!
//! The sends were copies out of the copies' CPU sides, which the card makes
//! when it comes to the submission. By then later submissions are prepared
//! (two frames of them with `VICTORY_RELAY`), and their refreshes have
//! written the same CPU sides: the earlier submission's shaders then read a
//! later one's bytes. For what the title's CPU writes that is as on the
//! console (it does not write what the card still reads). But the title's
//! own buffer copies are commands in its lists, and those are done by us
//! when a submission is prepared: "a value to a buffer, a draw that reads
//! it" in one submission and the same with another value in the next is
//! ordinary, and both draws read the second value.
//!
//! So each submission's bytes are taken out of the CPU sides into memory of
//! the submission's own when they are taken from the dirty lists, and the
//! card copies them from there. Runs of a few words, which a refresh that
//! sends only what changed makes many of, go as pairs of offset and value,
//! stored by one dispatch per copy; the others as a copy each.

use super::*;
use crate::shadow::Shadow;

pub(super) fn own() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_OWN").is_none_or(|v| v != "0"))
}

/// Runs up to this many bytes go as pairs.
const SHORT: usize = 256;

/// Whether a run of `len` bytes at offset `at` of a copy goes as pairs.
fn short(at: usize, len: usize) -> bool {
    len <= SHORT && at % 4 == 0 && len % 4 == 0
}

/// Whether a run of `len` bytes at offset `at` of a copy in the card's memory
/// is no copy command of its own, but pairs of one dispatch.
pub(crate) fn goes_as_words(at: usize, len: usize) -> bool {
    own() && short(at, len)
}

/// Whether the title's bytes that go in under flights' writes
/// (`Shadow::merge_under_writes`) go in by whole words
/// (`VICTORY_UNDER_WORDS=0`: by the bytes that changed, as before).
///
/// By bytes nearly every run (a float's three low bytes) was a copy command
/// of its own, and a submission with more than 4,096 of them stood until the
/// flights had landed: 4 to 14 ms of a steady frame (session play-1125-0203:
/// "more changed runs than a submission sends up"), for some 20 KB. Whole
/// words are pairs of one dispatch, and are not counted.
///
/// A word is taken to be the title's or the shaders', not shared: where the
/// title changed a byte of a word of which a flight's shader writes another
/// byte, that byte is as it was before the flight. The landing rests on the
/// same ([`crate::shadow::exact_back`]).
pub(crate) fn words_under() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| own() && std::env::var_os("VICTORY_UNDER_WORDS").is_none_or(|v| v != "0"))
}

const SCATTER: &str = r#"
#define RS "RootConstants(num32BitConstants=2, b0), SRV(t0), UAV(u0)"
cbuffer Part : register(b0) { uint at; uint count; };
ByteAddressBuffer pairs : register(t0);
RWByteAddressBuffer card : register(u0);
[RootSignature(RS)]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= count) return;
    uint2 p = pairs.Load2(at + id.x * 8u);
    card.Store(p.x, p.y);
}
"#;

struct Pass {
    root: ID3D12RootSignature,
    pso: ID3D12PipelineState,
}

fn pass(host: &Host) -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let code = compile(
            SCATTER,
            windows::core::s!("main"),
            windows::core::s!("cs_5_1"),
        )
        .ok()?;
        // SAFETY: the code lives through the calls; the root signature is
        // inside it.
        unsafe {
            let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).ok()?;
            let pso: ID3D12PipelineState = host
                .device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: code.as_ptr().cast(),
                        BytecodeLength: code.len(),
                    },
                    ..Default::default()
                })
                .ok()?;
            name(&pso, || "victory: changed words sent to the card".into());
            Some(Pass { root, pso })
        }
    })
    .as_ref()
}

/// Memory a submission's sends come from, mapped.
pub(super) struct Memory {
    buffer: ID3D12Resource,
    data: usize,
    size: u64,
    pooled: bool,
}

pub(super) enum Blocks {
    One(Memory),
    Many(Vec<Memory>),
}
impl Blocks {
    fn at(&self, index: usize) -> &Memory {
        match self {
            Self::One(m) => m,
            Self::Many(v) => &v[index],
        }
    }
    pub(super) fn retire(self) {
        match self {
            Self::One(m) => give_back(m),
            Self::Many(v) => {
                for m in v {
                    give_back(m)
                }
            }
        }
    }
}
// SAFETY: a D3D12 object (free-threaded) and its mapping, with one owner.
unsafe impl Send for Memory {}

/// What submissions that have run gave back.
static SPARE: Mutex<Vec<Memory>> = Mutex::new(Vec::new());

/// At most this much is kept (of the card's memory, with [`on_card`]).
fn kept() -> u64 {
    if on_card() { 256 << 20 } else { 768 << 20 }
}

/// Whether the memory lies in the card's memory, written by the CPU through
/// the bus (`VICTORY_SEND_BAR=1`): the copies on the card's drawing queue, which
/// nothing overlaps, then cross no bus. In a captured frame they took 5.4 ms of
/// the card's 30 (342 copies), and take 0.4 this way; but filling it takes the
/// submitting thread 8-9 ms a frame instead of 3 (73-93 MB, run card-3 against
/// card-1), so it is a loss while the card waits for that thread: off by
/// default.
fn on_card() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_SEND_BAR").is_some_and(|v| v == "1"))
}

fn memory(host: &Host, size: u64) -> Option<Memory> {
    {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        let fit = spare
            .iter()
            .enumerate()
            .filter(|(_, m)| m.size >= size)
            .min_by_key(|(_, m)| m.size)
            .map(|(i, _)| i);
        if let Some(i) = fit {
            return Some(spare.swap_remove(i));
        }
    }
    #[cfg(test)]
    if std::env::var_os("COPY_PROBE_REFUSE_FRESH_UPLOAD").is_some() {
        eprintln!("synthetic fresh snapshot allocation refusal: {size} bytes");
        return None;
    }
    // By doubles, so that the next of about this size finds it: what
    // submissions send differs from frame to frame.
    let size = allocation_size(size, kept());
    memory_new(host, size, true)
}

/// A one-off upload when the spare pool and the pooled fresh path cannot
/// supply memory: still private to the submission, so later prepares cannot
/// change what this one's GPU copies read (unlike the CPU staging side).
fn memory_unpooled(host: &Host, size: u64) -> Option<Memory> {
    memory_new(host, size.max(256).next_multiple_of(256), false)
}

// Leave headroom for reuse only if the rounded block itself can be retained.
fn allocation_size(request: u64, budget: u64) -> u64 {
    request
        .max(8 << 20)
        .checked_next_power_of_two()
        .filter(|&rounded| rounded <= budget)
        .unwrap_or(request)
}

fn memory_new(host: &Host, size: u64, pooled: bool) -> Option<Memory> {
    let mapped = if on_card() {
        host.mapped_card_buffer(size, false)
    } else {
        None
    };
    let (buffer, data) = match mapped {
        Some(made) => made,
        None => host.upload_buffer(size)?,
    };
    name(&buffer, || "bytes a submission sends up".into());
    Some(Memory {
        buffer,
        data: data as usize,
        size,
        pooled,
    })
}

/// The submission has run.
pub(super) fn give_back(memory: Memory) {
    let budget = kept();
    if !memory.pooled || memory.size > budget {
        return; // Never reusable: release the D3D12 resource without taking SPARE.
    }
    let evicted = {
        let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
        spare.push(memory);
        // Was within budget before the push. Removing the largest (at least
        // as large as the added block) is always sufficient. Order is not
        // needed: consumers already find the smallest fitting block.
        if spare.iter().map(|m| m.size).sum::<u64>() > budget {
            let i = spare
                .iter()
                .enumerate()
                .max_by_key(|(_, m)| m.size)
                .unwrap()
                .0;
            Some(spare.swap_remove(i))
        } else {
            None
        }
    };
    drop(evicted); // No allocator or driver destruction inside the pool lock.
}

/// Since the last frame-rate line: bytes copied, runs copied, words stored,
/// microseconds of taking them out of the CPU sides.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// One copy's sends: ranges copied (offset in the copy, in the memory,
/// bytes), and its pairs (where in the memory, how many).
struct Copy {
    block: usize,
    runs: Vec<(usize, u64, usize)>,
    pairs: (u64, u32),
}

/// Where a submission's bytes are taken to.
pub(super) struct Own {
    memory: Blocks,
    copies: Vec<Copy>,
}

/// Runs whose pairs are one piece of work.
const RUNS_AT_A_TIME: usize = 4096;

/// Takes what `dirty` sends up out of the CPU sides.
pub(super) fn take(
    host: &Host,
    dirty: &[(std::sync::Arc<Shadow>, crate::shadow::DirtyRanges)],
) -> Option<Own> {
    take_inner(
        host,
        dirty,
        true,
        |ranges| ranges.as_slice(),
        |copies, at| snapshot_memory(host, copies, at),
    )
}

/// Snapshots one-sided copies for a queued restore, with no compute
/// scatter into these non-UAV destinations.
pub(super) fn take_copies(
    host: &Host,
    dirty: &[(std::sync::Arc<Shadow>, Vec<(usize, usize)>)],
) -> Option<Own> {
    take_inner(host, dirty, false, Vec::as_slice, |copies, at| {
        snapshot_memory(host, copies, at)
    })
}

fn take_inner<R>(
    host: &Host,
    dirty: &[(std::sync::Arc<Shadow>, R)],
    pairs: bool,
    ranges_of: impl Fn(&R) -> &[(usize, usize)],
    allocate: impl FnOnce(&mut [Copy], u64) -> Option<Blocks>,
) -> Option<Own> {
    let began = std::time::Instant::now();
    if pairs {
        pass(host)?;
    }
    // Runs of whole words of the copy: only those are pairs. (A byte beside
    // them in a word may be the card's.)
    let short = |&(a, b): &(usize, usize)| pairs && short(a, b - a);
    let mut at = 0u64;
    let mut copies = Vec::with_capacity(dirty.len());
    let mut chunk_plans: Vec<(usize, usize, usize, u64)> = Vec::new();
    let mut total_move_bytes = 0u64;
    let mut total_moves = 0usize;
    let mut total_words = 0u64;
    for (dirty_idx, (shadow, ranges)) in dirty.iter().enumerate() {
        if shadow.dma_inplace() {
            copies.push(Copy {
                block: 0,
                runs: Vec::new(),
                pairs: (at, 0),
            });
            continue;
        }
        let ranges = ranges_of(ranges);
        let mut runs = Vec::new();
        let mut words = 0usize;
        let mut chunk_start = 0usize;
        let mut chunk_words = 0usize;
        let mut chunk_rel_words = 0usize;
        for (idx, &(a, b)) in ranges.iter().enumerate() {
            let len = b - a;
            if short(&(a, b)) {
                let w = len / 4;
                words += w;
                chunk_words += w;
            } else {
                runs.push((a, at, len));
                at += (len as u64).next_multiple_of(16);
                total_move_bytes += len as u64;
            }
            if idx + 1 - chunk_start == RUNS_AT_A_TIME || idx + 1 == ranges.len() {
                if chunk_words > 0 {
                    chunk_plans.push((
                        dirty_idx,
                        chunk_start,
                        idx + 1,
                        (chunk_rel_words * 8) as u64,
                    ));
                    chunk_rel_words += chunk_words;
                    chunk_words = 0;
                }
                chunk_start = idx + 1;
            }
        }
        total_moves += runs.len();
        total_words += words as u64;
        copies.push(Copy {
            block: 0,
            runs,
            pairs: (at, words as u32),
        });
        at += (words as u64 * 8).next_multiple_of(16);
    }
    if at == 0 {
        return None;
    }
    // Keep this submission's bytes private even if the staging pool is full.
    let memory = allocate(&mut copies, at)?;
    let mut moves: Vec<(usize, usize, usize)> = Vec::with_capacity(total_moves);
    for ((shadow, _), copy) in dirty.iter().zip(&copies) {
        if !copy.runs.is_empty() {
            let from = shadow.card_data() as usize;
            let memory = memory.at(copy.block);
            moves.extend(
                copy.runs
                    .iter()
                    .map(|&(a, to, n)| (from + a, memory.data + to as usize, n)),
            );
        }
    }
    let work: Vec<(usize, &[(usize, usize)], usize)> = chunk_plans
        .into_iter()
        .map(|(dirty_idx, start, end, rel_bytes)| {
            let (shadow, ranges) = &dirty[dirty_idx];
            let from = shadow.card_data() as usize;
            let copy = &copies[dirty_idx];
            let to = memory.at(copy.block).data + copy.pairs.0 as usize + rel_bytes as usize;
            (from, &ranges_of(ranges)[start..end], to)
        })
        .collect();
    if !work.is_empty() {
        let one = |i: usize| {
            let (from, ranges, to) = work[i];
            let mut to = to as *mut [u32; 2];
            for &(a, b) in ranges.iter().filter(|r| short(r)) {
                for offset in (a..b).step_by(4) {
                    // SAFETY: inside the copy's mapping (its CPU side, which
                    // the thread that asked, and waits, alone writes in these
                    // ranges) and inside the memory, which has room for every
                    // pair, a piece of work's behind the last one's.
                    unsafe {
                        let word = ((from + offset) as *const u32).read_unaligned();
                        to.write([offset as u32, word]);
                        to = to.add(1);
                    }
                }
            }
        };
        crate::land::each_under(work.len(), &one);
    }
    STATS[0].fetch_add(total_move_bytes, Ordering::Relaxed);
    STATS[1].fetch_add(total_moves as u64, Ordering::Relaxed);
    STATS[2].fetch_add(total_words, Ordering::Relaxed);
    if !moves.is_empty() {
        crate::shadow::copy_all(moves);
    }
    STATS[3].fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
    Some(Own { memory, copies })
}

fn snapshot_memory(host: &Host, copies: &mut [Copy], size: u64) -> Option<Blocks> {
    if size > kept() && crate::toggled!("VICTORY_STAGE_SEGMENTS") {
        segmented(host, copies, size).or_else(|| memory_unpooled(host, size).map(Blocks::One))
    } else {
        memory(host, size)
            .or_else(|| memory_unpooled(host, size))
            .map(Blocks::One)
    }
}

/// Rebase each complete group (bulk copies and scatter pairs) to one block.
fn assign(group: &mut Copy, old: u64, new: u64, block: usize) {
    for (_, off, _) in &mut group.runs {
        *off = (*off - old) + new;
    }
    group.pairs.0 = (group.pairs.0 - old) + new;
    group.block = block;
}
/// `VICTORY_STAGE_SEGMENTS=1` fits whole shadow groups into retired upload
/// mappings first. Only the remainder needs a new allocation. Off by default.
fn segmented(host: &Host, copies: &mut [Copy], total: u64) -> Option<Blocks> {
    let mut spare = SPARE.lock().unwrap_or_else(|e| e.into_inner());
    if spare.is_empty() {
        drop(spare);
        return memory_unpooled(host, total).map(Blocks::One);
    }
    let mut blocks: Vec<Memory> = Vec::new();
    let mut used: Vec<u64> = Vec::new();
    let mut layout = Vec::with_capacity(copies.len());
    let mut remainder = 0;
    let mut old = 0;
    for copy in copies.iter() {
        let end = copy.pairs.0 + (u64::from(copy.pairs.1) * 8).next_multiple_of(16);
        let size = end - old;
        let mut hit = used
            .iter()
            .enumerate()
            .filter_map(|(i, &filled)| {
                let free = blocks[i].size - filled;
                (free >= size && size != 0).then_some((free, i))
            })
            .min()
            .map(|(_, i)| i);
        if hit.is_none()
            && size != 0
            && let Some((i, _)) = spare
                .iter()
                .enumerate()
                .filter(|(_, m)| m.size >= size)
                .min_by_key(|(_, m)| m.size)
        {
            hit = Some(used.len());
            used.push(0);
            blocks.push(spare.swap_remove(i));
        }
        if let Some(i) = hit {
            layout.push((old, used[i], i + 1));
            used[i] += size;
        } else {
            layout.push((old, remainder, 0));
            remainder += size;
        }
        old = end;
    }
    drop(spare);
    debug_assert_eq!(old, total);
    // Oversized snapshots exceed the entire spare pool. Leave the original
    // offsets intact until the remainder has been allocated for the fallback.
    let Some(extra) = memory_unpooled(host, remainder) else {
        blocks.into_iter().for_each(give_back);
        return None;
    };
    for (copy, (old, new, index)) in copies.iter_mut().zip(layout) {
        assign(copy, old, new, index);
    }
    blocks.insert(0, extra);
    Some(Blocks::Many(blocks))
}

#[test]
fn segmented_rebase_preserves_runs_and_scatter_alignment() {
    let mut c = Copy {
        block: 0,
        runs: vec![(9, 128, 17), (100, 160, 256)],
        pairs: (416, 3),
    };
    assign(&mut c, 128, 16, 2);
    assert_eq!(c.runs, [(9, 16, 17), (100, 48, 256)]);
    assert_eq!(c.pairs, (304, 3));
    assert_eq!(c.block, 2);
}
impl Own {
    /// Records the sends into `list`; the copies that `looked` says are in
    /// `COPY_DEST`, the others in the common state. Those with a "before" are
    /// left readable by compute shaders.
    ///
    /// # Safety
    /// An open list of ours, whose compute state is set anew behind this.
    pub(super) unsafe fn record<R>(
        &self,
        host: &Host,
        list: &ID3D12GraphicsCommandList,
        dirty: &[(std::sync::Arc<Shadow>, R)],
        looked: impl Fn(&Shadow) -> bool,
    ) {
        let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
        let write = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;
        let dest = D3D12_RESOURCE_STATE_COPY_DEST;
        let (mut first, mut last) = (Vec::new(), Vec::new());
        for ((shadow, _), copy) in dirty.iter().zip(&self.copies) {
            for &(a, from, n) in &copy.runs {
                // SAFETY: the caller's; live buffers, ranges inside them.
                unsafe {
                    list.CopyBufferRegion(
                        &shadow.buffer,
                        a as u64,
                        &self.memory.at(copy.block).buffer,
                        from,
                        n as u64,
                    )
                };
            }
            let mut state = (looked(shadow) || !copy.runs.is_empty()).then_some(dest);
            if copy.pairs.1 > 0 {
                if let Some(was) = state {
                    first.push(transition(&shadow.buffer, was, write));
                }
                state = Some(write);
            }
            let hashed = shadow
                .card_sides()
                .is_some_and(|(_, before, _)| before.is_some());
            if let Some(was) = state
                && hashed
                && (!copy.runs.is_empty() || copy.pairs.1 > 0)
            {
                last.push(transition(&shadow.buffer, was, read));
            }
        }
        // SAFETY: the caller's; live objects.
        unsafe {
            if !first.is_empty() {
                list.ResourceBarrier(&first);
            }
            if self.copies.iter().any(|c| c.pairs.1 > 0)
                && let Some(pass) = pass(host)
            {
                list.SetComputeRootSignature(&pass.root);
                list.SetPipelineState(&pass.pso);
                let mut bound = None;
                for ((shadow, _), copy) in dirty
                    .iter()
                    .zip(&self.copies)
                    .filter(|(_, c)| c.pairs.1 > 0)
                {
                    if bound != Some(copy.block) {
                        list.SetComputeRootShaderResourceView(
                            1,
                            self.memory.at(copy.block).buffer.GetGPUVirtualAddress(),
                        );
                        bound = Some(copy.block);
                    }
                    list.SetComputeRootUnorderedAccessView(2, shadow.buffer.GetGPUVirtualAddress());
                    const MOST: u32 = 64 * D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
                    let (at, words) = copy.pairs;
                    let mut done = 0;
                    while done < words {
                        let n = (words - done).min(MOST);
                        let constants = [at as u32 + done * 8, n];
                        list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
                        list.Dispatch(n.div_ceil(64), 1, 1);
                        done += n;
                    }
                }
            }
            if !last.is_empty() {
                list.ResourceBarrier(&last);
            }
        }
    }

    /// The memory, to be kept until the submission has run.
    pub(super) fn memory(self) -> Blocks {
        self.memory
    }
}

#[test]
fn round_only_to_retainable_sizes() {
    const M: u64 = 1 << 20;
    for (request, expected) in [
        (1, 8 * M),
        (257 * M, 512 * M),
        (512 * M, 512 * M),
        (512 * M + 1, 512 * M + 1),
        (513 * M, 513 * M),
        (768 * M, 768 * M),
        (768 * M + 1, 768 * M + 1),
        (u64::MAX, u64::MAX),
    ] {
        assert_eq!(allocation_size(request, 768 * M), expected);
    }
    assert_eq!(allocation_size(129 * M, 256 * M), 256 * M);
}

#[test]
#[ignore = "native D3D12 allocation of a 513 MiB upload buffer in an isolated test process"]
fn retain_and_reuse_513_mib_upload() {
    let host = host().expect("D3D12 host required");
    let size = 513 << 20;
    assert_eq!(kept(), 768 << 20);
    let block = memory(host, size).expect("upload");
    let addr = unsafe { block.buffer.GetGPUVirtualAddress() };
    assert_eq!(unsafe { block.buffer.GetDesc() }.Width, size);
    give_back(block);
    assert!(
        SPARE
            .lock()
            .unwrap()
            .iter()
            .any(|m| m.size == size && unsafe { m.buffer.GetGPUVirtualAddress() } == addr)
    );
    let second = memory(host, size).expect("reuse");
    assert_eq!(unsafe { second.buffer.GetGPUVirtualAddress() }, addr);
}

#[test]
#[ignore = "requires D3D12 and an isolated upload pool"]
fn mixed_uploads_read_back_exactly_from_retired_and_new_blocks() {
    let host = host().expect("D3D12 host required");
    const N: usize = 1024;
    let mut src: Vec<Vec<u8>> = (0..4)
        .map(|k| (0..N).map(|i| (13 * i + 57 * k + i / 251) as u8).collect())
        .collect();
    let dirty: Vec<_> = src
        .iter_mut()
        .map(|bytes| {
            let dest = host.uav_buffer(N as u64).unwrap();
            (
                Shadow::upload_test_target(dest, bytes),
                vec![(16, 528), (600, 616)],
            )
        })
        .collect();
    // Each group occupies 544 bytes; exercise both spare and fresh bindings
    // across the two runs, including repeated use at nonzero offsets.
    for reuse in [false, true] {
        assert!(SPARE.lock().unwrap().is_empty());
        if reuse {
            give_back(memory_new(host, 1088, true).unwrap());
        }
        let own = take_inner(host, &dirty, true, Vec::as_slice, |copies, at| {
            segmented(host, copies, at)
        })
        .unwrap();
        let ids: Vec<_> = own.copies.iter().map(|c| c.block).collect();
        assert_eq!(ids, if reuse { [1, 1, 0, 0] } else { [0; 4] });
        assert_eq!(matches!(own.memory, Blocks::Many(_)), reuse);
        let init = memory_unpooled(host, N as u64).unwrap();
        let back = host.read_back_buffer((N * dirty.len()) as u64).unwrap();
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        // SAFETY: sources, list, and readback stay alive through the fence;
        // every destination is initialized before its partial update.
        unsafe {
            std::ptr::write_bytes(init.data as *mut u8, 0xA7, N);
            for (shadow, _) in &dirty {
                list.list
                    .CopyBufferRegion(&shadow.buffer, 0, &init.buffer, 0, N as u64);
            }
            own.record(host, &list.list, &dirty, |_| true);
            for (k, (shadow, _)) in dirty.iter().enumerate() {
                list.list.ResourceBarrier(&[transition(
                    &shadow.buffer,
                    D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list.list
                    .CopyBufferRegion(&back, (k * N) as u64, &shadow.buffer, 0, N as u64);
            }
            list.close();
            host.execute(&[&list]);
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            host.queue().Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, HANDLE::default()).unwrap();
            assert_eq!(fence.GetCompletedValue(), 1);
            let mut ptr = std::ptr::null_mut();
            back.Map(0, None, Some(&mut ptr)).unwrap();
            let read = std::slice::from_raw_parts(ptr.cast::<u8>(), N * dirty.len());
            for (k, (_, ranges)) in dirty.iter().enumerate() {
                let mut expected = [0xA7; N];
                for &(a, b) in ranges {
                    expected[a..b].copy_from_slice(&src[k][a..b]);
                }
                assert_eq!(&read[k * N..(k + 1) * N], expected);
            }
            back.Unmap(0, None);
        }
        drop(own);
    }
}
