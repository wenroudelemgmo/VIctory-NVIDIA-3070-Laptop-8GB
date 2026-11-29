//! The swap chain's `Present` on a thread and queue of its own (`VICTORY_PRESENT_QUEUE=1`).

use std::sync::{Condvar, Mutex, OnceLock};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, IDXGISwapChain3};
use windows::core::Interface;

/// What the thread copies into the back buffer before it presents (`VICTORY_PRESENT_QUEUE`).
struct Copy {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// What `queue` has run: `at` once this frame's copy has.
    ran: ID3D12Fence,
    /// At `at` once the main queue has drawn the frame into `from`.
    drawn: ID3D12Fence,
    at: u64,
    from: ID3D12Resource,
}

struct Job {
    chain: IDXGISwapChain3,
    tearing: bool,
    frame: u64,
    copy: Option<Copy>,
}
// SAFETY: the swap chain, the queue of its own and that queue's list are used by one
// thread at a time: whoever hands a present over waits for it (`wait`) before using them.
unsafe impl Send for Job {}

#[derive(Default)]
struct State {
    job: Option<Job>,
    busy: bool,
    /// A present that may tear was refused: the rest of the run presents at the next refresh.
    refused: bool,
}

static STATE: (Mutex<Option<State>>, Condvar) = (Mutex::new(None), Condvar::new());

/// `VICTORY_PRESENT_ASIDE=1`, or a queue of the swap chain's own ([`own_queue`]).
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESENT_ASIDE").is_some_and(|v| v == "1")) || own_queue()
}

/// `VICTORY_PRESENT_QUEUE=1`.
pub(super) fn own_queue() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PRESENT_QUEUE").is_some_and(|v| v == "1"))
}

/// Waits until the present handed over last has returned. Whether a present that may tear
/// was refused since the last call.
pub(super) fn wait() -> bool {
    let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let state = s.get_or_insert_with(State::default);
        if !state.busy {
            return std::mem::take(&mut state.refused);
        }
        s = STATE.1.wait(s).unwrap_or_else(|e| e.into_inner());
    }
}

/// Hands a present of `chain` to the thread (after [`wait`]: none is under way).
pub(super) fn hand(chain: IDXGISwapChain3, tearing: bool, frame: u64) {
    hand_job(Job { chain, tearing, frame, copy: None });
}

fn hand_job(job: Job) {
    static STARTED: std::sync::Once = std::sync::Once::new();
    static THREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    STARTED.call_once(|| {
        let made = std::thread::Builder::new().name("victory-present".into()).spawn(run);
        THREAD.store(made.is_ok(), std::sync::atomic::Ordering::Release);
    });
    if !THREAD.load(std::sync::atomic::Ordering::Acquire) {
        present(&job);
        return;
    }
    let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
    let state = s.get_or_insert_with(State::default);
    state.job = Some(job);
    state.busy = true;
    drop(s);
    STATE.1.notify_all();
}

/// The stand-in's bytes into the back buffer, on the swap chain's queue, once the main
/// queue has drawn them.
fn copy_in(chain: &IDXGISwapChain3, c: &Copy) -> windows::core::Result<()> {
    // SAFETY: the queue, its allocator and list are this thread's now; the stand-in is not
    // drawn into again before this present has returned.
    unsafe {
        // (The card waits, not this thread.)
        c.queue.Wait(&c.drawn, c.at)?;
        // The list before this one has run: its allocator can be used again. (No handle:
        // the call returns when the value is reached.)
        if c.at > 1 {
            c.ran.SetEventOnCompletion(c.at - 1, HANDLE::default())?;
        }
        c.allocator.Reset()?;
        c.list.Reset(&c.allocator, None)?;
        let back: ID3D12Resource = chain.GetBuffer(chain.GetCurrentBackBufferIndex())?;
        c.list.ResourceBarrier(&[
            super::transition(&c.from, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_SOURCE),
            super::transition(&back, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        c.list.CopyResource(&back, &c.from);
        c.list.ResourceBarrier(&[
            super::transition(&c.from, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_PRESENT),
            super::transition(&back, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PRESENT),
        ]);
        c.list.Close()?;
        c.queue.ExecuteCommandLists(&[Some(c.list.cast::<ID3D12CommandList>()?)]);
    }
    Ok(())
}

/// The present itself; whether one that may tear was refused (and made again without).
fn present(job: &Job) -> bool {
    if let Some(c) = &job.copy {
        let copied = copy_in(&job.chain, c);
        if let Err(e) = &copied {
            static SAID: std::sync::Once = std::sync::Once::new();
            SAID.call_once(|| tracing::warn!(error = %e, frame = job.frame, "a frame could not be copied to the back buffer on the swap chain's queue (logged once)"));
        }
    }
    // SAFETY: the swap chain's own call, by the one thread that uses it now.
    let shown = unsafe { job.chain.Present(0, if job.tearing { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) }) };
    let mut refused = false;
    if shown.is_err() && job.tearing {
        tracing::warn!(code = %shown, frame = job.frame, "a present shown at once was refused; presenting at the next refresh for the rest of the run");
        // SAFETY: as above.
        let _ = unsafe { job.chain.Present(0, DXGI_PRESENT(0)) };
        refused = true;
    } else if shown.is_err() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::warn!(code = %shown, frame = job.frame, "a present was refused (logged once)"));
    }
    if let Some(c) = &job.copy {
        // SAFETY: the queue's own fence; the copy and the present are before it.
        let _ = unsafe { c.queue.Signal(&c.ran, c.at) };
    }
    refused
}

