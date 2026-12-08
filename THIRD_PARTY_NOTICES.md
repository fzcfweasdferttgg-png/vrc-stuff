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

## Jiff

- Project: https://github.com/BurntSushi/jiff
- Version: 1.1.0
- License: Unlicense OR MIT

Used for VRChat log timestamp parsing in `src/scene_log.rs`.

## windows-version

- Project: https://github.com/microsoft/windows-rs
- Version: 0.101.0
- License: MIT OR Apache-2.0

Used to read the real Windows build number (`RtlGetVersion`) for the
process-loopback platform gate in `src/peer_native.rs`.

## ProcTap

- Project: https://github.com/m96-chan/ProcTap
- Reference version: 1.1.1, as vendored by PuriPuly Heart
- License: MIT
- Copyright: 2025 Yusuke Harada

The WASAPI process-loopback activation and format selection in
`native/peer_capture/src/capture.rs` are adapted from ProcTap's native
implementation. The Rust protocol, process lifetime handling, and helper
architecture are hex-vrc-specific. The ProcTap copyright is retained in
`LICENSE`.

## PuriPuly Heart translation prompts

- Source: https://github.com/kapitalismho/PuriPuly-heart `dev@e28ac7f55f00e225064ef6dd51937b24a4079a7d`
- Assets: `assets/prompts/`
- License: GNU Affero General Public License v3 or later
- License text: `assets/prompts/LICENSE-PuriPuly-Heart`

`src/prompt.rs` is derived from the same PuriPuly prompt contract and retains
that license notice. These are external resources, not prompts embedded in the
executable. See `assets/prompts/SOURCE.md`.

The process identity and peer-capture rules in `src/peer_resolver.rs`,
`src/peer_capture.rs`, and `native/peer_capture/src/processes.rs` also adapt
PuriPuly Heart's AGPL-licensed implementation, using local reference revision
`9d21a6ceb2b97752ae3e795895a94f802432887a`. These components are likewise
covered by `AGPL-3.0-or-later`; see `LICENSE-PuriPuly-Heart` under
`assets/prompts/`.

The VRChat scene contract in `src/scene.rs` — the log-line parser, presence
tracker, snapshot type, and snapshot provider port — adapts PuriPuly Heart's
`core/vrchat_scene.py`, `core/vrchat_scene_events.py`,
`core/vrchat_scene_parser.py`, and `core/vrchat_scene_tracker.py` from the
same local reference revision and is likewise covered by
`AGPL-3.0-or-later`.

## Silero VAD

- Project: https://github.com/snakers4/silero-vad
- Version: 6.2 GGUF, selected by PuriPuly Heart's model catalog
- License: MIT
- Copyright: 2020-present Silero Team
- Artifact installed on demand: `var/models/vad/silero-vad-v6.2-F32.gguf` (never bundled)
- SHA-256: `0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6`

See `assets/vad/LICENSE-silero-vad` and `assets/vad/NOTICE.md`.
