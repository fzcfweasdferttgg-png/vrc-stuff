# Identity integration plan

## Current state

The mixed-audio pipeline works: Sortformer slots, STT, embeddings, identity joins,
WASAPI loopback, microphone input, and bounded shutdown have real hardware evidence.
Enrollment and evaluation exist through CLI and MCP, with atomic schema-v2 registry
writes and provenance.

Personal identity quality is currently weak on the small AMI evaluation:

- at threshold 0.85, all four known-speaker rows are rejected;
- lowering the threshold produces a wrong identity;
- unknown speakers and overlap are handled honestly;
- AMD and NVIDIA produce the same outcomes.

This is an implementation result, not a reliable recognition result. No production
identity accuracy claim is made.

## Constraints

- Windows only, native Rust/C++ runtime, CPU or exact Vulkan PCI BDF.
- No CUDA, ONNX Runtime, Python runtime, cloud service, or external identity API.
- No bundled models. Every model has explicit download metadata and verified size
  and SHA-256.
- No silent CPU fallback after Vulkan failure.
- No self-enrollment reported as independent accuracy.
- `UNKNOWN` and `Uncertain` are valid outcomes. Overlap never forces one identity.
- Finalized joined text and identity are immutable.

## Stage 1 — Validate franken_whisper on the target host

**Goal:** determine whether its existing speaker-hints/enrollment logic is useful
without changing `prototype-1`.

Validation snapshot:
[`Dicklesworthstone/franken_whisper`](https://github.com/Dicklesworthstone/franken_whisper)
at commit `11f12758ca54c2ee585abf8f3ca6a034cc1c281c`. The speaker-hints contract
is in `docs/acoustic_diarization_contract.md`. This is a separate upstream from
`audio.cpp`; no C++ integration with franken_whisper is assumed.

Actions:

1. Check out that exact commit and build franken_whisper on Windows.
2. Run the same AMI fixture with saved speaker hints.
3. Record actual behavior, setup problems, and any unsupported assumptions.
4. Compare its results with the current ECAPA registry flow.

Acceptance:

- A reproducible local run exists.
- Speaker-hints behavior is documented with exact input/output examples.
- Any gaps between the documented contract and observed behavior are recorded.

Stop condition: franken cannot build or cannot ingest the required local examples
without introducing a prohibited runtime.

## Stage 2 — Add a thin ReDimNet2+ helper

**Goal:** evaluate another encoder without implementing the neural network.

Use the existing ReDimNet2+ implementation in
[`0xShug0/audio.cpp`](https://github.com/0xShug0/audio.cpp) at commit
`1f37691e9851d980e8e4abe4bced94b4d0232cfc` as the base for a separate helper.
Start model validation from
[`lab260/redimnet2-plus`](https://huggingface.co/lab260/redimnet2-plus) at revision
`8c27e7129ed1f532062e82f507c172ef70a4cfe5`; record the exact source files and the
resulting GGUF identity before integration. Do not change the current
voice-detect.cpp backend by renaming the model.

Required helper contract:

- exact GGUF artifact identity and verified bytes/SHA-256;
- normalized embedding output and exact encoder-family tag;
- explicit CPU or exact Vulkan PCI BDF selection;
- no silent fallback to another backend;
- bounded PCM input, errors, timeout, cancellation, and clean shutdown.

Acceptance:

- The helper loads the verified artifact on CPU and the selected Vulkan GPU.
- Output dimensions and basic numerical behavior are checked against a reference.
- No helper processes remain after shutdown.

Stop condition: artifact conversion or reference validation is not reproducible.

## Stage 3 — Reuse franken's profile and temporal rules

**Goal:** avoid writing a second, weaker identity policy from scratch.

Reusable pieces:

- `speaker-hints-v1` semantics for hard and soft enrollment;
- quality gates for enrollment material;
- `UNKNOWN` as a valid outcome and no self-confirming soft hints;
- no extrapolation of hard hints into silence;
- temporal reliability and provenance checks.

Custom integration code remains limited to:

- the ReDimNet2+ helper adapter;
- registry/profile lifecycle and provenance;
- mapping existing `UtteranceId` state into the hints/profile rules;
- bounded error and cancellation handling.

Do not rewrite Sortformer, STT, WASAPI, PCM history, or the existing pipeline.

Acceptance:

- deterministic tests cover unknown, repeated, overlapping, stale, and finalizing
  identity events;
- a later reply can revise only unfinished identity state;
- finalized results cannot be rewritten;
- a hard hint never creates an empty or unsupported trusted profile.

## Stage 4 — Compare models on the same disjoint manifest

Run the existing AMI evaluation unchanged, plus clean reference fixtures:

- current ECAPA-TDNN;
- ReDimNet2+;
- optionally ERes2Net or CAM++ if useful.

Measure:

- correct matches and wrong identities;
- false rejections and false acceptances;
- unknown/uncertain outcomes;
- overlap preservation;
- identity changes over time;
- duration and backend differences.

Do not lower thresholds to make a result look better. A model is preferred only if
it improves measured outcomes on the target domain.

Acceptance:

- JSON reports use `"synthetic": false` and exact artifact identity.
- AMD and NVIDIA outcomes are compared, including numerical differences.
- The report states what remains unproven and what is only exploratory.

Stop condition: if no model is good enough on the target data, document the
limitation and restrict usage conditions rather than claiming success.

## Stage 5 — Integrate and publish only verified behavior

Wire the selected helper and profile policy into the bounded live pipeline, then:

- run real microphone and WASAPI loopback checks;
- verify enrollment and saved-registry evaluation through CLI and MCP;
- confirm no helper processes or registry write races remain;
- run the full non-GUI test suite and package smoke;
- update public documentation with measured limits and exact build identity.

Acceptance:

- full non-GUI checks and package smoke pass;
- real schema-v2 enrollment and saved-registry evaluation pass;
- reports distinguish anonymous slot tracking from personal identification;
- documentation states what is validated and what is not.

## Explicit non-goals

- No neural network implementation from scratch.
- No universal speaker-identification claim.
- No cloud diarization or hidden external provider.
- No arbitrary global threshold described as calibrated probability.
- No per-speaker audio tracks persisted by the application.
- No support for forced identity on overlap or weak enrollment.
