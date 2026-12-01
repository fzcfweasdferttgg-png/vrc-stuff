# PuriPuly Heart — Portable Core

PuriPuly Heart is an LLM-based real-time translator for VRChat. This repository
contains the Windows portable source distribution, including the application,
its Python runtime, native ASR components, tests, and build scripts.

The portable folder is self-contained and relocatable. Running the application
does not require a system Python installation or changes to system settings.

## Launch

Run `start.exe` and choose one of the following actions:

- **Launch** starts the application without an additional console window.
- **Launch with debug** starts it with the Python console and debug UI controls.
- **Maintenance** clears user data, Python bytecode, or regenerable caches
  without starting the application.

The application runs directly from `src/` using `runtime/python/`. To start it
from a console instead, run this command from the project root:

```bat
runtime\python\python.exe -m puripuly_heart.main
```

For launcher details, maintenance behavior, package management, and rebuild
instructions, see the [portable guide](docs/portable.md).

## Project layout

| Path | Purpose |
| --- | --- |
| `src/` | Application source code |
| `runtime/python/` | Embedded Python and application dependencies |
| `runtime/.venv/` | Optional development and test environment; not committed |
| `native/` | Native component sources |
| `native/build/` | ASR worker, transcribe.cpp, and ggml runtime files |
| `native/third_party/` | Vendored third-party resources and license materials |
| `docs/` | Portable guides, feature logs, and runtime prompt templates |
| `scripts/` | Build and CI scripts |
| `tests/` | Automated tests |
| `var/data_user/` | Settings, models, logs, and secrets; not committed |
| `var/cache/` | Regenerable caches and temporary files; not committed |
| `start.cs` | Portable launcher source |
| `start.exe` | Compiled portable launcher |

## Documentation

- [Portable guide — English](docs/portable.md)
- [Portable guide — Russian](docs/portable-ru.md)
- [Portable guide — Korean](docs/portable-ko.md)

Prompt templates used by the application are located in `docs/prompts/`.

## Translation providers

The primary and backup pickers currently offer **OpenAI-compatible server**,
**Anthropic-compatible providers**, and **Other servers**, with independent settings
and three configuration slots per form. The OpenAI-compatible variant uses the
official `openai` SDK; Anthropic uses the official `anthropic` SDK; Other servers
use LLM-lib. The OpenAI and Anthropic forms send non-streaming requests, while
LLM-lib streams internally and returns the completed translation.

The Custom HTTP backend exists in the runtime, but is not exposed in these
pickers. Each card and provider variant has an independent settings window, six
instances in total. The OpenAI-compatible registry has eight bundled providers
and supports up to 50 entries with custom names and add/edit/delete controls.
Anthropic-compatible forms use an independent `anthropic_providers.json` with
six bundled providers and the same 50-entry CRUD workflow. Other servers use
`local_providers.json` with twelve local-server addresses from LLM-lib and the
same editable 50-entry registry in both primary and backup forms. Each preset
also selects its LLM-lib backend; Ollama uses native `/api/chat`. See
[Translation providers](docs/translation-providers.md) for the current behavior,
protocol boundaries, and the pinned LLM-lib integration.

## Development

Clone with Git LFS installed and run `git lfs pull`. The CUDA worker libraries
are stored in Git LFS; a clone without those objects contains only pointer files.
The LFS endpoint is configured in `.lfsconfig`.

