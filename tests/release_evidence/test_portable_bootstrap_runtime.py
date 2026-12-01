from __future__ import annotations

import importlib
import importlib.util
import marshal
import os
import subprocess
import sys
import zipfile
from pathlib import Path

import pytest

from tests.helpers.paths import REPO_ROOT

_HOST_ROOT = REPO_ROOT / "native" / "windows_host"
_PATHS_MODULE = "_portable_bootstrap_test_paths"
_ENTRY_MODULE = "_portable_bootstrap_test_entry"
_DEPENDENCY_MODULE = "_portable_bootstrap_test_dependency"
_TOUCHED_ENVIRONMENT = (
    "PATH",
    "PYTHONPATH",
    "PYTHONNOUSERSITE",
    "PYTHONSAFEPATH",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONOPTIMIZE",
    "PURIPULY_HEART_PORTABLE_ROOT",
    "PURIPULY_HEART_NATIVE_RESOURCE_ROOT",
    "PURIPULY_HEART_NATIVE_RUNTIME_ROOT",
    "PURIPULY_HEART_NATIVE_HOST_EXECUTABLE",
    "PURIPULY_HEART_NATIVE_PYTHON_EXECUTABLE",
    "PURIPULY_HEART_PYTHON_ARCHIVE",
)


def _bytecode(source: str, filename: str) -> bytes:
    code = compile(source, filename, "exec")
    return importlib.util.MAGIC_NUMBER + b"\x01\x00\x00\x00" + bytes(8) + marshal.dumps(code)


def _stage_runtime(tmp_path: Path, *, separate_archive: bool = False):
    portable_root = tmp_path / "portable 한글 with spaces"
    cache_root = portable_root / "var" / "cache" / "portable-runtime" / "generation-test"
    resource_root = cache_root / "resources"
    runtime_root = cache_root / "runtime"
    site_packages = runtime_root / "site-packages"
    archive_path = (
        cache_root / "materialized" / "application.zip"
        if separate_archive
        else resource_root / "python.zip"
    )
    site_packages.mkdir(parents=True)
    archive_path.parent.mkdir(parents=True)
    resource_root.mkdir(parents=True, exist_ok=True)

    paths_source = (
        "from pathlib import Path\n"
        "def app_root():\n"
        "    return Path(__file__).resolve().parents[2]\n"
        "def user_config_dir():\n"
        "    return app_root() / 'var' / 'data_user'\n"
    )
    dependency_source = "VALUE = 'loaded through indexed ZIP/PYC reader'\n"
    entry_source = (
        f"import {_DEPENDENCY_MODULE} as dependency\n"
        "def main(argv):\n"
        "    assert argv == ['--harmless-fixture-argument']\n"
        "    assert dependency.VALUE == 'loaded through indexed ZIP/PYC reader'\n"
        "    return 37\n"
    )
    with zipfile.ZipFile(archive_path, "w") as archive:
        archive.writestr(
            f"{_PATHS_MODULE}.pyc", _bytecode(paths_source, f"{_PATHS_MODULE}.py")
        )
        archive.writestr(
            f"{_ENTRY_MODULE}.pyc", _bytecode(entry_source, f"{_ENTRY_MODULE}.py")
        )
        archive.writestr(
            f"_native_dependencies/{_DEPENDENCY_MODULE}.pyc",
            _bytecode(dependency_source, f"site-packages/{_DEPENDENCY_MODULE}.py"),
        )
        archive.writestr(
            "_native_dependencies.index",
            marshal.dumps(
                {
                    "version": 1,
                    "modules": {_DEPENDENCY_MODULE: f"{_DEPENDENCY_MODULE}.py"},
                }
            ),
        )
        archive.write(_HOST_ROOT / "sitecustomize.py", "sitecustomize.py")
        archive.write(
            _HOST_ROOT / "_puripuly_native_runtime.py", "_puripuly_native_runtime.py"
        )
    return portable_root, resource_root, runtime_root, archive_path


