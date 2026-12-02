//! Lets the title's threads run on every processor of the process and keeps
//! scheduler priority boost (`VICTORY_TITLE_FREE`, on unless `0`).

use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize;
    fn SetThreadGroupAffinity(thread: *mut c_void, affinity: *const GroupAffinity, previous: *mut GroupAffinity) -> i32;
    fn SetProcessPriorityBoost(process: *mut c_void, disable: i32) -> i32;
    fn GetProcessAffinityMask(process: *mut c_void, process_mask: *mut usize, system_mask: *mut usize) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
}

#[repr(C)]
#[derive(Clone, Copy)]
struct GroupAffinity {
    mask: usize,
    group: u16,
    _reserved: [u16; 3],
}

fn free() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_TITLE_FREE").is_none_or(|v| v != "0"))
}

fn process_mask() -> Option<usize> {
    let (mut process, mut system) = (0usize, 0usize);
    // SAFETY: our own process; two words to write.
    let ok = unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process, &mut system) };
    (ok != 0 && process != 0).then_some(process)
}

fn freed(asked: usize, process: Option<usize>, free: bool) -> usize {
    match process {
        Some(all) if free => all,
        _ => asked,
    }
}

fn pinned(mask: usize) -> usize {
    static SAID: AtomicBool = AtomicBool::new(false);
    let free = free();
    let given = freed(mask, process_mask(), free);
    if free && !SAID.swap(true, Relaxed) {
        tracing::info!(
            "processors: the title pinned a thread to mask {mask:#x}; its threads run on {given:#x}, every processor of \
             the process (VICTORY_TITLE_FREE=0: as it asks)"
        );
    }
    given
}

extern "system" fn set_thread_affinity_mask(thread: *mut c_void, asked: usize) -> usize {
    let mask = pinned(asked);
    // SAFETY: the title's thread handle, with the mask [`free`] says.
    unsafe { SetThreadAffinityMask(thread, mask) }
}

extern "system" fn set_thread_group_affinity(thread: *mut c_void, affinity: *const GroupAffinity, previous: *mut GroupAffinity) -> i32 {
    if affinity.is_null() {
        // SAFETY: the title's arguments as they are.
        return unsafe { SetThreadGroupAffinity(thread, affinity, previous) };
    }
    // SAFETY: the title passes a `GROUP_AFFINITY` to read.
    let mut asked = unsafe { affinity.read_unaligned() };
    if asked.group == 0 && asked.mask != 0 {
        asked.mask = pinned(asked.mask);
    }
    // SAFETY: our copy of the title's structure, its output as it gave it.
    unsafe { SetThreadGroupAffinity(thread, &asked, previous) }
}

extern "system" fn set_process_priority_boost(process: *mut c_void, disable: i32) -> i32 {
    let disable = if free() { 0 } else { disable };
    // SAFETY: the title's process handle, the boost as [`free`] says.
    unsafe { SetProcessPriorityBoost(process, disable) }
}

pub(crate) fn import(name: &str) -> Option<usize> {
    if !free() {
        return None;
    }
    Some(match name {
        "SetThreadAffinityMask" => set_thread_affinity_mask as *const () as usize,
        "SetThreadGroupAffinity" => set_thread_group_affinity as *const () as usize,
        "SetProcessPriorityBoost" => set_process_priority_boost as *const () as usize,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pinned_thread_gets_the_whole_process_when_freed() {
        assert_eq!(freed(0b100, Some(0xffff), true), 0xffff);
        assert_eq!(freed(0b100, Some(0xffff), false), 0b100);
        assert_eq!(freed(0b100, None, true), 0b100);
    }

    #[test]
    fn group_affinity_has_the_systems_layout() {
        assert_eq!(size_of::<GroupAffinity>(), if cfg!(target_pointer_width = "64") { 16 } else { 12 });
        assert_eq!(std::mem::offset_of!(GroupAffinity, group), size_of::<usize>());
    }
}
