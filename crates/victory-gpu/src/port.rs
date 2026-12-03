//! Renderer port #1: the title's 32-bit graphics heap as the card's own
//! memory (`VICTORY_PORT_CONSTANTS`, off by default).
//!
//! What the title does (game_scarlett_master.exe, the routine at image
//! +0x1e86440, reached at its start): one `XMemVirtualAlloc` of the five
//! sizes it is given together (kind 0x42000: a reservation of 64 KiB
//! pages, flags 7: graphics memory below 4 GiB, 185 MB at 0x34310000 in
//! every run so far), split into five placeholders (`VirtualFree` with
//! `MEM_PRESERVE_PLACEHOLDER`), each turned into graphics memory of its own
//! protection (`XMemVirtualAlloc`, kind 0x20406000, flags 0x27); then ONE
//! `XMemAllocatePhysicalPages` for all their pages and five
//! `XMemMapPhysicalPages`, in order, each from the next page of that one
//! array. `xmem` makes one section of all the pages, so the whole
//! reservation is one stretch of one section: views that follow one
//! another in memory and in the section alike. The title's 174 MB buffer at
//! 0x34e10000 (where its ring of constants lies, and what the skinning
//! passes write through one view of all of it) is in it; it is never
//! tile-mapped (`CopyPageMappings` maps the GPU heap's pages, not these).
//!
//! What the layer did with it: a host copy in the card's memory, the title's
//! writes found and sent up (17 MB a frame in ~600 pieces), what shaders
//! wrote fetched back and merged, and every constant buffer read out of it
//! (~6,000 fills a frame) either waited for flights or done on the card
//! from the copy.
//!
//! What is done here instead: the stretch is mapped once more, at an
//! address of ours (a view of the same section: the same physical pages),
//! and opened as a host heap there (`OpenExistingHeapFromAddress1`); title
//! buffers and windows of title memory in it are buffers placed in that
//! heap ([`crate::shadow::Shadow`]'s in-place form): the card reads and
//! writes the title's bytes where the title wrote them. Nothing is tracked,
//! sent up, fetched back or compared for it, and no compare or hash pass
//! of ours ever runs over it (they are for copies in the card's memory:
//! one such pass over memory shared with the PC removed the device on
//! another tree). No tile mapping is ever made into this heap (that removes
//! the device).
//!
//! Why our own view: a heap opened from an address holds the pages it was
//! opened on: the title could not unmap, decommit or protect them while it
//! stands. Opened on our view, the title's own views stay free to change: a
//! section page's commit is shared by its views and survives unmapping one of
//! them, and the test reprotects a title view and unmaps another under the
//! heap while the placed buffer still reads the section's pages. When the
//! title maps other pages at such an address, what is in place there is let go
//! (`crate::inplace::title_memory_freeing`) and the region forgotten; our view
//! itself goes when its last placed buffer and heap do (`SectionView`).
//!
//! What it assumes: the CPU steps of ours that read this memory at
//! submission (fills of constant buffers, the title's buffer copies done on
//! the CPU) read what the title's CPU wrote, not what a submission still in
//! the air writes there: in place nothing tells the flights' writes, so
//! nothing waits for them. The title's constants are its CPU's; how many
//! such steps there are is on the frame-rate line ([`log`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Graphics::Direct3D12::*;
use windows_sys::Win32::System::Memory as mem;

use crate::inplace::{Placed, cover, native_stretch};

const K64: u64 = 64 << 10;

/// The ported memory lies below this: the title's graphics memory for
/// 32-bit addresses, which only that heap is.
const LOW: u64 = 1 << 32;

/// The most bytes of one region: its pages are locked into the PC's memory
/// while the heap stands.
const MOST: u64 = 512 << 20;

/// `VICTORY_PORT_CONSTANTS`: `1` turns renderer port #1 on (title buffers
/// and windows of title memory in the title's 32-bit graphics memory, view
/// memory that is one stretch of a section, used in place); unset or
/// anything else: off, everything as before.
fn parse_mode(raw: Option<&str>) -> Option<bool> {
    match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("1" | "true" | "on") => Some(true),
        Some("0" | "false" | "off") => Some(false),
        _ => None,
    }
}

fn is_ampere_adapter_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("rtx 30") || lower.contains("cmp ") || lower.contains("a100") || lower.contains("a40") || lower.contains("a6000") || lower.contains("a10") {
        return true;
    }
    if lower.contains("nvidia") {
        for token in ["ga102", "ga103", "ga104", "ga106", "ga107"] {
            if lower.contains(token) {
                return true;
            }
        }
    }
    false
}

fn resolve_port_mode(raw: Option<&str>, adapter_name: Option<&str>) -> bool {
    match parse_mode(raw) {
        Some(explicit) => explicit,
        None => !adapter_name.is_some_and(is_ampere_adapter_name),
    }
}

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Read once, here: the switch of renderer port #1.
    *ON.get_or_init(|| {
        let raw = std::env::var("VICTORY_PORT_CONSTANTS").ok();
        let adapter_name = victory_shader::emit::host::hardware_adapter().map(|(_, name, _)| name);
        resolve_port_mode(raw.as_deref(), adapter_name.as_deref())
    })
}