For the existing sequential development/proof tool that packs tracked files with
real CUDA/LFS payloads, see [Portable LZHAM packaging](docs/portable.md#portable-lzham-packaging).
It writes outputs under `var/cache/portable_lzham/` and is not integrated with the
application launcher. The intended two-mode model — Development
environment and Full installation, with Ready as the technical packed
publication state between them — is described in
[Portable runtime states](docs/portable-states.md); that system is a design
proposal, not an implemented feature. A Compact mode is reserved for future
modular development, not a current third mode.

The project requires Python 3.14 and uses `pyproject.toml` and `uv.lock` for
dependency management. The development environment is intentionally excluded
from Git. To create it inside the portable folder with `uv`, use PowerShell:

```powershell
$env:UV_PROJECT_ENVIRONMENT = "$PWD/runtime/.venv"
uv sync --extra dev
```

The environment variable applies only to the current shell.

Run the automated tests and style checks from the project root:

```bat
runtime\.venv\Scripts\python.exe -m pytest
runtime\.venv\Scripts\python.exe -m ruff check src tests
runtime\.venv\Scripts\python.exe -m black --check src tests
```

Use this standard CPython environment (or another normal test runner) for
`tests/release_evidence`, especially its environment-based child-process tests.
Do not substitute the packaged `runtime/python/python.exe`: its
`python314._pth` intentionally enables isolated mode and ignores `PYTHONPATH`, so
those children cannot activate the test `sitecustomize` configuration. This is a
test-runner limitation, not a production activation failure; see
[Portability and isolation](docs/portable.md#portability-and-isolation).

See `scripts/` and `native/` for native build tooling. Launcher rebuild
instructions are included in the [portable guide](docs/portable.md#launcher-rebuild).

## User data and secrets

Settings, downloaded models, logs, API keys, and other user data are stored in
`var/data_user/`. Secrets are stored in plain text by design. Do not publish
this directory or include it in archives, commits, logs, or bug reports.

`var/cache/` contains only regenerable data and can be removed when the
application is closed. Both directories are excluded by `.gitignore`.

## TODO

This section tracks differences and remaining work. The comparison baseline is
the original author's `kap/dev@4c3324d4a` snapshot from 2026-10-31. It was a
development tree marked as version 2.10.0, not the author's official 2.10.0 release.

### Added

- A portable launcher and embedded Python runtime, with user data in
  `var/data_user/` and regenerable files in `var/cache/`.
- CUDA support and a shared-engine mode for local speech recognition.
- A generic OpenAI-compatible translation provider with editable presets for
  local or hosted endpoints, plus independent primary and backup configuration.
- Native Anthropic Messages API support with custom endpoints, SDK model discovery,
  and independent primary and backup picker, form, slot, and window integration.
- Independent editable registries for OpenAI-compatible, Anthropic-compatible,
  and Other servers, each supporting up to 50 custom entries.
- Other servers through commit-pinned LLM-lib, with twelve local presets,
  backend selection, and native Ollama `/api/chat` and `/api/tags` support.
- Explicit-only API key handling, active-request cancellation, and no queued
  requests after provider closure.
- Explicit not-selected states for speech recognition and translation providers.
- Portable documentation in English, Russian, and Korean.

### Removed

- The broker service, its deployment files and migrations, and app-active-day telemetry.
- Dedicated cloud STT adapters and the Sherpa/ONNX recognition path.
- Legacy local STT providers, custom offline/realtime STT, and rolling free-tier STT.
- The update checker and its UI and runtime integration.
- Dedicated LLM adapters for Gemini, OpenAI, OpenRouter, DeepSeek, Qwen,
  ChatGPT Plan, and index-translate.
- Account and managed-account cards in the settings UI.
- Inno Setup scripts and the author's GitHub workflows.
- Fernet and keyring secret-store implementations.

### Changed

- The bundled ASR data includes twelve user manifests with SHA-256-pinned GGUF
  files and a 77-entry transcribe.cpp catalog, with VAD hidden in the GUI,
  instead of the author's five manifests. The model manager also supports local
  GGUF imports and GGUF downloads from Hugging Face and ModelScope, with
  role/language filters, quantization selection, and install lifecycle handling.
- Model and GPU selection was reworked, and model management moved to a separate
  window with search, local inventory, and Hugging Face or ModelScope sources.
- Local and hosted translation endpoints are configured through the generic
  OpenAI-compatible provider instead of dedicated hosted adapters.
- Managed Gemma remains in the code but is not a selectable translation model.

### Legacy cleanup

- Legacy provider enums and runtime configuration fields, plus OpenRouter and
  managed-identity modules.
- Native packaging and installer-related release-evidence checks.
- The GitHub Star prompt.

### Work plan

- [ ] Stabilize and refine the model manager, OpenAI-compatible server, and local server concepts.
- [x] Add the native Anthropic Messages API runtime adapter, provider addresses, and required dependencies.
- [x] Add Anthropic entries to the primary and backup picker lists and connect their forms, gears, slots, and independent windows.
- [x] Integrate commit-pinned LLM-lib only for Other servers, including native Ollama `/api/chat` and per-server backend selection.
- [x] Harden provider forms, slot restoration, registry writes, accept validation, and provider close behavior.
- [ ] Add configurable workload-to-backend assignment for self and peer speech recognition, allowing each channel to run on CPU, Vulkan, or CUDA and either share one model instance or use separate model instances.

## License

PuriPuly Heart is distributed under the GNU Affero General Public License,
version 3 or later. See [LICENSE](LICENSE) and the
[third-party notices](src/puripuly_heart/data/THIRD_PARTY_NOTICES.txt).
