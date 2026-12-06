# Third-party notices

## Hex

- Project: https://github.com/anomalyco/hex
- Source revision: `47006b2d45fcc3527e6ee803e261fa905e9e0c90` (Hex 3.6.1)
- License: MIT
- Copyright: Christopher Langton

The atomic file replacement in `src/durable.rs` is adapted from Hex's
`src/durable.rs`. The path, settings, bounded-queue, model-verification, and
single-owner designs adapt the Hex sources listed in `docs/architecture.md`.
The Hex license and copyright are retained in `LICENSE`.

No Hex desktop UI, branding, release service, or update infrastructure is
included.

## transcribe.cpp

- Project: https://github.com/anomalyco/transcribe.cpp
- Revision: `762cd9f9df42975a91a2690012fa12c3f34d2528`
- License: MIT
- Copyright: 2026 The transcribe.cpp authors

The safe Rust binding and native library provide GGUF ASR/VAD with CPU and
Vulkan only. CUDA features and payloads are not enabled.

## rosc

- Project: https://github.com/klingtnet/rosc
- Version: 0.11.4
- License: MIT OR Apache-2.0

Used for OSC Chatbox and typing packet encoding.

## PuriPuly Heart translation prompts

- Source: https://github.com/kapitalismho/PuriPuly-heart `dev@e28ac7f55f00e225064ef6dd51937b24a4079a7d`
- Assets: `assets/prompts/`
- License: GNU Affero General Public License v3 or later
- License text: `assets/prompts/LICENSE-PuriPuly-Heart`

`src/prompt.rs` is derived from the same PuriPuly prompt contract and retains
that license notice. These are external resources, not prompts embedded in the
executable. See `assets/prompts/SOURCE.md`.

## Silero VAD

- Project: https://github.com/snakers4/silero-vad
- Version: 6.2 GGUF, selected by PuriPuly Heart's model catalog
- License: MIT
- Copyright: 2020-present Silero Team
- Artifact installed on demand: `var/models/vad/silero-vad-v6.2-F32.gguf` (never bundled)
- SHA-256: `0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6`

See `assets/vad/LICENSE-silero-vad` and `assets/vad/NOTICE.md`.
