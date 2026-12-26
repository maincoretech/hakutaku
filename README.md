# Hakutaku

<p align="center">
  <img src="assets/icons/hakutaku.png" width="160" alt="Hakutaku project icon">
</p>

Hakutaku is an authenticated, random-access resource package designed for
offline games and optimized for visual-novel content. Its packing and runtime
policies account for many small scripts and UI assets, seekable voice, music,
and video streams, large backgrounds and character images, scene-local
lookahead, and patch-friendly resource replacement. A release consists of one
signed `game.haku` snapshot and a small set of immutable, content-addressed
`.taku` segments. The wire format remains general enough for other offline
games; the reference policy is tuned for visual novels.

The repository is intentionally split by responsibility:

- `hakutaku-core`: the only crate linked by a game runtime;
- `hakutaku-pack`: publisher identity, full/incremental bundle construction;
- `hakutaku`: command-line pack/list/extract/verify tool;
- `hakutaku-gui`: optional resource, release, and publisher-identity manager.

The v2 wire format has one cryptographic suite: AES-256-GCM for encrypted
catalogs, pages, and blocks, Ed25519 for publisher identity, and BLAKE3 for
content addresses and signed commitments. It does not contain an algorithm
identifier or compatibility branch.

Hakutaku is an independent Cargo workspace and repository. It has no dependency
on Kēne, Bevy or an engine UI. Kēne pins Core/Pack by immutable Git revision;
updating this repository alone does not update the engine dependency.

## Quick start

```sh
# Create once and keep this publisher file private.
cargo run -p hakutaku-cli -- identity create publisher.hakutaku-key

# Export the non-signing material used by runtime/read-only tools.
cargo run -p hakutaku-cli -- identity export-runtime \
  publisher.hakutaku-key game.hakutaku-runtime-key

# Build or incrementally update a complete release directory.
cargo run -p hakutaku-cli -- pack \
  --input path/to/assets \
  --output path/to/release \
  --identity publisher.hakutaku-key \
  --deferred-prefix dlc

# Verify every immutable segment, or inspect the file table.
cargo run -p hakutaku-cli -- verify \
  --package path/to/release --keys game.hakutaku-runtime-key
cargo run -p hakutaku-cli -- list \
  --package path/to/release --keys game.hakutaku-runtime-key
cargo run -p hakutaku-cli -- segments \
  --package path/to/release --keys game.hakutaku-runtime-key

# Inspect source changes, build and verify releases, and manage identities.
cargo run -p hakutaku-gui
```

Set **Assets**, **Output**, and **Key** once. Use **Scan → Build → Verify**.
The icons show the workflow; change bars show added, changed, removed, and
unchanged files. File access/install details and longer explanations appear on
hover. Import, replace, search, and reveal remain in the file list.

**Reuse blocks** is independent of **Dev cache**. The **Strict** badge means full
source reads and staged byte comparison; this is the default. Opt into Dev
cache under **Options** for local iteration only. Full builds disable it.
**Details** contains build/package statistics; **Key tools** manages the shared
publisher identity. Changing paths clears old results and selections.

Only `game.haku`, `data/*.taku`, and the runtime's equivalent embedded key
material belong in the shipped game. The `*.hakutaku-key` publisher identity
contains both the content root key and Ed25519 signing private key; never ship
or commit it. `*.hakutaku-runtime-key` contains the content decryption secret
and public verification key but cannot sign a release. It is suitable for
read-only tooling, not for public distribution as a loose file. The packer and
GUI reject either key format as an asset by file magic, regardless of filename.

Incremental packing reuses chunks from the active release. Identical chunks in
the same placement class are also deduplicated during the first release, so
copied assets with the same access policy are encrypted and stored only once.
Scripts, UI files, and small configuration up to 32 KiB are marked `Hot`.
Short voice/SFX audio up to 1 MiB is `Transient`, while BGM/music, longer
audio, and video are `Streaming`; media classification takes precedence over
size. Other assets enter the bounded second-hit `Normal` cache. The reference
packer keeps each availability/access class in its own
bounded segment stream: 64 MiB for Hot, 256 MiB for Normal, 128 MiB for
Transient, and up to the configured limit (512 MiB by default) for Streaming.
These are upper bounds rather than padded target sizes. Deferred content is
also isolated; required and deferred blocks never share a segment.
See [docs/PERFORMANCE.md](docs/PERFORMANCE.md) for the allocation policy and the local
Unity- and Unreal-shaped I/O regression baseline.

## Runtime and update integration

The runtime opens and authenticates `game.haku` first. `Package::list_segments`
then exposes the signed ID, byte length, and `Required`/`Deferred` availability
of every immutable segment. Installers can download only missing content while
the game supplies storage through the dependency-free `SegmentSource` and
`PositionedFile` traits. A missing on-demand segment returns
`Error::SegmentUnavailable(id)`; networking and retry policy stay outside the
format reader.

