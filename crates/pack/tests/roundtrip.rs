use hakutaku_core::crypto::{self, Aes256Key, ProjectKeys};
use hakutaku_core::format::{Catalog, Codec, SnapshotHeader, map_page_record, validate_map_page};
use hakutaku_core::{
    AccessClass, Availability, Error as CoreError, FileRegion, LocalFile, MemoryFile, OpenPolicy,
    Package, PositionedFile, ResourceBudget, SegmentId, SegmentSource,
};
use hakutaku_pack::{Identity, PackOptions, pack_directory};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "hakutaku-roundtrip-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn embedded_snapshot_scans_each_metadata_page_once_per_pass_without_a_cache() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir(&input).unwrap();
    // Cross both map and reuse page boundaries and end on partial pages.
    let count = hakutaku_core::format::REUSE_PER_PAGE + 3;
    for index in 0..count {
        std::fs::write(input.join(format!("{index:04}.txt")), index.to_string()).unwrap();
    }
    let identity = Identity::generate().unwrap();
    let report = pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();
    assert_eq!(report.block_count as usize, count);
    let snapshot = std::fs::read(output.join("game.haku")).unwrap();
    let header = SnapshotHeader::parse(&snapshot).unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let container = [b"prefix".as_slice(), &snapshot, b"suffix"].concat();
    let backend = Arc::new(CountingFile {
        bytes: container.into(),
        reads: Arc::clone(&reads),
        max_read: usize::MAX,
    });
    let region = FileRegion::new(backend, 6, snapshot.len() as u64).unwrap();
    let package = Package::open(
        Arc::new(region),
        Arc::new(hakutaku_core::DirectorySegmentSource::new(
            output.join("data"),
        )),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    assert_eq!(package.asset_count(), count);
    reads.store(0, Ordering::Relaxed);
    package.verify_metadata().unwrap();
    assert_eq!(reads.swap(0, Ordering::Relaxed), header.page_count as usize);
    assert_eq!(package.reuse_records().unwrap().len(), count);
    assert_eq!(reads.swap(0, Ordering::Relaxed), header.page_count as usize);
    package.verify().unwrap();
    let maps = count.div_ceil(hakutaku_core::format::BLOCKS_PER_MAP_PAGE);
    assert_eq!(
        reads.load(Ordering::Relaxed),
        header.page_count as usize + maps
    );
}

