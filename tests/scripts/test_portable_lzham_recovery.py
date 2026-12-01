from __future__ import annotations

import hashlib
import json
import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXECUTABLE = ROOT / "var" / "cache" / "portable_lzham" / "build" / "portable_archive.exe"
TEST_CACHE = ROOT / "var" / "cache" / "portable_lzham" / "tests-recovery"


class StandardRecoveryTests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"build portable_lzham first: {EXECUTABLE}")
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="case-", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        for directory in ("runtime/python", "native/build", "docs/prompts", "src", "tools"):
            (self.fixture / directory).mkdir(parents=True, exist_ok=True)
        self.files = {
            "runtime/python/base.txt": b"python runtime\n",
            "runtime/python/python.exe": b"fixture-python-exe",
            "runtime/python/pythonw.exe": b"fixture-pythonw-exe",
            "runtime/python/python314.dll": b"fixture-python314-dll",
            "runtime/python/python3.dll": b"fixture-python3-dll",
            "runtime/python/vcruntime140.dll": b"fixture-vcruntime140",
            "runtime/python/vcruntime140_1.dll": b"fixture-vcruntime140-1",
            "runtime/python/python314.zip": b"fixture-python314-zip",
            "runtime/python/python314._pth": b"python314.zip\n",
            "runtime/python/cached_source_bootstrap.py": b"# fixture cached-source bootstrap\n",
            "runtime/python/portable_bootstrap.py": b"# fixture shared portable bootstrap\n",
            "tools/portable_runtime.exe": EXECUTABLE.read_bytes(),
            "bootstrap/entry.py": b"# fixture bootstrap entry\n",
            "native/build/native.bin": b"native\x00payload\n",
            "docs/prompts/prompt.txt": b"prompt\n",
            "src/app.py": b"print('one')\n",
            "src/puripuly_heart/__init__.py": b"# fixture application package\n",
            "start.exe": b"fixture-bootstrap",
            "start.cs": b"// fixture bootstrap\n",
            "docs/portable.md": b"fixture documentation\n",
            "README.md": b"fixture readme\n",
            "native/third_party/lzham/LICENSE": b"fixture vendor license\n",
            "native/third_party/lzham/include/lzham.h": b"// fixture vendor header\n",
            "native/third_party/lzham/lzhamlib/lzham_lib.cpp": b"// fixture vendor source\n",
            "native/portable_lzham/tool.txt": b"fixture tool source\n",
        }
        for name, data in self.files.items():
            path = self.fixture / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        (self.fixture / "var/data_user").mkdir(parents=True)
        (self.fixture / "var/data_user/canary.bin").write_bytes(b"recovery-user-canary\x00")
        self.canary = hashlib.sha256((self.fixture / "var/data_user/canary.bin").read_bytes()).hexdigest()
        file_list = self.fixture / "files.zlist"
        file_list.write_bytes(b"\0".join(name.encode() for name in self.files) + b"\0")
        result = self.run_tool("pack02", str(self.fixture), str(file_list), str(self.fixture / "packs"))
        self.assertEqual(result.returncode, 0, result.stderr)
        file_list.unlink()
        (self.fixture / "var/state").mkdir(parents=True)
        (self.fixture / "var/state/mode").write_bytes(b"development")
        current_dir = (self.fixture / "packs/current").read_text().strip()
        self.generation = hashlib.sha256((self.fixture / "packs/generations" / current_dir / "generation.pplm").read_bytes()).hexdigest()

    def tearDown(self):
        self.temporary.cleanup()

    def current_dir(self):
        return (self.fixture / "packs/current").read_text().strip()

    def run_tool(self, *arguments, timeout=60):
        return subprocess.run([str(EXECUTABLE), *arguments], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout, check=False)

    def recover(self, yes=False, fixture=True, production=False):
        arguments = ["recover-standard", str(self.fixture)]
        if fixture:
            arguments.append("--fixture")
        if production:
            arguments.append("--production")
        if yes:
            arguments.append("--yes")
        arguments.append("--json")
        result = self.run_tool(*arguments)
        try:
            return result, json.loads(result.stdout)
        except Exception:
            self.fail(f"invalid recovery JSON: {result.stdout!r}; stderr={result.stderr!r}")

    def transition(self, target, yes=False):
        arguments = ["transition-standard", str(self.fixture), target, "--fixture"]
        if yes:
            arguments.append("--yes")
        return self.run_tool(*arguments)

    def status(self, verify=False):
        result = self.run_tool("verify-standard" if verify else "status-standard", str(self.fixture), "--json")
        return result, json.loads(result.stdout)

    def journal(self, target, phase, generation=None):
        identity = "null" if generation is None else f'"{generation}"'
        text = f'{{"schema":"pplstate-journal-v1","target":"{target}","phase":"{phase}","generation":{identity}}}\n'
        path = self.fixture / "var/state/transition.json"
        path.write_bytes(text.encode("utf-8"))
        return path, text.encode()

    def assert_canary(self):
        actual = hashlib.sha256((self.fixture / "var/data_user/canary.bin").read_bytes()).hexdigest()
        self.assertEqual(actual, self.canary)

    def assert_all_files(self):
        for name, data in self.files.items():
            self.assertEqual((self.fixture / name).read_bytes(), data, name)

    def volume_snapshot(self):
        generation_dir = self.fixture / "packs/generations" / self.current_dir()
        return {str(path.relative_to(self.fixture)): path.read_bytes() for path in generation_dir.rglob("*.pplv")}

    def test_read_only_failure_recovers_development_without_data_loss(self):
        original = list(self.fixture.rglob("*"))
        for path in original:
            if path.is_file():
                os.chmod(path, stat.S_IREAD)
        try:
            failed = self.transition("ready", yes=True)
            self.assertNotEqual(failed.returncode, 0)
            self.assertTrue((self.fixture / "var/state/transition.json").is_file())
        finally:
            for path in original:
                if path.is_file():
                    os.chmod(path, stat.S_IREAD | stat.S_IWRITE)
        packs_before = self.volume_snapshot()
        result, recovered = self.recover()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(recovered["schema"], "pplstate-recovery-v1")
        self.assertEqual(recovered["result"], "recovered")
        self.assertEqual(recovered["action"], "rollback")
        self.assertEqual(recovered["recovered_state"], "development")
        self.assertEqual(recovered["generation_id"], self.generation)
        self.assertFalse(recovered["journal_present"])
        self.assertTrue(recovered["can_launch"])
        self.assertEqual(recovered["issue_codes"], [])
        self.assert_all_files()
        self.assertEqual(self.volume_snapshot(), packs_before)
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        result, status = self.status(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["observed_state"], "development")
        self.assert_canary()

    def test_prepublication_journal_is_removed_only_after_deep_reconciliation(self):
        _, journal_bytes = self.journal("ready", "verified", self.generation)
        packs_before = self.volume_snapshot()
        result, recovered = self.recover()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(recovered["action"], "rollback")
        self.assertEqual(recovered["recovered_state"], "development")
        self.assert_all_files()
        self.assertEqual(self.volume_snapshot(), packs_before)
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assert_canary()

    def test_interrupted_multipath_conflict_is_unsafe_and_fully_preserved(self):
        self.assertEqual(self.transition("ready", yes=True).returncode, 0)
        conflict = self.fixture / "native/build/native.bin"
        conflict.parent.mkdir(parents=True, exist_ok=True)
        conflict.write_bytes(b"interrupted-conflict")
        journal, journal_bytes = self.journal("unpacked", "publishing", self.generation)
        packs_before = self.volume_snapshot()
        result, rejected = self.recover()
        self.assertEqual(result.returncode, 2)
        self.assertEqual(rejected["result"], "rejected")
        self.assertEqual(rejected["action"], "none")
        self.assertIsNone(rejected["recovered_state"])
        self.assertEqual(rejected["issue_codes"], ["RECOVERY_UNSAFE"])
        self.assertTrue(rejected["journal_present"])
        self.assertEqual(journal.read_bytes(), journal_bytes)
        self.assertEqual(conflict.read_bytes(), b"interrupted-conflict")
        self.assertEqual(self.volume_snapshot(), packs_before)
        self.assert_canary()

    def test_mixed_and_unknown_journals_fail_closed_with_versioned_json(self):
        valid = f'{{"schema":"pplstate-journal-v1","target":"development","phase":"publishing","generation":"{self.generation}"}}\n'.encode()
        mismatched = f'{{"schema":"pplstate-journal-v1","target":"ready","phase":"verified","generation":"{"0" * 64}"}}\n'.encode()
        unknown_phase = f'{{"schema":"pplstate-journal-v1","target":"ready","phase":"unknown","generation":"{self.generation}"}}\n'.encode()
        for content, expected in (
            (b'{"phase":"publishing"}\n', "RECOVERY_JOURNAL_INVALID"),
            (unknown_phase, "RECOVERY_JOURNAL_INVALID"),
            (mismatched, "RECOVERY_GENERATION_MISMATCH"),
            (valid, "RECOVERY_UNSAFE"),
        ):
            with self.subTest(expected=expected):
                journal = self.fixture / "var/state/transition.json"
                journal.write_bytes(content)
                result, rejected = self.recover()
                self.assertEqual(result.returncode, 2)
                self.assertEqual(rejected["schema"], "pplstate-recovery-v1")
                self.assertEqual(rejected["issue_codes"], [expected])
                self.assertEqual(rejected["action"], "none")
                self.assertTrue(rejected["journal_present"])
                self.assertEqual(journal.read_bytes(), content)
                self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
                self.assert_canary()

    def test_pending_development_mode_write_is_completed(self):
        self.assertEqual(self.transition("ready", yes=True).returncode, 0)
        self.assertEqual(self.transition("development").returncode, 0)
        (self.fixture / "var/state/mode").write_bytes(b"ready")
        self.journal("development", "publishing", self.generation)
        result, recovered = self.recover()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(recovered["action"], "complete")
        self.assertEqual(recovered["recovered_state"], "development")
        self.assertTrue(recovered["can_launch"])
        self.assert_all_files()
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assert_canary()

    def test_partial_ready_development_publication_restores_missing_payload(self):
        self.assertEqual(self.transition("ready", yes=True).returncode, 0)
        self.assertEqual(self.transition("development").returncode, 0)
        (self.fixture / "src/app.py").unlink()
        (self.fixture / "var/state/mode").write_bytes(b"ready")
        self.journal("development", "publishing", self.generation)
        result, recovered = self.recover()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(recovered["action"], "complete")
        self.assertEqual(recovered["recovered_state"], "development")
        self.assert_all_files()
        result, status = self.status(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["observed_state"], "development")
        self.assert_canary()

    def test_unpacked_recovery_requires_yes_and_preserves_cache_and_user_data(self):
        self.assertEqual(self.transition("ready", yes=True).returncode, 0)
        self.assertEqual(self.transition("ready").returncode, 0)
        self.assertEqual(self.transition("development").returncode, 0)
        (self.fixture / "var/state/mode").write_bytes(b"ready")
        self.journal("unpacked", "finalizing", self.generation)
        cache = self.fixture / "var/cache/portable_runtime" / self.generation
        marker = cache / "complete.pplcache"
        self.assertTrue(marker.is_file())
        marker_before = marker.read_bytes()
        volume = self.fixture / "packs/generations" / self.current_dir() / "python/v000000.pplv"
        volume.unlink()
        remaining_before = self.volume_snapshot()

        result, rejected = self.recover()
        self.assertEqual(result.returncode, 2)
        self.assertEqual(rejected["issue_codes"], ["CONFIRMATION_REQUIRED"])
        self.assertTrue(rejected["journal_present"])
        self.assertEqual(self.volume_snapshot(), remaining_before)

        result, recovered = self.recover(yes=True)
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(recovered["action"], "complete")
        self.assertEqual(recovered["recovered_state"], "unpacked")
        self.assertTrue(recovered["can_launch"])
        self.assertEqual(self.volume_snapshot(), {})
        self.assertEqual((self.fixture / "var/state/packs-finalized").read_bytes(),
                         self.generation.encode() + b"\n")
        self.assertEqual(marker.read_bytes(), marker_before)
        result, status = self.status(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["observed_state"], "unpacked")
        self.assertEqual(set(status["pack_health"].values()), {"absent"})
        self.assert_canary()

    def test_published_compact_cache_is_completed_without_rebuild(self):
        self.assertEqual(self.transition("ready", yes=True).returncode, 0)
        self.assertEqual(self.transition("ready").returncode, 0)
        cache = self.fixture / "var/cache/portable_runtime" / self.generation
        before = {str(path.relative_to(cache)): (path.read_bytes(), path.stat().st_mtime_ns)
                  for path in cache.rglob("*") if path.is_file()}
        self.journal("ready", "publishing", self.generation)
        result, recovered = self.recover()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(recovered["action"], "complete")
        self.assertEqual(recovered["recovered_state"], "ready")
        self.assertTrue(recovered["can_launch"])
        after = {str(path.relative_to(cache)): (path.read_bytes(), path.stat().st_mtime_ns)
                 for path in cache.rglob("*") if path.is_file()}
        self.assertEqual(after, before)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        self.assert_canary()

    def test_recovery_requires_explicit_mutation_mode(self):
        self.journal("ready", "verified", self.generation)
        result, rejected = self.recover(fixture=False)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(rejected["schema"], "pplstate-recovery-v1")
        self.assertEqual(rejected["issue_codes"], ["MUTATION_GATE_REQUIRED"])
        self.assertTrue(rejected["journal_present"])
        result, rejected = self.recover(fixture=False, production=True)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(rejected["issue_codes"], ["PRODUCTION_TOOL_REQUIRED"])
        self.assertTrue(rejected["journal_present"])
        self.assert_canary()

    def test_finalized_unpacked_journal_needs_no_destructive_confirmation(self):
        self.assertEqual(self.transition("unpacked", yes=True).returncode, 0)
        self.journal("unpacked", "finalizing", self.generation)
        result, recovered = self.recover()
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(recovered["action"], "complete")
        self.assertEqual(recovered["recovered_state"], "unpacked")
        self.assertFalse(recovered["journal_present"])
        self.assert_canary()


if __name__ == "__main__":
    unittest.main(verbosity=2)
