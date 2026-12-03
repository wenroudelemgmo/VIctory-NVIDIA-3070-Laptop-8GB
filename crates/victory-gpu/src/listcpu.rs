//! Cuts of the processor time the threads that translate the title's list
//! calls spend on lookups whose answer comes back the same, draw after draw.
//!
//! Ported from MiniVI PR #331 (`5bfc066cdd`, GPL-3.0-or-later):
//! - `VICTORY_PLACED_SEEN` (on unless `0`): thread-local cache in front of placed textures.
//! - `VICTORY_VIEWS_SHARDED` (on unless `0`): per-thread read lock shards for `VIEWS`.
//! - `VICTORY_SHADOW_SHARDED` (on unless `0`): per-thread read lock shards for `BUFFERS` and `LOOSE`.

macro_rules! asked {
    ($name:literal) => {{
        static ASKED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ASKED.get_or_init(|| std::env::var_os($name).is_none_or(|v| v != "0"))
    }};
}

pub(crate) fn placed_seen() -> bool {
    asked!("VICTORY_PLACED_SEEN")
}

pub(crate) fn views_sharded() -> bool {
    asked!("VICTORY_VIEWS_SHARDED")
}

pub(crate) fn shadow_sharded() -> bool {
    asked!("VICTORY_SHADOW_SHARDED")
}

const SHARDS: usize = 16;
const WHOLE: usize = SHARDS;
const READ_MOSTLY: usize = 5;

#[repr(align(128))]
struct Padded(std::sync::RwLock<()>);

fn shard() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    thread_local! {
        static MINE: usize = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % SHARDS;
    }
    MINE.with(|m| *m)
}

struct Held {
    of: usize,
    guards: u32,
    _lock: std::sync::RwLockReadGuard<'static, ()>,
}

thread_local! {
    static HELD: std::cell::RefCell<[Option<Held>; READ_MOSTLY]> =
        const { std::cell::RefCell::new([const { None }; READ_MOSTLY]) };
}

pub(crate) struct ReadMostly<T> {
    locks: [Padded; SHARDS + 1],
    data: std::cell::UnsafeCell<T>,
    sharded: fn() -> bool,
    id: usize,
}

// SAFETY: the data is reached only through the guards, a reader's under a
// lock every writer takes for writing, a writer's under all of them.
unsafe impl<T: Send> Send for ReadMostly<T> {}
// SAFETY: as above; readers on several threads share `&T`.
unsafe impl<T: Send + Sync> Sync for ReadMostly<T> {}

impl<T> ReadMostly<T> {
    pub(crate) const fn new(data: T, sharded: fn() -> bool, id: usize) -> Self {
        assert!(id < READ_MOSTLY);
        Self {
            locks: [const { Padded(std::sync::RwLock::new(())) }; SHARDS + 1],
            data: std::cell::UnsafeCell::new(data),
            sharded,
            id,
        }
    }

    pub(crate) fn read(&'static self) -> ReadGuard<'static, T> {
        self.reading(|lock| Some(lock.read().unwrap_or_else(|e| e.into_inner())))
            .expect("a read that waits is always given its lock")
    }

    pub(crate) fn try_read(&'static self) -> Option<ReadGuard<'static, T>> {
        self.reading(|lock| match lock.try_read() {
            Ok(held) => Some(held),
            Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        })
    }

    fn reading(
        &'static self,
        take: impl FnOnce(&'static std::sync::RwLock<()>) -> Option<std::sync::RwLockReadGuard<'static, ()>>,
    ) -> Option<ReadGuard<'static, T>> {
        let me = std::ptr::from_ref(self).addr();
        let id = self.id;
        let mine = HELD
            .try_with(|held| match &mut held.borrow_mut()[id] {
                Some(h) if h.of == me => {
                    h.guards += 1;
                    Some(true)
                }
                Some(_) => None,
                None => Some(false),
            })
            .ok()
            .flatten();
        // SAFETY: a read lock is held until the guard drops.
        if mine == Some(true) {
            return Some(ReadGuard { own: None, id, data: unsafe { &*self.data.get() } });
        }
        let at = if (self.sharded)() { shard() } else { WHOLE };
        let mut own = Some(take(&self.locks[at].0)?);
        if mine == Some(false) {
            let _ = HELD.try_with(|held| {
                let mut held = held.borrow_mut();
                if held[id].is_none() {
                    held[id] = own.take().map(|lock| Held { of: me, guards: 1, _lock: lock });
                }
            });
        }
        Some(ReadGuard { own, id, data: unsafe { &*self.data.get() } })
    }

    pub(crate) fn write(&self) -> WriteGuard<'_, T> {
        let locks = std::array::from_fn(|i| self.locks[i].0.write().unwrap_or_else(|e| e.into_inner()));
        // SAFETY: every lock a reader may take is held for writing.
        WriteGuard { _locks: locks, data: unsafe { &mut *self.data.get() } }
    }

    pub(crate) fn try_write(&self) -> Option<WriteGuard<'_, T>> {
        let mut blocked = false;
        let held: [Option<std::sync::RwLockWriteGuard<'_, ()>>; SHARDS + 1] = std::array::from_fn(|i| {
            if blocked {
                return None;
            }
            match self.locks[i].0.try_write() {
                Ok(guard) => Some(guard),
                Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    blocked = true;
                    None
                }
            }
        });
        if blocked {
            return None;
        }
        let locks = held.map(|guard| guard.expect("every lock was taken"));
        // SAFETY: as in `write`.
        Some(WriteGuard { _locks: locks, data: unsafe { &mut *self.data.get() } })
    }
}

pub(crate) struct ReadGuard<'a, T> {
    own: Option<std::sync::RwLockReadGuard<'a, ()>>,
    id: usize,
    data: &'a T,
}

