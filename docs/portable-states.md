# Portable runtime states — design proposal

Status: **design only**. The current PPLPAK01 tool is a verified sequential archive prototype, not an implementation of these states. No release workflow is intended.

**Compact reservation (2026-11-25):** the existing Compact behavior is retained as experimental, but the mode is now **reserved for future modular development**. Its intended future direction is a modular installation where the user can choose which components to keep and which to remove. Do not expand or promote the current Compact mode as a finished product mode.

## 1. Purpose

One portable installation must be able to move between the Development environment and a Full installation through the technical packed publication state (machine state `ready`). Packed data is stored directly in the Git branch as small ordinary files, without Git LFS, a separate assets repository, or release assets.

The launcher must make normal use simple and keep storage mechanics unobtrusive. Agents and scripts must be able to determine the exact state without GUI, Python, Git, network access, or a build toolchain.

## 2. User modes

Public UI and CLI wording uses two human-labeled user modes: **Development environment** and **Full installation (Unpacked)**. Ready is not a separate user mode: it is the technical packed/publication state. Preparing the packed cache is an implementation detail of that publication state, not a third mode. The native standard-v1 tool reports the public machine states `development`/`ready`/`unpacked` (plus `ordinary` for the compatibility layout); `hybrid` is not a standard-v1 state anymore and never appears in user-facing text. A prepared publication/cache is observed `ready` with `prepared_cache:true`, and a legacy raw `var/state/mode=hybrid` folder reports selected/observed `ready` with `legacy_selected_mode:"hybrid"`.

| Mode | Meaning |
| --- | --- |
| **Development environment** | A complete editable tree and a complete packed generation coexist. Development tools, tests, and documentation are available. Normal development execution uses unpacked files. |
| **Full installation** | A complete ordinary portable tree is authoritative and runs directly. The transition integrates pack deletion: active pack volumes are deleted after a verified publication, only `packs/current` and the generation manifest identity remain, and the state is final. |

The packed **Ready** state is not a user mode: it is the technical packed/publication state between the two modes. It contains packed payload generations plus the minimal native bootstrap, tools, licenses, and documentation, with no complete unpacked payload present. It has two physical situations: unprepared (observed `ready` with `first_run`, packed only) and prepared (observed `ready` with `prepared_cache:true`: a verified generation-specific runtime cache materializes `python`, `disk`, and `sources`, including the cached application `src` entry point, and the application runs through `cached_source_bootstrap.py` using only that verified cache). A legacy folder whose raw `var/state/mode` is `hybrid` reports selected/observed `ready` with `legacy_selected_mode:"hybrid"`, launches from its healthy prepared cache, and accepts only the Ready self-prepare/repair — it works as a prepared packed installation, not as an error.

A legacy complete ordinary tree without packs remains supported as **Ordinary fallback**. It is a physical compatibility layout, not a new user mode.

Selected mode and observed physical capabilities are separate. Development and a prepared Ready state can both contain packs and files, so file presence alone must not select a user policy. A small local, ignored preference records the selected mode; physical verification determines what is actually available. The launcher additionally keeps an explicit, launcher-owned first-run/state flag (see §7) that only accelerates compatible GUI decisions and is invalidated whenever the physical state disagrees.

## 3. Authoritative data and health

The authoritative content identity is the PPLPAK02 generation manifest. It binds:

- format and layout versions;
- generation ID derived from canonical content, without timestamps or machine paths;
- application version and Python ABI/architecture;
- groups, files, volumes, sizes, offsets, and SHA-256 hashes;
- codec contract and maximum volume size;
- required bootstrap and cache compatibility.

A small `current` pointer selects a complete generation. It is updated last and atomically. Runtime journals, locks, preferences, receipts, and caches are local ignored data and are never packed or committed.

Internal conditions such as `transitioning`, `incomplete`, `mixed-generation`, `corrupt`, `locked`, `read-only`, and `insufficient-space` are health/operation states, not additional user modes.

## 4. Packed storage

PPLPAK02 uses independently decodable volumes rather than splitting one sequential archive into useless fragments.

Proposed initial payload groups:

- `python`: the existing application/dependency `python.zip` and its indexed bytecode contract;
- `disk`: native executables, DLL/PYD files, path-based package data, Flet payload, fonts, ONNX models, prompts, metadata, and licenses;
- `sources`: original source and other files needed for Development or a complete ordinary unpack.

The core bootstrap remains unpacked. Further group splitting is allowed only when independent rebuilds provide a measurable benefit. An app/source edit must never rebuild the native group.

Each volume:

- is an independent LZHAM stream with explicit codec parameters;
- normally covers a bounded raw range and is at most **96 MiB** on disk;
- has an exact size and SHA-256 in the generation manifest;
- can be decoded without any earlier volume or shared dictionary;
- is deterministically split into a smaller raw range if it would exceed the selected cap.

