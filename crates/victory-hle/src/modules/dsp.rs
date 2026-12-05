//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Computed convolutions run on dedicated workers by default
//! (`VICTORY_DSP_THREADS`, 2, range 1..=8). `VICTORY_DSP_ASYNC=0` or
//! `VICTORY_AUDIO_OFFLOAD=0` completes them on the submitting thread.
//! Streams without a computed convolution complete synchronously.
//!
//! Mono convolutions of 1024-frame blocks, the only kind the title has been
//! seen to use, are computed here ([`convolve`]): reverb, and the speakers in
//! the world (TVs, phone calls), whose sound goes through the DSP alone.
//! `VICTORY_DSP_CONVOLVE=0` turns that off.
// shortcut: stereo and 512-frame convolutions and the other block transforms
// are not computed; their outputs are zeros.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

mod convolve;

/// Whether mono convolutions are computed (`VICTORY_DSP_CONVOLVE=0`: not).
fn convolve_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_DSP_CONVOLVE").is_none_or(|v| v != "0"))
}

/// What the computed convolutions are scaled by: `VICTORY_DSP_GAIN`, else 2.
/// The hardware's own scaling is not known. With the textbook 1/2048 of the
/// inverse FFT, TVs and phone calls sounded quiet next to the rest of the
/// mix; twice that sounded right by ear.
const GAIN: f32 = 2.0;

fn gain() -> f32 {
    static GAIN_SET: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *GAIN_SET.get_or_init(|| {
        std::env::var("VICTORY_DSP_GAIN").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(GAIN)
    })
}

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;

/// Bounded per-worker queue capacity to prevent unbounded memory growth.
const WORKER_QUEUE_CAPACITY: usize = 256;
/// Upper bound on cached input scratch buffers per stream.
const MAX_SPARE_BUFFERS: usize = 4;

/// Monotonic activation ID for deterministic per-stream worker sharding.
static NEXT_STREAM_ID: AtomicU32 = AtomicU32::new(0);
/// Commands submitted while the stream's previous block was still running.
static LATE: AtomicU64 = AtomicU64::new(0);

/// Pure helper for env opt-out parsing (`VICTORY_AUDIO_OFFLOAD` and `VICTORY_DSP_ASYNC`).
fn async_enabled_from(global: Option<&str>, module: Option<&str>) -> bool {
    global.is_none_or(|v| v.trim() != "0") && module.is_none_or(|v| v.trim() != "0")
}

/// `VICTORY_AUDIO_OFFLOAD` / `VICTORY_DSP_ASYNC` (on unless `0`); disabled by
/// default in unit tests unless a test explicitly enables async mode.
fn asynchronous() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let global = std::env::var("VICTORY_AUDIO_OFFLOAD").ok();
        let module = std::env::var("VICTORY_DSP_ASYNC").ok();
        let on = !cfg!(test) && async_enabled_from(global.as_deref(), module.as_deref());
        tracing::info!(
            on,
            threads = threads(),
            "audio DSP: convolution on worker threads (VICTORY_DSP_ASYNC / VICTORY_AUDIO_OFFLOAD)"
        );
        on
    })
}

/// `VICTORY_DSP_THREADS` (default 2, clamped to 1..=8).
fn threads() -> usize {
    std::env::var("VICTORY_DSP_THREADS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(2, |n| n.clamp(1, 8))
}

#[cfg(windows)]
fn raise_priority() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };
    // SAFETY: current thread pseudo-handle.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
}

#[cfg(not(windows))]
fn raise_priority() {}

pub struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub struct Status {
    submitted: AtomicU32,
    completed: AtomicU32,
    reserved: AtomicU32,
    result: AtomicI32,
}

const _: () = {
    assert!(size_of::<Status>() == 16);
    assert!(align_of::<Status>() == 4);
    assert!(std::mem::offset_of!(Status, submitted) == 0);
    assert!(std::mem::offset_of!(Status, completed) == 4);
    assert!(std::mem::offset_of!(Status, reserved) == 8);
    assert!(std::mem::offset_of!(Status, result) == 12);
};

