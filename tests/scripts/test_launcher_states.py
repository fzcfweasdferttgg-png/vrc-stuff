from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "start.cs"
CACHE = ROOT / "var" / "cache" / "portable_lzham"
EXPERIMENTAL = CACHE / "start-experimental.exe"
NATIVE_FIXTURE = CACHE / "build" / "portable_archive.exe"
TEST_CACHE = CACHE / "tests-launcher"
CSC = Path(os.environ.get("WINDIR", r"C:\Windows")) / "Microsoft.NET/Framework64/v4.0.30319/csc.exe"


def file_snapshot(root: Path, include_logs=False):
    return {
        str(path.relative_to(root)): hashlib.sha256(path.read_bytes()).hexdigest()
        for path in root.rglob("*") if path.is_file()
        # Log files are launcher-written user data; mutation tests may exclude
        # them, while read-only tests include everything to prove zero writes.
        if include_logs
        or "var{}data_user{}logs".format(os.sep, os.sep) not in str(path.relative_to(root))
    }


def compile_cs(source: Path, output: Path, references=()):
    output.parent.mkdir(parents=True, exist_ok=True)
    arguments = [
        str(CSC), "-nologo", "-codepage:65001", "-target:winexe",
        "-platform:anycpu", "-optimize+", f"-out:{output}",
    ]
    arguments.extend(f"-r:{name}" for name in references)
    arguments.append(str(source))
    result = subprocess.run(arguments, capture_output=True, text=True, errors="replace", timeout=60, check=False)
    if result.returncode != 0:
        raise AssertionError(f"C# compilation failed:\n{result.stdout}\n{result.stderr}")


class ExperimentalLauncherTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        compile_cs(
            SOURCE, EXPERIMENTAL,
            ("System.dll", "System.Drawing.dll", "System.Windows.Forms.dll", "System.Core.dll", "System.Web.Extensions.dll"),
        )

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="case with spaces ", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        self.launcher = self.fixture / "start.exe"
        shutil.copy2(EXPERIMENTAL, self.launcher)

    def tearDown(self):
        self.temporary.cleanup()

    def run_launcher(self, *arguments, development=False, fixture_gate=False, stub_mode=None):
        environment = os.environ.copy()
        environment.pop("PURIPULY_PORTABLE_STATE_DEV", None)
        environment.pop("PURIPULY_PORTABLE_FIXTURE", None)
        environment.pop("STUB_MODE", None)
        if development:
            environment["PURIPULY_PORTABLE_STATE_DEV"] = "1"
        if fixture_gate:
            environment["PURIPULY_PORTABLE_FIXTURE"] = "1"
        if stub_mode is not None:
            environment["STUB_MODE"] = stub_mode
        return subprocess.run(
            [str(self.launcher), *arguments], capture_output=True, text=True,
            encoding="utf-8", errors="replace", timeout=60, check=False, env=environment,
        )

    def install_development_tool(self):
        if not NATIVE_FIXTURE.is_file():
            self.skipTest(f"build portable_lzham first: {NATIVE_FIXTURE}")
        destination = self.fixture / "var/cache/portable_lzham/build/portable_archive.exe"
        destination.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(NATIVE_FIXTURE, destination)
        return destination

    def build_standard_fixture(self):
        """Isolated standard-v1 Development fixture, mirroring
        tests/scripts/test_portable_lzham_standard.py."""
        tool = self.install_development_tool()
        for directory in ("runtime/python", "native/build", "docs/prompts", "src"):
            (self.fixture / directory).mkdir(parents=True, exist_ok=True)
        files = {
            "runtime/python/base.txt": b"python runtime\n",
            "runtime/python/python.exe": b"python\n",
            "runtime/python/pythonw.exe": b"pythonw\n",
            "runtime/python/python314.dll": b"python314 dll\n",
            "runtime/python/python314.zip": b"python314 zip\n",
            "runtime/python/python314._pth": b"python314._pth\n",
            "runtime/python/cached_source_bootstrap.py": b"# fixture bootstrap\n",
            "runtime/python/portable_bootstrap.py": b"# fixture portable bootstrap\n",
            "native/build/native.bin": b"native\x00payload\n",
            "docs/prompts/prompt.txt": b"prompt\n",
            "src/puripuly_heart/__init__.py": b"# fixture package\n",
            "src/app.py": b"print('one')\n",
            "start.exe": b"fixture-bootstrap",
            "start.cs": b"// fixture bootstrap\n",
            "docs/portable.md": b"fixture documentation\n",
            "README.md": b"fixture readme\n",
            "native/third_party/lzham/LICENSE": b"fixture vendor license\n",
            "native/third_party/lzham/include/lzham.h": b"// fixture vendor header\n",
            "native/third_party/lzham/lzhamlib/lzham_lib.cpp": b"// fixture vendor source\n",
            "native/portable_lzham/tool.txt": b"fixture tool source\n",
        }
        # start.exe belongs to the launcher copy, not the retired payload.
        files.pop("start.exe")
        for name, data in files.items():
            path = self.fixture / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
        user = self.fixture / "var/data_user"
        user.mkdir(parents=True, exist_ok=True)
        (user / "canary.bin").write_bytes(b"standard-user-canary\x00")
        canary = hashlib.sha256((user / "canary.bin").read_bytes()).hexdigest()
        file_list = self.fixture / "files.zlist"
        file_list.write_bytes(b"\0".join(name.encode("utf-8") for name in files) + b"\0")
        result = subprocess.run(
            [str(tool), "pack02", str(self.fixture), str(file_list), str(self.fixture / "packs")],
            capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=60, check=False,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        file_list.unlink()
        state = self.fixture / "var/state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "mode").write_bytes(b"development")
        return files, canary

    def assert_canary(self, canary):
        actual = hashlib.sha256((self.fixture / "var/data_user/canary.bin").read_bytes()).hexdigest()
        self.assertEqual(actual, canary)

    def skip_if_unsupported_transition(self, result):
        if result.returncode != 0 and "UNSUPPORTED_TRANSITION" in result.stderr:
            self.skipTest("native tool does not implement this transition edge yet")

    def install_production_stub(self, **config):
        """Configurable production-tool stand-in at tools/portable_runtime.exe.

        The stub never requires environment variables, accepts --production,
        records its arguments, and serves status JSON from the given config:
        observed/selected/can_launch/pack_python/pack_disk/pack_sources/
        generation/fail_transition. It proves which arguments the launcher
        passes to the production tool without performing transitions.
        """
        source = self.fixture / "native-stub.cs"
        source.write_text(r'''
using System;
using System.IO;
class NativeStub
{
    static int Main(string[] args)
    {
        string command = args.Length > 0 ? args[0] : "";
        File.WriteAllText(Path.Combine(Environment.CurrentDirectory, "native-args.txt"), String.Join(" ", args));
        File.AppendAllText(Path.Combine(Environment.CurrentDirectory, "native-log.txt"), String.Join(" ", args) + "\n");
        File.WriteAllText(Path.Combine(Environment.CurrentDirectory, "native-opid.txt"),
            Environment.GetEnvironmentVariable("PURIPULY_OPERATION_ID") ?? "");
        string configPath = Path.Combine(Environment.CurrentDirectory, "stub-config.txt");
        string observed = "ready", selected = "ready", generation = "gen-stub", fail = "", legacy = "";
        bool canLaunch = true, transitionOk = true, emitEmpty = false, failStatus = false;
        bool prepared = true, firstRun = false;
        string packPython = "verified", packDisk = "verified", packSources = "verified";
        if (File.Exists(configPath))
        {
            foreach (string line in File.ReadAllLines(configPath))
            {
                int cut = line.IndexOf('=');
                if (cut < 0) continue;
                string key = line.Substring(0, cut).Trim();
                string value = line.Substring(cut + 1).Trim();
                if (key == "observed") observed = value;
                else if (key == "selected") selected = value;
                else if (key == "generation") generation = value;
                else if (key == "can_launch") canLaunch = value == "true";
                else if (key == "prepared_cache") prepared = value == "true";
                else if (key == "first_run") firstRun = value == "true";
                else if (key == "legacy") legacy = value;
                else if (key == "transition_ok") transitionOk = value == "true";
                else if (key == "fail_transition") fail = value;
                else if (key == "emit_empty") emitEmpty = value == "true";
                else if (key == "fail_status") failStatus = value == "true";
                else if (key == "pack_python") packPython = value;
                else if (key == "pack_disk") packDisk = value;
                else if (key == "pack_sources") packSources = value;
            }
        }
        if (emitEmpty) return 0;
        if (failStatus)
        {
            Console.Error.WriteLine("native-error");
            return 7;
        }
        if (command == "transition-standard" || command == "finalize-standard")
        {
            if (!transitionOk)
            {
                Console.Error.WriteLine(fail.Length > 0 ? fail : "STUB_TRANSITION_FAILED");
                return 2;
            }
            string target = args.Length > 2 ? args[2] : "finalize";
            if (target == "ready")
            {
                bool preparing = selected == "ready";
                File.WriteAllText(configPath, "observed=ready\nselected=ready\ncan_launch=" + (preparing ? "true" : "false")
                    + "\nprepared_cache=" + (preparing ? "true" : "false") + "\nfirst_run=" + (preparing ? "false" : "true")
                    + "\nlegacy=" + legacy + "\n");
            }
            else if (target == "development" || target == "unpacked")
            {
                File.WriteAllText(configPath, "observed=" + target + "\nselected=" + target
                    + "\ncan_launch=true\nprepared_cache=false\nfirst_run=false\nlegacy=\n");
            }
            Console.WriteLine("transition=PASS layout=standard-v1 target=" + target);
            return 0;
        }
        Console.WriteLine("{\"schema\":\"pplstate-status-v1\",\"command\":\"" + command
            + "\",\"observed_state\":\"" + observed + "\",\"selected_mode\":\"" + selected
            + "\",\"generation_id\":\"" + generation + "\",\"can_launch\":" + (canLaunch ? "true" : "false")
            + ",\"first_run\":" + (firstRun ? "true" : "false")
            + ",\"prepared_cache\":" + (prepared ? "true" : "false")
            + ",\"legacy_selected_mode\":" + (legacy.Length > 0 ? "\"" + legacy + "\"" : "null")
            + ",\"operation\":{\"state\":\"idle\",\"journal_present\":false}"
            + ",\"issue_codes\":[]"
            + ",\"pack_health\":{\"python\":\"" + packPython + "\",\"disk\":\"" + packDisk
            + "\",\"sources\":\"" + packSources + "\"}}");
        return 0;
    }
}
''', encoding="utf-8")
        compile_cs(source, self.fixture / "tools/portable_runtime.exe", ("System.dll", "System.Core.dll"))
        if config:
            self.configure_production_stub(**config)

    def configure_production_stub(self, **config):
        lines = [f"{key}={value}" for key, value in config.items()]
        (self.fixture / "stub-config.txt").write_text("\n".join(lines) + "\n", encoding="utf-8")

    def native_args(self):
        return self.without_op_id((self.fixture / "native-args.txt").read_text(encoding="utf-8"))

    def native_log(self):
        return [self.without_op_id(line) for line in
                (self.fixture / "native-log.txt").read_text(encoding="utf-8").splitlines()]

    @staticmethod
    def without_op_id(line):
        # The launcher appends its correlation flag to every native call;
        # argument assertions ignore it, and dedicated logging tests cover it.
        return re.sub(r" --operation-id [0-9a-f]{32}$", "", line)

    def native_log_raw(self):
        return (self.fixture / "native-log.txt").read_text(encoding="utf-8").splitlines()

    def read_log_records(self):
        path = self.fixture / "var/data_user/logs/portable.log"
        self.assertTrue(path.is_file(), f"missing log: {path}")
        records = []
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.strip():
                records.append(json.loads(line))
        return records

    def install_recording_fixture_stub(self):
        """A recording stand-in for the development build: proves which arguments
        the launcher passes to the fixture tool without performing transitions."""
        source = self.fixture / "fixture-stub.cs"
        source.write_text(r'''
using System;
using System.IO;
class FixtureStub
{
    static int Main(string[] args)
    {
        string command = args.Length > 0 ? args[0] : "";
        File.WriteAllText(Path.Combine(Environment.CurrentDirectory, "fixture-args.txt"), String.Join(" ", args));
        File.AppendAllText(Path.Combine(Environment.CurrentDirectory, "fixture-log.txt"), String.Join(" ", args) + "\n");
        if (command == "transition-standard")
            Console.WriteLine("transition=PASS layout=standard-v1 target=" + (args.Length > 2 ? args[2] : ""));
        else if (File.Exists("fixture-status.json"))
            Console.Write(File.ReadAllText("fixture-status.json"));
        else
            Console.WriteLine("{\"schema\":\"pplstate-status-v1\",\"command\":\"" + command + "\",\"observed_state\":\"development\",\"selected_mode\":\"development\",\"can_launch\":true,\"first_run\":false,\"prepared_cache\":false,\"legacy_selected_mode\":null,\"operation\":{\"state\":\"idle\"},\"issue_codes\":[]}");
        return 0;
    }
}
''', encoding="utf-8")
        compile_cs(source, self.fixture / "var/cache/portable_lzham/build/portable_archive.exe",
                   ("System.dll", "System.Core.dll"))

    def test_missing_tool_returns_structured_error_without_gui(self):
        result = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(result.returncode, 2, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["schema"], "pplstate-launcher-v1")
        self.assertEqual(document["command"], "status-standard")
        self.assertEqual(document["issue_codes"], ["RUNTIME_TOOL_UNAVAILABLE"])

    def test_development_fallback_is_opt_in_and_read_only(self):
        self.install_development_tool()
        required = (
            "runtime/python/python.exe", "runtime/python/python314.dll",
            "runtime/python/python314.zip", "runtime/python/python314._pth",
            "src/puripuly_heart/__init__.py",
        )
        for relative in required:
            path = self.fixture / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"ordinary fixture payload\n")
        before = file_snapshot(self.fixture)

        rejected = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(rejected.returncode, 2)
        self.assertEqual(json.loads(rejected.stdout)["issue_codes"], ["RUNTIME_TOOL_UNAVAILABLE"])
        self.assertEqual(file_snapshot(self.fixture), before)

        status = self.run_launcher("--cli", "status", "--json", development=True)
        self.assertEqual(status.returncode, 0, status.stderr)
        document = json.loads(status.stdout)
        self.assertEqual(document["schema"], "pplstate-status-v1")
        self.assertEqual(document["layout"], "standard-v1")
        self.assertEqual(document["command"], "status-standard")
        self.assertEqual(document["observed_state"], "ordinary")
        self.assertTrue(document["can_launch"])
        self.assertEqual(file_snapshot(self.fixture), before)

        checked = self.run_launcher("--cli", "check", "--json", development=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertEqual(json.loads(checked.stdout)["command"], "verify-standard")
        self.assertEqual(file_snapshot(self.fixture), before)

    def test_production_forwarding_and_check_alias(self):
        self.install_production_stub()
        status = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(status.returncode, 0, status.stderr)
        self.assertEqual(json.loads(status.stdout)["command"], "status-standard")
        self.assertEqual(self.native_args(), f"status-standard {self.fixture} --json")

        checked = self.run_launcher("--cli", "check", "--json")
        self.assertEqual(checked.returncode, 0, checked.stderr)
        self.assertEqual(json.loads(checked.stdout)["command"], "verify-standard")
        self.assertEqual(self.native_args(), f"verify-standard {self.fixture} --json")

    def test_empty_output_failure_and_native_exit_propagation_with_spaces(self):
        self.install_production_stub(emit_empty="true")
        empty = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(empty.returncode, 2, empty.stderr)
        document = json.loads(empty.stdout)
        self.assertEqual(document["schema"], "pplstate-launcher-v1")
        self.assertEqual(document["issue_codes"], ["RUNTIME_TOOL_FAILED"])
        self.assertEqual(self.native_args(), f"status-standard {self.fixture} --json")

        self.install_production_stub(fail_status="true")
        nonzero = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(nonzero.returncode, 7)
        self.assertEqual(nonzero.stderr.strip(), "native-error")

    def test_unimplemented_commands_are_rejected_without_execution(self):
        self.install_production_stub()
        marker = self.fixture / "native-args.txt"
        for arguments in (
            ("--cli", "transition", "ready", "--yes"),
            ("--cli", "transition-standard", str(self.fixture), "ready", "--fixture", "--yes"),
            ("--cli", "ensure-hybrid", "--json"),
            ("--cli", "finalize", "--delete-packs", "--yes", "--json"),
            ("--cli", "status", "--fixture"),
            ("--cli", "unknown", "--json"),
            ("--cli", "set", "ready", "--bogus"),
            ("--cli", "set", "ready", "--yes", "--yes"),
            ("--cli", "set", "development", "--maybe"),
            ("--cli", "set", "hybrid"),
            ("--cli", "set", "hybrid", "--yes", "--json"),
            ("--cli", "finalize-legacy", "--bogus"),
            ("--cli", "finalize-legacy", "--yes", "--yes"),
            ("--cli", "log-path", "--bogus"),
        ):
            result = self.run_launcher(*arguments)
            self.assertEqual(result.returncode, 2)
            self.assertFalse(marker.exists())
            self.assertIn("Usage:", result.stderr)

    def test_cli_set_maintains_first_run_flag(self):
        # The explicit first-run flag accelerates only the GUI first-run
        # decision: the launcher writes it after successful transitions,
        # keeps it only for a Compact installation, and never writes it for
        # rejected commands.
        self.install_production_stub(observed="development", selected="development")
        flag_path = self.fixture / "var" / "state" / "launcher.json"

        rejected = self.run_launcher("--cli", "set", "ready", "--json")
        self.assertEqual(rejected.returncode, 2)
        self.assertEqual(json.loads(rejected.stdout)["issue_codes"], ["CONFIRMATION_REQUIRED"])
        self.assertFalse(flag_path.exists())

        accepted = self.run_launcher("--cli", "set", "ready", "--yes", "--json")
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        document = json.loads(flag_path.read_text(encoding="utf-8"))
        self.assertEqual(document["schema"], "pplstate-launcher-state-v1")
        self.assertEqual(document["state_hint"], "ready")
        self.assertIs(document["first_run_ready"], True)

        # A rejected command after a successful one leaves the flag untouched.
        rejected_again = self.run_launcher("--cli", "set", "unpacked", "--json")
        self.assertEqual(rejected_again.returncode, 2)
        self.assertEqual(json.loads(rejected_again.stdout)["issue_codes"], ["CONFIRMATION_REQUIRED"])
        self.assertEqual(json.loads(flag_path.read_text(encoding="utf-8"))["state_hint"], "ready")

        # The Full installation clears the first-run claim.
        full = self.run_launcher("--cli", "set", "unpacked", "--yes", "--json")
        self.assertEqual(full.returncode, 0, full.stderr)
        document = json.loads(flag_path.read_text(encoding="utf-8"))
        self.assertEqual(document["state_hint"], "unpacked")
        self.assertIs(document["first_run_ready"], False)

        # Ready self-preparation produces a launchable Compact cache and clears it too.
        self.install_production_stub(
            observed="ready", selected="ready", can_launch="false",
            prepared_cache="false", first_run="true",
        )
        compact = self.run_launcher("--cli", "prepare", "--json")
        self.assertEqual(compact.returncode, 0, compact.stderr)
        document = json.loads(flag_path.read_text(encoding="utf-8"))
        self.assertEqual(document["state_hint"], "ready")
        self.assertIs(document["first_run_ready"], False)
        self.assertIs(document["prepared_cache"], True)

    def test_cli_set_requires_fixture_gate_and_exact_value(self):
        files, _ = self.build_standard_fixture()
        before = file_snapshot(self.fixture)
        for target in ("ready", "unpacked", "development"):
            result = self.run_launcher("--cli", "set", target, "--yes", "--json")
            self.assertEqual(result.returncode, 2, result.stderr)
            document = json.loads(result.stdout)
            self.assertEqual(document["schema"], "pplstate-launcher-v1")
            self.assertEqual(document["command"], "transition-standard")
            self.assertEqual(document["target"], target)
            self.assertEqual(document["result"], "rejected")
            self.assertEqual(document["issue_codes"], ["MUTATION_GATE_REQUIRED"])
            self.assertTrue(result.stderr.strip())
        # Only the exact value "1" opens the gate.
        environment = os.environ.copy()
        for wrong in ("0", "true", "yes"):
            environment["PURIPULY_PORTABLE_FIXTURE"] = wrong
            result = subprocess.run(
                [str(self.launcher), "--cli", "set", "ready", "--yes", "--json"],
                capture_output=True, text=True, encoding="utf-8", errors="replace",
                timeout=60, check=False, env=environment,
            )
            self.assertEqual(result.returncode, 2, wrong)
            self.assertEqual(json.loads(result.stdout)["issue_codes"], ["MUTATION_GATE_REQUIRED"])
        # Nothing was mutated and the fixture tool was never executed.
        self.assertEqual(file_snapshot(self.fixture), before)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assertTrue((self.fixture / "src/app.py").exists())

    def test_cli_set_without_env_uses_production_tool_and_never_fixture(self):
        # Ordinary users need no environment variable: a production tool at
        # tools/portable_runtime.exe is used for mutations with --production
        # and never receives --fixture.
        self.install_production_stub(observed="development", selected="development")
        result = self.run_launcher("--cli", "set", "ready", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(
            f"transition-standard {self.fixture} ready --production --yes",
            self.native_log(),
        )

        # Destructive targets still require --yes even with the production tool.
        self.install_production_stub(observed="development", selected="development")
        rejected = self.run_launcher("--cli", "set", "ready", "--json")
        self.assertEqual(rejected.returncode, 2)
        self.assertEqual(json.loads(rejected.stdout)["issue_codes"], ["CONFIRMATION_REQUIRED"])
        rejected_unpacked = self.run_launcher("--cli", "set", "unpacked", "--json")
        self.assertEqual(rejected_unpacked.returncode, 2)
        self.assertEqual(json.loads(rejected_unpacked.stdout)["issue_codes"], ["CONFIRMATION_REQUIRED"])

    def test_cli_set_unpacked_is_single_command_with_integrated_pack_deletion(self):
        # The native Unpacked transition integrates pack deletion: the launcher
        # sends exactly one transition command and never chains finalize.
        self.install_production_stub(observed="development", selected="development")
        accepted = self.run_launcher("--cli", "set", "unpacked", "--yes")
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        mutations = [line for line in self.native_log()
                     if line.startswith(("transition-standard", "finalize-standard"))]
        self.assertEqual(
            mutations,
            [f"transition-standard {self.fixture} unpacked --production --yes"],
        )

    def test_cli_finalize_legacy_recovers_intermediate_unpacked(self):
        # finalize-standard is legacy recovery only: it finalizes an
        # intermediate Unpacked copy that still retains pack volumes, and is
        # never part of the normal transition graph.
        self.install_production_stub(observed="unpacked", selected="unpacked")
        accepted = self.run_launcher("--cli", "finalize-legacy", "--yes", "--json")
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(json.loads(accepted.stdout)["result"], "ok")
        self.assertEqual(
            self.native_args(),
            f"finalize-standard {self.fixture} --delete-packs --production --yes",
        )

        # A finalized Unpacked (volumes already absent) has nothing to recover.
        self.install_production_stub(
            observed="unpacked", selected="unpacked",
            pack_python="absent", pack_disk="absent", pack_sources="absent",
        )
        before = len(self.native_log())
        rejected = self.run_launcher("--cli", "finalize-legacy", "--yes", "--json")
        self.assertEqual(rejected.returncode, 2)
        self.assertEqual(json.loads(rejected.stdout)["issue_codes"], ["UNSUPPORTED_TRANSITION"])
        self.assertFalse(any(line.startswith("finalize-standard") for line in self.native_log()[before:]))

        # Any other state is rejected too, and --yes is required.
        self.install_production_stub(observed="ready", selected="ready", legacy="hybrid")
        rejected = self.run_launcher("--cli", "finalize-legacy", "--yes", "--json")
        self.assertEqual(json.loads(rejected.stdout)["issue_codes"], ["UNSUPPORTED_TRANSITION"])
        self.install_production_stub(observed="unpacked", selected="unpacked")
        unconfirmed = self.run_launcher("--cli", "finalize-legacy", "--json")
        self.assertEqual(unconfirmed.returncode, 2)
        self.assertEqual(json.loads(unconfirmed.stdout)["issue_codes"], ["CONFIRMATION_REQUIRED"])

    def test_cli_log_path_locates_log_without_creating_it(self):
        result = self.run_launcher("--cli", "log-path")
        self.assertEqual(result.returncode, 0, result.stderr)
        expected = self.fixture / "var" / "data_user" / "logs" / "portable.log"
        self.assertEqual(result.stdout.strip(), str(expected))
        self.assertFalse(expected.exists())
        self.assertFalse(expected.parent.exists())

        documented = self.run_launcher("--cli", "log-path", "--json")
        self.assertEqual(documented.returncode, 0, documented.stderr)
        document = json.loads(documented.stdout)
        self.assertEqual(document["schema"], "pplstate-launcher-v1")
        self.assertEqual(document["command"], "log-path")
        self.assertEqual(document["path"], str(expected))
        self.assertFalse(expected.parent.exists())

    def test_read_only_commands_create_no_log_and_stay_read_only(self):
        # status/check/verify, launch-command, and log-path must perform zero
        # portable.log creation/appends/rotation — even on failure — so they
        # keep working on read-only media.
        self.install_production_stub(observed="development", selected="development")
        python_dir = self.fixture / "runtime/python"
        python_dir.mkdir(parents=True, exist_ok=True)
        (python_dir / "python.exe").write_bytes(b"python\n")
        (python_dir / "pythonw.exe").write_bytes(b"pythonw\n")
        before = file_snapshot(self.fixture, include_logs=True)
        stub_artifacts = ("native-args.txt", "native-log.txt", "native-opid.txt")

        status = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(status.returncode, 0, status.stderr)
        checked = self.run_launcher("--cli", "check", "--json")
        self.assertEqual(checked.returncode, 0, checked.stderr)
        verified = self.run_launcher("--cli", "verify", "--json")
        self.assertEqual(verified.returncode, 0, verified.stderr)
        launch = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(launch.returncode, 0, launch.stderr)
        located = self.run_launcher("--cli", "log-path")
        self.assertEqual(located.returncode, 0, located.stderr)

        self.assertFalse((self.fixture / "var/data_user/logs").exists())
        after = file_snapshot(self.fixture, include_logs=True)
        for artifact in stub_artifacts:
            before.pop(artifact, None)
            after.pop(artifact, None)
        self.assertEqual(after, before)

        # A failing read-only command still creates no log.
        self.install_production_stub(emit_empty="true")
        failed = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(failed.returncode, 2)
        self.assertFalse((self.fixture / "var/data_user/logs").exists())

    def test_log_created_with_operation_linkage(self):
        self.install_production_stub(observed="development", selected="development")
        result = self.run_launcher("--cli", "set", "ready", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)

        records = self.read_log_records()
        self.assertTrue(records, "log is empty")
        for record in records:
            self.assertEqual(record["schema"], "pplstate-log-v1")
            self.assertIn(record["level"], ("info", "error"))
            self.assertTrue(record["event"])
            self.assertRegex(record["ts"], r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$")
            if record["event"] != "launcher_start":
                self.assertRegex(record["operation_id"], r"^[0-9a-f]{32}$")

        events = [record["event"] for record in records]
        self.assertIn("launcher_start", events)
        self.assertIn("operation_begin", events)
        self.assertIn("operation_result", events)
        self.assertIn("native_invoke", events)
        self.assertIn("native_result", events)

        # One operation_id links the whole CLI invocation, the native child saw
        # the same id through its environment, and no argv flag is used.
        operations = [record for record in records if record["event"] == "operation_begin"]
        self.assertEqual(len(operations), 1)
        operation_id = operations[0]["operation_id"]
        self.assertEqual(
            (self.fixture / "native-opid.txt").read_text(encoding="utf-8"), operation_id)
        for line in self.native_log_raw():
            self.assertNotIn("--operation-id", line)
        linked = [record for record in records if record["event"].startswith(("operation_", "native_"))]
        self.assertTrue(linked)
        for record in linked:
            self.assertEqual(record["operation_id"], operation_id)

        invokes = [record for record in records if record["event"] == "native_invoke"]
        self.assertTrue(any("--production" in record["data"]["arguments"] for record in invokes))
        self.assertTrue(any("transition-standard" in record["data"]["arguments"] for record in invokes))

        results = [record for record in records if record["event"] == "native_result"]
        self.assertTrue(any(record["data"]["exit_code"] == 0 for record in results))
        self.assertTrue(any(record["data"]["stdout"] for record in results))
        finished = [record for record in records if record["event"] == "operation_result"]
        self.assertEqual(finished[-1]["data"]["success"], True)

    def test_log_records_native_failure_details(self):
        self.install_production_stub(
            observed="development", selected="development",
            transition_ok="false", fail_transition="PACK_INVALID",
        )
        result = self.run_launcher("--cli", "set", "ready", "--yes")
        self.assertNotEqual(result.returncode, 0)

        records = self.read_log_records()
        failures = [record for record in records if record["event"] == "native_result"
                    and record["level"] == "error"]
        self.assertTrue(failures, "expected an error native_result record")
        self.assertEqual(failures[-1]["data"]["exit_code"], result.returncode)
        self.assertIn("PACK_INVALID", failures[-1]["data"]["stderr"])
        finished = [record for record in records if record["event"] == "operation_result"]
        self.assertEqual(finished[-1]["level"], "error")
        self.assertEqual(finished[-1]["data"]["success"], False)

    def test_log_contains_no_secret_or_environment_values(self):
        marker = "ppl-marker-7f3a9c1e-secret-value"
        environment = os.environ.copy()
        environment["PURIPULY_TEST_SECRET_MARKER"] = marker
        self.install_production_stub(observed="development", selected="development")
        result = subprocess.run(
            [str(self.launcher), "--cli", "set", "ready", "--yes"],
            capture_output=True, text=True, encoding="utf-8", errors="replace",
            timeout=60, check=False, env=environment,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        path = self.fixture / "var/data_user/logs/portable.log"
        self.assertTrue(path.is_file())
        content = path.read_text(encoding="utf-8")
        self.assertNotIn(marker, content)
        # No environment blocks: common variable names with values never appear.
        self.assertNotIn("PURIPULY_TEST_SECRET_MARKER", content)
        self.assertNotIn("=C:\\", content)

    def test_log_rotates_when_oversized(self):
        self.install_production_stub(observed="development", selected="development")
        log_dir = self.fixture / "var/data_user/logs"
        log_dir.mkdir(parents=True, exist_ok=True)
        filler = b"x" * 65536
        with open(log_dir / "portable.log", "wb") as handle:
            for _ in range(10):
                handle.write(filler)
        (log_dir / "portable.log.1").write_bytes(b"older-archive\n")
        self.assertGreater((log_dir / "portable.log").stat().st_size, 512 * 1024)

        result = self.run_launcher("--cli", "set", "ready", "--yes")
        self.assertEqual(result.returncode, 0, result.stderr)

        # The oversized active file moved to .1 and the previous .1 to .2.
        archive = log_dir / "portable.log.1"
        self.assertTrue(archive.is_file())
        self.assertGreater(archive.stat().st_size, 512 * 1024)
        self.assertEqual((log_dir / "portable.log.2").read_bytes(), b"older-archive\n")
        current = log_dir / "portable.log"
        self.assertLess(current.stat().st_size, 65536)
        for line in current.read_text(encoding="utf-8").splitlines():
            if line.strip():
                self.assertEqual(json.loads(line)["schema"], "pplstate-log-v1")

    def test_log_correlates_native_writer_records(self):
        # End-to-end against the real native build: the native tool appends its
        # own operation_start/operation_result records sharing the launcher's
        # operation id, with the installation path redacted from arguments.
        files, canary = self.build_standard_fixture()
        result = self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.assertEqual(result.returncode, 0, result.stderr)

        records = self.read_log_records()
        launcher_ops = [r for r in records if r["event"] == "operation_begin"]
        self.assertEqual(len(launcher_ops), 1)
        operation_id = launcher_ops[0]["operation_id"]

        native_records = [r for r in records if r["event"] in ("operation_start", "operation_result")
                          and "process_id" in r]
        self.assertTrue(native_records, "native writer produced no log records")
        for record in native_records:
            self.assertEqual(record["schema"], "pplstate-log-v1")
            self.assertEqual(record["operation_id"], operation_id)
            self.assertEqual(record["command"], "transition-standard")
            self.assertNotIn(str(self.fixture), json.dumps(record))
            self.assertIn("<root>", json.dumps(record))
        self.assertEqual(
            [r["event"] for r in native_records], ["operation_start", "operation_result"])
        self.assertTrue(native_records[-1]["result"] in ("ok", "success", "passed"), native_records[-1])
        self.assert_canary(canary)

    def test_log_failure_is_nonfatal(self):
        # A file named "logs" blocks the log directory: logging must disable
        # itself and every operation must still succeed.
        data_user = self.fixture / "var/data_user"
        data_user.mkdir(parents=True, exist_ok=True)
        (data_user / "logs").write_bytes(b"blocking file\n")
        self.install_production_stub(observed="development", selected="development")

        status = self.run_launcher("--cli", "status", "--json")
        self.assertEqual(status.returncode, 0, status.stderr)
        self.assertEqual(json.loads(status.stdout)["command"], "status-standard")

        mutation = self.run_launcher("--cli", "set", "ready", "--yes")
        self.assertEqual(mutation.returncode, 0, mutation.stderr)
        self.assertFalse((self.fixture / "var/data_user/logs/portable.log").exists())

    def test_cli_set_enforces_terminal_transition_graph(self):
        # Legacy raw Hybrid is public Ready with only Ready self-repair;
        # Unpacked has no transitions.
        self.install_production_stub(
            observed="ready", selected="ready", legacy="hybrid", can_launch="true"
        )
        for target in ("unpacked", "development"):
            result = self.run_launcher("--cli", "set", target, "--yes", "--json")
            self.assertEqual(result.returncode, 2, target)
            document = json.loads(result.stdout)
            self.assertEqual(document["result"], "rejected")
            self.assertEqual(document["issue_codes"], ["UNSUPPORTED_TRANSITION"])
            # Graph violations are rejected launcher-side: no mutation call.
            self.assertFalse(any(line.startswith("transition-standard") for line in self.native_log()))
        repaired = self.run_launcher("--cli", "set", "ready", "--json")
        self.assertEqual(repaired.returncode, 0, repaired.stderr)
        mutations = [line for line in self.native_log()
                     if line.startswith(("transition-standard", "finalize-standard"))]
        self.assertIn(f"transition-standard {self.fixture} ready --production", mutations)

        self.install_production_stub(observed="unpacked", selected="unpacked")
        for target in ("ready", "development"):
            result = self.run_launcher("--cli", "set", target, "--yes", "--json")
            self.assertEqual(result.returncode, 2, target)
            self.assertEqual(json.loads(result.stdout)["issue_codes"], ["UNSUPPORTED_TRANSITION"])

    def test_cli_set_allows_all_development_edges_and_ready_edges(self):
        for target in ("ready", "unpacked"):
            self.install_production_stub(observed="development", selected="development")
            # Development transitions are destructive in the native contract
            # and use --yes for every target.
            result = self.run_launcher("--cli", "set", target, "--yes")
            self.assertEqual(result.returncode, 0, f"{target}: {result.stderr}")
            mutations = [line for line in self.native_log()
                         if line.startswith(("transition-standard", "finalize-standard"))]
            self.assertIn(f"transition-standard {self.fixture} {target} --production --yes", mutations)
            self.assertTrue(any("--production" in line for line in mutations))
            self.assertFalse(any("--fixture" in line for line in mutations))

        for target in ("ready", "unpacked", "development"):
            self.install_production_stub(observed="ready", selected="ready")
            arguments = ("--cli", "set", target, "--yes") if target == "unpacked" else ("--cli", "set", target)
            result = self.run_launcher(*arguments)
            self.assertEqual(result.returncode, 0, f"{target}: {result.stderr}")
            mutations = [line for line in self.native_log()
                         if line.startswith(("transition-standard", "finalize-standard"))]
            expected = (f"transition-standard {self.fixture} {target} --production --yes"
                        if target == "unpacked" else f"transition-standard {self.fixture} {target} --production")
            self.assertIn(expected, mutations)

    def test_cli_set_ready_requires_yes_even_gated(self):
        self.build_standard_fixture()
        for arguments in (("--cli", "set", "ready", "--json"), ("--cli", "set", "ready")):
            result = self.run_launcher(*arguments, fixture_gate=True)
            self.assertEqual(result.returncode, 2, result.stderr)
            if "--json" in arguments:
                document = json.loads(result.stdout)
                self.assertEqual(document["result"], "rejected")
                self.assertEqual(document["issue_codes"], ["CONFIRMATION_REQUIRED"])
            self.assertIn("--yes", result.stderr)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assertTrue((self.fixture / "src/app.py").exists())

        accepted = self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertIn("transition=PASS", accepted.stdout)
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")

    def test_cli_set_forwards_fixture_arguments_to_development_tool(self):
        self.install_recording_fixture_stub()
        accepted = self.run_launcher("--cli", "set", "ready", "--yes", "--json", fixture_gate=True)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(json.loads(accepted.stdout)["result"], "ok")
        # The flag refresh probes status after the transition, so assert on the
        # recorded invocation log rather than the last-call file.
        fixture_log = [
            self.without_op_id(line)
            for line in (self.fixture / "fixture-log.txt").read_text(encoding="utf-8").splitlines()
        ]
        self.assertIn(f"transition-standard {self.fixture} ready --fixture --yes", fixture_log)
        self.assertIn(f"status-standard {self.fixture} --json", fixture_log)

        (self.fixture / "fixture-status.json").write_text(json.dumps({
            "schema": "pplstate-status-v1", "command": "status-standard",
            "observed_state": "ready", "selected_mode": "ready", "can_launch": False,
            "first_run": True, "prepared_cache": False, "legacy_selected_mode": None,
            "operation": {"state": "idle"}, "issue_codes": [],
        }), encoding="utf-8")
        prepared = self.run_launcher("--cli", "prepare", fixture_gate=True)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        fixture_log = [
            self.without_op_id(line)
            for line in (self.fixture / "fixture-log.txt").read_text(encoding="utf-8").splitlines()
        ]
        self.assertIn(f"transition-standard {self.fixture} ready --fixture", fixture_log)

    def test_cli_set_standard_chain_end_to_end(self):
        files, canary = self.build_standard_fixture()

        # The fixture gate alone also enables the read-only development tool.
        status = self.run_launcher("--cli", "status", "--json", fixture_gate=True)
        self.assertEqual(status.returncode, 0, status.stderr)
        document = json.loads(status.stdout)
        self.assertEqual(document["observed_state"], "development")
        self.assertTrue(document["can_launch"])
        self.assertEqual(document["layout"], "standard-v1")

        ready = self.run_launcher("--cli", "set", "ready", "--yes", "--json", fixture_gate=True)
        self.assertEqual(ready.returncode, 0, ready.stderr)
        self.assertEqual(json.loads(ready.stdout)["result"], "ok")
        checked = self.run_launcher("--cli", "check", "--json", fixture_gate=True)
        self.assertEqual(checked.returncode, 0, checked.stderr)
        ready_doc = json.loads(checked.stdout)
        self.assertEqual(ready_doc["observed_state"], "ready")
        self.assertFalse(ready_doc["can_launch"])
        # Ready retirement follows the finalized STANDARD_STATE protected list:
        # the CPython executables and both cached-source bootstrap modules stay;
        # ordinary payload under runtime/src/docs-prompts/native-build is retired.
        retired_files = (
            "runtime/python/base.txt",
            "src/", "docs/prompts/", "native/build/",
        )
        for name, data in files.items():
            path = self.fixture / name
            if name.startswith(retired_files):
                self.assertFalse(path.exists(), name)
            else:
                self.assertEqual(path.read_bytes(), data, name)
        self.assert_canary(canary)

        compact = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(compact.returncode, 0, compact.stderr)
        compact_doc = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(compact_doc["observed_state"], "ready")
        self.assertIsNone(compact_doc["legacy_selected_mode"])
        self.assertTrue(compact_doc["prepared_cache"])
        self.assertFalse(compact_doc["first_run"])
        self.assertTrue(compact_doc["can_launch"])
        cache = self.fixture / "var/cache/portable_runtime" / compact_doc["generation_id"] / "payload"
        self.assertTrue((cache / "runtime/python/base.txt").exists())
        # Ready self-preparation materializes all groups: sources live in the
        # generation cache while the root payload stays retired. Fast status
        # reports structurally-ok, verify-standard reports verified.
        self.assertIn(compact_doc["cache_health"]["sources"], ("structurally-ok", "verified"))
        self.assertEqual((cache / "src/app.py").read_bytes(), files["src/app.py"])
        self.assert_canary(canary)

    def test_cli_set_unpacked_direct_includes_pack_finalization(self):
        files, canary = self.build_standard_fixture()
        accepted = self.run_launcher("--cli", "set", "unpacked", "--yes", "--json", fixture_gate=True)
        self.skip_if_unsupported_transition(accepted)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        verified = json.loads(self.run_launcher("--cli", "verify", "--json", fixture_gate=True).stdout)
        self.assertEqual(verified["observed_state"], "unpacked")
        self.assertTrue(verified["can_launch"])
        for name, data in files.items():
            self.assertEqual((self.fixture / name).read_bytes(), data, name)
        # The Unpacked user transition deleted the pack volumes.
        self.assertEqual(set(verified["pack_health"].values()), {"absent"})
        self.assertTrue((self.fixture / "packs/current").exists())
        self.assert_canary(canary)

    def test_cli_set_ready_to_unpacked_direct(self):
        files, canary = self.build_standard_fixture()
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        accepted = self.run_launcher("--cli", "set", "unpacked", "--yes", fixture_gate=True)
        self.skip_if_unsupported_transition(accepted)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        verified = json.loads(self.run_launcher("--cli", "verify", "--json", fixture_gate=True).stdout)
        self.assertEqual(verified["observed_state"], "unpacked")
        self.assertTrue(verified["can_launch"])
        self.assertEqual(set(verified["pack_health"].values()), {"absent"})
        self.assert_canary(canary)

    def test_cli_set_ready_to_development_restores_payload(self):
        files, canary = self.build_standard_fixture()
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        accepted = self.run_launcher("--cli", "set", "development", fixture_gate=True)
        self.skip_if_unsupported_transition(accepted)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(status["observed_state"], "development")
        self.assertTrue(status["can_launch"])
        for name, data in files.items():
            self.assertEqual((self.fixture / name).read_bytes(), data, name)
        self.assert_canary(canary)

    def test_cli_set_hybrid_is_rejected_without_mutation(self):
        files, canary = self.build_standard_fixture()
        rejected = self.run_launcher("--cli", "set", "hybrid", "--yes", fixture_gate=True)
        self.assertEqual(rejected.returncode, 2, rejected.stderr)
        self.assertIn("Usage:", rejected.stderr)
        status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(status["observed_state"], "development")
        self.assertTrue(status["can_launch"])
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assertEqual((self.fixture / "src/app.py").read_bytes(), files["src/app.py"])
        self.assert_canary(canary)

    def test_cli_set_dirty_and_unowned_refusal_then_retry(self):
        files, canary = self.build_standard_fixture()
        modified = self.fixture / "src/app.py"
        unowned = self.fixture / "src/unowned.py"
        modified.write_bytes(b"print('two')\n")
        unowned.write_bytes(b"unowned\n")

        refused = self.run_launcher("--cli", "set", "ready", "--yes", "--json", fixture_gate=True)
        self.assertEqual(refused.returncode, 2, refused.stderr)
        document = json.loads(refused.stdout)
        self.assertEqual(document["result"], "failed")
        self.assertEqual(document["exit_code"], 2)
        self.assertIn("DEVELOPMENT_DIRTY", refused.stderr)
        self.assertTrue(modified.is_file())
        self.assertTrue(unowned.is_file())
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assert_canary(canary)

        modified.write_bytes(files["src/app.py"])
        unowned.unlink()
        accepted = self.run_launcher("--cli", "set", "ready", "--yes", "--json", fixture_gate=True)
        self.assertEqual(accepted.returncode, 0, accepted.stderr)
        self.assertEqual(json.loads(accepted.stdout)["result"], "ok")
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"ready")
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assertFalse((self.fixture / "src/app.py").exists())
        self.assert_canary(canary)

    def test_cli_prepare_requires_fixture_gate(self):
        self.build_standard_fixture()
        result = self.run_launcher("--cli", "prepare", "--json")
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["command"], "prepare")
        self.assertEqual(document["result"], "rejected")
        self.assertEqual(document["issue_codes"], ["MUTATION_GATE_REQUIRED"])
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assertTrue((self.fixture / "src/app.py").exists())

    def test_cli_prepare_repairs_cleared_compact_cache(self):
        files, canary = self.build_standard_fixture()
        ready = self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.assertEqual(ready.returncode, 0, ready.stderr)
        prepared = self.run_launcher("--cli", "prepare", fixture_gate=True)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(status["observed_state"], "ready")
        self.assertIsNone(status["legacy_selected_mode"])
        self.assertTrue(status["prepared_cache"])
        self.assertTrue(status["can_launch"])
        packs_before = (self.fixture / "packs/current").read_bytes()

        # The Clear cache action empties var/cache: the runtime cache and the
        # development tool both disappear; packs and user data stay. This must
        # not hide the issue: the installation is incomplete until repaired.
        shutil.rmtree(self.fixture / "var/cache")
        self.assertFalse((self.fixture / "var/cache/portable_runtime").exists())
        broken = self.run_launcher("--cli", "status", "--json", fixture_gate=True)
        self.assertNotEqual(broken.returncode, 0)

        # Native repair support is part of the standard-v1 tool build; a regression
        # must fail this test rather than skip it. Re-provide the development tool
        # as a shipped launcher would.
        self.install_development_tool()

        repaired = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(repaired.returncode, 0, repaired.stderr)
        document = json.loads(repaired.stdout)
        self.assertEqual(document["result"], "ok")
        self.assertEqual(document["action"], "prepare")

        status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(status["observed_state"], "ready")
        self.assertTrue(status["prepared_cache"])
        self.assertFalse(status["first_run"])
        self.assertTrue(status["can_launch"])
        self.assertEqual(status["cache_generation"], status["generation_id"])
        cache = self.fixture / "var/cache/portable_runtime" / status["generation_id"] / "payload"
        self.assertTrue((cache / "runtime/python/base.txt").exists())
        self.assertFalse((cache / "native/build/native.bin").exists())
        self.assertEqual((self.fixture / "packs/current").read_bytes(), packs_before)
        self.assert_canary(canary)

    def test_cli_legacy_hybrid_maps_to_compact_and_blocks_outgoing(self):
        files, canary = self.build_standard_fixture()
        ready = self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.assertEqual(ready.returncode, 0, ready.stderr)
        (self.fixture / "var/state/mode").write_bytes(b"hybrid")

        prepared = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(prepared.returncode, 0, prepared.stderr)
        status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(status["selected_mode"], "ready")
        self.assertEqual(status["observed_state"], "ready")
        self.assertEqual(status["legacy_selected_mode"], "hybrid")
        self.assertTrue(status["prepared_cache"])
        self.assertFalse(status["first_run"])
        self.assertTrue(status["can_launch"])
        launch = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(launch.returncode, 0, launch.stderr)
        self.assertEqual(json.loads(launch.stdout)["source"], "compact-cache")

        for arguments in (("--cli", "set", "development", "--json"),
                          ("--cli", "set", "unpacked", "--yes", "--json")):
            rejected = self.run_launcher(*arguments, fixture_gate=True)
            self.assertEqual(rejected.returncode, 2, rejected.stderr)
            self.assertEqual(json.loads(rejected.stdout)["issue_codes"], ["UNSUPPORTED_TRANSITION"])
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"hybrid")
        self.assert_canary(canary)

    def test_cli_prepare_refuses_corrupt_packs_without_mutation(self):
        files, canary = self.build_standard_fixture()
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.run_launcher("--cli", "prepare", fixture_gate=True)
        shutil.rmtree(self.fixture / "var/cache/portable_runtime")
        (self.fixture / "packs/current").write_bytes(b"garbage")
        packs_after = (self.fixture / "packs/current").read_bytes()

        result = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "rejected")
        self.assertEqual(document["action"], "none")
        self.assertEqual(document["observed_state"], "incomplete")
        self.assertEqual(document["selected_mode"], "ready")
        self.assertIn("PACK_INVALID", document["issue_codes"])
        self.assertIn("PACK_INVALID", result.stderr)
        # Nothing was mutated: packs untouched, no cache rebuilt, user data intact.
        self.assertEqual((self.fixture / "packs/current").read_bytes(), packs_after)
        self.assertFalse((self.fixture / "var/cache/portable_runtime").exists())
        self.assert_canary(canary)

    def test_cli_prepare_refuses_interrupted_operation_without_mutation(self):
        files, canary = self.build_standard_fixture()
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.run_launcher("--cli", "prepare", fixture_gate=True)
        shutil.rmtree(self.fixture / "var/cache/portable_runtime")
        # A surviving transition journal means an interrupted operation: the
        # launcher must refuse without invoking the repair transition at all.
        journal = self.fixture / "var/state/transition.json"
        journal.write_text('{"phase": "publishing"}', encoding="utf-8")

        result = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "rejected")
        self.assertEqual(document["action"], "none")
        self.assertIn("TRANSITION_INTERRUPTED", document["issue_codes"])
        self.assertTrue(journal.exists())
        self.assertFalse((self.fixture / "var/cache/portable_runtime").exists())
        self.assert_canary(canary)

    def test_cli_prepare_refuses_tampered_protected_files_without_mutation(self):
        files, canary = self.build_standard_fixture()
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.run_launcher("--cli", "prepare", fixture_gate=True)
        shutil.rmtree(self.fixture / "var/cache/portable_runtime")
        # A protected bootstrap/documentation file that no longer hash-matches
        # makes the state unrepairable; the launcher must refuse without mutation.
        tampered = self.fixture / "README.md"
        tampered.write_bytes(b"tampered\n")

        result = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "rejected")
        self.assertEqual(document["action"], "none")
        self.assertIn("PAYLOAD_INVALID", document["issue_codes"])
        self.assertEqual(tampered.read_bytes(), b"tampered\n")
        self.assertFalse((self.fixture / "var/cache/portable_runtime").exists())
        self.assert_canary(canary)

    def test_cli_launch_command_ungated_reports_unavailable_without_dev_tool(self):
        self.install_development_tool()
        # launch-command is read-only: without the read opt-in it reports the
        # tool as unavailable instead of demanding a mutation gate.
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(json.loads(result.stdout)["issue_codes"], ["RUNTIME_TOOL_UNAVAILABLE"])

    def test_cli_launch_command_requires_state_for_unlaunchable(self):
        self.build_standard_fixture()
        # Ready is healthy but not launchable until preparation.
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        result = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "rejected")
        self.assertEqual(document["observed_state"], "ready")
        self.assertEqual(document["issue_codes"], ["STATE_NOT_LAUNCHABLE"])

    def test_cli_launch_command_resolves_cached_compact_launch(self):
        files, canary = self.build_standard_fixture()
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.run_launcher("--cli", "prepare", fixture_gate=True)
        status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(status["observed_state"], "ready")
        self.assertIsNone(status["legacy_selected_mode"])
        self.assertTrue(status["prepared_cache"])
        payload = self.fixture / "var/cache/portable_runtime" / status["generation_id"] / "payload"
        # Sources are materialized and verified in the generation cache (agent-4's
        # cached-source bootstrap requires cached src), while the root tree keeps
        # the retired src/ layout. Both bootstrap modules ship in the packed
        # Python group and land in the cache.
        self.assertEqual((payload / "src/app.py").read_bytes(), files["src/app.py"])
        self.assertTrue((payload / "runtime/python/base.txt").exists())
        self.assertFalse((self.fixture / "src/app.py").exists())
        cached_python = payload / "runtime/python"
        self.assertEqual(
            (cached_python / "cached_source_bootstrap.py").read_bytes(), b"# fixture bootstrap\n"
        )
        self.assertEqual(
            (cached_python / "portable_bootstrap.py").read_bytes(), b"# fixture portable bootstrap\n"
        )

        result = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["schema"], "pplstate-launcher-v1")
        self.assertEqual(document["result"], "ok")
        self.assertEqual(document["source"], "compact-cache")
        # Non-debug prefers pythonw.exe for parity with the ordinary launch.
        self.assertEqual(document["python"], str(cached_python / "pythonw.exe"))
        self.assertEqual(document["working_directory"], str(self.fixture))
        arguments = document["arguments"]
        self.assertTrue(
            arguments.startswith(f'-I "{cached_python / "cached_source_bootstrap.py"}"'),
            arguments,
        )
        # User data anchors to the real portable root, not the cache.
        self.assertIn(f'--portable-root "{self.fixture}"', arguments)
        self.assertIn(f'--cache-payload-root "{payload}"', arguments)
        self.assertNotIn("--import-only", arguments)
        self.assertNotIn("--debug-ui-preview", arguments)
        self.assertTrue(arguments.endswith(" --"), arguments)
        self.assert_canary(canary)

    def test_cli_launch_command_debug_resolves_python_console(self):
        # Launch and Launch with debug must both work after preparation: the
        # debug variant uses the console interpreter and the debug UI flag.
        files, canary = self.build_standard_fixture()
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        self.run_launcher("--cli", "prepare", fixture_gate=True)
        status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        payload = self.fixture / "var/cache/portable_runtime" / status["generation_id"] / "payload"
        cached_python = payload / "runtime/python"

        debug = self.run_launcher("--cli", "launch-command", "--debug", "--json", fixture_gate=True)
        self.assertEqual(debug.returncode, 0, debug.stderr)
        document = json.loads(debug.stdout)
        self.assertEqual(document["source"], "compact-cache")
        self.assertEqual(document["python"], str(cached_python / "python.exe"))
        self.assertTrue(document["arguments"].endswith(" -- --debug-ui-preview"), document["arguments"])

        plain = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(json.loads(plain.stdout)["python"], str(cached_python / "pythonw.exe"))

    def test_cli_launch_command_ordinary_fallback_and_finalized_unpacked(self):
        files, canary = self.build_standard_fixture()
        root_python = self.fixture / "runtime/python"
        # Development resolves the ordinary direct launch from the root tree.
        development = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(development.returncode, 0, development.stderr)
        document = json.loads(development.stdout)
        self.assertEqual(document["source"], "portable-root")
        self.assertEqual(document["python"], str(root_python / "pythonw.exe"))
        self.assertEqual(document["arguments"], "-m puripuly_heart.main")
        self.assertEqual(document["working_directory"], str(self.fixture))

        debug = self.run_launcher("--cli", "launch-command", "--debug", "--json", fixture_gate=True)
        document = json.loads(debug.stdout)
        self.assertEqual(document["python"], str(root_python / "python.exe"))
        self.assertEqual(document["arguments"], "-m puripuly_heart.main --debug-ui-preview")

        # Unpacked direct from Ready keeps the ordinary direct launch; the user
        # transition already deleted the pack volumes (finalization).
        self.run_launcher("--cli", "set", "ready", "--yes", fixture_gate=True)
        unpacked_transition = self.run_launcher("--cli", "set", "unpacked", "--yes", fixture_gate=True)
        self.skip_if_unsupported_transition(unpacked_transition)
        self.assertEqual(unpacked_transition.returncode, 0, unpacked_transition.stderr)
        unpacked = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(unpacked.returncode, 0, unpacked.stderr)
        document = json.loads(unpacked.stdout)
        self.assertEqual(document["source"], "portable-root")
        self.assertEqual(document["python"], str(root_python / "pythonw.exe"))

        # The finalized state: the pack volumes are gone and status reports
        # healthy Unpacked with packs absent.
        finalized_status = json.loads(self.run_launcher("--cli", "status", "--json", fixture_gate=True).stdout)
        self.assertEqual(finalized_status["observed_state"], "unpacked")
        self.assertTrue(finalized_status["can_launch"])
        self.assertEqual(set(finalized_status["pack_health"].values()), {"absent"})
        self.assertTrue((self.fixture / "packs/current").exists())
        finalized = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(finalized.returncode, 0, finalized.stderr)
        document = json.loads(finalized.stdout)
        self.assertEqual(document["result"], "ok")
        self.assertEqual(document["source"], "portable-root")
        self.assertEqual(document["python"], str(root_python / "pythonw.exe"))
        self.assertEqual(document["arguments"], "-m puripuly_heart.main")

        # Even a raw packs disappearance (no finalizer marker) keeps the direct
        # launch through the finalized-Unpacked fallback.
        shutil.rmtree(self.fixture / "packs")
        vanished = self.run_launcher("--cli", "launch-command", "--json", fixture_gate=True)
        self.assertEqual(vanished.returncode, 0, vanished.stderr)
        document = json.loads(vanished.stdout)
        self.assertEqual(document["source"], "portable-root")
        self.assertEqual(document["python"], str(root_python / "pythonw.exe"))
        self.assert_canary(canary)

    def test_cli_prepare_noop_when_launchable_and_rejects_unrelated_incomplete(self):
        files, canary = self.build_standard_fixture()
        result = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "ok")
        self.assertEqual(document["action"], "none")
        self.assertEqual(document["observed_state"], "development")
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assertTrue((self.fixture / "src/app.py").exists())

        # An unrelated incomplete state (payload file missing in Development) is
        # refused without mutation or repair attempts.
        (self.fixture / "src/app.py").unlink()
        broken = self.run_launcher("--cli", "prepare", "--json", fixture_gate=True)
        self.assertEqual(broken.returncode, 2)
        document = json.loads(broken.stdout)
        self.assertEqual(document["result"], "rejected")
        self.assertEqual(document["observed_state"], "incomplete")
        self.assertFalse((self.fixture / "src/app.py").exists())
        self.assertFalse((self.fixture / "var/state/transition.json").exists())
        self.assertEqual((self.fixture / "var/state/mode").read_bytes(), b"development")
        self.assert_canary(canary)

    def test_source_contract_ready_modal_and_no_auto_launch(self):
        source = SOURCE.read_text(encoding="utf-8")
        # The Ready first-run modal offers exactly two choices with Full
        # installation selected by default; Ready itself is only a publication
        # action, not a third user mode.
        self.assertIn("optUnpacked.Checked = true;", source)
        self.assertNotIn("optReady", source)
        dialog = source.split("static DialogResult ShowReadyDialog(", 1)[1].split(
            "static bool ConfirmDestructiveState(", 1)[0]
        self.assertIn('optUnpacked.Text = StateText("choice_full");', dialog)
        self.assertIn('optDevelopment.Text = StateText("choice_development");', dialog)
        self.assertNotIn("optCompactCache", dialog)
        for wording in (
            "Preparation needed", "Требуется подготовка",
            "Ready to launch", "Готово к запуску.",
            "Development environment", "Среда разработки",
            "Compact installation", "Компактная установка",
            "Compact installation (prepare cache)",
            "Компактная установка (подготовить кэш)",
            "Compact installation (prepare cache) (in development)",
            "Компактная установка (подготовить кэш) (в разработке)",
            "Full installation", "Полная установка",
            "Restore program cache", "Восстановить кэш программы",
            "Details", "Подробности", "Retry", "Повторить",
            "Could not prepare the program files.", "Не удалось подготовить файлы программы.",
            "Could not restore the program cache.", "Не удалось восстановить кэш программы.",
            "Cannot start: program files are missing or damaged.",
            "Запуск невозможен: файлы программы отсутствуют или повреждены.",
            "The prepared program cache is unavailable.", "Подготовленный кэш программы недоступен.",
            "Could not change the state. Please try again.",
            "Не удалось изменить состояние. Попробуйте ещё раз.",
        ):
            self.assertIn(wording, source)

        # User-facing text never exposes the internal machine states.
        state_text = source.split("static string StateText(string key)", 1)[1].split(
            "static string ShortState(", 1)[0]
        self.assertNotIn("Hybrid", state_text)
        self.assertNotIn("Ready to use + compact copy", source)
        self.assertNotIn("Готово к работе + компактная копия", source)

        # Closing the modal without a choice exits without mutation.
        ready_flow = source.split("static void ShowReadyFlow(", 1)[1].split("static void RepairCacheFromMaintenance(", 1)[0]
        self.assertIn("mainForm.Close();", ready_flow)

        # No automatic application launch: neither the preparation flow nor the
        # repair-on-launch path starts the program; they return to the main
        # window with a note.
        self.assertNotIn("StartProgram", ready_flow)
        self.assertNotIn("StartResolvedProgram", ready_flow)
        launch = source.split("static void LaunchWithState(", 1)[1].split("static bool StartResolvedProgram(", 1)[0]
        maintenance = source.split("static void RepairCacheFromMaintenance(", 1)[1].split(
            "static void LaunchWithState(", 1)[0]
        self.assertNotIn("StartProgram", maintenance)
        self.assertNotIn("StartResolvedProgram", maintenance)

        # The modal is a first-run decision driven by native first_run. Launch
        # never prepares in the background and never auto-launches afterwards.
        ready_branch = launch.split('if (status != null && status.Observed == "ready")', 1)[1].split(
            'if (status != null && status.Observed != null && status.CanLaunch != true', 1)[0]
        self.assertIn("ReadLauncherFlags(uiRoot)", ready_branch)
        self.assertIn("status.FirstRun", ready_branch)
        self.assertIn("flags.FirstRunReady", ready_branch)
        self.assertIn("ShowReadyFlow();", ready_branch)
        self.assertNotIn("PlanPreparation", ready_branch)
        self.assertNotIn("RunNativeTransition", ready_branch)
        self.assertNotIn("StartProgram", ready_branch)
        self.assertNotIn("StartResolvedProgram", ready_branch)
        self.assertIn('EndOperation(uiRoot, opId, false, "compact installation not prepared");', ready_branch)
        self.assertIn('ShowErrorDialog(StateText("cannot_start")', ready_branch)

    def test_source_contract_maintenance_actions_are_preserved(self):
        source = SOURCE.read_text(encoding="utf-8")
        # The user-requested maintenance items stay in every state.
        for wording in (
            "Clear user data", "Clear Python runtime temporary files", "Clear cache",
            "DeleteDataUserContents", "DeletePythonCache", "DeleteCacheContents",
            "MessageBox.Show(T[15], T[17]", "MessageBox.Show(T[16], T[17]",
            "MessageBox.Show(T[24], T[17]",
        ):
            self.assertIn(wording, source)

    def test_source_contract_transition_graph_and_production_gate(self):
        source = SOURCE.read_text(encoding="utf-8")
        # Production-safe mutation path: the production tool is chosen without
        # any environment gate and receives --production, never --fixture; the
        # fixture gate remains test-only.
        self.assertIn('"--production"', source)
        self.assertIn('"--fixture"', source)
        run_native = source.split("static NativeResult RunNative(", 1)[1].split(
            "// Mutation entry points.", 1)[0]
        self.assertIn('mode == StateToolMode.Production ? "--production" : "--fixture"', run_native)
        self.assertIn("PURIPULY_PORTABLE_FIXTURE", source)
        resolve = source.split("static StateToolMode ResolveStateTool(", 1)[1].split(
            "class NativeResult", 1)[0]
        self.assertNotIn("DevelopmentStateOptIn", resolve)
        self.assertNotIn("DevelopmentToolOptIn", resolve)

        # The terminal transition graph is enforced before any tool call.
        graph = source.split("static bool TransitionAllowed(", 1)[1].split(
            "static bool TargetNeedsConfirmation(", 1)[0]
        self.assertIn('case "development":', graph)
        self.assertIn('case "ready":', graph)
        self.assertIn('target == "ready" || target == "unpacked" || target == "development"', graph)
        self.assertNotIn('target == "hybrid"', graph)
        self.assertIn("return false;", graph)
        cli_set = source.split("static int RunCliSet(", 1)[1].split("static int RunCliPrepare(", 1)[0]
        self.assertIn("TransitionAllowed(selected,", cli_set)
        self.assertIn("UNSUPPORTED_TRANSITION", cli_set)
        self.assertIn("TargetNeedsConfirmation(selected, target) && !yes", cli_set)

        # The Unpacked transition is a single native command with integrated
        # pack deletion; legacy finalization is a separate recovery command.
        cli_set = source.split("static int RunCliSet(", 1)[1].split("static int RunCliFinalizeLegacy(", 1)[0]
        self.assertIn("RunCliMutation(root, target, yes)", cli_set)
        self.assertNotIn("RunNativeFinalize", cli_set)
        self.assertNotIn("finalize-standard", cli_set)
        legacy = source.split("static int RunCliFinalizeLegacy(", 1)[1].split("// A development build on disk", 1)[0]
        self.assertIn("RunNativeFinalize", legacy)
        self.assertIn("PackHealthAllAbsent", legacy)
        self.assertIn("finalize-legacy", source)

    def test_source_contract_progress_and_button_disable(self):
        source = SOURCE.read_text(encoding="utf-8")
        # During operations the launch/state buttons are disabled and a simple
        # progress view is shown; success returns to the main window with a
        # note and failures open the friendly error dialog.
        operation = source.split("static void RunOperation(", 1)[1].split(
            "static DialogResult ShowErrorDialog(", 1)[0]
        self.assertIn("SetButtonsEnabled(false);", operation)
        self.assertIn("progressPanel.Visible = true;", operation)
        self.assertIn("ShowMainPanel();", operation)
        transition = source.split("static void StartTransition(", 1)[1].split(
            "static void ShowReadyFlow(", 1)[0]
        self.assertIn("NoteReady();", transition)
        self.assertIn("ShowErrorDialog", transition)
        self.assertNotIn("MessageBox.Show", transition)

    def test_source_contract_installation_state_item_opens_choices_on_request(self):
        source = SOURCE.read_text(encoding="utf-8")
        for wording in ("Installation state", "Состояние установки"):
            self.assertIn(wording, source)
        # No always-visible state section remains on the main window.
        for legacy in ("statePanel", "btnPickReady", "btnPickHybrid", "btnPickUnpacked",
                       "btnApplyTransition", "selectedTransition", "SelectTransition",
                       "UpdateStateSectionUi", "StylePick", "stateLine"):
            self.assertNotIn(legacy, source)
        # The separate item lives on the main panel, hidden until the
        # Development environment is confirmed, and opens the choices.
        self.assertIn(
            "btnState.Click += delegate(object sender, EventArgs e) { OpenInstallationState(); };",
            source)
        state_button = source.split("btnState = new Button();", 1)[1].split(
            "mainPanel.Controls.Add(btnLaunch);", 1)[0]
        self.assertIn("btnState.Visible = false;", state_button)
        self.assertIn("tip.SetToolTip(btnState, StateText(\"tip_section_state\"));", state_button)
        main_adds = source.split("mainPanel.Controls.Add(btnLaunch);", 1)[1].split(
            "maintPanel = new Panel();", 1)[0]
        self.assertIn("mainPanel.Controls.Add(btnState);", main_adds)
        # Opening the item performs the user-requested probe; nothing probes
        # at main-window startup on the user's behalf.
        opener = source.split("static void OpenInstallationState(", 1)[1].split(
            "static void RefreshStateAndConfigure(", 1)[0]
        self.assertIn("RunNativeStatus(uiRoot, false)", opener)
        self.assertIn("TargetNeedsConfirmation(observed, target) && !ConfirmDestructiveState(target)", opener)
        self.assertIn("StartTransition(target);", opener)
        # The dialog enables the Full choice only in the Development
        # environment; Compact is shown disabled (in development) and Full is
        # the default. The machine-target mapping is unchanged.
        dialog = source.split("static DialogResult ShowInstallationStateDialog(", 1)[1].split(
            '// The "Installation state" item:', 1)[0]
        self.assertIn('bool choicesEnabled = canMutate && observed == "development";', dialog)
        self.assertIn('optCompact.Text = StateText("choice_compact");', dialog)
        self.assertIn('optFull.Text = StateText("choice_full");', dialog)
        self.assertIn("optCompact.Enabled = choicesEnabled;", dialog)
        self.assertIn('optCompact.Text = StateText("choice_compact");', dialog)
        self.assertIn("optCompact.Checked = false;", dialog)
        self.assertIn("optFull.Enabled = choicesEnabled;", dialog)
        self.assertIn("optFull.Checked = choicesEnabled;", dialog)
        self.assertIn('target = optCompact.Checked ? "ready" : "unpacked";', dialog)
        self.assertIn("btnApply.Enabled = choicesEnabled;", dialog)

    def test_source_contract_two_public_modes(self):
        source = SOURCE.read_text(encoding="utf-8")
        # Only Development and Full installation are public modes; Ready is an
        # action to prepare publication, not a third mode.
        for wording in (
            "Prepare publication", "Подготовить публикацию",
        ):
            self.assertIn(wording, source)
        self.assertNotIn("Compact installation (in development)", source)
        self.assertNotIn("Компактная установка (в разработке)", source)
        install = source.split("static DialogResult ShowInstallationStateDialog(", 1)[1].split(
            '// The "Installation state" item:', 1)[0]
        self.assertIn("optCompact.Enabled = choicesEnabled;", install)
        self.assertIn("optCompact.Checked = false;", install)
        self.assertIn("optFull.Checked = choicesEnabled;", install)
        modal = source.split("static DialogResult ShowReadyDialog(", 1)[1].split(
            "static bool ConfirmDestructiveState(", 1)[0]
        self.assertNotIn("optCompactCache", modal)
        self.assertIn("optUnpacked.Checked = true;", modal)
        # Existing Compact installations must keep launching normally: the
        # launch routing for observed ready/can_launch is untouched by the
        # disabled choice (both cache kinds still resolve and start).
        launch = source.split("static int RunCliLaunchCommand(", 1)[1].split(
            "static int RunCliLogPath(", 1)[0]
        self.assertIn("ResolveCachedPayload(root, status.GenerationId)", launch)
        self.assertIn("ResolveLazyPayload(root, status.GenerationId)", launch)
        gui = source.split("static void LaunchWithState(", 1)[1].split(
            "static void WatchLaunchFailure(", 1)[0]
        self.assertIn("ResolveCachedPayload(uiRoot, status.GenerationId)", gui)
        self.assertIn("ResolveLazyPayload(uiRoot, status.GenerationId)", gui)

    def test_source_contract_state_controls_hint_based_visibility(self):
        source = SOURCE.read_text(encoding="utf-8")
        # Control visibility is recomputed from launcher flags reflecting a
        # KNOWN resulting state after an operation — never a fresh probe.
        refresh = source.split("static void RefreshStateAndConfigure(", 1)[1].split(
            "// The user-requested recovery", 1)[0]
        self.assertIn('btnState.Visible = canMutate && uiFlags.StateHint == "development";', refresh)
        self.assertIn('btnRestoreCache.Visible = canMutate && uiFlags.StateHint == "ready" && uiFlags.PreparedCache;', refresh)
        self.assertIn('recoveryLabel.Visible = canMutate && uiFlags.RecoveryPending;', refresh)
        self.assertIn('btnRecover.Visible = canMutate && uiFlags.RecoveryPending;', refresh)
        self.assertIn('noteLabel.Visible = !recoveryLabel.Visible;', refresh)
        self.assertNotIn("RunNativeStatus", refresh)
        self.assertNotIn('uiObserved == "unpacked"', refresh)
        # The startup block configures the same controls from the cheap flags.
        shown = source.split("mainForm.Shown += delegate", 1)[1].split("Application.Run(mainForm);", 1)[0]
        self.assertIn("ReadLauncherFlags(root)", shown)
        self.assertIn("RefreshStateAndConfigure(null);", shown)
        self.assertIn('if (canMutate && flags != null && flags.FirstRunReady)', shown)
        self.assertIn("ShowReadyFlow();", shown)

    def test_source_contract_cheap_startup_no_background_work(self):
        source = SOURCE.read_text(encoding="utf-8")
        # No interpreter spawn and no eager state probe at main-window startup.
        self.assertNotIn("ReadPythonVersion", source)
        shown = source.split("mainForm.Shown += delegate", 1)[1].split("Application.Run(mainForm);", 1)[0]
        self.assertIn("ReadAppVersion(root)", shown)
        self.assertNotIn('pythonLabel.Text = "Python: " + pv', source)
        # Native status runs only to seed absent flags, to confirm an explicit
        # first-run claim, or to confirm a pending recovery — never on an
        # ordinary start.
        self.assertIn("if (flags == null || flags.FirstRunReady || flags.RecoveryPending)", shown)
        self.assertIn("FlagsFromStatus(status)", shown)
        self.assertEqual(shown.count("RunNativeStatus(root, false)"), 1)

    def test_source_contract_first_run_flag_infrastructure(self):
        source = SOURCE.read_text(encoding="utf-8")
        # Launcher-owned accelerator flags: written only after successful
        # native transitions, honored only with physical confirmation.
        for wording in ('"pplstate-launcher-state-v1"', '"launcher.json"',
                        "ReadLauncherFlags", "WriteLauncherFlags", "NoteTransitionResult",
                        "LauncherFlags"):
            self.assertIn(wording, source)
        state_path = source.split("static string LauncherStatePath(string root)", 1)[1].split(
            "\n    }", 1)[0]
        self.assertIn('"var", "state", LauncherStateFileName', state_path)
        note = source.split("static LauncherFlags NoteTransitionResult(", 1)[1].split(
            "// --production / --fixture", 1)[0]
        self.assertIn("RunNativeStatus(root, false)", note)
        self.assertIn("FlagsFromStatus(ReadStatusInfo(probe.StdOut))", note)
        self.assertIn("WriteLauncherFlags(root, flags)", note)
        flags_from_status = source.split("static LauncherFlags FlagsFromStatus(", 1)[1].split(
            "static LauncherFlags ReadLauncherFlags(", 1)[0]
        self.assertIn('if (mode == "hybrid") mode = "ready";', flags_from_status)
        self.assertIn("status.FirstRun ?? !flags.PreparedCache", flags_from_status)
        cli_set = source.split("static int RunCliSet(", 1)[1].split("static int RunCliPrepare(", 1)[0]
        self.assertIn("if (result.ExitCode == 0) NoteTransitionResult(root, target);", cli_set)
        # Careful invalidation: a first-run claim that the physical state
        # disagrees with is cleared instead of honored.
        shown = source.split("mainForm.Shown += delegate", 1)[1].split("Application.Run(mainForm);", 1)[0]
        self.assertIn("LauncherFlags refreshed = FlagsFromStatus(status);", shown)
        self.assertIn("flags = refreshed;", shown)
        self.assertIn("WriteLauncherFlags(root, flags);", shown)
        # The GUI transition flows record successful results as well.
        transition = source.split("static void StartTransition(", 1)[1].split(
            "static void ShowReadyFlow(", 1)[0]
        self.assertIn("NoteTransitionResult(uiRoot, target);", transition)
        ready_flow = source.split("static void ShowReadyFlow(", 1)[1].split(
            "static void RepairCacheFromMaintenance(", 1)[0]
        self.assertIn("NoteTransitionResult(uiRoot, target);", ready_flow)

    def test_source_contract_maintenance_has_no_transition_controls(self):
        source = SOURCE.read_text(encoding="utf-8")
        # Maintenance keeps only the cleanup items, Restore cache (prepared
        # Compact installations), and Back; transition choices live behind
        # the separate Installation state item on the main window.
        for legacy in ("btnToReady", "btnToHybrid", "btnToUnpacked",
                       "btnPickReady", "btnPickHybrid", "btnPickUnpacked", "btnApplyTransition"):
            self.assertNotIn(legacy, source)
        adds = source.split("maintPanel.Controls.Add(btnCleanCacheFolder);", 1)[1].split(
            "progressPanel = new Panel();", 1)[0]
        for control in ("btnRestoreCache", "btnBack"):
            self.assertIn("maintPanel.Controls.Add(" + control + ");", adds)
        self.assertIn("mainPanel.Controls.Add(btnState);", source)

    def test_source_contract_state_label_is_neutral(self):
        source = SOURCE.read_text(encoding="utf-8")
        # Public states use human labels; the internal "hybrid" machine state
        # is presented as a prepared Compact installation, never "Hybrid".
        short = source.split("static string ShortState(", 1)[1].split(
            "static bool FixtureGateEnabled(", 1)[0]
        for wording in ('case "development": return StateText("state_development");',
                        'case "ready": return StateText("state_ready");',
                        'case "hybrid": return StateText("state_compact_ready");',
                        'case "unpacked": return StateText("state_full");'):
            self.assertIn(wording, short)
        dialog = source.split("static DialogResult ShowInstallationStateDialog(", 1)[1].split(
            '// The "Installation state" item:', 1)[0]
        self.assertIn("ShortState(observed)", dialog)
        self.assertNotIn("FriendlyState", source)
        # Machine-like Ready/Hybrid labels are gone from user-facing text.
        state_text = source.split("static string StateText(string key)", 1)[1].split(
            "static string ShortState(", 1)[0]
        self.assertNotIn("Hybrid", state_text)
        for wording in ("Ready to use + compact copy", "Готово к работе + компактная копия",
                        "Compact storage", "Компактное хранение", "Ready to use only",
                        "Только готовые файлы", "Папка разработки", "Development folder"):
            self.assertNotIn(wording, state_text)
        for wording in ("Development environment", "Среда разработки",
                        "Compact installation", "Компактная установка",
                        "Full installation", "Полная установка"):
            self.assertIn(wording, state_text)

    def test_source_contract_error_dialog_shows_log_path_and_open_action(self):
        source = SOURCE.read_text(encoding="utf-8")
        for wording in ("Open log folder", "Открыть папку с логами", "Журнал: ", "Log: "):
            self.assertIn(wording, source)
        dialog = source.split("static DialogResult ShowErrorDialog(", 1)[1].split(
            "static string ErrorDetails(", 1)[0]
        # The actual path is visible and the folder action opens the real location.
        self.assertIn('StateText("log_caption") + LogPath(uiRoot', dialog)
        self.assertIn('StateText("open_log_folder")', dialog)
        self.assertIn("explorer.exe", dialog)
        self.assertIn('Directory.CreateDirectory(dir);', dialog)
        # Details/Retry/Exit behavior is preserved.
        self.assertIn("detailsBox", dialog)
        self.assertIn("DialogResult.Retry", dialog)
        self.assertIn("DialogResult.Abort", dialog)

    def test_source_contract_logging_infrastructure(self):
        source = SOURCE.read_text(encoding="utf-8")
        # Shared JSONL log with rotation, writer mutex, nonfatal failure, no secrets.
        for wording in (
            '"var", "data_user", "logs"', "portable.log", "pplstate-log-v1",
            "FileMode.Append", "FileShare.ReadWrite", "LogMaxBytes",
            "PURIPULY_OPERATION_ID", "Local\\\\PPLPAK02-Log-",
            "launcher_start", "operation_begin", "native_invoke",
            "native_result", "logUnavailable = true;", "portable.log.2",
        ):
            self.assertIn(wording, source)
        log_event = source.split("static void LogEvent(", 1)[1].split(
            "// Opens one operation context", 1)[0]
        self.assertIn("catch", log_event)
        self.assertIn("logUnavailable = true;", log_event)
        self.assertNotIn("GetEnvironmentVariable", log_event)
        self.assertIn("WaitOne", log_event)
        self.assertIn("ReleaseMutex", log_event)
        # log-path is a pure locator: it runs before any logging side effect.
        run_cli = source.split("static int RunCli(string root, string[] args)", 1)[1].split(
            "static int RunCliInner(", 1)[0]
        self.assertIn('if (command == "log-path") return RunCliLogPath(root, args);', run_cli)
        # Read-only commands bypass logging entirely, even on failure.
        self.assertIn("bool loggedCommand", run_cli)
        self.assertIn('bool loggedCommand = command == "set" || command == "prepare" || command == "recover"', run_cli)
        self.assertIn('|| command == "ensure-backend" || command == "finalize-legacy";', run_cli)
        self.assertIn("if (loggedCommand)", run_cli)
        self.assertIn("if (loggedCommand) LogException", run_cli)
        self.assertIn("if (loggedCommand) EndOperation", run_cli)
        self.assertNotIn("WriteMutationRejected", run_cli)
        log_path_body = source.split("static int RunCliLogPath(", 1)[1].split("static int RunCli(", 1)[0]
        self.assertNotIn("LogEvent", log_path_body)
        self.assertNotIn("Directory.CreateDirectory", log_path_body)
        # The operation id reaches the native child via its environment, not argv.
        run_native = source.split("static NativeResult RunNative(", 1)[1].split(
            "// Mutation entry points.", 1)[0]
        self.assertIn("psi.EnvironmentVariables[OperationIdEnv] = operationId;", run_native)
        self.assertNotIn("--operation-id", run_native)
        # Invoke/result records exist only inside a logging operation context.
        self.assertIn("bool logging = currentLogging;", run_native)
        self.assertIn("if (logging)\n        {", run_native)
        # launcher_start is lazy: written with the first logged operation, so
        # merely opening the GUI or running read-only commands writes nothing.
        self.assertIn("WriteLauncherStartOnce", source)
        self.assertIn('pendingLauncherStart = "gui";', source)
        begin = source.split("static string BeginOperation(", 1)[1].split(
            "static void EndOperation(", 1)[0]
        self.assertIn("WriteLauncherStartOnce(root);", begin)
        main_body = source.split("static void Main(string[] args)", 1)[1]
        self.assertNotIn('LogEvent(root, "info", null, "launcher_start"', main_body)
        # GUI operations carry one operation id each.
        for flow in ("static void StartTransition(", "static void ShowReadyFlow(",
                     "static void RepairCacheFromMaintenance(", "static void LaunchWithState("):
            body = source.split(flow, 1)[1].split("\n    }\n", 1)[0]
            self.assertIn("BeginOperation", body, flow)
            self.assertIn("EndOperation", body, flow)

    def test_ordinary_launch_does_not_call_state_tool(self):
        source = SOURCE.read_text(encoding="utf-8")
        start_program = source.split("static void StartProgram(", 1)[1].split("static void ShowResult(", 1)[0]
        self.assertIn('Path.Combine(root, "runtime", "python"', start_program)
        self.assertIn("Process.Start(psi)", start_program)
        self.assertNotIn("RunNativeStatus", start_program)
        self.assertNotIn("RunNativeTransition", start_program)
        self.assertNotIn("ResolveCachedPayload", start_program)
        self.assertNotIn("cached_source_bootstrap", start_program)

    def test_source_contract_launch_debug_both_supported(self):
        source = SOURCE.read_text(encoding="utf-8")
        self.assertIn("LaunchWithState(false)", source)
        self.assertIn("LaunchWithState(true)", source)
        launch_command = source.split("static int RunCliLaunchCommand(", 1)[1].split("static int RunCli(", 1)[0]
        self.assertIn('"--debug"', launch_command)
        self.assertIn("BuildCachedLaunch(root, payload, debug, false)", launch_command)
        self.assertIn('debug ? "python.exe" : "pythonw.exe"', launch_command)
        self.assertIn('"-m puripuly_heart.main" + (debug ? " --debug-ui-preview" : "")', launch_command)


if __name__ == "__main__":
    unittest.main(verbosity=2)
