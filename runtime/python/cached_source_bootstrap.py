"""Run a materialized standard-v1 source tree without an application python.zip."""

from __future__ import annotations

import argparse
import importlib
import os
import sys
from dataclasses import dataclass, field
from pathlib import Path
from typing import MutableMapping, Sequence

from portable_bootstrap import (
    _PATHS_MODULE,
    _anchor_user_data,
    _configure_dll_directories,
    _directory,
    _file,
    _identity,
    _path_key,
    _prepend_environment_path,
)

_PORTABLE_ROOT_ENV = "PURIPULY_HEART_PORTABLE_ROOT"
_PAYLOAD_ROOT_ENV = "PURIPULY_HEART_CACHED_PAYLOAD_ROOT"
_RESOURCE_ROOT_ENV = "PURIPULY_HEART_NATIVE_RESOURCE_ROOT"
_RUNTIME_ROOT_ENV = "PURIPULY_HEART_NATIVE_RUNTIME_ROOT"
_ARCHIVE_ENV = "PURIPULY_HEART_PYTHON_ARCHIVE"
_HOST_EXECUTABLE_ENV = "PURIPULY_HEART_NATIVE_HOST_EXECUTABLE"
_PYTHON_EXECUTABLE_ENV = "PURIPULY_HEART_NATIVE_PYTHON_EXECUTABLE"
_ENTRY_MODULE = "puripuly_heart.main"


@dataclass(frozen=True)
class CachedSourceActivation:
    portable_root: Path
    cache_payload_root: Path
    runtime_root: Path
    source_root: Path
    site_packages: Path
    native_root: Path
    prompts_root: Path
    python_executable: Path
    _identities: tuple[tuple[str, str, tuple[str, int, int]], ...] = field(repr=False)

    @property
    def generation_id(self) -> str:
        return self.cache_payload_root.parent.name

    @property
    def user_data_root(self) -> Path:
        return self.portable_root / "var" / "data_user"

    def recheck(self) -> None:
        """Reject replacement of a validated cache or portable bootstrap file."""
        for description, path, expected in self._identities:
            try:
                actual = _identity(Path(path))
            except OSError as exc:
                raise RuntimeError(
                    f"Cached-source {description} is no longer accessible: {path}"
                ) from exc
            if actual != expected:
                raise RuntimeError(
                    f"Cached-source {description} changed identity during activation: {path}"
                )


def _make_activation(portable_root, cache_payload_root) -> CachedSourceActivation:
    portable_root = _directory(portable_root, "Portable installation root")
    cache_payload_root = _directory(cache_payload_root, "Cached-source payload root")
    expected_payload = (
        portable_root
        / "var"
        / "cache"
        / "portable_runtime"
        / cache_payload_root.parent.name
        / "payload"
    ).resolve()
    if cache_payload_root != expected_payload or cache_payload_root.parent.name in ("", "."):
        raise ValueError(
            "Cached-source payload must be "
            "<portable-root>/var/cache/portable_runtime/<generation-id>/payload"
        )

    generation_id = cache_payload_root.parent.name
    if (
        len(generation_id) != 64
        or any(character not in "0123456789abcdef" for character in generation_id)
    ):
        raise ValueError("Cached-source generation ID must be 64 lowercase hexadecimal characters")
    completion = _file(
        cache_payload_root.parent / "complete.pplcache", "Cached-source completion identity"
    )
    with completion.open("rb") as completion_stream:
        completion_data = completion_stream.read(193)
    expected_completions = {
        f"{generation_id}\npython,disk\n".encode("ascii"),
        f"{generation_id}\npython,disk,sources\n".encode("ascii"),
    }
    lazy_prefix = f"{generation_id}\nlazy-v1\n".encode("ascii")
    lazy_valid = (
        completion_data.startswith(lazy_prefix)
        and len(completion_data) == len(lazy_prefix) + 65
        and completion_data[-1:] == b"\n"
        and all(character in b"0123456789abcdef" for character in completion_data[len(lazy_prefix):-1])
    )
    if completion_data not in expected_completions and not lazy_valid:
        raise ValueError("Cached-source completion identity does not match its generation")

    start_executable = _file(portable_root / "start.exe", "Portable start.exe")
    runtime_root = _directory(cache_payload_root / "runtime" / "python", "Cached Python root")
    source_root = _directory(cache_payload_root / "src", "Cached source root")
    site_packages = _directory(runtime_root / "Lib" / "site-packages", "Cached site-packages")
    native_root = _directory(cache_payload_root / "native" / "build", "Cached native root")
    prompts_root = _directory(cache_payload_root / "docs" / "prompts", "Cached prompts root")
    console_python = _file(runtime_root / "python.exe", "Cached Python console executable")
    windowed_python = _file(runtime_root / "pythonw.exe", "Cached Python windowed executable")
    stdlib_archive = _file(
        runtime_root / f"python{sys.version_info.major}{sys.version_info.minor}.zip",
        "Cached Python standard-library archive",
    )
    paths_source = _file(
        source_root / "puripuly_heart" / "config" / "paths.py",
        "Cached application paths module",
    )
    entry_source = _file(
        source_root / "puripuly_heart" / "main.py", "Cached application entry module"
    )

    running_executable = Path(sys.executable).resolve(strict=True)
    running_identity = _identity(running_executable)
    if running_identity == _identity(console_python):
        python_executable = console_python
    elif running_identity == _identity(windowed_python):
        python_executable = windowed_python
    else:
        raise ValueError(
            "Cached-source command must run with the cached python.exe or pythonw.exe, "
            f"not {running_executable}"
        )
    user_data = portable_root / "var" / "data_user"
    for description, path in (
        ("payload root", cache_payload_root),
        ("Python root", runtime_root),
        ("source root", source_root),
        ("native root", native_root),
    ):
        if _path_key(path) == _path_key(user_data) or user_data in path.parents:
            raise ValueError(f"Cached-source {description} must not be inside user data: {path}")
        if path == user_data or path in user_data.parents:
            raise ValueError(
                f"User data must not be inside the cached-source {description}: {path}"
            )

    paths = (
        ("portable root", portable_root),
        ("start.exe", start_executable),
        ("payload root", cache_payload_root),
        ("completion identity", completion),
        ("Python root", runtime_root),
        ("Python console executable", console_python),
        ("Python windowed executable", windowed_python),
        ("standard-library archive", stdlib_archive),
        ("source root", source_root),
        ("site-packages", site_packages),
        ("paths module", paths_source),
        ("entry module", entry_source),
        ("native root", native_root),
        ("prompts root", prompts_root),
    )
    return CachedSourceActivation(
        portable_root=portable_root,
        cache_payload_root=cache_payload_root,
        runtime_root=runtime_root,
        source_root=source_root,
        site_packages=site_packages,
        native_root=native_root,
        prompts_root=prompts_root,
        python_executable=python_executable,
        _identities=tuple((name, os.fspath(path), _identity(path)) for name, path in paths),
    )


