"""Minimal Hybrid runtime activation; extraction and state transitions live elsewhere."""

from __future__ import annotations

import argparse
import importlib
import os
from dataclasses import dataclass, field
from pathlib import Path
from typing import MutableMapping, Sequence

_PORTABLE_ROOT_ENV = "PURIPULY_HEART_PORTABLE_ROOT"
_RESOURCE_ROOT_ENV = "PURIPULY_HEART_NATIVE_RESOURCE_ROOT"
_RUNTIME_ROOT_ENV = "PURIPULY_HEART_NATIVE_RUNTIME_ROOT"
_ARCHIVE_ENV = "PURIPULY_HEART_PYTHON_ARCHIVE"
_PATHS_MODULE = "puripuly_heart.config.paths"
_DLL_DIRECTORY_HANDLES = {}


def _path_key(path: Path) -> str:
    return os.path.normcase(os.path.realpath(os.fspath(path)))


def _directory(value, description: str) -> Path:
    if value is None or not os.fspath(value):
        raise ValueError(f"{description} is required")
    path = Path(value).resolve(strict=True)
    if not path.is_dir():
        raise ValueError(f"{description} is not a directory: {path}")
    return path


def _file(value, description: str) -> Path:
    if value is None or not os.fspath(value):
        raise ValueError(f"{description} is required")
    path = Path(value).resolve(strict=True)
    if not path.is_file():
        raise ValueError(f"{description} is not a file: {path}")
    return path


def _identity(path: Path) -> tuple[str, int, int]:
    resolved = path.resolve(strict=True)
    stat = resolved.stat()
    return _path_key(resolved), stat.st_dev, stat.st_ino


@dataclass(frozen=True)
class Activation:
    portable_root: Path
    resource_root: Path
    runtime_root: Path
    archive_path: Path
    _identities: tuple[tuple[str, str, tuple[str, int, int]], ...] = field(repr=False)

    @property
    def site_packages(self) -> Path:
        return self.runtime_root / "site-packages"

    @property
    def user_data_root(self) -> Path:
        return self.portable_root / "var" / "data_user"

    def recheck(self) -> None:
        """Detect path replacement between cache validation and application import."""
        for description, path, expected in self._identities:
            try:
                actual = _identity(Path(path))
            except OSError as exc:
                raise RuntimeError(f"Hybrid {description} is no longer accessible: {path}") from exc
            if actual != expected:
                raise RuntimeError(f"Hybrid {description} changed identity during activation: {path}")


def _make_activation(
    portable_root: Path, resource_root: Path, runtime_root: Path, archive_path: Path
) -> Activation:
    site_packages = _directory(runtime_root / "site-packages", "Hybrid site-packages")
    user_data = portable_root / "var" / "data_user"
    for description, path in (
        ("resource root", resource_root),
        ("runtime root", runtime_root),
        ("Python archive", archive_path),
    ):
        if _path_key(path) == _path_key(user_data) or user_data in path.parents:
            raise ValueError(f"Hybrid {description} must not be inside user data: {path}")
        if path == user_data or path in user_data.parents:
            raise ValueError(f"User data must not be inside the Hybrid {description}: {path}")
    paths = (
        ("portable root", portable_root),
        ("resource root", resource_root),
        ("runtime root", runtime_root),
        ("site-packages", site_packages),
        ("Python archive", archive_path),
    )
    return Activation(
        portable_root=portable_root,
        resource_root=resource_root,
        runtime_root=runtime_root,
        archive_path=archive_path,
        _identities=tuple((name, os.fspath(path), _identity(path)) for name, path in paths),
    )


def _prepend_environment_path(environment: MutableMapping[str, str], paths: Sequence[Path]) -> None:
    required = [os.fspath(path) for path in paths]
    required_keys = {_path_key(path) for path in paths}
    existing = [
        item
        for item in environment.get("PATH", "").split(os.pathsep)
        if item and os.path.normcase(os.path.abspath(item)) not in required_keys
    ]
    environment["PATH"] = os.pathsep.join([*required, *existing])


def _configure_dll_directories(paths: Sequence[Path]) -> None:
    if os.name != "nt":
        return
    for path in paths:
        key = _path_key(path)
        if key not in _DLL_DIRECTORY_HANDLES:
            _DLL_DIRECTORY_HANDLES[key] = os.add_dll_directory(os.fspath(path))


