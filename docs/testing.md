# Testing and local AI verification

`prototype-1` provides deterministic synthetic checks for AI agents and CI, a
local MCP test adapter built on the official `rmcp` 3.13.0 SDK, and headless
GUI screenshot checks. None of these require a GPU, microphone, real model,
network connection, or user profile.

> **Synthetic marker:** every check report carries `"synthetic": true` and
> `schema_version: 1`. Synthetic checks verify application state transitions,
> join/immutability rules, persistence, redaction, and localization only. They
> never prove real multi-speaker diarization accuracy (see `docs/pipeline.md`).

## 1. CLI synthetic checks

Run all seven registered scenarios and print a versioned JSON suite report:

```bat
cargo run --locked --bin prototype-1 -- check --json
```

Run one scenario by ID:

```bat
cargo run --locked --bin prototype-1 -- check --json --scenario overlap-preserves-uncertainty
```

Registered scenario IDs:

- `overlap-preserves-uncertainty` — two simultaneous Sortformer slots remain
  overlapping and never merge into a single-speaker utterance.
- `out-of-order-join-immutable` — embedding + STT waits for an explicit
  identity decision; late duplicate STT results never overwrite joined text.
- `encoder-family-mismatch-rejected` — embeddings and registered identities
  from a different encoder family are discarded.
- `settings-rollback-and-recovery` — malformed JSON is backed up once,
  replaced with valid defaults, and updated cleanly.
- `secrets-redaction-and-persistence` — keys persist as intentional plaintext
  in `var/config/secrets.json` but never appear in `Debug` or snapshots.
- `stale-run-and-shutdown-watchdog` — `StreamId(0)` lifecycle events are
  ignored, and a missing `Stopped` confirmation transitions to `Failed` via the
  bounded shutdown watchdog.
- `gui-intents-and-i18n-parity` — GUI start/stop emits typed intents and all
  92 catalog keys exist in English, Russian, and Korean.

Exit code is `0` when every selected check passes, `1` on any failed or unknown
scenario. Report fields:

- `schema_version`: report format version (`1`).
- `synthetic`: always `true`.
- `run_id`: per-process run identifier (`check-0001`, …).
- `scenario_id`, `title`, `expected`, `actual`: scenario contract and outcome.
- `passed`, `error`: overall result and first failed assertion, if any.
- `assertions`: bounded list (`<= 32`) of `{name, passed, detail}` entries.

## 2. Local MCP adapter (named pipe + stdio)

The MCP adapter exposes read-only synthetic checks plus typed capture control.
It listens only on a per-installation Windows named pipe
(`\\.\pipe\prototype-1-mcp-<16-hex-sha256-of-install-root>`) with remote
clients rejected and a one-line token handshake. No TCP/HTTP listener is
opened. The token is generated once and stored in plaintext in
`var/config/secrets.json` under `mcp.pipe_token` (never logged or returned by
any tool).

Start the headless adapter. It uses the real composition root: `start_capture`
uses the saved settings and can start the native microphone/WAV/loopback pipeline
when the exact backend and all three verified models are ready. Missing settings,
models, devices, consent, or unavailable native helpers return a structured error
instead of a synthetic running state:

```bat
cargo run --locked --bin prototype-1 -- mcp serve
```

Bridge an MCP host's stdin/stdout to the running adapter:

```bat
cargo run --locked --bin prototype-1 -- mcp stdio
```

Example MCP host configuration:

```json
{
  "mcpServers": {
    "prototype-1": {
      "command": "U:\\path\\to\\prototype-1.exe",
      "args": ["mcp", "stdio"]
    }
  }
}
```

### Tools

| Tool | Arguments | Result (`structured_content`) |
| --- | --- | --- |
| `get_status` | `{}` | `{schema_version, pipeline_phase, active_stream, backend, audio_source_kind, utterance_count, speaker_count, notice_codes}` |
| `list_checks` | `{}` | `{schema_version, synthetic: true, scenarios: [{id, title, description, synthetic}]}` |
| `run_check` | `{scenario_id}` | `{schema_version, synthetic: true, run_id, scenario_id, passed, error}` |
| `get_check_result` | `{run_id}` | Full `SyntheticCheckReport` (`schema_version: 1`, `synthetic: true`, assertions) |
| `start_capture` | `{}` | `{schema_version, accepted, pipeline_phase, active_stream, error_code}` |
| `stop_capture` | `{}` | `{schema_version, accepted, pipeline_phase, active_stream, error_code}` |
| `enroll_speaker` | `EnrollmentRequest` | Atomic real ECAPA enrollment; `EnrollmentResult` with identity/sample/artifact identity |
| `evaluate_speakers` | `EvaluationRequest` | Real identity report with known/unknown/overlap metrics by threshold |

