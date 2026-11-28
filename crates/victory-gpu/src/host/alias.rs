use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use crate::{resource::HostTexture, texture::AliasCopy};

/// A copy's revision and, if still intact, the source revision it mirrors.
/// The source's serial identifies its allocation even after it is dropped.
#[derive(Clone, Copy, Default)]
pub(crate) struct Stamp {
    revision: u64,
    source: Option<(u64, u64)>,
}

impl Stamp {
    fn write(&mut self) {
        self.revision += 1;
        self.source = None;
    }

    fn copy_from(&mut self, source: u64, stamp: Self) {
        self.write();
        self.source = Some((source, stamp.revision));
    }

    fn matches(self, source: u64, stamp: Self) -> bool {
        self.source == Some((source, stamp.revision))
    }
}

#[derive(Default)]
pub(super) struct Recorded {
    pub(super) copies: Vec<AliasCopy>,
    pub(super) writes: HashMap<u64, Arc<HostTexture>>,
    stamps: HashMap<u64, Stamp>,
}

impl Recorded {
    pub(super) fn write(&mut self, copy: &Arc<HostTexture>) {
        self.stamps.entry(copy.serial).or_default().write();
        self.writes.entry(copy.serial).or_insert_with(|| copy.clone());
    }

    pub(super) fn matches(&self, source: &HostTexture, placed: &HostTexture) -> bool {
        self.stamp(placed).matches(source.serial, self.stamp(source))
    }

    pub(super) fn copied(&mut self, source: &HostTexture, placed: &HostTexture) {
        let revision = self.stamp(source);
        self.stamps.entry(placed.serial).or_default().copy_from(source.serial, revision);
    }

    fn stamp(&self, copy: &HostTexture) -> Stamp {
        self.stamps.get(&copy.serial).copied().unwrap_or_default()
    }
}

/// Stamps for the submission being built, in prelude/list order under the
/// submission lock. Publish only once the lists are accepted by the FIFO
/// sender (or executed directly). Dropping the plan leaves no fresh stamp.
#[derive(Default)]
pub(super) struct Submission {
    stamps: HashMap<u64, (Arc<HostTexture>, Stamp)>,
    counts: [u64; 2],
}

impl Submission {
    pub(super) fn write(&mut self, copy: &Arc<HostTexture>) {
        self.changed(copy).write();
    }

    /// A GPU-local texture -> scratch -> placed copy when either revision
    /// has changed. Each skipped copy removes both hops and no CPU reads.
    pub(super) fn copy_needed(&mut self, copy: &AliasCopy) -> bool {
        let source = self.stamp(&copy.source);
        if self.stamp(&copy.placed).matches(copy.source.serial, source) {
            self.counts[1] += 1;
            return false;
        }
        self.changed(&copy.placed).copy_from(copy.source.serial, source);
        self.counts[0] += 1;
        true
    }

    pub(super) fn publish(self) {
        for (_, (texture, stamp)) in self.stamps {
            *texture.alias_stamp.lock().unwrap_or_else(|e| e.into_inner()) = stamp;
        }
        for (total, count) in COUNTS.iter().zip(self.counts) {
            if count != 0 {
                total.fetch_add(count, Relaxed);
            }
        }
    }

    fn stamp(&self, copy: &HostTexture) -> Stamp {
        self.stamps.get(&copy.serial).map_or_else(
            || *copy.alias_stamp.lock().unwrap_or_else(|e| e.into_inner()),
            |(_, stamp)| *stamp,
        )
    }

    fn changed(&mut self, copy: &Arc<HostTexture>) -> &mut Stamp {
        &mut self.stamps.entry(copy.serial).or_insert_with(|| {
            (copy.clone(), *copy.alias_stamp.lock().unwrap_or_else(|e| e.into_inner()))
        }).1
    }
}

static COUNTS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

pub(super) fn log(frames: f64) {
    let [made, skipped] = COUNTS.each_ref().map(|count| count.swap(0, Relaxed) as f64 / frames);
    if made + skipped > 0.0 {
        tracing::info!("alias prelude copies per frame (VICTORY_ALIAS_ONCE=1): {made:.1} made, {skipped:.1} reused");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alias_write_to_either_copy_invalidates_reuse() {
        let (mut source, mut placed) = (Stamp::default(), Stamp::default());
        assert!(!placed.matches(1, source));
        placed.copy_from(1, source);
        assert!(placed.matches(1, source));
        assert!(!placed.matches(2, source));
        source.write();
        assert!(!placed.matches(1, source));
        placed.copy_from(1, source);
        assert!(placed.matches(1, source));
        placed.write();
        assert!(!placed.matches(1, source));
    }

    #[test]
    fn alias_copy_invalidates_a_later_pair_using_its_destination() {
        let (a, mut b, mut c) = (Stamp::default(), Stamp::default(), Stamp::default());
        c.copy_from(2, b);
        assert!(c.matches(2, b));
        b.copy_from(1, a);
        assert!(!c.matches(2, b));
        c.copy_from(2, b);
        assert!(c.matches(2, b));
    }
}
