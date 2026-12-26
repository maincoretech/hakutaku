#![deny(missing_docs)]

//! Hakutaku's minimal game-runtime reader.

pub mod async_io;
mod cache;
/// Cryptographic key derivation, authentication, and wire-domain helpers.
pub mod crypto;
mod error;
/// Normative Hakutaku v2 wire-format records and codecs.
pub mod format;
/// Random-access file and immutable segment-source abstractions.
pub mod io;
mod package;

pub use async_io::ReadExecutor;
pub use error::{Error, Result};
pub use format::{AccessClass, Availability, ProjectId, SegmentId};
pub use io::{
    DirectorySegmentSource, FileRegion, LocalFile, MemoryFile, PositionedFile,
    SEGMENT_FILE_EXTENSION, SegmentSource, segment_file_name,
};
pub use package::{
    Asset, AssetCursor, AssetInfo, AssetReadSession, AssetSlice, OpenPolicy, Package,
    ResourceBudget, SegmentInfo,
};
