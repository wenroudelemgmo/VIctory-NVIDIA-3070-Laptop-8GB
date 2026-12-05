//! First uploads of textures picked by index on a copy queue of their own
//! (`VICTORY_UPLOAD_AHEAD`): read, detiled and copied by threads of ours as
//! soon as the texture pass has made them, and the slots that wait for them
//! shown when the copy has run. Recorded into the pass's list, as every other
//! upload is, the copy ran with the frame that needs it, so a slot that shows
//! its texture only after its upload ([`crate::descriptor::host::show_after`])
//! was black or grey in that frame, and in the next.
//!
//! Only a texture that no list has used is taken: made in the last second,
//! in the common state, and never asked for an upload before
//! ([`crate::resource::HostTexture::ahead`]). It stays in the common state
//! (a copy queue's copies leave it there), from which the card's shaders read
//! it as any texture.
//!
//! The RTX 4070 run found that a dedicated upload COPY queue could double
//! DIRECT pass times (findings-rtx4070 §5.6). The optional admission control
//! uses the submitter's GPU wait share as a proxy for this contention, keeping
//! the first-upload path but limiting its backlog and spacing COPY submissions.

use std::collections::VecDeque;
use std::sync::atomic::{
    AtomicBool, AtomicU8, AtomicU64, AtomicUsize,
    Ordering::{AcqRel, Acquire, Relaxed, Release},
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::Interface;

use super::Staging;
use crate::object::This;
use crate::resource::HostTexture;

/// [`HostTexture::ahead`]: no upload was asked for yet; one is on its way
/// here; it has run; one was recorded into a list.
pub(crate) const NONE: u8 = 0;
const PENDING: u8 = 1;
const DONE: u8 = 2;
pub(crate) const LISTED: u8 = 3;

/// Bytes of title memory on their way at most: past it uploads go into the
/// lists, as before.
const MOST: u64 = 96 << 20;
/// Bytes and textures of one submission at most.
const BATCH: (u64, usize) = (16 << 20, 64);
const SECOND: u64 = 1_000_000;
static WAITED_US: AtomicU64 = AtomicU64::new(0);
static TRACKING: AtomicBool = AtomicBool::new(false);
static CONTENDED: AtomicBool = AtomicBool::new(false);
static DEFERRED_BYTES: AtomicU64 = AtomicU64::new(0);
static SPACED_BATCHES: AtomicU64 = AtomicU64::new(0);

fn admit() -> bool {
    crate::asked_for!("VICTORY_AHEAD_ADMIT")
}

fn wait_pct() -> u64 {
    static PCT: OnceLock<u64> = OnceLock::new();
    *PCT.get_or_init(|| std::env::var("VICTORY_AHEAD_ADMIT_WAIT_PCT").ok()
        .and_then(|v| v.parse::<u64>().ok()).unwrap_or(25).min(100))
}

fn admit_bytes() -> u64 {
    static BYTES: OnceLock<u64> = OnceLock::new();
    *BYTES.get_or_init(|| std::env::var("VICTORY_AHEAD_ADMIT_MB").ok()
        .and_then(|v| v.parse::<u64>().ok()).unwrap_or(16).saturating_mul(1 << 20))
}

fn gap_us() -> u64 {
    static GAP: OnceLock<u64> = OnceLock::new();
    *GAP.get_or_init(|| std::env::var("VICTORY_AHEAD_ADMIT_GAP_MS").ok()
        .and_then(|v| v.parse::<u64>().ok()).unwrap_or(33).saturating_mul(1000))
}

/// Totals over the same window. Dividing both by the frame count gives the
/// per-frame wait and duration without rounding either before the comparison.
fn contended(waited_us: u64, frame_us: u64, pct: u64) -> bool {
    frame_us != 0 && u128::from(waited_us) * 100 > u128::from(frame_us) * u128::from(pct)
}

#[derive(Default)]
struct Contention {
    active: bool,
    quiet_since: Option<u64>,
}

impl Contention {
    fn update(&mut self, now: u64, busy: bool) {
        if busy {
            self.active = true;
            self.quiet_since = None;
        } else if self.active && now - *self.quiet_since.get_or_insert(now) >= 2 * SECOND {
            self.active = false;
        }
    }
}

/// Called under the submission lock. The present samples a separate counter
/// so the card-clock report can still consume its own measurements.
pub(crate) fn submit_waited(us: u64) {
    if TRACKING.load(Relaxed) {
        WAITED_US.fetch_add(us, Relaxed);
    }
}

#[derive(Default)]
struct Samples {
    window: VecDeque<(u64, u64)>,
    contention: Contention,
    mode_us: u64,
    reported: u64,
}

pub(crate) fn presented() {
    let enabled = admit();
    if !enabled && !TRACKING.load(Relaxed) {
        return;
    }
    static SAMPLES: Mutex<Option<Samples>> = Mutex::new(None);
    // Present owns the history. Neither submit nor a COPY worker takes this
    // lock, and a concurrent present may skip a sample.
    let Ok(mut samples) = SAMPLES.try_lock() else { return };
    if !enabled {
        TRACKING.store(false, Relaxed);
        if let Some(samples) = samples.as_mut()
            && !samples.window.is_empty()
        {
            samples.window.clear();
            samples.contention = Contention::default();
            CONTENDED.store(false, Relaxed);
        }
        return;
    }
    let now = crate::host::now_us();
    let waited = WAITED_US.load(Relaxed);
    TRACKING.store(true, Relaxed);
    let samples = samples.get_or_insert_with(Samples::default);
    if let Some(&(last, _)) = samples.window.back()
        && samples.contention.active
    {
        samples.mode_us += now - last;
    }
    samples.window.push_back((now, waited));
    while samples.window.get(1).is_some_and(|&(at, _)| now - at >= SECOND) {
        samples.window.pop_front();
    }
    if let Some(&(start, waited_then)) = samples.window.front() {
        samples.contention.update(now, contended(waited.wrapping_sub(waited_then), now - start, wait_pct()));
    }
    CONTENDED.store(samples.contention.active, Relaxed);
    if now - samples.reported >= 5 * SECOND {
        samples.reported = now;
        tracing::info!(
            active = samples.contention.active,
            contended_ms = samples.mode_us / 1000,
            deferred_bytes = DEFERRED_BYTES.load(Relaxed),
            spaced_batches = SPACED_BATCHES.load(Relaxed),
            "texture COPY admission since the start"
        );
    }
}

fn reservation(in_flight: u64, bytes: u64, limit: u64) -> Option<u64> {
    in_flight.checked_add(bytes).filter(|&total| total <= limit)
}

fn remaining_gap(now: u64, last: Option<u64>, gap: u64) -> u64 {
    last.map_or(0, |last| gap.saturating_sub(now - last))
}

/// Shared only by the two COPY workers, at queue submission itself. A
/// worker's fence wait is outside this lock.
static LAST_SEND: Mutex<Option<u64>> = Mutex::new(None);

/// Whether it is on (`VICTORY_UPLOAD_AHEAD`; off).
pub(crate) fn on() -> bool {
    #[cfg(any(feature = "diagnostics", feature = "ab"))]
    if let Some(on) = crate::ab::pick("VICTORY_UPLOAD_AHEAD") {
        return on;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_AHEAD").is_some_and(|v| v != "0"))
}

/// Completion callback state for an ahead-of-list upload [`Job`].
enum Then {
    /// Queued callbacks waiting for the copy to succeed.
    Pending(Vec<Box<dyn FnOnce() + Send>>),
    /// The copy succeeded and all queued callbacks have been drained.
    Done,
    /// The copy failed; callbacks must not run.
    Failed,
}

/// An upload on its way.
pub(crate) struct Job {
    staging: Arc<Staging>,
    resource: usize,
    stream_write: std::sync::atomic::AtomicU64,
    complete_mask: std::sync::atomic::AtomicU32,
    tail_hash: std::sync::atomic::AtomicU64,
    mip_sample: Mutex<Option<(u64, u32, u64)>>,
    write_ticket: Mutex<Option<crate::resource::WriteTicket>>,
    recorded: std::sync::atomic::AtomicBool,
    copy: Arc<HostTexture>,
    asked: std::time::Instant,
    /// What to do when it has run.
    then: Mutex<Then>,
}

impl Job {
    /// Calls `f` when the copy has run: now if it succeeded, never if it failed.
    pub(crate) fn then(&self, f: impl FnOnce() + Send + 'static) {
        let mut then = self.then.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *then {
            Then::Pending(list) => list.push(Box::new(f)),
            Then::Done => {
                drop(then);
                f();
            }
            Then::Failed => {}
        }
    }
}

/// What a texture asked for here gets.
pub(crate) enum Taken {
    /// A job of its own, to be [`send`] once what follows it is added.
    New(Arc<Job>),
    /// One already on its way, or that has run.
    Known(Arc<Job>),
}

static QUEUE: (Mutex<VecDeque<Arc<Job>>>, Condvar) = (Mutex::new(VecDeque::new()), Condvar::new());
/// Those on their way, by host copy ([`HostTexture::serial`]).
/// `None` reserves a slot while [`claim`] prepares staging outside the lock so
/// concurrent [`listed`] and [`claim`] calls wait instead of racing.
static ON_THEIR_WAY: Mutex<Vec<(u64, Option<Arc<Job>>)>> = Mutex::new(Vec::new());
static IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
static LANDED: Condvar = Condvar::new();
static BYTES: AtomicU64 = AtomicU64::new(0);
/// Since the start: uploads, bytes, microseconds from the asking until the
/// copy had run, the longest; askings turned down; waits of lists.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Clears a [`PENDING`] reservation if [`claim`] abandons it before publishing a [`Job`].
struct PendingGuard {
    copy: Option<Arc<HostTexture>>,
}

impl PendingGuard {
    fn disarm(&mut self) {
        self.copy = None;
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let Some(copy) = self.copy.take() else {
            return;
        };
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        copy.ahead.store(LISTED, Release);
        way.retain(|(serial, _)| *serial != copy.serial);
        IN_FLIGHT.store(way.len(), Release);
        LANDED.notify_all();
    }
}

/// Waits while `serial` has an in-progress reservation (`None`) in `ON_THEIR_WAY`,
/// returning its published [`Job`] if still in flight.
fn wait_known(mut way: MutexGuard<'_, Vec<(u64, Option<Arc<Job>>)>>, serial: u64) -> Option<Taken> {
    let started = std::time::Instant::now();
    loop {
        match way.iter().find(|(s, _)| *s == serial) {
            Some((_, Some(job))) => return Some(Taken::Known(job.clone())),
            Some((_, None)) if started.elapsed().as_millis() < 1000 => {
                way = LANDED
                    .wait_timeout(way, std::time::Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            _ => return None,
        }
    }
}

/// Takes the first upload of `resource`'s levels from `first` on, `there` of
/// whose bytes are mapped (`u64::MAX`: not known). `None`: the list's.
pub(crate) fn take(resource: This, first: u32, there: u64) -> Option<Taken> {
    if on() { claim(resource, first, there) } else { None }
}

fn claim(resource: This, first: u32, there: u64) -> Option<Taken> {
    workers()?;
    let turned_down = || {
        STATS[4].fetch_add(1, Relaxed);
        None
    };
    let copy = crate::resource::host_copy(resource)?;
    if copy.ahead.load(Acquire) == PENDING {
        let way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        return wait_known(way, copy.serial);
    }
    let most = if crate::residency::limited_host_ram() { 32 << 20 } else { MOST };
    if !crate::residency::allow_staging_growth(false)
        || BYTES.load(Relaxed) >= most
        || copy.flags() & 0x7 != 0
        || copy.state.load(Relaxed) != 0
        || copy.grown.load(Relaxed)
        || copy.tiled.is_some()
        || copy.holds.lock().unwrap_or_else(|e| e.into_inner()).is_some()
        || !crate::pool::fresh(&copy.texture)
        || super::host_wrote(resource as usize)
        || crate::resource::is_aliased(resource)
    {
        return turned_down();
    }
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        match copy.ahead.compare_exchange(NONE, PENDING, AcqRel, Acquire) {
            Ok(_) => {
                way.push((copy.serial, None));
                IN_FLIGHT.store(way.len(), Release);
            }
            Err(PENDING) => return wait_known(way, copy.serial),
            Err(_) => return turned_down(),
        }
    }
    let mut pending_guard = PendingGuard { copy: Some(copy.clone()) };
    super::PICKING.set(Some(there));
    let staging = super::staging(resource, &copy, first);
    super::PICKING.set(None);
    let Some(staging) = staging.filter(|s| {
        !s.on_demand && !s.is_gpu() && s.first == s.level0 && !s.uploaded.load(Relaxed) && s.once.load(Relaxed)
    }) else {
        drop(pending_guard);
        return turned_down();
    };
    let Some(write_ticket) = copy.try_begin_write() else {
        drop(pending_guard);
        return turned_down();
    };
    let bytes = staging.read as u64;
    let contained = CONTENDED.load(Relaxed) && admit();
    if contained {
        let limit = most.min(admit_bytes());
        if BYTES.fetch_update(Relaxed, Relaxed, |used| reservation(used, bytes, limit)).is_err() {
            DEFERRED_BYTES.fetch_add(bytes, Relaxed);
            drop(pending_guard);
            return turned_down();
        }
    }
    if super::no_wait() && super::fill_unlocked() {
        staging.expected.store(
            if there == u64::MAX { super::mapped_bytes(staging.memory, staging.read) } else { there },
            Relaxed,
        );
    }
    let job = Arc::new(Job {
        staging,
        resource: resource as usize,
        stream_write: std::sync::atomic::AtomicU64::new(0),
        complete_mask: std::sync::atomic::AtomicU32::new(0),
        tail_hash: std::sync::atomic::AtomicU64::new(0),
        mip_sample: Mutex::new(None),
        write_ticket: Mutex::new(Some(write_ticket)),
        recorded: std::sync::atomic::AtomicBool::new(false),
        copy,
        asked: std::time::Instant::now(),
        then: Mutex::new(Then::Pending(Vec::new())),
    });
    if !contained {
        BYTES.fetch_add(bytes, Relaxed);
    }
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = way.iter_mut().find(|(serial, _)| *serial == job.copy.serial) {
            entry.1 = Some(job.clone());
        } else {
            way.push((job.copy.serial, Some(job.clone())));
        }
        IN_FLIGHT.store(way.len(), Release);
        pending_guard.disarm();
        LANDED.notify_all();
    }
    Some(Taken::New(job))
}

/// Sends a job of [`take`] on its way.
pub(crate) fn send(job: &Arc<Job>) {
    QUEUE.0.lock().unwrap_or_else(|e| e.into_inner()).push_back(job.clone());
    QUEUE.1.notify_one();
}

/// Waits until every upload currently on its way here has finished copying
/// and run its completion callbacks (queuing slot flips into `FLIPS`).
/// Returns how many jobs were waited for.
pub(crate) fn drain() -> usize {
    if IN_FLIGHT.load(Acquire) == 0 {
        return 0;
    }
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    let waiting = way.len();
    let started = std::time::Instant::now();
    while !way.is_empty() && started.elapsed().as_millis() < 2000 {
        way = LANDED
            .wait_timeout(way, std::time::Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    waiting
}

/// A list is about to record an upload into `copy`: one on its way here runs
/// first, and no other is taken after it. Returns `false` if the copy-queue
/// upload is still in flight after waiting so the caller defers instead of
/// racing the copy queue on the same texture.
pub(crate) fn listed(copy: &HostTexture) -> bool {
    if copy.ahead.compare_exchange(NONE, LISTED, AcqRel, Acquire) != Err(PENDING) {
        return true;
    }
    STATS[5].fetch_add(1, Relaxed);
    let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
    let started = std::time::Instant::now();
    while way.iter().any(|(serial, _)| *serial == copy.serial) && started.elapsed().as_millis() < 1000 {
        way = LANDED.wait_timeout(way, std::time::Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
    }
    !way.iter().any(|(serial, _)| *serial == copy.serial)
}

/// The copy queue and its threads, made on first use.
fn workers() -> Option<&'static ID3D12CommandQueue> {
    /// Free-threaded.
    struct Queue(ID3D12CommandQueue);
    // SAFETY: a command queue is free-threaded.
    unsafe impl Send for Queue {}
    // SAFETY: as above.
    unsafe impl Sync for Queue {}
    static WORKERS: OnceLock<Option<Queue>> = OnceLock::new();
    WORKERS
        .get_or_init(|| {
            let host = crate::host::host()?;
            // SAFETY: plain object creation.
            let queue: ID3D12CommandQueue = unsafe {
                host.device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COPY,
                        ..Default::default()
                    })
                    .ok()?
            };
            for n in 0..2 {
                let worker = Worker::new(&host.device, queue.clone()).ok()?;
                std::thread::Builder::new()
                    .name(format!("uploads ahead {n}"))
                    .spawn(move || {
                        crate::cores::keep_off_the_frames_cores("uploads ahead");
                        worker.work()
                    })
                    .ok()?;
            }
            Some(Queue(queue))
        })
        .as_ref()
        .map(|q| &q.0)
}

struct Worker {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    /// True after `ExecuteCommandLists` until GPU completion is confirmed;
    /// the allocator must be replaced rather than reset while this is set.
    allocator_in_flight: bool,
    held_uploads: Vec<(Arc<Job>, Arc<super::CpuStaging>)>,
}

// SAFETY: a worker's objects are its thread's own; the device and queue are free-threaded.
unsafe impl Send for Worker {}

impl Worker {
    fn new(device: &ID3D12Device, queue: ID3D12CommandQueue) -> windows::core::Result<Worker> {
        // SAFETY: plain object creation.
        unsafe {
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_COPY, &allocator, None)?;
            list.Close()?;
            Ok(Worker {
                device: device.clone(),
                queue,
                allocator,
                list,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                allocator_in_flight: false,
                held_uploads: Vec::new(),
            })
        }
    }

    fn replace_allocator(&mut self) -> windows::core::Result<()> {
        // SAFETY: plain command-allocator creation on the live device.
        let fresh: ID3D12CommandAllocator =
            unsafe { self.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)? };
        let old = std::mem::replace(&mut self.allocator, fresh);
        crate::host::retire(old);
        self.allocator_in_flight = false;
        Ok(())
    }

    fn work(mut self) {
        let mut value = 0;
        loop {
            let mut jobs = Vec::new();
            {
                let mut queue = QUEUE.0.lock().unwrap_or_else(|e| e.into_inner());
                while queue.is_empty() {
                    queue = QUEUE.1.wait(queue).unwrap_or_else(|e| e.into_inner());
                }
                let mut bytes = 0;
                while bytes < BATCH.0 && jobs.len() < BATCH.1
                    && let Some(job) = queue.pop_front()
                {
                    bytes += job.staging.read as u64;
                    jobs.push(job);
                }
            }
            value += 1;
            let ok = match self.copy(&jobs, value) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(error = %e, "uploads ahead did not run");
                    if self.allocator_in_flight {
                        let _ = self.replace_allocator();
                    }
                    false
                }
            };
            finish(jobs, ok);
        }
    }

    fn copy(&mut self, jobs: &[Arc<Job>], value: u64) -> windows::core::Result<()> {
        if self.allocator_in_flight {
            self.replace_allocator()?;
        }
        let mut uploads = Vec::new();
        for job in jobs {
            if super::keep_gpu_written() && super::host_wrote(job.resource) {
                continue;
            }
            job.staging.refresh();
            if let Some(cpu) = job.staging.take_ahead_cpu() {
                uploads.push((job.clone(), cpu));
            }
        }
        if uploads.is_empty() {
            return Ok(());
        }
        // SAFETY: this worker's allocator and list, whose last submission has
        // run; the jobs hold what the list names until after the wait.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            uploads.retain(|(job, cpu)| {
                (!super::keep_gpu_written() || !super::host_wrote(job.resource))
                    && !job.staging.streaming_raced(cpu.stream_write.load(Relaxed))
                    && (!job.staging.clamp_mips || cpu.complete_mask.load(Acquire) != 0)
            });
            for (job, cpu) in &uploads {
                let mask = cpu.complete_mask.load(Acquire);
                job.stream_write.store(cpu.stream_write.load(Relaxed), Relaxed);
                job.complete_mask.store(mask, Release);
                job.tail_hash.store(cpu.tail_hash.load(Acquire), Release);
                *job.mip_sample.lock().unwrap_or_else(|e| e.into_inner()) = cpu.mip_sample();
                job.record(&self.list, cpu, mask);
                job.recorded.store(true, Release);
            }
            self.list.Close()?;
            let lists = [Some(self.list.cast()?)];
            let mut last = admit().then(|| LAST_SEND.lock().unwrap_or_else(|e| e.into_inner()));
            if let Some(last) = last.as_deref()
                && CONTENDED.load(Relaxed)
            {
                let gap = remaining_gap(crate::host::now_us(), *last, gap_us());
                if gap != 0 {
                    SPACED_BATCHES.fetch_add(1, Relaxed);
                    let began = crate::host::now_us();
                    while admit() && CONTENDED.load(Relaxed) {
                        let left = gap.saturating_sub(crate::host::now_us() - began);
                        if left == 0 {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_micros(left.min(33_000)));
                    }
                }
            }
            crate::host::before_send(&self.queue);
            self.held_uploads.extend(uploads);
            self.queue.ExecuteCommandLists(&lists);
            self.allocator_in_flight = true;
            if let Some(last) = last.as_deref_mut() {
                *last = Some(crate::host::now_us());
            }
            drop(last);
            self.queue.Signal(&self.fence, value)?;
            // (Without an event: this waits.)
            self.fence.SetEventOnCompletion(value, windows::Win32::Foundation::HANDLE::default())?;
            self.allocator_in_flight = false;
            self.held_uploads.clear();
        }
        Ok(())
    }
}