/// A stretch of title memory opened as a heap through a view of ours.
struct Region {
    start: u64,
    end: u64,
    /// The section the stretch is a run of (the runtime's handle number, for a section close).
    section: usize,
    heap: ID3D12Heap,
    /// Our own view of the stretch; the heap was opened on it and every placed buffer keeps it
    /// alive, so the title's own views of the same pages stay free to change.
    view: Option<std::sync::Arc<crate::inplace::SectionView>>,
    l0: bool,
    _whole: Option<ID3D12Resource>,
}

// SAFETY: D3D12 heaps are free-threaded.
unsafe impl Send for Region {}

static REGIONS: Mutex<Vec<Region>> = Mutex::new(Vec::new());

/// The lowest start and highest end of every region (both 0: none), for a
/// quick look on the paths that run thousands of times a frame.
static BOUNDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the start: regions opened, their bytes; title buffers and windows
/// placed; refused because the memory is not one stretch of a section,
/// not committed, refused by the host; regions forgotten because the title
/// mapped other pages there. Then, since the last line: fills read out of
/// ported memory on the CPU, their bytes, buffer copies on the CPU that
/// touch it, their bytes.
static STATS: [AtomicU64; 13] = [const { AtomicU64::new(0) }; 13];

/// Whether `[at, at + len)` may be ported: in the title's 32-bit graphics
/// memory.
pub(crate) fn wanted(at: u64, len: u64) -> bool {
    on() && at.checked_add(len).is_some_and(|end| end <= LOW && len > 0) || len > 0 && crate::heap_twin::contains(at, len)
}

/// Title memory `[start, start + len)` in place, if [`wanted`] and the
/// memory is one stretch of a section: a buffer placed in the region's
/// heap. `None` leaves the caller to do what it did before.
pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    if !wanted(start, len) {
        return None;
    }
    let host = crate::host::host()?;
    match place_in(&host.device, start, len) {
        Ok(placed) => {
            crate::inplace::counted(window, len);
            let n = STATS[2].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 32 || n.is_power_of_two() {
                tracing::info!(
                    start = format_args!("{start:#x}"),
                    len,
                    window,
                    "renderer port 1: title memory in place, read and written by the card where the title has it"
                );
            }
            Some(placed)
        }
        Err((at, why)) => {
            let reason = match at {
                3 | 4 => crate::residency::NoDirect::NotOpenable,
                5 | 6 => crate::residency::NoDirect::HostRefused,
                _ => crate::residency::NoDirect::HostUnavailable,
            };
            crate::residency::direct_refused(len, reason);
            let n = STATS[at].fetch_add(1, Ordering::Relaxed) + 1;
            if n <= 8 || n.is_power_of_two() {
                tracing::warn!(start = format_args!("{start:#x}"), len, window, why, "renderer port 1: title memory not in place, a copy as before");
            }
            None
        }
    }
}

/// [`place_for`]'s work: the region holding the pages of `[start, start +
/// len)`, opened if none does, and a buffer placed in it. `Err` with the
/// statistic to count and why.
pub(crate) fn place_in(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, (usize, String)> {
    let at = start & !(K64 - 1);
    let end = (start + len.max(1)).next_multiple_of(K64);
    if crate::heap_twin::contains(at, end - at) {
        return crate::heap_twin::place(device, at, end, start).map_err(|e| (6, format!("no buffer placed in the heap's twin: {e}")));
    }
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let i = match regions.iter().position(|r| r.start <= at && end <= r.end) {
        Some(i) => i,
        None => {
            let region = open_region(device, at, end)?;
            regions.push(region);
            let n = regions.len() - 1;
            let r = &regions[n];
            STATS[0].fetch_add(1, Ordering::Relaxed);
            STATS[1].fetch_add(r.end - r.start, Ordering::Relaxed);
            bounds(&regions);
            n
        }
    };
    let region = &regions[i];
    let offset = at - region.start;
    let buffer = if region.l0 {
        place_l0(device, &region.heap, offset, end - at)
    } else {
        crate::inplace::place(device, &region.heap, offset, end - at)
    }
    .map_err(|e| (6, format!("no buffer placed in the region: {e}")))?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed { buffer, heap: region.heap.clone(), gpu, bias: start - at, keep: region.view.clone() })
}