Readers combine adjacent blocks within a segment and share in-flight loads
of the same block. Sequential streaming sessions can read ahead up to 64 KiB,
rising to 128 KiB after 256 KiB of continuous reading. A seek drops queued
data. Repeated equal-length bursts help predict how far to read next.
Small audio seeks can reuse up to sixteen verified blocks per session, with
up to 128 KiB of plaintext in the extended history. Sequential reads release
that extra history. Set `ResourceBudget::prefetch_cache_bytes` to zero to
disable the extension, lookahead and explicit prefetching.

`Asset::read_shared_at` returns an owned view into one authenticated block.
Advance by the returned length to continue. Clones pin the entire block, even
after `Package::trim`. For asynchronous reads, implement `ReadExecutor` on the
host's blocking pool and call `read_at_async` or `prefetch_range_async`.
Queue limits, cancellation and worker lifetimes stay with the host.

`Asset::read_at` remains the convenient one-shot random-access API. Code that
performs repeated reads should retain an `AssetCursor` for sequential/seekable
decoders or an `AssetReadSession` for offset-based engine APIs; both preserve
the active segment handle and decode buffers across calls.

The signed `release_sequence` prevents undetectable edits but cannot by itself
remember a previously accepted version. A launcher should persist its highest
accepted sequence and pass `OpenPolicy::requiring(sequence)` to
`Package::open` or `Package::open_directory`. Hakutaku
then rejects a correctly signed older snapshot without owning platform state.
The first trusted install must deliberately pass `OpenPolicy::TrustFirstRelease`;
there is no implicit rollback-permitting open path.

Use `Package::open_directory` for a loose snapshot and segment directory.
For host-managed storage, pass an `Arc<dyn PositionedFile>` to `Package::open`
and resolve segment IDs through `SegmentSource::open`. Both accept the same
backends.

- `LocalFile::from_file(file)` takes ownership of an open, synchronous, seekable
  handle. Give it exclusive use of the OS cursor, including any duplicate handles.
- `MemoryFile(bytes)` shares an immutable `Arc<[u8]>` with the host.
- `FileRegion::new(backend, start, len)` exposes an exact byte range of an
  immutable container. Supply the stored offset and length of an uncompressed
  entry. Offset zero in the view addresses its first byte.

Concurrent Hakutaku cursors can share these backends. `Package::asset_count()`
reads the catalog count directly when the caller only needs a summary.

Publisher writes use synchronized temporary files, verified staging, atomic
snapshot replacement, Unix directory synchronization, and post-commit garbage
collection. Interrupted `.part` files are removed only after the exclusive
build lock is acquired. If a process is killed while packing, confirm no packer
is still running before removing a reported stale `.hakutaku.lock`.

For local 20–40 GiB VN iteration, incremental builds may opt into
`--dev-cache`. The release-local cache records source size, modification time,
available file identity, and authenticated chunk metadata so unchanged voices
do not need to be reread merely to rediscover their chunks. It is bound to the
project and active release sequence. A missing modification time forces a
source read. An unchanged build with every cached entry validated skips the
cache rewrite. Filesystems with coarse timestamps can still miss same-size
edits in development mode.
`--full` cannot be combined with it, and normal/final builds retain complete
source rereads and byte-for-byte staged verification. After a successful GUI
incremental build, the post-build plan validates the complete path/size/access
inventory without immediately rereading every source body.

Full builds preserve and advance the authenticated release sequence even when
rebuilding unchanged source or recovering missing old segments. An existing
snapshot must authenticate; `--full` does not reset the launcher's rollback floor.

Hakutaku 0.2.1 reads and writes **v2 only**. Existing v1 packages require a full
source repack into a fresh directory using the same identity; pass
`--release-sequence-floor N` above the last published sequence. Deploy the new
runtime with its matching package. There is no legacy format fallback.