#[test]
fn embedded_segment_uses_an_owned_handle_and_relative_offsets() {
    struct EmbeddedSegment(SegmentId, Arc<FileRegion>);
    impl SegmentSource for EmbeddedSegment {
        fn open(&self, id: SegmentId) -> hakutaku_core::Result<Arc<dyn PositionedFile>> {
            if self.0 != id {
                return Err(CoreError::SegmentUnavailable(id));
            }
            Ok(self.1.clone())
        }
    }

    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir(&input).unwrap();
    let content = pseudo_random_bytes(320_000);
    std::fs::write(input.join("voice.opus"), &content).unwrap();
    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();
    let snapshot = output.join("game.haku");
    let local = Package::open_directory(
        &snapshot,
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::default(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    let id = local.segment_ids().unwrap()[0];
    let bytes = std::fs::read(
        output
            .join("data")
            .join(hakutaku_core::segment_file_name(id)),
    )
    .unwrap();
    let container = scratch.0.join("container");
    std::fs::write(&container, [b"abc".as_slice(), &bytes, b"XYZ"].concat()).unwrap();
    let file = LocalFile::from_file(std::fs::File::open(container).unwrap()).unwrap();
    let region = FileRegion::new(Arc::new(file), 3, bytes.len() as u64).unwrap();
    let package = Package::open(
        Arc::new(MemoryFile(std::fs::read(snapshot).unwrap().into())),
        Arc::new(EmbeddedSegment(id, Arc::new(region))),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    package.verify().unwrap();
    assert_eq!(
        package.asset("voice.opus").unwrap().read().unwrap(),
        content
    );
}

#[test]
fn full_incremental_and_unchanged_roundtrip() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(input.join("script")).unwrap();
    std::fs::create_dir_all(input.join("video")).unwrap();
    std::fs::write(input.join("empty.txt"), []).unwrap();
    std::fs::write(
        input.join("script/main.json"),
        "dialogue line\n".repeat(20_000),
    )
    .unwrap();
    let video = pseudo_random_bytes(700_000);
    std::fs::write(input.join("video/opening.mp4"), &video).unwrap();

    let identity_path = scratch.0.join("publisher.hakutaku-key");
    Identity::generate().unwrap().save(&identity_path).unwrap();
    let identity = Identity::load(&identity_path).unwrap();
    let mut options = PackOptions::new(&input, &output);
    options.segment_target_bytes = 1024 * 1024;
    let first = pack_directory(&options, &identity).unwrap();
    assert!(first.changed);
    assert!(first.new_blocks > 0);
    assert_eq!(first.reused_blocks, 0);
    assert_release_matches(&input, &output, &identity);

    std::fs::write(
        input.join("script/main.json"),
        format!("{}changed\n", "dialogue line\n".repeat(20_000)),
    )
    .unwrap();
    let second = pack_directory(&options, &identity).unwrap();
    assert!(second.changed);
    assert!(second.reused_blocks > 0);
    assert!(second.new_blocks > 0);
    assert_release_matches(&input, &output, &identity);

    let unchanged = pack_directory(&options, &identity).unwrap();
    assert!(!unchanged.changed);
    assert_eq!(unchanged.release_sequence, second.release_sequence);
}

#[test]
fn full_verification_rejects_corrupt_map_and_reuse_pages() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir(&input).unwrap();
    std::fs::write(input.join("a.txt"), b"hello").unwrap();
    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();
    let snapshot = output.join("game.haku");
    let original = std::fs::read(&snapshot).unwrap();
    let header = SnapshotHeader::parse(&original).unwrap();
    for offset in [header.page_region_offset as usize, original.len() - 1] {
        let mut corrupt = original.clone();
        corrupt[offset] ^= 1;
        std::fs::write(&snapshot, corrupt).unwrap();
        let package = Package::open_directory(
            &snapshot,
            output.join("data"),
            identity.root_key(),
            identity.public_key(),
            ResourceBudget::default(),
            OpenPolicy::TrustFirstRelease,
        )
        .unwrap();
        package.verify_segments().unwrap();
        assert!(package.verify().is_err());
    }
    std::fs::write(&snapshot, original).unwrap();
    Package::open_directory(
        &snapshot,
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::default(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap()
    .verify()
    .unwrap();
}

#[test]
fn unchanged_strict_build_rechecks_payloads_and_sources() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir(&input).unwrap();
    let path = input.join("a.txt");
    std::fs::write(&path, b"hello").unwrap();
    let identity = Identity::generate().unwrap();
    let options = PackOptions::new(&input, &output);
    pack_directory(&options, &identity).unwrap();
    let snapshot = std::fs::read(output.join("game.haku")).unwrap();
    let segment = std::fs::read_dir(output.join("data"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let original = std::fs::read(&segment).unwrap();
    std::fs::remove_file(&segment).unwrap();
    assert!(pack_directory(&options, &identity).is_err());
    let mut corrupt = original.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    std::fs::write(&segment, corrupt).unwrap();
    assert!(pack_directory(&options, &identity).is_err());
    std::fs::write(&segment, original).unwrap();
    assert!(!pack_directory(&options, &identity).unwrap().changed);
    let result = hakutaku_pack::pack_directory_with_progress(&options, &identity, |progress| {
        if progress.phase == "Verifying" {
            std::fs::write(&path, b"world").unwrap();
        }
    });
    assert!(result.is_err());
    assert_eq!(std::fs::read(output.join("game.haku")).unwrap(), snapshot);
    let mut invalid = options;
    invalid.incremental = false;
    invalid.development_cache = true;
    assert!(pack_directory(&invalid, &identity).is_err());
}

#[test]
fn failed_cross_block_reads_preserve_cursor_position() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir(&input).unwrap();
    let video = pseudo_random_bytes(2 * 256 * 1024);
    std::fs::write(input.join("opening.mp4"), &video).unwrap();
    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();
    let original = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    let segments = original
        .segment_ids()
        .unwrap()
        .into_iter()
        .map(|id| {
            let mut bytes = std::fs::read(output.join("data").join(format!("{id}.taku"))).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            (id, Arc::<[u8]>::from(bytes))
        })
        .collect();
    let package = Package::open(
        Arc::new(MemoryFile(Arc::from(
            std::fs::read(output.join("game.haku")).unwrap(),
        ))),
        Arc::new(MemorySegments(segments)),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    let asset = package.asset("opening.mp4").unwrap();
    let mut cursor = asset.cursor();
    let mut bytes = vec![0; video.len()];
    assert!(cursor.read(&mut bytes).is_err());
    assert_eq!(cursor.position(), 0);
    cursor.read_exact(&mut bytes[..256 * 1024]).unwrap();
    assert_eq!(&bytes[..256 * 1024], &video[..256 * 1024]);
    assert!(cursor.read(&mut bytes).is_err());
    assert_eq!(cursor.position(), 256 * 1024);
    assert!(asset.read_session().read_at(0, &mut bytes).is_err());
}

#[test]
fn returned_build_plan_matches_committed_inventory_in_every_mode() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(input.join("voice")).unwrap();
    std::fs::write(input.join("voice/a.opus"), b"short voice").unwrap();
    std::fs::write(input.join("script.json"), b"{}").unwrap();
    std::fs::write(input.join("empty"), []).unwrap();
    let identity = Identity::generate().unwrap();
    let keys = identity.runtime_key_material().unwrap();
    let mut options = PackOptions::new(&input, &output);
    options.deferred_prefixes.push("voice".into());
    for (incremental, cached) in [
        (true, false),
        (true, false),
        (true, true),
        (true, true),
        (false, false),
    ] {
        options.incremental = incremental;
        options.development_cache = cached;
        let (report, plan) =
            hakutaku_pack::pack_directory_with_plan(&options, &identity, |_| {}).unwrap();
        assert_eq!(plan.previous_release, Some(report.release_sequence));
        assert_eq!(
            plan,
            hakutaku_pack::plan_directory_after_pack(&options, &keys).unwrap()
        );
    }
    std::fs::remove_file(input.join("empty")).unwrap();
    std::fs::write(input.join("script.json"), b"changed").unwrap();
    let (_, plan) = hakutaku_pack::pack_directory_with_plan(&options, &identity, |_| {}).unwrap();
    assert_eq!(plan.assets.len(), 2);
    assert_eq!(
        plan,
        hakutaku_pack::plan_directory_after_pack(&options, &keys).unwrap()
    );
}

#[test]
fn streaming_cursor_keeps_the_previous_block_for_short_backward_seeks() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(&input).unwrap();
    let video = pseudo_random_bytes(700_000);
    std::fs::write(input.join("opening.mp4"), &video).unwrap();
    let normal = pseudo_random_bytes(700_001);
    std::fs::write(input.join("normal.bin"), &normal).unwrap();

    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();
    let directory_package = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let segments = directory_package
        .segment_ids()
        .unwrap()
        .into_iter()
        .map(|id| {
            let bytes = std::fs::read(output.join("data").join(format!("{id}.taku"))).unwrap();
            (id, Arc::<[u8]>::from(bytes))
        })
        .collect();
    let package = Package::open(
        Arc::new(MemoryFile(Arc::from(
            std::fs::read(output.join("game.haku")).unwrap(),
        ))),
        Arc::new(CountingSegments {
            segments,
            reads: Arc::clone(&reads),
            max_read: usize::MAX,
        }),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget {
            prefetch_cache_bytes: 256 * 1024,
            ..ResourceBudget::cache_disabled()
        },
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();

    let asset = package.asset("opening.mp4").unwrap();
    let mut normal_cursor = package.asset("normal.bin").unwrap().cursor();
    let mut decoded_normal = Vec::new();
    normal_cursor.read_to_end(&mut decoded_normal).unwrap();
    assert_eq!(decoded_normal, normal);
    let mut normal_session = package.asset("normal.bin").unwrap().read_session();
    let mut normal_byte = [0_u8];
    for offset in [0, 300_000, 600_000, 0] {
        normal_session.read_at(offset, &mut normal_byte).unwrap();
        assert_eq!(normal_byte[0], normal[offset as usize]);
    }
    assert!(asset.prefetch_range(asset.len() + 1, 1).is_err());
    asset.prefetch_range(asset.len(), 1).unwrap();
    asset.prefetch_range(0, 0).unwrap();
    directory_package
        .asset("opening.mp4")
        .unwrap()
        .prefetch_range(0, 1)
        .unwrap();
    let mut cursor = asset.cursor();
    let mut byte = [0_u8];
    cursor.read_exact(&mut byte).unwrap();
    assert_eq!(byte[0], video[0]);
    cursor.seek(SeekFrom::Start(256 * 1024)).unwrap();
    cursor.read_exact(&mut byte).unwrap();
    assert_eq!(byte[0], video[256 * 1024]);
    let reads_after_two_blocks = reads.load(Ordering::Relaxed);

    cursor.seek(SeekFrom::Start(0)).unwrap();
    cursor.read_exact(&mut byte).unwrap();
    assert_eq!(byte[0], video[0]);
    assert_eq!(reads.load(Ordering::Relaxed), reads_after_two_blocks);

    package.trim();
    let mut session = asset.read_session();
    session.read_at(0, &mut byte).unwrap();
    session.read_at(256 * 1024, &mut byte).unwrap();
    let session_reads_after_two_blocks = reads.load(Ordering::Relaxed);
    session.read_at(0, &mut byte).unwrap();
    assert_eq!(byte[0], video[0]);
    assert_eq!(
        reads.load(Ordering::Relaxed),
        session_reads_after_two_blocks
    );

    asset.prefetch_range(512 * 1024, 1).unwrap();
    asset.prefetch_range(512 * 1024, 1).unwrap();
    let reads_after_prefetch = reads.load(Ordering::Relaxed);
    let mut prefetched_cursor = asset.cursor();
    prefetched_cursor.seek(SeekFrom::Start(512 * 1024)).unwrap();
    prefetched_cursor.read_exact(&mut byte).unwrap();
    assert_eq!(byte[0], video[512 * 1024]);
    assert_eq!(reads.load(Ordering::Relaxed), reads_after_prefetch);
}

#[test]
fn caller_policy_rejects_a_validly_signed_rollback() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(input.join("script.json"), b"version one").unwrap();
    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();

    let rejected = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::requiring(2),
    );
    assert!(matches!(
        rejected,
        Err(CoreError::ReleaseRollback {
            minimum: 2,
            actual: 1
        })
    ));
}

#[test]
fn full_rebuild_preserves_release_order_and_recovers_missing_segments() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir(&input).unwrap();
    std::fs::write(input.join("voice.opus"), pseudo_random_bytes(1024)).unwrap();
    let identity = Identity::generate().unwrap();
    let mut options = PackOptions::new(&input, &output);
    assert_eq!(
        pack_directory(&options, &identity)
            .unwrap()
            .release_sequence,
        1
    );
    std::fs::write(input.join("script.txt"), b"updated").unwrap();
    assert_eq!(
        pack_directory(&options, &identity)
            .unwrap()
            .release_sequence,
        2
    );

    // Full reconstruction needs the authenticated snapshot, not old payloads.
    let old = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::default(),
        OpenPolicy::RequireAtLeast(2),
    )
    .unwrap();
    let old_ids = old.segment_ids().unwrap();
    drop(old);
    std::fs::remove_file(
        output
            .join("data")
            .join(hakutaku_core::segment_file_name(old_ids[0])),
    )
    .unwrap();
    options.incremental = false;
    for expected_sequence in [3, 4] {
        let report = pack_directory(&options, &identity).unwrap();
        assert!(report.changed);
        assert_eq!(report.release_sequence, expected_sequence);
        assert_eq!(report.reused_blocks, 0);
        assert!(report.new_blocks > 0);
        let package = Package::open_directory(
            output.join("game.haku"),
            output.join("data"),
            identity.root_key(),
            identity.public_key(),
            ResourceBudget::default(),
            OpenPolicy::RequireAtLeast(expected_sequence),
        )
        .unwrap();
        package.verify_segments().unwrap();
        assert_eq!(
            package.asset("script.txt").unwrap().read().unwrap(),
            b"updated"
        );
        assert_eq!(
            package.asset("voice.opus").unwrap().read().unwrap(),
            pseudo_random_bytes(1024)
        );
        assert!(
            package
                .segment_ids()
                .unwrap()
                .iter()
                .all(|id| !old_ids.contains(id))
        );
    }
}

