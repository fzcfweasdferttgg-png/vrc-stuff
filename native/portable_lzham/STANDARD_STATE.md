# Standard-v1 production-root adapter

PPLPAK02 bytes/readers are unchanged. `standard-v1` adapts the native state contract to portable roots where payload paths live directly under `src/`, `runtime/`, `native/`, `docs/prompts/`, and other manifest paths instead of the legacy fixture `payload/` subtree.

The development build mutates isolated fixtures only with `--fixture`. A valid installed `tools/portable_runtime.exe` uses the explicit `--production` mode. The launcher does not need `PURIPULY_PORTABLE_FIXTURE` for production operation and never passes `--fixture` to the production tool. This repository checkout has no production `tools/portable_runtime.exe`; these commands therefore do not enable adoption or mutation of `U:/kimi/target` itself.

## Three public states

- **Development**: the complete editable root payload and packed generation coexist. The application launches from root files.
- **Ready / Compact**: nonprotected root payload is retired and packs are retained. A generation-keyed prepared cache is optional internal state. Ready without that cache is not launchable; Ready with a healthy cache launches from the cache. There is no public Hybrid mode or Hybrid transition target.
- **Unpacked**: the complete ordinary root payload is authoritative, active pack volumes have been deleted, and the state is terminal.

A raw `var/state/mode` value of `hybrid` is accepted only for existing installations and installations prepared through the internal Hybrid target described below. Status maps it to public `ready`, reports `legacy_selected_mode:"hybrid"`, and preserves prepared-cache health. A raw Hybrid copy has no outgoing transition: its only mutations are Ready/Hybrid self-preparation and cache repair. The raw marker is retained so this restriction cannot disappear accidentally.

Internal health/operation results such as `incomplete` and `mixed-generation` are diagnostic observed states, not additional public modes. A legacy ordinary tree without packs remains the existing Ordinary fallback.

## Native CLI

```text
portable_archive.exe status-standard <root> --json
portable_archive.exe verify-standard <root> --json
portable_archive.exe recover-standard <root> <--fixture|--production> [--yes] --json
portable_archive.exe ensure-backend-standard <root> <asr-cpu|asr-vulkan|asr-cuda> <--fixture|--production> --json

# Development fixture tool only
portable_archive.exe transition-standard <fixture-root> ready --fixture --yes
portable_archive.exe transition-standard <fixture-root> hybrid --fixture [--yes]
portable_archive.exe transition-standard <fixture-root> development --fixture
portable_archive.exe transition-standard <fixture-root> unpacked --fixture --yes

# Installed production tool only
tools/portable_runtime.exe transition-standard <root> ready --production [--yes]
tools/portable_runtime.exe transition-standard <root> hybrid --production [--yes]
tools/portable_runtime.exe transition-standard <root> development --production
tools/portable_runtime.exe transition-standard <root> unpacked --production --yes
```

The `hybrid` argument is an internal preparation/repair target, not a public mode. Development→Hybrid and Ready→Hybrid prepare the cache and select raw terminal Hybrid; Hybrid→Hybrid repairs it. Ready→Ready is the equivalent preparation that retains ordinary nonterminal Ready. All raw Hybrid statuses continue to map to public Ready/Compact.

Every mutation requires exactly one of `--fixture` or `--production`. Production mode verifies that the running executable canonicalizes to the selected root's `tools/portable_runtime.exe`, that the manifest owns the required production bootstrap/tool paths, and that a valid standard-v1 mode is selected. A development build cannot opt into production merely by passing `--production`.

JSON remains `pplstate-status-v1` with additive `layout:"standard-v1"`. Status commands are read-only and do not require either mutation mode. Exit codes are 0 for healthy/completed, 1 for usage errors, and 2 for unhealthy/rejected/failed operations.

### Launcher/native fast-path fields

Standard-v1 JSON adds:

