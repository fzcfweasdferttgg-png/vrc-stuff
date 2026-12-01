from __future__ import annotations

import hashlib
import json
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXECUTABLE = ROOT / "var" / "cache" / "portable_lzham" / "build" / "portable_archive.exe"
TEST_CACHE = ROOT / "var" / "cache" / "portable_lzham" / "tests-lazy"


class LazyBackendTests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"build portable_lzham first: {EXECUTABLE}")
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="case-", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        self.files = {
            "runtime/python/python.exe": b"fixture-python-exe",
            "runtime/python/pythonw.exe": b"fixture-pythonw-exe",
            "runtime/python/python314.dll": b"fixture-python314-dll",
            "runtime/python/python3.dll": b"fixture-python3-dll",
            "runtime/python/vcruntime140.dll": b"fixture-vcruntime140",
            "runtime/python/vcruntime140_1.dll": b"fixture-vcruntime140-1",
            "runtime/python/python314.zip": b"fixture-python314-zip",
            "runtime/python/python314._pth": b"python314.zip\n",
            "runtime/python/cached_source_bootstrap.py": b"# cached bootstrap\n",
            "runtime/python/portable_bootstrap.py": b"# portable bootstrap\n",
            "runtime/python/base.txt": b"python runtime\n",
            "tools/portable_runtime.exe": EXECUTABLE.read_bytes(),
            "src/app.py": b"print('one')\n",
            "src/puripuly_heart/__init__.py": b"# package\n",
            "start.exe": b"fixture-bootstrap",
            "start.cs": b"// fixture bootstrap\n",
            "docs/portable.md": b"documentation\n",
            "docs/prompts/prompt.txt": b"prompt\n",
            "README.md": b"readme\n",
            "native/third_party/lzham/LICENSE": b"license\n",
            "native/build/root-only.bin": b"root native layout must stay packed\n",
        }
        common = {
            "asr-worker-runtime.json": b'{"schema_version":1}\n',
            "PuriPulyHeartASRWorker.exe": b"source-worker-exe",
            "transcribe.dll": b"transcribe",
            "ggml.dll": b"ggml",
            "ggml-base.dll": b"ggml-base",
        }
        for name, data in common.items():
            self.files["native/build/asr_worker/" + name] = data
        for name in ("x64", "sse42", "sandybridge", "haswell", "alderlake", "skylakex",
                     "cascadelake", "cannonlake", "icelake"):
            self.files[f"native/build/asr_worker/ggml-cpu-{name}.dll"] = f"cpu-{name}\n".encode()
        self.files["native/build/asr_worker/ggml-vulkan.dll"] = b"vulkan-backend\n"
        self.files["native/build/asr_worker/ggml-cuda.dll"] = b"cuda-backend\n"
        self.files["native/build/asr_worker/cublas64_13.dll"] = b"cublas-sidecar\n"
        self.files["native/build/asr_worker/cublasLt64_13.dll"] = b"cublaslt-sidecar\n"
        block = b"lazy-cross-volume-"
        self.files["runtime/python/large-cross-volume.bin"] = (
            block * (17 * 1024 * 1024 // len(block) + 1)
        )[:17 * 1024 * 1024]
        for name, data in self.files.items():
            path = self.fixture / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        (self.fixture / "var/data_user").mkdir(parents=True)
        (self.fixture / "var/data_user/canary.bin").write_bytes(b"lazy-user-canary\x00")
        self.canary = hashlib.sha256((self.fixture / "var/data_user/canary.bin").read_bytes()).hexdigest()
        self.file_list = self.fixture / "files.zlist"
        self.file_list.write_bytes(b"\0".join(name.encode() for name in self.files) + b"\0")
        self.pack()
        self.file_list.unlink()
        (self.fixture / "var/state").mkdir(parents=True)
        (self.fixture / "var/state/mode").write_bytes(b"development")
        current_dir = (self.fixture / "packs/current").read_text().strip()
        self.generation = hashlib.sha256((self.fixture / "packs/generations" / current_dir / "generation.pplm").read_bytes()).hexdigest()

    def tearDown(self):
        self.temporary.cleanup()

    def current_dir(self):
        return (self.fixture / "packs/current").read_text().strip()

    def pack(self):
        result = self.run_tool("pack02", str(self.fixture), str(self.file_list), str(self.fixture / "packs"))
        self.assertEqual(result.returncode, 0, result.stderr)

    def run_tool(self, *arguments, timeout=90):
        return subprocess.run([str(EXECUTABLE), *arguments], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout, check=False)

    def transition(self, target, yes=False):
        arguments = ["transition-standard", str(self.fixture), target, "--fixture"]
        if yes:
            arguments.append("--yes")
        return self.run_tool(*arguments)

    def prepare(self):
        self.assertEqual(self.transition("ready", yes=True).returncode, 0)
        result = self.transition("ready")
        self.assertEqual(result.returncode, 0, result.stderr)

    def ensure(self, feature):
        result = self.run_tool("ensure-backend-standard", str(self.fixture), feature, "--fixture", "--json")
        try:
            return result, json.loads(result.stdout)
        except Exception:
            self.fail(f"invalid backend JSON: {result.stdout!r}; {result.stderr!r}")

    def status(self, verify=True):
        result = self.run_tool("verify-standard" if verify else "status-standard", str(self.fixture), "--json")
        return result, json.loads(result.stdout)

    @property
    def cache(self):
        manifest = self.fixture / "packs/generations" / self.current_dir() / "generation.pplm"
        generation = hashlib.sha256(manifest.read_bytes()).hexdigest()
        return self.fixture / "var/cache/portable_runtime" / generation

    @property
    def payload(self):
        return self.cache / "payload"

    def assert_canary(self):
        self.assertEqual(hashlib.sha256((self.fixture / "var/data_user/canary.bin").read_bytes()).hexdigest(), self.canary)

    def file_states(self):
        return {str(path.relative_to(self.cache)): (path.read_bytes(), path.stat().st_mtime_ns)
                for path in self.cache.rglob("*") if path.is_file()}

    def test_lazy_base_is_cpu_only_and_excludes_root_layout_and_gpu_sets(self):
        self.prepare()
        result, status = self.status()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["cache_mode"], "lazy")
        self.assertTrue(status["prepared_cache"])
        self.assertTrue(status["can_launch"])
        self.assertEqual(status["lazy_cache_health"]["base"], "verified")
        self.assertEqual(status["backends"]["asr-cpu"]["state"], "verified")
        self.assertTrue(status["backends"]["asr-cpu"]["verified"])
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "absent")
        self.assertEqual(status["backends"]["asr-cuda"]["state"], "absent")
        for name in self.files:
            path = self.payload / name
            if name == "native/build/root-only.bin" or "ggml-vulkan" in name or "ggml-cuda" in name or "cublas" in name:
                self.assertFalse(path.exists(), name)
            elif name.startswith("native/build/asr_worker/") or not name.startswith("native/build/"):
                self.assertEqual(path.read_bytes(), self.files[name], name)
        self.assertRegex((self.cache / "complete.pplcache").read_text(),
                         "^" + self.generation + r"\nlazy-v1\n[0-9a-f]{64}\n$")
        self.assertTrue((self.cache / "backends/asr-cpu.complete").is_file())
        self.assert_canary()

    def test_ensure_backends_is_additive_idempotent_and_preserves_base(self):
        self.prepare()
        base_before = self.file_states()
        result, prepared = self.ensure("asr-vulkan")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(prepared["schema"], "pplstate-backend-v1")
        self.assertEqual(prepared["action"], "materialized")
        self.assertTrue(prepared["verified"])
        self.assertEqual((self.payload / "native/build/asr_worker/ggml-vulkan.dll").read_bytes(),
                         self.files["native/build/asr_worker/ggml-vulkan.dll"])
        self.assertFalse((self.payload / "native/build/asr_worker/ggml-cuda.dll").exists())
        for name, state in base_before.items():
            self.assertEqual(self.file_states()[name], state, name)
        first_vulkan = self.file_states()
        result, verified = self.ensure("asr-vulkan")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(verified["action"], "verified")
        self.assertEqual(self.file_states(), first_vulkan)

        result, cuda = self.ensure("asr-cuda")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(cuda["action"], "materialized")
        for name in ("ggml-cuda.dll", "cublas64_13.dll", "cublasLt64_13.dll"):
            self.assertEqual((self.payload / "native/build/asr_worker" / name).read_bytes(),
                             self.files["native/build/asr_worker/" + name])
        result, status = self.status()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "verified")
        self.assertEqual(status["backends"]["asr-cuda"]["state"], "verified")
        self.assertTrue(status["can_launch"])
        self.assert_canary()

    def test_corrupt_selected_volume_fails_without_backend_marker_or_base_loss(self):
        self.prepare()
        volume = self.fixture / "packs/generations" / self.current_dir() / "disk/v000000.pplv"
        data = bytearray(volume.read_bytes())
        data[-1] ^= 0xFF
        volume.write_bytes(data)
        result, failed = self.ensure("asr-vulkan")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(failed["action"], "none")
        self.assertFalse((self.cache / "backends/asr-vulkan.complete").exists())
        self.assertFalse((self.payload / "native/build/asr_worker/ggml-vulkan.dll").exists())
        _, status = self.status(verify=False)
        self.assertEqual(status["cache_mode"], "lazy")
        self.assertTrue(status["prepared_cache"])
        self.assertTrue(status["can_launch"])
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "absent")
        self.assert_canary()

    def test_unverified_physical_backend_file_does_not_claim_ready(self):
        self.prepare()
        target = self.payload / "native/build/asr_worker/ggml-vulkan.dll"
        target.write_bytes(self.files["native/build/asr_worker/ggml-vulkan.dll"])
        result, status = self.status()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("BACKEND_UNVERIFIED", status["issue_codes"])
        self.assertTrue(status["can_launch"])
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "invalid")
        result, prepared = self.ensure("asr-vulkan")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(prepared["action"], "materialized")
        result, status = self.status()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "verified")
        self.assert_canary()

    def test_concurrent_ensure_never_publishes_corrupt_feature(self):
        self.prepare()
        processes = [subprocess.Popen([str(EXECUTABLE), "ensure-backend-standard", str(self.fixture),
                                       "asr-vulkan", "--fixture", "--json"],
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                      encoding="utf-8", errors="replace") for _ in range(4)]
        results = [process.communicate(timeout=90) for process in processes]
        codes = [process.wait(timeout=10) for process in processes]
        self.assertTrue(any(code == 0 for code in codes), results)
        result, status = self.status()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "verified")
        self.assert_canary()

    def test_clear_cache_recreates_base_only(self):
        self.prepare()
        self.assertEqual(self.ensure("asr-vulkan")[0].returncode, 0)
        self.assertEqual(self.ensure("asr-cuda")[0].returncode, 0)
        import shutil
        shutil.rmtree(self.cache)
        result = self.transition("ready")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, status = self.status()
        self.assertEqual(status["cache_mode"], "lazy")
        self.assertTrue(status["can_launch"])
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "absent")
        self.assertEqual(status["backends"]["asr-cuda"]["state"], "absent")
        self.assert_canary()

    def test_generation_update_prepares_new_base_without_old_backends(self):
        self.prepare()
        self.assertEqual(self.ensure("asr-vulkan")[0].returncode, 0)
        self.assertEqual(self.transition("development").returncode, 0)
        (self.fixture / "src/app.py").write_bytes(b"print('two')\n")
        self.file_list.write_bytes(b"\0".join(name.encode() for name in self.files) + b"\0")
        self.pack()
        self.file_list.unlink()
        new_generation = hashlib.sha256((self.fixture / "packs/generations" / self.current_dir() / "generation.pplm").read_bytes()).hexdigest()
        self.assertNotEqual(new_generation, self.generation)
        result = self.transition("ready", yes=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        result = self.transition("ready")
        self.assertEqual(result.returncode, 0, result.stderr)
        _, status = self.status()
        self.assertEqual(status["generation_id"], new_generation)
        self.assertEqual(status["cache_mode"], "lazy")
        self.assertEqual(status["backends"]["asr-vulkan"]["state"], "absent")
        self.assertFalse((self.payload / "native/build/asr_worker/ggml-vulkan.dll").exists())
        self.assert_canary()

    def test_existing_full_cache_behavior_is_unchanged(self):
        self.assertEqual(self.transition("hybrid", yes=True).returncode, 0)
        result, status = self.status()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(status["cache_mode"], "full")
        self.assertTrue(status["can_launch"])
        for name in ("native/build/root-only.bin", "native/build/asr_worker/ggml-vulkan.dll",
                     "native/build/asr_worker/ggml-cuda.dll"):
            self.assertTrue((self.payload / name).is_file(), name)
        before = self.file_states()
        result, prepared = self.ensure("asr-vulkan")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertEqual(prepared["action"], "verified")
        self.assertEqual(self.file_states(), before)
        self.assert_canary()


if __name__ == "__main__":
    unittest.main(verbosity=2)
