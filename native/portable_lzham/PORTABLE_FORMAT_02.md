# PPLPAK02 experimental grouped multi-volume format

PPLPAK02 is additive. PPLPAK01 commands, bytes, and tests remain supported. PPLPAK02 implements development packing, incremental archive update, deep verification, independent volume checks, and full unpack. The separate `standard-v1` adapter supplies the three-state runtime policy and prepared-cache bootstrap contract.

## Layout

```text
<packs>/
  current                         # legacy full generation SHA-256 or short vNNNNNNNN; LF, CRLF, or no final newline
  generations/
    <generation-id-or-short-name>/
      generation.pplm
      python/v000000.pplv ...
      disk/v000000.pplv ...
      sources/v000000.pplv ...
```

The three groups are always present in the manifest in `python`, `disk`, `sources` order. Empty groups have no volumes and may have no directory. `current` accepts exactly one valid lowercase generation ID or short directory name with LF, CRLF, or no trailing newline; extra lines, mixed/malformed terminators, uppercase IDs, and other content are rejected.

Grouping is path-based:

- `runtime/python/**` -> `python`
- `native/build/**`, `native/third_party/**`, `docs/prompts/**` -> `disk`
- every other selected path -> `sources`

Input selection still uses `git ls-files -z`, with the PPLPAK01 exclusions, path validation, collision rejection, real-LFS-payload requirement, and source rehashing during compression. A source change between passes aborts publication.

## Generation manifest

All integers are unsigned little-endian. `generation.pplm` starts with a 128-byte header:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `PPLGEN02` |
| 8 | 4 | Header size (128) |
| 12 | 4 | Version (2) |
| 16 | 4 | LZHAM dictionary log2 (23) |
| 20 | 4 | Table update rate (0) |
| 24 | 4 | Compression level (2) |
| 28 | 4 | LZHAM deterministic-parsing flag |
| 32 | 8 | Maximum volume file bytes (96 MiB) |
| 40 | 8 | Group count (3) |
| 48 | 8 | File count |
| 56 | 8 | Volume count |
| 64 | 8 | Total raw file bytes |
| 72 | 8 | Total volume file bytes |
| 80 | 48 | Reserved zero |

The body then contains, in order:

1. Group records: `name_length:u32`, `reserved:u32`, `first_file:u64`, `file_count:u64`, `first_volume:u64`, `volume_count:u64`, `raw_size:u64`, and UTF-8 name bytes.
2. File records: `path_length:u32`, `group_index:u32`, `group_raw_offset:u64`, `file_size:u64`, `full_file_sha256:32 bytes`, and canonical path bytes.
3. Volume records: `group_index:u32`, `volume_index:u32`, `group_raw_offset:u64`, `raw_size:u64`, `volume_file_size:u64`, and `whole_volume_sha256:32 bytes`.

File raw ranges are contiguous in sorted path order within each group. Volume raw ranges are contiguous and cover the complete group. A file is assembled from the overlaps between its raw range and volume raw ranges; no per-file segment table is needed.

The generation ID is SHA-256 of the exact complete `generation.pplm` bytes. No timestamp, random value, machine path, Git revision, or parent ID is included. The directory name may be the legacy 64-character generation ID or a deterministic short name `v` plus eight decimal digits. `current` contains the directory name, while readers always derive the full generation ID from `generation.pplm`. Legacy full-hash pointers and directories remain valid; new publications use the next unused short name, and a pack with byte-identical content reuses an existing directory rather than allocating a duplicate.

## Volumes

Every volume is independently decodable without an earlier volume or shared dictionary. Its 64-byte header is:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `PPLVOL02` |
| 8 | 4 | Header size (64) |
| 12 | 4 | Version (2) |
| 16 | 4 | Dictionary log2 |
| 20 | 4 | Table update rate |
| 24 | 4 | Deterministic-parsing flag |
| 28 | 4 | Reserved zero |
| 32 | 8 | Group raw offset |
| 40 | 8 | Raw byte count |
| 48 | 8 | Compressed payload byte count |
| 56 | 8 | Reserved zero |

The remainder is one raw LZHAM v1.0 stream. The nominal raw range is 16 MiB. Compression uses the same 8 MiB dictionary, default level, deterministic parsing, and no helper threads as PPLPAK01. If the complete volume would exceed 96 MiB, the writer deterministically splits the raw range into left/right halves and retries. Every published volume is checked against the actual 96 MiB cap.