/// Opens the stretch around `[at, end)` (64 KiB aligned) as a heap through
/// a view of ours of the same pages.
fn open_region(device: &ID3D12Device, at: u64, end: u64) -> Result<Region, (usize, String)> {
    let Some(stretch) = native_stretch(at as usize, (end - at) as usize) else {
        return Err((3, format!("not one native-import-eligible stretch of a section: {:?}", cover(at as usize, (end - at) as usize))));
    };
    // The whole stretch, kept to what may be ported: the next buffer in it
    // finds the region made.
    let (mut first, mut bytes, mut offset) = (stretch.first as u64, stretch.bytes as u64, stretch.offset);
    if first < LOW && first + bytes > LOW {
        bytes = LOW.saturating_sub(first);
    }
    if bytes > MOST {
        // Only what was asked for.
        offset += at - first;
        (first, bytes) = (at, end - at);
    }
    if bytes > MOST {
        return Err((3, format!("{bytes:#x} bytes, over the most of a region")));
    }
    if first > at || first + bytes < end || offset % K64 != 0 {
        return Err((3, format!("the stretch {first:#x}+{bytes:#x} does not hold it")));
    }
    let section = stretch.section as usize;
    // Our own view of the stretch (a view of the section the runtime made; its handle stays open
    // while the title has a view of it). The view is unmapped when the last placed buffer that
    // holds it goes, not before.
    let Some(view) = crate::inplace::SectionView::map(section, offset, bytes as usize) else {
        return Err((5, format!("no view of the stretch: {bytes:#x} bytes at offset {offset:#x}")));
    };
    if !crate::inplace::committed(view.base(), bytes as usize) {
        return Err((4, "pages of the stretch are not committed".to_owned()));
    }
    match crate::inplace::open(device, crate::inplace::From::Part(view.base(), bytes as usize)) {
        Ok(heap) => {
            tracing::info!(
                start = format_args!("{first:#x}"),
                bytes,
                section = format_args!("{:p}", stretch.section),
                offset = format_args!("{offset:#x}"),
                view = format_args!("{:#x}", view.base()),
                "renderer port 1: a stretch of the title's graphics memory opened as a host heap through a view of ours"
            );
            Ok(Region { start: first, end: first + bytes, section, heap, view: Some(view), l0: false, _whole: None })
        }
        Err(e) => Err((5, format!("refused by the host: {e}"))),
    }
}

fn bounds(regions: &[Region]) {
    let lo = regions.iter().map(|r| r.start).min().unwrap_or(0);
    let hi = regions.iter().map(|r| r.end).max().unwrap_or(0);
    BOUNDS[0].store(lo, Ordering::Relaxed);
    BOUNDS[1].store(hi, Ordering::Relaxed);
}

/// A buffer of `size` bytes at `offset` of a driver L0 heap ([`port_l0_make`]),
/// which shaders may read and write: as [`crate::inplace::place`], without
/// the cross-adapter flag (the heap is not shared).
fn place_l0(device: &ID3D12Device, heap: &ID3D12Heap, offset: u64, size: u64) -> windows::core::Result<ID3D12Resource> {
    let mut placed: Option<ID3D12Resource> = None;
    // SAFETY: plain creation in a live heap.
    unsafe { device.CreatePlacedResource(heap, offset, &l0_buffer_desc(size), D3D12_RESOURCE_STATE_COMMON, None, &mut placed)? };
    placed.ok_or_else(windows::core::Error::empty)
}

fn l0_buffer_desc(size: u64) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    }
}

fn l0_asked() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("VICTORY_PORT_CONSTANTS").is_some_and(|v| v == "1")
            && std::env::var_os("VICTORY_PORT_L0").is_some_and(|v| v == "1")
    })
}

/// For `VICTORY_PORT_L0` (xmem asks before it takes its locks): the host
/// device is made and the maker thread started ([`maker`]), so that
/// [`port_l0_make`] finds both and starts no thread under those locks.
pub fn port_l0_ready() -> bool {
    l0_asked() && crate::host::host().is_some() && !crate::heap_twin::active() && maker().is_some()
}

/// Reserves every free stretch that `len` bytes fit in, outside `[hole,
/// hole + len)`, so that the driver's next mapping of `len` bytes can only
/// go to the hole (XCL's `groom`): stretches of `len.min(1 GiB)` or more,
/// less room for the driver's own small mappings at the start of each
/// (`min(256 MiB, len / 2)`), but none in the stretch that holds the hole
/// (room there, next to the hole, would let the mapping start below it).
/// Returns the reservations made.
///
/// `whole`: false, only what lies below the hole (stretches that start
/// below it, cut at it): Windows places a mapping with no address asked
/// at the lowest free stretch it fits in, so that is enough when the
/// driver maps bottom-up, and it leaves the space above the hole (and the
/// rest of the 32-bit space) free. True, all of the address space, for a
/// driver that maps elsewhere ([`port_l0_make`] tries that second).
/// Either way the reservations stand only while the heap is made, with
/// the process's other threads held still ([`Still`]): nothing else of
/// ours or the title's asks for address space meanwhile, but for the
/// driver's own threads and the case where the driver takes longer than
/// [`L0_STILL`] (then big allocations of other threads may fail for the
/// rest of the call).
///
/// # Safety
/// Reserves address space of the process; [`ungroom`] gives it back.
unsafe fn groom(hole: usize, len: usize, whole: bool) -> Vec<usize> {
    let (min_region, headroom) = (len.min(1 << 30), (256usize << 20).min(len / 2) & !0xFFFF);
    let (top, mut a, mut got) = (0x7FFF_FFFE_0000usize, 0x1_0000usize, Vec::new());
    while a < top {
        // SAFETY: plain data filled in by the query.
        let mut m: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: a valid out pointer of the right size.
        if unsafe { mem::VirtualQuery(a as *const _, &mut m, size_of_val(&m)) } == 0 {
            break;
        }
        let (base, end) = (m.BaseAddress as usize, (m.BaseAddress as usize).saturating_add(m.RegionSize).min(top));
        if end <= a || (!whole && base >= hole) {
            break;
        }
        a = end;
        if m.State != mem::MEM_FREE || m.RegionSize < min_region {
            continue;
        }
        let holds = base <= hole && hole + len <= end;
        let s = ((base + 0xFFFF) & !0xFFFF).saturating_add(if holds { 0 } else { headroom });
        let above = if whole { (s.max(hole + len), end) } else { (0, 0) };
        for (s, e) in [(s, end.min(hole)), above] {
            let mut s = s;
            while s < e {
                let n = (e - s).min(1 << 40);
                // SAFETY: a reservation of free address space.
                let p = unsafe { mem::VirtualAlloc(s as *const _, n, mem::MEM_RESERVE, mem::PAGE_NOACCESS) };
                if !p.is_null() {
                    got.push(p as usize);
                }
                s += n;
            }
        }
    }
    got
}

