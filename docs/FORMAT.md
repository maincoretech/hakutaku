# Hakutaku v2 wire format

This document is normative for format major `2`, minor `0`. Integers are
little-endian. Every reserved byte must be zero. Readers must validate all
counts, lengths, offsets, additions, and multiplications before allocation or
I/O. Unknown versions and non-canonical layouts are errors.

Hakutaku v2 has exactly one cryptographic suite:

- AES-256-GCM with a 96-bit nonce and 128-bit tag;
- Ed25519 snapshot signatures;
- BLAKE3 key derivation, page/block commitments, fingerprints, and SegmentId;
- zstd independent frames, or RAW when compression is not useful or the source
  is already compressed media.

There is no cipher identifier, algorithm negotiation, password KDF, or
compatibility branch in the wire format.

The publisher writes WebP/PNG/JPEG/AVIF, Opus/MP3/Ogg/FLAC, and supported video
containers as RAW encrypted blocks. Recompressing these formats with zstd adds
publisher CPU time without a reliable storage benefit. Other inputs use zstd
only when the independent frame saves at least the canonical threshold.

## Compatibility and upgrade

Only format major 2 is accepted. There is no v1 reader, writer, incremental
reuse or automatic package migration. Rebuild original assets into a **fresh
output directory** with the same publisher identity and deploy the v2 runtime
and package together. Identity/key-file serialization has its own version and
is unchanged; keep the existing private identity.

Use `PackOptions::release_sequence_floor` / `--release-sequence-floor N` with
`N` above the previous published sequence when moving to a new output directory.
The packer does not parse an old v1 snapshot to recover that state. Existing v2
output continues its authenticated sequence; a lower supplied floor cannot
decrease it. Full builds require an authentic current snapshot when present.

