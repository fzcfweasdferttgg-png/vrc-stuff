import os

_runtime_root = os.environ.get("PURIPULY_HEART_NATIVE_RUNTIME_ROOT")
if _runtime_root is not None:
    try:
        from _puripuly_native_runtime import install

        _archive_path = os.environ.get("PURIPULY_HEART_PYTHON_ARCHIVE")
        if _archive_path is None:
            install(_runtime_root)
        else:
            install(_runtime_root, archive_path=_archive_path)
    except Exception as exc:
        raise SystemExit(f"native Python runtime activation failed: {exc}") from exc