- `state_explicit`: whether a valid explicit `var/state/mode` file exists; absence is not silently treated as an explicit Development choice.
- `first_run`: true for Ready when a structurally complete, current-generation prepared cache is unavailable. It tells the launcher to offer preparation instead of attempting a cached launch.
- `prepared_cache`: whether the current generation cache has the expected completion identity and required structure. Deep `verify-standard` additionally hashes every cached file.
- `legacy_selected_mode`: `"hybrid"` for a legacy raw marker, otherwise null.
- `cache_mode`: `none`, `full`, or `lazy`. Existing full-generation caches remain supported; newly prepared Ready caches use the lazy base set described below.
- `lazy_cache_health.base` and `backends`: base health plus per-feature `asr-cpu`, `asr-vulkan`, and `asr-cuda` state (`absent`, `structurally-ok`, `verified`, or `invalid`), `present`, `verified`, and generation identity. Backend absence never blocks base launch. Native does not inspect saved provider settings and does not compute a `required` backend.
- `available_actions`: public transition targets. Ready includes `ready` for prepare/repair; legacy Hybrid includes only `ready`; Unpacked has none.

These fields are cheap fast-path hints, not proof that bytes are clean. `status-standard` checks identities, paths, sizes, structure, journals, and cache completion without hashing payload, pack, or cache content. In particular, fast Development status reports `dirty:null` when structure matches. `verify-standard` performs the deep hash/codec checks, and every transition performs deep verification regardless of these flags. Normal launch therefore does not start a full hash pass or background archive work.

The launcher may keep a separate `var/state/launcher.json` UX accelerator with schema `pplstate-launcher-state-v1`. It is launcher-owned: native status, verification, transitions, finalization, packing, and cleanup never read, write, validate, or delete it, and it never supplies integrity or transition authority. New launcher state hints use the public states (`development`, `ready`, or `unpacked`, plus the `ordinary` fallback); a legacy hint may be mapped to Ready by the launcher, and the internal Hybrid preparation target never becomes a public state hint. After a native transition the launcher refreshes its first-run hint from native `first_run`, rather than assuming every successful Ready target is unprepared.

## Agreed transition graph

| Raw selected state | Allowed target | Confirmation and result |
| --- | --- | --- |
| Development | Ready | `--yes`; deeply verify clean payload and packs, then retire nonprotected root payload while retaining packs and protected bootstrap/tools/docs. |
| Development | Hybrid (internal) | `--yes`; build and verify the prepared cache, retire nonprotected root payload, retain packs, and select raw terminal Hybrid mapped publicly to Ready/Compact. |
| Development | Unpacked | `--yes`; deeply verify the already complete ordinary payload, delete active pack volumes, write finalization identity, and select terminal Unpacked. |
| Ready | Ready | No destructive confirmation; prepare, reuse, or repair the internal generation cache while retaining nonterminal Ready. |
| Ready | Hybrid (internal) | No destructive confirmation; prepare, reuse, or repair the generation cache and select raw terminal Hybrid mapped publicly to Ready/Compact. |
| Ready | Development | No destructive confirmation; restore every manifest-owned payload/development file from verified packs while retaining packs. Existing protected files must match. Git metadata is not created. |
| Ready | Unpacked | `--yes`; restore and deeply verify the complete ordinary payload, delete active pack volumes, write finalization identity, and select terminal Unpacked. |
| Legacy/raw Hybrid | Ready or Hybrid (internal) | Cache preparation/repair only; retain the raw marker and reject every outgoing transition. |
| Legacy/raw Hybrid | Development or Unpacked | Rejected with `UNSUPPORTED_TRANSITION`. |
| Unpacked | Any target | Rejected with `UNSUPPORTED_TRANSITION`. Unpacked is terminal and has no active pack archives. |

Development→Development is not a state operation. The internal `hybrid` target never appears as a public selected/observed state or in public `available_actions`. Clear cache and Clear user data are separate maintenance operations, not edges in this graph.

## Protected Ready bootstrap/documentation paths

Development→Ready and Development→Hybrid retire nonprotected payload files but preserve these existing paths:

- `start.exe`, `start.cs`, `README.md`, `LICENSE`;
- `tools/**`, `bootstrap/**`;
- the minimal manifest-owned CPython bootstrap core: `runtime/python/python.exe`, `pythonw.exe`, `python314.dll`, `python3.dll`, `vcruntime140.dll`, `vcruntime140_1.dll`, `python314.zip`, `python314._pth`, `cached_source_bootstrap.py`, and `portable_bootstrap.py`;
- `scripts/portable_lzham.ps1`;
- `native/portable_lzham/**`;
- `native/third_party/lzham/**`;
- `docs/**`, except `docs/prompts/**`, which remains runtime payload.