#[test]
fn runtime_material_reconstructs_the_identity_key() {
    let identity = Identity::generate().unwrap();
    let material = identity.runtime_key_material().unwrap();
    let reconstructed =
        std::array::from_fn(|index| material.key_share_a[index] ^ material.key_share_b[index]);
    assert_eq!(reconstructed, identity.root_key());
    assert_eq!(material.public_key, identity.public_key());
}

#[test]
fn concurrent_identity_creation_never_overwrites_a_winner() {
    let scratch = Scratch::new();
    let path = scratch.0.join("publisher.hakutaku-key");
    let barrier = Arc::new(Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            std::thread::spawn(move || {
                let identity = Identity::generate().unwrap();
                barrier.wait();
                identity.save(path)
            })
        })
        .collect();
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();

    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(results.iter().filter(|result| result.is_err()).count(), 1);
    Identity::load(path).unwrap();
}

#[test]
fn committed_snapshot_removes_only_unreferenced_segment_files() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(input.join("asset.bin"), vec![1_u8; 100_000]).unwrap();
    let identity = Identity::generate().unwrap();
    let options = PackOptions::new(&input, &output);
    pack_directory(&options, &identity).unwrap();

    let data = output.join("data");
    let old_segments = segment_files(&data);
    assert_eq!(old_segments.len(), 1);
    std::fs::write(data.join("notes.txt"), "keep me").unwrap();

    std::fs::write(input.join("asset.bin"), vec![2_u8; 100_000]).unwrap();
    pack_directory(&options, &identity).unwrap();

    let new_segments = segment_files(&data);
    assert_eq!(new_segments.len(), 1);
    assert_ne!(old_segments, new_segments);
    assert!(data.join("notes.txt").is_file());
}