impl Job {
    /// # Safety
    /// `list` is an open copy list, and the job lives until it has run.
    unsafe fn record(&self, list: &ID3D12GraphicsCommandList, cpu: &super::CpuStaging, complete_mask: u32) {
        let (s, texture) = (&self.staging, &self.copy.texture);
        let held = s.clamp_mips.then_some(complete_mask);
        for (i, footprint) in s.footprints.iter().enumerate() {
            let mip = s.part(i).0;
            if !super::should_copy_subresource(held, None, mip) {
                continue;
            }
            let to = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: a borrowed pointer the location never releases.
                pResource: unsafe { std::mem::transmute_copy(texture) },
                Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: s.first - s.level0 + i as u32 },
            };
            let from = D3D12_TEXTURE_COPY_LOCATION {
                // SAFETY: as above.
                pResource: unsafe { std::mem::transmute_copy(&cpu.buffer) },
                Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
                Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                    PlacedFootprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT { Offset: cpu.base + footprint.Offset, ..*footprint },
                },
            };
            // SAFETY: the caller's.
            unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
        }
    }
}

/// The jobs' copies have run (`ok == true`), or failed before completing (`ok == false`).
fn finish(jobs: Vec<Arc<Job>>, ok: bool) {
    let mut flipped = false;
    for job in &jobs {
        BYTES.fetch_sub(job.staging.read as u64, Relaxed);
        let ready = ok && job.recorded.load(Acquire)
            && (!super::keep_gpu_written() || !super::host_wrote(job.resource))
            && !job.staging.streaming_raced(job.stream_write.load(Relaxed));
        job.recorded.store(ready, Release);
        // A table draw can take over this staging after the wait times out.
        // Serialize with refresh and keep its newer CPU bytes and GPU stamp.
        let staging = &job.staging;
        let last = staging.last.lock().unwrap_or_else(|e| e.into_inner());
        let publish = settle_ahead_flags(
            &staging.uploaded, &staging.dirty, ready,
            staging.once.load(Relaxed) || !crate::toggled!("VICTORY_AHEAD_KEEP_REFRESH"),
        );
        if ready {
            flipped = true;
            let mask = job.complete_mask.load(Acquire);
            let th = job.tail_hash.load(Acquire);
            let ms = *job.mip_sample.lock().unwrap_or_else(|e| e.into_inner());
            job.copy.set_provenance(th, ms);
            if staging.clamp_mips && mask != 0 {
                staging.publish_complete_mask(&job.copy, mask, true);
            }
            if crate::descriptor::host::show_uploaded() {
                let _ = job.copy.uploaded_in.compare_exchange(u64::MAX, 0, AcqRel, Acquire);
            }
            if publish && (!staging.clamp_mips || mask == super::complete_mip_mask(staging.first, staging.mips)) {
                *staging.holds.lock().unwrap_or_else(|e| e.into_inner()) = last.hash.map(|hash| (staging.first, hash));
            }
            drop(job.write_ticket.lock().unwrap_or_else(|e| e.into_inner()).take());
            job.copy.ahead.store(DONE, Release);
        } else {
            // Fall back to the direct queue and keep the waiting descriptor.
            drop(job.write_ticket.lock().unwrap_or_else(|e| e.into_inner()).take());
            job.copy.ahead.store(LISTED, Release);
            drop(last);
            crate::descriptor::host::retry_upload(job.staging.memory as u64);
            *job.then.lock().unwrap_or_else(|e| e.into_inner()) = Then::Failed;
        }
    }
    if ok {
        for job in jobs.iter().filter(|job| job.recorded.load(Acquire)) {
            let us = job.asked.elapsed().as_micros() as u64;
            let n = STATS[0].fetch_add(1, Relaxed) + 1;
            let bytes = STATS[1].fetch_add(job.staging.read as u64, Relaxed) + job.staging.read as u64;
            let all = STATS[2].fetch_add(us, Relaxed) + us;
            let most = STATS[3].fetch_max(us, Relaxed).max(us);
            if n == 1 || n.is_multiple_of(5000) {
                tracing::info!(
                    "textures uploaded ahead of the lists (VICTORY_UPLOAD_AHEAD=1), since the start: {n}, {} MB, {:.1} ms from the asking until they were there, the longest {:.0}; {} turned down, {} waited for by lists",
                    bytes >> 20,
                    all as f64 / n as f64 / 1e3,
                    most as f64 / 1e3,
                    STATS[4].load(Relaxed),
                    STATS[5].load(Relaxed)
                );
            }
            let callbacks = {
                let mut then = job.then.lock().unwrap_or_else(|e| e.into_inner());
                match std::mem::replace(&mut *then, Then::Done) {
                    Then::Pending(list) => list,
                    Then::Done | Then::Failed => Vec::new(),
                }
            };
            for f in callbacks {
                f();
            }
        }
    }
    // Remove from `ON_THEIR_WAY` only after `job.then` callbacks have queued
    // their `FLIPS` entries so `drain()` observes every flip ready to apply.
    {
        let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        way.retain(|(serial, _)| !jobs.iter().any(|job| job.copy.serial == *serial));
        IN_FLIGHT.store(way.len(), Release);
        LANDED.notify_all();
    }
    if flipped {
        crate::descriptor::host::flip_now();
    }
}

