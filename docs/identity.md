# Speaker enrollment and identity evaluation

`prototype-1` distinguishes two different questions:

1. **Which Sortformer slot is speaking now?** This is temporal diarization.
2. **Is this a specific registered person?** This is an embedding/registry decision.

A correct slot is not proof of a correct personal identity. The identity service
exists to make that distinction measurable without requiring the GUI.

## Registry rules

- ECAPA-TDNN embeddings are accepted only for the exact encoder family recorded at
  enrollment.
- A registry holds at most 128 speakers and four embeddings per speaker.
- The default minimum cosine similarity is `0.85`, and clips shorter than 500 ms
  remain unresolved by default.
- Overlap never produces a single-person identity guess.
- Registry writes are atomic and roll back in memory on write failure.
- Persisted schema-v2 samples retain the full-WAV SHA-256 and span, not the local
  path. Saved-registry evaluation rejects overlap with enrollment audio, including
  hardlinks to the same content, and rejects incomplete provenance.
- A bounded, cancellable `fslock` writer lock serializes registry read/modify/write
  across CLI and MCP processes; concurrent enrollments must not lose identities.
- `confidence`/`best_similarity` is a cosine-similarity score, **not a calibrated
  probability** that the identity is correct.

## Enroll through CLI

Prepare the verified ECAPA model at `var/models/ecapa-tdnn-voxceleb.gguf` beside the
executable. Use a clean, known, non-overlapping WAV clip:

```powershell
.\prototype-1.exe speakers enroll --name "Alice" --audio "C:\audio\alice-1.wav" --cpu
.\prototype-1.exe speakers enroll --name "Alice" --audio "C:\audio\alice-2.wav" --vulkan-pci 0000:03:00.0
```

The result is JSON with `"synthetic": false`, the returned `identity_id`, the number
of stored samples, exact artifact SHA-256, actual backend/device, and clip duration.
Identity IDs are allocated by the registry and may start at zero; always use the
returned value rather than assuming an ID.

To add another sample to the same identity:

```powershell
.\prototype-1.exe speakers enroll --name "Alice" --audio "C:\audio\alice-3.wav" --identity-id 0 --cpu
```

The display name must match the existing identity. A failed save leaves both the
file and the in-memory registry unchanged. No model download, provider call, GUI,
or network access occurs implicitly.

## Evaluate through CLI

A versioned manifest describes enrollment and evaluation clips, known/unknown
expectations, overlap, a primary threshold, and an optional threshold sweep:

```powershell
.\prototype-1.exe speakers evaluate --manifest "C:\tests\identity.json" --cpu
.\prototype-1.exe speakers evaluate --manifest "C:\tests\identity.json" --vulkan-pci 0000:07:00.0
```

Use `use_saved_registry` to evaluate against the executable-adjacent saved registry
instead of manifest enrollment. The two registry sources are mutually exclusive.

Manifest enrollment and evaluation spans must not overlap on the same canonical
audio file. This prevents self-enrollment from being reported as independent
accuracy. Clips are bounded to 60 seconds and manifests have explicit clip/count
bounds. No per-speaker audio tracks are persisted.

The JSON report contains:

- each primary-threshold row with expected/actual identity, outcome, duration, and
  best cosine similarity;
- known-match/accuracy and false-rejection rates;
- unknown-speaker false-acceptance and correct-rejection rates;
- overlap preservation and misassignment counts;
- metrics for every requested threshold;
- exact encoder family and artifact identity.

## MCP operations

The named-pipe adapter exposes the same service through two typed tools:

- `enroll_speaker` — `EnrollmentRequest` input and `EnrollmentResult` output;
- `evaluate_speakers` — `EvaluationRequest` input and `EvaluationReport` output.

Both publish input/output schemas and annotations. They run through bounded
blocking workers; request cancellation is forwarded to the native embedding job.
No provider secret is accepted or returned. The pipeline capture bridge remains a
separate operation.

## Current measured identity quality

See the [AMI manifest and fixture contract](../tests/identity/README.md). This is a
small exploratory six-row evaluation, not a representative corpus.

With two disjoint SpeakerB enrollment clips and one short clean SpeakerD clip:

- At the primary threshold `0.85`, all four known-speaker rows were rejected:
  **0/4 correct**, **4/4 false rejections**.
- The unregistered SpeakerA row was correctly rejected.
- The B/D overlap row was preserved without a single identity.
- At lower thresholds `0.70`, `0.75`, and `0.80`, there was still no correct match,
  and one known row was assigned to the wrong identity. Lowering the threshold does
  not solve this and must not be used to hide it.
- AMD and NVIDIA produced identical outcomes; the largest absolute similarity
  difference was below `0.00076`.
- Real CLI enrollment persisted SpeakerB with two samples and SpeakerD with one;
  evaluation through that schema-v2 saved registry reproduced the same outcomes.
  A separate eight-writer test verified that no enrollment or identity ID is lost
  when registry writes run concurrently.

**Conclusion:** the current identity mechanism is operational, but identity accuracy
on this fixture is not good enough to call reliable. This is a negative or limiting
result, not a successful recognition claim. A broader corpus, cleaner and longer
enrollment material, and separate validation data are required before choosing a
production threshold or claiming dependable personal identification.

Raw reports:

- [AMD JSON](evidence/identity-ami-amd.json)
- [NVIDIA JSON](evidence/identity-ami-nvidia.json)
