# prototype-1 architecture

## Goal

Prove that a real-time mixed-audio pipeline can attribute translated utterances to
speakers without splitting the input into per-speaker audio tracks.

The prototype is independent of hex-vrc and does not require VRChat.

## Processing model

```text
WAV or microphone PCM (16 kHz mono)
        |
        v
Sortformer / vad.cpp helper
        |
        v
Speaker activity + overlap + timing
        |
        v
Bounded utterance assembler
        |
        +--------------------+
        |                    |
        v                    v
transcribe.cpp STT     voice-detect.cpp embeddings
        |                    |
        +---------+----------+
                  |
                  v
         Speaker + text join
                  |
                  v
       Translation provider (opt-in)
                  |
                  v
      Source / speaker / translation display
```

## Independent jobs

STT and embedding jobs run independently and may execute in parallel only after
resource admission. Results join by a monotonically increasing utterance ID, not
by wall-clock time alone. A late result never overwrites an already joined one.

The application keeps a bounded PCM history so delayed diarization labels can be
matched with earlier audio without losing speech. Audio is segmented by timestamps
only; no per-speaker audio stream is created.

## Identity rules

- Sortformer supplies up to eight arrival-ordered speaker slots and overlap
  probabilities. These are not registered identities.
- voice-detect.cpp supplies an embedding per utterance. Registry matching is
  allowed only against the exact same encoder family.
- A short or low-confidence utterance remains uncertain. It may merge with the
  next utterance only when the Sortformer speaker ID is unchanged and there is no
  overlap or conflicting evidence.
- Overlap never produces an identity guess. STT may continue on mixed audio while
  identity is marked as overlapping/uncertain.
- Registration stores embeddings, encoder family, exact artifact identity, and a
  display name. No registry data enters normal diagnostic logs.

## Runtime ownership

- Sortformer runs in its native helper with independent stream sessions.
- voice-detect.cpp runs in a separate native helper so its ggml version and native
  lifetime cannot conflict with vad.cpp or transcribe.cpp.
- STT uses transcribe.cpp with bounded owners and exact verified artifacts.
- One selected Vulkan GPU is shared only through bounded admission. CPU is an
  explicit selection, never a silent fallback after a Vulkan failure.
- Every helper has a bounded command channel, cancellation, timeout, panic/crash
  containment, and bounded shutdown. A stale helper result is discarded.

## GUI boundary

The GUI is a small display and configuration frontend. It renders immutable
snapshots and emits typed intents. It never owns native helpers, workers, model
runtimes, settings transactions, secrets, provider retries, or file/network access.

The initial display exposes:

- audio source selection and start/stop;
- current pipeline state and errors;
- speaker label / confidence / overlap / uncertainty;
- original text and translated text per utterance;
- native backend and exact Vulkan PCI device selection;
- model preparation and registry management;
- translation provider settings with masked plaintext secret editing.

## Verification

The acceptance target is a real multi-speaker audio run showing:

- at least two distinct speaker tracks over time;
- an overlap or uncertain segment preserved without identity guessing;
- matching text and speaker identity by utterance ID;
- successful embedding and STT execution on the selected backend;
- a translated result when a provider is configured;
- bounded shutdown and no leftover native processes.

A single-speaker smoke test does not prove diarization. A model loading or a text
transcript alone does not prove speaker attribution. Quantized-artifact behavior
must be recorded separately from F32 parity claims.

## Native revisions

- `mybigday/vad.cpp`: `adf856b7e68cc1fff8db5da2688e34b6fb46da7e`
- `ggml` used by vad.cpp: `ffa4e8b80930029a35991f94e7c8a93cd67730ab`
- `localai-org/voice-detect.cpp`: `cf9e1d5641c710bf7d6fc9642f9b4cf7d2bde9b6`
- `ggml` used by voice-detect.cpp: `707321c4cf6d21cb4bc831aa8b687dbf01a521ce`
- `anomalyco/transcribe.cpp`: `762cd9f9df42975a91a2690012fa12c3f34d2528`

Vendor clones are under `U:\kimi\prototype-1-vendors`, not inside the application
worktree. Product source is written only in `U:\kimi\prototype-1`.
