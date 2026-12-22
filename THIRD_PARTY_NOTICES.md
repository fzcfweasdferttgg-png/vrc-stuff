# Third-party notices

## Hex

- Project: https://github.com/anomalyco/hex
- Source revision: `47006b2d45fcc3527e6ee803e261fa905e9e0c90` (Hex 3.6.1)
- License: MIT
- Copyright: Christopher Langton

The atomic file replacement in `src/durable.rs`, the portable path layout, the
redacted secret-store policy, and the named-pipe stdio bridge pattern adapt the
corresponding Hex patterns via the `hex-vrc` portable foundation. The Hex MIT
license and copyright are retained in `LICENSE`.

## eframe / egui / epaint

- Project: https://github.com/emilk/egui
- Version: 0.38.1
- License: MIT OR Apache-2.0

Used for the lightweight native OpenGL (`glow`) GUI. No Rune UI stack or web
screen-reader is enabled.

## egui_kittest (development only)

- Project: https://github.com/emilk/egui
- Version: 0.38.1
- License: MIT OR Apache-2.0

Used only in development tests for headless GUI screenshots, missing-glyph
panics, accessibility names, and typed intent clicks. Not linked into release
product builds.

## Noto Sans CJK KR

- Project: https://github.com/notofonts/noto-cjk
- Commit: `165c01b46ea533872e002e0785ff17e44f6d97d8`
- License: SIL Open Font License 1.1 (see `assets/fonts/OFL.txt` and
  `assets/fonts/NOTICE.md`)

Bundled unmodified to render English, Russian (Cyrillic), and Korean (Hangul)
UI text deterministically.

## Model Context Protocol Rust SDK (`rmcp`)

- Project: https://github.com/modelcontextprotocol/rust-sdk
- Version: 3.13.0
- License: Apache-2.0

Used for the optional local synthetic-check MCP server and official client
integration tests. Only the async stream/stdio transport is enabled; no HTTP
server or reqwest client is enabled.

## transcribe.cpp / ggml

- Project: https://github.com/anomalyco/transcribe.cpp
- Revision: `762cd9f9df42975a91a2690012fa12c3f34d2528` (`transcribe-cpp` 0.4.1)
- License: MIT (see `LICENSE-transcribe.cpp`; bundled ggml is also MIT)

Used for in-process Whisper speech-to-text on CPU and explicitly selected
Vulkan devices. Native stderr logging is disabled at backend initialization.

## ureq

- Project: https://github.com/alammendes/ureq
- Version: 3.6.0
- License: MIT OR Apache-2.0

Used only for explicit, user-initiated model downloads from pinned Hugging Face
and ModelScope revisions with native TLS (`SChannel`) and exact byte/SHA-256
verification before atomic promotion.

## hound (development only)

- Project: https://github.com/ruuda/hound
- Version: 3.5.1
- License: MIT OR Apache-2.0

Used only in opt-in development tests to decode 16 kHz mono WAV fixtures.

## ash

- Project: https://github.com/ash-rs/ash
- Version: 0.38
- License: MIT OR Apache-2.0

Used to load the system Vulkan driver dynamically and recover exact Windows PCI
identity from Vulkan LUIDs when a driver lacks `VK_EXT_pci_bus_info`. The loader
remains optional at runtime, so explicit CPU operation does not require Vulkan.

## cpal

- Project: https://github.com/RustAudio/cpal
- Version: 0.18.2
- License: Apache-2.0

Used for Windows microphone device enumeration and real-time input capture in
`src/adapters/audio/mic.rs`.

## rubato

- Project: https://github.com/HEnquist/rubato
- Version: 5.1.0
- License: MIT OR Apache-2.0

Used only with its FFT resampler feature for stateful 16 kHz mono input
normalization in `src/adapters/audio/resample.rs`, adapted from `hex-vrc`.

## windows / windows-core

- Project: https://github.com/microsoft/windows-rs
- Version: 0.62
- License: MIT OR Apache-2.0

Used for whole-device WASAPI render-endpoint loopback capture
(`IMMDeviceEnumerator` / `IAudioClient` / `IAudioCaptureClient`) in
`src/adapters/audio/wasapi.rs`, adapted from the hex-vrc native capture
packet pump. No process-specific VRChat capture or CUDA/ONNX payload is used.

## fslock

- Project: https://github.com/brunoczim/fslock
- Version: 0.2.1
- License: MIT

Used for a bounded, cancellable cross-process writer lock around speaker-registry
read/modify/write transactions. Atomic file replacement remains separate from
writer exclusion.

## Native helper engines

- `localai-org/voice-detect.cpp` (`cf9e1d5641c710bf7d6fc9642f9b4cf7d2bde9b6`)
- `mybigday/vad.cpp` (`adf856b7e68cc1fff8db5da2688e34b6fb46da7e`)
- `nlohmann/json` (`v3.12.0`)

Both native helpers are built and bundled with their upstream license files.
Models are never bundled in the repository or portable package.
