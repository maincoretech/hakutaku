//! Group adjacent physical reads. Only authenticated blocks enter a window.
use super::flight::Loader;
use super::{
    AccessClass, Asset, BlockData, BlockKey, BlockMapReader, BlockReader, BlockRef, CursorBlock,
    Error, PackageInner, Result,
};
use std::collections::VecDeque;
use std::sync::Arc;

const MAX_BLOCKS: usize = 32;
const MAX_BYTES: usize = 256 * 1024;
const INITIAL_LIMIT: usize = 64 * 1024;
const STEADY_AFTER: u64 = 256 * 1024;
const STREAM_LIMIT: usize = 128 * 1024;

#[derive(Default)]
pub(super) struct ReadWindow {
    ready: VecDeque<CursorBlock>,
    last_end: Option<u64>,
    sequential: u8,
    run_start: u64,
    previous_run: Option<u64>,
    repeated: bool,
    scratch: Vec<u8>,
    single_only: bool,
}

impl ReadWindow {
    // Reports a discontinuity only after a successful read.
    pub(super) fn begin(&mut self, offset: u64) -> bool {
        let previous = self.last_end.take();
        if previous == Some(offset) {
            self.sequential = self.sequential.saturating_add(1);
            false
        } else {
            // Independent single reads are not playback, even at a fixed size.
            let run = previous
                .filter(|_| self.sequential > 0)
                .map(|end| end - self.run_start);
            self.repeated = run.is_some() && run == self.previous_run;
            self.previous_run = run;
            self.run_start = offset;
            self.sequential = 0;
            self.ready.clear();
            previous.is_some()
        }
    }

    // Entries were validated for this asset when the contiguous range was read.
    pub(super) fn take_ready(&mut self, offset: u64) -> Option<CursorBlock> {
        if self.ready.front()?.reference.logical_offset != offset {
            self.ready.clear();
            return None;
        }
        self.ready.pop_front()
    }

    pub(super) fn finish(&mut self, end: u64) {
        self.last_end = Some(end);
    }

    fn lookahead(&self, end: u64, block: usize, budget: usize) -> usize {
        let consumed = end - self.run_start;
        let limit = budget.min(if consumed >= STEADY_AFTER {
            STREAM_LIMIT
        } else {
            INITIAL_LIMIT
        });
        // Stop at the last observed burst length. After two matching runs,
        // coalesce the next burst early, without waiting for the ramp-up.
        let mut allowance = limit;
        if let Some(last) = self.previous_run
            && let Some(left) = last.checked_sub(consumed)
        {
            allowance = left.min(limit as u64) as usize;
            if self.repeated && last >= 2 * block as u64 {
                return allowance;
            }
        }
        if self.sequential < 2 {
            return 0;
        }
        let blocks = 1 << (self.sequential - 2).min(4);
        (blocks * block).min(allowance)
    }
}

impl From<&BlockRef> for BlockKey {
    fn from(reference: &BlockRef) -> Self {
        Self {
            segment_ordinal: reference.segment_ordinal,
            block_ordinal: reference.segment_block_ordinal,
        }
    }
}

impl PackageInner {
    fn acquire(&self, reference: &BlockRef, access: AccessClass) -> Result<BlockAccess<'_>> {
        let key = BlockKey::from(reference);
        loop {
            if let Some(data) = self.cached_block(reference, access)? {
                return Ok(BlockAccess::Ready(data));
            }
            match self.flights.reserve(key) {
                Ok(loader) => {
                    if let Some(data) = self.cached_block(reference, access)? {
                        return Ok(BlockAccess::Ready(loader.publish(data)));
                    }
                    return Ok(BlockAccess::Load(loader));
                }
                Err(done) => {
                    if let Some(bytes) = done.wait() {
                        if bytes.len() != reference.plain_len as usize {
                            return Err(Error::InvalidFormat("shared block length mismatch"));
                        }
                        return Ok(BlockAccess::Ready(BlockData::Shared(Arc::clone(bytes))));
                    }
                }
            }
        }
    }

    pub(super) fn load_block_buffered(
        &self,
        reference: &BlockRef,
        access: AccessClass,
        reader: &mut BlockReader,
    ) -> Result<BlockData> {
        match self.acquire(reference, access)? {
            BlockAccess::Ready(data) => Ok(data),
            BlockAccess::Load(loader) => self.load_one(reference, access, reader, loader),
        }
    }

    fn load_one(
        &self,
        reference: &BlockRef,
        access: AccessClass,
        reader: &mut BlockReader,
        loader: Loader<'_>,
    ) -> Result<BlockData> {
        let bytes = self.load_block_uncached(reference, reader)?;
        Ok(loader.publish(self.admit_block(reference.into(), access, bytes)))
    }
}

enum BlockAccess<'a> {
    Ready(BlockData),
    Load(Loader<'a>),
}

