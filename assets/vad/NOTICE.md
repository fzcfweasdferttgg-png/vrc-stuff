# VAD model metadata

Models are never bundled in the portable package. Explicit preparation downloads
the selected pinned artifact into `var/models/vad/` and verifies its exact byte
size and SHA-256 before use. No ONNX model or runtime is used.

## Default: Silero VAD 6.2 GGUF (F32) — transcribe.cpp

- Model: Silero VAD 6.2 GGUF (F32)
- Source: https://github.com/snakers4/silero-vad
- GGUF repository: https://huggingface.co/handy-computer/silero-vad-v6.2-gguf
- Revision: `a9b2d61c20ae4ddf3644edb34969e8185a485448`
- License: MIT; see `LICENSE-silero-vad`
- Download filename: `silero-vad-v6.2-F32.gguf`
- Size: 1,241,056 bytes
- SHA-256: `0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6`

This is the default GGUF model selected by PuriPuly Heart's `silero-vad-v6.2`
model catalog entry, loaded in-process through transcribe.cpp on CPU or Vulkan.
The pinned revision and digest match Hex's transcribe.cpp VAD artifact.

## Default shortlist: FireRedVAD Stream-VAD Q8_0 GGUF — vad.cpp helper

- Model: FireRedVAD Stream-VAD (causal, single-output speech probabilities)
- Source: https://github.com/FireRedTeam/FireRedVAD
- GGUF repository: https://huggingface.co/fzcfweasdferttgg/speech-models
- Revision: `73d9824a9db43bbd43504aa0f0b0977ef57b830e`
- License: Apache-2.0; see `LICENSE-FireRedVAD`
- Remote path: `vad/firered/firered-stream-vad-q8_0.gguf`
- Installed basename: `firered-stream-vad-q8_0.gguf`
- Size: 733,408 bytes
- SHA-256: `b0ae799741bd778e0e99e3487d2ac92722eafb86478902f09c4ff1f50aa98e96`

This model runs in the standalone `hex-vrc-vad-helper` (vad.cpp) shipped under
`native/vad/` with its ggml CPU/Vulkan modules and MIT license notices.

## Extended causal vad.cpp VAD choices (same repository and revision)

All eleven additional built-ins below install under `var/models/vad/` by their
exact basename and are marked `Extended` in the catalog; Silero models use the
MIT `LICENSE-silero-vad` terms and FireRed models use Apache-2.0
`LICENSE-FireRedVAD`:

| Catalog id | Remote path | Bytes | SHA-256 |
| --- | --- | ---: | --- |
| `silero-v6.2-q8_0` | `vad/silero/silero-v6.2-q8_0.gguf` | 477,792 | `4e8cf88b59e7ad18080537485d69ae37f8ab924417ba75039fbf6372c4163700` |
| `silero-v6.2-f16` | `vad/silero/silero-v6.2-f16.gguf` | 621,184 | `9eb4e5af58826490b6f1f6c43f3ef27ca7cb1fb5300712a354a6f874f6053a4c` |
| `silero-v6.2-f32` | `vad/silero/silero-v6.2-f32.gguf` | 1,237,632 | `27174279edffae3d2e2c0e60913513adec415f2a22e057aa47fc4e64d1c890c5` |
| `silero-v6.0-q8_0` | `vad/silero/silero-v6.0-q8_0.gguf` | 477,792 | `382fbbd77a345bca6005ace494e03b6f8d28f279090208e2c96815150b6bbc4d` |
| `silero-v6.0-f16` | `vad/silero/silero-v6.0-f16.gguf` | 621,184 | `113d8f52d53b9e29e6d579331baa86d57c9d8d22eae4e1437064f411d42055d0` |
| `silero-v6.0-f32` | `vad/silero/silero-v6.0-f32.gguf` | 1,237,632 | `6ed76dcfaa726b9c29181aa1a1894973d2518366c88fc55835131540dda67f34` |
| `silero-v5.1.2-q8_0` | `vad/silero/silero-v5.1.2-q8_0.gguf` | 477,792 | `6dfb52bab4596be49b80eb4bc27db01d079f5e77bea97c248debc227ed9cb5d4` |
| `silero-v5.1.2-f16` | `vad/silero/silero-v5.1.2-f16.gguf` | 621,184 | `06b77db93527a07a12e584054f2815ace50d75ed3ee6c38721c7aca69a5cefed` |
| `silero-v5.1.2-f32` | `vad/silero/silero-v5.1.2-f32.gguf` | 1,237,632 | `67c45755f2856f049f2a848da871bd55c8afd786796f2292acc81ef979e3fe91` |
| `firered-stream-vad-f16` | `vad/firered/firered-stream-vad-f16.gguf` | 1,143,168 | `bc3f6c5f45ba76c034af3ed62f30cf025ae730bf3fdf97548c756f902fb6f30e` |
| `firered-stream-vad-f32` | `vad/firered/firered-stream-vad-f32.gguf` | 2,274,176 | `cd24c39dd974e0bc003e025d7dbbab1462287c482cf70a764fe40de1315c0937` |

Note: `silero-v6.2-f32.gguf` (vad.cpp schema, 1,237,632 bytes) is a different
artifact from the default transcribe.cpp `silero-vad-v6.2-F32.gguf`
(1,241,056 bytes). Only causal, single-output speech VAD models are accepted;
non-streaming FireRed (`firered-vad-*`), smart-turn, and Nemotron diarization
GGUFs are excluded. ModelScope mirror mappings are verified for all 14
built-ins under `fzcfweasdferttggpng/speech-models` at revision
`1d64ce142a05e1a8046ef9e155cdad28cd4ccf99` (identical byte counts and
SHA-256 digests; Whisper and the default transcribe.cpp Silero live under
`whisper/whisper-large-v3-turbo/gguf/Q8_0/` and
`silero_vad/silero-vad-v6.2/gguf/F32/`).