@pytest.fixture
def bootstrap(monkeypatch):
    module_name = "_portable_bootstrap_under_test"
    spec = importlib.util.spec_from_file_location(
        module_name, _HOST_ROOT / "portable_bootstrap.py"
    )
    module = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, module_name, module)
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "_PATHS_MODULE", _PATHS_MODULE)
    monkeypatch.setattr(sys, "path", list(sys.path))
    monkeypatch.setattr(sys, "dont_write_bytecode", sys.dont_write_bytecode)
    monkeypatch.setattr(sys, "meta_path", list(sys.meta_path))
    monkeypatch.syspath_prepend(str(_HOST_ROOT))
    for name in (_PATHS_MODULE, _ENTRY_MODULE, _DEPENDENCY_MODULE):
        monkeypatch.delitem(sys.modules, name, raising=False)
    saved_environment = {name: os.environ.get(name) for name in _TOUCHED_ENVIRONMENT}
    for name in (
        "PURIPULY_HEART_PORTABLE_ROOT",
        "PURIPULY_HEART_NATIVE_RESOURCE_ROOT",
        "PURIPULY_HEART_NATIVE_RUNTIME_ROOT",
        "PURIPULY_HEART_PYTHON_ARCHIVE",
    ):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.delitem(sys.modules, "_puripuly_native_runtime", raising=False)
    try:
        yield module
    finally:
        for name in (
            _PATHS_MODULE,
            _ENTRY_MODULE,
            _DEPENDENCY_MODULE,
            "_puripuly_native_runtime",
        ):
            sys.modules.pop(name, None)
        for name, value in saved_environment.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value


def _activate(module, staged):
    portable_root, resource_root, runtime_root, archive_path = staged
    return module.activate(
        portable_root=portable_root,
        resource_root=resource_root,
        runtime_root=runtime_root,
        archive_path=archive_path,
    )


def test_activation_uses_explicit_roots_and_anchors_user_data(tmp_path, monkeypatch, bootstrap):
    monkeypatch.setattr(sys, "dont_write_bytecode", False)
    staged = _stage_runtime(tmp_path, separate_archive=True)
    portable_root, resource_root, runtime_root, archive_path = staged

    activation = _activate(bootstrap, staged)

    assert sys.dont_write_bytecode is True
    assert activation.portable_root == portable_root.resolve()
    assert activation.resource_root == resource_root.resolve()
    assert activation.runtime_root == runtime_root.resolve()
    assert activation.archive_path == archive_path.resolve()
    assert sys.path[:3] == [
        str(archive_path.resolve()),
        str(resource_root.resolve()),
        str(activation.site_packages),
    ]
    assert sys.path[3] == str(runtime_root.resolve())
    assert os.environ["PURIPULY_HEART_PORTABLE_ROOT"] == str(portable_root.resolve())
    assert os.environ["PURIPULY_HEART_NATIVE_RESOURCE_ROOT"] == str(resource_root.resolve())
    assert os.environ["PURIPULY_HEART_NATIVE_RUNTIME_ROOT"] == str(runtime_root.resolve())
    assert os.environ["PURIPULY_HEART_PYTHON_ARCHIVE"] == str(archive_path.resolve())
    assert _ENTRY_MODULE not in sys.modules
    paths = sys.modules[_PATHS_MODULE]
    assert archive_path.resolve() in Path(paths.__file__).parents
    assert paths.user_config_dir() == portable_root.resolve() / "var" / "data_user"
    assert activation.user_data_root == paths.user_config_dir()
    assert runtime_root.resolve() not in paths.user_config_dir().parents
    activation.recheck()
    assert not list(tmp_path.rglob("*.py"))


def test_activation_accepts_environment_roots(tmp_path, monkeypatch, bootstrap):
    staged = _stage_runtime(tmp_path)
    portable_root, resource_root, runtime_root, archive_path = staged
    monkeypatch.setenv("PURIPULY_HEART_PORTABLE_ROOT", str(portable_root))
    monkeypatch.setenv("PURIPULY_HEART_NATIVE_RESOURCE_ROOT", str(resource_root))
    monkeypatch.setenv("PURIPULY_HEART_NATIVE_RUNTIME_ROOT", str(runtime_root))
    monkeypatch.setenv("PURIPULY_HEART_PYTHON_ARCHIVE", str(archive_path))

    activation = bootstrap.activate()

    assert activation.archive_path == archive_path.resolve()
    assert sys.modules[_PATHS_MODULE].user_config_dir() == activation.user_data_root


