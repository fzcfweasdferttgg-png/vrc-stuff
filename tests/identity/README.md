# AMI speaker identity evaluation

`ami-es2004a.json` is a small **exploratory** manifest for the real ECAPA identity
service. It is not a statistically representative accuracy benchmark.

The manifest uses the AMI ES2004a fixture described by the public source notice
below. It enrolls SpeakerB and SpeakerD, evaluates disjoint spans from both,
leaves SpeakerA unknown, and requires a B/D overlap to remain unattributed.
Enrollment and evaluation spans do not overlap. No result from the enrollment
clip is reused as an evaluation row.

## Fixture

- Source: AMI Meeting Corpus, ES2004a, AMI Consortium / University of Edinburgh.
- Project: https://groups.inf.ed.ac.uk/ami/
- License: CC BY 4.0 — https://creativecommons.org/licenses/by/4.0/
- Mirror: `FluidInference/ami-corpus-mirror`, revision
  `722d8891643e1e4dc62cfd0d198fa05a1646c3cc`.
- Prepared slice: 10.5–33.6 s of `ES2004a.Mix-Headset.wav`, 16 kHz mono s16 PCM.
- Expected WAV SHA-256:
  `dad8a03ca1d51deb1ca578a87a486f784abc5ea77accd06f9b68a290d5a44a6e`.

Place the prepared WAV at `var/fixtures/es2004a-10_5-33_6.wav` relative to the
repository root before running the manifest. The manifest's relative paths resolve
to that location. The model is still downloaded explicitly and is never bundled.

The manifest intentionally contains only six evaluation rows. Use it to detect
implementation errors and inspect score behavior, not to claim a universal speaker
recognition accuracy or a calibrated confidence probability.

## Run

Prepare the ECAPA model at `var/models/ecapa-tdnn-voxceleb.gguf` beside the selected
executable, then use either CPU or one exact Vulkan device:

```powershell
.\prototype-1.exe speakers evaluate --manifest tests\identity\ami-es2004a.json --cpu
.\prototype-1.exe speakers evaluate --manifest tests\identity\ami-es2004a.json --vulkan-pci 0000:03:00.0
```

The same operation is available through MCP as `evaluate_speakers` with the
manifest path and an optional backend override.
