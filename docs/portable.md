# PuriPuly Heart — Portable Version

Self-contained build: requires no installed Python and leaves nothing outside
the folder. The folder can be moved to another disk or computer — the launch
works relative to its location, the folder name is not hardcoded anywhere.

## Launch

`start.exe` — the single launch file, no parameters:

- **Launch** — normal start, no extra windows;
- **Launch with debug** — Python runtime console + debug UI controls in the
  program (key `--debug-ui-preview`);
- **Maintenance** — working with data without starting the program:
  - **Clear user data** — deletes all contents of `var/data_user`;
  - **Clear Python runtime temporary files** — deletes `__pycache__`
    (compiled code; use after changing code so the program does not follow
    the stale cache);
  - **Clear cache** — deletes all contents of `var/cache`
    (regenerable caches: downloaded packages, client caches, temp files;
    recreated automatically);
- **Exit**.

Item explanations are shown on hover. The launcher UI language follows the
Windows language; 35 languages are built in.

Notes: if the program exits with an error right after a normal start, the
launcher shows a dialog with the exit code (use debug for diagnostics). A
cleanup result with errors means some files are in use — close the program
and retry. Only one launcher window can be open at a time.

Secrets and API keys are stored in plain text inside `var/data_user/` —
encryption is deliberately not used.

## Structure

- `start.exe`, `start.cs` — launcher and its source (UTF-8)
- `src/` — program code (runs directly from the sources)
- `runtime/python/` — portable Python 3.14 + all dependencies (`Lib/site-packages`)
- `runtime/.venv/` — development and test environment
- `native/build/` — native recognition runtime: ASR worker, transcribe.cpp, ggml backends
- `native/third_party/` — license notices, fonts, OpenVR
- `native/` — Rust component sources (overlay etc.)
- `var/data_user/` — all user data: settings, models, secrets, logs
- `var/cache/` — regenerable caches and temp files (safe to delete)
- `docs/prompts/` — prompt templates (runtime data)
- `docs/` — portable guides and added/deleted feature logs (three languages)
- `scripts/`, `pyproject.toml`, `uv.lock`, `LICENSE` — build scripts, dependency manifests, license
- `tests/` — tests

## Portability and isolation

- The interpreter and all dependencies live in `runtime/python/`; the system
  Python is not used and not touched.
- `runtime/python/python314._pth` defines paths: standard library, own
  `Lib/site-packages`, sources `../../src`. Foreign environment variables
  (`PYTHONPATH`, `PYTHONHOME`) are ignored; the user site-packages is not
  mixed in.
- Registry, PATH and file associations are not modified.
- Application data always lives in `var/data_user/` inside the folder.
- All regenerable caches (pip, uv, Flet client, Hugging Face, temp files)
  live in `var/cache/` inside the folder; `var/data_user/` holds user data only.

## Package management

Manage packages with the portable interpreter only:

```
runtime\python\python.exe -m pip install <package>
runtime\python\python.exe -m pip install -U <package>
runtime\python\python.exe -m pip uninstall <package>
```

Everything stays inside the folder: package code and metadata in
`runtime/python/Lib/site-packages`, entry-point shims in `runtime/python/Scripts`,
download cache in `var/cache/pip`. The interpreter never touches system Python
locations. `runtime/python/INSTALLED_PACKAGES.txt` lists the packaged set.

## Portable LZHAM packaging

`PPLPAK01` is the existing sequential development/proof tool for a deterministic,
self-contained copy of the tracked portable folder. It embeds the real Git LFS
payloads, including the CUDA DLLs, so the unpacked copy does not require a
separate fetch from the LFS assets repository. The current tool only packs and
unpacks files. For the intended two-mode model — Development
environment and Full installation, with Ready as the technical packed
publication state — see [Portable runtime states](portable-states.md).
That system is a design proposal, not an implemented feature; a Compact
mode is reserved for future modular development, not a current third mode.

Packing selects only Git-tracked files and rejects LFS pointer stubs. `.git`,
`var/data_user`, `var/cache`, `runtime/.venv`, and all untracked files are
excluded. The tool build, caches, package, and extraction outputs stay under
`var/cache/portable_lzham/`.

From the repository root, with Zig and Git installed:

```powershell
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 build -Clean
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 pack -Output var/cache/portable_lzham/puripuly-portable.pplpak
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 unpack -Input var/cache/portable_lzham/puripuly-portable.pplpak -Output var/cache/portable_lzham/extracted
powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File scripts/portable_lzham.ps1 unpack -Input var/cache/portable_lzham/puripuly-portable.pplpak -Output var/cache/portable_lzham/extracted-verified -VerifyAgainst .
```

The package output and extraction destination must not already exist. Extraction
validates manifest, compressed-payload, and per-file SHA-256 hashes, codec status,
and sizes, and rejects unsafe, non-canonical, or colliding paths. Files are
extracted into a temporary sibling directory and atomically renamed to the
destination only after all integrity checks pass. The final command additionally
compares every extracted file with the source tree chunk by chunk before
publication.

Current limitations: extraction is sequential; there is no delta support,
member-level runtime loading, SFX, or application-launcher integration.

## Launcher rebuild

Run from the portable root:

```
%SystemRoot%\Microsoft.NET\Framework64\v4.0.30319\csc.exe /nologo /codepage:65001 /target:winexe /platform:anycpu /optimize+ /r:System.dll /r:System.Drawing.dll /r:System.Windows.Forms.dll /r:System.Core.dll /win32icon:src\puripuly_heart\data\icons\icon.ico /out:start.exe start.cs
```

The `/codepage:65001` flag is required: the source is UTF-8 (35 languages).
