from __future__ import annotations

import hashlib
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
EXECUTABLE = ROOT / "var" / "cache" / "portable_lzham" / "build" / "portable_archive.exe"
TEST_CACHE = ROOT / "var" / "cache" / "portable_lzham" / "tests"
STRESS = "--stress" in sys.argv
if STRESS:
    sys.argv.remove("--stress")


def parse_archive(path: Path):
    data = bytearray(path.read_bytes())
    manifest_size = struct.unpack_from("<Q", data, 32)[0]
    manifest = bytes(data[128 : 128 + manifest_size])
    payload = bytes(data[128 + manifest_size :])
    entries = []
    pos = 8
    while pos < len(manifest):
        path_size, reserved = struct.unpack_from("<II", manifest, pos)
        pos += 8
        size = struct.unpack_from("<Q", manifest, pos)[0]
        pos += 8
        digest = manifest[pos : pos + 32]
        pos += 32
        entry_path = manifest[pos : pos + path_size]
        pos += path_size
        if reserved:
            raise AssertionError("reserved manifest field is nonzero")
        entries.append([entry_path, size, digest])
    if pos != len(manifest):
        raise AssertionError("manifest parse overrun")
    return data, entries, payload


def write_mutated(source: Path, destination: Path, entries, payload, raw_size=None):
    header = parse_archive(source)[0][:128]
    manifest = bytearray(b"PPLMAN01")
    for path, size, digest in entries:
        manifest += struct.pack("<IIQ", len(path), 0, size)
        manifest += digest
        manifest += path
    struct.pack_into("<Q", header, 32, len(manifest))
    if raw_size is not None:
        struct.pack_into("<Q", header, 48, raw_size)
    header[64:96] = hashlib.sha256(manifest).digest()
    destination.write_bytes(header + manifest + payload)


def temporary_extractions(destination: Path):
    return list(destination.parent.glob("." + destination.name + ".tmp-*"))


def temporary_artifacts(artifact: Path):
    return list(artifact.parent.glob(artifact.name + ".tmp-*"))


