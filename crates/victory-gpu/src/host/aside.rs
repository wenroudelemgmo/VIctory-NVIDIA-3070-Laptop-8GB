//! Work for a list that a thread of ours does while the title records on:
//! the pass over the heap's buffer views (`crate::draw`), which took 12 to 17
//! ms of one recording thread at the frame's first list that needs it, with
//! the submission of that list, and of those behind it, waiting.
//! `VICTORY_HEAP_PASS_ASIDE=0`: done where it is needed, as before.
//!
//! What it finds are refreshes of host copies, which are steps of the list
//! for its submission, and what it makes are descriptors, which the card
//! reads when the list runs: both are there when the list is closed
//! (`HostList::close` waits, or `Host::submit` with
//! `VICTORY_COMING_AT_SUBMIT=1`), and the refreshes stand at the place in the
//! list's steps where the pass was begun.

use super::*;

/// A host copy, and the title memory of it (from, to).
pub(crate) type Refresh = (std::sync::Arc<crate::shadow::Shadow>, u64, u64);

/// What is being found, until it is.
#[derive(Default)]
pub(crate) struct Coming(Mutex<Option<Vec<Refresh>>>, std::sync::Condvar);

/// Since the last frame line: microseconds lists waited at their close (or submission).
pub(crate) static WAITED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Coming {
    fn ready(&self) -> std::sync::MutexGuard<'_, Option<Vec<Refresh>>> {
        let began = std::time::Instant::now();
        let _waiting = crate::timeline::span("a list waits for the heap's views");
        let mut found = self.0.lock().unwrap_or_else(|e| e.into_inner());
        while found.is_none() {
            found = self.1.wait(found).unwrap_or_else(|e| e.into_inner());
        }
        WAITED.fetch_add(began.elapsed().as_micros() as u64, Ordering::Relaxed);
        found
    }

    pub(crate) fn wait(&self) {
        drop(self.ready());
    }

    /// The first submitting list takes the refreshes. Completion remains
    /// visible to other lists that depend on the same pass's descriptors.
    pub(crate) fn take(&self) -> Vec<Refresh> {
        self.ready().as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn found(&self, what: Vec<Refresh>) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(what);
        self.1.notify_all();
    }
}

/// The newest pass of a single host heap instance. Publishing the frame and
/// ticket together prevents a recording on another thread from observing a
/// new frame with no pass to wait for.
#[derive(Default)]
pub(crate) struct Sweeps(Mutex<Option<(u64, std::sync::Arc<Coming>)>>);

impl Sweeps {
    /// Returns `(started, pass)` for `frame`: starts `work` if no pass for
    /// `frame` (or newer) has begun yet, and returns the exact `Arc<Coming>`
    /// ticket so every list recorded in `frame` waits on and claims from its
    /// own frame's pass (never stalling under `submitted` on a later frame).
    pub(crate) fn for_frame(
        &self,
        frame: u64,
        work: impl FnOnce() -> Vec<Refresh> + Send + 'static,
    ) -> (bool, std::sync::Arc<Coming>) {
        let mut newest = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (started, pass) = Self::register(&mut newest, frame);
        if started {
            begin(pass.clone(), work);
        }
        (started, pass)
    }

    /// Inline heap passes also need a ticket when thin lists may submit out
    /// of recording order (Darner 12285298f). Only a list using this heap
    /// can wait on its pass.
    pub(crate) fn for_frame_here(
        &self,
        frame: u64,
        work: impl FnOnce() -> Vec<Refresh>,
    ) -> (bool, std::sync::Arc<Coming>) {
        let (started, pass) = Self::register(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()), frame);
        if started {
            pass.found(std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_default());
        }
        (started, pass)
    }

    fn register(newest: &mut Option<(u64, std::sync::Arc<Coming>)>, frame: u64) -> (bool, std::sync::Arc<Coming>) {
        if let Some((started, pass)) = newest.as_ref()
            && *started >= frame
        {
            return (false, pass.clone());
        }
        let pass = std::sync::Arc::new(Coming::default());
        *newest = Some((frame, pass.clone()));
        (true, pass)
    }
}

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HEAP_PASS_ASIDE").is_none_or(|v| v != "0"))
}

type Job = Box<dyn FnOnce() + Send>;

/// `work` begins on the thread for it, one after another; here and now if
/// there is no such thread.
fn begin(coming: std::sync::Arc<Coming>, work: impl FnOnce() -> Vec<Refresh> + Send + 'static) {
    static THREAD: OnceLock<Option<Mutex<std::sync::mpsc::Sender<Job>>>> = OnceLock::new();
    let job: Job = Box::new(move || {
        // (However it ends, the list that waits goes on.)
        let _aside = crate::timeline::span("beside: the heap's views");
        let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_default();
        coming.found(found);
    });
    let thread = THREAD.get_or_init(|| {
        let (send, jobs) = std::sync::mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("victory-aside".into())
            .spawn(move || {
                crate::cores::keep_on_fast_cores("victory-aside");
                // (The submitting thread waits for its pass at the lists' close.)
                let mut priority = crate::cores::Priority::new();
                jobs.into_iter().for_each(|job| {
                    priority.keep();
                    job()
                })
            })
            .ok()
            .map(|_| Mutex::new(send))
    });
    match thread {
        Some(send) => {
            if let Err(job) = send.lock().unwrap_or_else(|e| e.into_inner()).send(job) {
                (job.0)();
            }
        }
        None => job(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_found_is_waited_for_and_a_panic_lets_the_list_go_on() {
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (_, coming) = Sweeps::default().for_frame(0, move || {
            let _ = wait.recv();
            Vec::new()
        });
        assert!(coming.0.lock().unwrap().is_none());
        go.send(()).unwrap();
        assert!(coming.take().is_empty());
        coming.wait();
        let sweeps = Sweeps::default();
        assert!(sweeps.for_frame(0, || panic!("a panic of the work")).1.take().is_empty());
        assert!(sweeps.for_frame(1, Vec::new).1.take().is_empty());
    }

    #[test]
    fn inline_pass_is_published_before_work_for_dependent_lists() {
        let sweeps = Sweeps::default();
        let other_heap = Sweeps::default();
        let (started, finished) = sweeps.for_frame_here(1, || {
            let (started, pending) = sweeps.for_frame_here(1, || panic!("repeat pass"));
            assert!(!started);
            assert!(pending.0.lock().unwrap().is_none());
            assert!(other_heap.for_frame_here(1, Vec::new).1.take().is_empty());
            Vec::new()
        });
        assert!(started);
        assert!(finished.take().is_empty());
    }

    #[test]
    fn the_newest_pass_wins_even_while_it_is_running() {
        let sweeps = Sweeps::default();
        let (started, previous) = sweeps.for_frame(1, Vec::new);
        assert!(started);
        previous.wait();
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (started, newest) = sweeps.for_frame(2, move || {
            let _ = wait.recv();
            Vec::new()
        });
        assert!(started);
        assert!(!std::sync::Arc::ptr_eq(&previous, &newest));
        assert!(newest.0.lock().unwrap().is_none());
        let (again, same_two) = sweeps.for_frame(2, Vec::new);
        assert!(!again);
        assert!(std::sync::Arc::ptr_eq(&newest, &same_two));
        let (older, still_two) = sweeps.for_frame(1, Vec::new);
        assert!(!older);
        assert!(std::sync::Arc::ptr_eq(&newest, &still_two));
        go.send(()).unwrap();
        assert!(newest.take().is_empty());
        assert!(newest.take().is_empty());
    }
}
