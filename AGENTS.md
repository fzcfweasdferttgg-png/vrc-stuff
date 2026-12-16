# prototype-1 engineering rules

Read `docs/architecture.md` and `docs/pipeline.md` before implementation.

## Product

- Separate technology prototype, not a hex-vrc feature or VRChat plugin.
- Windows only, portable under the executable-adjacent `var/`; no AppData, registry, roaming profile, or mandatory installation.
- Rust application with a small native GUI. Prove the concept on real multi-speaker audio; no UI-only scaffold.
- Support real-time mixed input and registered WAV fixtures. Do not require VRChat.
- Sortformer timestamps and overlap metadata only; never split audio into per-speaker tracks.
- voice-detect.cpp GGUF embeddings for identity, with exact encoder-family registry matching. STT and embedding jobs are independent and may run in parallel after resource admission.
- One selected Vulkan GPU for native heavy models, with a CPU fallback only when explicitly selected. No CUDA/ONNX model/runtime or Python runtime in the product.
- No bundled models. Explicit downloads into `var/models` from the verified HF/ModelScope mappings with exact byte count and SHA-256.
- Plaintext provider secrets are intentional but must not enter logs, Git, archives, screenshots, or reports.
- Output source text, speaker assignment/confidence/overlap, and translation. No public VRChat OSC behavior is implied by this prototype.
- GUI shows real state and settings only; no business logic, direct persistence/network access, secrets ownership, or worker/model ownership.
- Current versions: application `0.0.1-dev`; native dependency revisions are pinned in `docs/pipeline.md`.
- No backward compatibility obligations during the prototype. Atomic saves, rollback on write failure, bounded queues, and cancellation are mandatory.
- Modern AVX2+ / current Windows 10/11 LTSC baseline; no legacy fallback requirement.

## Implementation

- One modular Rust crate with ports and adapters. No second runtime owner or mutable global runtime.
- Each native engine is behind a narrow port. Separate native helper processes are allowed and preferred when ggml versions or unsafe lifetimes make in-process linking unsafe.
- Sortformer sessions remain independent per input stream. Embeddings and STT use independent bounded runtime owners.
- Use typed snapshots and typed intents. GUI only renders immutable snapshots and emits intents.
- Settings and provider secrets save atomically. Unknown-field preservation is optional only during development; no migrations are needed.
- Model preparation, identity registration, and updates are explicit actions, never hidden network access.
- Treat overlap, uncertain identity, and unknown speakers honestly; never guess an identity from mixed audio.
- Merge short utterances only when the same Sortformer speaker ID and no overlap/identity conflict are present.
- Registry stores encoder family and embeddings; never allow matching embeddings from a different encoder family.
- Every operation is bounded: queue depth, utterance duration, audio history, transcript count, registry size, report size, worker lifetime, and shutdown time.
- Tests must not require a GPU, microphone, network, models, or user data. Use deterministic fakes and small fixtures. Real-model/live checks are opt-in.
- Every commit requires independent primitive-error review and separate verification of that review. No Anthropic attribution or `Co-Authored-By: Claude Code` lines.