impl Asset {
    pub(super) fn read_block(
        &self,
        first: &BlockRef,
        end: u64,
        map: &mut BlockMapReader<'_>,
        reader: &mut BlockReader,
    ) -> Result<BlockData> {
        let package = &self.package.inner;
        let access = self.record.access;
        let loader = match package.acquire(first, access)? {
            BlockAccess::Ready(data) => return Ok(data),
            BlockAccess::Load(loader) => loader,
        };
        if reader.batch.single_only {
            return package.load_one(first, access, reader, loader);
        }
        let extra = if access == AccessClass::Streaming && first.plain_len as usize <= INITIAL_LIMIT
        {
            reader.batch.lookahead(
                end,
                first.plain_len as usize,
                package.budget.prefetch_cache_bytes,
            )
        } else {
            0
        };
        let (stored, neighbors) = self.reserve_neighbors(first, end, extra, map)?;
        if neighbors.is_empty() {
            return package.load_one(first, access, reader, loader);
        }
        let segment = package.checked_segment(first)?;
        let handle = reader.segment_handle(package, first.segment_ordinal, &segment)?;
        let mut scratch = std::mem::take(&mut reader.batch.scratch);
        scratch.resize(stored, 0);
        if handle
            .file
            .read_exact_at(first.physical_offset, &mut scratch)
            .is_err()
        {
            // Backends may limit request sizes, or the failure may be in lookahead.
            drop(neighbors);
            reader.batch.single_only = true;
            return package.load_one(first, access, reader, loader);
        }
        let mut remaining = scratch.as_slice();
        let mut first_data = None;
        for (reference, ticket) in std::iter::once((*first, loader)).chain(neighbors) {
            let len = reference.stored_len as usize;
            reader
                .ciphertext_buffer(len)
                .extend_from_slice(&remaining[..len]);
            remaining = &remaining[len..];
            let bytes = match package.decode_block(&reference, &segment, &handle, reader) {
                Ok(bytes) => bytes,
                Err(_) if reference.logical_offset >= end => break,
                Err(error) => return Err(error),
            };
            let data = ticket.publish(package.admit_block((&reference).into(), access, bytes));
            if first_data.is_none() {
                first_data = Some(data);
            } else {
                reader
                    .batch
                    .ready
                    .push_back(CursorBlock { reference, data });
            }
        }
        reader.batch.scratch = scratch;
        Ok(first_data.expect("batch starts with a requested block"))
    }

    // Planning can consult the map and reserve loads, but never reads payloads
    // or waits for another loader while holding the first reservation.
    fn reserve_neighbors(
        &self,
        first: &BlockRef,
        end: u64,
        mut extra: usize,
        map: &mut BlockMapReader<'_>,
    ) -> Result<(usize, Vec<(BlockRef, Loader<'_>)>)> {
        let package = &self.package.inner;
        let access = self.record.access;
        let mut next = first
            .logical_offset
            .checked_add(u64::from(first.plain_len))
            .ok_or(Error::InvalidRange)?;
        let mut stored = first.stored_len as usize;
        let mut plain = first.plain_len as usize;
        let mut neighbors = Vec::new();
        while next < self.len()
            && (next < end || extra > 0)
            && neighbors.len() + 1 < MAX_BLOCKS
            && stored < MAX_BYTES
            && plain < MAX_BYTES
        {
            // Never make a demand read depend on a speculative page or segment.
            let candidate = match self.reference_for_offset(next, map) {
                Ok(candidate) => candidate,
                Err(_) if next >= end => break,
                Err(error) => return Err(error),
            };
            let new_stored = stored + candidate.stored_len as usize;
            let new_plain = plain + candidate.plain_len as usize;
            if candidate.logical_offset != next
                || first.segment_ordinal != candidate.segment_ordinal
                || first.physical_offset.checked_add(stored as u64)
                    != Some(candidate.physical_offset)
                || new_stored > MAX_BYTES
                || new_plain > MAX_BYTES
                || (next >= end && candidate.plain_len as usize > extra)
                || !matches!(package.cached_block(&candidate, access), Ok(None))
                || package.checked_segment(&candidate).is_err()
            {
                break;
            }
            let Ok(ticket) = package.flights.reserve((&candidate).into()) else {
                break;
            };
            // The last demanded block must be decoded in full even for a
            // partial read. Charge only whole additional blocks to lookahead.
            if next >= end {
                extra -= candidate.plain_len as usize;
            }
            neighbors.push((candidate, ticket));
            // reference_for_offset already checked the candidate end.
            next += u64::from(candidate.plain_len);
            stored = new_stored;
            plain = new_plain;
        }
        Ok((stored, neighbors))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_reads_and_abandoned_runs_do_not_train_lookahead() {
        let mut window = ReadWindow::default();
        let block = 8192;
        for offset in [0, 65536, 131072] {
            window.begin(offset);
            window.finish(offset + 32768);
        }
        window.begin(196608);
        assert_eq!(window.lookahead(200704, block, STREAM_LIMIT), 0);
        // An error left this read without a successful finish.
        assert!(!window.begin(0));
        assert_eq!(window.lookahead(4096, block, STREAM_LIMIT), 0);
    }

    #[test]
    fn stable_streams_respect_the_budget_and_relearn_after_a_seek() {
        let mut window = ReadWindow::default();
        let block = 8192;
        for i in 0..32 {
            let offset = i * block as u64;
            window.begin(offset);
            let end = offset + block as u64;
            assert_eq!(window.lookahead(end, block, 0), 0);
            if i == 30 {
                assert_eq!(window.lookahead(end, block, STREAM_LIMIT), INITIAL_LIMIT);
            }
            if i == 31 {
                assert_eq!(window.lookahead(end, block, STREAM_LIMIT), STREAM_LIMIT);
                assert_eq!(window.lookahead(end, block, 3 * block), 3 * block);
            }
            window.finish(end);
        }
        assert!(window.begin(0));
        assert_eq!(window.lookahead(4096, block, STREAM_LIMIT), 0);
    }
}
