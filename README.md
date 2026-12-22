# prototype-1

`prototype-1` is a Windows technology prototype for **real-time speaker-attributed
transcription and translation from mixed audio**. It is a separate project, not a
VRChat plugin and not a feature of `hex-vrc`.

The central proof is not VAD or a transcript alone: Sortformer timestamps and
overlap metadata are joined with independently executed STT and speaker embeddings
without splitting audio into per-speaker tracks.

## What is working

- WAV fixtures, physical microphones, and whole-device WASAPI loopback.
- Sortformer / Nemotron-3-Diarization with up to eight arrival-ordered speaker
  slots and preserved overlap.
- transcribe.cpp Whisper STT and voice-detect.cpp ECAPA-TDNN embeddings running
  independently after bounded resource admission.
- Exact encoder-family matching for registered speaker identities. Unknown,
  short, uncertain, and overlapping speech are reported without identity guesses.
- Explicit CPU or Vulkan execution on one exact persistent PCI BDF. A Vulkan
  failure never silently retries on CPU.
- Optional OpenAI-compatible Chat Completions and Anthropic-compatible Messages
  translation providers with primary/backup settings.
- A small native Rust GUI with English, Russian, and Korean text and bundled Noto
  CJK glyphs.
- Machine-readable CLI checks, a local Windows named-pipe MCP adapter, and opt-in
  real-model/live-hardware tests that do not require the GUI.

## Measured evidence

On the current Windows 11 host, the complete AMI fixture produced **11/11 joined
utterances** on both an AMD Radeon RX 7900 XTX and an NVIDIA GeForce RTX 5060 Ti.
A sustained physical WASAPI loopback run on AMD captured 60.238 seconds of live
multi-speaker audio with **18/18 joined utterances**, three speaker slots, and
four preserved overlap intervals. A webcam microphone also completed a real joined
utterance.

These are measured prototype results, not a universal real-time or recognition
accuracy guarantee. Hardware coverage is still limited to the tested host. See
[docs/pipeline.md](docs/pipeline.md) for the exact evidence and scope.

## Requirements

- Current Windows 10/11 x64.
- AVX2-capable CPU.
- OpenGL 2.0+ for the `glow` GUI renderer.
- Either explicit CPU selection or a supported Vulkan driver and an exact PCI BDF.
- Explicitly downloaded models. No model is bundled in the repository or release
  archive.

The product uses **no CUDA, ONNX Runtime, or Python runtime**. On older CPUs,
Whisper Q8_0 may run slower than real time; this is reported rather than hidden.

## Start

The current source branch is
[`prototype-1`](https://github.com/fzcfweasdferttgg-png/vrc-stuff/tree/prototype-1).
Development packages may be published under
[GitHub Releases](https://github.com/fzcfweasdferttgg-png/vrc-stuff/releases).
A prerelease archive can lag behind fixes in the source branch; use its included
build identity to distinguish them.

1. Read [docs/setup.md](docs/setup.md) for package layout and first-run setup.
2. Prepare the three verified models explicitly into `var/models`.
3. Select an input and an exact compute device.
4. Use the GUI, or use [docs/testing.md](docs/testing.md) for noninteractive CLI,
   MCP, real-model, microphone, and loopback verification.

## Current limitations

- The GUI is an early configuration and transcript frontend, not a polished or
  complete user workflow. The automated and live checks do not depend on it.
- Live translation-provider credentials have not yet been exercised on the target
  host. The HTTP adapters have deterministic tests, but this is not a live provider
  endorsement.
- **Personal identity accuracy is currently weak on the small AMI evaluation.** At
  threshold 0.85 all four known-speaker rows were rejected; lowering the threshold
  produced a wrong identity. The enrollment/evaluation workflow works, but reliable
  personal recognition is not established. See [docs/identity.md](docs/identity.md).
- AMD devices lacking `VK_EXT_pci_bus_info` use a Windows LUID/D3DKMT fallback only
  when the Vulkan device description is unique. Ambiguous identities fail closed.
  That fallback currently covers PCI domain zero; non-zero domains require the
  native Vulkan extension.
- The headless `wgpu` GUI test harness has a host-specific crash on the current
  dual-GPU machine. This is separate from the product's `glow` renderer and is
  documented in [docs/testing.md](docs/testing.md).
- No backward-compatibility or migration guarantees are made during development.

## Privacy and secrets

Whole-device loopback requires explicit consent and carries a speaker/microphone
self-echo warning. Provider secrets and the MCP pipe token are intentionally stored
as plaintext under `var/config`; they must not enter Git, logs, archives,
screenshots, or public reports. Use non-private audio for tests.

## Documentation

- [Architecture](docs/architecture.md) — processing graph, identity rules, and
  runtime ownership.
- [Pipeline contract and measured results](docs/pipeline.md) — timing, parallel
  jobs, lifecycle, and live evidence.
- [Setup](docs/setup.md) — requirements, package layout, and first run.
- [Testing](docs/testing.md) — synthetic CLI/MCP checks, real-model tests, live
  hardware checks, and known harness limitations.
- [Speaker identity](docs/identity.md) — enrollment, benchmark schemas, similarity
  semantics, and the current measured identity limitations.
- [Identity integration plan](docs/identity-integration-plan.md) — staged validation
  of franken_whisper and ReDimNet2+ without changing the core pipeline prematurely.
- [Sortformer helper](native/sortformer_helper/README.md) — HXSD protocol and
  diarization evidence.
- [voice-detect helper](native/voice_detect_helper/README.md) — HXVE protocol,
  ECAPA identity, and GPU evidence.
- [Third-party notices](THIRD_PARTY_NOTICES.md).

See `LICENSE` and the included third-party notices for licensing information.