Measured layout choices and rejected alternatives are documented in
[performance evidence](PERFORMANCE.md#v2-design-prototypes).

## Release layout

```text
release/
├── game.haku
└── data/
    └── <64 lowercase hex characters>.taku
```

`SegmentId = BLAKE3(complete .taku file)`. Segment files are immutable. A new
snapshot may reuse blocks from old segments and add new segments.

## SnapshotHeaderV2

`game.haku` begins with one 256-byte header.

| offset | size | field |
|---:|---:|---|
| 0 | 8 | `HAKU0002` |
| 8 | 2 | major = 2 |
| 10 | 2 | minor = 0 |
| 12 | 4 | header size = 256 |
| 16 | 16 | project ID |
| 32 | 8 | monotonically increasing release sequence |
| 40 | 8 | catalog offset = 256 |
| 48 | 8 | catalog ciphertext + tag length |
| 56 | 8 | catalog decompressed length |
| 64 | 8 | page region offset = 256 + catalog stored length |
| 72 | 4 | total page count |
| 76 | 4 | zero |
| 80 | 16 | snapshot KDF salt |
| 96 | 8 | snapshot nonce prefix |
| 104 | 16 | `BLAKE3(Ed25519 public key)[0..16]` |
| 120 | 32 | source fingerprint |
| 152 | 64 | Ed25519 signature |
| 216 | 40 | zero |

The catalog immediately follows the header. It is always one zstd frame,
encrypted in place with AES-256-GCM; the 16-byte tag is appended. Pages follow
the catalog in directory order with no gaps.

The signature slot is zeroed when constructing the signed message:

```text
"Hakutaku snapshot signature v2" ||
BLAKE3(zero-signature SnapshotHeaderV2 || catalog ciphertext || catalog tag)
```

The signature is verified before catalog decryption.

## Key schedule and nonce construction

The game provides a random 32-byte content root key. It is never derived from
a human password.

```text
project_master = BLAKE3 derive_key(
  "Hakutaku project master v2",
  content_root_key || project_id
)

derive(domain, fields...) = BLAKE3 keyed_hash(
  project_master,
  domain || (u64_le(field.len) || field)...
)

snapshot_key = derive("snapshot", snapshot_salt)
segment_key  = derive("segment", segment_uid, segment_salt)
path_key     = derive("path")
```

Snapshot catalog nonce ordinal is zero. Page nonce ordinals are their
one-based directory index. Segment block nonce ordinals are their zero-based
block index.

```text
nonce = nonce_prefix[8] || u32_le(ordinal)
```

The format forbids ordinal reuse with one key. Page and block counts are
bounded below `u32::MAX`.

## CatalogV2

After decryption and zstd decoding, the catalog begins with 64 bytes:

| offset | size | field |
|---:|---:|---|
| 0 | 8 | `HAKCAT02` |
| 8 | 2 | major = 2 |
| 10 | 2 | header size = 64 |
| 12 | 4 | segment count |
| 16 | 4 | file count |
| 20 | 4 | total block count |
| 24 | 4 | path pool bytes |
| 28 | 4 | path slot count, non-zero power of two |
| 32 | 4 | total page count |
| 36 | 4 | BlockMapPage count |
| 40 | 4 | ReusePage count |
| 44 | 4 | segment table offset |
| 48 | 4 | file table offset |
| 52 | 4 | path slot table offset |
| 56 | 4 | path byte pool offset |
| 60 | 4 | page directory offset |

The only canonical order is header, segment records, file records, path slots,
path bytes, and page records. There is no padding between tables and no trailing
data.

### SegmentRecordV2 — 96 bytes

| offset | size | field |
|---:|---:|---|
| 0 | 32 | SegmentId |
| 32 | 16 | segment UID |
| 48 | 16 | segment KDF salt |
| 64 | 8 | block nonce prefix |
| 72 | 8 | complete segment file length |
| 80 | 8 | payload length |
| 88 | 4 | block count |
| 92 | 1 | availability: 0 required, 1 deferred |
| 93 | 3 | zero |

Required and deferred blocks are never mixed in one segment. A launcher must
install every required segment before normal play; deferred segments may be
absent until an asset that references them is requested. The signed catalog is
therefore also the authoritative update/install manifest. Transport and retry
behavior are deliberately outside the wire format.

### FileRecordV2 — 32 bytes

| offset | size | field |
|---:|---:|---|
| 0 | 4 | path pool offset |
| 4 | 2 | path byte length |
| 6 | 1 | layout: 0 fixed, 1 content-defined |
| 7 | 1 | access: 0 hot, 1 normal, 2 streaming, 3 transient |
| 8 | 8 | logical file length |
| 16 | 4 | first global BlockRef index |
| 20 | 4 | BlockRef count |
| 24 | 4 | fixed plaintext block length, otherwise zero |
| 28 | 4 | zero |

Paths are non-empty UTF-8 separated by `/`. Absolute paths, empty components,
`.`/`..`, backslashes, NUL, ASCII control characters, leading/trailing spaces,
trailing dots, Windows-reserved punctuation, drive prefixes such as `C:`, and
reserved device names such as `CON`, `NUL`, `COM1`, and `LPT1` are forbidden.
These are logical package paths on every platform; `/` remains the only logical
separator. Extraction additionally canonicalizes each created parent and
requires it to remain beneath the caller's output root.

The reference packer classifies known audio/video before applying the 32 KiB
Hot rule. Short voice/SFX audio up to 1 MiB is Transient; BGM/music path
components, longer audio, and video are Streaming. Small scripts/UI/config are
Hot and remaining files are Normal. These are cache hints, not security or
compatibility semantics. Readers must accept every declared access class
and use the recorded block layout. The current packer uses 8 KiB blocks for
audio and 256 KiB for video. Both 16 KiB and 64 KiB v2 audio layouts remain
readable.

The reference packer also writes each availability/access combination through
an independent bounded segment stream. This placement policy improves
incremental reclamation but is not a wire-format invariant.

### PathSlotV2 — 8 bytes

| offset | size | field |
|---:|---:|---|
| 0 | 4 | first 32 bits of `BLAKE3 keyed_hash(path_key, path)` |
| 4 | 4 | file index; `0xffffffff` means empty |

The table uses linear probing. A hash match must still compare the complete
path bytes.

### PageRecordV2 — 64 bytes

| offset | size | field |
|---:|---:|---|
| 0 | 1 | kind: 1 BlockMap, 2 Reuse |
| 1 | 1 | codec: 0 RAW, 1 zstd |
| 2 | 2 | zero |
| 4 | 4 | nonce ordinal |
| 8 | 8 | offset relative to page region |
| 16 | 4 | ciphertext + tag length |
| 20 | 4 | decoded page length |
| 24 | 32 | BLAKE3 of ciphertext + tag |
| 56 | 8 | zero |

Block-map pages precede reuse pages. Nonce ordinals are directory index + 1;
relative offsets are contiguous. The signed catalog commits the complete page
digest before a page is decrypted.

## Page payloads

Every decoded page starts with 16 bytes:

| offset | size | field |
|---:|---:|---|
| 0 | 8 | `HAKMAP02` or `HAKREU02` |
| 8 | 2 | major = 2 |
| 10 | 2 | record size: 48 or 32 |
| 12 | 4 | first global record index |

A 16 KiB BlockMapPage contains at most 341 BlockRef records. A ReusePage
contains at most 511 chunk IDs. The final page is the only short
page. Empty packages have no pages.

### BlockRefV2 — 48 bytes

| offset | size | field |
|---:|---:|---|
| 0 | 8 | logical plaintext offset in file |
| 8 | 2 | segment ordinal |
| 10 | 4 | segment block ordinal |
| 14 | 8 | absolute physical offset in `.taku` |
| 22 | 4 | ciphertext + tag length |
| 26 | 4 | plaintext length |
| 30 | 1 | codec: 0 RAW, 1 zstd |
| 31 | 1 | zero |
| 32 | 16 | `BLAKE3(ciphertext || tag)[0..16]` |

The truncated digest is inside a page committed by the publisher signature.
It is checked before AEAD opening. A party that extracts the embedded content
key can decrypt data and recompute a GCM tag, but cannot replace this signed
digest without the publisher signing key.

### ReusePage entry — 32 bytes

| offset | size | field |
|---:|---:|---|
| 0 | 32 | `BLAKE3(plaintext chunk)` |

The record at global index `i` is the chunk ID for BlockRef `i` in the block
map. Both tables must contain exactly `total_blocks` records. The publisher
resolves the shared BlockRef on demand; no duplicate BlockRef is encoded.

Reuse pages are packer-only cold data. Runtime lookup and asset reads never
load them.

## SegmentHeaderV2

Every `.taku` begins with one 128-byte header followed by tightly packed
ciphertext blocks.

| offset | size | field |
|---:|---:|---|
| 0 | 8 | `HAKSEG02` |
| 8 | 2 | major = 2 |
| 10 | 2 | minor = 0 |
| 12 | 4 | header size = 128 |
| 16 | 16 | project ID |
| 32 | 16 | segment UID |
| 48 | 16 | segment KDF salt |
| 64 | 8 | block nonce prefix |
| 72 | 4 | block count |
| 76 | 4 | zero |
| 80 | 8 | payload length |
| 88 | 8 | complete file length = 128 + payload length |
| 96 | 32 | zero |

The catalog's SegmentRecord and the segment header must match exactly before
reading payload bytes.

## AEAD associated data

Length prefixes below are literal fixed fields, not a generic serialization.

```text
catalog AAD =
  "Hakutaku catalog aad v2" || project_id || release_sequence:u64 ||
  catalog_stored_len:u64 || catalog_plain_len:u64 || page_count:u32

page AAD =
  "Hakutaku page aad v2" || project_id || release_sequence:u64 ||
  kind:u8 || codec:u8 || nonce_ordinal:u32 || stored_len:u32 || plain_len:u32

block AAD =
  "Hakutaku block aad v2" || project_id || segment_uid || block_ordinal:u32 ||
  codec:u8 || stored_len:u32 || plain_len:u32
```

## Parser limits

The v2 core currently rejects values above:

- 65,535 referenced segments;
- 1,000,000 files;
- 10,000,000 blocks;
- 100,000 pages;
- 65 MiB + 16 bytes stored catalog;
- 64 MiB decoded catalog;
- 32 MiB path pool;
- 1 MiB decoded individual page;
- 1 MiB decoded individual block.

For RAW records, `stored_len = plain_len + 16`. For zstd records,
`16 <= stored_len < plain_len + 16`; a non-beneficial compressed form is not
canonical. These relations bound ciphertext allocation before AEAD and keep a
single v2 block within the fixed reader budget.

These are reader safety limits, not recommended package targets.

## Verification order

```text
Ed25519 public key
  -> SnapshotHeader + catalog ciphertext signature
  -> catalog AES-256-GCM
  -> signed full page digest
  -> page AES-256-GCM
  -> signed 128-bit block ciphertext digest
  -> block AES-256-GCM
  -> RAW length check or exact-length zstd decode
```

Cache hits do not repeat digest, AEAD, or zstd work. Prepared AES keys are
retained by the active snapshot, active segment readers and the bounded
segment-handle cache. Trimming shared caches does not invalidate active readers.

## Publisher transaction

Segment files are finalized and synchronized before their names are committed.
The complete staged release is then reopened, all segment IDs are verified, and
every logical asset is compared with its source. Only after successful
verification is the synchronized snapshot atomically renamed to `game.haku`.
Unreferenced content-addressed segments are deleted after that commit, never
before it. On Unix the affected directories are synchronized after segment
publication, snapshot replacement, recovery, and garbage collection.

The packer may reuse a signed block from the previous snapshot when segment
availability matches. Within one build, identical new blocks are shared only
when both availability and access class match. Historical immutable placement
is preserved by incremental builds; a full build rewrites all blocks into the
current placement classes.

Full rebuilds authenticate the existing snapshot and increment its release
sequence, while disabling block reuse and the unchanged-source shortcut. They
can reconstruct missing old segments from source. A corrupt or untrusted
existing snapshot is an error rather than permission to reset release ordering.

The reference publisher consolidates when at least 64 retained segments are
at most 64 KiB each, or a segment has at least 1 MiB dead payload and no more
than half its payload live. Candidates are selected by unique live plaintext
size, within a 64 MiB rewrite budget per build. Duplicate references count once;
compressed bytes cannot bypass the plaintext budget. Selected blocks are
recreated from verified source under the existing availability/access partition.
Unchanged content still publishes a new sequence if consolidation or an
increased sequence floor requires a new snapshot. Existing segments remain
available until the staged replacement has passed verification and committed.