fn run() {
    crate::cores::keep_on_fast_cores("victory-present");
    loop {
        let job = {
            let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = s.get_or_insert_with(State::default).job.take() {
                    break job;
                }
                s = STATE.1.wait(s).unwrap_or_else(|e| e.into_inner());
            }
        };
        let refused = {
            let _showing = crate::timeline::span("the host's Present, on its own thread");
            present(&job)
        };
        drop(job);
        let mut s = STATE.0.lock().unwrap_or_else(|e| e.into_inner());
        let state = s.get_or_insert_with(State::default);
        state.busy = false;
        state.refused |= refused;
        drop(s);
        STATE.1.notify_all();
    }
}

/// The swap chain's own queue, and the textures frames are drawn into in place of its back
/// buffers (`VICTORY_PRESENT_QUEUE=1`).
pub(super) struct Own {
    pub(super) queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    ran: ID3D12Fence,
    drawn: ID3D12Fence,
    at: u64,
    /// Two, taken in turn: the one a present is copying from is not the one drawn into.
    stand_ins: Vec<ID3D12Resource>,
    made_for: (u32, u32, DXGI_FORMAT),
    turn: usize,
}

impl Own {
    pub(super) fn new(device: &ID3D12Device) -> windows::core::Result<Own> {
        // SAFETY: plain object creation.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            Ok(Own {
                queue,
                allocator,
                list,
                ran: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                drawn: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                at: 0,
                stand_ins: Vec::new(),
                made_for: (0, 0, DXGI_FORMAT(0)),
                turn: 0,
            })
        }
    }

    /// The texture this frame is drawn into (after [`wait`]), in the state a back buffer
    /// has between presents.
    pub(super) fn stand_in(&mut self, device: &ID3D12Device, width: u32, height: u32, format: DXGI_FORMAT) -> Option<ID3D12Resource> {
        if self.made_for != (width, height, format) || self.stand_ins.len() != 2 {
            self.stand_ins.clear();
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                Width: u64::from(width),
                Height: height,
                DepthOrArraySize: 1,
                MipLevels: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
                ..Default::default()
            };
            for _ in 0..2 {
                let mut made: Option<ID3D12Resource> = None;
                // SAFETY: a description of ours and a place for the answer.
                let done = unsafe {
                    device.CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_PRESENT,
                        None,
                        &mut made,
                    )
                };
                match (done, made) {
                    (Ok(()), Some(texture)) => self.stand_ins.push(texture),
                    (e, _) => {
                        tracing::warn!(error = ?e.err(), width, height, format = format.0, "no stand-in for the back buffer");
                        self.stand_ins.clear();
                        return None;
                    }
                }
            }
            self.made_for = (width, height, format);
            tracing::info!(width, height, format = format.0, "the swap chain has a queue of its own: frames are drawn into stand-ins and copied to it there (VICTORY_PRESENT_QUEUE=1)");
        }
        self.turn = (self.turn + 1) % 2;
        Some(self.stand_ins[self.turn].clone())
    }

    /// The frame's stand-in `from` has been sent to `main` to be drawn: when it is, it is
    /// copied to `chain`'s back buffer and presented, by the thread.
    pub(super) fn hand(&mut self, main: &ID3D12CommandQueue, chain: &IDXGISwapChain3, from: &ID3D12Resource, tearing: bool, frame: u64) {
        self.at += 1;
        // SAFETY: a fence of ours, after the frame's lists on the main queue.
        let _ = unsafe { main.Signal(&self.drawn, self.at) };
        hand_job(Job {
            chain: chain.clone(),
            tearing,
            frame,
            copy: Some(Copy {
                queue: self.queue.clone(),
                allocator: self.allocator.clone(),
                list: self.list.clone(),
                ran: self.ran.clone(),
                drawn: self.drawn.clone(),
                at: self.at,
                from: from.clone(),
            }),
        });
    }
}