See [docs/FORMAT.md](docs/FORMAT.md) for the implemented byte layout and
[performance evidence](docs/PERFORMANCE.md#v2-design-prototypes) for the
measured design choices. The compact catalog uses 8-byte path slots and 32-byte
positional chunk IDs. Headers are 256/128 bytes. Audio uses 8 KiB blocks
and video uses 256 KiB. Existing v2 packages remain readable. Repack to
apply the new audio layout. Bounded publisher consolidation prevents
small patch segments accumulating indefinitely.

## Validation

Hakutaku requires Rust 1.101.0. Local development and CI pin this version.
Local acceptance uses:

```sh
cargo fmt --all --check
cargo check --workspace --locked --all-targets --all-features
cargo clippy --workspace --locked --all-targets --all-features -- -D warnings
cargo test --workspace --locked --all-features
RUSTDOCFLAGS="-D warnings" cargo doc --locked -p hakutaku-core -p hakutaku-pack --no-deps
cargo llvm-cov --locked -p hakutaku-core -p hakutaku-pack --lcov --output-path target/hakutaku.lcov &&
awk -F '[:,]' '/^DA:/ { lines++; if ($3 > 0) covered++ }
  END { if (!lines) exit 1; print 100 * covered / lines; exit !(100 * covered >= 97.5 * lines) }' target/hakutaku.lcov
cargo llvm-cov --locked -p hakutaku-cli --fail-under-lines 45
cargo bench --locked --workspace
```

The larger VN benchmark is opt-in because it creates 10k/50k/100k-entry
fixtures. A 10k smoke run and the complete matrix are:

```sh
HAKUTAKU_VN_BENCH=1 HAKUTAKU_VN_BENCH_COUNTS=10000 \
  cargo bench -p hakutaku-pack --bench vn_runtime
HAKUTAKU_VN_BENCH=1 cargo bench -p hakutaku-pack --bench vn_runtime
```

Every successful push to `main` creates the next patch tag and publishes the
CLI and GUI builds, together with `SHA256SUMS`, on GitHub Releases. The first
automated tag follows `workspace.package.version`; later releases increment its
patch component. Raise the workspace version explicitly to start a new minor or
major line.

Publisher-key storage, CI trust, and platform signing boundaries are documented
in [docs/SECURITY.md](docs/SECURITY.md).

Both library crates deny missing public API documentation. CI therefore keeps
public rustdoc coverage at 100%. The canonical wire-format parser is held at
100% line coverage; the combined runtime and publisher baseline is 97.5% or
higher, and CLI argument handling has a 45% regression floor. LLVM's coverage
summary and its per-line records can disagree for code shared across test
binaries. The combined Core/Pack gate counts LCOV `DA:` records,
which carry the execution count for each mapped source line.
Some lines are operating-system and cryptographic-provider failure returns that
cannot be triggered deterministically without replacing the production
backends.

## v2 acceptance

The complete 0.2.0 workspace passes Rust 1.99.0 fmt, all-target/all-feature
check and Clippy, 83 tests, and public documentation with warnings denied.
Fresh coverage targets report Core/Pack 97.63%, wire parser 100%, CLI 53.42%;
the existing thresholds remain unchanged. The initial mixed-version coverage
target is excluded from acceptance. Actionlint passes.

The 500k-resource, 1,024-update and eight-reader stress cases pass. Real v1/v2
binaries reject each other's wire format; identity reuse and release floors
are checked. See [integrated results](docs/PERFORMANCE.md#integrated-v2-results)
for paired measurements, tradeoffs and raw evidence. Kēne's local integration
passes its workspace gates, all 196 Loader tests and 29 publisher tests, both
native/FFmpeg media acceptance commands, and the existing dependency policy.
The local macOS debug GUI passes direct native checks of the single-workspace
flow: shared paths, collapsed identity/advanced/statistics sections, same-size
source change detection with preserved mtime, strict incremental build, release
verification, and independent cache/reuse controls. The demo build advances
release 42 to 43 with 199 reused blocks and one new block; verification succeeds.
Full mode disables the development cache and keeps strict validation. Its ad-hoc
signature verifies. This covers the local debug app; release artifacts and
Windows/Linux GUI acceptance remain separate.
The v0.2.0 release is published from `f1aeff80b9076b56b6ef835bf51980f19c041af9`;
[CI & Builds](https://github.com/maincoretech/hakutaku/actions/runs/38443445224)
completed successfully. Downloaded release artifacts and Windows/Linux GUI
interaction still require their own acceptance; neither is implied by CI or the debug-app checks.

## Documentation ownership

- [FORMAT](docs/FORMAT.md): normative v2 byte layout, verification and replacement rules.
- [SECURITY](docs/SECURITY.md): identity/key handling, trust and platform boundaries.
- [PERFORMANCE](docs/PERFORMANCE.md): current I/O/cache policy, historical v1 evidence, v2 design prototypes and integrated v2 measurements.
- Public rustdoc: library API contract; CLI `--help`: accepted command options.
- [CI workflow](.github/workflows/ci.yml): current quality, stress, coverage, target-build and publication gates.

The pre-v2 review remains available in the
[versioned README](https://github.com/maincoretech/hakutaku/blob/f1aeff80b9076b56b6ef835bf51980f19c041af9/README.md#quality-review-baseline-before-v2)
and ignored `target/quality-review/` evidence. Those v1 compatibility results do
not establish v1/v2 wire compatibility; v2 explicitly rejects v1 packages.

## License

Licensed under the [MIT License](LICENSE).