fn settle_ahead_flags(uploaded: &std::sync::atomic::AtomicBool, dirty: &std::sync::atomic::AtomicBool, ready: bool, owns_staging: bool) -> bool {
    if owns_staging {
        uploaded.store(ready, Relaxed);
        dirty.store(!ready, Relaxed);
    }
    owns_staging && ready
}

/// Whether `resource`'s host copy was filled here: no list still brings what
/// it shows.
pub(crate) fn there(resource: This) -> bool {
    crate::resource::made_copy(resource).is_some_and(|copy| copy.ahead.load(Acquire) == DONE)
}

/// Whether `state` records a completed ahead-of-list copy.
pub(crate) fn is_done(state: &AtomicU8) -> bool {
    state.load(Acquire) == DONE
}

/// The state of [`HostTexture::ahead`] of a new host copy.
pub(crate) fn fresh() -> AtomicU8 {
    AtomicU8::new(NONE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v20_texture_ahead_completion_preserves_the_list_refresh() {
        use std::sync::atomic::AtomicBool;
        let uploaded = AtomicBool::new(true);
        let dirty = AtomicBool::new(true);
        for ready in [true, false] {
            assert!(!settle_ahead_flags(&uploaded, &dirty, ready, false));
            assert!(uploaded.load(Relaxed) && dirty.load(Relaxed));
        }
        assert!(settle_ahead_flags(&uploaded, &dirty, true, true));
        assert!(uploaded.load(Relaxed) && !dirty.load(Relaxed));
        assert!(!settle_ahead_flags(&uploaded, &dirty, false, true));
        assert!(!uploaded.load(Relaxed) && dirty.load(Relaxed));
    }

    #[test]
    fn a_quiet_card_admits_everything() {
        assert!(!contended(24, 100, 25));
        assert!(!contended(25, 100, 25));
        assert!(!contended(u64::MAX, 0, 25));
    }

    #[test]
    fn a_waiting_submitter_holds_uploads_back() {
        assert!(contended(26, 100, 25));
        assert!(contended(u64::MAX, u64::MAX, 25));
        assert!(!contended(u64::MAX, u64::MAX, 100));
    }

    #[test]
    fn contention_needs_two_quiet_seconds_to_clear() {
        let mut state = Contention::default();
        state.update(0, true);
        assert!(state.active);
        state.update(SECOND, false);
        state.update(2 * SECOND, true);
        state.update(3 * SECOND, false);
        state.update(5 * SECOND - 1, false);
        assert!(state.active);
        state.update(5 * SECOND, false);
        assert!(!state.active);
    }

    #[test]
    fn the_contended_queue_admits_only_what_fits() {
        let limit = 16 << 20;
        assert_eq!(reservation(limit - 1, 1, limit), Some(limit));
        assert_eq!(reservation(limit, 1, limit), None);
        assert_eq!(reservation(limit, 1, MOST), Some(limit + 1));
        assert_eq!(reservation(MOST, 1, MOST), None);
        assert_eq!(reservation(u64::MAX, 1, u64::MAX), None);
    }

    #[test]
    fn two_copy_workers_share_the_same_gap() {
        let gap = 33_000;
        assert_eq!(remaining_gap(100, None, gap), 0);
        assert_eq!(remaining_gap(100, Some(100), gap), gap);
        assert_eq!(remaining_gap(33_099, Some(100), gap), 1);
        assert_eq!(remaining_gap(33_100, Some(100), gap), 0);
    }

    /// The texels of a placed texture arrive by the copy queue, all levels of
    /// them, and what waits for them is called then; a second asking finds the
    /// first on its way, and a later one is the list's.
    #[test]
    fn a_placed_texture_is_filled_ahead_of_the_lists() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let Some(host) = crate::host::host() else { return };
        // 256x256 BC7, nine levels.
        let desc = [3u32, 0, 0, 0, 256, 0, 256, 0x9_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        // SAFETY: as above.
        unsafe { (0..whole).for_each(|i| at.add(i).write((i * 13 + i / 509) as u8)) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        crate::resource::want_level(texture, 0);
        let copy = crate::resource::host_copy(texture).unwrap();
        if !crate::pool::fresh(&copy.texture) {
            return;
        }
        assert!(!there(texture));
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
        let (told, heard) = std::sync::mpsc::channel();
        let also = told.clone();
        let Some(Taken::Known(same)) = claim(texture, 0, u64::MAX) else { panic!("not known") };
        assert!(Arc::ptr_eq(&job, &same));
        job.then(move || told.send(1).unwrap());
        same.then(move || also.send(2).unwrap());
        send(&job);
        let wait = std::time::Duration::from_secs(20);
        assert_eq!((heard.recv_timeout(wait), heard.recv_timeout(wait)), (Ok(1), Ok(2)));
        assert!(there(texture) && claim(texture, 0, u64::MAX).is_none());
        // Level 0 as the card has it, and as the layout says.
        let layout = crate::resource::texture_memory(texture)
            .and_then(|(_, d)| crate::resource::texture_layout(&d).map(|t| t.planes[0].layout.clone()))
            .unwrap();
        let (pitch, rows) = (1024usize, 64usize);
        let mut expected = vec![0u8; pitch * rows];
        // SAFETY: the memory above.
        let tiled = unsafe { std::slice::from_raw_parts(at, whole) };
        layout.detile(tiled, 0, 0, &mut expected, pitch, pitch * rows).unwrap();
        let back = host.read_back_buffer((pitch * rows) as u64).unwrap();
        let list = host.new_list().unwrap();
        list.close();
        list.reset();
        let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
            Offset: 0,
            Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT(98),
                Width: 256,
                Height: 256,
                Depth: 1,
                RowPitch: pitch as u32,
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: a borrowed pointer the location never releases.
            pResource: unsafe { std::mem::transmute_copy(&back) },
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            // SAFETY: as above.
            pResource: unsafe { std::mem::transmute_copy(&copy.texture) },
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        // SAFETY: an open list, live resources; the mapping spans the buffer.
        unsafe {
            list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
            list.close();
            host.execute(&[&list]);
            let mut data = std::ptr::null_mut();
            back.Map(0, None, Some(&mut data)).unwrap();
            let seen = std::slice::from_raw_parts(data.cast::<u8>(), pitch * rows);
            assert!(seen == expected.as_slice(), "level 0's blocks");
            back.Unmap(0, None);
        }
    }

    #[test]
    fn drain_waits_until_then_callbacks_have_run() {
        use std::sync::atomic::AtomicBool;
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let Some(_host) = crate::host::host() else { return };
        let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays for the test.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(at, 0x5a, whole) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        crate::resource::want_level(texture, 0);
        let copy = crate::resource::host_copy(texture).unwrap();
        if !crate::pool::fresh(&copy.texture) {
            return;
        }
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        job.then(move || flag.store(true, std::sync::atomic::Ordering::Release));
        send(&job);
        assert!(drain() >= 1);
        assert!(ran.load(Acquire), "job.then callback must run before drain() returns");
        assert_eq!(drain(), 0);
    }

    #[test]
    fn failed_finish_reverts_state_and_suppresses_callbacks() {
        use std::sync::atomic::AtomicBool;
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let Some(_host) = crate::host::host() else { return };
        let desc = [3u32, 0, 0, 0, 128, 0, 128, 0x8_0001, 98, 1, 0, 0x105, 0, 0];
        let whole = crate::resource::placed_bytes(&desc).unwrap() as usize;
        // SAFETY: memory of our own that stays for the test.
        let at = unsafe { VirtualAlloc(std::ptr::null(), whole, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }.cast::<u8>();
        // SAFETY: as above.
        unsafe { std::ptr::write_bytes(at, 0x3c, whole) };
        let texture = crate::resource::texture_at(at as u64, &desc).unwrap();
        crate::resource::want_level(texture, 0);
        let copy = crate::resource::host_copy(texture).unwrap();
        if !crate::pool::fresh(&copy.texture) {
            return;
        }
        let bytes_before = BYTES.load(Relaxed);
        let Some(Taken::New(job)) = claim(texture, 0, u64::MAX) else { panic!("not taken") };
        let queued_ran = Arc::new(AtomicBool::new(false));
        let flag = queued_ran.clone();
        job.then(move || flag.store(true, Release));

        finish(vec![job.clone()], false);

        assert!(!queued_ran.load(Acquire), "queued callbacks must not run on failed copy");
        let late_ran = Arc::new(AtomicBool::new(false));
        let late_flag = late_ran.clone();
        job.then(move || late_flag.store(true, Release));
        assert!(!late_ran.load(Acquire), "late callbacks must not run on failed copy");
        assert!(!there(texture));
        assert_eq!(copy.ahead.load(Acquire), LISTED);
        assert!(!job.staging.uploaded.load(Relaxed));
        assert!(job.staging.dirty.load(Relaxed));
        assert_eq!(BYTES.load(Relaxed), bytes_before);
        assert_eq!(drain(), 0);
    }

    #[test]
    fn wait_known_waits_for_pending_reservation_to_clear() {
        let serial = u64::MAX - 17;
        {
            let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
            way.push((serial, None));
            IN_FLIGHT.store(way.len(), Release);
        }
        let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = released.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            let mut way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
            flag.store(true, Release);
            way.retain(|(s, _)| *s != serial);
            IN_FLIGHT.store(way.len(), Release);
            LANDED.notify_all();
        });
        let way = ON_THEIR_WAY.lock().unwrap_or_else(|e| e.into_inner());
        let got = wait_known(way, serial);
        assert!(got.is_none());
        assert!(released.load(Acquire), "wait_known must wait until reservation resolves");
        handle.join().unwrap();
    }
}
