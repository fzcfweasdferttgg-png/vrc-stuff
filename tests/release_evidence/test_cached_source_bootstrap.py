from __future__ import annotations

import importlib.util
import os
import shutil
import sys
from pathlib import Path

import pytest

from tests.helpers.paths import REPO_ROOT

_HOST_ROOT = REPO_ROOT / "native" / "windows_host"
_SOURCE_PACKAGE = REPO_ROOT / "src" / "puripuly_heart"
_GENERATION_ID = "a" * 64
_TOUCHED_ENVIRONMENT = (
    "PATH",
    "PYTHONHOME",
    "PYTHONPATH",
    "PYTHONNOUSERSITE",
    "PYTHONSAFEPATH",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONOPTIMIZE",
    "PURIPULY_HEART_PORTABLE_ROOT",
    "PURIPULY_HEART_CACHED_PAYLOAD_ROOT",
    "PURIPULY_HEART_NATIVE_RESOURCE_ROOT",
    "PURIPULY_HEART_NATIVE_RUNTIME_ROOT",
    "PURIPULY_HEART_NATIVE_HOST_EXECUTABLE",
    "PURIPULY_HEART_NATIVE_PYTHON_EXECUTABLE",
    "PURIPULY_HEART_PYTHON_ARCHIVE",
)


def _stage_cached_source(tmp_path: Path):
    portable_root = tmp_path / "portable 한글 with spaces"
    generation = portable_root / "var" / "cache" / "portable_runtime" / _GENERATION_ID
    payload = generation / "payload"
    generation.mkdir(parents=True)
    (generation / "complete.pplcache").write_bytes(
        f"{_GENERATION_ID}\npython,disk\n".encode("ascii")
    )
    runtime = payload / "runtime" / "python"
    site_packages = runtime / "Lib" / "site-packages"
    package = payload / "src" / "puripuly_heart"
    native = payload / "native" / "build"
    prompts = payload / "docs" / "prompts"
    for directory in (runtime / "DLLs", site_packages, package / "config", native, prompts):
        directory.mkdir(parents=True, exist_ok=True)
    (portable_root / "start.exe").write_bytes(b"harmless fixture start executable")
    python = runtime / "python.exe"
    python.write_bytes(b"harmless fixture Python executable")
    (runtime / "pythonw.exe").write_bytes(b"harmless fixture windowed Python executable")
    (runtime / f"python{sys.version_info.major}{sys.version_info.minor}.zip").write_bytes(
        b"harmless fixture standard-library archive"
    )
    (site_packages / "_cached_source_dependency.py").write_text(
        "VALUE = 'cached site-packages'\n", encoding="utf-8"
    )
    (package / "__init__.py").write_text("", encoding="utf-8")
    (package / "config" / "__init__.py").write_text("", encoding="utf-8")
    shutil.copyfile(_SOURCE_PACKAGE / "config" / "paths.py", package / "config" / "paths.py")
    shutil.copyfile(_SOURCE_PACKAGE / "runtime_layout.py", package / "runtime_layout.py")
    data = package / "data"
    data.mkdir()
    (data / "fixture.txt").write_text("cached package resource", encoding="utf-8")
    (prompts / "fixture.txt").write_text("cached prompt resource", encoding="utf-8")
    (native / "native.bin").write_bytes(b"cached native resource")
    marker = tmp_path / "entry-executed"
    (package / "main.py").write_text(
        "from pathlib import Path\n"
        "import _cached_source_dependency as dependency\n"
        "from puripuly_heart.runtime_layout import current_runtime_layout\n"
        "DEPENDENCY = dependency.VALUE\n"
        "LAYOUT = current_runtime_layout()\n"
        "def main(argv):\n"
        "    assert argv == ['--harmless-fixture-argument']\n"
        f"    Path({str(marker)!r}).write_text('called', encoding='utf-8')\n"
        "    return 37\n",
        encoding="utf-8",
    )
    return portable_root, payload, python, marker