/// # Safety
/// `got` are [`groom`]'s reservations.
unsafe fn ungroom(got: Vec<usize>) {
    for p in got {
        // SAFETY: our own reservation.
        unsafe { mem::VirtualFree(p as *mut _, 0, mem::MEM_RELEASE) };
    }
}

/// A CUSTOM write-back L0 heap of `len` bytes, write-watched, and a buffer
/// over all of it mapped for the CPU: where the driver mapped it.
fn l0_heap(device: &ID3D12Device, len: usize) -> Result<(ID3D12Heap, ID3D12Resource, usize), String> {
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: len as u64,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        },
        Alignment: K64,
        // Write-watched, as the title's memory is: what its CPU writes
        // there is found the way it was.
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | D3D12_HEAP_FLAG_ALLOW_WRITE_WATCH,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    unsafe { device.CreateHeap(&desc, &mut heap) }.map_err(|e| format!("CreateHeap (CUSTOM, write-back, L0, write-watched): {e}"))?;
    let heap = heap.ok_or("CreateHeap gave no heap")?;
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: plain creation in a live heap.
    unsafe { device.CreatePlacedResource(&heap, 0, &l0_buffer_desc(len as u64), D3D12_RESOURCE_STATE_COMMON, None, &mut buffer) }
        .map_err(|e| format!("CreatePlacedResource: {e}"))?;
    let buffer = buffer.ok_or("CreatePlacedResource gave no buffer")?;
    let mut p: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: a live buffer in a CPU-visible heap; nothing read.
    unsafe { buffer.Map(0, Some(&D3D12_RANGE::default()), Some(&mut p)) }.map_err(|e| format!("Map: {e}"))?;
    Ok((heap, buffer, p as usize))
}

/// How long [`port_l0_make`] holds the process's other threads still
/// while the driver makes the heap. Past it they run again (a thread held
/// still may hold a lock the driver waits for: the process heap's, the
/// loader's, the driver's own), and are held again only for the filling.
const L0_STILL: std::time::Duration = std::time::Duration::from_secs(2);

/// The other threads of the process, held still (`SuspendThread`) while
/// the title's 32-bit graphics heap is made again: from before the driver
/// maps the heap (its pages are zeros at the title's addresses from then
/// on) until the caller has copied the title's bytes in. A thread of the
/// title (or ours, reading title memory) would otherwise read zeros there,
/// or write bytes that the copy then puts the old ones over.
///
/// All handles are opened (and the list made) before any thread is held:
/// while they are, the thread that holds them neither allocates nor logs
/// nor locks anything another thread may hold. Threads started after the
/// list was made are not held (none is expected: the title is mapping its
/// memory, under the caller's locks).
struct Still {
    /// Handle, and whether it is held now.
    threads: Vec<(windows_sys::Win32::Foundation::HANDLE, bool)>,
}

impl Still {
    /// The process's threads but the caller's and `also`'s, opened.
    fn open(also: u32) -> Self {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
        };
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcessId, GetCurrentThreadId, OpenThread, THREAD_SUSPEND_RESUME,
        };
        let mut threads = Vec::with_capacity(256);
        // SAFETY: plain queries and a snapshot of this process's threads.
        let (me, process, snapshot) =
            unsafe { (GetCurrentThreadId(), GetCurrentProcessId(), CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0)) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Self { threads };
        }
        // SAFETY: zeroed is a valid THREADENTRY32; its size is set before use.
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        // SAFETY: `snapshot` is open; `entry` is sized.
        let mut more = unsafe { Thread32First(snapshot, &mut entry) } != 0;
        while more {
            let id = entry.th32ThreadID;
            if entry.th32OwnerProcessID == process && id != me && id != also {
                // SAFETY: a thread of our own process.
                let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, id) };
                if !handle.is_null() {
                    threads.push((handle, false));
                }
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
        }
        // SAFETY: we opened it.
        unsafe { CloseHandle(snapshot) };
        Self { threads }
    }

    /// Holds them still: how many are. Allocates nothing.
    fn hold(&mut self) -> usize {
        let mut n = 0;
        for (handle, held) in &mut self.threads {
            // SAFETY: an open handle to another thread of this process.
            if !*held && unsafe { windows_sys::Win32::System::Threading::SuspendThread(*handle) } != u32::MAX {
                *held = true;
            }
            n += usize::from(*held);
        }
        n
    }

    /// Lets them run again. Allocates nothing.
    fn release(&mut self) {
        for (handle, held) in &mut self.threads {
            if std::mem::take(held) {
                // SAFETY: a thread `hold` suspended.
                unsafe { windows_sys::Win32::System::Threading::ResumeThread(*handle) };
            }
        }
    }
}