#[test]
fn first_release_deduplicates_identical_chunks() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(&input).unwrap();
    let repeated = pseudo_random_bytes(100_000);
    std::fs::write(input.join("a.bin"), &repeated).unwrap();
    std::fs::write(input.join("b.bin"), &repeated).unwrap();
    let identity = Identity::generate().unwrap();

    let report = pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();

    assert_eq!(report.block_count, 2);
    assert_eq!(report.new_blocks, 1);
    assert_eq!(report.reused_blocks, 1);
    let package = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::memory_constrained(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    assert_eq!(package.asset("a.bin").unwrap().read().unwrap(), repeated);
    assert_eq!(
        package.asset("b.bin").unwrap().read().unwrap(),
        package.asset("a.bin").unwrap().read().unwrap()
    );
}

#[test]
fn deferred_segments_are_isolated_and_can_arrive_after_snapshot_open() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(input.join("core")).unwrap();
    std::fs::create_dir_all(input.join("dlc")).unwrap();
    std::fs::write(input.join("core/config.json"), b"{\"start\":\"main\"}").unwrap();
    std::fs::write(input.join("dlc/movie.mp4"), pseudo_random_bytes(700_000)).unwrap();
    let identity = Identity::generate().unwrap();
    let mut options = PackOptions::new(&input, &output);
    options.deferred_prefixes.push("dlc".into());
    pack_directory(&options, &identity).unwrap();

    let local = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::memory_constrained(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    let assets = local.list_assets().unwrap();
    assert_eq!(assets[0].access, AccessClass::Hot);
    assert_eq!(assets[1].access, AccessClass::Streaming);
    let segments = local.list_segments().unwrap();
    assert!(
        segments
            .iter()
            .any(|segment| segment.availability == Availability::Required)
    );
    let deferred = segments
        .iter()
        .find(|segment| segment.availability == Availability::Deferred)
        .copied()
        .unwrap();

    let snapshot: Arc<[u8]> = std::fs::read(output.join("game.haku")).unwrap().into();
    let required_segments = segments
        .iter()
        .filter(|segment| segment.availability == Availability::Required)
        .map(|segment| {
            let bytes: Arc<[u8]> =
                std::fs::read(output.join("data").join(format!("{}.taku", segment.id)))
                    .unwrap()
                    .into();
            (segment.id, bytes)
        })
        .collect();
    let package = Package::open(
        Arc::new(MemoryFile(snapshot)),
        Arc::new(MemorySegments(required_segments)),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::memory_constrained(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    assert_eq!(
        package.asset("core/config.json").unwrap().read().unwrap(),
        b"{\"start\":\"main\"}"
    );
    assert!(matches!(
        package.asset("dlc/movie.mp4").unwrap().read(),
        Err(CoreError::SegmentUnavailable(id)) if id == deferred.id
    ));
    assert!(
        matches!(package.verify(), Err(CoreError::SegmentUnavailable(id)) if id == deferred.id)
    );
}

#[test]
fn snapshot_signature_rejects_tampering() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(input.join("asset.bin"), pseudo_random_bytes(100_000)).unwrap();
    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();

    let snapshot = output.join("game.haku");
    let mut bytes = std::fs::read(&snapshot).unwrap();
    bytes[220] ^= 0x80;
    std::fs::write(&snapshot, bytes).unwrap();
    let result = Package::open_directory(
        &snapshot,
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::TrustFirstRelease,
    );
    assert!(result.is_err());
}

fn segment_files(directory: &Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(directory)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            name.ends_with(".taku").then_some(name)
        })
        .collect();
    names.sort();
    names
}

