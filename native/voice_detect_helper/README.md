# prototype-1-voice-detect-helper

Standalone C++17 speaker-embedding helper for
[voice-detect.cpp](https://github.com/localai-org/voice-detect.cpp). It loads a
verified speaker-recognition GGUF on CPU (or an explicitly selected Vulkan PCI
device) and computes L2-normalized embeddings from 16 kHz mono f32 PCM slices
over a bounded binary stdin/stdout protocol.

The native library is linked **only** into this helper executable, never into
the Rust application process, so its pinned ggml revision and process-global
backend lifetime cannot conflict with vad.cpp or transcribe.cpp. All embedding
calls inside the helper are serialized on a single worker thread because the
voice-detect ggml backend is a process-global singleton without a mutex.

The helper performs no network access, speaker identity matching, utterance
assembly, STT, or GUI policy. Those belong to the Rust parent.

## Build and test (Windows)

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File native\voice_detect_helper\scripts\build-voice-detect-helper.ps1 -Clean
powershell -NoProfile -ExecutionPolicy Bypass -File native\voice_detect_helper\scripts\test-voice-detect-helper.ps1 -ModelPath <path-to-ecapa-tdnn-voxceleb.gguf>
```

`build-voice-detect-helper.ps1` uses CMake + Ninja and `llvm-mingw` (from
`-LlvmMingwBin`, `var\tools\llvm-mingw`, or a read-only fallback under the
workspace's `hex-vrc\var\tools`). CMake `FetchContent` downloads and SHA-256
verifies:

- `localai-org/voice-detect.cpp` `cf9e1d5641c710bf7d6fc9642f9b4cf7d2bde9b6`
  (archive SHA-256 `deff2109c7724e973c378bae85df3880369536edf2e6f744e0c3dec3f0529beb`)
- `ggml-org/ggml` `707321c4cf6d21cb4bc831aa8b687dbf01a521ce`
  (archive SHA-256 `a5ade34cfdc9efde04a846d30dae7352dea7d53df0816acc111a4f734d25d159`)
- `nlohmann/json` `v3.12.0` (header-only JSON parser)

`cmake/apply-voicedetect-patch.cmake` applies the additive C-API lifecycle and
PCI-selection patch (`patches/voicedetect-capi-lifecycle.patch`, reused from the
prototype-1 voice-detect lab) with exact anchor checks and idempotency. It adds:

- `voicedetect_capi_shutdown()` to release the process-global ggml backend
  (including Vulkan device buffers) after all contexts are freed;
- `voicedetect_capi_active_device()` to report the backend actually initialized;
- `voicedetect_capi_device_count()` / `voicedetect_capi_device_info()` to
  enumerate devices with their PCI bus IDs (`VK_EXT_pci_bus_info`);
- PCI bus ID matching in `Backend::Backend` alongside the `"Vulkan0"` name.

`GGML_NATIVE=OFF` keeps the binary portable across AVX2+ hosts while retaining
runtime-dispatched AVX-512 kernels in `winograd.cpp` / `directconv.cpp`. OpenMP,
CUDA, and ONNX are disabled; MinGW C/C++ runtimes are linked statically so no
`libstdc++`/`libgcc`/`libwinpthread`/`libomp` DLLs are required. With Vulkan
enabled (default), the loadable modules `ggml.dll`, `ggml-base.dll`,
`ggml-cpu.dll`, and `ggml-vulkan.dll` are placed beside the executable. Only
`ggml-vulkan.dll` imports the system `vulkan-1.dll`; a CPU-only machine works
with the Vulkan module absent.

`test-voice-detect-helper.ps1` runs model-free `ctest` protocol tests and then
drives the real executable in a clean environment (no inherited `PATH` DLLs)
against the verified ECAPA-TDNN artifact and the voice-detect lab speech clips.

## Verified model artifact

No model is bundled. The exact published artifact was verified against both
Hugging Face (`mudler/voice-detect-gguf`) and ModelScope (`mudler/voice-detect-gguf`):

| Property | Value |
|---|---|
| File | `ecapa-tdnn-voxceleb.gguf` |
| Byte size | `64,369,440` |
| SHA-256 | `68046a1fdfb7843f460962db4739fbd381cc5c3ab93d1505e75e2f4c0dc19b8f` |
| Encoder family | `voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192` |
| Arch / embedding dim | `ecapa_tdnn` / 192 |
| Hugging Face revision | `a45a8e5ef6b267eb903bc5b95efa1c5257fa005b` |
| ModelScope revision | `d13d04c074ce872e5945a0e818bd855923aa7e72` |

The GGUF stores 230 tensors as F32 and the largest tensor
(`mfa.conv.conv.weight`, 9,437,184 parameters) as F16. Parity claims below are
against the prototype-1 voice-detect lab's golden vectors for this exact GGUF,
not against the original SpeechBrain PyTorch checkpoint.

## Measured verification (CPU, Intel Xeon E5-2680 v4, 4 threads)

- Model-free native protocol tests (`voice_detect_protocol_tests`): pass.
- Real ECAPA embeddings on the lab's verified 3 s LibriVox speech clips:
  - `clip_a.wav`, `clip_b_same.wav` (same speaker, reader `lcw`), and
    `clip_c_diff.wav` (different speaker, reader `bk`) are **bitwise identical**
    to the lab's `ref/ecapa-tdnn-voxceleb/clip_*.pcm.f32` golden outputs.
  - Cosine distance `clip_a` vs `clip_b_same`: `0.065451` (same speaker).
  - Cosine distance `clip_a` vs `clip_c_diff`: `0.201560` (different speaker).
  - Compute time per 3 s clip: ~365–375 ms on 4 CPU threads.
- Input bounds: NaN/Inf PCM (`non_finite_pcm`), non-16 kHz PCM
  (`unsupported_sample_rate`), and utterances over 60 s (`invalid_command` /
  `payload_too_large`) are rejected without terminating the session.
- Queue behavior: with a 30 s job occupying the worker, a queued job with a
  100 ms budget expires (`job_expired`) and a cancelled queued job returns
  `cancelled`; the session then answers `ping` and shuts down cleanly (exit 0).
- Explicit Vulkan selection on this host: this host exposes **no Vulkan ICD**
  (`list_devices` reports CPU only), so `device:"vulkan"` with a PCI ID is
  rejected cleanly (`vulkan_unavailable` / `unknown_device`) with no silent
  fallback to CPU. GPU inference has not been run on this host.

## Measured Vulkan verification (2026-12-21)

On a Windows 11 host with an AMD Ryzen 7 9800X3D, an AMD Radeon RX 7900 XTX
(`0000:03:00.0`), and an NVIDIA GeForce RTX 5060 Ti (`0000:07:00.0`):

- Both GPUs loaded the verified ECAPA model and returned `active_device` equal to
  the selected Vulkan name; no CPU fallback occurred.
- Warm embedding time per 3 s clip was about 14–16 ms on each GPU.
- Cosine similarity against the CPU golden vectors exceeded `0.9999986` on
  NVIDIA and `0.9999929` on AMD.
- Same/different-speaker cosine distances remained approximately `0.065` and
  `0.201`, respectively.
- AMD lacks `VK_EXT_pci_bus_info` on this host. The helper now resolves its PCI
  BDF through Vulkan `deviceLUID` and the documented Windows D3DKMT adapter
  address. Matching is accepted only when the Vulkan device description is
  unique; ambiguous identical names still fail closed.

## Wire protocol (`HXVE`, version 1)

12-byte little-endian envelope, distinct from Sortformer (`HXSD`) and speech VAD
(`HXVD`):

```
header (12 bytes): magic "HXVE" | version u16 (=1) | kind u16 | length u32
```

- `kind = 1` (Control): UTF-8 JSON object tagged by `"type"`. Max 256 KiB.
- `kind = 2` (Audio): binary PCM payload. Max 60 s at 16 kHz (960,000 samples =
  3,840,000 bytes).

### Lifecycle

1. Optional `{"type":"list_devices"}` -> `devices` (CPU and any Vulkan GPUs
   with persistent PCI `device_id` such as `"0000:03:00.0"`).
2. `start` (must be the first non-`list_devices` command):
   ```json
   {"type":"start","protocol":1,"model":"<path>","device":"cpu",
    "device_id":null,"threads":4,"max_pending_jobs":8,
    "expected_encoder_family":"voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
    "artifact_sha256":"68046a1fdfb7843f460962db4739fbd381cc5c3ab93d1505e75e2f4c0dc19b8f"}
   ```
   - `device`: `"cpu"` or `"vulkan"`. `"vulkan"` requires an exact PCI
     `device_id` in `DDDD:BB:DD.F` form.
   - `threads`: 1..64 (default 4). `max_pending_jobs`: 1..32 (default 8).
   - `expected_encoder_family` and `artifact_sha256` are optional assertions;
     a family mismatch fails startup with `encoder_family_mismatch`.
   - After loading the model, the helper runs a 100 ms silent probe to force
     lazy backend creation and verifies the active device matches the request.
     A requested Vulkan device that falls back to CPU fails with `device_mismatch`.
   - Replies `ready`:
     ```json
     {"type":"ready","protocol":1,"abi":1,"arch":"ecapa_tdnn",
      "encoder_name":"speechbrain/spkrec-ecapa-voxceleb",
      "encoder_family":"voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
      "dim":192,"sample_rate":16000,"selected_device":"CPU","active_device":"cpu",
      "device_id":null,"threads":4,"max_pending_jobs":8,"max_utterance_samples":960000}
     ```
3. `{"type":"ping"}` -> `{"type":"pong","protocol":1}`.
4. `{"type":"shutdown"}` -> `{"type":"shutdown"}` and exit 0. Closing stdin
   also shuts down cleanly and exits 0.

### Embedding, cancellation, and expiry

An `embed` control message is immediately followed by one `kind = 2` binary
envelope containing `sample_count` little-endian IEEE-754 float32 mono samples:

```json
{"type":"embed","utterance_id":42,"sample_count":48000,"sample_rate":16000,"timeout_ms":10000}
```

- `utterance_id`: unsigned 64-bit job identifier, echoed in the response.
  Duplicate IDs that are already queued or running are rejected with
  `duplicate_utterance`.
- `sample_count`: 1..960,000 (60 s ceiling). Samples below 400 (25 ms FBank
  window) fail inside the encoder with `embed_failed`.
- `sample_rate`: must be 16000.
- `timeout_ms`: 100..120000 (default 10000). Queued jobs that wait longer than
  this before starting are dropped with `job_expired`.

Successful response (exact IEEE-754 round-trip via shortest JSON float):

```json
{"type":"embedding","utterance_id":42,
 "encoder_family":"voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192",
 "dim":192,"compute_ms":365.43,"active_device":"cpu","vector":[...]}
```

Cancellation:

```json
{"type":"cancel","utterance_id":42}
```

- Queued jobs are removed immediately and answered with `{"type":"cancelled"}`.
- An in-flight `embed_pcm` ggml kernel cannot be safely preempted because the
  backend is a singleton without a mutex. The worker finishes the kernel,
  discards the vector, and emits a single terminal `{"type":"cancelled"}`.
  Callers that need a hard wall-clock deadline must terminate the helper
  process (which the Rust `VoiceDetectHelper` supervisor does on timeout).

### Errors and bounds

Non-fatal errors (`fatal:false`, session stays usable): `invalid_json`,
`invalid_command`, `unknown_command`, `unsupported_protocol`,
`unsupported_device`, `unsupported_sample_rate`, `expected_start`,
`already_started`, `duplicate_utterance`, `invalid_frame`, `non_finite_pcm`,
`queue_full`, `job_expired`, `unknown_utterance`, `embed_failed`.

Fatal framing errors exit 2: `bad_magic`, `unsupported_version`, `unknown_kind`,
`payload_too_large`, `truncated_header`, `truncated_payload`,
`unexpected_envelope`.

Fatal startup errors exit 1: `model_load_failed`, `vulkan_unavailable`,
`unknown_device`, `device_mismatch`, `encoder_family_mismatch`,
`unsupported_model`, `backend_probe_failed`.

All protocol error messages are static and sanitized; model paths and internal
source paths are never echoed. Exceptions are caught at the top level and
reported as a static `internal_error`.

## Rust adapter (`src/adapters/voice_detect`)

- `VoiceDetectHelper` implements `EmbeddingPort`: supervised helper process,
  bounded sync queue, independent jobs keyed by `UtteranceId`, cooperative
  cancellation, per-job wall-clock timeout (kills/reaps the helper and
  respawns on the next job), stale-result discard counter, and bounded shutdown
  on drop.
- `EcapaModelCatalog` implements `ModelCatalogPort` by delegating to the shared
  `adapters::models::ModelCatalog` (native-TLS `ureq` streaming downloader with
  `.partial` staging and atomic promotion) and `adapters::verify::verify_file`,
  adding only the pinned ECAPA-TDNN spec and per-host HF/ModelScope mirror
  selection.
- `SpeakerRegistry`: bounded (128 speakers, up to 4 embeddings per speaker),
  stores display name, exact encoder family, artifact identity, and embeddings;
  never scores cross-family embeddings; persists atomically with rollback on
  write failure; omits display names and raw vectors from `Debug` output.

## Current limitations

- In-flight embedding kernels cannot be preempted cooperatively; hard timeouts
  rely on terminating and respawning the helper process.
- The D3DKMT fallback covers PCI domain zero. Non-zero domains require native
  `VK_EXT_pci_bus_info`; unresolved or ambiguous identities are rejected rather
  than selecting a different GPU.