impl Drop for Still {
    fn drop(&mut self) {
        self.release();
        for (handle, _) in &self.threads {
            // SAFETY: opened in `Still::open`.
            unsafe { windows_sys::Win32::Foundation::CloseHandle(*handle) };
        }
    }
}

/// What [`port_l0_make`] did, for the caller's log.
pub struct L0Made {
    /// The reservations [`groom`] took the last time.
    pub reservations: usize,
    /// Whether the first, smaller groom (below the hole only) was not
    /// enough and all of the address space was reserved.
    pub whole: bool,
    /// The other threads of the process held still.
    pub suspended: usize,
    /// How long they were held still, in microseconds (both times, when
    /// `late`).
    pub held_us: u64,
    /// The driver took longer than [`L0_STILL`]: the threads ran again
    /// before the heap was filled, and may have read its zeros or written
    /// bytes that the filling then put the old ones over.
    pub late: bool,
}

/// Heap, buffer, where the driver mapped it, reservations, whether all of
/// the address space was groomed.
type L0Parts = (ID3D12Heap, ID3D12Resource, usize, usize, bool);

/// What the maker thread ([`maker`]) is at.
enum Stage {
    /// Waiting for [`Stage::Go`].
    Idle,
    /// Make the heap at `[base, base + len)` ([`l0_heap_at`]).
    Go(usize, usize),
    Done(Result<L0Parts, String>),
}

/// The job of the maker thread, and its wake-ups (both ways).
static JOB: (Mutex<Stage>, std::sync::Condvar) = (Mutex::new(Stage::Idle), std::sync::Condvar::new());

/// The maker thread's id (`None`: it could not be started).
static MAKER: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();

/// The thread [`port_l0_make`] has the driver make the heap on, started
/// once by [`port_l0_ready`] and never ending: a thread's start and end
/// run the DLLs' thread attach and detach, which may come into xmem, so
/// none starts or ends while xmem holds its locks for the remake. Its id.
fn maker() -> Option<u32> {
    *MAKER.get_or_init(|| {
        use std::sync::PoisonError;
        let (tx, rx) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new().name("victory-l0-maker".into()).spawn(move || {
            // SAFETY: a plain query.
            let _ = tx.send(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() });
            drop(tx);
            let (lock, wake) = &JOB;
            loop {
                let at = wake
                    .wait_while(lock.lock().unwrap_or_else(PoisonError::into_inner), |at| !matches!(at, Stage::Go(..)))
                    .unwrap_or_else(PoisonError::into_inner);
                let Stage::Go(base, len) = *at else { continue };
                drop(at);
                let made = std::panic::catch_unwind(|| match crate::host::host_made() {
                    Some(host) => l0_heap_at(&host.device, base, len),
                    None => Err("no host device".to_owned()),
                })
                .unwrap_or_else(|_| Err("the making of the driver heap panicked".to_owned()));
                *lock.lock().unwrap_or_else(PoisonError::into_inner) = Stage::Done(made);
                wake.notify_all();
            }
        });
        match started {
            Ok(_) => rx.recv().ok(),
            Err(e) => {
                tracing::warn!(error = %e, "renderer port 1 (VICTORY_PORT_L0): no thread to make the driver heap on");
                None
            }
        }
    })
}

/// The heap made with all of the address space groomed, as in 003875c8a:
/// the NVIDIA driver maps top-down, so grooming only below `base` first
/// always lands elsewhere, and the second try then lost the hole to the
/// driver's own reuse of what the first let go (p78b: 3 of 3 runs fell
/// back to imported memory). `VICTORY_PORT_L0_BELOW=1` brings back the
/// below-first try for a bottom-up driver.
fn l0_heap_at(device: &ID3D12Device, base: usize, len: usize) -> Result<L0Parts, String> {
    let mut last = Err("no try".to_owned());
    let below_first = std::env::var("VICTORY_PORT_L0_BELOW").is_ok_and(|v| v == "1");
    let tries: &[bool] = if below_first { &[false, true] } else { &[true] };
    for &whole in tries {
        // SAFETY: reservations of free address space, given back below.
        let groomed = unsafe { groom(base, len, whole) };
        let reservations = groomed.len();
        let made = l0_heap(device, len);
        // SAFETY: the reservations above.
        unsafe { ungroom(groomed) };
        let (heap, buffer, p) = made?;
        if p == base || whole {
            return Ok((heap, buffer, p, reservations, whole));
        }
        // Elsewhere: let go (the driver's mapping there with it).
        // SAFETY: the buffer mapped by `l0_heap`.
        unsafe { buffer.Unmap(0, None) };
        drop((buffer, heap));
        last = Err(format!("the driver mapped the heap at {p:#x}, not at {base:#x}"));
    }
    last
}