#[test]
fn extracted_content_key_cannot_forge_the_signed_block_commitment() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(input.join("asset.bin"), pseudo_random_bytes(100_000)).unwrap();
    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();

    let snapshot_bytes = std::fs::read(output.join("game.haku")).unwrap();
    let header =
        SnapshotHeader::parse(&snapshot_bytes[..hakutaku_core::format::SNAPSHOT_HEADER_SIZE])
            .unwrap();
    let keys = ProjectKeys::new(identity.root_key(), identity.project_id());
    let snapshot_key_bytes = keys.snapshot_key(&header.snapshot_salt);
    let snapshot_key = Aes256Key::new(&snapshot_key_bytes).unwrap();
    let catalog_end =
        hakutaku_core::format::SNAPSHOT_HEADER_SIZE + header.catalog_stored_len as usize;
    let mut catalog_ciphertext =
        snapshot_bytes[hakutaku_core::format::SNAPSHOT_HEADER_SIZE..catalog_end].to_vec();
    snapshot_key
        .open(
            crypto::nonce(header.nonce_prefix, 0),
            &crypto::catalog_aad(&header),
            &mut catalog_ciphertext,
            "test catalog",
        )
        .unwrap();
    let catalog_plain =
        zstd::bulk::decompress(&catalog_ciphertext, header.catalog_plain_len as usize).unwrap();
    let catalog = Catalog::parse(Arc::from(catalog_plain)).unwrap();
    let page = catalog.page(0).unwrap();
    let page_start = header.page_region_offset as usize + page.relative_offset as usize;
    let mut page_ciphertext =
        snapshot_bytes[page_start..page_start + page.stored_len as usize].to_vec();
    snapshot_key
        .open(
            crypto::nonce(header.nonce_prefix, page.nonce_ordinal),
            &crypto::page_aad(
                header.project_id,
                header.release_sequence,
                page.kind,
                page.codec,
                page.nonce_ordinal,
                page.stored_len,
                page.plain_len,
            ),
            &mut page_ciphertext,
            "test page",
        )
        .unwrap();
    let page_plain = match page.codec {
        Codec::Raw => page_ciphertext,
        Codec::Zstd => zstd::bulk::decompress(&page_ciphertext, page.plain_len as usize).unwrap(),
    };
    validate_map_page(&page_plain, 0).unwrap();
    let block = map_page_record(&page_plain, 0).unwrap();
    assert_eq!(block.codec, Codec::Raw);
    let segment = catalog.segment(u32::from(block.segment_ordinal)).unwrap();
    let segment_path = output.join("data").join(format!("{}.taku", segment.id));
    let mut segment_bytes = std::fs::read(&segment_path).unwrap();
    let segment_header = hakutaku_core::format::SegmentHeader::parse(
        &segment_bytes[..hakutaku_core::format::SEGMENT_HEADER_SIZE],
    )
    .unwrap();
    let segment_key_bytes = keys.segment_key(&segment_header);
    let segment_key = Aes256Key::new(&segment_key_bytes).unwrap();
    let start = block.physical_offset as usize;
    let end = start + block.stored_len as usize;
    let mut ciphertext = segment_bytes[start..end].to_vec();
    let aad = crypto::block_aad(
        header.project_id,
        &segment.uid,
        block.segment_block_ordinal,
        block.codec,
        block.stored_len,
        block.plain_len,
    );
    segment_key
        .open(
            crypto::nonce(segment.nonce_prefix, block.segment_block_ordinal),
            &aad,
            &mut ciphertext,
            "test block",
        )
        .unwrap();
    ciphertext[0] ^= 1;
    segment_key
        .seal(
            crypto::nonce(segment.nonce_prefix, block.segment_block_ordinal),
            &aad,
            &mut ciphertext,
        )
        .unwrap();
    segment_bytes[start..end].copy_from_slice(&ciphertext);
    std::fs::write(&segment_path, segment_bytes).unwrap();

    let package = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::cache_disabled(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    assert!(package.verify_segments().is_err());
    assert!(package.asset("asset.bin").unwrap().read().is_err());
}

fn assert_release_matches(input: &Path, output: &Path, identity: &Identity) {
    let package = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::default(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    assert_eq!(package.project_id(), identity.project_id());
    assert!(package.release_sequence() > 0);
    assert_ne!(package.source_fingerprint(), [0; 32]);
    package.verify().unwrap();
    assert!(package.contains_asset("empty.txt").unwrap());
    assert!(!package.contains_asset("missing.txt").unwrap());
    assert!(matches!(
        package.asset("missing.txt"),
        Err(CoreError::AssetNotFound)
    ));
    let empty = package.asset("empty.txt").unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.file_index(), 0);
    assert_eq!(empty.read().unwrap(), []);
    assert_eq!(empty.read_at(0, &mut [0; 1]).unwrap(), 0);
    assert!(empty.read_at(1, &mut [0; 1]).is_err());
    assert!(empty.cursor().is_empty());
    assert_eq!(
        package.asset("script/main.json").unwrap().read().unwrap(),
        std::fs::read(input.join("script/main.json")).unwrap()
    );
    let mut script_cursor = package.asset("script/main.json").unwrap().cursor();
    let mut streamed_script = Vec::new();
    script_cursor.read_to_end(&mut streamed_script).unwrap();
    assert_eq!(
        streamed_script,
        std::fs::read(input.join("script/main.json")).unwrap()
    );
    assert_eq!(
        package.asset("video/opening.mp4").unwrap().read().unwrap(),
        std::fs::read(input.join("video/opening.mp4")).unwrap()
    );
    let expected_video = std::fs::read(input.join("video/opening.mp4")).unwrap();
    let video_asset = package.asset("video/opening.mp4").unwrap();
    assert!(!video_asset.is_empty());
    let mut cursor = video_asset.cursor();
    assert_eq!(cursor.len(), expected_video.len() as u64);
    assert_eq!(cursor.position(), 0);
    assert!(cursor.seek(SeekFrom::Current(-1)).is_err());
    assert_eq!(
        cursor.seek(SeekFrom::End(-32)).unwrap(),
        expected_video.len() as u64 - 32
    );
    assert_eq!(
        cursor.seek(SeekFrom::Current(16)).unwrap(),
        expected_video.len() as u64 - 16
    );
    assert_eq!(cursor.seek(SeekFrom::Start(0)).unwrap(), 0);
    assert!(
        cursor
            .seek(SeekFrom::Start(expected_video.len() as u64 + 1))
            .is_err()
    );
    assert_eq!(cursor.position(), 0);
    let mut actual_video = Vec::new();
    let mut small = [0_u8; 32 * 1024];
    loop {
        let read = cursor.read(&mut small).unwrap();
        if read == 0 {
            break;
        }
        actual_video.extend_from_slice(&small[..read]);
    }
    assert_eq!(actual_video, expected_video);
    let segments = package.segment_ids().unwrap();
    assert!(!segments.is_empty());
    assert_eq!(package.segment_record(0).unwrap().id, segments[0]);
    assert!(package.segment_record(u16::MAX).is_err());
    assert_eq!(package.list_segments().unwrap().len(), segments.len());
    package.trim();
}

