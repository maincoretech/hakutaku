//! Host-scheduled reads. The host chooses the blocking pool, queue limits
//! and cancellation policy. Core owns no executor or worker threads.
use crate::{Asset, Error, Result};

/// Schedules synchronous storage and decode work off the polling thread.
/// Implementations must propagate submission and worker failures to the future.
/// Jobs own their inputs so dropping a future never invalidates a running read.
pub trait ReadExecutor {
    /// Run the job once on a host worker and resolve with its result.
    fn submit<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> impl Future<Output = Result<T>> + Send;
}

impl Asset {
    /// Reads an owned range on the supplied executor, clamped to EOF.
    ///
    /// # Errors
    ///
    /// Propagates scheduling, allocation, range, backend and validation errors.
    pub async fn read_at_async(
        &self,
        executor: &impl ReadExecutor,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>> {
        let remaining = self.len().checked_sub(offset).ok_or(Error::InvalidRange)?;
        let len = remaining.min(len as u64) as usize;
        if len == 0 {
            return Ok(Vec::new());
        }
        let asset = self.clone();
        executor
            .submit(move || {
                let mut bytes = Vec::new();
                bytes
                    .try_reserve_exact(len)
                    .map_err(|_| Error::LimitExceeded("asset allocation"))?;
                bytes.resize(len, 0);
                let read = asset.read_at(offset, &mut bytes)?;
                bytes.truncate(read);
                Ok(bytes)
            })
            .await
    }

    /// Schedules bounded prefetching on the host executor.
    ///
    /// # Errors
    ///
    /// Propagates scheduling and [`Asset::prefetch_range`] errors.
    pub async fn prefetch_range_async(
        &self,
        executor: &impl ReadExecutor,
        offset: u64,
        len: usize,
    ) -> Result<()> {
        let asset = self.clone();
        executor
            .submit(move || asset.prefetch_range(offset, len))
            .await
    }
}
