# PPLPAK01 prototype format

All integers are unsigned little-endian. Paths are canonical UTF-8 with `/` separators. This prototype has no delta support, member-level random access, file metadata, or ZIP/7z compatibility.

## File layout

1. 128-byte header.
2. Plain manifest.
3. One raw LZHAM v1.0 stream covering the concatenation of all file bytes in sorted manifest order.

### Header

| Offset | Size | Field |
|---:|---:|---|
| 0 | 8 | `PPLPAK01` magic |
| 8 | 4 | Header size (128) |
| 12 | 4 | Format version (1) |
| 16 | 4 | LZHAM dictionary log2 (23 in this PoC) |
| 20 | 4 | LZHAM table update rate (0 = default) |
| 24 | 4 | Flags (0) |
| 28 | 4 | Reserved (0) |
| 32 | 8 | Manifest byte size |
| 40 | 8 | Compressed LZHAM payload byte size |
| 48 | 8 | Total uncompressed file byte size |
| 56 | 8 | File entry count |
| 64 | 32 | SHA-256 of exact manifest bytes |
| 96 | 32 | SHA-256 of exact compressed LZHAM payload bytes |

The payload offset is `128 + manifest_size`; these three sizes must sum exactly to the artifact size.

### Manifest

The manifest starts with the 8-byte `PPLMAN01` magic. Each entry then contains:

| Size | Field |
|---:|---|
| 4 | UTF-8 path byte length |
| 4 | Reserved (0) |
| 8 | Uncompressed file size |
| 32 | SHA-256 of the uncompressed file bytes |
| variable | Canonical relative path bytes |

There is no per-file compressed offset: extraction is sequential. The manifest entry count and uncompressed sizes must match the header totals.

## Packing

The input is NUL-delimited output from `git -c core.quotepath=false ls-files -z`. The prototype normalizes and sorts paths, rejects unsafe paths and collisions, excludes `.git`, `var/data_user`, `var/cache`, `runtime/.venv`, `__pycache__` content, and `.pyc`/`.pyo` transient bytecode, and rejects Git LFS pointer stubs. It enforces the same limits as extraction: at most 1,000,000 files and a manifest of at most 256 MiB. Checked artifact-size arithmetic and the below-2-GiB requirement are enforced before the temporary artifact is published. The packer hashes each source file, then streams and rehashes it during compression; any source change between passes aborts packing. LZHAM uses deterministic parsing, default level, an 8 MiB dictionary, and no helper threads.

## Extraction and integrity

The extractor validates all sizes, manifest and payload SHA-256 hashes, every per-file SHA-256 hash, LZHAM status/Adler-32, exact compressed-stream consumption, and exact total output size. Any codec call that consumes and produces zero bytes is an error; `HAS_MORE_OUTPUT` with no declared output bytes remaining is rejected as excess output. Paths reject absolute/drive forms, empty/`.`/`..` components, invalid UTF-8, Windows-invalid or reserved names, trailing spaces/dots, duplicates, case-insensitive collisions, and file/directory prefix collisions. Reserved-device matching is case-insensitive, applies before the first extension dot, and covers `CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM0`–`COM9`, `LPT0`–`LPT9`, and the superscript-digit `COM`/`LPT` variants recognized by Windows.

Extraction requires a destination that does not exist. Files are created with `CREATE_NEW` inside a new temporary sibling directory. When requested, every extracted file is also compared chunk-by-chunk with its source before publication. The temporary directory is renamed to the destination only after every check passes; failures remove the temporary tree and leave the destination absent.