fn pseudo_random_bytes(len: usize) -> Vec<u8> {
    let mut state = 0x4d59_5df4_d0f3_3173_u64;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect()
}

struct MemorySegments(HashMap<SegmentId, Arc<[u8]>>);

impl SegmentSource for MemorySegments {
    fn open(&self, id: SegmentId) -> hakutaku_core::Result<Arc<dyn PositionedFile>> {
        self.0
            .get(&id)
            .cloned()
            .map(|bytes| Arc::new(MemoryFile(bytes)) as Arc<dyn PositionedFile>)
            .ok_or(CoreError::SegmentUnavailable(id))
    }
}

struct CountingSegments {
    segments: HashMap<SegmentId, Arc<[u8]>>,
    reads: Arc<AtomicUsize>,
    max_read: usize,
}

impl SegmentSource for CountingSegments {
    fn open(&self, id: SegmentId) -> hakutaku_core::Result<Arc<dyn PositionedFile>> {
        self.segments
            .get(&id)
            .cloned()
            .map(|bytes| {
                Arc::new(CountingFile {
                    bytes,
                    reads: Arc::clone(&self.reads),
                    max_read: self.max_read,
                }) as Arc<dyn PositionedFile>
            })
            .ok_or(CoreError::SegmentUnavailable(id))
    }
}

struct CountingFile {
    bytes: Arc<[u8]>,
    reads: Arc<AtomicUsize>,
    max_read: usize,
}

impl PositionedFile for CountingFile {
    fn len(&self) -> hakutaku_core::Result<u64> {
        Ok(self.bytes.len() as u64)
    }

    fn read_exact_at(&self, offset: u64, destination: &mut [u8]) -> hakutaku_core::Result<()> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        if destination.len() > self.max_read {
            return Err(CoreError::InvalidRange);
        }
        let start = usize::try_from(offset).map_err(|_| CoreError::InvalidRange)?;
        let end = start
            .checked_add(destination.len())
            .ok_or(CoreError::InvalidRange)?;
        destination.copy_from_slice(self.bytes.get(start..end).ok_or(CoreError::InvalidRange)?);
        Ok(())
    }
}

#[test]
fn migration_floor_and_consolidation_preserve_release_order_and_live_content() {
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir(&input).unwrap();
    for index in 0..200 {
        std::fs::write(input.join(format!("{index}.opus")), [index as u8; 64]).unwrap();
    }
    let identity = Identity::generate().unwrap();
    let mut options = PackOptions::new(&input, &output);
    options.release_sequence_floor = 200;
    assert_eq!(
        pack_directory(&options, &identity)
            .unwrap()
            .release_sequence,
        200
    );
    let mut peak = 0;
    let mut consolidated = false;
    for step in 0..140 {
        let mut bytes = [step as u8; 64];
        bytes[0] ^= 0xff;
        std::fs::write(input.join(format!("{step}.opus")), bytes).unwrap();
        options.development_cache = step % 2 == 0;
        let report = pack_directory(&options, &identity).unwrap();
        assert_eq!(report.release_sequence, 201 + step);
        let package = Package::open_directory(
            output.join("game.haku"),
            output.join("data"),
            identity.root_key(),
            identity.public_key(),
            ResourceBudget::memory_constrained(),
            OpenPolicy::RequireAtLeast(report.release_sequence),
        )
        .unwrap();
        let count = package.list_segments().unwrap().len();
        peak = peak.max(count);
        consolidated |= report.new_blocks > 1;
        assert_eq!(
            package
                .asset(&format!("{step}.opus"))
                .unwrap()
                .read()
                .unwrap(),
            bytes
        );
    }
    assert!(consolidated);
    assert!(peak <= 64, "patch fragments accumulated: {peak}");
    let package = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::default(),
        OpenPolicy::RequireAtLeast(340),
    )
    .unwrap();
    package.verify_segments().unwrap();
    for index in 0..200 {
        let path = format!("{index}.opus");
        assert_eq!(
            package.asset(&path).unwrap().read().unwrap(),
            std::fs::read(input.join(path)).unwrap()
        );
    }
    drop(package);
    let mut floor_only = options.clone();
    floor_only.release_sequence_floor = 900;
    assert_eq!(
        pack_directory(&floor_only, &identity)
            .unwrap()
            .release_sequence,
        900
    );
    let same = pack_directory(&floor_only, &identity).unwrap();
    assert!(!same.changed);
    assert_eq!(same.release_sequence, 900);
    floor_only.release_sequence_floor = 0;
    assert!(pack_directory(&floor_only, &identity).is_err());
}

