use crate::identity::{is_hakutaku_key_file, is_hakutaku_key_magic};
use crate::{Error, Result};
use hakutaku_core::format::{Codec, LayoutKind, validate_canonical_path};
use hakutaku_core::{AccessClass, Package};
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

const VIDEO_BLOCK: usize = 256 * 1024;
const AUDIO_BLOCK: usize = 8 * 1024;
const SHORT_AUDIO_LIMIT: u64 = 1024 * 1024;
pub(crate) const BULK_BLOCK: usize = 1024 * 1024;
pub(crate) const HOT_FILE_LIMIT: u64 = 32 * 1024;
pub(crate) const CONTENT_DEFINED_LIMIT: u64 = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum CompressionPolicy {
    Auto = 0,
    Raw = 1,
}

impl CompressionPolicy {
    pub(crate) const fn accepts(self, codec: Codec) -> bool {
        matches!(self, Self::Auto) || matches!(codec, Codec::Raw)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceClass {
    pub(crate) layout: LayoutKind,
    pub(crate) fixed_block_len: u32,
    pub(crate) access: AccessClass,
    pub(crate) compression: CompressionPolicy,
}

pub(crate) struct SourceFile {
    pub(crate) host_path: PathBuf,
    pub(crate) logical_path: String,
    pub(crate) len: u64,
    stamp: SourceStamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourceStamp {
    pub(crate) len: u64,
    pub(crate) modified: Option<(u64, u32)>,
    #[cfg(unix)]
    pub(crate) device: u64,
    #[cfg(unix)]
    pub(crate) inode: u64,
}

impl SourceStamp {
    fn from_metadata(metadata: &Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Self {
            len: metadata.len(),
            modified: metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| (duration.as_secs(), duration.subsec_nanos())),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        }
    }

    fn matches(&self, metadata: &Metadata) -> bool {
        metadata.is_file() && Self::from_metadata(metadata) == *self
    }
}

impl SourceFile {
    pub(crate) fn open_checked(&self) -> Result<File> {
        let file = File::open(&self.host_path)?;
        self.validate_open_file(&file)?;
        Ok(file)
    }

    // Check the actual bytes passed to the packer. All first chunks must
    // include the complete magic when the source is at least eight bytes.
    pub(crate) fn read_chunk(
        &self,
        file: &mut File,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<usize> {
        let remaining = self
            .len
            .checked_sub(offset)
            .ok_or_else(|| Error::InvalidInput("source offset exceeds file length".into()))?;
        if buffer.is_empty() && remaining > 0 {
            return Err(Error::InvalidInput("empty source buffer".into()));
        }
        let len = remaining.min(buffer.len() as u64) as usize;
        let bytes = &mut buffer[..len];
        file.read_exact(bytes)?;
        if offset == 0 && self.len >= 8 {
            let magic = bytes
                .first_chunk::<8>()
                .ok_or_else(|| Error::InvalidInput("first source buffer is too small".into()))?;
            if is_hakutaku_key_magic(magic) {
                return Err(Error::InvalidInput(format!(
                    "Hakutaku key material cannot be packaged as a resource: {}",
                    self.host_path.display()
                )));
            }
        }
        Ok(len)
    }

    pub(crate) fn validate_open_file(&self, file: &File) -> Result<()> {
        if !self.stamp.matches(&file.metadata()?) {
            return Err(Error::InvalidInput(format!(
                "source changed while packing: {}",
                self.host_path.display()
            )));
        }
        Ok(())
    }

    pub(crate) fn matches_asset(
        &self,
        package: &Package,
        source_buffer: &mut [u8],
        release_buffer: &mut [u8],
    ) -> Result<bool> {
        let asset = package.asset(&self.logical_path)?;
        if asset.len() != self.len {
            return Ok(false);
        }
        let mut source_file = self.open_checked()?;
        let mut released = asset.cursor();
        let mut offset = 0;
        let capacity = source_buffer.len().min(release_buffer.len());
        while offset < self.len {
            let chunk =
                self.read_chunk(&mut source_file, offset, &mut source_buffer[..capacity])?;
            released.read_exact(&mut release_buffer[..chunk])?;
            if source_buffer[..chunk] != release_buffer[..chunk] {
                return Ok(false);
            }
            offset += chunk as u64;
        }
        self.validate_open_file(&source_file)?;
        Ok(true)
    }

    pub(crate) const fn stamp(&self) -> SourceStamp {
        self.stamp
    }

    #[cfg(test)]
    pub(crate) fn test(logical_path: impl Into<String>, len: u64) -> Self {
        Self {
            host_path: PathBuf::new(),
            logical_path: logical_path.into(),
            len,
            stamp: SourceStamp {
                len,
                modified: None,
                #[cfg(unix)]
                device: 0,
                #[cfg(unix)]
                inode: 0,
            },
        }
    }
}

pub(crate) fn classify(source: &SourceFile) -> SourceClass {
    let extension = source
        .logical_path
        .rsplit_once('.')
        .map_or("", |(_, extension)| extension)
        .to_ascii_lowercase();
    let audio = matches!(extension.as_str(), "mp3" | "ogg" | "opus" | "flac" | "wav");
    let video = matches!(extension.as_str(), "mp4" | "webm" | "mkv" | "mov" | "m4v");
    let already_compressed = matches!(
        extension.as_str(),
        "webp"
            | "png"
            | "jpg"
            | "jpeg"
            | "avif"
            | "opus"
            | "mp3"
            | "ogg"
            | "flac"
            | "mp4"
            | "webm"
            | "mkv"
            | "mov"
            | "m4v"
    );
    let compression = if already_compressed {
        CompressionPolicy::Raw
    } else {
        CompressionPolicy::Auto
    };
    if video || audio {
        let long_lived_audio = source.logical_path.split('/').any(|component| {
            component.eq_ignore_ascii_case("bgm") || component.eq_ignore_ascii_case("music")
        });
        let access = if video || long_lived_audio || source.len > SHORT_AUDIO_LIMIT {
            AccessClass::Streaming
        } else {
            AccessClass::Transient
        };
        return SourceClass {
            layout: LayoutKind::Fixed,
            fixed_block_len: if audio { AUDIO_BLOCK } else { VIDEO_BLOCK } as u32,
            access,
            compression,
        };
    }
    if source.len <= HOT_FILE_LIMIT {
        let fixed = u32::try_from(source.len.max(1)).unwrap_or(1);
        return SourceClass {
            layout: LayoutKind::Fixed,
            fixed_block_len: fixed,
            access: AccessClass::Hot,
            compression,
        };
    }
    if source.len <= CONTENT_DEFINED_LIMIT {
        return SourceClass {
            layout: LayoutKind::ContentDefined,
            fixed_block_len: 0,
            access: AccessClass::Normal,
            compression,
        };
    }
    SourceClass {
        layout: LayoutKind::Fixed,
        fixed_block_len: BULK_BLOCK as u32,
        access: AccessClass::Normal,
        compression,
    }
}

pub(crate) fn collect_files(root: &Path) -> Result<Vec<SourceFile>> {
    inventory(root, true)
}

// Strict packing inspects magic on the first actual read of each source.
// Preview and cache hits can skip payload reads, so inspect during inventory.
pub(crate) fn inventory(root: &Path, inspect_headers: bool) -> Result<Vec<SourceFile>> {
    let root = root.canonicalize()?;
    let mut files = Vec::new();
    collect_directory(&root, &root, &mut files, inspect_headers)?;
    files.sort_by(|left, right| left.logical_path.cmp(&right.logical_path));
    Ok(files)
}

fn collect_directory(
    root: &Path,
    directory: &Path,
    files: &mut Vec<SourceFile>,
    inspect_headers: bool,
) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let host_path = entry.path();
        if file_type.is_symlink() {
            return Err(Error::InvalidInput(format!(
                "symbolic links are not package resources: {}",
                host_path.display()
            )));
        }
        if file_type.is_dir() {
            collect_directory(root, &host_path, files, inspect_headers)?;
        } else if file_type.is_file() {
            if inspect_headers && is_hakutaku_key_file(&host_path)? {
                return Err(Error::InvalidInput(format!(
                    "Hakutaku key material cannot be packaged as a resource: {}",
                    host_path.display()
                )));
            }
            let relative = host_path
                .strip_prefix(root)
                .map_err(|_| Error::InvalidInput("resource escaped input root".into()))?;
            let mut logical_path = String::with_capacity(relative.as_os_str().len());
            for component in relative.components() {
                let component = component.as_os_str().to_str().ok_or_else(|| {
                    Error::InvalidInput(format!("path is not UTF-8: {}", relative.display()))
                })?;
                if !logical_path.is_empty() {
                    logical_path.push('/');
                }
                logical_path.push_str(component);
            }
            validate_canonical_path(&logical_path)?;
            let metadata = entry.metadata()?;
            files.push(SourceFile {
                host_path,
                logical_path,
                len: metadata.len(),
                stamp: SourceStamp::from_metadata(&metadata),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("hakutaku-source-{name}-{}", std::process::id()))
    }

    #[test]
    fn first_chunk_rechecks_key_magic_on_the_open_handle() {
        let root = scratch("magic");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("renamed.bin");
        std::fs::write(&path, b"HAKID001not-a-valid-identity").unwrap();
        let metadata = path.metadata().unwrap();
        let source = SourceFile {
            host_path: path,
            logical_path: "renamed.bin".into(),
            len: metadata.len(),
            stamp: SourceStamp::from_metadata(&metadata),
        };
        let mut file = source.open_checked().unwrap();
        assert!(source.read_chunk(&mut file, 0, &mut [0; 32]).is_err());
        let mut file = source.open_checked().unwrap();
        assert!(source.read_chunk(&mut file, 0, &mut []).is_err());
        assert!(source.read_chunk(&mut file, 0, &mut [0; 7]).is_err());
        assert!(
            source
                .read_chunk(&mut file, source.len + 1, &mut [0; 8])
                .is_err()
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn source_scan_rejects_non_utf8_names() {
        use std::os::unix::ffi::OsStringExt;

        let root = scratch("non-utf8");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        if std::fs::write(
            root.join(std::ffi::OsString::from_vec(vec![0xff])),
            b"asset",
        )
        .is_err()
        {
            // Some macOS volumes reject non-UTF-8 names before Hakutaku sees them.
            std::fs::remove_dir_all(root).unwrap();
            return;
        }
        assert!(collect_files(&root).is_err());
        std::fs::remove_dir_all(root).unwrap();
    }
}