/// `VICTORY_PORT_L0=1`: `[base, base + len)`, which the caller has just
/// released (the title's 32-bit graphics heap, its views unmapped), made a
/// driver CUSTOM write-back L0 heap mapped at the same addresses (XCL's
/// `remake`: the other free stretches it would fit in reserved meanwhile,
/// [`groom`]), write-watched, and opened as the region of renderer port 1
/// there.
///
/// The heap is made on the maker thread ([`maker`], started by
/// [`port_l0_ready`]: none is started here) while all the other threads of
/// the process are held still ([`Still`]), and `fill` (the caller's copy of
/// the title's bytes into the heap at `base`) runs before they run again:
/// no thread sees the heap's zeros or writes where the copy goes. `fill`
/// runs with the threads held still: it must not allocate, log or lock.
/// It runs only when the heap is at `base`. If the driver takes longer
/// than [`L0_STILL`], the threads run again meanwhile (it may wait for one
/// of them) and are held again for `fill` ([`L0Made::late`]).
///
/// `Ok`: what it took. `Err`: the addresses are free again (the heap is let
/// go, `fill` did not run), and why.
pub fn port_l0_make(base: usize, len: usize, fill: impl FnOnce()) -> Result<L0Made, String> {
    use std::sync::PoisonError;
    if !l0_asked() || crate::heap_twin::active() {
        return Err("the L0 port is off or a private heap twin is active".to_owned());
    }
    let watched = || {
        let (mut one, mut n, mut page) = ([std::ptr::null_mut::<std::ffi::c_void>(); 1], 1usize, 0u32);
        // SAFETY: out pointers of the right sizes; asks without resetting.
        unsafe { mem::GetWriteWatch(0, base as *const _, len, one.as_mut_ptr(), &mut n, &mut page) == 0 }
    };
    let id = MAKER.get().copied().flatten().ok_or("the maker thread was not started (port_l0_ready)")?;
    let (lock, wake) = &JOB;
    if !matches!(*lock.lock().unwrap_or_else(PoisonError::into_inner), Stage::Idle) {
        return Err("the maker thread is busy".to_owned());
    }
    // Opened (and allocated) before any thread is held.
    let mut still = Still::open(id);
    // From here until `release`: nothing allocated, logged or locked but
    // `JOB` (which the maker holds for a moment only).
    let held = std::time::Instant::now();
    let suspended = still.hold();
    let mut at = lock.lock().unwrap_or_else(PoisonError::into_inner);
    *at = Stage::Go(base, len);
    wake.notify_all();
    let (mut at, waited) = wake
        .wait_timeout_while(at, L0_STILL, |at| !matches!(at, Stage::Done(_)))
        .unwrap_or_else(PoisonError::into_inner);
    let late = waited.timed_out() && !matches!(*at, Stage::Done(_));
    let mut held_us = 0;
    if late {
        // The driver may wait for a thread held still: let them run.
        still.release();
        held_us += held.elapsed().as_micros() as u64;
        at = wake.wait_while(at, |at| !matches!(at, Stage::Done(_))).unwrap_or_else(PoisonError::into_inner);
    }
    let Stage::Done(made) = std::mem::replace(&mut *at, Stage::Idle) else {
        unreachable!("the maker is done")
    };
    drop(at);
    let again = std::time::Instant::now();
    let at_base = matches!(&made, Ok((_, _, p, _, _)) if *p == base);
    if at_base && late {
        still.hold();
    }
    let ready = at_base && watched();
    if ready {
        fill();
    }
    still.release();
    held_us += (if late { again } else { held }).elapsed().as_micros() as u64;
    // The handles, closed now that the threads run again.
    drop(still);
    let (heap, buffer, p, reservations, whole) = made?;
    if !ready {
        // SAFETY: the buffer mapped above.
        unsafe { buffer.Unmap(0, None) };
        drop((buffer, heap));
        return Err(if p == base {
            "GetWriteWatch cannot read the heap's mapping".to_owned()
        } else {
            format!("the driver mapped the heap at {p:#x}, not at {base:#x} ({reservations} reservations, all of the address space groomed)")
        });
    }
    // New memory at the addresses, before it is a region (whatever was in
    // place there is let go, and the region stays).
    crate::watch::title_memory_remapped(base, len);
    crate::watch::title_memory_allocated(base, len);
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    regions.retain(|r| r.end <= base as u64 || r.start >= (base + len) as u64);
    regions.push(Region { start: base as u64, end: (base + len) as u64, section: 0, heap, view: None, l0: true, _whole: Some(buffer) });
    STATS[0].fetch_add(1, Ordering::Relaxed);
    STATS[1].fetch_add(len as u64, Ordering::Relaxed);
    bounds(&regions);
    Ok(L0Made { reservations, whole, suspended, held_us, late })
}