The manifest's whole-volume SHA-256 covers the header and payload. Decoding also checks the header against the manifest, exact raw output size, LZHAM status, and Adler-32. Streaming decompression requires exact compressed-input consumption; trailing or unused payload bytes are rejected. Codec calls that consume and produce zero bytes fail, and excess uncompressed output is rejected. Full verification assembles every file and checks its SHA-256. Selected-generation directories reject missing, unexpected, or extra inventory entries.

## Publication and extraction

Packing writes a unique staging generation. If a valid current generation exists, a group whose complete file list, offsets, sizes, and SHA-256 hashes are unchanged is copied volume-by-volume with size/hash verification instead of being recompressed. Source files in reused groups are hashed again before publication so a change during the reuse pass aborts the update. Thus a source-only edit reuses `python` and `disk`; an app/source edit never recompresses native payload. Changed groups are compressed independently. The writer writes and flushes volumes, writes the manifest last, deep-verifies all staged volumes/files, then renames staging to the content-addressed generation. If that generation already exists, its manifest and complete payload must be verified identical before reuse. `current` is written to a same-parent temporary file, flushed, and replaced last with `MoveFileExW` replace/write-through semantics. Failure leaves the previous `current` usable.

Unpacking requires a new destination, creates a temporary sibling, verifies volumes and per-file hashes while writing, optionally compares every source file chunk by chunk, and atomically renames only after success.

## Repeated archive update

```text
portable_archive.exe update02 <source-root> <git-ls-files-z-list> <packs-directory> [--dry-run|--status] [--full] [--cleanup] [--json]
```

The default update uses the unchanged-group reuse described above. Source files are hashed to select `reused_groups` and `rebuilt_groups`; unchanged `python` and `disk` volumes are copied and hash-checked, not recompressed. `--full` deliberately compresses every group again. Because generation identity is content-derived, a full rebuild of unchanged input replaces nothing semantically: it validates and reuses the same generation ID and bytes without creating a duplicate generation.

`--dry-run` and the equivalent reporting form `--status` hash the selected sources and report the proposed group actions without creating or changing the packs directory, publishing `current`, or cleaning generations. `--json` emits `pplpak-update-v1` for both reports and completed updates. These reports do not claim that source content is unchanged globally; they compare it with the current generation manifest.

A mutating update deep-verifies the staged generation and then deep-verifies the published current generation. If the post-publication readback fails, the tool restores the previous `current` pointer (or removes a first-publication pointer) before returning the error when the filesystem permits it. `--cleanup` runs only after those steps succeed. It removes recognized, manifest-valid, non-current generation directories, never the active generation. Unrecognized, damaged, reparse-point, staging, and unrelated directories are left alone. A failed update leaves the previous `current` and old generations in place and performs no cleanup. The tool never runs Git commit/push, contacts GitHub, or changes the selected runtime state; repeated GitHub publication remains an explicit external step.

The PowerShell wrapper exposes the same operation as `scripts/portable_lzham.ps1 update02 [-DryRun|-Status] [-Full] [-Cleanup] [-Json]` and selects files with `git ls-files -z`.

## Legacy directory migration

```text
portable_archive.exe migrate02 <packs-directory> [--apply]
```

Without `--apply`, `migrate02` is a dry run. It loads the current generation through either pointer format, deep-verifies every volume/file, and reports `result:"planned"`, the full generation ID, the legacy directory name, and the next short name without writing anything. With `--apply`, it atomically renames the verified legacy directory to the next unused short name, publishes the new `current` pointer, and deep-verifies the migrated generation again. The full generation ID and all file bytes are unchanged. A failure restores the previous pointer and directory when possible; already-short installations return `result:"already-short"` without mutation. No other generation, cache, journal, or user data is deleted or changed.

## Experimental limitations

- Runtime state policy, application/Python ABI, bootstrap compatibility, and cache compatibility are not yet fields in this development container; they belong to the later state integration.
- No direct LZHAM Python importer, delta format, or SFX is implemented. Prepared generation caches and launcher integration belong to `standard-v1`, not the container bytes.
- Independent volumes trade compression ratio and codec initialization overhead for independent rebuild/decode behavior.
- The 96 MiB deterministic-splitting path is implemented, but small tests use a 16 MiB nominal block and do not naturally trigger a 96 MiB oversize.
