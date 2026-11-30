# Experimental native status and fixture transitions

This layer is implemented in the existing generated `var/cache/portable_lzham/build/portable_archive.exe`. It is native, non-GUI, and does not require Python, Git, network access, or a build tool at command time. It does not change the actual repository state, launcher, or Hybrid loader/bootstrap.

## Commands

```text
portable_archive.exe status <fixture-root> --json
portable_archive.exe verify <fixture-root> --json
portable_archive.exe transition <fixture-root> ready --fixture --yes
portable_archive.exe transition <fixture-root> hybrid --fixture
portable_archive.exe transition <fixture-root> unpacked --fixture
```

Exit codes:

- `0`: command completed and no issue code is present. Healthy Ready status may have `can_launch=false` because preparation is still required.
- `1`: command usage error.
- `2`: unhealthy status, failed verification, rejected/failed transition, lock, or other operational error.

## JSON contract

`status` and `verify` emit schema `pplstate-status-v1` with:

- `command`, `selected_mode`, and `observed_state`;
- `generation_id` and `manifest_identity` (the canonical PPLPAK02 generation ID);
- `can_launch` and `dirty` (`true`, `false`, or `null`);
- per-group `pack_health`, `payload_health`, and `cache_health` for `python`, `disk`, and `sources`;
- `cache_generation`;
- `operation.state` and `operation.journal_present`;
- `recovery.required` and `recovery.action`;
- sorted, stable `issue_codes`.

Fast `status` checks manifest identity, inventory, structure, paths, and sizes. `structurally-ok` does not mean content is clean. Development status hashes the unpacked payload to distinguish dirty development from packed corruption. Other payload/cache content is hashed by `verify` or when required for a safe transition.

`verify` reuses PPLPAK02 deep verification for every volume and per-file hash; it does not implement a second payload hash algorithm. Both commands are read-only and never create or append `var/data_user/logs/portable.log`. Mutating standard-v1 operations use the bounded, nonfatal JSONL diagnostic contract in `STANDARD_STATE.md`.

Stable issue codes currently used include:

- `PACK_INVALID`, `PACK_VOLUME_INVALID`
- `PAYLOAD_INVALID`, `PAYLOAD_UNOWNED_FILE`, `PAYLOAD_INCOMPLETE`, `DEVELOPMENT_DIRTY`
- `CACHE_INVALID`, `CACHE_GENERATION_MISMATCH`
- `TRANSITION_INTERRUPTED`

Transition rejection errors additionally use `FIXTURE_LOCKED`, `UNSUPPORTED_TRANSITION`, `PAYLOAD_ALREADY_EXISTS`, `CACHE_INVALID`, and `TRANSITION_JOURNAL_REMOVE_FAILED`.

A manifestless Ordinary fallback is launchable only when `payload/` contains nonempty regular files for `runtime/python/python.exe`, `python314.dll`, `python314.zip`, `python314._pth`, and `src/puripuly_heart/__init__.py`. An empty or incomplete payload reports `PAYLOAD_INCOMPLETE`, `observed_state=incomplete`, and `can_launch=false`. Missing or unreadable cache completion markers still produce the versioned JSON document with `CACHE_INVALID`; they never result in unstructured empty-stdout status.

## Isolated fixture layout

```text
<fixture>/
  payload/                  # complete ordinary/Development/Unpacked payload
  packs/                    # PPLPAK02 current and generations
  var/
    state/mode              # selected local mode
    state/transition.json   # interrupted-operation journal
    cache/portable_runtime/
      <generation-id>/
        complete.pplcache
        payload/            # Hybrid python+disk only
      transitions/          # tool-owned staging
    data_user/              # never read, changed, or deleted by transitions
```

The fixture `payload/` indirection permits atomic directory publication without moving packs or user data. Actual target adoption may require a different adapter later.

## Transition safety

- A generation-keyed named OS mutex provides exclusive fixture writers. The fixture root is resolved through its open directory handle to a canonical DOS path and case-normalized, so Windows case aliases share one lock.
- An existing journal causes conservative refusal; no automatic deletion or resume is attempted.
- Every transition deep-verifies the source generation before mutation.
- Development→Ready requires `--yes` and a clean, hash-matched payload. Packs are verified before the payload is retired.
- Ready→Hybrid materializes and verifies `python` and `disk` into a generation-specific cache, writes its completion identity, atomically publishes it, and retains all packs. Before reusing an existing cache, the exact completion generation/group identity and payload are validated; mismatches fail the transition rather than entering a mixed state.
- Hybrid→Unpacked materializes all groups into new staging and atomically publishes `payload/`; packs remain retained.
- Legacy fixture-v1 retains its original Development→Ready→Hybrid→Unpacked chain, has no pack-deletion finalizer, and is not the standard-v1 production graph. The standard-v1 Development/Ready/Unpacked graph, legacy Hybrid-to-Ready mapping, prepared Compact cache, Ready→Development restoration, and integrated Unpacked pack deletion are specified in `STANDARD_STATE.md`.
- State-file replacement makes at most three attempts, with 50 ms backoff, only for Windows access, sharing, or lock violations. Other errors fail immediately, and persistent errors still fail closed.
- Failures retain the journal and tool-owned staging for attention. Last-known-good content is not deleted, and the only usable group copy is never removed. Journal deletion is checked; if deletion fails, the command returns an error instead of printing `transition=PASS`, and subsequent status reports the interrupted journal.

Run all small suites:

```sh
runtime/python/python.exe -I tests/scripts/test_portable_lzham.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham02.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_state.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_standard.py
runtime/python/python.exe -I tests/scripts/test_portable_lzham_update.py
```