impl<T> Drop for ReadGuard<'_, T> {
    fn drop(&mut self) {
        if self.own.is_some() {
            return;
        }
        let id = self.id;
        let last = HELD.try_with(|held| {
            let mut held = held.borrow_mut();
            let h = held[id].as_mut()?;
            h.guards -= 1;
            if h.guards == 0 { held[id].take() } else { None }
        });
        drop(last);
    }
}

impl<T> std::ops::Deref for ReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.data
    }
}

pub(crate) struct WriteGuard<'a, T> {
    _locks: [std::sync::RwLockWriteGuard<'a, ()>; SHARDS + 1],
    data: &'a mut T,
}

impl<T> std::ops::Deref for WriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.data
    }
}

impl<T> std::ops::DerefMut for WriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.data
    }
}

pub(crate) struct Remembered<K, V, const N: usize> {
    places: Vec<Option<(K, V)>>,
}

impl<K: PartialEq + Copy, V: Copy, const N: usize> Remembered<K, V, N> {
    pub(crate) const fn new() -> Self {
        Self { places: Vec::new() }
    }

    #[inline]
    pub(crate) fn get(&self, hash: u64, key: &K) -> Option<V> {
        match self.places.get(Self::at(hash))? {
            Some((k, v)) if k == key => Some(*v),
            _ => None,
        }
    }

    pub(crate) fn put(&mut self, hash: u64, key: K, value: V) {
        if self.places.is_empty() {
            self.places.resize_with(N, || None);
        }
        let at = Self::at(hash);
        self.places[at] = Some((key, value));
    }

    #[inline]
    fn at(hash: u64) -> usize {
        (hash.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as usize & (N - 1)
    }
}

#[inline]
pub(crate) fn hash_words(seed: u64, words: &[u32]) -> u64 {
    let mut h = seed ^ 0x243F_6A88_85A3_08D3;
    for &w in words {
        h = (h ^ u64::from(w)).wrapping_mul(0x0000_0100_0000_01B3).rotate_left(23);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;

    #[test]
    fn a_remembered_answer_is_the_one_put_for_that_key() {
        let mut r: Remembered<(u64, [u32; 14]), usize, 64> = Remembered::new();
        let key = (0x10_0000, [3; 14]);
        let h = hash_words(key.0, &key.1);
        assert_eq!(r.get(h, &key), None);
        r.put(h, key, 7);
        assert_eq!(r.get(h, &key), Some(7));
        let other = (0x20_0000, [3; 14]);
        assert_eq!(r.get(h, &other), None);
        for i in 0..14 {
            let mut k = key;
            k.1[i] ^= 1;
            assert_eq!(r.get(hash_words(k.0, &k.1), &k), None);
        }
    }

    #[test]
    fn readers_never_see_a_write_half_done_whichever_lock_they_take() {
        use std::sync::atomic::AtomicBool;
        static SHARDED: AtomicBool = AtomicBool::new(false);
        fn sharded() -> bool {
            SHARDED.load(Relaxed)
        }
        static PAIR: ReadMostly<(u64, u64)> = ReadMostly::new((0, 0), sharded, 3);
        const WRITES: u64 = 10_000;
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        std::thread::scope(|s| {
            let turner = stop.clone();
            s.spawn(move || {
                while !turner.load(Relaxed) {
                    SHARDED.fetch_xor(true, Relaxed);
                    std::thread::yield_now();
                }
            });
            let mut readers = Vec::new();
            for _ in 0..6 {
                let stop = stop.clone();
                readers.push(s.spawn(move || {
                    let mut looks = 0u64;
                    while !stop.load(Relaxed) {
                        let pair = PAIR.read();
                        assert_eq!(pair.0, pair.1, "a write seen half done");
                        let again = PAIR.read();
                        assert_eq!(again.0, pair.0);
                        looks += 1;
                    }
                    looks
                }));
            }
            let writers: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        for _ in 0..WRITES {
                            let mut pair = PAIR.write();
                            pair.0 += 1;
                            std::hint::spin_loop();
                            pair.1 += 1;
                        }
                    })
                })
                .collect();
            for w in writers {
                w.join().unwrap();
            }
            stop.store(true, Relaxed);
            for r in readers {
                assert!(r.join().unwrap() > 0);
            }
        });
        let pair = PAIR.read();
        assert_eq!(*pair, (2 * WRITES, 2 * WRITES));
        assert!(PAIR.try_write().is_none());
        drop(pair);
        let mut pair = PAIR.try_write().expect("nobody holds it");
        pair.0 += 1;
        pair.1 += 1;
        assert!(std::thread::scope(|s| s.spawn(|| PAIR.try_read().is_none()).join().unwrap()));
        drop(pair);
        assert_eq!(*PAIR.try_read().expect("nobody holds it"), (2 * WRITES + 1, 2 * WRITES + 1));
    }

    #[test]
    fn a_thread_reads_again_past_a_writer_waiting_for_it() {
        fn whole() -> bool {
            false
        }
        static ONE: ReadMostly<u64> = ReadMostly::new(0, whole, 4);
        let (said, heard) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let first = ONE.read();
            let writer = std::thread::spawn(|| *ONE.write() += 1);
            std::thread::sleep(std::time::Duration::from_millis(100));
            let again = ONE.read();
            let _ = said.send(*again == *first && ONE.try_read().is_some());
            drop(first);
            assert_eq!(*again, 0);
            drop(again);
            writer.join().unwrap();
            let _ = said.send(*ONE.read() == 1);
        });
        let wait = std::time::Duration::from_secs(10);
        assert_eq!(heard.recv_timeout(wait), Ok(true));
        assert_eq!(heard.recv_timeout(wait), Ok(true));
    }
}
