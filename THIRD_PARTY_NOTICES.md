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

## PuriPuly Heart

- Source: https://github.com/kapitalismho/PuriPuly-heart `dev@e28ac7f55f00e225064ef6dd51937b24a4079a7d`
- Local reference revision: `9d21a6ceb2b97752ae3e795895a94f802432887a`
- License: GNU Affero General Public License v3 or later
- License text: `assets/prompts/LICENSE-PuriPuly-Heart`

The translation prompt resources under `assets/prompts/` are external
resources, not prompts embedded in the executable. `src/prompt.rs` is derived
from the same PuriPuly prompt contract and retains that license notice. See
`assets/prompts/SOURCE.md`.

The process identity and peer-capture rules in `src/peer_resolver.rs`,
`src/peer_capture.rs`, and `native/peer_capture/src/processes.rs` also adapt
PuriPuly Heart's AGPL-licensed implementation. These components are likewise
covered by `AGPL-3.0-or-later`; see `LICENSE-PuriPuly-Heart` under
`assets/prompts/`.

The VRChat scene contract in `src/scene.rs` — the log-line parser, presence
tracker, snapshot type, and snapshot provider port — adapts PuriPuly Heart's
`core/vrchat_scene.py`, `core/vrchat_scene_events.py`,
`core/vrchat_scene_parser.py`, and `core/vrchat_scene_tracker.py` and is
likewise covered by `AGPL-3.0-or-later`.

The OpenVR overlay bridge protocol in `src/overlay_protocol.rs` — the v16
launch manifest, presentation snapshot/block/calibration wire types, bridge
messages, capability contracts, child exit-code reasons, and the pinned
`openvr_api.dll` identity — adapts PuriPuly Heart's `core/overlay/protocol.py`,
`core/overlay/manifest.py`, `core/overlay/openvr_vendor.py`, and the wire shape
of its `native/overlay` Rust child. The final-only overlay presenter in
`src/overlay_presenter.rs` — block identity, text roles, blank suppression,
the two-block window, TTL/pacing, and revision semantics — adapts the
final-update paths of `core/overlay/presenter.py` and `core/overlay/state.py`.
The parent-side OpenVR bridge in `src/overlay_bridge.rs` — the authenticated
loopback WebSocket server, scene mailbox, session health, and bounded
diagnostics — adapts `core/overlay/bridge.py`, `core/overlay/bridge_mailbox.py`,
`core/overlay/bridge_session.py`, `core/overlay/bridge_transport.py`, and
`core/overlay/child_diagnostics.py`. The OpenVR child process supervision in
`src/overlay_process.rs` — the per-run launch manifest, executable and
`openvr_api.dll` identity checks, bounded child-pipe event intake, and the
graceful-shutdown/terminate/bounded-reap lifecycle — adapts
`core/overlay/process.py`, `core/overlay/process_adapter.py`, and
`core/overlay/process_runners.py`. All are likewise covered by
`AGPL-3.0-or-later`.

## tungstenite

- Project: https://github.com/snapview/tungstenite-rs
- Version: 0.30.0
- License: MIT OR Apache-2.0

Used for the blocking loopback WebSocket server (handshake feature only, no
TLS) of the parent-side OpenVR overlay bridge.

## getrandom

- Project: https://github.com/rust-random/getrandom
- Version: 0.4.3
- License: MIT OR Apache-2.0

Used to mint per-launch overlay bridge session tokens and overlay instance
ids from the OS random source.

## socket2

- Project: https://github.com/rust-lang/socket2
- Version: 0.6.5
- License: MIT OR Apache-2.0

Dev-dependency only: sets small socket receive buffers in loopback bridge
tests so backpressure behavior is deterministic.

The planned VR overlay child process reuses PuriPuly Heart's `native/overlay`
executable (AGPL-3.0-or-later) unmodified; it is not yet bundled. When
packaged, it loads a vendored `openvr_api.dll` from
ValveSoftware/openvr v2.15.6 (BSD-3-Clause, Copyright (c) 2015 Valve
Corporation), pinned to SHA-256
`bab8ac6ef64e68a9ca53315b0014d131088584b2efdfa6db511d67ec03cfcb4a` and
verified before launch; the DLL is likewise not bundled here.

## Silero VAD

- Project: https://github.com/snakers4/silero-vad
- Version: 6.2 GGUF, selected by PuriPuly Heart's model catalog
- License: MIT
- Copyright: 2020-present Silero Team
- Artifact installed on demand: `var/models/vad/silero-vad-v6.2-F32.gguf` (never bundled)
- SHA-256: `0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6`

See `assets/vad/LICENSE-silero-vad` and `assets/vad/NOTICE.md`.

## vad.cpp and hex-vrc-vad-helper

- Project: https://github.com/mybigday/vad.cpp
- Revision: `adf856b7e68cc1fff8db5da2688e34b6fb46da7e`
- License: MIT
- Copyright: mybigday and contributors

`native/vad_helper` builds a standalone C++17 child executable around
vad.cpp with CUDA and OpenMP disabled. It loads one causal, single-output
speech VAD GGUF on CPU (vad.cpp kernels) or Vulkan (loadable ggml module) and
serves independent probability streams over a binary stdin/stdout protocol;
all gating, routing, and policy stay in the Rust parent.

## ggml (vad.cpp submodule)

- Project: https://github.com/ggml-org/ggml
- Revision: `ffa4e8b80930029a35991f94e7c8a93cd67730ab`
- License: MIT
- Copyright: ggml authors

Statically linked CPU code and loadable `native/vad/ggml*.dll` modules in
`hex-vrc-vad-helper`. Its license ships verbatim at
`native/vad/licenses/LICENSE-ggml` in the portable package. The system Vulkan
loader (`vulkan-1.dll`) is not bundled.

## nlohmann/json

- Project: https://github.com/nlohmann/json
- Version: 3.12.0
- License: MIT
- Copyright: Niels Lohmann

Header-only JSON parser used by `hex-vrc-vad-helper`. Its license ships
verbatim at `native/vad/licenses/LICENSE-nlohmann-json`.

## FireRedVAD

- Project: https://github.com/FireRedTeam/FireRedVAD
- Model: Stream-VAD Q8_0 GGUF (`fzcfweasdferttgg/speech-models` at
  `73d9824a9db43bbd43504aa0f0b0977ef57b830e`)
- License: Apache-2.0
- Artifact installed on demand: `var/models/vad/firered-stream-vad-q8_0.gguf` (never bundled)
- SHA-256: `b0ae799741bd778e0e99e3487d2ac92722eafb86478902f09c4ff1f50aa98e96`

See `assets/vad/LICENSE-FireRedVAD` and `assets/vad/NOTICE.md`.