class PortableLzhamTests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"build portable_lzham first: {EXECUTABLE}")
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="case-", dir=TEST_CACHE)
        self.work = Path(self.temporary.name)
        self.archive = self.work / "valid.pplpak"
        file_list = self.work / "files.zlist"
        file_list.write_bytes(b".gitattributes\0README.md\0pyproject.toml\0")
        self.run_tool("pack", str(ROOT), str(file_list), str(self.archive))

    def tearDown(self):
        self.temporary.cleanup()

    def run_tool(self, *arguments, timeout=15):
        return subprocess.run(
            [str(EXECUTABLE), *arguments],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
        )

    def assert_rejected(self, result, destination: Path, expected=None):
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertFalse(destination.exists())
        self.assertEqual(temporary_extractions(destination), [])
        if expected:
            self.assertIn(expected.lower(), result.stderr.lower())

    def mutated_archive(self, name, entries, payload, raw_size=None):
        archive = self.work / name
        write_mutated(self.archive, archive, entries, payload, raw_size)
        return archive

    def test_normal_verified_roundtrip_and_existing_destination(self):
        output = self.work / "output"
        result = self.run_tool("unpack", str(self.archive), str(output), str(ROOT))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("source_byte_comparison=PASS", result.stdout)
        self.assertIn("atomic_publish=PASS", result.stdout)
        second = self.run_tool("unpack", str(self.archive), str(output))
        self.assertNotEqual(second.returncode, 0)

    def test_zero_raw_size_rejects_excess_output_without_timeout(self):
        _, entries, payload = parse_archive(self.archive)
        empty = hashlib.sha256(b"").digest()
        entries = [[path, 0, empty] for path, size, digest in entries]
        archive = self.mutated_archive("raw-zero.pplpak", entries, payload, raw_size=0)
        output = self.work / "raw-zero-out"
        result = self.run_tool("unpack", str(archive), str(output), timeout=5)
        self.assert_rejected(result, output, "excess output")

    def test_reserved_device_names_are_rejected_case_insensitively(self):
        _, entries, payload = parse_archive(self.archive)
        reserved = [
            "con", "CoN", "prn.txt", "aux", "nul.dat", "conin$", "ConOut$.txt",
            "com0", "COM1", "lpt0", "lPt9", "com¹", "lpt²", "COM³", "LPT³",
        ]
        for index, name in enumerate(reserved):
            with self.subTest(name=name):
                changed = [
                    [name.encode("utf-8") if i == 1 else path, size, digest]
                    for i, (path, size, digest) in enumerate(entries)
                ]
                archive = self.mutated_archive(f"reserved-{index}.pplpak", changed, payload)
                output = self.work / f"reserved-{index}-out"
                result = self.run_tool("unpack", str(archive), str(output))
                self.assert_rejected(result, output, "reserved")

    def test_pack_rejects_traversal_and_case_collision(self):
        for name, contents in (("traversal", b"../escape\0"), ("collision", b"README.md\0readme.md\0")):
            with self.subTest(name=name):
                file_list = self.work / f"{name}.zlist"
                file_list.write_bytes(contents)
                artifact = self.work / f"{name}.pplpak"
                result = self.run_tool("pack", str(ROOT), str(file_list), str(artifact))
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(artifact.exists())
                self.assertEqual(temporary_artifacts(artifact), [])

    def test_corrupt_payload_is_rejected_without_output(self):
        data = bytearray(self.archive.read_bytes())
        data[-1] ^= 1
        archive = self.work / "corrupt.pplpak"
        archive.write_bytes(data)
        output = self.work / "corrupt-out"
        result = self.run_tool("unpack", str(archive), str(output))
        self.assert_rejected(result, output)

    def test_zero_length_files_and_unicode_destination(self):
        source = self.work / "source"
        (source / "dir").mkdir(parents=True)
        (source / "empty.bin").write_bytes(b"")
        (source / "dir" / "a.bin").write_bytes(b"alpha\n")
        (source / "dir" / "b.bin").write_bytes(b"beta beta beta\n")
        file_list = self.work / "zero-files.zlist"
        file_list.write_bytes(b"empty.bin\0dir/a.bin\0dir/b.bin\0")
        archive = self.work / "zero-files.pplpak"
        result = self.run_tool("pack", str(source), str(file_list), str(archive))
        self.assertEqual(result.returncode, 0, result.stderr)
        output = self.work / "вывод с пробелами"
        result = self.run_tool("unpack", str(archive), str(output), str(source))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("source_byte_comparison=PASS", result.stdout)
        self.assertEqual((output / "empty.bin").read_bytes(), b"")

    @unittest.skipUnless(STRESS, "large stress test; pass --stress to enable")
    def test_stress_pack_count_and_manifest_limits(self):
        count_list = self.work / "too-many-files.zlist"
        with count_list.open("wb") as stream:
            for _ in range(1_000_001):
                stream.write(b"README.md\0")
        artifact = self.work / "too-many-files.pplpak"
        result = self.run_tool("pack", str(ROOT), str(count_list), str(artifact), timeout=120)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("file count", result.stderr.lower())
        self.assertFalse(artifact.exists())
        self.assertEqual(temporary_artifacts(artifact), [])

        manifest_list = self.work / "oversize-manifest.zlist"
        with manifest_list.open("wb") as stream:
            for index in range(8200):
                stream.write(f"f{index:04d}".encode("ascii") + b"a" * 32700 + b"\0")
        artifact = self.work / "oversize-manifest.pplpak"
        result = self.run_tool("pack", str(ROOT), str(manifest_list), str(artifact), timeout=120)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("manifest", result.stderr.lower())
        self.assertFalse(artifact.exists())
        self.assertEqual(temporary_artifacts(artifact), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
