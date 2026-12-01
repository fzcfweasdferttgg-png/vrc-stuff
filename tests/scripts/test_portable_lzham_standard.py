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
TEST_CACHE = ROOT / "var" / "cache" / "portable_lzham" / "tests-standard"


def mutex_name(root: Path):
    canonical = str(root).replace("/", "\\").upper()
    return r"Local\PPLPAK02-State-" + hashlib.sha256(canonical.encode("utf-8")).hexdigest()


class StandardLayoutStateTests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"build portable_lzham first: {EXECUTABLE}")
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="case-", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        for directory in ("runtime/python", "native/build", "docs/prompts", "src"):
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
        user = self.fixture / "var/data_user"
        user.mkdir(parents=True)
        (user / "canary.bin").write_bytes(b"standard-user-canary\x00")
        self.canary = hashlib.sha256((user / "canary.bin").read_bytes()).hexdigest()
        file_list = self.fixture / "files.zlist"
        file_list.write_bytes(b"\0".join(name.encode("utf-8") for name in self.files) + b"\0")
        result = self.run_tool("pack02", str(self.fixture), str(file_list), str(self.fixture / "packs"))
        self.assertEqual(result.returncode, 0, result.stderr)
        file_list.unlink()
        state = self.fixture / "var/state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "mode").write_bytes(b"development")
        current_dir = (self.fixture / "packs/current").read_text().strip()
        self.generation = hashlib.sha256((self.fixture / "packs/generations" / current_dir / "generation.pplm").read_bytes()).hexdigest()

    def tearDown(self):
        self.temporary.cleanup()

    def current_dir(self):
        return (self.fixture / "packs/current").read_text().strip()

    def run_tool(self, *arguments, timeout=30):
        return subprocess.run([str(EXECUTABLE), *arguments], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout, check=False)

    def run_tool_environment(self, environment, *arguments, timeout=30):
        return subprocess.run([str(EXECUTABLE), *arguments], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout, check=False,
                              env=environment)

    def run_production(self, *arguments, timeout=30, environment=None):
        tool = self.fixture / "tools/portable_runtime.exe"
        if environment is None:
            environment = os.environ.copy()
        environment.pop("PURIPULY_PORTABLE_FIXTURE", None)
        return subprocess.run([str(tool), *arguments], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout, check=False,
                              env=environment)

    def transition(self, target, yes=False, production=False):
        arguments = ["transition-standard", str(self.fixture), target,
                     "--production" if production else "--fixture"]
        if yes:
            arguments.append("--yes")
        return self.run_production(*arguments) if production else self.run_tool(*arguments)

    def state(self, verify=False):
        result = self.run_tool("verify-standard" if verify else "status-standard", str(self.fixture), "--json")
        try:
            return result, json.loads(result.stdout)
        except Exception:
            self.fail(f"invalid JSON: {result.stdout!r}; stderr={result.stderr!r}")

    def assert_canary(self):
        actual = hashlib.sha256((self.fixture / "var/data_user/canary.bin").read_bytes()).hexdigest()
        self.assertEqual(actual, self.canary)

    def active_volumes(self):
        generation_dir = self.fixture / "packs/generations" / self.current_dir()
        return list(generation_dir.rglob("*.pplv"))

    def volume_snapshot(self):
        return {str(path.relative_to(self.fixture)): path.read_bytes() for path in self.active_volumes()}

    def assert_all_files(self):
        for name, data in self.files.items():
            self.assertEqual((self.fixture / name).read_bytes(), data)

    def assert_retired_payload(self):
        for name in ("runtime/python/base.txt", "native/build/native.bin", "src/app.py", "docs/prompts/prompt.txt"):
            self.assertFalse((self.fixture / name).exists(), name)
        for name in ("start.exe", "start.cs", "docs/portable.md", "README.md",
                     "tools/portable_runtime.exe", "bootstrap/entry.py", "runtime/python/python.exe",
                     "runtime/python/pythonw.exe", "runtime/python/python314.dll", "runtime/python/python3.dll",
                     "runtime/python/vcruntime140.dll", "runtime/python/vcruntime140_1.dll",
                     "runtime/python/python314.zip", "runtime/python/python314._pth",
                     "runtime/python/cached_source_bootstrap.py", "runtime/python/portable_bootstrap.py"):
            self.assertEqual((self.fixture / name).read_bytes(), self.files[name])

    def assert_ready_cache(self):
        result, ready = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(ready["selected_mode"], "ready")
        self.assertEqual(ready["observed_state"], "ready")
        self.assertTrue(ready["can_launch"])
        self.assertTrue(ready["prepared_cache"])
        self.assertFalse(ready["first_run"])
        self.assertIn(ready["cache_mode"], ("full", "lazy"))
        self.assertEqual(ready["cache_health"], {"python": "verified", "disk": "verified", "sources": "verified"})
        cache = self.fixture / "var/cache/portable_runtime" / self.generation
        completion = (cache / "complete.pplcache").read_bytes()
        if ready["cache_mode"] == "full":
            self.assertEqual(completion, self.generation.encode() + b"\npython,disk,sources\n")
            excluded = set()
        else:
            self.assertRegex(completion.decode("ascii"),
                "^" + self.generation + r"\nlazy-v1\n[0-9a-f]{64}\n$")
            excluded = {"native/build/native.bin"}
        for name, data in self.files.items():
            if name in excluded:
                self.assertFalse((cache / "payload" / name).exists(), name)
            else:
                self.assertEqual((cache / "payload" / name).read_bytes(), data)
        self.assert_retired_payload()
        self.assert_canary()
        return cache

    def assert_finalized_unpacked(self):
        result, unpacked = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(unpacked["selected_mode"], "unpacked")
        self.assertEqual(unpacked["observed_state"], "unpacked")
        self.assertTrue(unpacked["can_launch"])
        self.assertEqual(unpacked["generation_id"], self.generation)
        self.assertEqual(unpacked["pack_health"], {"python": "absent", "disk": "absent", "sources": "absent"})
        self.assertEqual(unpacked["payload_health"], {"python": "verified", "disk": "verified", "sources": "verified"})
        self.assertEqual(self.active_volumes(), [])
        self.assertEqual((self.fixture / "var/state/packs-finalized").read_bytes(),
                         self.generation.encode() + b"\n")
        self.assertEqual(hashlib.sha256((self.fixture / "packs/generations" / self.current_dir() / "generation.pplm").read_bytes()).hexdigest(), self.generation)
        self.assertTrue((self.fixture / "packs/generations" / self.current_dir() / "generation.pplm").is_file())
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assert_all_files()
        self.assert_canary()

    def to_ready(self, production=False):
        result = self.transition("ready", yes=True, production=production)
        self.assertEqual(result.returncode, 0, result.stderr)

    def prepare_ready(self):
        self.to_ready()
        result = self.transition("ready")
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_development_ready_development_restores_everything_and_retains_packs(self):
        packs_before = self.volume_snapshot()
        rejected = self.transition("ready")
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("CONFIRMATION_REQUIRED", rejected.stderr)
        self.assert_all_files()

        self.to_ready()
        result, ready = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(ready["observed_state"], "ready")
        self.assertFalse(ready["can_launch"])
        self.assert_retired_payload()
        self.assertEqual(self.volume_snapshot(), packs_before)

        restored = self.transition("development")
        self.assertEqual(restored.returncode, 0, restored.stderr)
        result, development = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(development["observed_state"], "development")
        self.assertTrue(development["can_launch"])
        self.assert_all_files()
        self.assertFalse((self.fixture / ".git").exists(), "transition must not invent Git metadata")
        self.assertEqual(self.volume_snapshot(), packs_before)
        self.assert_canary()

    def test_launcher_owned_flag_file_is_outside_native_state_machine(self):
        launcher_flag = self.fixture / "var/state/launcher.json"
        content = (b'{"schema":"pplstate-launcher-state-v1","state_hint":"development",'
                   b'"first_run_ready":false}\n')
        launcher_flag.write_bytes(content)
        self.to_ready()
        prepared = self.transition("ready")
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        restored = self.transition("development")
        self.assertEqual(restored.returncode, 0, restored.stderr)
        self.assertEqual(launcher_flag.read_bytes(), content)
        result, development = self.state()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(development["selected_mode"], "development")
        self.assertFalse(development["first_run"])
        self.assert_canary()

    def test_fast_status_flags_are_hints_and_verify_remains_deep(self):
        result, development = self.state()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(development["state_explicit"])
        self.assertFalse(development["first_run"])
        self.assertFalse(development["prepared_cache"])
        self.assertIsNone(development["dirty"])
        self.assertIsNone(development["legacy_selected_mode"])
        self.assertEqual(development["available_actions"], ["ready", "unpacked"])

        # Same-size edits are deliberately outside the cheap startup check.
        payload = self.fixture / "src/app.py"
        payload.write_bytes(b"print('two')\n")
        result, fast = self.state()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsNone(fast["dirty"])
        result, verified = self.state(verify=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(verified["dirty"])
        self.assertIn("DEVELOPMENT_DIRTY", verified["issue_codes"])
        payload.write_bytes(self.files["src/app.py"])

        self.to_ready()
        result, ready = self.state()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(ready["selected_mode"], "ready")
        self.assertTrue(ready["first_run"])
        self.assertFalse(ready["prepared_cache"])
        self.assertFalse(ready["can_launch"])
        self.assertEqual(ready["available_actions"], ["ready", "development", "unpacked"])
        self.assert_canary()

    def test_legacy_hybrid_maps_to_ready_and_has_no_outgoing_transitions(self):
        packs_before = self.volume_snapshot()
        self.prepare_ready()
        cache = self.assert_ready_cache()
        (self.fixture / "var/state/mode").write_bytes(b"hybrid")
        result, ready = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(ready["selected_mode"], "ready")
        self.assertEqual(ready["observed_state"], "ready")
        self.assertEqual(ready["legacy_selected_mode"], "hybrid")
        self.assertEqual(ready["available_actions"], ["ready"])
        self.assertTrue(ready["can_launch"])
        self.assertTrue(ready["prepared_cache"])
        for target in ("development", "unpacked"):
            with self.subTest(target=target):
                result = self.transition(target, yes=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("UNSUPPORTED_TRANSITION", result.stderr)
                self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"hybrid")
        for target in ("ready", "hybrid"):
            with self.subTest(repair_target=target):
                repaired = self.transition(target)
                self.assertEqual(repaired.returncode, 0, repaired.stderr)
                self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"hybrid")
        self.assertTrue(cache.is_dir())
        self.assertEqual(self.volume_snapshot(), packs_before)
        self.assert_canary()

    def test_development_internal_hybrid_target_prepares_terminal_compact(self):
        before = self.volume_snapshot()
        rejected = self.transition("hybrid")
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("CONFIRMATION_REQUIRED", rejected.stderr)
        self.assert_all_files()

        prepared = self.transition("hybrid", yes=True)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"hybrid")
        self.assert_ready_cache()
        result, ready = self.state()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(ready["legacy_selected_mode"], "hybrid")
        for target in ("development", "unpacked"):
            with self.subTest(target=target):
                rejected = self.transition(target, yes=True)
                self.assertNotEqual(rejected.returncode, 0)
                self.assertIn("UNSUPPORTED_TRANSITION", rejected.stderr)
        self.assertEqual(self.volume_snapshot(), before)
        self.assert_canary()

    def test_ready_internal_hybrid_target_prepares_terminal_compact(self):
        self.to_ready()
        prepared = self.transition("hybrid")
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"hybrid")
        self.assert_ready_cache()
        _, ready = self.state()
        self.assertEqual(ready["legacy_selected_mode"], "hybrid")
        repaired = self.transition("hybrid")
        self.assertEqual(repaired.returncode, 0, repaired.stderr)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"hybrid")
        self.assert_canary()

    def test_ready_prepare_and_cache_repair(self):
        self.prepare_ready()
        cache = self.assert_ready_cache()
        before = {str(path.relative_to(cache)): (path.read_bytes(), path.stat().st_mtime_ns)
                  for path in cache.rglob("*") if path.is_file()}
        repaired = self.transition("ready")
        self.assertEqual(repaired.returncode, 0, repaired.stderr)
        after = {str(path.relative_to(cache)): (path.read_bytes(), path.stat().st_mtime_ns)
                 for path in cache.rglob("*") if path.is_file()}
        self.assertEqual(after, before)

        (cache / "complete.pplcache").unlink()
        (cache / "payload/runtime/python/base.txt").unlink()
        repaired = self.transition("ready")
        self.assertEqual(repaired.returncode, 0, repaired.stderr)
        self.assert_ready_cache()

    def test_ready_repair_refuses_unowned_protected_and_corrupt_cache(self):
        self.prepare_ready()
        cache = self.fixture / "var/cache/portable_runtime" / self.generation
        unowned = self.fixture / "src/unowned.py"
        unowned.write_bytes(b"unowned\n")
        result = self.transition("ready")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("PAYLOAD_UNOWNED_FILE", result.stderr)
        unowned.unlink()

        protected = self.fixture / "docs/portable.md"
        protected.write_bytes(b"dirty documentation\n")
        result = self.transition("ready")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("PAYLOAD_INVALID", result.stderr)
        protected.write_bytes(self.files["docs/portable.md"])

        marker = cache / "complete.pplcache"
        original = marker.read_bytes()
        marker.write_bytes(b"0" * 64 + b"\npython,disk,sources\n")
        result = self.transition("ready")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CACHE_GENERATION_MISMATCH", result.stderr)
        marker.write_bytes(original)
        cached = cache / "payload/runtime/python/base.txt"
        cached.write_bytes(b"corrupt cache\n")
        result = self.transition("ready")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("CACHE_INVALID", result.stderr)
        self.assertEqual(cached.read_bytes(), b"corrupt cache\n")
        self.assert_canary()

    def test_development_direct_unpacked_deletes_active_volumes_and_is_terminal(self):
        rejected = self.transition("unpacked")
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("CONFIRMATION_REQUIRED", rejected.stderr)
        self.assertEqual(len(self.active_volumes()), 3)
        old_volume = self.fixture / "packs/generations" / ("0" * 64) / "python/v000000.pplv"
        old_volume.parent.mkdir(parents=True)
        old_volume.write_bytes(b"old-generation-must-survive")

        result = self.transition("unpacked", yes=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("volumes_deleted=3", result.stdout)
        self.assert_finalized_unpacked()
        self.assertEqual(old_volume.read_bytes(), b"old-generation-must-survive")
        for target in ("development", "ready", "hybrid", "unpacked"):
            with self.subTest(target=target):
                rejected = self.transition(target, yes=True)
                self.assertNotEqual(rejected.returncode, 0)
                self.assertIn("UNSUPPORTED_TRANSITION", rejected.stderr)
        self.assert_finalized_unpacked()

    def test_ready_direct_unpacked_deletes_active_volumes(self):
        self.to_ready()
        before = self.volume_snapshot()
        rejected = self.transition("unpacked")
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("CONFIRMATION_REQUIRED", rejected.stderr)
        self.assertEqual(self.volume_snapshot(), before)
        self.assert_retired_payload()

        result = self.transition("unpacked", yes=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("volumes_deleted=3", result.stdout)
        self.assert_finalized_unpacked()

    def test_dirty_unowned_development_rejects_every_destination_until_repaired(self):
        before = self.volume_snapshot()
        modified = self.fixture / "src/app.py"
        unowned = self.fixture / "src/unowned.py"
        modified.write_bytes(b"print('two')\n")
        unowned.write_bytes(b"unowned\n")
        for target in ("ready", "hybrid", "unpacked"):
            with self.subTest(target=target):
                result = self.transition(target, yes=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("DEVELOPMENT_DIRTY", result.stderr)
                self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
                self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assertTrue(modified.is_file())
        self.assertTrue(unowned.is_file())
        self.assertEqual(self.volume_snapshot(), before)
        modified.write_bytes(self.files["src/app.py"])
        unowned.unlink()
        self.to_ready()
        self.assert_retired_payload()
        self.assertEqual(self.volume_snapshot(), before)
        self.assert_canary()

    def test_ready_tampering_and_unowned_files_block_transitions_without_mutation(self):
        self.to_ready()
        before = self.volume_snapshot()
        protected = self.fixture / "native/third_party/lzham/LICENSE"
        protected.write_bytes(b"dirty vendored license\n")
        for target in ("development", "ready", "hybrid", "unpacked"):
            with self.subTest(target=target, kind="dirty"):
                result = self.transition(target, yes=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("PAYLOAD_INVALID", result.stderr)
        protected.write_bytes(self.files["native/third_party/lzham/LICENSE"])
        unowned = self.fixture / "src/unowned.py"
        unowned.write_bytes(b"unowned\n")
        for target in ("development", "ready", "hybrid", "unpacked"):
            with self.subTest(target=target, kind="unowned"):
                result = self.transition(target, yes=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("PAYLOAD_UNOWNED_FILE", result.stderr)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        self.assertEqual(self.volume_snapshot(), before)
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assert_retired_payload()
        self.assertTrue(unowned.is_file())
        self.assert_canary()

    def test_interrupted_ready_unpacked_publication_rolls_back(self):
        self.to_ready()
        before = self.volume_snapshot()
        journal = self.fixture / "var/state/transition.json"
        injected = threading.Event()

        def inject_conflict():
            deadline = time.monotonic() + 15
            while time.monotonic() < deadline and not injected.is_set():
                try:
                    if journal.exists() and b'"phase":"publishing"' in journal.read_bytes():
                        target = self.fixture / "native/build/native.bin"
                        target.parent.mkdir(parents=True, exist_ok=True)
                        target.write_bytes(b"interrupted-conflict")
                        injected.set()
                        return
                except OSError:
                    pass
                time.sleep(0.001)

        thread = threading.Thread(target=inject_conflict)
        thread.start()
        os.environ["PPLPAK02_TEST_PUBLISH_DELAY_MS"] = "1000"
        try:
            result = self.transition("unpacked", yes=True)
        finally:
            del os.environ["PPLPAK02_TEST_PUBLISH_DELAY_MS"]
        thread.join(timeout=20)
        self.assertFalse(thread.is_alive())
        self.assertTrue(injected.is_set(), "did not inject publishing conflict")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("transition=PASS", result.stdout)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        self.assertFalse((self.fixture / "runtime/python/base.txt").exists())
        self.assertFalse((self.fixture / "docs/prompts/prompt.txt").exists())
        self.assertEqual((self.fixture / "native/build/native.bin").read_bytes(), b"interrupted-conflict")
        self.assertTrue(journal.is_file())
        self.assertEqual(self.volume_snapshot(), before)
        _, status = self.state()
        self.assertEqual(status["selected_mode"], "ready")
        self.assertNotEqual(status["observed_state"], "unpacked")
        self.assertFalse(status["can_launch"])
        self.assertTrue(status["recovery"]["required"])
        self.assert_canary()

    def test_pack_deletion_interruption_never_reports_healthy_unpacked(self):
        self.to_ready()
        generation_dir = self.fixture / "packs/generations" / self.current_dir()
        python_volume = generation_dir / "python/v000000.pplv"
        disk_volume = generation_dir / "disk/v000000.pplv"
        sources_volume = generation_dir / "sources/v000000.pplv"
        os.chmod(disk_volume, stat.S_IREAD)
        environment = os.environ.copy()
        environment["PURIPULY_OPERATION_ID"] = "pack-delete-failure-001"
        try:
            result = self.run_tool_environment(
                environment, "transition-standard", str(self.fixture), "unpacked", "--fixture", "--yes"
            )
        finally:
            os.chmod(disk_volume, stat.S_IREAD | stat.S_IWRITE)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("PACK_VOLUME_DELETE_FAILED", result.stderr)
        failure = [event for event in self.log_events()
                   if event["operation_id"] == "pack-delete-failure-001"][-1]
        self.assertEqual(failure["phase"], "finalizing")
        self.assertEqual(failure["error_code"], "PACK_VOLUME_DELETE_FAILED")
        self.assertEqual(failure["error_path"],
                         f"packs/generations/{self.generation}/disk/v000000.pplv")
        self.assertNotIn(str(self.fixture), failure["error_path"])
        self.assertFalse(python_volume.exists())
        self.assertTrue(disk_volume.is_file())
        self.assertTrue(sources_volume.is_file())
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        self.assertFalse((self.fixture / "var/state/packs-finalized").exists())
        journal = self.fixture / "var/state/transition.json"
        self.assertIn(b'"phase":"finalizing"', journal.read_bytes())
        self.assert_all_files()
        _, interrupted = self.state()
        self.assertEqual(interrupted["selected_mode"], "ready")
        self.assertNotEqual(interrupted["observed_state"], "unpacked")
        self.assertFalse(interrupted["can_launch"])
        self.assertIn("PACK_INVALID", interrupted["issue_codes"])
        self.assertIn("TRANSITION_INTERRUPTED", interrupted["issue_codes"])
        self.assert_canary()

    def test_transient_journal_sharing_lock_retries_state_replacement(self):
        journal = self.fixture / "var/state/transition.json"
        locked = threading.Event()
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateFileW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint, ctypes.c_uint,
            ctypes.c_void_p, ctypes.c_uint, ctypes.c_uint, ctypes.c_void_p]
        kernel32.CreateFileW.restype = ctypes.c_void_p
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]

        def hold_verified_journal():
            deadline = time.monotonic() + 15
            invalid_handle = ctypes.c_void_p(-1).value
            while time.monotonic() < deadline and not locked.is_set():
                try:
                    if not journal.exists() or b'"phase":"verified"' not in journal.read_bytes():
                        time.sleep(0.001)
                        continue
                    handle = kernel32.CreateFileW(str(journal), 0x80000000, 0, None, 3, 0x80, None)
                    if handle == invalid_handle:
                        time.sleep(0.001)
                        continue
                    try:
                        locked.set()
                        time.sleep(0.025)
                    finally:
                        kernel32.CloseHandle(handle)
                    return
                except OSError:
                    time.sleep(0.001)

        thread = threading.Thread(target=hold_verified_journal)
        thread.start()
        result = self.transition("ready", yes=True)
        thread.join(timeout=20)
        self.assertFalse(thread.is_alive())
        self.assertTrue(locked.is_set(), "did not inject transient journal sharing lock")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(journal.exists())
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        self.assert_canary()

    def test_state_mutex_still_rejects_concurrent_mutation(self):
        before = self.volume_snapshot()
        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateMutexW.argtypes = [ctypes.c_void_p, ctypes.c_bool, ctypes.c_wchar_p]
        kernel32.CreateMutexW.restype = ctypes.c_void_p
        kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
        kernel32.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint]
        kernel32.ReleaseMutex.argtypes = [ctypes.c_void_p]
        handle = kernel32.CreateMutexW(None, False, mutex_name(self.fixture))
        self.assertTrue(handle)
        self.assertEqual(kernel32.WaitForSingleObject(handle, 0), 0)
        try:
            result = self.transition("ready", yes=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("FIXTURE_LOCKED", result.stderr)
        finally:
            kernel32.ReleaseMutex(handle)
            kernel32.CloseHandle(handle)
        self.assertEqual(self.volume_snapshot(), before)
        self.assert_all_files()
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assert_canary()

    def test_explicit_production_mode_uses_tools_executable_without_fixture_gate(self):
        missing_mode = self.run_production("transition-standard", str(self.fixture), "ready", "--yes")
        self.assertNotEqual(missing_mode.returncode, 0)
        self.assertIn("exactly one of --fixture or --production", missing_mode.stderr)
        wrong_tool = self.run_tool("transition-standard", str(self.fixture), "ready", "--production", "--yes")
        self.assertNotEqual(wrong_tool.returncode, 0)
        self.assertIn("PRODUCTION_TOOL_REQUIRED", wrong_tool.stderr)
        self.assert_all_files()

        self.to_ready(production=True)
        self.assert_retired_payload()
        restored = self.transition("development", production=True)
        self.assertEqual(restored.returncode, 0, restored.stderr)
        self.assert_all_files()
        finalized = self.transition("unpacked", yes=True, production=True)
        self.assertEqual(finalized.returncode, 0, finalized.stderr)
        self.assert_finalized_unpacked()

    def log_events(self, name="portable.log"):
        path = self.fixture / "var/data_user/logs" / name
        if not path.is_file():
            return []
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]

    def test_operation_log_jsonl_fixture_production_ids_and_redaction(self):
        logs = self.fixture / "var/data_user/logs"
        self.assertFalse(logs.exists())
        fixture_environment = os.environ.copy()
        fixture_environment["PURIPULY_OPERATION_ID"] = "fixture-operation-123"
        fixture_environment["PURIPULY_TEST_SECRET"] = "do-not-log-this-secret"
        result = self.run_tool_environment(
            fixture_environment, "transition-standard", str(self.fixture), "ready", "--fixture", "--yes"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        production_environment = os.environ.copy()
        production_environment["PURIPULY_OPERATION_ID"] = "production-operation-456"
        production_environment["PURIPULY_TEST_SECRET"] = "another-secret-value"
        result = self.run_production(
            "transition-standard", str(self.fixture), "development", "--production",
            environment=production_environment,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

        text = (logs / "portable.log").read_text(encoding="utf-8")
        events = self.log_events()
        self.assertEqual(len(events), 4)
        self.assertTrue(all(event["schema"] == "pplstate-log-v1" for event in events))
        for operation_id, mode, selected, target in (
            ("fixture-operation-123", "--fixture", "development", "ready"),
            ("production-operation-456", "--production", "ready", "development"),
        ):
            operation = [event for event in events if event["operation_id"] == operation_id]
            self.assertEqual([event["event"] for event in operation], ["operation_start", "operation_result"])
            start, completed = operation
            self.assertEqual(start["selected_mode"], selected)
            self.assertEqual(start["target"], target)
            self.assertEqual(start["generation_id"], self.generation)
            self.assertEqual(start["phase"], "start")
            self.assertIn("<root>", start["arguments"])
            self.assertIn(mode, start["arguments"])
            self.assertNotIn(str(self.fixture), start["arguments"])
            self.assertIsInstance(start["process_id"], int)
            self.assertEqual(start["process_id"], completed["process_id"])
            self.assertEqual(completed["result"], "success")
            self.assertEqual(completed["exit_code"], 0)
            self.assertEqual(completed["phase"], "complete")
            self.assertIn("PASS", completed["stdout_summary"])
            self.assertIsNone(completed["stderr_summary"])
        self.assertNotIn("do-not-log-this-secret", text)
        self.assertNotIn("another-secret-value", text)
        self.assertNotIn("PURIPULY_TEST_SECRET", text)
        self.assertNotIn(str(self.fixture), text)
        self.assert_canary()

    def test_operation_log_failure_has_code_path_and_stderr(self):
        journal = self.fixture / "var/state/transition.json"
        journal.write_text('{"phase":"publishing"}\n', encoding="utf-8")
        environment = os.environ.copy()
        environment["PURIPULY_OPERATION_ID"] = "failed-operation-789"
        result = self.run_tool_environment(
            environment, "transition-standard", str(self.fixture), "ready", "--fixture", "--yes"
        )
        self.assertNotEqual(result.returncode, 0)
        events = self.log_events()
        self.assertEqual(len(events), 2)
        self.assertEqual(events[0]["operation_id"], "failed-operation-789")
        failure = events[1]
        self.assertEqual(failure["result"], "failure")
        self.assertEqual(failure["exit_code"], 2)
        self.assertEqual(failure["phase"], "start")
        self.assertEqual(failure["error_code"], "TRANSITION_INTERRUPTED")
        self.assertEqual(failure["error_path"], "var/state/transition.json")
        self.assertIn("TRANSITION_INTERRUPTED", failure["stderr_summary"])
        self.assertIsNone(failure["stdout_summary"])
        self.assertTrue(journal.is_file())
        self.assert_canary()

    def test_operation_log_concurrent_appends_are_complete_jsonl(self):
        journal = self.fixture / "var/state/transition.json"
        journal.write_text('{"phase":"publishing"}\n', encoding="utf-8")
        processes = []
        for index in range(6):
            environment = os.environ.copy()
            environment["PURIPULY_OPERATION_ID"] = f"concurrent-{index}"
            processes.append(subprocess.Popen(
                [str(EXECUTABLE), "transition-standard", str(self.fixture), "ready", "--fixture", "--yes"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, encoding="utf-8",
                errors="replace", env=environment,
            ))
        for process in processes:
            stdout, stderr = process.communicate(timeout=30)
            self.assertNotEqual(process.returncode, 0, stdout)
            self.assertIn("TRANSITION_INTERRUPTED", stderr)
        events = self.log_events()
        self.assertEqual(len(events), 12)
        for index in range(6):
            operation = [event for event in events if event["operation_id"] == f"concurrent-{index}"]
            self.assertEqual(len(operation), 2)
            self.assertEqual({event["event"] for event in operation}, {"operation_start", "operation_result"})
            self.assertEqual(len({event["process_id"] for event in operation}), 1)
        self.assertEqual(len({event["process_id"] for event in events}), 6)

    def test_operation_log_rotation_is_bounded_and_valid_jsonl(self):
        journal = self.fixture / "var/state/transition.json"
        journal.write_text('{"phase":"publishing"}\n', encoding="utf-8")
        for index in range(14):
            environment = os.environ.copy()
            environment["PURIPULY_OPERATION_ID"] = f"rotation-{index}"
            environment["PPLPAK02_TEST_LOG_MAX_BYTES"] = "1024"
            result = self.run_tool_environment(
                environment, "transition-standard", str(self.fixture), "ready", "--fixture", "--yes"
            )
            self.assertNotEqual(result.returncode, 0)
        logs = self.fixture / "var/data_user/logs"
        files = sorted(path for path in logs.iterdir() if path.is_file())
        self.assertGreaterEqual(len(files), 2)
        self.assertLessEqual(len(files), 3)
        self.assertEqual({path.name for path in files}, {"portable.log", "portable.log.1", "portable.log.2"})
        events = []
        for path in files:
            self.assertLessEqual(path.stat().st_size, 1024)
            events.extend(json.loads(line) for line in path.read_text(encoding="utf-8").splitlines())
        self.assertLess(len(events), 28)
        active = self.log_events()
        self.assertEqual(active[-1]["operation_id"], "rotation-13")
        self.assertEqual(active[-1]["result"], "failure")
        text = "\n".join(path.read_text(encoding="utf-8") for path in files)
        self.assertNotIn("PPLPAK02_TEST_LOG_MAX_BYTES", text)

    def test_status_verify_do_not_create_logs_and_logging_failure_is_nonfatal(self):
        logs = self.fixture / "var/data_user/logs"
        self.assertFalse(logs.exists())
        result, _ = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(logs.exists())
        logs.mkdir(parents=True)
        (logs / "portable.log").mkdir()
        result = self.transition("ready", yes=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        self.assertTrue((logs / "portable.log").is_dir())
        self.assertFalse(self.log_events())
        self.assert_canary()

    def test_legacy_finalize_is_logged_with_generation(self):
        self.to_ready()
        restored = self.transition("development")
        self.assertEqual(restored.returncode, 0, restored.stderr)
        # Construct the legacy intermediate-Unpacked layout accepted by the
        # recovery command; normal transitions never use this separate command.
        (self.fixture / "var/state/mode").write_bytes(b"unpacked")
        environment = os.environ.copy()
        environment["PURIPULY_OPERATION_ID"] = "legacy-finalize-001"
        result = self.run_tool_environment(
            environment, "finalize-standard", str(self.fixture), "--delete-packs", "--fixture", "--yes"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        events = [event for event in self.log_events() if event["operation_id"] == "legacy-finalize-001"]
        self.assertEqual(len(events), 2)
        self.assertEqual(events[0]["command"], "finalize-standard")
        self.assertEqual(events[0]["generation_id"], self.generation)
        self.assertEqual(events[1]["phase"], "complete")
        self.assertEqual(events[1]["result"], "success")
        self.assertIn("volumes_deleted=3", events[1]["stdout_summary"])
        self.assert_finalized_unpacked()

    def test_python_transient_files_are_not_authoritative_payload(self):
        transient = self.fixture / "src/__pycache__/app.cpython-314.pyc"
        transient.parent.mkdir(parents=True)
        transient.write_bytes(b"generated bytecode\n")
        result, development = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(development["observed_state"], "development")
        self.to_ready()
        self.assertEqual(transient.read_bytes(), b"generated bytecode\n")
        restored = self.transition("development")
        self.assertEqual(restored.returncode, 0, restored.stderr)
        self.assertEqual(transient.read_bytes(), b"generated bytecode\n")

        transient.unlink()
        result, _ = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        transient.parent.mkdir(parents=True, exist_ok=True)
        transient.write_bytes(b"new generated bytecode\n")
        result, _ = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        transient.unlink()
        result, _ = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.to_ready()
        unpacked = self.transition("unpacked", yes=True)
        self.assertEqual(unpacked.returncode, 0, unpacked.stderr)
        self.assert_finalized_unpacked()
        transient.parent.mkdir(parents=True, exist_ok=True)
        transient.write_bytes(b"post-unpack bytecode\n")
        result, _ = self.state(verify=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        transient.unlink()
        self.assert_finalized_unpacked()

    def test_ready_unpacked_retires_generation_caches_after_verification(self):
        self.prepare_ready()
        generation_cache = self.fixture / "var/cache/portable_runtime" / self.generation
        self.assertTrue((generation_cache / "payload/src/app.py").is_file())
        # Simulate a legacy Ready instance with a valid generation cache. The
        # native graph itself never routes legacy Hybrid to another state.
        (self.fixture / "var/state/mode").write_bytes(b"ready")
        old_cache = self.fixture / "var/cache/portable_runtime" / ("0" * 64)
        (old_cache / "payload").mkdir(parents=True)
        (old_cache / "payload/obsolete.bin").write_bytes(b"obsolete generation cache")
        unknown = self.fixture / "var/cache/portable_runtime/keep.unknown"
        unknown.write_bytes(b"unowned cache-root data must survive")
        development_tool = self.fixture / "var/cache/portable_lzham/build/portable_archive.exe"
        development_tool.parent.mkdir(parents=True)
        development_tool.write_bytes(b"development tool must survive")

        result = self.transition("unpacked", yes=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_finalized_unpacked()
        self.assertFalse(generation_cache.exists())
        self.assertFalse(old_cache.exists())
        self.assertEqual(unknown.read_bytes(), b"unowned cache-root data must survive")
        self.assertEqual(development_tool.read_bytes(), b"development tool must survive")
        self.assertTrue((self.fixture / "var/data_user/logs/portable.log").is_file())
        self.assert_canary()


if __name__ == "__main__":
    unittest.main(verbosity=2)
