# VAD model metadata

- Model: Silero VAD 6.2 GGUF (F32)
- Source: https://github.com/snakers4/silero-vad
- GGUF repository: https://huggingface.co/handy-computer/silero-vad-v6.2-gguf
- Revision: `a9b2d61c20ae4ddf3644edb34969e8185a485448`
- License: MIT; see `LICENSE-silero-vad`
- Download filename: `silero-vad-v6.2-F32.gguf`
- Size: 1,241,056 bytes
- SHA-256: `0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6`

This is the GGUF model selected by PuriPuly Heart's `silero-vad-v6.2` model
catalog entry. The pinned revision and digest match Hex's transcribe.cpp VAD
artifact.

**No model is bundled in the portable package.** Explicit preparation downloads
this artifact into `var/models/vad/` and verifies its size and SHA-256 before
use. No ONNX model or runtime is used.