The list is part of `standard-v1`; it is not inferred from file presence. Ready→Development restores all manifest-owned nonprotected application, dependency, source, test, and development payload from the same verified generation. It does not fabricate `.git` or any other metadata absent from that manifest.

## Verification, staging, and publication

- Development status/verification checks every authoritative manifest file and rejects dirty or unowned files under `src`, `runtime`, `native`, `docs`, `scripts`, and `tests`. Protected paths are allowed but not silently treated as payload edits. Python-transient `__pycache__` content and `.pyc`/`.pyo` files are not authoritative: they are excluded from new packs and ignored in historical-manifest payload/cache checks. Existing unowned transient files are preserved.
- Ready fast status checks protected manifest files for presence, structure, and size; deep verification additionally checks SHA-256. Protected source/document files with explicitly whitelisted extensions (`.md`, `.txt`, `.py`, `._pth`, `.ps1`, `.cs`, `.cpp`, `.h`, `.inc`) and `LICENSE` first accept an exact historical hash, then accept CRLF-to-LF canonical content so Git `core.autocrlf=true` checkouts retain their manifest identity even in older generations containing a mixture of LF and CRLF text payloads. All other files, including executables, DLLs, ZIPs, and packed volumes, remain strict byte-for-byte. Failures use `PAYLOAD_INVALID`, dirty the corresponding `payload_health` group, and make a prepared Compact installation unlaunchable without mislabeling pack or cache health.
- Every transition deep-verifies the selected PPLPAK02 generation before publication. Source Development must be clean and launchable; source Ready must have valid protected files and no unowned payload.
- Development→Ready moves nonprotected payload into staging and moves it back on failure. Development→Hybrid publishes the verified cache before the same journaled retirement.
- Ready→Ready materializes the lazy base and default CPU set defined below. Ready→Hybrid retains the legacy full-generation preparation path with completion identity `<generation-id>\npython,disk,sources\n`; a valid existing full or lazy cache is reused without re-extraction. Existing cache reuse requires exact generation/set identity and verified payload. A valid cache is left byte-for-byte and timestamp untouched.
- A missing cache, missing completion marker, or missing payload files is rebuilt through locked staging and atomic publication. Mixed-generation, corrupt, or unexpected cache content is refused rather than executed or silently overwritten, as are dirty/unowned protected/root paths.
- Ready→Development and Ready→Unpacked materialize all groups into unique staging. Destination preflight refuses unowned or unexpected existing payload. Existing protected bootstrap/docs files must hash-match under the same canonical-text policy and are left untouched.
- Multi-path publication is journaled and rolled back path-by-path on failure. It is not a single global atomic rename. Packs remain available throughout payload publication and rollback.
- Failures proven to occur before live payload/cache publication remove the new journal, allowing retry after correcting the refusal. Failures from publication onward retain it for conservative recovery; tool-owned staging may remain for inspection.
- State-file replacement uses bounded retries only for transient access/sharing/lock violations. Journal removal is checked, and success is never printed while an interrupted journal survives.
- The generation-keyed state mutex excludes concurrent native writers. User data is outside every move and is never deleted.

`PPLPAK02_TEST_PUBLISH_DELAY_MS` is recognized only in fixture mode, after destination preflight and the journal's `publishing` phase. Production mode ignores it, and the launcher never sets it.

## Lazy Compact native ASR

New Ready→Ready preparation creates a **lazy base cache** instead of extracting every `native/build` backend. Existing full caches with `<generation>\npython,disk,sources\n` remain valid and continue using the unchanged full-cache launch and repair behavior. Cache kinds are mutually exclusive per generation.

The lazy base contains:

- every nontransient `python` and `sources` manifest file, preserving the current source-runtime contract;
- base disk resources outside `native/build`, including `native/third_party/**` and `docs/prompts/**`;
- only the source-layout `native/build/asr_worker/` common runtime: its inventory, worker executable, `transcribe.dll`, `ggml.dll`, `ggml-base.dll`, and every manifest-owned `ggml-cpu-*.dll` CPUID module.