def _configure_process(activation: Activation, environment: MutableMapping[str, str]) -> None:
    archive = os.fspath(activation.archive_path)
    resource = os.fspath(activation.resource_root)
    runtime = os.fspath(activation.runtime_root)
    site_packages = activation.site_packages
    required_sys_path = [archive, resource, os.fspath(site_packages), runtime]
    required_keys = {_path_key(Path(path)) for path in required_sys_path}
    import sys

    sys.path[:] = [
        *required_sys_path,
        *(
            item
            for item in sys.path
            if not item or os.path.normcase(os.path.abspath(item)) not in required_keys
        ),
    ]
    sys.dont_write_bytecode = True
    dll_paths = [activation.runtime_root, activation.runtime_root / "DLLs", site_packages]
    dll_paths = [path for path in dll_paths if path.is_dir()]
    _configure_dll_directories(dll_paths)
    _prepend_environment_path(environment, dll_paths)
    environment.update(
        {
            _PORTABLE_ROOT_ENV: os.fspath(activation.portable_root),
            _RESOURCE_ROOT_ENV: resource,
            _RUNTIME_ROOT_ENV: runtime,
            _ARCHIVE_ENV: archive,
            "PURIPULY_HEART_NATIVE_PYTHON_EXECUTABLE": sys.executable,
            "PYTHONNOUSERSITE": "1",
            "PYTHONSAFEPATH": "1",
            "PYTHONDONTWRITEBYTECODE": "1",
            "PYTHONOPTIMIZE": "0",
            "PYTHONPATH": os.pathsep.join(required_sys_path),
        }
    )
    environment.setdefault("PURIPULY_HEART_NATIVE_HOST_EXECUTABLE", sys.executable)


def _install_reader(activation: Activation) -> None:
    from _puripuly_native_runtime import install

    install(
        os.fspath(activation.runtime_root),
        archive_path=os.fspath(activation.archive_path),
        dependency_root=os.fspath(activation.site_packages),
    )


def _anchor_user_data(portable_root: Path) -> None:
    """Compatibility shim until config.paths consumes PURIPULY_HEART_PORTABLE_ROOT itself."""
    paths = importlib.import_module(_PATHS_MODULE)
    paths.app_root = lambda: portable_root


def activate(
    *,
    portable_root=None,
    resource_root=None,
    runtime_root=None,
    archive_path=None,
    environment: MutableMapping[str, str] | None = None,
) -> Activation:
    """Configure and verify one Hybrid runtime without importing its application entry point."""
    environment = os.environ if environment is None else environment
    portable_root = portable_root or environment.get(_PORTABLE_ROOT_ENV)
    resource_root = resource_root or environment.get(_RESOURCE_ROOT_ENV)
    runtime_root = runtime_root or environment.get(_RUNTIME_ROOT_ENV)
    archive_path = archive_path or environment.get(_ARCHIVE_ENV)
    if archive_path is None and resource_root is not None:
        archive_path = Path(resource_root) / "python.zip"
    activation = _make_activation(
        _directory(portable_root, "Portable installation root"),
        _directory(resource_root, "Hybrid resource root"),
        _directory(runtime_root, "Hybrid runtime root"),
        _file(archive_path, "Hybrid Python archive"),
    )
    activation.recheck()
    _configure_process(activation, environment)
    _install_reader(activation)
    activation.recheck()
    _anchor_user_data(activation.portable_root)
    activation.recheck()
    return activation


def _run_entry_point(
    activation: Activation,
    module_name: str,
    application_argv: Sequence[str],
    *,
    import_only: bool = False,
) -> int:
    activation.recheck()
    module = importlib.import_module(module_name)
    activation.recheck()
    if import_only:
        return 0
    entry_point = getattr(module, "main", None)
    if not callable(entry_point):
        raise TypeError(f"Application entry point {module_name}.main is not callable")
    result = entry_point(list(application_argv))
    return 0 if result is None else int(result)


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="python -m portable_bootstrap")
    parser.add_argument("--portable-root")
    parser.add_argument("--resource-root")
    parser.add_argument("--runtime-root")
    parser.add_argument("--archive", dest="archive_path")
    parser.add_argument("--entry-module", default="puripuly_heart.main")
    parser.add_argument("--import-only", action="store_true")
    arguments, application_argv = parser.parse_known_args(argv)
    if application_argv and application_argv[0] == "--":
        application_argv = application_argv[1:]
    activation = activate(
        portable_root=arguments.portable_root,
        resource_root=arguments.resource_root,
        runtime_root=arguments.runtime_root,
        archive_path=arguments.archive_path,
    )
    return _run_entry_point(
        activation,
        arguments.entry_module,
        application_argv,
        import_only=arguments.import_only,
    )


if __name__ == "__main__":
    raise SystemExit(main())
