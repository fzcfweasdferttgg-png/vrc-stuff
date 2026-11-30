# Portable LZHAM development packager

`PPLPAK01` is a source-based development and packaging tool for a deterministic, tracked portable-folder artifact. It is not connected to the Python runtime or source launcher, and it is not an SFX, ZIP, or 7z implementation.

## Prerequisites

- Windows.
- Zig with its Clang C++ frontend. The script checks `C:\Program Files\Zig\zig.exe`, then `zig.exe` on PATH; alternatively pass `-ZigPath`.
- Git on PATH for tracked-file packing.
- No global installation is performed by these commands.

## Build

From the repository root:

```powershell
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 build -Clean
```

The executable and all compiler caches are generated under `var/cache/portable_lzham/`. `-Clean` removes only the tool's generated build directory first.

## Pack tracked portable files

```powershell
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 pack -Output var/cache/portable_lzham/puripuly-portable.pplpak
```

Packing uses binary-safe `git -c core.quotepath=false ls-files -z` output. Untracked data is not selected. The packer excludes `.git`, `var/data_user`, `var/cache`, `runtime/.venv`, `__pycache__` content, and `.pyc`/`.pyo` transient bytecode, requires real Git LFS payloads, and enforces deterministic path order and all format limits. The output must not already exist.

## Unpack and optionally verify against the source tree

```powershell
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 unpack -Input var/cache/portable_lzham/puripuly-portable.pplpak -Output var/cache/portable_lzham/extracted
```

For chunk-by-chunk comparison with every selected source file before atomic publication:

```powershell
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 unpack -Input var/cache/portable_lzham/puripuly-portable.pplpak -Output var/cache/portable_lzham/extracted-verified -VerifyAgainst .
```

The destination must be new. Extraction occurs in a temporary sibling directory and is renamed only after all integrity checks and optional source comparisons pass.

## Small regression suite

After building, run:

```powershell
runtime/python/python.exe -I tests/scripts/test_portable_lzham.py
```

The normal suite uses small generated artifacts under `var/cache/portable_lzham/tests/`. The optional `--stress` flag adds the 1,000,001-entry and 256 MiB-manifest pack-limit tests; those are intentionally excluded from normal runs.

See `PORTABLE_FORMAT.md` for the container and safety contract and `PROVENANCE.md` for the pinned codec source and compatibility adjustments.

## Experimental PPLPAK02 grouped volumes

PPLPAK02 adds independent `python`, `disk`, and `sources` groups, independently decodable volumes with a 96 MiB cap, a canonical generation manifest/ID, and atomic `current` publication. It does not replace PPLPAK01 or change the runtime/launcher.

```powershell
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 pack02 -Output var/cache/portable_lzham/packs02
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 update02 -Output var/cache/portable_lzham/packs02 -DryRun -Json
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 update02 -Output var/cache/portable_lzham/packs02 -Cleanup -Json
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 verify02 -Input var/cache/portable_lzham/packs02
var/cache/portable_lzham/build/portable_archive.exe migrate02 var/cache/portable_lzham/packs02
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 unpack02 -Input var/cache/portable_lzham/packs02 -Output var/cache/portable_lzham/extracted02 -VerifyAgainst .
runtime/python/python.exe -I tests/scripts/test_portable_lzham02.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_update.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_recovery.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_lazy.py
runtime/python/python.exe -I native/portable_lzham/test_line_endings.py
```

See `PORTABLE_FORMAT_02.md` for exact fields, grouping, integrity, publication, incremental update, and current experimental limits. See `NATIVE_STATE.md` for the legacy isolated fixture-v1 contract. See `STANDARD_STATE.md` for the standard-layout three-state adapter, legacy Hybrid mapping, fast-path flags, explicit fixture/production mutation modes, prepared Compact caches, and integrated Unpacked pack deletion.