The separate root `native/build/` layout is not materialized into the lazy cache. It has an independent build identity and must never be mixed with `native/build/asr_worker/`. This omission is intentional and verified health is scoped to the lazy set, not a report of missing payload. `cached_source_bootstrap.py` selects the source runtime layout, and `DefaultASRWorkerProcessFactory` resolves that layout's worker as `native/build/asr_worker/PuriPulyHeartASRWorker.exe`; the root copies are for the distinct archive-native host layout. Any future archive-native/Stage 2 lazy layout must explicitly provide its root ASR set or change worker resolution before launch—source-layout lazy markers must not be reused as proof that the root layout is complete. Manifests without ASR files remain supported: their ASR features report `absent` without invalidating base launch.

Lazy base completion is `<cache>/complete.pplcache` containing `<generation>\nlazy-v1\n<base-set-digest>\n`; the default CPU marker is `<cache>/backends/asr-cpu.complete` with generation, feature ID, and feature-set digest. Set digests are SHA-256 over the sorted manifest-owned relative paths, each followed by LF. The generation manifest already binds every corresponding file hash.

Materialization uses the existing independently decodable PPLPAK02 volumes. For each selected file, only volumes overlapping its manifest raw range are decoded. Slices are written into unique staging and hashed as a complete file before publication. Unselected files and volumes are never extracted. Base publication renames a fully verified staging cache; additive backend publication verifies matching existing files, moves only feature-owned files, and writes the completion marker last. A partial unmarked backend is `invalid`/`BACKEND_UNVERIFIED`, never ready, and does not invalidate the base cache.

`ensure-backend-standard <root> <asr-cpu|asr-vulkan|asr-cuda> <--fixture|--production> --json` is the only backend mutation entry point. It requires an already healthy full or lazy prepared cache and never builds a missing base implicitly. Vulkan adds only `native/build/asr_worker/ggml-vulkan.dll`; CUDA adds `ggml-cuda.dll` and the manifest-owned `cublas64_*`/`cublasLt64_*` sidecars. Full caches already own all features and return a no-op verified result.

The command uses the native writer mutex and nonfatal operation log, and emits `pplstate-backend-v1` with `feature`, `result` (`prepared`, `rejected`, or `failed`), `action` (`materialized`, `verified`, or `none`), `generation_id`, `verified`, and `issue_codes`. There is no `--yes`: backend addition is non-destructive. Stable failures include `BACKEND_BASE_MISSING`, `BACKEND_UNSUPPORTED`, `BACKEND_INVALID`, `BACKEND_UNVERIFIED`, `BACKEND_GENERATION_MISMATCH`, and `PACK_INVALID`.

Missing/unselected backends do not block base launch. Clear-cache Ready repair recreates only the lazy base and default CPU set; Vulkan/CUDA are prepared again only by explicit request. Generation updates likewise prepare a new base without copying old backend markers. Deep `verify-standard` validates every materialized base/backend file and marker, while absent features remain absent. Full `verify02` continues to validate the complete authoritative packs, and the strict full-release ASR inventory validator is unchanged.

## Integrated Unpacked finalization

Development→Unpacked and Ready→Unpacked are single high-level operations. There is no successful intermediate state that merely selects Unpacked while retaining active packs.

1. Deeply verify every active volume and the source state.
2. For Ready, materialize all authoritative groups and publish the complete ordinary payload with rollback. Development already has that payload; every authoritative existing file must still hash-match. Historical transient bytecode entries are neither required nor republished.
3. Deeply verify the complete root payload, reject unowned authoritative files, and verify the ordinary direct-launch requirements before any cache or archive deletion.
4. Write the journal's `finalizing` phase. Move generation-named tool caches from `var/cache/portable_runtime` into the operation's staging area, preserving them for recovery while the journal is active. Unknown cache-root entries and the separate `var/cache/portable_lzham` development tool are not touched.
5. Delete only `.pplv` paths owned by the active generation manifest, write `var/state/packs-finalized` as the 64-character generation ID plus newline, and select `unpacked`.
6. Remove the journal only after all preceding steps succeed, then delete staging, including retired generation caches. Logs and all other user data remain untouched.

The source mode remains selected until after active-volume deletion. A publication failure rolls back published payload and retains packs. A deletion/marker/mode/journal failure retains the journal; partial deletion is never presented as healthy finalized Unpacked. Active `current` and `generation.pplm` identity files are retained, other generations and user data are untouched, and successful status reports `pack_health` groups as `absent` while the ordinary payload remains verified and launchable without archives.

