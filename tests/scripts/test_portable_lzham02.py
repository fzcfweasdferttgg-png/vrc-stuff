from __future__ import annotations

import hashlib
import json
import os
import shutil
import stat
import struct
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXECUTABLE = ROOT / "var" / "cache" / "portable_lzham" / "build" / "portable_archive.exe"
TEST_CACHE = ROOT / "var" / "cache" / "portable_lzham" / "tests02"


def current_dir_name(packs: Path) -> str:
    return (packs / "current").read_text(encoding="ascii").strip()


def current_id(packs: Path) -> str:
    manifest = packs / "generations" / current_dir_name(packs) / "generation.pplm"
    return hashlib.sha256(manifest.read_bytes()).hexdigest()


def read_manifest(packs: Path):
    generation = packs / "generations" / current_dir_name(packs)
    data = (generation / "generation.pplm").read_bytes()
    group_count, file_count, volume_count = struct.unpack_from("<QQQ", data, 40)
    pos = 128
    groups = []
    for _ in range(group_count):
        name_size, reserved = struct.unpack_from("<II", data, pos)
        pos += 8
        first_file, files, first_volume, volumes, raw_size = struct.unpack_from("<QQQQQ", data, pos)
        numeric_offset = pos
        pos += 40
        name = data[pos : pos + name_size].decode("utf-8")
        pos += name_size
        groups.append({"name": name, "first_file": first_file, "file_count": files,
                       "first_volume": first_volume, "volume_count": volumes, "raw_size": raw_size,
                       "file_count_offset": numeric_offset + 8, "volume_count_offset": numeric_offset + 24})
    files = []
    for _ in range(file_count):
        path_size, group = struct.unpack_from("<II", data, pos)
        pos += 8
        raw_offset, size = struct.unpack_from("<QQ", data, pos)
        pos += 16
        digest = data[pos : pos + 32]
        pos += 32
        path = data[pos : pos + path_size].decode("utf-8")
        pos += path_size
        files.append({"path": path, "group": group, "raw_offset": raw_offset,
                      "size": size, "sha256": digest})
    volumes = []
    for _ in range(volume_count):
        group, index = struct.unpack_from("<II", data, pos)
        pos += 8
        file_size_offset = pos + 16
        sha_offset = pos + 24
        raw_offset, raw_size, file_size = struct.unpack_from("<QQQ", data, pos)
        pos += 24
        digest = data[pos : pos + 32]
        pos += 32
        volumes.append({"group": group, "index": index, "raw_offset": raw_offset,
                        "raw_size": raw_size, "file_size": file_size, "sha256": digest,
                        "file_size_offset": file_size_offset, "sha_offset": sha_offset})
    if pos != len(data):
        raise AssertionError("manifest trailing data")
    return generation, groups, files, volumes


def volume_path(packs: Path, volume):
    generation, groups, _, _ = read_manifest(packs)
    group = groups[volume["group"]]
    return generation / group["name"] / f"v{volume['index']:06d}.pplv"


def snapshot(packs: Path):
    return {str(path.relative_to(packs)): path.read_bytes() for path in packs.rglob("*") if path.is_file()}


def rewrite_manifest(packs: Path, data: bytes):
    old_generation = packs / "generations" / current_dir_name(packs)
    new_id = hashlib.sha256(data).hexdigest()
    (old_generation / "generation.pplm").write_bytes(data)
    new_generation = packs / "generations" / new_id
    old_generation.rename(new_generation)
    (packs / "current").write_bytes(new_id.encode("ascii") + b"\n")