All tools publish JSON output schemas and read-only/destructive annotations.
Unknown scenarios or run IDs return structured tool errors (`is_error: true`
with `{code, message}`, e.g. `unknown_scenario`, `unknown_run`). Concurrent
calls are bounded (4), result storage is bounded (32 reports), transport lines
are bounded (64 KiB), and request cancellation is honored via the MCP
cancellation notification. Integration coverage lives in
`tests/mcp_integration.rs` using the official `rmcp` 3.13.0 client over a real
Windows named pipe.

## 3. Headless GUI screenshots and accessibility

`tests/gui_headless.rs` uses `egui_kittest` 0.38.1 with an offscreen headless
renderer (dev-dependency only). The harness panics on any missing glyph and
checks accessible names on interactive widgets. It renders English, Russian,
and Korean in dark and light themes, long multi-script text, open Settings,
narrow stacked layouts, button bounds, and typed Start-button clicks.

Run and regenerate PNGs into `tests/snapshots/`:

```bat
cargo test --locked --test gui_headless
```

**Known harness limitation:** on the current dual-GPU Windows host, this `wgpu`
headless harness can terminate with `STATUS_ACCESS_VIOLATION` (`0xc0000005`), even
with serial test execution. The product GUI uses the separate `glow` renderer.
This crash is not counted as a passing GUI verification and does not affect the
non-GUI native model checks below. The previously inspected EN/RU/KO screenshots
and layout assertions are retained under `tests/snapshots/`. A verbatim serial
failure capture is retained at
[`docs/evidence/gui-headless-dual-gpu-2026-12-22.txt`](evidence/gui-headless-dual-gpu-2026-12-22.txt).

## 4. Opt-in real Sortformer diarization check

With the native Sortformer helper built and the verified Nemotron-3-Diarization
Q8_0 GGUF available, the real AMI ES2004a fixture can be run end-to-end through
the Rust HXSD adapter and `AppCore` snapshot (no synthetic labels):

```bat
cargo test --locked --test sortformer_real_model -- --ignored --nocapture
```

Set `PROTOTYPE_1_NEMOTRON_GGUF` to point at an existing verified model file, or
place it at `var/models/Nemotron-3-Diarization.q8_0.gguf`. Default `cargo test`
skips these checks automatically.

## 4b. Opt-in full CPU or Vulkan pipeline on AMI ES2004a

With both native helpers built and all three verified GGUFs available, the full
Sortformer + Whisper + ECAPA-TDNN pipeline runs through `SpeakerPipelineRuntime`
and `AppCore` on explicit CPU (the default) or one exact Vulkan PCI device:

```bat
cargo test --locked --test pipeline_real_model -- --ignored --nocapture
```

To require Vulkan on one exact GPU instead of CPU (PowerShell example):

```powershell
$env:PROTOTYPE_1_PIPELINE_VULKAN_PCI = "0000:07:00.0"
cargo test --locked --test pipeline_real_model -- --ignored --nocapture
```

The selected backend applies consistently to diarization, STT, pre-enrollment,
and per-utterance embeddings. A Vulkan failure is fatal; there is no CPU retry.

The test verifies exact artifact digests, real Whisper source text across
multiple speakers, Sortformer slots and preserved overlaps, exact-family
registry matching against a pre-enrolled speaker turn (plus cross-family
rejection), and zero leftover native helper processes. Model paths default to
`var/models/` or the local lab mirrors and can be overridden with
`PROTOTYPE_1_NEMOTRON_GGUF`, `PROTOTYPE_1_WHISPER_GGUF`, and
`PROTOTYPE_1_ECAPA_GGUF`. Whisper `Q8_0` on an AVX2-only CPU runs slower than
real time, so allow several minutes.

## 4c. Opt-in bounded live microphone or WASAPI loopback pipeline

`tests/live_audio.rs` runs the complete production pipeline through physical
microphone or whole-device WASAPI loopback without a GUI. It uses a fresh
executable-adjacent temporary `var/`, verifies all three exact model artifacts,
and prints a machine-readable summary with `"synthetic": false`. The capture,
stop, and worker waits are bounded. After shutdown, only helper PIDs introduced
after the test's baseline are treated as possible leaks; unrelated processes that
were already running are not attributed to this run.

Microphone example (PowerShell, explicit AMD Vulkan selection):

