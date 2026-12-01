from __future__ import annotations

import hashlib
import json
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXECUTABLE = ROOT / "var" / "cache" / "portable_lzham" / "build" / "portable_archive.exe"
TEST_CACHE = ROOT / "var" / "cache" / "portable_lzham" / "tests-update"


def current_dir_name(packs: Path) -> str:
    return (packs / "current").read_text(encoding="ascii").strip()


def current_id(packs: Path) -> str:
    manifest = packs / "generations" / current_dir_name(packs) / "generation.pplm"
    return hashlib.sha256(manifest.read_bytes()).hexdigest()


def snapshot(root: Path):
    return {
        str(path.relative_to(root)): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in root.rglob("*") if path.is_file()
    }


class PortableUpdateTests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"build portable_lzham first: {EXECUTABLE}")
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="case-", dir=TEST_CACHE)
        self.work = Path(self.temporary.name)
        self.source = self.work / "source"
        self.packs = self.work / "packs"
        self.files = {
            "runtime/python/base.txt": b"python runtime\n",
            "native/build/native.bin": b"native\x00payload\n",
            "docs/prompts/prompt.txt": b"prompt\n",
            "src/app.py": b"print('one')\n",
            "empty.bin": b"",
        }
        for name, data in self.files.items():
            path = self.source / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        self.file_list = self.work / "files.zlist"
        self.file_list.write_bytes(b"\0".join(name.encode() for name in self.files) + b"\0")
        result = self.run_tool("pack02", str(self.source), str(self.file_list), str(self.packs))
        self.assertEqual(result.returncode, 0, result.stderr)

    def tearDown(self):
        self.temporary.cleanup()

    def run_tool(self, *arguments, timeout=30):
        return subprocess.run(
            [str(EXECUTABLE), *arguments], capture_output=True, text=True,
            encoding="utf-8", errors="replace", timeout=timeout, check=False,
        )

    def update(self, *options):
        result = self.run_tool(
            "update02", str(self.source), str(self.file_list), str(self.packs), *options, "--json"
        )
        try:
            document = json.loads(result.stdout)
        except Exception:
            self.fail(f"invalid JSON: {result.stdout!r}; stderr={result.stderr!r}")
        return result, document

    def test_dry_run_and_status_are_read_only_and_identify_changed_groups(self):
        before = snapshot(self.packs)
        generation = current_id(self.packs)
        result, document = self.update("--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(document["schema"], "pplpak-update-v1")
        self.assertTrue(document["dry_run"])
        self.assertFalse(document["status"])
        self.assertFalse(document["would_publish"])
        self.assertEqual(document["generation_id"], generation)
        self.assertEqual(document["reused_groups"], ["python", "disk", "sources"])
        self.assertEqual(document["rebuilt_groups"], [])
        self.assertEqual(snapshot(self.packs), before)

        (self.source / "src/app.py").write_bytes(b"print('two, changed')\n")
        result, document = self.update("--status", "--cleanup")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(document["status"])
        self.assertFalse(document["dry_run"])
        self.assertTrue(document["would_publish"])
        self.assertTrue(document["cleanup_requested"])
        self.assertEqual(document["reused_groups"], ["python", "disk"])
        self.assertEqual(document["rebuilt_groups"], ["sources"])
        self.assertEqual(snapshot(self.packs), before)

    def test_incremental_update_reuses_unchanged_bytes_and_cleans_after_success(self):
        old_id = current_id(self.packs)
        old_root = self.packs / "generations" / current_dir_name(self.packs)
        unchanged = {
            str(path.relative_to(old_root)): path.read_bytes()
            for group in ("python", "disk") for path in (old_root / group).rglob("*.pplv")
        }
        unknown = self.packs / "generations" / ("f" * 64)
        unknown.mkdir()
        (unknown / "keep.txt").write_bytes(b"not a recognized generation")
        (self.source / "src/app.py").write_bytes(b"print('two, changed')\n")

        result, document = self.update("--cleanup")
        self.assertEqual(result.returncode, 0, result.stderr)
        new_id = current_id(self.packs)
        self.assertNotEqual(new_id, old_id)
        self.assertEqual(document["generation_id"], new_id)
        self.assertEqual(document["reused_groups"], ["python", "disk"])
        self.assertEqual(document["rebuilt_groups"], ["sources"])
        self.assertTrue(document["deep_verification"])
        self.assertTrue(document["current_atomic_publish"])
        self.assertEqual(document["old_generations_removed"], 1)
        self.assertFalse(old_root.exists())
        self.assertEqual((unknown / "keep.txt").read_bytes(), b"not a recognized generation")
        new_root = self.packs / "generations" / current_dir_name(self.packs)
        for relative, data in unchanged.items():
            self.assertEqual((new_root / relative).read_bytes(), data, relative)
        verified = self.run_tool("verify02", str(self.packs))
        self.assertEqual(verified.returncode, 0, verified.stderr)

    def test_full_rebuild_is_deterministic_and_never_cleans_active_generation(self):
        before = snapshot(self.packs)
        generation = current_id(self.packs)
        result, document = self.update("--full", "--cleanup")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(document["generation_id"], generation)
        self.assertEqual(document["reused_groups"], [])
        self.assertEqual(document["rebuilt_groups"], ["python", "disk", "sources"])
        self.assertTrue(document["full_rebuild"])
        self.assertEqual(document["old_generations_removed"], 0)
        self.assertEqual(snapshot(self.packs), before)
        self.assertEqual(len(list((self.packs / "generations").iterdir())), 1)

    def test_failed_update_preserves_current_and_all_old_generations(self):
        first_id = current_id(self.packs)
        first_dir = current_dir_name(self.packs)
        (self.source / "src/app.py").write_bytes(b"print('two')\n")
        result, _ = self.update()
        self.assertEqual(result.returncode, 0, result.stderr)
        second_id = current_id(self.packs)
        second_dir = current_dir_name(self.packs)
        self.assertNotEqual(first_id, second_id)
        before = snapshot(self.packs)

        bad_list = self.work / "bad.zlist"
        bad_list.write_bytes(b"../outside\0")
        result = self.run_tool(
            "update02", str(self.source), str(bad_list), str(self.packs), "--cleanup", "--json"
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(current_id(self.packs), second_id)
        self.assertEqual(snapshot(self.packs), before)
        self.assertTrue((self.packs / "generations" / current_dir_name(self.packs)).is_dir())
        self.assertTrue((self.packs / "generations" / first_dir).is_dir())
        self.assertTrue((self.packs / "generations" / second_dir).is_dir())


if __name__ == "__main__":
    unittest.main(verbosity=2)