@pytest.fixture
def bootstrap(monkeypatch):
    module_name = "_cached_source_bootstrap_under_test"
    spec = importlib.util.spec_from_file_location(
        module_name, _HOST_ROOT / "cached_source_bootstrap.py"
    )
    module = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, module_name, module)
    monkeypatch.syspath_prepend(str(_HOST_ROOT))
    spec.loader.exec_module(module)
    monkeypatch.setattr(sys, "path", list(sys.path))
    monkeypatch.setattr(sys, "dont_write_bytecode", sys.dont_write_bytecode)
    saved_application_modules = {
        name: value
        for name, value in tuple(sys.modules.items())
        if name == "puripuly_heart" or name.startswith("puripuly_heart.")
    }
    for name in saved_application_modules:
        monkeypatch.delitem(sys.modules, name)
    monkeypatch.delitem(sys.modules, "_cached_source_dependency", raising=False)
    saved_environment = {name: os.environ.get(name) for name in _TOUCHED_ENVIRONMENT}
    for name in (
        "PURIPULY_HEART_CACHED_PAYLOAD_ROOT",
        "PURIPULY_HEART_NATIVE_RESOURCE_ROOT",
        "PURIPULY_HEART_NATIVE_RUNTIME_ROOT",
        "PURIPULY_HEART_PYTHON_ARCHIVE",
    ):
        monkeypatch.delenv(name, raising=False)
    try:
        yield module
    finally:
        for name in tuple(sys.modules):
            if name == "puripuly_heart" or name.startswith("puripuly_heart."):
                sys.modules.pop(name, None)
        sys.modules.update(saved_application_modules)
        sys.modules.pop("_cached_source_dependency", None)
        for name, value in saved_environment.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value


def _activate(module, staged, monkeypatch):
    portable_root, payload, python, _ = staged
    monkeypatch.setattr(sys, "executable", str(python))
    return module.activate(portable_root=portable_root, cache_payload_root=payload)


def test_import_only_activates_cached_source_without_application_zip_or_main_call(
    tmp_path, monkeypatch, bootstrap
):
    monkeypatch.setattr(sys, "dont_write_bytecode", False)
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, _, marker = staged

    activation = _activate(bootstrap, staged, monkeypatch)
    result = bootstrap.run(activation, import_only=True)

    assert sys.dont_write_bytecode is True
    assert result == 0
    assert not marker.exists()
    assert activation.generation_id == _GENERATION_ID
    assert activation.user_data_root == portable_root.resolve() / "var" / "data_user"
    assert not activation.user_data_root.exists()
    assert sys.path[:2] == [str(activation.source_root), str(activation.site_packages)]
    assert os.environ["PURIPULY_HEART_PORTABLE_ROOT"] == str(portable_root.resolve())
    assert os.environ["PURIPULY_HEART_CACHED_PAYLOAD_ROOT"] == str(payload.resolve())
    assert os.environ["PYTHONHOME"] == str(activation.runtime_root)
    assert os.environ["PYTHONPATH"].split(os.pathsep) == sys.path[:2]
    for name in (
        "PURIPULY_HEART_NATIVE_RESOURCE_ROOT",
        "PURIPULY_HEART_NATIVE_RUNTIME_ROOT",
        "PURIPULY_HEART_PYTHON_ARCHIVE",
    ):
        assert name not in os.environ

    paths = sys.modules["puripuly_heart.config.paths"]
    entry = sys.modules["puripuly_heart.main"]
    assert paths.app_root() == portable_root.resolve()
    assert paths.user_config_dir() == activation.user_data_root
    assert entry.DEPENDENCY == "cached site-packages"
    assert entry.LAYOUT.host_kind == "source"
    assert entry.LAYOUT.app_resource_root == payload.resolve()
    assert entry.LAYOUT.native_runtime_root == activation.native_root
    assert entry.LAYOUT.user_data_root == activation.user_data_root
    assert entry.LAYOUT.resource("prompts") == activation.prompts_root
    assert entry.LAYOUT.package_resource("data", "fixture.txt").read_text(
        encoding="utf-8"
    ) == "cached package resource"
    assert not list(tmp_path.rglob("python.zip"))
    assert not list(tmp_path.rglob("*.pyc"))


def test_command_runs_cached_main_only_after_validation(tmp_path, monkeypatch, bootstrap):
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, python, marker = staged
    monkeypatch.setattr(sys, "executable", str(python))

    result = bootstrap.main(
        [
            "--portable-root",
            str(portable_root),
            "--cache-payload-root",
            str(payload),
            "--",
            "--harmless-fixture-argument",
        ]
    )

    assert result == 37
    assert marker.read_text(encoding="utf-8") == "called"
    assert Path(sys.modules["puripuly_heart.main"].__file__).is_relative_to(
        payload.resolve() / "src"
    )


def test_command_import_only_does_not_pass_arguments_to_main(tmp_path, monkeypatch, bootstrap):
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, python, marker = staged
    monkeypatch.setattr(sys, "executable", str(python))

    result = bootstrap.main(
        [
            "--portable-root",
            str(portable_root),
            "--cache-payload-root",
            str(payload),
            "--import-only",
        ]
    )

    assert result == 0
    assert not marker.exists()