```powershell
$env:PROTOTYPE_1_LIVE_SOURCE = "microphone"
$env:PROTOTYPE_1_LIVE_VULKAN_PCI = "0000:03:00.0"
cargo test --locked --test live_audio -- --ignored --nocapture
```

Loopback example (explicit NVIDIA selection and two-speaker content):

```powershell
$env:PROTOTYPE_1_LIVE_SOURCE = "loopback"
$env:PROTOTYPE_1_LIVE_VULKAN_PCI = "0000:07:00.0"
$env:PROTOTYPE_1_LIVE_MIN_SLOTS = "2"
cargo test --locked --test live_audio -- --ignored --nocapture
```

Optional controls: `PROTOTYPE_1_LIVE_DEVICE` (exact friendly name; default
endpoint otherwise), `PROTOTYPE_1_LIVE_CAPTURE_MS` (1,000–120,000),
`PROTOTYPE_1_LIVE_MIN_JOINED`, `PROTOTYPE_1_LIVE_MIN_SLOTS`, and
`PROTOTYPE_1_LIVE_LANGUAGE` (default `auto`). `PROTOTYPE_1_LIVE_MIN_ELAPSED_MS`
can require a minimum capture duration before early success. The JSON summary
records both the configured capture limit and actual elapsed time. Setting the
loopback source in this opt-in test sets explicit in-memory whole-device consent
for that run and acknowledges self-echo risk; it does not persist consent. Use
non-private audio. No provider secret or network access is required. On an older
AVX2-only CPU, Whisper Q8_0 may run slower than real time: increase the capture
limit or select Vulkan before treating a lack of joined speech as a defect.

## 4d. Speaker enrollment and identity accuracy

`SpeakerIdentityService` shares the real ECAPA helper between CLI and MCP. It
supports atomic enrollment, additional samples for an existing identity, and
versioned evaluation manifests with known, unknown, and overlap expectations.
Reports carry `"synthetic": false`, exact artifact identity, per-row outcomes, and
metrics by threshold. Cosine similarity is not presented as a calibrated
probability.

See [identity.md](identity.md) for CLI/MCP schemas and the current measured result.
The small exploratory AMI manifest is [tests/identity/ami-es2004a.json](../tests/identity/ami-es2004a.json);
its fixture and disjoint-audio rules are documented in
[tests/identity/README.md](../tests/identity/README.md). Enrollment and evaluation
audio must not overlap. Unknown speakers, wrong identities, false rejections, and
overlap preservation are measured explicitly rather than inferred from slot labels.

Current result: the workflow works on AMD and NVIDIA, but the small AMI evaluation
rejects all four known rows at threshold 0.85 and produces a wrong identity at lower
thresholds. This is a documented limitation, not a passing accuracy claim.

## 5. Bundled font

`assets/fonts/NotoSansCJKkr-Regular.otf` (SIL OFL 1.1) is pinned to
`notofonts/noto-cjk` commit `165c01b46ea533872e002e0785ff17e44f6d97d8`
(16,433,112 bytes, SHA-256
`6bcb2a0703aa137e874fc2dffa85f6c21ba9a67fa329e81b8c801663af7e992a`). See
`assets/fonts/NOTICE.md` and `assets/fonts/OFL.txt`.

## 6. Portable package and noninteractive smoke

Build the release binary, assemble the portable package into
`var/packages/prototype-1`, and smoke-test it in a fresh clean copy:

```bat
cargo build --release --locked
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-prototype1.ps1 -Force
powershell -NoProfile -ExecutionPolicy Bypass -File scripts/smoke-prototype1.ps1
```

The smoke validates the exact 72-file set and SHA-256 manifest, PE import
posture (`dumpbin`), per-directory MSVC CRT layout, noninteractive `--version`
(via the binary and `RUN-PROTOTYPE-1.bat` from a foreign working directory),
missing-exe launcher failure, all 7 synthetic checks without creating `var/`,
and native helper `--version` + `list_devices` round-trips with no leftover
processes or firewall rules. Models are never bundled.

## 7. Full verification

```bat
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

If the host-specific `gui_headless` crash described above is present, do not hide
or relabel it. Run the library and non-GUI integration targets separately and
record the GUI harness failure explicitly:

```bat
cargo test --locked --lib -- --test-threads=1
cargo test --locked --test cli_version --test foundation_flow --test mcp_integration --test stt_smoke --test sortformer_real_model --test pipeline_real_model --test live_audio -- --test-threads=1
cargo test --locked --doc
```

The live and real-model targets remain opt-in/ignored in this default invocation.
