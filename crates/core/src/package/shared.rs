//! Owned, read-only views over authenticated plaintext.
use super::{Asset, BlockMapReader, BlockReader, Error, Result};
use std::ops::Range;
use std::sync::Arc;

/// Plaintext in a single authenticated block. Clones share storage, including
/// after a package trim. Keeping a small view alive pins its entire block.
#[derive(Clone)]
pub struct AssetSlice {
    bytes: Arc<Vec<u8>>,
    range: Range<usize>,
}

impl AsRef<[u8]> for AssetSlice {
    fn as_ref(&self) -> &[u8] {
        &self.bytes[self.range.clone()]
    }
}

impl Asset {
    /// Shares up to `len` bytes starting at `offset`, stopping at the first
    /// block boundary. Returns `None` at EOF or for a zero-length request.
    /// Advance by the returned slice length to continue across blocks.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid offsets, unavailable data or failed validation.
    pub fn read_shared_at(&self, offset: u64, len: usize) -> Result<Option<AssetSlice>> {
        let remaining = self.len().checked_sub(offset).ok_or(Error::InvalidRange)?;
        if remaining == 0 || len == 0 {
            return Ok(None);
        }
        let package = &self.package.inner;
        let reference = self.reference_for_offset(offset, &mut BlockMapReader::new(package))?;
        let bytes = package
            .load_block_buffered(&reference, self.record.access, &mut BlockReader::default())?
            .into_shared();
        let start = (offset - reference.logical_offset) as usize;
        let count = (remaining.min(len as u64) as usize).min(bytes.len() - start);
        Ok(Some(AssetSlice {
            bytes,
            range: start..start + count,
        }))
    }
}
