from __future__ import annotations

import hashlib
import json
import os
import tempfile
import unittest
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[2]
EXECUTABLE = Path(os.environ["PURIPULY_PORTABLE_TOOL"]) if os.environ.get("PURIPULY_PORTABLE_TOOL") else (
    ROOT / "var/cache/portable_lzham/build/portable_archive.exe"
    if (ROOT / "var/cache/portable_lzham/build/portable_archive.exe").is_file()
    else ROOT / "tools/portable_runtime.exe"
)
TEST_TEMP = Path(os.environ["PURIPULY_CRLF_TEST_TEMP"]) if os.environ.get("PURIPULY_CRLF_TEST_TEMP") else None


def crlf(data: bytes) -> bytes:
    return data.replace(b"\r\n", b"\n").replace(b"\n", b"\r\n")


class LineEndingAdaptationTests(unittest.TestCase):
    def setUp(self):
        if not EXECUTABLE.is_file():
            self.skipTest(f"portable runtime not found: {EXECUTABLE}")
        if TEST_TEMP is not None:
            TEST_TEMP.mkdir(parents=True, exist_ok=True)
        self.temporary = tempfile.TemporaryDirectory(prefix="crlf-case-", dir=TEST_TEMP)
        self.fixture = Path(self.temporary.name)
        self.files = {
            "runtime/python/python.exe": b"fixture-python-exe",
            "runtime/python/python314.dll": b"fixture-python314-dll",
            "runtime/python/python314.zip": b"fixture-python314-zip",
            "runtime/python/python314._pth": b"python314.zip\n",
            "src/puripuly_heart/__init__.py": b"# fixture application package\n",
            "src/empty.py": b"",
            "native/build/native.bin": b"native\x00payload\n",
            "docs/prompts/prompt.txt": b"prompt\n",
            "start.cs": b"// fixture bootstrap\n",
            "README.md": b"fixture readme\n",
            "LICENSE": b"fixture license\n",
            "scripts/portable_lzham.ps1": b"# fixture build script\n",
            "native/portable_lzham/tool.cpp": b"// fixture native source\n",
            "native/portable_lzham/empty.txt": b"",
            "tools/portable_runtime.exe": EXECUTABLE.read_bytes(),
        }
        for name, data in self.files.items():
            path = self.fixture / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        self.user_file = self.fixture / "var/data_user/canary.bin"
        self.user_file.parent.mkdir(parents=True)
        self.user_file.write_bytes(b"user-data-must-not-change\x00")
        file_list = self.fixture / "files.zlist"
        file_list.write_bytes(b"\0".join(name.encode("utf-8") for name in self.files) + b"\0")
        packed = self.run_tool("pack02", str(self.fixture), str(file_list), str(self.fixture / "packs"))
        self.assertEqual(packed.returncode, 0, packed.stderr)
        file_list.unlink()
        state = self.fixture / "var/state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "mode").write_bytes(b"ready")
        for name in ("src/puripuly_heart/__init__.py", "src/empty.py", "native/build/native.bin", "docs/prompts/prompt.txt"):
            (self.fixture / name).unlink()
        self.pointer = (self.fixture / "packs/current").read_bytes().removesuffix(b"\n")

    def tearDown(self):
        self.temporary.cleanup()

    def run_tool(self, *arguments, timeout=60):
        return subprocess.run(
            [str(EXECUTABLE), *map(str, arguments)], capture_output=True, text=True,
            encoding="utf-8", errors="replace", timeout=timeout, check=False,
        )

    def verify_standard(self):
        result = self.run_tool("verify-standard", self.fixture, "--json")
        try:
            return result, json.loads(result.stdout)
        except Exception:
            self.fail(f"invalid JSON: {result.stdout!r}; stderr={result.stderr!r}")

    def convert_protected_text(self):
        names = (
            "runtime/python/python314._pth", "start.cs", "README.md", "LICENSE",
            "scripts/portable_lzham.ps1", "native/portable_lzham/tool.cpp",
        )
        for name in names:
            path = self.fixture / name
            path.write_bytes(crlf(path.read_bytes()))

    def test_current_accepts_lf_crlf_and_no_trailing_newline(self):
        for suffix in (b"\n", b"\r\n", b""):
            with self.subTest(directory="short", suffix=suffix):
                (self.fixture / "packs/current").write_bytes(self.pointer + suffix)
                result = self.run_tool("verify02", self.fixture / "packs")
                self.assertEqual(result.returncode, 0, result.stderr)

        short_root = self.fixture / "packs/generations" / self.pointer.decode("ascii")
        generation_id = hashlib.sha256((short_root / "generation.pplm").read_bytes()).hexdigest()
        short_root.rename(short_root.with_name(generation_id))
        for suffix in (b"\n", b"\r\n", b""):
            with self.subTest(directory="legacy-hash", suffix=suffix):
                (self.fixture / "packs/current").write_bytes(generation_id.encode("ascii") + suffix)
                result = self.run_tool("verify02", self.fixture / "packs")
                self.assertEqual(result.returncode, 0, result.stderr)

    def test_current_rejects_extra_content_and_malformed_ids(self):
        manifest = self.fixture / "packs/generations" / self.pointer.decode("ascii") / "generation.pplm"
        generation_id = hashlib.sha256(manifest.read_bytes()).hexdigest().encode("ascii")
        malformed = (
            b"", b"\n", self.pointer + b"\r", self.pointer + b"\n\n",
            self.pointer + b"\r\n\n", self.pointer + b"\n\r\n",
            self.pointer + b"\nextra", b"\n" + self.pointer + b"\n",
            self.pointer + b" \n", self.pointer.upper() + b"\n",
            b"v0000000a\n", b"v000000001\n", generation_id.upper() + b"\n",
            generation_id + b"\r", generation_id + b"extra\n",
        )
        for value in malformed:
            with self.subTest(value=value):
                (self.fixture / "packs/current").write_bytes(value)
                result = self.run_tool("verify02", self.fixture / "packs")
                self.assertNotEqual(result.returncode, 0)

    def test_protected_text_crlf_is_canonical_but_content_changes_fail(self):
        (self.fixture / "packs/current").write_bytes(self.pointer + b"\r\n")
        self.convert_protected_text()
        status = self.run_tool("status-standard", self.fixture, "--json")
        self.assertEqual(status.returncode, 0, status.stderr)
        self.assertNotIn("PAYLOAD_INVALID", json.loads(status.stdout)["issue_codes"])
        result, document = self.verify_standard()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(document["observed_state"], "ready")
        self.assertNotIn("PAYLOAD_INVALID", document["issue_codes"])

        readme = self.fixture / "README.md"
        converted = readme.read_bytes()
        readme.write_bytes(b"X" + converted[1:])
        result, document = self.verify_standard()
        self.assertEqual(result.returncode, 2)
        self.assertIn("PAYLOAD_INVALID", document["issue_codes"])
        readme.write_bytes(converted)
        result, _ = self.verify_standard()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_protected_binary_remains_byte_for_byte_strict(self):
        self.convert_protected_text()
        tool = self.fixture / "tools/portable_runtime.exe"
        original = tool.read_bytes()
        tool.write_bytes(bytes([original[0] ^ 1]) + original[1:])
        result, document = self.verify_standard()
        self.assertEqual(result.returncode, 2)
        self.assertIn("PAYLOAD_INVALID", document["issue_codes"])
        tool.write_bytes(original)
        result, _ = self.verify_standard()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_crlf_ready_to_unpacked_preserves_user_data_and_protected_bytes(self):
        (self.fixture / "packs/current").write_bytes(self.pointer + b"\r\n")
        self.convert_protected_text()
        protected_names = (
            "runtime/python/python314._pth", "start.cs", "README.md", "LICENSE",
            "scripts/portable_lzham.ps1", "native/portable_lzham/tool.cpp",
            "tools/portable_runtime.exe",
        )
        protected_before = {name: (self.fixture / name).read_bytes() for name in protected_names}
        user_before = self.user_file.read_bytes()
        result = self.run_tool(
            "transition-standard", self.fixture, "unpacked", "--fixture", "--yes", timeout=120,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        result, document = self.verify_standard()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(document["selected_mode"], "unpacked")
        self.assertEqual(document["observed_state"], "unpacked")
        self.assertTrue(document["can_launch"])
        for name, expected in protected_before.items():
            self.assertEqual((self.fixture / name).read_bytes(), expected, name)
        self.assertEqual(self.user_file.read_bytes(), user_before)
        self.assertEqual(
            (self.fixture / "src/puripuly_heart/__init__.py").read_bytes(),
            self.files["src/puripuly_heart/__init__.py"],
        )
        self.assertEqual((self.fixture / "native/build/native.bin").read_bytes(), self.files["native/build/native.bin"])
        self.assertEqual(list((self.fixture / "packs/generations").rglob("*.pplv")), [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