The fixed **96 MiB** cap leaves a safety margin below GitHub's 100 MiB block on each individual file pushed through Git. Browser upload is not a supported scenario. GitHub's limit applies to each file, not to the total size of a push.

The writer uses a staging generation, verifies every source and decoded file, writes the manifest last, and publishes `current` only after the complete generation is readable. No delta or seed dependencies are used initially.

## 5. Minimal Ready bootstrap

Ready must work without Git, Zig, PowerShell, system Python, network access, or an unpacked application. It retains only:

- `start.exe` as the GUI/CLI dispatcher;
- a native `tools/portable_runtime.exe` for status, verification, extraction, transitions, and JSON output;
- the minimal CPython core required to start the packed runtime after materialization: interpreter executables, core DLLs, `python314.zip`, and `_pth` bootstrap configuration;
- bootstrap-only standard-library modules `cached_source_bootstrap.py` and `portable_bootstrap.py`;
- packed generations, minimal documentation, and required legal notices.

Status and verification never import application Python and never require the packed runtime to be available.

## 6. Startup and cache

Normal launch performs only a cheap structural check, not a full archive hash pass. The launcher performs no background state computation on main-window startup: it reads its local flags and probes the native tool only to seed absent flags once or to physically confirm an explicit first-run claim. Subsequent starts are silent.

### Ordinary/Full installation

Launch the existing portable Python path directly. A damaged or absent pack does not block a verified ordinary installation.

### Ready state (unprepared)

Opening the launcher shows the explicit preparation choice only while the launcher-owned first-run flag says the first run is still pending and a cheap status probe still confirms the physical `ready` state; a disagreement invalidates the flag instead of showing the modal. The native tool verifies the selected generation and materializes the required runtime into a new generation-specific cache. The original packs remain unchanged.

### Ready state (prepared)

Reuse only a complete cache whose identity matches the generation, payload hashes, layout ABI, Python ABI/architecture, and relevant platform requirements. A missing cache returns the installation to the first-run/preparation path on explicit user action; a stale or corrupt cache is never executed.

The standard-v1 cache contains the verified `python`, `disk`, and `sources` groups, including cached `src`, runtime packages, prompts, and native resources. Its completion identity is `<generation-id>\npython,disk,sources\n`. `cached_source_bootstrap.py` imports the application from cached `src` without root-source or pack fallback; LZHAM member-level Python imports are not required.

Cache creation uses a unique staging directory, full hash/path verification, and atomic publication. Clearing `var/cache` may remove the runtime cache but must never remove authoritative packs or state journals.

## 7. Launcher UX

Keep the existing main window and its normal Launch / Launch with debug actions. Both work in every launchable state: directly in the Development environment and Full installation, and from the verified generation cache in the prepared Ready state. The main window shows no always-visible state section and performs no background state computation at startup.

The transition graph is fixed and enforced by the launcher and its CLI (machine targets in parentheses):

- Development environment (`development`) → Ready (`ready`) or Full installation (`unpacked`);
- Ready (`ready`) → cache prepare/repair (the `ready` self-target), Full installation (`unpacked`), or Development environment (`development`);
- Legacy raw-Hybrid folder (reported as `ready` with `legacy_selected_mode:"hybrid"`) → only the `ready` self-prepare/repair (rebuild the generation cache; the tool leaves a valid cache untouched);
- Full installation (`unpacked`) → no transitions. It is terminal.

Packed cache prepare/repair is `transition-standard <root> ready` without `--yes`. Transitions to the packed Ready state retire the ordinary payload; transitions to the Full installation additionally delete the pack volumes (integrated finalization, no separate step). These destructive transitions require explicit confirmation; Development→Ready and the Full installation target use `--yes` in the CLI contract.

Per-state behavior:

- **Development environment**: a separate "Installation state" menu item opens the transition choices — the packed Ready publication or Full installation — only when the user asks; nothing state-related is computed or shown until then. After every operation the launcher returns to the main window and never starts the application by itself.
- **Ready (unprepared)**: opening the launcher shows the explicit modal choice only while the explicit first-run flag still says it is the first run. Choices: Full installation (default, complete install with pack deletion), staying packed with the cache prepared now (the Ready self-target), or Development environment (restore the development files). Continue performs the selected preparation and returns to the main window; closing the dialog without a choice exits without mutating anything and leaves the first-run flag set, so the choice is offered again on the next start. Launch and Launch with debug remain manual afterwards and never open the modal on their own; while native `first_run` is still set, pressing Launch offers the same explicit choice, and a packed copy that is neither launchable nor first-run cannot start. The application is never launched automatically.
- **Ready (prepared)**: observed `ready` with `prepared_cache:true`; transition settings are not offered and there is no route to the Full installation. Maintenance keeps a separate Restore cache action that rebuilds the prepared cache from the packed copy. A repair triggered from Launch returns to the main window with a note instead of starting the application.
- **Full installation**: transition and packed-storage controls are hidden entirely; the copy is terminal and its archives are already deleted.

