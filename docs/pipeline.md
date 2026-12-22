# prototype-1 pipeline contract

## Purpose

This document defines the real-time data flow for `prototype-1`. It is public
project documentation and describes both required behavior and the current
implementation. Host-specific evidence is recorded separately below; it is not a
claim of universal hardware support or recognition accuracy.

## Ordered stages

1. **Input normalization** — WAV or microphone audio becomes bounded 16 kHz mono
   f32 frames. Every frame carries a stream ID, epoch, and monotonic sample index.
2. **Sortformer** — Nemotron-3-Diarization emits up to eight arrival-ordered
   speaker activity vectors with overlap and timing metadata. No per-speaker audio
   track is produced.
3. **Utterance assembly** — a bounded assembler converts activity into candidate
   utterances with start/end samples, slot, overlap, and uncertainty. Segmentation
   tolerates short pauses but closes on the configured silence boundary or a
   confirmed speaker transition.
4. **Independent recognition** — transcribe.cpp STT and voice-detect.cpp embeddings
   run as independent bounded jobs after resource admission. Results join by
   `UtteranceId`, never by approximate timestamps alone.
5. **Translation** — optional OpenAI-compatible Chat Completions or
   Anthropic-compatible Messages providers translate the joined source text.
   Provider secrets are intentional plaintext outside logs/snapshots.
6. **Presentation** — the GUI displays original text, translation, speaker label,
   confidence, overlap, and errors from the same immutable snapshot.

## Real-time guarantees

- A bounded PCM history aligns delayed diarization labels with earlier audio. No
  future audio is needed for completed segments.
- Every job has cancellation, timeout, queue bounds, and a bounded shutdown.
- A helper crash does not terminate the GUI. Stale epochs and late completions are
  discarded rather than joining a different utterance.
- STT and embedding jobs may run in parallel only after resource admission on the
  selected Vulkan device. A different backend/device key gets a separate runtime
  only when admitted.
- GPU pressure never causes unbounded audio growth. Backpressure is reported as a
  discontinuity or an explicit dropped/uncertain result.

## Speaker rules

- Sortformer slot numbers are arrival-ordered labels, not names.
- A registry match is valid only within the exact encoder family recorded at
  enrollment. Quantization changes do not change the family.
- Overlap never produces a single-person identity guess. STT may still process
  the mixed segment, with identity shown as overlapping/uncertain.
- Short utterances can be merged only when stream and Sortformer slot match, no
  overlap or encoder-family conflict exists, and no already-joined identity is
  contradicted.
- Joined identities/text/translations are immutable. Late duplicates cannot
  replace them.

## GUI boundary

The GUI renders immutable snapshots and emits typed intents only. It does not own
workers, native helpers, files, network calls, providers, secrets, or model
lifetimes. GUI-local text drafts and masked secret buffers are the only transient
secrets and are wiped on submission, slot change, close, and drop.

## Composed runtime (`SpeakerPipelineRuntime`)

The composition root (`src/pipeline/`) wires the verified adapters without
replacing them:

- **Model preparation** — `ModelCatalog::with_default_models` exposes the three
  pinned GGUF mappings (Nemotron-3-Diarization `Q8_0`, Whisper large-v3-turbo
  `Q8_0`, and ECAPA-TDNN). `AppIntent::SelectDefaultModels` and
  `AppIntent::PrepareModel { role, host }` configure and explicitly download
  each artifact into `var/models`; inference never downloads implicitly.
- **Bounded PCM history** — `PcmHistory` retains `audio.history_ms` of shared
  16 kHz mono audio so delayed Sortformer partitions slice exact mixed-audio
  spans. Evicted or empty spans fail explicitly rather than reading the wrong
  audio.
- **Utterance assembly** — Sortformer's constant-active-slot partitions receive
  monotonic `UtteranceId`s. A partition seals when `is_final` arrives, when the
  next partition starts, or at `limits.max_utterance_ms`. Short single-slot
  utterances (< 1 s) wait up to 400 ms of audio time for a same-slot,
  non-overlapping continuation before dispatch, so merged audio is joined once
  under a single `UtteranceId`.
