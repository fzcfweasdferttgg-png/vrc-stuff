# Portable setup and verification

`prototype-1` is a Windows 10/11 x64 portable prototype. The release package is
assembled by `scripts/package-prototype1.ps1` into `var/packages/prototype-1`
and verified by `scripts/smoke-prototype1.ps1`.

## Layout

- `prototype-1.exe` — desktop GUI and noninteractive CLI (`--version`,
  `check --json`, `mcp serve` / `mcp stdio`).
- `RUN-PROTOTYPE-1.bat` — working-directory-aware GUI launcher; passes any
  arguments through to `prototype-1.exe` (for example `--version`).
- `transcribe.dll`, `ggml*.dll`, `ggml-cpu-*.dll` — pinned transcribe.cpp
  CPU/Vulkan backend modules loaded beside `prototype-1.exe`.
- `msvcp140.dll`, `vcruntime140.dll`, `vcruntime140_1.dll` — app-local MSVC CRT
  for the root binaries. Both native helpers are statically linked against the
  system MinGW CRT and keep their own pinned ggml modules isolated under
  `native/sortformer/` and `native/voice_detect/` so their ggml revisions never
  collide.
- `assets/fonts/` and `assets/prompts/` — bundled Noto Sans CJK KR font (OFL
  1.1) and prompt templates/notices.
- `docs/` — architecture, pipeline contract, and testing guide.

The package never bundles models, `var/`, settings, secrets, logs, or source
files. On first GUI launch, `prototype-1.exe` creates an empty `var/` directory
tree beside itself (`var/config`, `var/models`, `var/fixtures`,
`var/registry`). `--version` and `check --json` never create `var/`.

## First run

1. Extract the complete package and run `RUN-PROTOTYPE-1.bat`.
2. Open **Settings**, choose **CPU (explicit)** or **Vulkan GPU** with an exact
   PCI address (`0000:03:00.0`).
3. Click **Use verified default models (all three)**, then download each of the
   three roles (Sortformer diarization, Whisper STT, ECAPA-TDNN embeddings) into
   `var/models/`. Downloads happen only on explicit request.
4. Choose a WAV fixture under `var/fixtures/`, a microphone, or whole-device
   system loopback (requires explicit self-echo consent), then start capture.

## Noninteractive verification

```bat
prototype-1.exe --version
prototype-1.exe check --json
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke-prototype1.ps1
```