def _configure_process(
    activation: CachedSourceActivation, environment: MutableMapping[str, str]
) -> None:
    source = os.fspath(activation.source_root)
    site_packages = os.fspath(activation.site_packages)
    required_sys_path = [source, site_packages]
    required_keys = {_path_key(Path(path)) for path in required_sys_path}
    sys.path[:] = [
        *required_sys_path,
        *(
            item
            for item in sys.path
            if not item or os.path.normcase(os.path.abspath(item)) not in required_keys
        ),
    ]
    sys.dont_write_bytecode = True

    dll_paths = [
        activation.runtime_root,
        activation.runtime_root / "DLLs",
        activation.site_packages,
        activation.native_root,
    ]
    dll_paths = [path for path in dll_paths if path.is_dir()]
    _configure_dll_directories(dll_paths)
    _prepend_environment_path(environment, dll_paths)
    environment.update(
        {
            _PORTABLE_ROOT_ENV: os.fspath(activation.portable_root),
            _PAYLOAD_ROOT_ENV: os.fspath(activation.cache_payload_root),
            _HOST_EXECUTABLE_ENV: os.fspath(activation.portable_root / "start.exe"),
            _PYTHON_EXECUTABLE_ENV: os.fspath(activation.python_executable),
            "PYTHONHOME": os.fspath(activation.runtime_root),
            "PYTHONNOUSERSITE": "1",
            "PYTHONSAFEPATH": "1",
            "PYTHONDONTWRITEBYTECODE": "1",
            "PYTHONOPTIMIZE": "0",
            "PYTHONPATH": os.pathsep.join(required_sys_path),
        }
    )
    # Source layout resolves payload/src, docs and native/build without ZIP imports.
    # These variables would select the archive-native layout in child processes.
    for name in (_RESOURCE_ROOT_ENV, _RUNTIME_ROOT_ENV, _ARCHIVE_ENV):
        environment.pop(name, None)


def activate(
    *,
    portable_root,
    cache_payload_root,
    environment: MutableMapping[str, str] | None = None,
) -> CachedSourceActivation:
    """Validate and activate a cached source tree without running its application."""
    if _PATHS_MODULE in sys.modules:
        raise RuntimeError(f"{_PATHS_MODULE} was imported before cached-source activation")
    environment = os.environ if environment is None else environment
    activation = _make_activation(portable_root, cache_payload_root)
    activation.recheck()
    _configure_process(activation, environment)
    activation.recheck()
    _anchor_user_data(activation.portable_root)
    activation.recheck()
    paths = sys.modules[_PATHS_MODULE]
    if Path(paths.__file__).resolve(strict=True) != (
        activation.source_root / "puripuly_heart" / "config" / "paths.py"
    ):
        raise RuntimeError("Cached-source activation imported paths from outside the payload")
    return activation


def run(
    activation: CachedSourceActivation,
    application_argv: Sequence[str] = (),
    *,
    import_only: bool = False,
) -> int:
    """Import the cached entry point, optionally stopping before main(argv)."""
    activation.recheck()
    module = importlib.import_module(_ENTRY_MODULE)
    activation.recheck()
    if import_only:
        return 0
    entry_point = getattr(module, "main", None)
    if not callable(entry_point):
        raise TypeError(f"Application entry point {_ENTRY_MODULE}.main is not callable")
    result = entry_point(list(application_argv))
    return 0 if result is None else int(result)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="python -I cached_source_bootstrap.py")
    parser.add_argument("--portable-root", required=True)
    parser.add_argument("--cache-payload-root", required=True)
    parser.add_argument("--import-only", action="store_true")
    arguments, application_argv = parser.parse_known_args(argv)
    if application_argv and application_argv[0] == "--":
        application_argv = application_argv[1:]
    activation = activate(
        portable_root=arguments.portable_root,
        cache_payload_root=arguments.cache_payload_root,
    )
    return run(activation, application_argv, import_only=arguments.import_only)


if __name__ == "__main__":
    raise SystemExit(main())