class PortableLzham02Tests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"build portable_lzham first: {EXECUTABLE}")
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="case-", dir=TEST_CACHE)
        self.work = Path(self.temporary.name)
        self.source = self.work / "source"
        for directory in ("runtime/python", "native/build", "docs/prompts", "src"):
            (self.source / directory).mkdir(parents=True, exist_ok=True)
        (self.source / "runtime/python/base.txt").write_bytes(b"python runtime\n")
        (self.source / "native/build/native.bin").write_bytes(b"native\x00payload\n")
        (self.source / "docs/prompts/prompt.txt").write_bytes(b"prompt\n")
        (self.source / "src/app.py").write_bytes(b"print('one')\n")
        (self.source / "empty.bin").write_bytes(b"")
        self.file_list = self.work / "files.zlist"
        self.file_list.write_bytes(b"\0".join((
            b"runtime/python/base.txt", b"native/build/native.bin", b"docs/prompts/prompt.txt",
            b"src/app.py", b"empty.bin")) + b"\0")
        self.packs = self.work / "packs"
        result = self.run_tool("pack02", str(self.source), str(self.file_list), str(self.packs))
        self.assertEqual(result.returncode, 0, result.stderr)

    def tearDown(self):
        self.temporary.cleanup()

    def run_tool(self, *arguments, timeout=30):
        return subprocess.run([str(EXECUTABLE), *arguments], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout, check=False)

    def assert_rejected(self, result, output):
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(output.exists())
        self.assertEqual(list(output.parent.glob("." + output.name + ".tmp-*")), [])

    def test_verified_unpack_and_independent_volume_decode(self):
        verified = self.run_tool("verify02", str(self.packs))
        self.assertEqual(verified.returncode, 0, verified.stderr)
        _, groups, _, volumes = read_manifest(self.packs)
        for group in groups:
            if group["volume_count"]:
                result = self.run_tool("check-volume02", str(self.packs), group["name"], "0")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("independent_decode=PASS", result.stdout)
        for volume in volumes:
            self.assertLessEqual(volume["file_size"], 96 * 1024 * 1024)
        output = self.work / "вывод с пробелами"
        result = self.run_tool("unpack02", str(self.packs), str(output), str(self.source))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("source_byte_comparison=PASS", result.stdout)
        self.assertEqual((output / "empty.bin").read_bytes(), b"")

    def test_deterministic_double_pack_and_idempotent_reuse(self):
        other = self.work / "packs-other"
        result = self.run_tool("pack02", str(self.source), str(self.file_list), str(other))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(current_id(self.packs), current_id(other))
        self.assertEqual(snapshot(self.packs), snapshot(other))
        before = snapshot(self.packs)
        result = self.run_tool("pack02", str(self.source), str(self.file_list), str(self.packs))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(snapshot(self.packs), before)

    def test_third_party_prefix_requires_directory_boundary(self):
        (self.source / "native/third_party/lzham").mkdir(parents=True)
        (self.source / "native/third_party/lzham/LICENSE").write_bytes(b"vendor license\n")
        (self.source / "native/third_partyz").mkdir()
        (self.source / "native/third_partyz/lookalike.txt").write_bytes(b"not vendor payload\n")
        self.file_list.write_bytes(self.file_list.read_bytes() +
            b"native/third_party/lzham/LICENSE\0native/third_partyz/lookalike.txt\0")
        result = self.run_tool("pack02", str(self.source), str(self.file_list), str(self.packs))
        self.assertEqual(result.returncode, 0, result.stderr)
        _, _, files, _ = read_manifest(self.packs)
        groups = {file["path"]: file["group"] for file in files}
        self.assertEqual(groups["native/third_party/lzham/LICENSE"], 1)
        self.assertEqual(groups["native/third_partyz/lookalike.txt"], 2)

    def test_python_transient_bytecode_is_excluded_from_packaging(self):
        cache = self.source / "src/__pycache__"
        cache.mkdir()
        (cache / "app.cpython-314.pyc").write_bytes(b"transient bytecode")
        (self.source / "src/app.pyc").write_bytes(b"legacy transient bytecode")
        (self.source / "src/app.pyo").write_bytes(b"legacy optimized bytecode")
        self.file_list.write_bytes(self.file_list.read_bytes() +
            b"src/__pycache__/app.cpython-314.pyc\0src/app.pyc\0src/app.pyo\0")
        result = self.run_tool("pack02", str(self.source), str(self.file_list), str(self.packs))
        self.assertEqual(result.returncode, 0, result.stderr)
        _, _, files, _ = read_manifest(self.packs)
        paths = {file["path"] for file in files}
        self.assertIn("src/app.py", paths)
        self.assertNotIn("src/__pycache__/app.cpython-314.pyc", paths)
        self.assertNotIn("src/app.pyc", paths)
        self.assertNotIn("src/app.pyo", paths)

    def test_short_generation_names_and_migration_preserve_content(self):
        self.assertRegex(current_dir_name(self.packs), r"^v\d{8}$")
        old_id = current_id(self.packs)
        short_dir = current_dir_name(self.packs)
        short_root = self.packs / "generations" / short_dir
        rewrite_manifest(self.packs, (short_root / "generation.pplm").read_bytes())
        old_dir = current_dir_name(self.packs)
        self.assertEqual(old_dir, old_id)
        old_root = self.packs / "generations" / old_dir
        before = {str(path.relative_to(old_root)): path.read_bytes()
                  for path in old_root.rglob("*") if path.is_file()}

        planned = self.run_tool("migrate02", str(self.packs))
        self.assertEqual(planned.returncode, 0, planned.stderr)
        planned_json = json.loads(planned.stdout)
        self.assertEqual(planned_json["result"], "planned")
        self.assertEqual(planned_json["generation_id"], old_id)
        self.assertEqual(planned_json["from"], old_dir)
        self.assertEqual(planned_json["to"], "v00000001")
        self.assertEqual(current_dir_name(self.packs), old_dir)

        migrated = self.run_tool("migrate02", str(self.packs), "--apply")
        self.assertEqual(migrated.returncode, 0, migrated.stderr)
        migrated_json = json.loads(migrated.stdout)
        self.assertEqual(migrated_json["result"], "migrated")
        self.assertEqual(migrated_json["generation_id"], old_id)
        self.assertEqual(migrated_json["to"], "v00000001")
        self.assertEqual(current_dir_name(self.packs), "v00000001")
        self.assertEqual(current_id(self.packs), old_id)
        self.assertFalse(old_root.exists())
        new_root = self.packs / "generations" / "v00000001"
        after = {str(path.relative_to(new_root)): path.read_bytes()
                 for path in new_root.rglob("*") if path.is_file()}
        self.assertEqual(after, before)
        self.assertEqual(self.run_tool("verify02", str(self.packs)).returncode, 0)

        again = self.run_tool("migrate02", str(self.packs), "--apply")
        self.assertNotEqual(again.returncode, 0)
        self.assertEqual(json.loads(again.stdout)["result"], "already-short")
        self.assertEqual(current_dir_name(self.packs), "v00000001")

        # Legacy full-hash pointers and directories remain readable.
        rewrite_manifest(self.packs, (new_root / "generation.pplm").read_bytes())
        self.assertEqual(current_dir_name(self.packs), old_id)
        self.assertEqual(current_id(self.packs), old_id)
        self.assertEqual(self.run_tool("verify02", str(self.packs)).returncode, 0)

    def test_migrate_finalized_manifest_only_generation(self):
        generation_id = current_id(self.packs)
        manifest = (self.packs / "generations" / current_dir_name(self.packs) / "generation.pplm").read_bytes()
        packs = self.work / "finalized-packs"
        generation_dir = packs / "generations" / generation_id
        generation_dir.mkdir(parents=True)
        (generation_dir / "generation.pplm").write_bytes(manifest)
        (packs / "current").write_bytes(generation_id.encode("ascii") + b"\n")
        state = self.work / "var/state"
        state.mkdir(parents=True)
        (state / "packs-finalized").write_bytes(generation_id.encode("ascii") + b"\n")

        planned = self.run_tool("migrate02", str(packs))
        self.assertEqual(planned.returncode, 0, planned.stderr)
        document = json.loads(planned.stdout)
        self.assertEqual(document["result"], "planned")
        self.assertEqual(document["verification"], "finalized-manifest-only")
        self.assertEqual(document["to"], "v00000001")
        self.assertEqual((packs / "current").read_text().strip(), generation_id)

        migrated = self.run_tool("migrate02", str(packs), "--apply")
        self.assertEqual(migrated.returncode, 0, migrated.stderr)
        document = json.loads(migrated.stdout)
        self.assertEqual(document["result"], "migrated")
        self.assertEqual(document["verification"], "finalized-manifest-only")
        self.assertEqual((packs / "current").read_text().strip(), "v00000001")
        self.assertEqual(hashlib.sha256((packs / "generations" / "v00000001" / "generation.pplm").read_bytes()).hexdigest(), generation_id)
        self.assertEqual((state / "packs-finalized").read_text().strip(), generation_id)

    def test_source_edit_rebuilds_only_sources_group(self):
        before_generation, _, _, before_volumes = read_manifest(self.packs)
        old_id = current_id(self.packs)
        before_disk = {v["index"]: volume_path(self.packs, v).read_bytes()
                       for v in before_volumes if v["group"] == 1}
        (self.source / "src/app.py").write_bytes(b"print('two, changed')\n")
        changed = self.packs
        result = self.run_tool("pack02", str(self.source), str(self.file_list), str(changed))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("reused_groups=python,disk", result.stdout)
        self.assertNotEqual(old_id, current_id(changed))
        _, _, _, after_volumes = read_manifest(changed)
        after_disk = {v["index"]: volume_path(changed, v).read_bytes()
                      for v in after_volumes if v["group"] == 1}
        self.assertEqual(before_disk, after_disk)

    def test_boundary_empty_and_independent_second_volume(self):
        source = self.work / "boundary-source"
        (source / "src").mkdir(parents=True)
        (source / "src/exact.bin").write_bytes(bytes(range(256)) * 65536)
        (source / "src/after.bin").write_bytes(b"X")
        (source / "empty.bin").write_bytes(b"")
        file_list = self.work / "boundary.zlist"
        file_list.write_bytes(b"src/exact.bin\0src/after.bin\0empty.bin\0")
        packs = self.work / "boundary-packs"
        result = self.run_tool("pack02", str(source), str(file_list), str(packs), timeout=120)
        self.assertEqual(result.returncode, 0, result.stderr)
        _, _, _, volumes = read_manifest(packs)
        self.assertEqual([v["raw_size"] for v in volumes], [16 * 1024 * 1024, 1])
        result = self.run_tool("check-volume02", str(packs), "sources", "1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("raw_bytes=1", result.stdout)
        output = self.work / "boundary-output"
        result = self.run_tool("unpack02", str(packs), str(output), str(source))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((output / "src/exact.bin").stat().st_size, 16 * 1024 * 1024)

    def test_corrupt_missing_and_extra_volumes_fail_closed(self):
        _, _, _, volumes = read_manifest(self.packs)
        target = volumes[0]
        for mode in ("corrupt", "missing", "extra"):
            with self.subTest(mode=mode):
                packs = self.work / f"packs-{mode}"
                shutil.copytree(self.packs, packs)
                if mode == "corrupt":
                    path = volume_path(packs, target)
                    data = bytearray(path.read_bytes())
                    data[-1] ^= 1
                    path.write_bytes(data)
                elif mode == "missing":
                    volume_path(packs, target).unlink()
                else:
                    generation, groups, _, _ = read_manifest(packs)
                    (generation / groups[0]["name"] / "v999999.pplv").write_bytes(b"unexpected")
                result = self.run_tool("verify02", str(packs))
                self.assertNotEqual(result.returncode, 0)
                output = self.work / f"{mode}-output"
                result = self.run_tool("unpack02", str(packs), str(output))
                self.assert_rejected(result, output)

    def test_orphan_staging_and_current_publication_failure_preserve_old_generation(self):
        old_id = current_id(self.packs)
        old_current = (self.packs / "current").read_bytes()
        orphan = self.packs / "generations" / ".pplpak02-staging-orphan"
        orphan.mkdir()
        (orphan / "garbage").write_bytes(b"incomplete")
        self.assertEqual(self.run_tool("verify02", str(self.packs)).returncode, 0)

        (self.source / "src/app.py").write_bytes(b"print('new generation')\n")
        os.chmod(self.packs / "current", stat.S_IREAD)
        try:
            result = self.run_tool("pack02", str(self.source), str(self.file_list), str(self.packs))
        finally:
            os.chmod(self.packs / "current", stat.S_IREAD | stat.S_IWRITE)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.packs / "current").read_bytes(), old_current)
        self.assertEqual(current_id(self.packs), old_id)
        self.assertEqual(self.run_tool("verify02", str(self.packs)).returncode, 0)

    def test_pack_rejects_traversal_without_changing_current(self):
        before = (self.packs / "current").read_bytes()
        bad_list = self.work / "traversal.zlist"
        bad_list.write_bytes(b"../escape\0")
        result = self.run_tool("pack02", str(self.source), str(bad_list), str(self.packs))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual((self.packs / "current").read_bytes(), before)
    def test_last_group_counts_cannot_exceed_manifest_vectors(self):
        for mode in ("file_count", "volume_count"):
            with self.subTest(mode=mode):
                packs = self.work / f"packs-bad-{mode}"
                shutil.copytree(self.packs, packs)
                generation, groups, _, _ = read_manifest(packs)
                data = bytearray((generation / "generation.pplm").read_bytes())
                group = groups[-1]
                if mode == "file_count":
                    offset = group["file_count_offset"]
                    value = group["file_count"] + 1
                else:
                    offset = group["volume_count_offset"]
                    value = group["volume_count"] + 1
                struct.pack_into("<Q", data, offset, value)
                rewrite_manifest(packs, bytes(data))
                result = self.run_tool("verify02", str(packs))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("vector bounds", result.stderr)
                output = self.work / f"bad-{mode}-output"
                result = self.run_tool("unpack02", str(packs), str(output))
                self.assert_rejected(result, output)

    def test_trailing_compressed_payload_is_rejected_by_verify_and_unpack(self):
        packs = self.work / "packs-trailing-payload"
        shutil.copytree(self.packs, packs)
        generation, _, _, volumes = read_manifest(packs)
        volume = volumes[0]
        path = volume_path(packs, volume)
        data = bytearray(path.read_bytes())
        data += b"X"
        struct.pack_into("<Q", data, 48, len(data) - 64)
        path.write_bytes(data)

        manifest = bytearray((generation / "generation.pplm").read_bytes())
        struct.pack_into("<Q", manifest, 72, struct.unpack_from("<Q", manifest, 72)[0] + 1)
        struct.pack_into("<Q", manifest, volume["file_size_offset"], len(data))
        manifest[volume["sha_offset"] : volume["sha_offset"] + 32] = hashlib.sha256(data).digest()
        rewrite_manifest(packs, bytes(manifest))

        result = self.run_tool("verify02", str(packs))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("trailing compressed payload", result.stderr)
        output = self.work / "trailing-payload-output"
        result = self.run_tool("unpack02", str(packs), str(output))
        self.assert_rejected(result, output)
        self.assertIn("trailing compressed payload", result.stderr)


if __name__ == "__main__":
    unittest.main(verbosity=2)
