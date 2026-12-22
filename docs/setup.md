# Portable setup and verification

`prototype-1` is a Windows 10/11 x64 portable prototype. The release package is
assembled by `scripts/package-prototype1.ps1` into `var/packages/prototype-1`
and verified by `scripts/smoke-prototype1.ps1`.

## Requirements and current state

- A current Windows 10/11 x64 installation and an AVX2-capable CPU.
- OpenGL 2.0+ for the native `glow` GUI. This is a GPU/driver requirement, not a
  feature negotiated by the audio pipeline.
- Explicit CPU selection or a Vulkan-capable GPU selected by exact PCI BDF.
- Sufficient disk space for the three separately downloaded models.

Use the complete extracted package rather than copying only the executable.
Published archives are available from
[GitHub Releases](https://github.com/fzcfweasdferttgg-png/vrc-stuff/releases).
The current prerelease asset may lag behind the `prototype-1` source branch;
compare its included `build-info.json` and manifest before assuming a source fix
is present.

The GUI is currently an early settings/transcript frontend rather than a polished
end-to-end workflow. All synthetic, real-model, microphone, and loopback checks
can be run without it; see [testing.md](testing.md).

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

Provider secrets and the MCP pipe token are intentionally stored as plaintext in
`var/config/secrets.json`. They must not enter Git, logs, archives, screenshots,
or public reports. Whole-device loopback additionally requires explicit consent
and warns about speaker/microphone self-echo.

## First run

1. Extract the complete package and run `RUN-PROTOTYPE-1.bat`.
2. Open **Settings**, choose **CPU (explicit)** or **Vulkan GPU** with an exact
   PCI address (`0000:03:00.0`).
3. Click **Use verified default models (all three)**, then download each of the
   three roles (Sortformer diarization, Whisper STT, ECAPA-TDNN embeddings) into
   `var/models/`. Downloads happen only on explicit request.
4. Choose a WAV fixture under `var/fixtures/`, a microphone, or whole-device
   system loopback (requires explicit self-echo consent), then start capture.

For explicit speaker enrollment and identity evaluation through CLI/MCP, see
[identity.md](identity.md). Temporal speaker slots and personal identity are
separate claims; current identity-quality limitations are documented there.

## Building from source

Use Rust 1.91 or newer and the locked dependency graph:

```bat
cargo build --release --locked
```

The existing native helper build scripts use CMake, Ninja, and LLVM-MinGW.
Rebuilding their Vulkan modules additionally requires the Vulkan SDK (`glslc` and
headers/libraries). These build tools are not runtime requirements for the packed
application. See the helper READMEs under `native/` for exact pinned revisions and
build commands.

## Noninteractive verification

```bat
prototype-1.exe --version
prototype-1.exe check --json
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\smoke-prototype1.ps1
```