- **Admission and parallel jobs** — `ResourceAdmission` validates one exact
  Vulkan PCI device or explicit CPU and bounds concurrent utterance pairs and
  model bytes. The STT owner queue is sized to the admission cap so admitted
  work never hits spurious queue-full errors. STT and embedding start together
  on separate workers; overlapping segments run STT on the mixed audio without
  guessing a speaker. Any Vulkan/backend failure terminates the run without a
  CPU retry.
- **Identity and lifecycle** — embeddings are matched only within the exact
  `encoder_family` of the configured artifact, below-threshold or short clips
  stay `Uncertain`, and joined text/identity/translation are immutable. Every
  event carries the run's exact `StreamId`; `stop()` cancels jobs, shuts down
  the per-run voice-detect helper, and bounds coordinator shutdown by
  `native.shutdown_timeout_ms`.

## Verification levels

1. **Deterministic tests** — no GPU, microphone, model, network, or user data.
2. **Native smoke** — real model loading, exact artifact identity, C API/protocol,
   independent streams, and clean shutdown.
3. **Real multi-speaker proof** — at least two distinct speaker tracks, an overlap
   or uncertain segment, correct utterance join, and no leftover native processes.
4. **Vulkan validation on the target host** — actual selected PCI device, STT and
   embedding execution, memory/resource admission, and result consistency.

Measured on 2026-12-21 on Windows 11 with an AMD Radeon RX 7900 XTX
(`0000:03:00.0`) and an NVIDIA GeForce RTX 5060 Ti (`0000:07:00.0`):

- The complete composed AMI run produced 11/11 joined utterances in 13.5 s on
  AMD and 17.4 s on NVIDIA for 23.1 s of mixed real speech. These are measured
  runs, including model initialization, not a latency guarantee for other hosts.
- Both backends preserved the three Sortformer slots and the 19.36–19.77 s
  overlap, matched the pre-enrolled SpeakerB twice with confidence above 0.80,
  rejected the cross-family decoy, and left no native helper processes.
  This was an execution/join check, not an independent identity-accuracy result:
  one of the matched spans was also the enrollment span. The separate disjoint
  evaluation and its current negative accuracy result are documented in
  [identity.md](identity.md).
- AMD devices without `VK_EXT_pci_bus_info` are resolved through their unique
  Vulkan description and Windows LUID/D3DKMT address. Ambiguous identities fail
  closed; no ordinal-based or CPU fallback is used.

Bounded physical-audio verification used no GUI:

- A webcam microphone on AMD captured real speech and completed a joined STT
  utterance. The initial short capture smoke reported zero dropped chunks,
  stream errors, or discontinuities.
- NVIDIA WASAPI loopback joined two Russian utterances across two speaker slots.
- A sustained AMD WASAPI loopback run captured 60.238 s of live multi-speaker
  audio: 18/18 utterances joined, three speaker slots appeared, and four overlap
  intervals were preserved without identity guessing. Shutdown left no native
  helper processes.
- The live loopback exposed and fixed an assembler edge case where partitions
  with equal start times could collapse to a zero-length utterance or leave a
  stale candidate blocking later dispatch. Deterministic regressions now prove
  that a later reply revises the same utterance ID in place, a later partition
  releases it normally, and late revisions after dispatch do not duplicate PCM.
- Repeated full-suite runs exposed a drain/reap race where a worker's result could
  be queued just as its job left `in_flight`, causing a clean stop with an unjoined
  utterance. Both the idle wait and shutdown epilogue now perform a terminal drain;
  batch processing inspects every message before returning the first error. A gated
  regression proves that results from already-reaped workers are still delivered.

No claim of real multi-speaker accuracy is made from one-speaker fixtures or from
loading a model successfully.