pub struct Stream {
    dsp: *mut Dsp,
    id: u32,
    frames: u32,
    channels: u32,
    status: Box<Status>,
    has_convolver: bool,
    asynchronous: bool,
    in_flight: AtomicU32,
    /// Tickets and half-open output byte ranges of jobs on this stream.
    active_outputs: Mutex<Vec<(u32, usize, usize)>>,
    /// Keeps ticket assignment, input snapshots and worker enqueue in FIFO order.
    submit_ticket: Mutex<u32>,
    convolver: Mutex<Option<convolve::Convolver>>,
    spare: Mutex<Vec<Vec<f32>>>,
}

struct Job {
    stream: *const Stream,
    input: Option<Vec<f32>>,
    output: *mut f32,
    gains: [f32; 2],
    ticket: u32,
}

// SAFETY: deactivation keeps the stream alive until in-flight jobs finish.
// The title owns the output until completion and each stream uses one
// worker shard in ticket order. The job owns its input snapshot.
unsafe impl Send for Job {}

/// Bounded worker thread pool with deterministic per-stream sharding and
/// clean shutdown support.
struct WorkerPool {
    senders: Vec<Mutex<Option<SyncSender<Job>>>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl WorkerPool {
    fn new(count: usize, queue_capacity: usize) -> Self {
        let count = count.max(1);
        let queue_capacity = queue_capacity.max(1);
        let mut senders = Vec::with_capacity(count);
        let mut handles = Vec::with_capacity(count);
        for i in 0..count {
            let (tx, rx) = sync_channel::<Job>(queue_capacity);
            let worker = std::thread::Builder::new()
                .name(format!("victory-dsp-{i}"))
                .spawn(move || {
                    raise_priority();
                    while let Ok(job) = rx.recv() {
                        run_job(job);
                    }
                });
            match worker {
                Ok(handle) => {
                    senders.push(Mutex::new(Some(tx)));
                    handles.push(handle);
                }
                Err(error) => tracing::warn!(worker = i, %error, "audio DSP: could not start worker"),
            }
        }
        Self {
            senders,
            handles: Mutex::new(handles),
        }
    }

    fn submit(&self, stream_id: usize, job: Job) -> Result<(), Job> {
        let Some(shard) = stream_id.checked_rem(self.senders.len()) else { return Err(job) };
        let tx = {
            let guard = self.senders[shard]
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        let Some(tx) = tx else {
            return Err(job);
        };
        // A full shard applies backpressure. Inline processing on a full
        // channel would let a later block overtake queued blocks.
        tx.send(job).map_err(|e| e.0)
    }

    fn shutdown(&self) {
        for slot in &self.senders {
            slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
        let handles = {
            let mut guard = self.handles.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Process-wide DSP worker pool, created on first asynchronous stream.
/// Stored in a `OnceLock` so `ExitProcess` never blocks on a thread join
/// under the Windows loader lock.
fn workers() -> &'static WorkerPool {
    static WORKERS: OnceLock<WorkerPool> = OnceLock::new();
    WORKERS.get_or_init(|| WorkerPool::new(threads(), WORKER_QUEUE_CAPACITY))
}

/// One block of work.
#[repr(C)]
pub struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::info!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let (ir, ir_floats) = (desc.ir, desc.ir_floats);
    let convolver = if convolve_on() && kind == CONVOLUTION && channels == 1 && frames == 0x400 && !ir.is_null() {
        // SAFETY: the title's description says the impulse response holds this many floats.
        convolve::Convolver::new(unsafe { std::slice::from_raw_parts(ir, ir_floats as usize) })
    } else {
        None
    };
    tracing::debug!(
        kind,
        options,
        frames,
        channels,
        ir_floats,
        computed = convolver.is_some(),
        "audio DSP stream activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let has_convolver = convolver.is_some();
    let new = Box::new(Stream {
        dsp,
        id: NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed),
        frames: desc.frames,
        channels: desc.channels,
        has_convolver,
        asynchronous: has_convolver && asynchronous(),
        in_flight: AtomicU32::new(0),
        active_outputs: Mutex::new(Vec::new()),
        submit_ticket: Mutex::new(0),
        convolver: Mutex::new(convolver),
        spare: Mutex::new(if has_convolver { vec![Vec::with_capacity((frames * channels) as usize)] } else { Vec::new() }),
        status: Box::new(Status {
            submitted: AtomicU32::new(0),
            completed: AtomicU32::new(0),
            reserved: AtomicU32::new(0),
            result: AtomicI32::new(S_OK),
        }),
    });
    let raw = Box::into_raw(new);
    // SAFETY: checked non-null; `raw` stays heap-allocated until
    // `XDspDeactivate`, and `status` is derived from `raw` after releasing
    // `Box` ownership so concurrent reads never alias a unique borrow.
    unsafe {
        status.write(std::ptr::from_ref(&*(*raw).status));
        stream.write(raw);
    }
    S_OK
}

pub extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once, after submissions stop.
    let s = unsafe { &*stream };
    if s.in_flight.load(Ordering::Acquire) != 0 {
        let deadline = Instant::now() + Duration::from_secs(5);
        while s.in_flight.load(Ordering::Acquire) != 0 {
            if Instant::now() >= deadline {
                tracing::warn!(stream = s.id, "audio DSP: stream commands still running after 5 s; keeping stream allocation");
                return S_OK;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
    // SAFETY: workers have finished accessing the stream.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// `XDspCommand`'s scales: frame `i` of the block is multiplied by
/// `begin + i * (end - begin) / frames` (both 1.0: unchanged).
fn ramp(output: &mut [f32], frames: u32, channels: u32, [begin, end]: [f32; 2]) {
    if (begin, end) == (1.0, 1.0) || frames == 0 {
        return;
    }
    let step = (end - begin) / frames as f32;
    let channels = channels.max(1) as usize;
    for (i, frame) in output.chunks_mut(channels).enumerate() {
        let scale = begin + i as f32 * step;
        frame.iter_mut().for_each(|s| *s *= scale);
    }
}

/// Whether two half-open byte ranges overlap.
fn ranges_overlap(a_start: usize, a_end: usize, b_start: usize, b_end: usize) -> bool {
    a_start < b_end && b_start < a_end
}

/// Submits a block, completing silence synchronously and queuing
/// computed convolutions when offload is enabled.
pub extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command; a shared
    // borrow avoids aliasing the `Status` block polled on other threads.
    let (s, command) = unsafe { (&*stream, &*command) };
    let mut last = s.submit_ticket.lock().unwrap_or_else(|e| e.into_inner());
    let next = last.wrapping_add(1);
    *last = next;
    s.status.submitted.store(next, Ordering::Release);
    let samples = (s.frames * s.channels) as usize;
    let byte_len = samples * size_of::<f32>();
    let input = if s.has_convolver && !command.input.is_null() && !command.output.is_null() {
        if s.asynchronous && s.in_flight.load(Ordering::Acquire) != 0 {
            let start = command.input as usize;
            let end = start.saturating_add(byte_len);
            let mut spins = 0;
            loop {
                let overlaps = s.active_outputs.lock().unwrap_or_else(|e| e.into_inner())
                    .iter().any(|&(_, out_start, out_end)| ranges_overlap(start, end, out_start, out_end));
                if !overlaps {
                    break;
                }
                // The worker finishes without taking submit_ticket. Holding it
                // here keeps later submissions from snapshotting input first.
                if spins < 64 {
                    spins += 1;
                    std::thread::yield_now();
                } else {
                    std::thread::sleep(Duration::from_micros(50));
                }
            }
        }
        let mut block = s.spare.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default();
        // SAFETY: the title's input holds one block. The ticket lock excludes
        // other submissions, and any earlier worker writing it has finished.
        let source = unsafe { std::slice::from_raw_parts(command.input, samples) };
        block.clear();
        block.extend_from_slice(source);
        Some(block)
    } else {
        None
    };
    let job = Job { stream: s, input, output: command.output, gains: command.gains, ticket: next };
    if s.asynchronous {
        if !command.output.is_null() {
            let start = command.output as usize;
            s.active_outputs.lock().unwrap_or_else(|e| e.into_inner())
                .push((next, start, start.saturating_add(byte_len)));
        }
        if s.in_flight.fetch_add(1, Ordering::AcqRel) != 0 && LATE.fetch_add(1, Ordering::Relaxed) < 5 {
            tracing::warn!(stream = s.id, ticket = next, "audio DSP: previous block still running at submission");
        }
        if let Err(job) = workers().submit(s.id as usize, job) {
            while s.in_flight.load(Ordering::Acquire) > 1 {
                std::thread::yield_now();
            }
            run_job(job);
        }
    } else {
        run_job(job);
    }
    drop(last);
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

/// Runs a block and publishes its output and result before its completion ticket.
fn run_job(job: Job) {
    let Job { stream, input, output, gains, ticket } = job;
    // SAFETY: inline callers own the submission turn. Async jobs hold an
    // in-flight count until after their last access to this stream.
    let s = unsafe { &*stream };
    let samples = (s.frames * s.channels) as usize;
    let process = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if output.is_null() {
            return;
        }
        if let Some(inp) = input.as_deref()
            && let Some(convolver) = s.convolver.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
        {
            // SAFETY: the title's output holds one block and input is our copy.
            let out = unsafe { std::slice::from_raw_parts_mut(output, samples) };
            convolver.process(inp, out, gain());
            ramp(out, s.frames, s.channels, gains);
        } else {
            // SAFETY: the title's output holds one block.
            unsafe { std::ptr::write_bytes(output, 0, samples) };
        }
    }));
    let result = if process.is_err() {
        tracing::error!(stream = s.id, ticket, "audio DSP: panic while processing block");
        if !output.is_null() {
            // SAFETY: same output block, after processing has unwound.
            unsafe { std::ptr::write_bytes(output, 0, samples) };
        }
        E_FAIL
    } else {
        S_OK
    };
    if s.asynchronous && !output.is_null() {
        s.active_outputs.lock().unwrap_or_else(|e| e.into_inner()).retain(|&(t, _, _)| t != ticket);
    }
    if let Some(block) = input {
        let mut spare = s.spare.lock().unwrap_or_else(|e| e.into_inner());
        if spare.len() < MAX_SPARE_BUFFERS {
            spare.push(block);
        }
    }
    s.status.result.store(result, Ordering::Relaxed);
    s.status.completed.store(ticket, Ordering::Release);
    if s.asynchronous {
        s.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dsp() -> (Vec<u8>, *mut Dsp) {
        let mut base = vec![0u8; 0x1_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(XDspConnectWithMaximumStreamLimit(base.as_mut_ptr().cast(), 0x1_0000, 24, 8, 1, &mut dsp), S_OK);
        (base, dsp)
    }

    fn test_stream(dsp: *mut Dsp, ir: &[f32], asynchronous: bool) -> (*const Status, *mut Stream) {
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x400,
            channels: 1,
            ir_floats: ir.len() as u32,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        // SAFETY: freshly activated stream, before a command or shared borrow.
        unsafe {
            assert!((*stream).has_convolver);
            (*stream).asynchronous = asynchronous;
        }
        (status, stream)
    }

    fn submit_block(stream: *mut Stream, input: *const f32, output: *mut f32, gains: [f32; 2]) -> u32 {
        let mut ticket = 0;
        let command = Command { gains, input, output, reserved: 0 };
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        ticket
    }

    fn await_ticket(status: &Status, ticket: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while status.completed.load(Ordering::Acquire) != ticket {
            assert!(Instant::now() < deadline, "block {ticket} never completed");
            std::thread::yield_now();
        }
        assert_eq!(status.result.load(Ordering::Relaxed), S_OK);
    }

    #[test]
    fn convolves_on_our_threads_as_at_once() {
        let (_base, dsp) = test_dsp();
        let samples = 0x400;
        let time_ir: Vec<f32> = (0..6 * samples)
            .map(|i| ((i * 37 % 101) as f32 / 101.0 - 0.5) * (-(i as f32) / 1500.0).exp())
            .collect();
        let ir = convolve::layout(&time_ir);
        let outputs = [false, true].map(|on_threads| {
            let (status, stream) = test_stream(dsp, &ir, on_threads);
            // SAFETY: valid until deactivation below.
            let status = unsafe { &*status };
            let mut output = Vec::new();
            for b in 0..40 {
                let mut block: Vec<f32> = (0..samples)
                    .map(|i| {
                        (((i + 13 * b) * 7919 % 211) as f32 / 211.0 - 0.5)
                            * if b % 9 == 4 { 0.0 } else { 1.0 }
                    })
                    .collect();
                let gains = [((b % 3) + 1) as f32 / 3.0, ((b % 2) + 1) as f32 / 2.0];
                let ptr = block.as_mut_ptr();
                let ticket = submit_block(stream, ptr.cast_const(), ptr, gains);
                assert_eq!(ticket, b as u32 + 1);
                await_ticket(status, ticket);
                output.extend(block.into_iter().map(f32::to_bits));
            }
            assert_eq!(XDspDeactivate(stream), S_OK);
            output
        });
        assert!(outputs[0].iter().any(|&v| f32::from_bits(v).abs() > 1e-3));
        assert_eq!(outputs[0], outputs[1]);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn opt_out_env_disables_async_offload() {
        assert!(async_enabled_from(None, None));
        assert!(async_enabled_from(Some("1"), Some("1")));
        assert!(!async_enabled_from(Some("0"), None));
        assert!(!async_enabled_from(Some(" 0 "), Some("1")));
        assert!(!async_enabled_from(None, Some("0")));
        assert!(!async_enabled_from(Some("1"), Some(" 0 ")));
    }

    #[test]
    fn worker_pool_clean_shutdown_drains_and_rejects_after_close() {
        let (_base, dsp) = test_dsp();
        let ir = convolve::layout(&[0.0, 0.5]);
        let (status, stream) = test_stream(dsp, &ir, true);
        // SAFETY: both are valid until deactivation below.
        let (status, s) = unsafe { (&*status, &*stream) };
        let pool = WorkerPool::new(2, 8);
        let mut output = vec![0.0f32; 0x400];
        let output_ptr = output.as_mut_ptr();
        let job = |ticket| {
            s.in_flight.fetch_add(1, Ordering::AcqRel);
            Job { stream, input: Some(vec![1.0; 0x400]), output: output_ptr, gains: [1.0, 1.0], ticket }
        };
        assert!(pool.submit(s.id as usize, job(1)).is_ok());
        pool.shutdown();
        assert_eq!(status.completed.load(Ordering::Acquire), 1);
        assert_eq!(s.in_flight.load(Ordering::Acquire), 0);
        assert!((output[1] - 0.5 * gain()).abs() < 1e-4);

        let returned = pool.submit(s.id as usize, job(2)).expect_err("expected closed pool");
        run_job(returned);
        assert_eq!(status.completed.load(Ordering::Acquire), 2);
        assert_eq!(s.in_flight.load(Ordering::Acquire), 0);
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn late_in_place_overrun_waits_for_overlap_and_allows_disjoint_pipelining() {
        let (_base, dsp) = test_dsp();
        let ir = convolve::layout(&[0.0, 0.0, 0.5]);
        let input: Vec<f32> = (0..0x400).map(|i| ((i % 11) as f32 - 5.0) / 10.0).collect();
        let disjoint = vec![0.25; 0x400];
        let gains = [1.0, 1.0];
        let outputs = [false, true].map(|on_threads| {
            let (status, stream) = test_stream(dsp, &ir, on_threads);
            // SAFETY: both are valid until deactivation below.
            let (status, s) = unsafe { (&*status, &*stream) };
            let mut output = vec![0.0f32; 0x400];
            let mut separate = vec![0.0f32; 0x400];
            let out = output.as_mut_ptr();
            let separate_out = separate.as_mut_ptr();
            if on_threads {
                let stalled = s.convolver.lock().unwrap();
                assert_eq!(submit_block(stream, input.as_ptr(), out, gains), 1);
                let (stream, out, separate_out) = (stream as usize, out as usize, separate_out as usize);
                std::thread::scope(|scope| {
                    let (done, tickets) = std::sync::mpsc::channel();
                    let disjoint = &disjoint;
                    scope.spawn(move || {
                        let stream = stream as *mut Stream;
                        let out = out as *mut f32;
                        let n = submit_block(stream, disjoint.as_ptr(), separate_out as *mut f32, gains);
                        done.send(n).unwrap();
                        let n = submit_block(stream, out.cast_const(), out, gains);
                        done.send(n).unwrap();
                    });
                    let second = tickets.recv_timeout(Duration::from_secs(5));
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while second.is_ok() && status.submitted.load(Ordering::Acquire) != 3 && Instant::now() < deadline {
                        std::thread::yield_now();
                    }
                    let submitted = status.submitted.load(Ordering::Acquire);
                    let before_release = tickets.recv_timeout(Duration::from_millis(30));
                    drop(stalled);
                    assert_eq!(second.unwrap(), 2, "disjoint submission must enqueue while the worker is stalled");
                    assert_eq!(submitted, 3);
                    assert!(matches!(before_release, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
                    assert_eq!(tickets.recv_timeout(Duration::from_secs(5)).unwrap(), 3);
                });
            } else {
                assert_eq!(submit_block(stream, input.as_ptr(), out, gains), 1);
                assert_eq!(submit_block(stream, disjoint.as_ptr(), separate_out, gains), 2);
                assert_eq!(submit_block(stream, out.cast_const(), out, gains), 3);
            }
            await_ticket(status, 3);
            assert_eq!(XDspDeactivate(stream), S_OK);
            (output.into_iter().map(f32::to_bits).collect::<Vec<_>>(), separate.into_iter().map(f32::to_bits).collect::<Vec<_>>())
        });
        assert_eq!(outputs[0], outputs[1]);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        let ir = vec![0f32; 0x800];
        // Stereo convolution with option 2, as the title asks for.
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut output = vec![1f32; 0x800];
        let input = vec![0.5f32; 0x800];
        let command = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        // SAFETY: the stream's status block.
        let (completed, result) = unsafe {
            (
                (*status).completed.load(Ordering::Acquire),
                (*status).result.load(Ordering::Acquire),
            )
        };
        assert_eq!((completed, result), (ticket, S_OK));
        assert!(output.iter().all(|&s| s == 0.0));
        assert_eq!(XDspDeactivate(stream), S_OK);

        // Mono streams refuse stereo options; transforms are mono only.
        let bad = StreamDesc {
            channels: 1,
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &bad, &mut status, &mut stream),
            E_INVALIDARG
        );
        let transform = StreamDesc {
            kind: 2,
            options: 0,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &transform, &mut status, &mut stream),
            S_OK
        );
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn a_mono_convolution_is_computed() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(XDspConnectWithMaximumStreamLimit(base.as_mut_ptr().cast(), 0x10_0000, 24, 0x80, 1, &mut dsp), S_OK);
        // a response of one sample, 0.5, two samples late
        let ir = convolve::layout(&[0.0, 0.0, 0.5]);
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x400,
            channels: 1,
            ir_floats: ir.len() as u32,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let input: Vec<f32> = (0..0x400).map(|i| (i % 7) as f32 / 7.0).collect();
        let mut output = vec![0f32; 0x400];
        let command = Command { gains: [1.0, 1.0], input: input.as_ptr(), output: output.as_mut_ptr(), reserved: 0 };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        for n in 2..0x400 {
            let want = input[n - 2] * 0.5 * gain();
            assert!((output[n] - want).abs() < 1e-4, "sample {n}: {} vs {want}", output[n]);
        }
        // A scale from 1.0 down to 0.0 across the next block.
        let command = Command { gains: [1.0, 0.0], ..command };
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        for n in 0..0x400 {
            let earlier = if n < 2 { input[0x400 - 2 + n] } else { input[n - 2] };
            let want = earlier * 0.5 * gain() * (1.0 - n as f32 / 0x400 as f32);
            // The FFT leaves noise of about 1e-4 across the block boundary.
            assert!((output[n] - want).abs() < 1e-3, "sample {n}: {} vs {want}", output[n]);
        }
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn concurrent_submit_commands_issue_unique_monotonic_tickets() {
        use std::sync::Barrier;

        const THREADS: usize = 8;
        const ITERS: usize = 4_000;
        const TOTAL: u32 = (THREADS * ITERS) as u32;

        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let desc = StreamDesc {
            kind: 2,
            options: 0,
            frames: 0x200,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);

        let stream_addr = stream as usize;
        let start = Barrier::new(THREADS);
        let mut all_tickets = Vec::with_capacity(TOTAL as usize);
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(THREADS);
            for _ in 0..THREADS {
                let start = &start;
                handles.push(scope.spawn(move || {
                    let command = Command {
                        gains: [1.0, 1.0],
                        input: std::ptr::null(),
                        output: std::ptr::null_mut(),
                        reserved: 0,
                    };
                    let mut tickets = Vec::with_capacity(ITERS);
                    start.wait();
                    for _ in 0..ITERS {
                        let mut ticket = 0;
                        let hr =
                            XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket);
                        assert_eq!(hr, S_OK);
                        tickets.push(ticket);
                    }
                    tickets
                }));
            }
            for h in handles {
                all_tickets.extend(h.join().unwrap());
            }
        });

        // SAFETY: `status` stays alive until `XDspDeactivate` below.
        let status = unsafe { &*status };
        assert_eq!(status.submitted.load(Ordering::Acquire), TOTAL);
        assert_eq!(status.completed.load(Ordering::Acquire), TOTAL);
        assert_eq!(status.result.load(Ordering::Acquire), S_OK);

        all_tickets.sort_unstable();
        let expected: Vec<u32> = (1..=TOTAL).collect();
        assert_eq!(all_tickets, expected);

        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn status_poller_observes_monotonic_completion_and_zeroed_output() {
        use std::sync::Barrier;
        use std::sync::atomic::AtomicUsize;

        const SUBMITTERS: usize = 4;
        const ITERS: usize = 2_000;
        const TOTAL: u32 = (SUBMITTERS * ITERS) as u32;
        const FRAMES: usize = 0x200;

        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let desc = StreamDesc {
            kind: 2,
            options: 0,
            frames: FRAMES as u32,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
        };

        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let stream_addr = stream as usize;
        let status_addr = status as usize;
        let start = Barrier::new(SUBMITTERS + 1);
        let finished = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let start_ref = &start;
            let finished_ref = &finished;
            let poller = scope.spawn(move || {
                // SAFETY: `status` stays alive until `XDspDeactivate` after this scope joins.
                let status = unsafe { &*(status_addr as *const Status) };
                let mut prev = 0u32;
                start_ref.wait();
                loop {
                    let c = status.completed.load(Ordering::Acquire);
                    let r = status.result.load(Ordering::Relaxed);
                    let s = status.submitted.load(Ordering::Acquire);
                    assert!(c >= prev, "completed regressed from {prev} to {c}");
                    assert!(s >= c, "completed {c} exceeded submitted {s}");
                    assert_eq!(r, S_OK);
                    prev = c;
                    if finished_ref.load(Ordering::Acquire) == SUBMITTERS {
                        let c = status.completed.load(Ordering::Acquire);
                        let s = status.submitted.load(Ordering::Acquire);
                        assert!(c >= prev, "completed regressed from {prev} to {c}");
                        assert_eq!(c, TOTAL, "lost completed tickets");
                        assert_eq!(s, TOTAL, "lost submitted tickets");
                        break;
                    }
                    std::hint::spin_loop();
                }
            });
            for _ in 0..SUBMITTERS {
                let start_ref = &start;
                let finished_ref = &finished;
                scope.spawn(move || {
                    let mut output = vec![1.0f32; FRAMES];
                    start_ref.wait();
                    for _ in 0..ITERS {
                        output.fill(1.0);
                        let command = Command {
                            gains: [1.0, 1.0],
                            input: std::ptr::null(),
                            output: output.as_mut_ptr(),
                            reserved: 0,
                        };
                        let mut ticket = 0;
                        assert_eq!(
                            XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket),
                            S_OK
                        );
                        assert!(output.iter().all(|&s| s == 0.0));
                    }
                    finished_ref.fetch_add(1, Ordering::Release);
                });
            }
            poller.join().unwrap();
        });
        assert_eq!(XDspDeactivate(stream), S_OK);

        const BLOCKS: usize = 256;
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut buffers: Vec<Vec<f32>> = (0..BLOCKS).map(|_| vec![1.0f32; FRAMES]).collect();
        let ptrs: Vec<usize> = buffers
            .iter_mut()
            .map(|b| b.as_mut_ptr() as usize)
            .collect();
        let stream_addr = stream as usize;
        let status_addr = status as usize;
        let pair_start = Barrier::new(2);
        std::thread::scope(|scope| {
            let pair_start = &pair_start;
            let ptrs = &ptrs;
            let submitter = scope.spawn(move || {
                pair_start.wait();
                for (i, &buf) in ptrs.iter().enumerate() {
                    let command = Command {
                        gains: [1.0, 1.0],
                        input: std::ptr::null(),
                        output: buf as *mut f32,
                        reserved: 0,
                    };
                    let mut ticket = 0;
                    assert_eq!(
                        XDspSubmitCommand(stream_addr as *mut Stream, &command, &mut ticket),
                        S_OK
                    );
                    assert_eq!(ticket, (i + 1) as u32);
                }
            });
            // SAFETY: `status` stays alive until `XDspDeactivate` after this scope joins.
            let status = unsafe { &*(status_addr as *const Status) };
            pair_start.wait();
            let mut checked = 0u32;
            while checked < BLOCKS as u32 {
                let c = status.completed.load(Ordering::Acquire);
                assert!(c >= checked, "completed regressed from {checked} to {c}");
                assert_eq!(status.result.load(Ordering::Relaxed), S_OK);
                while checked < c {
                    let idx = checked as usize;
                    // SAFETY: submitter stopped writing `buffers[idx]` before publishing `c`.
                    let slice =
                        unsafe { std::slice::from_raw_parts(ptrs[idx] as *const f32, FRAMES) };
                    assert!(
                        slice.iter().all(|&s| s == 0.0),
                        "ticket {} output not zeroed when completed reached {c}",
                        idx + 1
                    );
                    checked += 1;
                }
                std::hint::spin_loop();
            }
            submitter.join().unwrap();
        });
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }

    #[test]
    fn status_abi_layout_and_ticket_wraparound() {
        assert_eq!(size_of::<Status>(), 16);
        assert_eq!(align_of::<Status>(), 4);
        assert_eq!(std::mem::offset_of!(Status, submitted), 0);
        assert_eq!(std::mem::offset_of!(Status, completed), 4);
        assert_eq!(std::mem::offset_of!(Status, reserved), 8);
        assert_eq!(std::mem::offset_of!(Status, result), 12);

        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                4,
                2,
                &mut dsp
            ),
            S_OK
        );
        let desc = StreamDesc {
            kind: 2,
            options: 0,
            frames: 0x200,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        // SAFETY: our active stream, no other thread accesses it here.
        *unsafe { &*stream }.submit_ticket.lock().unwrap() = u32::MAX - 1;
        let command = Command {
            gains: [1.0, 1.0],
            input: std::ptr::null(),
            output: std::ptr::null_mut(),
            reserved: 0,
        };
        // SAFETY: `status` stays alive until `XDspDeactivate` below.
        let status = unsafe { &*status };
        for expected in [u32::MAX, 0, 1] {
            let mut ticket = 123;
            assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
            assert_eq!(ticket, expected);
            assert_eq!(status.submitted.load(Ordering::Acquire), expected);
            assert_eq!(status.completed.load(Ordering::Acquire), expected);
            assert_eq!(status.result.load(Ordering::Acquire), S_OK);
        }
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}

/// Sizes and offsets as the console lays them out.
#[cfg(test)]
mod abi {
    use super::*;

    #[test]
    fn layouts_match_the_console() {
        assert_layout!(StreamDesc, 28, {
            kind: 0, options: 4, frames: 8, channels: 12, ir_floats: 16, ir: 20,
        });
        assert_layout!(Status, 16, { submitted: 0, completed: 4, reserved: 8, result: 12 });
        assert_layout!(Command, 32, { gains: 0, input: 8, output: 16, reserved: 24 });
    }
}