#[test]
fn streaming_reads_coalesce_and_adapt_without_crossing_a_seek_or_a_bad_block() {
    const BLOCK: usize = 8 * 1024;
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(input.join("bgm")).unwrap();
    let audio = pseudo_random_bytes(32 * BLOCK);
    std::fs::write(input.join("bgm/music.opus"), &audio).unwrap();
    let identity = Identity::generate().unwrap();
    let report = pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();
    assert_eq!(report.block_count, 32);
    let local = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::default(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    let id = local.segment_ids().unwrap()[0];
    let original = std::fs::read(
        output
            .join("data")
            .join(hakutaku_core::segment_file_name(id)),
    )
    .unwrap();
    let reads = Arc::new(AtomicUsize::new(0));
    let open = |bytes: Vec<u8>, budget, max_read| {
        Package::open(
            Arc::new(MemoryFile(
                std::fs::read(output.join("game.haku")).unwrap().into(),
            )),
            Arc::new(CountingSegments {
                segments: HashMap::from([(id, Arc::from(bytes))]),
                reads: reads.clone(),
                max_read,
            }),
            identity.root_key(),
            identity.public_key(),
            budget,
            OpenPolicy::TrustFirstRelease,
        )
        .unwrap()
        .asset("bgm/music.opus")
        .unwrap()
    };
    let asset = open(original.clone(), ResourceBudget::default(), usize::MAX);
    assert_eq!(asset.read().unwrap(), audio);
    assert_eq!(reads.swap(0, Ordering::Relaxed), 3); // header and two bounded ranges
    let mut session = asset.read_session();
    let mut buf = [0; BLOCK];
    for index in 0..4 {
        session.read_at((index * BLOCK) as u64, &mut buf).unwrap();
        assert_eq!(buf, audio[index * BLOCK..(index + 1) * BLOCK]);
    }
    assert_eq!(reads.swap(0, Ordering::Relaxed), 3);
    for index in [11, 12] {
        session.read_at((index * BLOCK) as u64, &mut buf).unwrap();
        assert_eq!(buf, audio[index * BLOCK..(index + 1) * BLOCK]);
    }
    assert_eq!(reads.swap(0, Ordering::Relaxed), 2);
    // A seek into the preceding block must not fetch the cached neighbor again.
    let mut seeks = asset.read_session();
    let mut pair = [0; 2];
    for index in [1, 4, 7, 1] {
        seeks.read_at((index * BLOCK) as u64, &mut pair).unwrap();
        assert_eq!(pair, audio[index * BLOCK..index * BLOCK + 2]);
    }
    assert_eq!(reads.swap(0, Ordering::Relaxed), 3);
    seeks.read_at((BLOCK - 1) as u64, &mut pair).unwrap();
    assert_eq!(pair, audio[BLOCK - 1..BLOCK + 1]);
    assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
    // Resuming sequential reads releases the extended seek history.
    seeks.read_at((BLOCK + 1) as u64, &mut pair).unwrap();
    seeks.read_at((7 * BLOCK) as u64, &mut pair).unwrap();
    assert_eq!(reads.swap(0, Ordering::Relaxed), 1);
    // Half-block reads get the same whole-block lookahead as aligned reads.
    let mut partial = asset.read_session();
    for index in 0..6 {
        let offset = index * BLOCK / 2;
        partial
            .read_at(offset as u64, &mut buf[..BLOCK / 2])
            .unwrap();
        assert_eq!(&buf[..BLOCK / 2], &audio[offset..offset + BLOCK / 2]);
    }
    assert_eq!(reads.swap(0, Ordering::Relaxed), 2);
    // Two equal bursts teach the session how far to read after a seek.
    let mut bursts = asset.read_session();
    for (start, expected_calls) in [(0, 3), (8, 3), (16, 1), (24, 1)] {
        for index in start..start + 4 {
            bursts.read_at((index * BLOCK) as u64, &mut buf).unwrap();
            assert_eq!(buf, audio[index * BLOCK..(index + 1) * BLOCK]);
        }
        assert_eq!(reads.swap(0, Ordering::Relaxed), expected_calls);
    }
    // A shorter burst invalidates the prediction.
    bursts.read_at(0, &mut buf).unwrap();
    reads.store(0, Ordering::Relaxed);
    for index in [8, 9] {
        bursts.read_at((index * BLOCK) as u64, &mut buf).unwrap();
    }
    assert_eq!(reads.swap(0, Ordering::Relaxed), 2);
    let bounded = open(
        original.clone(),
        ResourceBudget {
            prefetch_cache_bytes: 3 * BLOCK,
            ..ResourceBudget::default()
        },
        usize::MAX,
    );
    let mut bounded_session = bounded.read_session();
    for index in [1, 4, 7, 1, 10, 4] {
        bounded_session
            .read_at((index * BLOCK) as u64, &mut pair)
            .unwrap();
        assert_eq!(pair, audio[index * BLOCK..index * BLOCK + 2]);
    }
    assert_eq!(reads.swap(0, Ordering::Relaxed), 6); // header, five misses
    let slice = asset
        .read_shared_at((BLOCK - 2) as u64, 8)
        .unwrap()
        .unwrap();
    assert_eq!(slice.as_ref(), &audio[BLOCK - 2..BLOCK]);
    assert!(asset.read_shared_at(asset.len(), 1).unwrap().is_none());
    assert!(asset.read_shared_at(asset.len() + 1, 0).is_err());
    assert!(asset.read_shared_at(0, 0).unwrap().is_none());

    reads.store(0, Ordering::Relaxed);
    asset.prefetch_range(0, audio.len()).unwrap();
    assert_eq!(reads.load(Ordering::Relaxed), 2);
    assert_eq!(asset.read().unwrap(), audio);
    assert_eq!(reads.swap(0, Ordering::Relaxed), 2);

    let limited = open(
        original.clone(),
        ResourceBudget::cache_disabled(),
        BLOCK + 16,
    );
    assert_eq!(limited.read().unwrap(), audio);
    assert_eq!(reads.swap(0, Ordering::Relaxed), 34); // header, one failed batch, 32 blocks
    let mut unbuffered = limited.read_session();
    for index in 0..4 {
        unbuffered
            .read_at((index * BLOCK) as u64, &mut buf)
            .unwrap();
        assert_eq!(buf, audio[index * BLOCK..(index + 1) * BLOCK]);
    }
    assert_eq!(reads.swap(0, Ordering::Relaxed), 5); // header and four demand reads

    let mut damaged = original;
    *damaged.last_mut().unwrap() ^= 1;
    let broken = open(damaged, ResourceBudget::default(), usize::MAX);
    let mut cursor = broken.cursor();
    cursor.seek(SeekFrom::Start((28 * BLOCK) as u64)).unwrap();
    for _ in 0..3 {
        cursor.read_exact(&mut buf).unwrap();
    }
    assert_eq!(buf, audio[30 * BLOCK..31 * BLOCK]);
    assert!(cursor.read_exact(&mut buf).is_err());
    assert_eq!(cursor.position(), (31 * BLOCK) as u64);
    assert!(broken.read().is_err());
    assert!(broken.read_shared_at((31 * BLOCK) as u64, 1).is_err());
}

#[test]
fn shared_views_survive_trim_and_async_reads_use_the_host_queue() {
    use hakutaku_core::{ReadExecutor, Result as CoreResult};
    use std::task::{Context, Poll, Waker};

    struct Queue(std::sync::mpsc::Sender<Box<dyn FnOnce() + Send>>);
    impl ReadExecutor for Queue {
        fn submit<T: Send + 'static>(
            &self,
            job: impl FnOnce() -> CoreResult<T> + Send + 'static,
        ) -> impl Future<Output = CoreResult<T>> + Send {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut queued = Some((self.0.clone(), job, tx));
            std::future::poll_fn(move |cx| {
                if let Some((queue, job, tx)) = queued.take() {
                    let waker = cx.waker().clone();
                    queue
                        .send(Box::new(move || {
                            let _ = tx.send(job());
                            waker.wake();
                        }))
                        .unwrap();
                }
                match rx.try_recv() {
                    Ok(result) => Poll::Ready(result),
                    Err(_) => Poll::Pending,
                }
            })
        }
    }
    let scratch = Scratch::new();
    let input = scratch.0.join("input");
    let output = scratch.0.join("release");
    std::fs::create_dir_all(&input).unwrap();
    std::fs::write(input.join("story"), b"hello").unwrap();
    let identity = Identity::generate().unwrap();
    pack_directory(&PackOptions::new(&input, &output), &identity).unwrap();
    let package = Package::open_directory(
        output.join("game.haku"),
        output.join("data"),
        identity.root_key(),
        identity.public_key(),
        ResourceBudget::default(),
        OpenPolicy::TrustFirstRelease,
    )
    .unwrap();
    let asset = package.asset("story").unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let queue = Queue(tx);
    let mut cx = Context::from_waker(Waker::noop());
    let mut read = std::pin::pin!(asset.read_at_async(&queue, 2, 100));
    assert!(read.as_mut().poll(&mut cx).is_pending());
    std::thread::spawn(rx.recv().unwrap()).join().unwrap();
    assert!(matches!(read.as_mut().poll(&mut cx), Poll::Ready(Ok(bytes)) if bytes == b"llo"));
    let mut prefetch = std::pin::pin!(asset.prefetch_range_async(&queue, 0, 3));
    assert!(prefetch.as_mut().poll(&mut cx).is_pending());
    rx.recv().unwrap()();
    assert!(matches!(
        prefetch.as_mut().poll(&mut cx),
        Poll::Ready(Ok(()))
    ));
    let a = asset.read_shared_at(1, 4).unwrap().unwrap();
    let b = asset.read_shared_at(1, 4).unwrap().unwrap();
    assert!(std::ptr::eq(a.as_ref(), b.as_ref()));
    package.trim();
    assert_eq!(a.as_ref(), b"ello");
    let mut cancelled = Box::pin(asset.read_at_async(&queue, 0, 5));
    assert!(cancelled.as_mut().poll(&mut cx).is_pending());
    drop(cancelled);
    rx.recv().unwrap()();
    assert!(matches!(
        std::pin::pin!(asset.read_at_async(&queue, 9, 1)).poll(&mut cx),
        Poll::Ready(Err(CoreError::InvalidRange))
    ));
    assert!(
        matches!(std::pin::pin!(asset.read_at_async(&queue, 5, 1)).poll(&mut cx), Poll::Ready(Ok(v)) if v.is_empty())
    );
}