def test_main_activates_reader_before_importing_entry_point(tmp_path, bootstrap):
    staged = _stage_runtime(tmp_path)
    portable_root, resource_root, runtime_root, archive_path = staged

    result = bootstrap.main(
        [
            "--portable-root",
            str(portable_root),
            "--resource-root",
            str(resource_root),
            "--runtime-root",
            str(runtime_root),
            "--archive",
            str(archive_path),
            "--entry-module",
            _ENTRY_MODULE,
            "--",
            "--harmless-fixture-argument",
        ]
    )

    assert result == 37
    assert _ENTRY_MODULE in sys.modules
    assert _DEPENDENCY_MODULE in sys.modules


def test_command_import_only_imports_entry_without_calling_main(tmp_path, bootstrap):
    staged = _stage_runtime(tmp_path)
    portable_root, resource_root, runtime_root, archive_path = staged

    result = bootstrap.main(
        [
            "--portable-root",
            str(portable_root),
            "--resource-root",
            str(resource_root),
            "--runtime-root",
            str(runtime_root),
            "--archive",
            str(archive_path),
            "--entry-module",
            _ENTRY_MODULE,
            "--import-only",
        ]
    )

    assert result == 0
    assert _ENTRY_MODULE in sys.modules
    assert _DEPENDENCY_MODULE in sys.modules


def test_sitecustomize_auto_install_and_explicit_activation_are_idempotent(
    tmp_path, monkeypatch, bootstrap
):
    staged = _stage_runtime(tmp_path)
    portable_root, resource_root, runtime_root, archive_path = staged
    monkeypatch.setenv("PURIPULY_HEART_NATIVE_RESOURCE_ROOT", str(resource_root))
    monkeypatch.setenv("PURIPULY_HEART_NATIVE_RUNTIME_ROOT", str(runtime_root))
    monkeypatch.setenv("PURIPULY_HEART_PYTHON_ARCHIVE", str(archive_path))
    monkeypatch.syspath_prepend(str(archive_path))
    monkeypatch.delitem(sys.modules, "sitecustomize", raising=False)

    importlib.import_module("sitecustomize")
    runtime = sys.modules["_puripuly_native_runtime"]
    assert sum(isinstance(finder, runtime._DependencyFinder) for finder in sys.meta_path) == 1
    activation = bootstrap.activate(portable_root=portable_root)

    assert activation.archive_path == archive_path.resolve()
    assert sum(isinstance(finder, runtime._DependencyFinder) for finder in sys.meta_path) == 1


def test_recheck_rejects_replaced_archive(tmp_path, bootstrap):
    staged = _stage_runtime(tmp_path)
    activation = _activate(bootstrap, staged)
    replacement = activation.archive_path.with_suffix(".replacement")
    replacement.write_bytes(b"replacement")
    os.replace(replacement, activation.archive_path)

    with pytest.raises(RuntimeError, match="Python archive changed identity"):
        activation.recheck()


def test_user_data_cannot_contain_runtime_cache(tmp_path, bootstrap):
    staged = _stage_runtime(tmp_path)
    portable_root, resource_root, runtime_root, archive_path = staged
    user_data = portable_root / "var" / "data_user"

    bad_runtime = user_data / "runtime"
    (bad_runtime / "site-packages").mkdir(parents=True)
    with pytest.raises(ValueError, match="must not be inside user data"):
        bootstrap._make_activation(
            portable_root.resolve(),
            resource_root.resolve(),
            bad_runtime.resolve(),
            archive_path.resolve(),
        )

    assert not (user_data / "settings.json").exists()


@pytest.mark.parametrize("separate_archive", [False, True])
def test_real_sitecustomize_activates_child_python(
    tmp_path, bootstrap, separate_archive
):
    staged = _stage_runtime(tmp_path, separate_archive=separate_archive)
    activation = _activate(bootstrap, staged)
    child_code = (
        "import importlib; "
        f"module = importlib.import_module({_DEPENDENCY_MODULE!r}); "
        "assert module.VALUE == 'loaded through indexed ZIP/PYC reader'; "
        "print('child-hybrid-ok')"
    )

    child = subprocess.run(
        [sys.executable, "-c", child_code],
        env=os.environ.copy(),
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=15,
        check=False,
    )

    assert child.returncode == 0, f"stdout={child.stdout!r}\nstderr={child.stderr!r}"
    assert child.stdout.strip() == "child-hybrid-ok"
    assert activation.archive_path == staged[3].resolve()
