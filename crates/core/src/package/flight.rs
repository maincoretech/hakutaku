//! Coordinate concurrent misses without holding a cache lock across I/O.
use super::{BlockData, BlockKey, lock};
use std::collections::{HashMap, hash_map::Entry};
use std::sync::{Arc, Mutex, OnceLock};

type Completion = Arc<OnceLock<Option<Arc<Vec<u8>>>>>;
type Shard = Mutex<HashMap<BlockKey, Completion>>;

#[derive(Default)]
pub(super) struct Flights([Shard; 32]);

pub(super) struct Loader<'a> {
    shard: &'a Shard,
    key: BlockKey,
    done: Completion,
}

impl Flights {
    // Only the first block of a request may wait. A batch stops at any
    // occupied neighbor, so overlapping reads cannot wait on one another.
    pub(super) fn reserve(&self, key: BlockKey) -> Result<Loader<'_>, Completion> {
        let shard = &self.0[key.block_ordinal as usize % self.0.len()];
        match lock(shard).entry(key) {
            Entry::Occupied(entry) => Err(Arc::clone(entry.get())),
            Entry::Vacant(entry) => {
                let done = Arc::new(OnceLock::new());
                entry.insert(Arc::clone(&done));
                Ok(Loader { shard, key, done })
            }
        }
    }
}

impl Loader<'_> {
    pub(super) fn publish(self, data: BlockData) -> BlockData {
        // Remove under the same lock as reserve before checking for waiters.
        let removed = lock(self.shard).remove(&self.key);
        drop(removed);
        if Arc::strong_count(&self.done) > 1 {
            let bytes = data.into_shared();
            let _ = self.done.set(Some(Arc::clone(&bytes)));
            BlockData::Shared(bytes)
        } else {
            let _ = self.done.set(None);
            data
        }
    }
}

impl Drop for Loader<'_> {
    fn drop(&mut self) {
        if self.done.get().is_none() {
            lock(self.shard).remove(&self.key);
            // I/O failure, abandoned lookahead or unwind. Waiters retry
            // through the normal lookup path and get their own typed errors.
            let _ = self.done.set(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ResourceBudget;
    use crate::package::tests::package_with_budget;
    use std::time::{Duration, Instant};

    #[test]
    fn overlapping_uncached_reads_share_the_verified_allocation_and_retry_abandoned_loads() {
        let (package, reference) = package_with_budget(ResourceBudget::cache_disabled());
        let asset = package.asset("a").unwrap();
        let key = BlockKey::from(&reference);
        let flights = &package.inner.flights;
        let loader = flights.reserve(key).unwrap();
        let waiting = flights.reserve(key).err().unwrap();
        drop(loader);
        assert!(waiting.wait().is_none());

        std::thread::scope(|scope| {
            let loader = flights.reserve(key).unwrap();
            let readers: Vec<_> = (0..4)
                .map(|_| scope.spawn(|| asset.read_shared_at(0, 4).unwrap().unwrap()))
                .collect();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Arc::strong_count(&loader.done) < readers.len() + 2 {
                assert!(Instant::now() < deadline, "readers did not join the flight");
                std::thread::yield_now();
            }
            package.trim();
            let bytes = package
                .inner
                .load_block_uncached(&reference, &mut Default::default())
                .unwrap();
            let result = loader.publish(BlockData::Owned(bytes));
            for task in readers {
                let view = task.join().unwrap();
                assert!(std::ptr::eq(result.as_ref(), view.as_ref()));
            }
        });
    }
}