def test_archive_native_environment_is_cleared_before_cached_import(
    tmp_path, monkeypatch, bootstrap
):
    staged = _stage_cached_source(tmp_path)
    monkeypatch.setenv("PURIPULY_HEART_NATIVE_RESOURCE_ROOT", str(tmp_path / "wrong"))
    monkeypatch.setenv("PURIPULY_HEART_NATIVE_RUNTIME_ROOT", str(tmp_path / "wrong"))
    monkeypatch.setenv("PURIPULY_HEART_PYTHON_ARCHIVE", str(tmp_path / "python.zip"))
    activation = _activate(bootstrap, staged, monkeypatch)

    bootstrap.run(activation, import_only=True)

    entry = sys.modules["puripuly_heart.main"]
    assert entry.LAYOUT.host_kind == "source"
    assert entry.LAYOUT.app_resource_root == activation.cache_payload_root


def test_completion_identity_must_match_generation(tmp_path, monkeypatch, bootstrap):
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, python, _ = staged
    monkeypatch.setattr(sys, "executable", str(python))
    (payload.parent / "complete.pplcache").write_bytes(b"wrong-generation\npython,disk\n")

    with pytest.raises(ValueError, match="completion identity does not match"):
        bootstrap.activate(portable_root=portable_root, cache_payload_root=payload)

    assert "puripuly_heart.config.paths" not in sys.modules
    assert not (portable_root / "var" / "data_user").exists()


def test_payload_must_belong_to_explicit_portable_generation_cache(
    tmp_path, monkeypatch, bootstrap
):
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, python, _ = staged
    monkeypatch.setattr(sys, "executable", str(python))
    other_root = tmp_path / "other-portable"
    other_root.mkdir()

    with pytest.raises(ValueError, match="must be.*portable_runtime"):
        bootstrap.activate(portable_root=other_root, cache_payload_root=payload)

    assert "puripuly_heart.config.paths" not in sys.modules
    assert not (other_root / "var" / "data_user").exists()


def test_windowed_cached_python_is_accepted(tmp_path, monkeypatch, bootstrap):
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, python, marker = staged
    windowed_python = python.with_name("pythonw.exe")
    monkeypatch.setattr(sys, "executable", str(windowed_python))

    activation = bootstrap.activate(
        portable_root=portable_root, cache_payload_root=payload
    )
    result = bootstrap.run(activation, import_only=True)

    assert result == 0
    assert activation.python_executable == windowed_python.resolve()
    assert os.environ["PURIPULY_HEART_NATIVE_PYTHON_EXECUTABLE"] == str(
        windowed_python.resolve()
    )
    assert not marker.exists()


def test_activation_requires_running_cached_python(tmp_path, monkeypatch, bootstrap):
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, _, _ = staged
    wrong_python = tmp_path / "wrong-python.exe"
    wrong_python.write_bytes(b"wrong interpreter")
    monkeypatch.setattr(sys, "executable", str(wrong_python))

    with pytest.raises(ValueError, match="must run with"):
        bootstrap.activate(portable_root=portable_root, cache_payload_root=payload)

    assert "puripuly_heart.main" not in sys.modules


@pytest.mark.parametrize(
    "relative",
    [
        "src/puripuly_heart/main.py",
        "native/build",
        "runtime/python/Lib/site-packages",
        "docs/prompts",
    ],
)
def test_incomplete_cache_is_rejected_before_application_import(
    tmp_path, monkeypatch, bootstrap, relative
):
    staged = _stage_cached_source(tmp_path)
    portable_root, payload, python, _ = staged
    monkeypatch.setattr(sys, "executable", str(python))
    target = payload / relative
    if target.is_dir():
        shutil.rmtree(target)
    else:
        target.unlink()

    with pytest.raises((ValueError, OSError)):
        bootstrap.activate(portable_root=portable_root, cache_payload_root=payload)

    assert "puripuly_heart.main" not in sys.modules


def test_recheck_rejects_replaced_cached_entry(tmp_path, monkeypatch, bootstrap):
    staged = _stage_cached_source(tmp_path)
    activation = _activate(bootstrap, staged, monkeypatch)
    replacement = activation.source_root / "puripuly_heart" / "main.replacement"
    replacement.write_text("replacement", encoding="utf-8")
    os.replace(replacement, activation.source_root / "puripuly_heart" / "main.py")

    with pytest.raises(RuntimeError, match="entry module changed identity"):
        bootstrap.run(activation, import_only=True)

    assert "puripuly_heart.main" not in sys.modules
