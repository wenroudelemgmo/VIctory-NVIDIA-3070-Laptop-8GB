//! How Windows shares the GPU between VIctory and other programs drawing on it.
//! Both switches default OFF:
//! - `VICTORY_QUEUE_HIGH=1`: creates the direct drawing queue at high priority.
//! - `VICTORY_GPU_PRIO=high|above`: sets the process's D3DKMT scheduling
//!   priority class in Windows' GPU scheduler (no admin rights needed).

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_QUEUE_PRIORITY_HIGH, D3D12_COMMAND_QUEUE_PRIORITY_NORMAL,
};

/// Direct command queue priority (`VICTORY_QUEUE_HIGH=1` -> high; normal otherwise).
pub(crate) fn drawing_queue() -> i32 {
    if std::env::var_os("VICTORY_QUEUE_HIGH").is_some_and(|v| v == "1") {
        tracing::info!("the drawing queue is made at high priority (VICTORY_QUEUE_HIGH=1)");
        D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0
    } else {
        D3D12_COMMAND_QUEUE_PRIORITY_NORMAL.0
    }
}

/// The scheduler class `VICTORY_GPU_PRIO` asks for (D3DKMT_SCHEDULINGPRIORITYCLASS:
/// 3 above normal, 4 high); `None` when unset / normal / unrecognized.
fn class_of(setting: Option<&str>) -> Option<i32> {
    match setting.map(str::trim) {
        Some("high") => Some(4),
        Some("above") => Some(3),
        _ => None,
    }
}

/// Sets the process's class in the card's scheduler once, when `VICTORY_GPU_PRIO` asks for one.
pub(crate) fn process_class() {
    let Some(class) = class_of(std::env::var("VICTORY_GPU_PRIO").ok().as_deref()) else {
        return;
    };
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    type SetClass = unsafe extern "system" fn(*mut core::ffi::c_void, i32) -> i32;
    // SAFETY: gdi32 is loaded in every process that draws; the entry point has this signature
    // and takes the current process's pseudo handle.
    let status = unsafe {
        let gdi = LoadLibraryA(c"gdi32.dll".as_ptr().cast());
        match GetProcAddress(gdi, c"D3DKMTSetProcessSchedulingPriorityClass".as_ptr().cast()) {
            Some(f) => std::mem::transmute::<unsafe extern "system" fn() -> isize, SetClass>(f)(
                GetCurrentProcess(),
                class,
            ),
            None => -1,
        }
    };
    tracing::info!(
        class,
        status = format_args!("{status:#x}"),
        "the process's class in the card's scheduler (VICTORY_GPU_PRIO)"
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_high_or_above_ask_for_a_class() {
        assert_eq!(super::class_of(None), None);
        assert_eq!(super::class_of(Some("normal")), None);
        assert_eq!(super::class_of(Some("0")), None);
        assert_eq!(super::class_of(Some("realtime")), None);
        assert_eq!(super::class_of(Some(" high ")), Some(4));
        assert_eq!(super::class_of(Some("above")), Some(3));
    }
}