In **all** states the Maintenance section keeps the existing user-requested cleanup actions: clear user data (`var/data_user`), clear Python runtime temporary files (`__pycache__`), and clear the cache folder (`var/cache`). Clearing the cache may rebuild the prepared Ready cache later, but only on an explicit action — never through background hashing at startup.

### State and first-run flags

The launcher keeps an explicit, launcher-owned flag file `var/state/launcher.json` (schema `pplstate-launcher-state-v1`) with `state_hint`, `first_run_ready`, and `prepared_cache`. It is written only from a fresh cheap native status read after a successful transition (the native tool is authoritative for `first_run`/`prepared_cache`, so a reused retained cache after Development→Ready is not a first run) and is consumed only by the GUI startup and Launch paths:

- the first-run modal is shown only when `first_run_ready` is set **and** the confirming status probe still reports native `first_run`; any disagreement rewrites the flags from the native truth instead of showing the modal;
- when the flag file is absent, a single cheap status probe seeds the flags once; afterwards, ordinary starts perform no probe and no modal;
- public hints are only `development|ready|unpacked|ordinary`; flags never gate transitions or explicit checks: `--cli status/check/verify/set/launch-command` always use the native tool's physical verification, exactly as without flags.

The native state tool never reads or writes this file. The flags also carry a `recovery_pending` hint so an interrupted operation (native `recovery.required`, or the `TRANSITION_INTERRUPTED` issue code) surfaces without costing ordinary starts a probe: when the hint is set, startup confirms with one cheap status read and shows a calm non-modal warning with a clear Recover action. The warning never blocks a valid ordinary or cached launch.

### Interrupted operations and recovery

A transition interrupted mid-publication leaves its journal; the copy keeps working from the last complete state, but the journal must be reconciled before further transitions. The launcher never deletes journals itself and never offers a bypass:

- the GUI shows the non-modal recovery notice and a Recover action; Retry after a failed transition performs the pending recovery first when one is reported;
- `--cli recover [--yes] [--json]` invokes the native `recover-standard` command (versioned `pplstate-recovery-v1` JSON with `result`, `action`, `recovered_state`, and stable issue codes) and forwards its result; when nothing is pending the launcher rejects with `RECOVERY_JOURNAL_MISSING` without invoking any mutation;
- recovery that would complete a Full-installation finalization and delete remaining volumes requires `--yes` (the GUI asks explicitly); safe rollbacks never do;
- unknown, partial, or conflicting journals are refused with `RECOVERY_UNSAFE` and no mutation; user data, logs, packs, and caches are never cleaned by recovery;
- `--cli prepare` never reports `ok` while a recovery is pending — it returns `recovery_required` with a documented nonzero exit and performs no mutation.

### Backend preparation (lazy packed state)

Speech backends (fixed feature IDs `asr-cpu`, `asr-vulkan`, `asr-cuda`) are materialized only on explicit request — never automatically, never in the background:

- the native tool reports per-feature state (`present`, `verified`, `state`) in the `backends` status block; absent backends never block the base launch;
- because the native tool never inspects user data, the launcher learns the required backend only when the application reports it: the runtime discovery failure is recorded as a structured `backend_request` diagnostic, after which the Maintenance section offers a friendly "Prepare ASR" action for that feature (the launcher persists the sighted request in `launcher.json` and clears it after success);
- launching with an unready saved backend shows a clear friendly reason naming the backend, and the failure dialog's Retry routes into its preparation; model readiness and backend readiness remain separate states;
- `--cli ensure-backend <asr-cpu|asr-vulkan|asr-cuda> [--json]` forwards to the native `ensure-backend-standard` command (additive, fixed-feature, never destructive — no `--yes`), passing the `pplstate-backend-v1` result through verbatim;
- `--cli launch-command` includes the `backends` block in its JSON; `BACKEND_*` codes flow through native `issue_codes` — the launcher never synthesizes proactive rejections.

During any operation the launch and state buttons are disabled and a simple progress view is shown; there is no cancel button mid-mutation. Success returns to the main window with a short "Ready to launch" note and no success popup. Failure preserves the previous state and shows friendly localized wording with technical issue codes only under a Details toggle; the user may retry or exit.

Ordinary users never need environment variables: mutations run through `tools/portable_runtime.exe` with `--production`, which never receives `--fixture`. The explicit `PURIPULY_PORTABLE_FIXTURE=1` gate remains test-only, for isolated copies of the development build. `start.exe --cli set <target>` exposes the same graph headlessly with the machine targets; `finalize-standard` remains available solely as legacy recovery for intermediate Full-installation copies that still retain pack volumes.