/// The title maps other pages at `[at, at + len)`: the regions over it are
/// forgotten (what is placed in them is let go by the caller).
pub(crate) fn forget(at: usize, len: usize) {
    let (at, end) = (at as u64, (at as u64).saturating_add(len as u64));
    if BOUNDS[1].load(Ordering::Relaxed) <= at || BOUNDS[0].load(Ordering::Relaxed) >= end {
        return;
    }
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let before = regions.len();
    regions.retain(|r| r.l0 || r.end <= at || r.start >= end);
    STATS[7].fetch_add((before - regions.len()) as u64, Ordering::Relaxed);
    bounds(&regions);
}

/// Whether any region is ported at all (a quick look).
pub(crate) fn holds_any() -> bool {
    BOUNDS[1].load(Ordering::Relaxed) != 0
}

/// The runtime let go of `section`: the regions over it are forgotten, so no heap or view of
/// ours outlives the section it came from. What is placed there is let go by the caller
/// (`crate::inplace::title_memory_section_gone`).
pub(crate) fn section_gone(section: usize) {
    let mut regions = REGIONS.lock().unwrap_or_else(|e| e.into_inner());
    let before = regions.len();
    regions.retain(|r| r.section != section);
    STATS[7].fetch_add((before - regions.len()) as u64, Ordering::Relaxed);
    bounds(&regions);
}
/// Whether `[at, at + len)` touches ported memory (a quick look).
fn touches(at: usize, len: usize) -> bool {
    let hi = BOUNDS[1].load(Ordering::Relaxed);
    hi != 0 && (at as u64) < hi && (at as u64).saturating_add(len as u64) > BOUNDS[0].load(Ordering::Relaxed)
}

