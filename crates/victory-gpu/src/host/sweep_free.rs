//! Releases objects removed from idle pools on a worker while a sweep is active.

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::mpsc::Sender;

/// `VICTORY_SWEEP_FREE_ASIDE`, on unless `0` ([`During::begin`]).
///
/// On by default since landing9: s38 (run `20261203-032139-s38-sweepfree`, live ABBA, 6 rounds,
/// 7 flips each way with no crash, hang, GPU loss or bad picture) took the sweep on the submitting
/// thread from a median of 25.7 ms (max 52.7) to 9.2 ms (max 36.7), the p95 frame lower in 6 of 6
/// rounds (-7.3 ms on average), the median frame flat.
fn on() -> bool {
    crate::toggled!("VICTORY_SWEEP_FREE_ASIDE")
}

thread_local! {
    /// On the thread that sweeps, while it sweeps with the switch on.
    static ASIDE: Cell<bool> = const { Cell::new(false) };
}

/// One sweep: while it lasts, [`drop_aside`] on this thread hands over (with the switch on).
pub(super) struct During(bool);

impl During {
    pub(super) fn begin() -> Self {
        Self::with(on())
    }

    fn with(aside: bool) -> Self {
        let was = ASIDE.replace(aside);
        Self(was)
    }
}

impl Drop for During {
    fn drop(&mut self) {
        ASIDE.set(self.0);
    }
}

type Batch = Box<dyn Send>;

fn thread() -> Option<&'static Sender<Batch>> {
    static FREE: OnceLock<Option<Sender<Batch>>> = OnceLock::new();
    FREE.get_or_init(|| {
        let (send, batches) = std::sync::mpsc::channel::<Batch>();
        std::thread::Builder::new()
            .name("victory-sweep-free".into())
            .spawn(move || {
                for batch in batches {
                    drop(batch);
                }
            })
            .ok()
            .map(|_| send)
    })
    .as_ref()
}

/// What a sweep step lets go: dropped here, or, during a sweep with the switch on, on the
/// thread of its own. For what a pool took out under its lock, with nothing naming it.
pub(crate) fn drop_aside<T: Send + 'static>(going: T) {
    if !ASIDE.get() {
        drop(going);
        return;
    }
    hand_off(going);
}

/// Releases rejected return-to-pool batches off-thread as before.
pub(super) fn hand_off<T: Send + 'static>(going: T) {
    let Some(free) = thread() else {
        drop(going);
        return;
    };
    if let Err(back) = free.send(Box::new(going)) {
        drop(back.0);
    }
}

/// [`drop_aside`] of a list, nothing handed over if it is empty.
pub(crate) fn drop_aside_all<T: Send + 'static>(going: Vec<T>) {
    if !going.is_empty() {
        drop_aside(going);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    /// Notes the thread it is dropped on.
    struct Noted(Arc<Mutex<Vec<std::thread::ThreadId>>>);

    impl Drop for Noted {
        fn drop(&mut self) {
            self.0.lock().unwrap().push(std::thread::current().id());
        }
    }

    fn wait_for(noted: &Arc<Mutex<Vec<std::thread::ThreadId>>>, n: usize) {
        let began = Instant::now();
        while noted.lock().unwrap().len() < n {
            assert!(began.elapsed().as_secs() < 10, "not dropped");
            std::thread::yield_now();
        }
    }

    #[test]
    fn outside_a_sweep_or_with_the_switch_off_it_is_dropped_here() {
        let noted = Arc::new(Mutex::new(Vec::new()));
        drop_aside(Noted(noted.clone()));
        {
            let _off = During::with(false);
            drop_aside(Noted(noted.clone()));
        }
        assert_eq!(*noted.lock().unwrap(), vec![std::thread::current().id(); 2]);
    }

    #[test]
    fn during_a_sweep_with_the_switch_on_all_is_dropped_on_the_thread_in_order() {
        let noted = Arc::new(Mutex::new(Vec::new()));
        let order = Arc::new(Mutex::new(Vec::new()));
        {
            let _on = During::with(true);
            for i in 0..50u32 {
                let order = order.clone();
                // (Each batch notes its place as it is dropped.)
                struct Placed(u32, Arc<Mutex<Vec<u32>>>);
                impl Drop for Placed {
                    fn drop(&mut self) {
                        self.1.lock().unwrap().push(self.0);
                    }
                }
                drop_aside_all(vec![Placed(i, order)]);
                drop_aside(Noted(noted.clone()));
            }
            // Nothing handed over for an empty list.
            drop_aside_all(Vec::<Noted>::new());
        }
        // The sweep over: dropped here again.
        drop_aside(Noted(noted.clone()));
        wait_for(&noted, 51);
        let here = std::thread::current().id();
        let ids = noted.lock().unwrap().clone();
        assert_eq!(ids.iter().filter(|&&id| id == here).count(), 1, "only the one after the sweep here");
        let free = ids.iter().find(|&&id| id != here).copied().expect("dropped on the thread");
        assert!(ids.iter().all(|&id| id == here || id == free), "one thread");
        let began = Instant::now();
        while order.lock().unwrap().len() < 50 {
            assert!(began.elapsed().as_secs() < 10);
            std::thread::yield_now();
        }
        assert_eq!(*order.lock().unwrap(), (0..50).collect::<Vec<_>>(), "in the order handed over");
    }

    #[test]
    fn the_flag_is_put_back_after_a_sweep() {
        assert!(!ASIDE.get());
        {
            let _on = During::with(true);
            assert!(ASIDE.get());
            {
                let _off = During::with(false);
                assert!(!ASIDE.get());
            }
            assert!(ASIDE.get());
        }
        assert!(!ASIDE.get());
    }
}