`finalize-standard <root> --delete-packs <--fixture|--production> --yes` remains only as a recovery command for an intermediate Unpacked layout created by an older adapter. It is not part of the public graph and is not needed after any successful new transition.

## Journal recovery

`recover-standard <root> <--fixture|--production> [--yes] --json` reconciles an interrupted transition under the generation-keyed writer mutex. It is not a general `--force` and never deletes `var/state/transition.json` merely because it is present.

Recovery always emits `pplstate-recovery-v1` JSON with `result` (`recovered`, `rejected`, or `failed`), `action` (`rollback`, `complete`, or `none`), nullable `recovered_state`, `generation_id`, `journal_present`, `can_launch`, and sorted `issue_codes`. Success returns 0; refusal/failure returns 2 and preserves any existing journal. Recovery is a mutating operation and uses the same nonfatal JSONL diagnostic log as transitions.

Before any mutation, recovery:

1. Strictly parses the native journal schema, target, phase, and generation. Missing journals, malformed/unknown journals, and current-generation mismatches fail closed with `RECOVERY_JOURNAL_MISSING`, `RECOVERY_JOURNAL_INVALID`, or `RECOVERY_GENERATION_MISMATCH`.
2. Validates that the raw selected mode and target/phase belong to the original transition graph, including terminal legacy Hybrid and Unpacked restrictions.
3. Deep-verifies active packs when restoration or rollback requires them, hashes existing payload/protected files, rejects unowned/conflicting content, and validates any existing current-generation cache that will remain authoritative.

Safe outcomes are:

- **Rollback**: a pre-publication journal or a physically complete last source state is confirmed and the journal is removed. Development may be restored from verified packs when an interrupted retirement/rollback left missing manifest-owned files. Ready with intact packs and no published root payload can remain first-run Ready.
- **Complete**: a fully verified pending Development mode write, published valid Compact cache, or Unpacked finalization is completed. Partial Ready→Development publication may be completed from verified packs after every existing file matches. An already finalized Unpacked copy needs only journal removal.
- **Refusal without mutation**: malformed/mismatched identity, unknown physical content, unexpected files, hash conflicts, invalid/incomplete caches, missing restoration inputs, or an unsupported state returns `RECOVERY_UNSAFE` (or a more specific integrity code) and retains the journal for attention.

Unpacked recovery that must delete any remaining active volume requires `--yes`; asking for confirmation never bypasses the preceding physical preflight. `CONFIRMATION_REQUIRED` leaves the journal and all volumes untouched. Finalization deletes only manifest-owned active volume paths, tolerates volumes proven absent from an earlier partial finalization, writes finalization identity/mode last, and preserves user data, logs, other generations, and existing caches. Recovery never blindly cleans staging or cache directories.

Journal removal is last. `RECOVERY_JOURNAL_REMOVE_FAILED` is reported as a failure rather than a successful recovery. A subsequent call can reconcile the now-verified physical state again.

## Diagnostic operation log

Mutating `transition-standard` and `finalize-standard` commands append UTF-8 JSONL diagnostics to `<root>/var/data_user/logs/portable.log`. `status-standard` and `verify-standard` never create, append, rotate, or otherwise mutate this log.

Each operation normally writes an `operation_start` and an `operation_result` record with schema `pplstate-log-v1`: UTC timestamp, process/operation IDs, sanitized command arguments, selected/target state, generation, phase, result, exit code, and bounded output summaries. Failures include stable error codes and concrete relative paths where known. Arguments contain `<root>` instead of the installation path. Logs never record environment blocks, user settings, secret values, or per-file payload lists.

Writers append complete lines and rotate under the native log mutex. The active file is limited to 512 KiB with two retained backups. Logging failures are deliberately nonfatal. `PPLPAK02_TEST_LOG_MAX_BYTES` lowers the threshold only for fixture tests.

## Current limits

- The protected-path list and scanned payload roots are deliberately fixed for `standard-v1`. Unowned root-level files outside those roots are not currently classified as payload.
- Empty directories may remain after Ready retirement; only payload files are moved.
- Interrupted operations require explicit reconciliation; no general automatic resume or `--force` is provided.
- No direct LZHAM Python importer or SFX is implemented.

Run the isolated standard-layout and archive-update suites after building:

```sh
runtime/python/python.exe -I tests/scripts/test_portable_lzham_standard.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_update.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_recovery.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_lazy.py
```
