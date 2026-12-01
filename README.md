# PuriPuly Heart — Packed 2.10.0

PuriPuly Heart is a self-contained, relocatable Windows translator for VRChat.
This branch contains the packed publication of the portable application, including
real native and CUDA payloads. No separate assets repository or Git LFS download is
required for the packed files.

## Download and launch

Clone this branch or download its ZIP archive, then run `start.exe`.

On the first launch, the launcher shows the available modes. **Full installation
(Unpacked)** is the default. After the operation completes, the launcher returns to
its main window; choose **Launch** or **Launch with debug** manually.

The launcher can also be used without a GUI:

```bat
start.exe --cli status --json
start.exe --cli check --json
start.exe --cli log-path --json
```

`status` reports the current state without changing files. `check` performs a deeper
verification. `log-path` shows the path of the diagnostic log used after launch or
transition failures.

## What this branch contains

- Packed payload generations in `packs/`, with small ordinary files instead of
  oversized binaries.
- The minimal launcher and native bootstrap required for preparation and launch.
- Native executables, DLL/PYD files and path-based resources extracted from the
  selected generation when needed.
- The same application version, 2.10.0, as the Development branch.

The Development branch is available separately as `development-2.10.0`.

## Documentation

- [Portable guide — English](docs/portable.md)
- [Portable guide — Russian](docs/portable-ru.md)
- [Portable guide — Korean](docs/portable-ko.md)
- [Portable runtime states](docs/portable-states.md)

The current Compact mode is reserved for future modular development. It is not a
separate user mode in this branch.

## Updating the packed publication

The `update02` tool rebuilds only changed groups, reuses unchanged volumes, verifies
the staged generation and publishes `packs/current` atomically. It does not commit or
push automatically.

See [Portable LZHAM packaging](docs/portable.md#portable-lzham-packaging) for the
existing sequential development/proof tool and the current implementation limits.

## User data and secrets

Settings, downloaded models, logs, API keys and other user data belong to
`var/data_user/` and are not part of the packed publication. Do not include them in
commits, archives, logs or bug reports.

## License

PuriPuly Heart is distributed under the GNU Affero General Public License, version 3
or later. See [LICENSE](LICENSE) and the
[third-party notices](src/puripuly_heart/data/THIRD_PARTY_NOTICES.txt).