/// A fill of upload memory read `len` bytes at `src` on the CPU.
pub(crate) fn filled(src: usize, len: usize) {
    if touches(src, len) {
        STATS[9].fetch_add(1, Ordering::Relaxed);
        STATS[10].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// A title buffer copy was done on the CPU.
pub(crate) fn copied(dst: usize, src: usize, len: usize) {
    if touches(dst, len) || touches(src, len) {
        STATS[11].fetch_add(1, Ordering::Relaxed);
        STATS[12].fetch_add(len as u64, Ordering::Relaxed);
    }
}

/// For the frame-rate line: what is in place, and what of ours read or
/// wrote it on the CPU per frame.
pub(crate) fn log(frames: f64) {
    crate::heap_twin::log(frames);
    if !on() {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    let per: Vec<f64> = STATS[9..].iter().map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "renderer port 1 (VICTORY_PORT_CONSTANTS=1): {} regions of the title's graphics memory in place ({} MB), {} title buffers and windows placed in them \
         (no host copy, nothing sent up or fetched back for them); per frame on the CPU: {:.0} fills read out of them ({:.1} KB), {:.1} buffer copies \
         touching them ({:.1} KB); since the start refused: {} not one stretch of a section, {} not committed, {} by the host, {} no buffer; {} regions \
         forgotten (other pages mapped there)",
        s[0],
        s[1] >> 20,
        s[2],
        per[0],
        per[1] / 1024.0,
        per[2],
        per[3] / 1024.0,
        s[3],
        s[4],
        s[5],
        s[6],
        s[7],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory as mem;

    /// Only the title's 32-bit memory is asked for.
    #[test]
    fn only_memory_below_4_gib_is_wanted_with_the_switch() {
        // The switch is read once from the environment; tests do not set
        // it, so nothing is wanted.
        if !on() {
            assert!(!wanted(0x3431_0000, 0x1000));
        }
        let low = |at: u64, len: u64| at.checked_add(len).is_some_and(|end| end <= LOW && len > 0);
        assert!(low(0x34e1_0000, 0xae0_0000));
        assert!(!low(0xffff_0000, 0x2_0000));
        assert!(!low(0x000e_1c80_0000, 0x1000));
        assert!(!low(u64::MAX, 2));
    }

    /// A stretch of a reserved section, mapped as `xmem` maps physical
    /// pages (views of consecutive pages in turn, committed), is opened
    /// through a view of ours: the card reads the bytes the title's views
    /// show, at the buffer's offset, and its writes show in them; a second
    /// buffer in the stretch is placed in the same region.
    #[test]
    fn warp_a_stretch_of_a_reserved_section_is_used_in_place_through_a_view_of_ours() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = crate::inplace::tests::warp() else { return };
        if windows::core::Interface::cast::<ID3D12Device13>(&device).is_err() {
            return;
        }
        const K: usize = 64 << 10;
        // SAFETY (the whole test): the section, placeholder and views made
        // here.
        unsafe {
            let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
            let section = mem::CreateFileMappingW(
                windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE,
                std::ptr::null(),
                mem::PAGE_READWRITE | mem::SEC_RESERVE,
                0,
                8 * K as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            crate::inplace::title_memory_section(section as usize, (8 * K) as u64, true);
            let hole = mem::VirtualAlloc2(process, std::ptr::null(), 8 * K, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0)
                .cast::<u8>();
            assert!(!hole.is_null());
            // Two views, pages 0..3 and 3..8 of the section, in turn.
            mem::VirtualFree(hole.cast(), 3 * K, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
            let mut views = Vec::new();
            for (page, n) in [(0usize, 3usize), (3, 5)] {
                let view = mem::MapViewOfFile3(section, process, hole.add(page * K).cast(), (page * K) as u64, n * K, mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
                assert!(!view.Value.is_null(), "{}", std::io::Error::last_os_error());
                assert!(!mem::VirtualAlloc(view.Value, n * K, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null());
                crate::inplace::title_memory_view(view.Value as usize, n * K, section as usize, (page * K) as u64);
                views.push(view);
            }
            let base = hole as u64;
            let (start, len) = (base + K as u64 + 0x40, 5 * K as u64);
            let placed = place_in(&device, start, len).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(placed.bias, 0x40);
            let mut rig = crate::inplace::Rig::new(&device).unwrap();
            for (i, b) in std::slice::from_raw_parts_mut(start as *mut u8, len as usize).iter_mut().enumerate() {
                *b = (i * 7 + 3) as u8;
            }
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == std::slice::from_raw_parts(start as *const u8, len as usize), "the card reads the title's bytes, across both views");
            rig.store(&placed.buffer, placed.bias + 3 * K as u64, &[0x5a; 256]).unwrap();
            assert!(std::slice::from_raw_parts((start + 3 * K as u64) as *const u8, 256).iter().all(|&b| b == 0x5a), "the card's write shows in the title's view");
            // Another buffer in the same stretch: the same region.
            let regions = REGIONS.lock().unwrap().len();
            let second = place_in(&device, base + 6 * K as u64, 100).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(REGIONS.lock().unwrap().len(), regions, "one region for the stretch");
            assert_eq!(second.bias, 0);
            // The title's own views may change under the heap: ours is a view of the section,
            // not of their placeholders. Protect one read-only and unmap the other; the placed
            // buffer reads the section's committed pages all the same. What the placed buffer
            // must still read is saved first: after the title's view is unmapped its address
            // range is a placeholder, and reading it on the CPU (as a comparison against it
            // would) faults - which is exactly what the placed buffer must not do.
            let expected: Vec<u8> = std::slice::from_raw_parts(start as *const u8, len as usize).to_vec();
            let mut old = 0;
            assert_ne!(
                mem::VirtualProtect(views[0].Value, 256, mem::PAGE_READONLY, &mut old),
                0,
                "the title's view can be made read-only under the heap"
            );
            assert_ne!(mem::VirtualProtect(views[0].Value, 256, mem::PAGE_READWRITE, &mut old), 0);
            assert_ne!(
                mem::UnmapViewOfFile2(process, views[1], mem::MEM_PRESERVE_PLACEHOLDER),
                0,
                "the title's view can be unmapped under the heap"
            );
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == expected, "the card still reads the section's pages after the title's view went");
            // The section going away does not take the placed buffer's own view with it.
            crate::port::section_gone(section as usize);
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(got == expected, "the placed buffer keeps its pages");
            drop((placed, second));
            forget(base as usize, 8 * K);
            assert!(mem::UnmapViewOfFile2(process, views[0], mem::MEM_PRESERVE_PLACEHOLDER) != 0, "the title's own view can be unmapped");
            crate::inplace::views_gone(base as usize, 8 * K);
            mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
            mem::VirtualFree(hole.add(3 * K).cast(), 0, mem::MEM_RELEASE);
            crate::inplace::title_memory_section_gone(section as usize);
            windows_sys::Win32::Foundation::CloseHandle(section);
        }
    }

    #[test]
    fn parse_mode_handles_explicit_values_and_defaults_to_none() {
        assert_eq!(parse_mode(Some("1")), Some(true));
        assert_eq!(parse_mode(Some(" true ")), Some(true));
        assert_eq!(parse_mode(Some("ON")), Some(true));
        assert_eq!(parse_mode(Some("0")), Some(false));
        assert_eq!(parse_mode(Some("off")), Some(false));
        assert_eq!(parse_mode(Some("auto")), None);
        assert_eq!(parse_mode(None), None);
    }

    #[test]
    fn resolve_port_mode_disables_default_on_ampere_but_honors_explicit_override() {
        assert!(!resolve_port_mode(None, Some("NVIDIA GeForce RTX 3090")));
        assert!(!resolve_port_mode(Some("auto"), Some("NVIDIA GeForce RTX 3060 Ti")));
        assert!(resolve_port_mode(Some("1"), Some("NVIDIA GeForce RTX 3090")));
        assert!(!resolve_port_mode(Some("0"), Some("NVIDIA GeForce RTX 4090")));
        assert!(resolve_port_mode(None, Some("NVIDIA GeForce RTX 4090")));
    }
}