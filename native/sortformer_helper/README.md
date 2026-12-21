# prototype-1-sortformer-helper

Standalone C++17 native helper for NVIDIA Nemotron-3-Diarization (Streaming
Sortformer) on [vad.cpp](https://github.com/mybigday/vad.cpp). Adapted from
`native/vad_helper`, it loads a per-speaker diarization GGUF on CPU (or an
explicitly selected Vulkan device) and serves independent chunked `vad_stream`
sessions over a binary stdin/stdout protocol.

The helper deliberately stays below product policy: it computes per-speaker
probabilities, exact frame timestamps, speaker segments, and overlap intervals.
It never splits audio into per-speaker tracks, assigns registered identities,
routes channels, or performs network access. The Rust parent owns launch,
supervision, utterance assembly, and identity joins.

## Build and test (Windows)

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File native\sortformer_helper\scripts\build-sortformer-helper.ps1 -Clean
powershell -NoProfile -ExecutionPolicy Bypass -File native\sortformer_helper\scripts\test-sortformer-helper.ps1
```

`build-sortformer-helper.ps1` uses CMake + Ninja and `llvm-mingw` (from
`-LlvmMingwBin`, `var\tools\llvm-mingw`, or a read-only fallback under the
workspace's `hex-vrc\var\tools`). CMake `FetchContent` downloads and SHA-256
verifies:

- `mybigday/vad.cpp` `adf856b7e68cc1fff8db5da2688e34b6fb46da7e`
- `ggml-org/ggml` `ffa4e8b80930029a35991f94e7c8a93cd67730ab` (pinned submodule)
- `nlohmann/json` `v3.12.0` (header-only JSON parser)

Upstream `vad-cpu.cpp` omits `<cmath>` for `std::sqrt`; CMake applies the
verified one-line fix (`patches/vad-cpp-cmath.patch`) after checking the anchor.
Build flags force `GGML_OPENMP=OFF`, CUDA OFF, and static MinGW runtimes (no
`libstdc++`/`libgcc`/`libwinpthread` DLLs).

With `-SkipVulkan` omitted (default), CMake compiles the pinned ggml shaders
with `glslc` and builds the loadable backend set beside the executable:
`ggml.dll`, `ggml-base.dll`, `ggml-cpu.dll`, and `ggml-vulkan.dll`. Only
`ggml-vulkan.dll` imports the system `vulkan-1.dll` loader. Removing
`ggml-vulkan.dll` leaves CPU inference fully functional (verified by the test
suite). No CUDA, ONNX runtime, or Python runtime is used by the helper.

`test-sortformer-helper.ps1` runs model-free `ctest` unit tests and drives the
real executable in a clean environment (no inherited `PATH` DLLs) against the
verified Nemotron-3-Diarization Q8_0 GGUF and an 18 s two-speaker fixture built
from real JFK speech + a Windows SAPI voice with sequential turns, a 4 s mixed
window, and a returning first speaker.

## Verified model facts

Tested artifact (read directly from hex-vrc research artifacts, unmodified):

- File: `Nemotron-3-Diarization.q8_0.gguf`
- Size: `107,012,128` bytes
- SHA-256: `08456d9e22cd9a323c0364d98375f3746d6e68507ebb705cd46438c534c7a3a1`
- License: OpenMDW-1.1

GGUF metadata: `general.architecture = sortformer`, `sortformer.version = v3`,
31-layer RoPE transformer encoder (`d_model = 512`, `n_heads = 8`,
`d_ff = 2048`), feature stacking factor 8 over 128 log-mel bins
(`n_fft = 512`, Hann window 400 samples = 25 ms, stride 160 samples = 10 ms,
preemphasis 0.97), head hidden size 192, `num_speakers = 8`, speaker cache
length 264 encoder frames.

Model properties reported by vad.cpp:

| Property | Value |
|---|---|
| Output kind | `VAD_OUTPUT_SPEAKERS` (`"speakers"`) |
| Channels per frame | 8 arrival-ordered speaker probabilities |
| Sample rate / frame hop | 16,000 Hz / 160 samples (10 ms) |
| Warmup samples | 0 |
| Max model lookahead | 51,200 samples (40 encoder frames = 3.2 s) |
| Default stream preset | slice 11,520 (720 ms) + lookahead 5,120 (320 ms) = 16,640 samples (1.04 s input buffer latency) |
| Other model-card presets | 6 + 2 frames = 10,240 samples (0.64 s); 3 + 1 frames = 5,120 samples (0.32 s) |

Speaker slots are ordered by first appearance in each stream; the Arrival-Order
Speaker Cache (AOSC) preserves a returning speaker's slot across chunks.

### Measured behavior on the 18 s two-speaker fixture (Q8_0, CPU)

Fixture ground truth: Speaker A (real male JFK speech) at 1.0–5.0 s, Speaker B
(Microsoft Zira TTS, resampled 22.05 -> 16 kHz) at 5.5–9.0 s, mixed A+B at
9.5–13.5 s, Speaker A returning at 14.0–17.5 s.

- Frame count after flush: exactly `floor(288000 / 160) = 1800` frames x 8
  channels. Frame `i` covers `[i*160, (i+1)*160)`.
- Arbitrary-chunk pushes (137/999/320/1501/64/2048/333 samples) vs exact 160 ms
  pushes: **max |diff| = 0** across all 14,400 probabilities.
- Interleaved independent stream IDs vs isolated runs: **max |diff| = 0**.
- Detected segments (`threshold=0.5`, `min_silence_ms=350`, `speech_pad_ms=0`):
  - Speaker 0: `1.30–3.32 s (p=0.95)`, `4.28–4.99 s (p=0.88)`, overlap-region
    turns, and `14.31–16.23 s (p=0.98)` + `17.29–17.50 s (p=0.65)` on return
    (channel 0 retained through the AOSC).
  - Speaker 1: `5.60–9.00 s (p=0.98)`, `9.59–12.95 s (p=0.99)`.
  - Explicit overlaps: `9.80–11.68 s speakers=[0,1]` and
    `12.78–12.95 s speakers=[0,1]` (2,050 ms of simultaneous speech; the 1.1 s
    gap in between is a natural sentence pause in the male speech).
- Quantized vs F32 (`nemotron-3-diarization-f32.gguf` converted from the same
  checkpoint): max |diff| = `0.08942`, mean |diff| = `0.001388`, `11 / 14400`
  channel-frame values flipped at 0.5. Q8_0 probabilities are reported as
  measured quantized behavior, not F32 parity.
- Compute-only streaming time (Python pipe driver, default 9+4 preset, no
  per-frame client formatting overhead):
  - 4 threads: 8.80 s for 18 s of audio (0.489x real-time)
  - 8 threads: 5.29 s for 18 s of audio (0.294x real-time)
  - 14 threads (single-socket core count on this dual-socket host): 3.95 s
    (0.220x real-time)
  - F32, 8 threads: 5.08 s (0.282x real-time)
- PowerShell test client wall time for the same 18 s run is ~44 s at 4 threads;
  that overhead is the PowerShell 5.1 per-envelope assertion/float-list loop,
  not the native helper.

### Latency and state notes

- Sortformer is not a causal per-hop model: with the default 9+4 preset, the
  first 72 frames are emitted only after `(9 + 4) * 1280 + 200 - 256 = 16,784`
  samples (~1.049 s) are pushed. Frame `i` ends at `(i + 1) * 160` samples;
  `first_frame_end_sample` in each response makes this explicit on the wire.
- `buffered_samples` (`vad_stream_n_buffered`) reports pushed samples not yet
  reflected in emitted frames (bounded by chunk + lookahead + one 80 ms frame).
- `flush_stream` emits the remaining tail with zero lookahead and marks the
  stream flushed; subsequent pushes are rejected with `stream_flushed` until
  `reset_stream`, preventing silent frame-index gaps after the final partial
  80 ms encoder frame.
- Natural speech pauses split turns under short `min_silence_ms`; the parent
  utterance assembler should choose pause tolerance and merge only within the
  same speaker slot with no overlap.

## Measured Vulkan verification (2026-12-21)

On a Windows 11 host with an AMD Radeon RX 7900 XTX (`0000:03:00.0`) and an
NVIDIA GeForce RTX 5060 Ti (`0000:07:00.0`), the helper ran the real AMI
ES2004a fixture on both GPUs:

- Exactly 2,310 frames / 18,480 probabilities were compared per backend, with
  three arrival-ordered slots and the same 19.36–19.77 s overlap.
- Mean absolute CPU/GPU probability difference was `0.000583` on NVIDIA and
  `0.000828` on AMD. Quantized backend differences are recorded, not hidden as
  bit-exact parity claims.
- AMD lacks `VK_EXT_pci_bus_info` on this host. The helper resolves its PCI BDF
  through Vulkan `deviceLUID` and the documented Windows D3DKMT adapter address.
  Ambiguous identical device descriptions fail closed instead of using a GPU
  ordinal as persistent identity.

## Wire protocol (`HXSD`, version 1)

The 12-byte little-endian envelope matches the style of the other native
helpers, with magic `"HXSD"` so causal speech VAD (`"HXVD"`) clients cannot
share a pipe by accident:

```
header (12 bytes): magic "HXSD" | version u16 (=1) | kind u16 | length u32
```

- `kind = 1` (Control): UTF-8 JSON object tagged by `"type"`. Max 64 KiB.
- `kind = 2` (Audio): binary push request or diarization response.

### Lifecycle

1. Optional `{"type":"list_devices"}` -> `devices` (CPU and any Vulkan devices
   with persistent PCI `device_id` from `VK_EXT_pci_bus_info`).
2. `start`:
   ```json
   {"type":"start","protocol":1,"model":"<path>","device":"cpu","threads":4,
    "slice_samples":0,"lookahead_samples":-1,"segment_history_seconds":600}
   ```
   - `device`: `"cpu"` or `"vulkan"` (plus optional `"device_id":"0000:01:00.0"`).
     Missing Vulkan devices fail with `vulkan_unavailable` / `unknown_device`;
     there is never a silent fallback to CPU.
   - `threads`: 1..64 (default 4).
   - `slice_samples`: 0 (default 9 encoder frames) or 1280..435200, rounded up
     to 1280-sample (80 ms) encoder frames.
   - `lookahead_samples`: -1 (recommended preset for the slice) or 0..51200,
     rounded up to 1280-sample encoder frames.
   - `segment_history_seconds`: 1..3600 rolling per-stream history retained for
     `get_segments` (default 600 s = 60,000 frames = 1.92 MB per stream).
   - Rejects `VAD_OUTPUT_SPEECH` (Silero, FireRed Stream-VAD, non-causal
     FireRed) and `VAD_OUTPUT_TURN_END` (smart-turn) with `unsupported_output`,
     and non-16 kHz / non-10 ms models with `unsupported_sample_rate`.
   - Replies `ready`:
     ```json
     {"type":"ready","protocol":1,"arch":"sortformer","device":"cpu",
      "device_description":"CPU (vad.cpp kernels)","device_id":null,
      "sample_rate":16000,"hop_samples":160,"frame_samples":160,"warmup_samples":0,
      "output_kind":"speakers","output_count":8,"max_speakers":8,
      "max_lookahead_samples":51200,"slice_samples":11520,
      "lookahead_samples":5120,"input_buffer_latency_samples":16640}
     ```
3. Stream management (`stream_id` in 1..65535, up to 16 concurrent streams):
   - `create_stream` -> `stream_created`
   - `reset_stream` -> `stream_reset` (resets frame numbering, history, and
     flushed flag)
   - `close_stream` -> `stream_closed`
   - `flush_stream` -> binary audio response with remaining tail frames
   - `get_segments` -> `segments` JSON (below)
4. `{"type":"shutdown"}` -> `{"type":"shutdown"}` and exit 0, or close stdin
   cleanly for exit 0.

### Audio push and response

Push request (`kind = 2`):

```
stream_id u32 | sample_count u32 | sample_count * float32_le mono samples
```

`sample_count` is 1..65536; all samples must be finite. Arbitrary chunk sizes
are accepted and buffered internally until a streaming step completes.

Diarization response (`kind = 2`):

```
stream_id u32 | first_frame u64 | frame_count u32 | output_count u32 (=8) |
first_frame_end_sample u64 | buffered_samples u32 |
frame_count * output_count * float32_le probabilities (frame-major)
```

Header is 32 bytes. Frame `first_frame + i` covers
`[(first_frame + i)*160, (first_frame + i + 1)*160)`. When fewer than one
streaming step is ready, `frame_count` is 0 (32-byte header only).

### Explicit segments and overlap output

```json
{"type":"get_segments","stream_id":1,"threshold":0.5,"neg_threshold":-1.0,
 "min_speech_ms":100,"min_silence_ms":80,"speech_pad_ms":0,
 "max_segments":256,"clear":false}
```

Uses vad.cpp's `vad_segments_from_probs` per channel over the retained rolling
history, then sweeps channel intervals to compute exact overlap regions. The
response is bounded (`max_segments` 1..256, up to 256 overlap intervals) so it
always fits in a single control envelope:

```json
{"type":"segments","stream_id":1,"history_start_frame":0,"history_end_frame":1800,
 "history_end_sample":288000,"truncated":false,"segments_truncated":false,
 "overlaps_truncated":false,"flushed":true,
 "segments":[{"speaker":0,"speaker_mask":1,"start_sample":20800,"end_sample":53120,
              "start_ms":1300,"end_ms":3320,"mean_probability":0.954,
              "peak_probability":0.999,"overlap":false,"overlap_samples":0,"final":true}],
 "overlaps":[{"start_sample":156800,"end_sample":186880,"start_ms":9800,
              "end_ms":11680,"speakers":[0,1],"speaker_mask":3,"speaker_count":2}]}
```

- `speaker` / `speakers` index arrival-ordered slots 0..7 directly
  (`SpeakerSlot::new(0..=7)`); `speaker_mask` is bit `1 << slot`.
- `final` is `false` on a trailing segment still growing mid-stream.
- `overlap` / `overlap_samples` mark how much of a segment intersects another
  speaker's segment; scalar `overlap_probability` policy is left to the Rust
  domain layer (raw per-frame probabilities remain the source of truth).
- `clear: true` returns the current segments and then drops the retained
  history (advancing `history_start_frame` to `history_end_frame`) while
  keeping the stream running.
- Vulkan `device_id` from ggml's `VK_EXT_pci_bus_info` is formatted as
  `"%04x:%02x:%02x.%x"` (e.g. `"0000:03:00.0"`), matching `VulkanPciDevice`
  without normalization; CPU devices report `device_id: null`.

### Errors and bounds

Non-fatal errors (`fatal:false`, session stays usable): `invalid_json`,
`invalid_command`, `unknown_command`, `unsupported_protocol`,
`unsupported_device`, `invalid_stream_id`, `stream_exists`, `unknown_stream`,
`too_many_streams`, `invalid_frame`, `non_finite_pcm`, `stream_flushed`,
`already_started`, `too_many_segments`.

Fatal framing errors exit 2: `bad_magic`, `unsupported_version`, `unknown_kind`,
`payload_too_large`, `truncated_header`, `truncated_payload`,
`unexpected_envelope`, `expected_start`.

Fatal model errors exit 1: `model_load_failed`, `unsupported_output`,
`unsupported_sample_rate`, `invalid_stream_config`, `vulkan_unavailable`,
`unknown_device`, `device_mismatch`.

All protocol error messages are static and sanitized; model paths and internal
source paths are never echoed. Exceptions are caught at the top level and
reported as a static `internal_error`.

## Current limitations

- The D3DKMT fallback covers PCI domain zero. Non-zero domains require native
  `VK_EXT_pci_bus_info`; unresolved or ambiguous identities are rejected rather
  than selecting a different GPU.
- The model retains a bounded rolling segment history per stream. Applications
  must still choose pause/merge policy and preserve uncertain overlap honestly.