Use user wording such as:

- Development environment / Среда разработки;
- Full installation / Полная установка;
- Publication / Публикация and Prepared publication / Подготовленная публикация for the technical packed Ready state when it must be shown.

Do not expose LZHAM, volume offsets, hashes, generation IDs, or the machine state names outside an optional Details view.

Subsequent launches are silent. Full verification occurs only on explicit request, after interrupted transitions, or when required files are missing.

Deleting packs (the Full installation transition) or retiring the payload (the Ready transition) requires explicit confirmation. Default actions always retain the last usable state and user data.

## 8. CLI and agent contract

The native tool works directly without the WinForms launcher:

```text
tools/portable_runtime.exe status --json
tools/portable_runtime.exe verify --json
tools/portable_runtime.exe ensure-hybrid --jsonl
tools/portable_runtime.exe unpack-all --jsonl
tools/portable_runtime.exe finalize --delete-packs --yes --json
```

`start.exe --cli ...` may forward to the same tool. Noninteractive commands never open a GUI or prompt.

Status JSON uses a versioned schema and includes at least:

- selected mode and observed physical state;
- `can_launch` and `dirty` (`true`, `false`, or `null` for structural-only status);
- generation and manifest identity;
- pack, payload, bootstrap, and cache health;
- current operation/recovery information;
- stable machine-readable issue codes and available actions.

`status` and `verify` are strictly read-only. Fast status checks identity, structure, paths, sizes, and journals; deep verification additionally checks all hashes and codec streams. Fast status must not claim that content is clean.

Mutating commands use a shared OS-level single-writer lock, explicit target state, resource preflight, a journal, staging, verification, and atomic publication. There is no general `--force`. Destructive transitions require `--yes`; it never bypasses integrity or safety checks.

## 9. Universal transition rules

1. Never activate mixed generations.
2. Never execute a partial, stale, or unverified cache or payload.
3. Keep the previous complete state until the new state is verified and active.
4. Never delete the only usable copy of a group.
5. Never delete dirty, unowned, or hash-mismatched files.
6. Never include or remove `var/data_user`; user settings, models, logs, and secrets are outside every payload transaction.
7. Never mutate Git, use the network, repack, or delete packs implicitly during status or ordinary launch.
8. Use unique tool-owned staging paths and same-volume atomic renames.
9. After interruption, reconcile journal and physical content; resume or roll back only when identities match. Otherwise require attention without deleting anything.
10. Refuse transitions while the application or required files are busy; never kill processes or bypass locks.
11. Check actual free space and memory before mutations and handle exhaustion after preflight.
12. A verified read-only ordinary installation may run if it needs no writes or migrations; packed transitions on read-only media fail without changes.
13. Development changes are `dirty`, not `corrupt`; packed content mismatches are corruption.
14. Ready with a missing volume or bootstrap-only content is Incomplete, never Ready.

## 10. Implementation order

1. Freeze PPLPAK02 fields, group mapping, state schemas, CLI exit codes, and the minimal Ready bootstrap contract. Correct the earlier release-oriented documentation.
2. Implement the grouped multi-volume native writer/reader, deterministic generation publication, deep verification, and full source comparison.
3. Prove Development → Ready → prepared Ready cache (Ready self-target) and Ready → Unpacked transitions in isolated fixtures, including direct Git storage without LFS.
4. Implement the generation-keyed prepared Ready cache and cached-source bootstrap activation from verified cached `src`, with root sources retired.
5. Integrate `start.cs` GUI/CLI dispatch, first-run preparation, progress, and safe storage controls.
6. Add journaled full unpack and separate pack-deletion finalization.
7. Run full-corpus, relocation, Unicode, native-import, ASR, crash, concurrency, and corruption testing before changing the default branch layout.

## 11. Acceptance tests

- Deterministic double packing produces identical volumes, manifest, and generation ID.
- Every volume is at most 96 MiB; pathological input triggers deterministic splitting.
- Volumes decode independently in random order.
- App/source edits leave native volume hashes unchanged.
- Missing, extra, duplicate, truncated, corrupted, or mixed-generation volumes fail closed.
- Fast status never claims content cleanliness; deep verification detects same-size edits.
- Every transition interruption leaves either the old or new complete state, never a half-active mixture.
- Concurrent launcher/CLI/packer operations cannot share writers or clean each other's staging paths.
- Cache poisoning, stale ABI/generation, Clear cache, and Unicode/relocation cases never execute stale content.
- Development dirty files and unowned files are never deleted.
- Full unpack followed by pack deletion launches without packs, Git, LFS, network, or build tools.
- User-data hashes remain unchanged after every success, failure, rollback, and cleanup test.
