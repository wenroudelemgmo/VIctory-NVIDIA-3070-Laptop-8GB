//! Normal title and launcher exits release Streamline before DLL detach.
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(super) fn request(code: u32) {
    // The present thread may still own the presenter lock when it requests
    // exit. Let it return before the teardown thread takes that lock.
    if std::thread::Builder::new().name("victory-exit".into()).spawn(move || exit(code)).is_err() {
        terminate(code);
    }
}

pub(super) fn exit(code: u32) -> ! {
    static EXITING: AtomicBool = AtomicBool::new(false);
    if EXITING.swap(true, Ordering::AcqRel) {
        loop {
            std::thread::park();
        }
    }
    let _watchdog = std::thread::Builder::new().name("victory-exit-watchdog".into()).spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        terminate(code);
    });
    crate::streamline::shutdown_for_exit();
    // SAFETY: the current process, after normal graphics shutdown.
    unsafe { windows_sys::Win32::System::Threading::ExitProcess(code) }
}

fn terminate(code: u32) -> ! {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    // SAFETY: the watchdog only terminates its own process.
    unsafe { TerminateProcess(GetCurrentProcess(), code) };
    std::process::abort()
}
