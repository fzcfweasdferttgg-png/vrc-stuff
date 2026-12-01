from __future__ import annotations

import ctypes
import hashlib
import json
import os
import shutil
import stat
import subprocess
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXECUTABLE = ROOT / "var" / "cache" / "portable_lzham" / "build" / "portable_archive.exe"
TEST_CACHE = ROOT / "var" / "cache" / "portable_lzham" / "tests-state"


def file_snapshot(root: Path):
    return {str(path.relative_to(root)): hashlib.sha256(path.read_bytes()).hexdigest()
            for path in root.rglob("*") if path.is_file()}


def mutex_name(root: Path):
    canonical = str(root).replace("/", "\\").upper()
    return r"Local\PPLPAK02-State-" + hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def current_dir_name(packs: Path) -> str:
    return (packs / "current").read_text(encoding="ascii").strip()


def current_generation(packs: Path) -> str:
    manifest = packs / "generations" / current_dir_name(packs) / "generation.pplm"
    return hashlib.sha256(manifest.read_bytes()).hexdigest()


class NativeFixtureStateTests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"build portable_lzham first: {EXECUTABLE}")
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="case-", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        self.payload = self.fixture / "payload"
        for directory in ("runtime/python", "native/build", "docs/prompts", "src"):
            (self.payload / directory).mkdir(parents=True, exist_ok=True)
        (self.payload / "runtime/python/base.txt").write_bytes(b"python runtime\n")
        (self.payload / "native/build/native.bin").write_bytes(b"native\x00payload\n")
        (self.payload / "docs/prompts/prompt.txt").write_bytes(b"prompt\n")
        (self.payload / "src/app.py").write_bytes(b"print('one')\n")
        (self.payload / "empty.bin").write_bytes(b"")
        user = self.fixture / "var/data_user"
        user.mkdir(parents=True)
        (user / "canary.bin").write_bytes(b"user-data-must-survive\x00\x01")
        self.canary = hashlib.sha256((user / "canary.bin").read_bytes()).hexdigest()
        file_list = self.fixture / "files.zlist"
        file_list.write_bytes(b"\0".join((
            b"runtime/python/base.txt", b"native/build/native.bin", b"docs/prompts/prompt.txt",
            b"src/app.py", b"empty.bin")) + b"\0")
        result = self.run_tool("pack02", str(self.payload), str(file_list), str(self.fixture / "packs"))
        self.assertEqual(result.returncode, 0, result.stderr)
        state = self.fixture / "var/state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "mode").write_bytes(b"development")
        file_list.unlink()

    def tearDown(self):
        self.temporary.cleanup()

    def run_tool(self, *arguments, timeout=30):
        return subprocess.run([str(EXECUTABLE), *arguments], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout, check=False)

    def state(self, verify=False):
        result = self.run_tool("verify" if verify else "status", str(self.fixture), "--json")
        try:
            document = json.loads(result.stdout)
        except Exception:
            self.fail(f"invalid JSON: {result.stdout!r}; stderr={result.stderr!r}")
        return result, document

    def assert_canary(self):
        actual = hashlib.sha256((self.fixture / "var/data_user/canary.bin").read_bytes()).hexdigest()
        self.assertEqual(actual, self.canary)

    def test_status_verify_are_read_only_and_versioned(self):
        before = file_snapshot(self.fixture)
        result, status = self.state()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["schema"], "pplstate-status-v1")
        self.assertEqual(status["command"], "status")
        self.assertEqual(status["selected_mode"], "development")
        self.assertEqual(status["observed_state"], "development")
        self.assertTrue(status["can_launch"])
        self.assertIs(status["dirty"], False)
        self.assertIsNone(status["cache_generation"])
        self.assertEqual(status["pack_health"]["sources"], "structurally-ok")
        self.assertEqual(status["operation"]["state"], "idle")
        result, verified = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(verified["command"], "verify")
        self.assertEqual(verified["pack_health"]["sources"], "verified")
        self.assertEqual(verified["payload_health"]["sources"], "verified")
        self.assertEqual(file_snapshot(self.fixture), before)
        self.assert_canary()

    def test_development_ready_hybrid_unpacked_and_confirmation(self):
        result = self.run_tool("transition", str(self.fixture), "ready", "--fixture")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.payload.exists())
        result = self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, ready = self.state()
        self.assertEqual(ready["observed_state"], "ready")
        self.assertFalse(ready["can_launch"])
        self.assertFalse(self.payload.exists())
        self.assertTrue((self.fixture / "packs/current").exists())
        self.assert_canary()

        result = self.run_tool("transition", str(self.fixture), "hybrid", "--fixture")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, hybrid = self.state(verify=True)
        self.assertEqual(hybrid["observed_state"], "hybrid")
        self.assertTrue(hybrid["can_launch"])
        self.assertEqual(hybrid["cache_generation"], hybrid["generation_id"])
        self.assertEqual(hybrid["cache_health"]["python"], "verified")
        self.assertEqual(hybrid["cache_health"]["disk"], "verified")
        self.assertEqual(hybrid["cache_health"]["sources"], "not-required")
        self.assertFalse((self.fixture / "payload").exists())
        self.assertTrue((self.fixture / "packs/current").exists())
        self.assert_canary()

        result = self.run_tool("transition", str(self.fixture), "unpacked", "--fixture")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, unpacked = self.state(verify=True)
        self.assertEqual(unpacked["observed_state"], "unpacked")
        self.assertTrue(unpacked["can_launch"])
        self.assertTrue((self.fixture / "payload/src/app.py").exists())
        self.assertTrue((self.fixture / "packs/current").exists())
        self.assert_canary()

    def test_dirty_development_is_not_deleted(self):
        (self.payload / "src/app.py").write_bytes(b"print('two')\n")
        result, status = self.state()
        self.assertEqual(result.returncode, 2)
        self.assertTrue(status["dirty"])
        self.assertIn("DEVELOPMENT_DIRTY", status["issue_codes"])
        result = self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue((self.payload / "src/app.py").exists())
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        _, interrupted = self.state()
        self.assertEqual(interrupted["operation"]["state"], "interrupted")
        self.assertIn("TRANSITION_INTERRUPTED", interrupted["issue_codes"])
        self.assert_canary()

    def test_missing_volume_is_reported_by_status_and_verify(self):
        generation = current_generation(self.fixture / "packs")
        volume = self.fixture / "packs/generations" / current_dir_name(self.fixture / "packs") / "python/v000000.pplv"
        volume.unlink()
        for verify in (False, True):
            result, document = self.state(verify=verify)
            self.assertEqual(result.returncode, 2)
            self.assertIn("PACK_INVALID", document["issue_codes"])
            self.assertEqual(document["pack_health"]["python"], "invalid")
        self.assertTrue((self.payload / "src/app.py").exists())
        self.assert_canary()

    def test_mixed_generation_cache_fails_closed(self):
        self.assertEqual(self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes").returncode, 0)
        self.assertEqual(self.run_tool("transition", str(self.fixture), "hybrid", "--fixture").returncode, 0)
        generation = current_generation(self.fixture / "packs")
        complete = self.fixture / "var/cache/portable_runtime" / generation / "complete.pplcache"
        complete.write_bytes(b"0" * 64 + b"\npython,disk\n")
        result, status = self.state()
        self.assertEqual(result.returncode, 2)
        self.assertEqual(status["observed_state"], "mixed-generation")
        self.assertFalse(status["can_launch"])
        self.assertIn("CACHE_GENERATION_MISMATCH", status["issue_codes"])
        self.assert_canary()

    def test_interrupted_journal_requires_attention_and_preserves_state(self):
        journal = self.fixture / "var/state/transition.json"
        journal.write_bytes(b"{\"schema\":\"pplstate-journal-v1\",\"phase\":\"interrupted\"}\n")
        result, status = self.state()
        self.assertEqual(result.returncode, 2)
        self.assertEqual(status["operation"]["state"], "interrupted")
        self.assertTrue(status["recovery"]["required"])
        result = self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("TRANSITION_INTERRUPTED", result.stderr)
        self.assertTrue(self.payload.exists())
        self.assertEqual(journal.read_bytes(), b"{\"schema\":\"pplstate-journal-v1\",\"phase\":\"interrupted\"}\n")
        self.assert_canary()

    def test_os_lock_rejects_concurrent_transition(self):
        name = mutex_name(self.fixture)
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_bool, ctypes.c_wchar_p]
        kernel32.CreateMutexW.restype = ctypes.c_void_p
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
        kernel32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint]
        kernel32.ReleaseMutex.argtypes = [ctypes.c_void_p]
        handle = kernel32.CreateMutexW(None, False, name)
        self.assertEqual(kernel32.WaitForSingleObject(handle, 0), 0)
        self.assertTrue(handle)
        try:
            result = self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("FIXTURE_LOCKED", result.stderr)
            self.assertTrue(self.payload.exists())
            self.assertFalse((self.fixture / "var/state/transition.json").exists())
        finally:
            kernel32.ReleaseMutex(handle)
            kernel32.CloseHandle(handle)
        self.assert_canary()
    def test_existing_cache_marker_is_validated_before_reuse(self):
        self.assertEqual(self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes").returncode, 0)
        self.assertEqual(self.run_tool("transition", str(self.fixture), "hybrid", "--fixture").returncode, 0)
        generation = current_generation(self.fixture / "packs")
        complete = self.fixture / "var/cache/portable_runtime" / generation / "complete.pplcache"
        complete.write_bytes(b"0" * 64 + b"\npython,disk\n")
        (self.fixture / "var/state/mode").write_bytes(b"ready")
        result = self.run_tool("transition", str(self.fixture), "hybrid", "--fixture")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CACHE_GENERATION_MISMATCH", result.stderr)
        self.assertNotIn("transition=PASS", result.stdout)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        _, status = self.state()
        self.assertIn("CACHE_GENERATION_MISMATCH", status["issue_codes"])
        self.assertEqual(status["observed_state"], "mixed-generation")
        self.assert_canary()

    def test_missing_cache_marker_returns_structured_json(self):
        self.assertEqual(self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes").returncode, 0)
        self.assertEqual(self.run_tool("transition", str(self.fixture), "hybrid", "--fixture").returncode, 0)
        generation = current_generation(self.fixture / "packs")
        complete = self.fixture / "var/cache/portable_runtime" / generation / "complete.pplcache"
        complete.unlink()
        for verify in (False, True):
            result, document = self.state(verify=verify)
            self.assertEqual(result.returncode, 2)
            self.assertEqual(document["schema"], "pplstate-status-v1")
            self.assertIn("CACHE_INVALID", document["issue_codes"])
            self.assertEqual(document["cache_health"]["python"], "invalid")
            self.assertFalse(document["can_launch"])
            self.assertEqual(document["observed_state"], "incomplete")
        self.assert_canary()

    def test_empty_manifestless_payload_is_not_launchable(self):
        ordinary = self.fixture / "ordinary-empty"
        (ordinary / "payload").mkdir(parents=True)
        result = self.run_tool("status", str(ordinary), "--json")
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["schema"], "pplstate-status-v1")
        self.assertEqual(document["selected_mode"], "ordinary")
        self.assertEqual(document["observed_state"], "incomplete")
        self.assertFalse(document["can_launch"])
        self.assertIn("PAYLOAD_INCOMPLETE", document["issue_codes"])

    def test_case_alias_uses_same_os_mutex(self):
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_bool, ctypes.c_wchar_p]
        kernel32.CreateMutexW.restype = ctypes.c_void_p
        kernel32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint]
        kernel32.ReleaseMutex.argtypes = [ctypes.c_void_p]
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
        handle = kernel32.CreateMutexW(None, False, mutex_name(self.fixture))
        self.assertTrue(handle)
        self.assertEqual(kernel32.WaitForSingleObject(handle, 0), 0)
        try:
            alias = str(self.fixture).upper()
            result = self.run_tool("transition", alias, "ready", "--fixture", "--yes")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("FIXTURE_LOCKED", result.stderr)
            self.assertTrue(self.payload.exists())
        finally:
            kernel32.ReleaseMutex(handle)
            kernel32.CloseHandle(handle)
        self.assert_canary()

    def test_journal_removal_failure_never_reports_pass(self):
        journal = self.fixture / "var/state/transition.json"
        interfered = threading.Event()

        def make_journal_read_only():
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline and not interfered.is_set():
                try:
                    if journal.exists() and b'"phase":"verified"' in journal.read_bytes():
                        os.chmod(journal, stat.S_IREAD)
                        interfered.set()
                        return
                except OSError:
                    pass
                time.sleep(0.001)

        thread = threading.Thread(target=make_journal_read_only)
        thread.start()
        result = self.run_tool("transition", str(self.fixture), "ready", "--fixture", "--yes")
        thread.join(timeout=20)
        self.assertTrue(interfered.is_set(), "did not reach journal-removal failure injection")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("TRANSITION_JOURNAL_REMOVE_FAILED", result.stderr)
        self.assertNotIn("transition=PASS", result.stdout)
        self.assertTrue(journal.exists())
        _, status = self.state()
        self.assertEqual(status["operation"]["state"], "interrupted")
        self.assertIn("TRANSITION_INTERRUPTED", status["issue_codes"])
        os.chmod(journal, stat.S_IREAD | stat.S_IWRITE)
        self.assert_canary()


if __name__ == "__main__":
    unittest.main(verbosity=2)
