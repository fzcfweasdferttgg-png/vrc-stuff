from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SOURCE = ROOT / "start.cs"
CACHE = ROOT / "var" / "cache" / "portable_lzham"
TEST_CACHE = CACHE / "tests-launcher-lazy"
LAUNCHER = TEST_CACHE / "start-lazy-test.exe"
CSC = Path(os.environ.get("WINDIR", r"C:\Windows")) / "Microsoft.NET/Framework64/v4.0.30319/csc.exe"
FRAMEWORK = CSC.parent


def compile_cs(source: Path, output: Path, references=()):
    output.parent.mkdir(parents=True, exist_ok=True)
    arguments = [
        str(CSC), "-nologo", "-codepage:65001", "-platform:anycpu", "-optimize+",
        f"-out:{output}",
    ]
    arguments.extend(f"-r:{name}" for name in references)
    arguments.append(str(source))
    result = subprocess.run(arguments, capture_output=True, text=True, errors="replace",
                            timeout=60, check=False)
    if result.returncode != 0:
        raise AssertionError(f"C# compilation failed:\n{result.stdout}\n{result.stderr}")


TOOL_STUB = r'''
using System;
using System.IO;
class NativeStub
{
    static int Main(string[] args)
    {
        string command = args.Length > 0 ? args[0] : "";
        string root = Environment.CurrentDirectory;
        File.AppendAllText(Path.Combine(root, "native-log.txt"), String.Join(" ", args) + "\n");
        string configPath = Path.Combine(root, "stub-config.txt");
        string observed = "ready", selected = "ready", generation = "gen-a";
        string cacheMode = "full", lazyBase = "not-required";
        bool canLaunch = true, prepared = true, omitCacheMode = false;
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
                else if (key == "cache_mode") cacheMode = value;
                else if (key == "lazy_base") lazyBase = value;
                else if (key == "omit_cache_mode") omitCacheMode = value == "true";
                else if (key == "can_launch") canLaunch = value == "true";
                else if (key == "prepared_cache") prepared = value == "true";
            }
        }
        if (command == "transition-standard")
        {
            Console.WriteLine("transition=PASS layout=standard-v1 target=" + (args.Length > 2 ? args[2] : ""));
            return 0;
        }
        string cacheModeField = omitCacheMode ? "" : ",\"cache_mode\":\"" + cacheMode + "\"";
        Console.WriteLine("{\"schema\":\"pplstate-status-v1\",\"command\":\"" + command
            + "\",\"observed_state\":\"" + observed + "\",\"selected_mode\":\"" + selected
            + "\",\"generation_id\":\"" + generation + "\",\"can_launch\":" + (canLaunch ? "true" : "false")
            + ",\"prepared_cache\":" + (prepared ? "true" : "false") + ",\"first_run\":false"
            + ",\"legacy_selected_mode\":null"
            + cacheModeField
            + ",\"lazy_cache_health\":{\"base\":\"" + lazyBase + "\"}"
            + ",\"operation\":{\"state\":\"idle\",\"journal_present\":false}"
            + ",\"recovery\":{\"required\":false,\"action\":\"none\"}"
            + ",\"issue_codes\":[],"
            + "\"pack_health\":{\"python\":\"verified\",\"disk\":\"verified\",\"sources\":\"verified\"}}");
        return 0;
    }
}
'''

# Records its arguments so tests can verify the exact launch line.
RECORDER = r'''
using System;
using System.IO;
class Recorder
{
    static int Main(string[] args)
    {
        File.WriteAllText(Path.Combine(Environment.CurrentDirectory, "launched.txt"),
            "args=" + String.Join(" ", args) + "\n");
        return 0;
    }
}
'''

GUI_AUDIT = r'''
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Automation;

class GuiAudit
{
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr hWnd, ref POINT lpPoint);
    struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
    struct POINT { public int X; public int Y; }

    static string Safe(string value)
    {
        var builder = new System.Text.StringBuilder(value.Length);
        foreach (char c in value)
            builder.Append(c < 0x20 ? '?' : c);
        return builder.ToString();
    }

    static int Main(string[] args)
    {
        try { Console.OutputEncoding = new System.Text.UTF8Encoding(false); } catch { }
        int pid = int.Parse(args[0]);
        DateTime deadline = DateTime.UtcNow.AddSeconds(20);
        List<Dictionary<string, object>> windows = null;
        while (DateTime.UtcNow < deadline)
        {
            try
            {
                AutomationElementCollection found = AutomationElement.RootElement.FindAll(
                    TreeScope.Descendants,
                    new AndCondition(
                        new PropertyCondition(AutomationElement.ProcessIdProperty, pid),
                        new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Window)));
                windows = new List<Dictionary<string, object>>();
                foreach (AutomationElement w in found)
                {
                    if ((IntPtr)w.Current.NativeWindowHandle == IntPtr.Zero) continue;
                    var buttons = new List<Dictionary<string, object>>();
                    foreach (AutomationElement element in w.FindAll(TreeScope.Descendants,
                        new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Button)))
                    {
                        if (element.Current.AutomationId == "Close") continue;
                        System.Windows.Rect r = element.Current.BoundingRectangle;
                        buttons.Add(new Dictionary<string, object>
                        {
                            { "name", Safe(element.Current.Name) },
                            { "left", (int)r.Left }, { "top", (int)r.Top },
                            { "right", (int)r.Right }, { "bottom", (int)r.Bottom },
                            { "enabled", element.Current.IsEnabled },
                        });
                    }
                    windows.Add(new Dictionary<string, object>
                    {
                        { "title", Safe(w.Current.Name) }, { "buttons", buttons },
                    });
                }
                if (windows.Count > 0) break;
            }
            catch { }
            Thread.Sleep(200);
        }
        if (windows == null || windows.Count == 0)
        {
            Console.Error.WriteLine("NO_WINDOWS");
            return 2;
        }
        Console.Out.WriteLine(new JavaScriptSerializer().Serialize(windows));
        return 0;
    }
}
'''

CLICKER = r'''
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Threading;
using System.Windows.Automation;

class Clicker
{
    const uint BM_CLICK = 0x00F5;
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);

    static int Main(string[] args)
    {
        try { Console.OutputEncoding = new System.Text.UTF8Encoding(false); } catch { }
        for (int attempt = 0; attempt < 4; attempt++)
        {
            int code = Run(args);
            if (code != 9) return code;
            Thread.Sleep(400);
        }
        return 9;
    }

    static int Run(string[] args)
    {
        int pid = int.Parse(args[0]);
        int wantButtons = int.Parse(args[1]);
        int index = int.Parse(args[2]);
        AutomationElement target = null;
        AutomationElementCollection windows = AutomationElement.RootElement.FindAll(
            TreeScope.Descendants,
            new AndCondition(
                new PropertyCondition(AutomationElement.ProcessIdProperty, pid),
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Window)));
        foreach (AutomationElement window in windows)
        {
            if ((IntPtr)window.Current.NativeWindowHandle == IntPtr.Zero) continue;
            int count = 0;
            foreach (AutomationElement element in window.FindAll(TreeScope.Descendants,
                new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Button)))
            {
                if (element.Current.AutomationId == "Close") continue;
                count++;
            }
            if (count == wantButtons) { target = window; break; }
        }
        if (target == null) return 3;
        var ordered = new List<AutomationElement>();
        foreach (AutomationElement element in target.FindAll(TreeScope.Descendants,
            new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Button)))
        {
            if (element.Current.AutomationId == "Close") continue;
            ordered.Add(element);
        }
        ordered.Sort(delegate(AutomationElement a, AutomationElement b)
        {
            int top = a.Current.BoundingRectangle.Top.CompareTo(b.Current.BoundingRectangle.Top);
            return top != 0 ? top : a.Current.BoundingRectangle.Left.CompareTo(b.Current.BoundingRectangle.Left);
        });
        if (index < 0 || index >= ordered.Count) return 4;
        IntPtr handle = (IntPtr)ordered[index].Current.NativeWindowHandle;
        if (handle == IntPtr.Zero) return 6;
        PostMessage(handle, BM_CLICK, IntPtr.Zero, IntPtr.Zero);
        Console.Out.WriteLine("CLICKED");
        return 0;
    }
}
'''


def wait_for(predicate, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.3)
    return None


class LazyCacheLaunchTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        compile_cs(
            SOURCE, LAUNCHER,
            ("System.dll", "System.Drawing.dll", "System.Windows.Forms.dll",
             "System.Core.dll", "System.Web.Extensions.dll"),
        )
        stub = TEST_CACHE / "tool-stub.cs"
        stub.write_text(TOOL_STUB, encoding="utf-8")
        compile_cs(stub, TEST_CACHE / "portable_runtime.exe", ("System.dll",))
        recorder = TEST_CACHE / "recorder.cs"
        recorder.write_text(RECORDER, encoding="utf-8")
        compile_cs(recorder, TEST_CACHE / "recorder.exe", ("System.dll",))
        audit = TEST_CACHE / "gui-audit.cs"
        audit.write_text(GUI_AUDIT, encoding="utf-8")
        compile_cs(audit, TEST_CACHE / "gui-audit.exe",
                   ("System.dll", "System.Core.dll", "System.Web.Extensions.dll",
                    str(FRAMEWORK / "WPF" / "WindowsBase.dll"),
                    str(FRAMEWORK / "WPF" / "UIAutomationClient.dll"),
                    str(FRAMEWORK / "WPF" / "UIAutomationTypes.dll")))
        clicker = TEST_CACHE / "clicker.cs"
        clicker.write_text(CLICKER, encoding="utf-8")
        compile_cs(clicker, TEST_CACHE / "clicker.exe",
                   ("System.dll", str(FRAMEWORK / "WPF" / "WindowsBase.dll"),
                    str(FRAMEWORK / "WPF" / "UIAutomationClient.dll"),
                    str(FRAMEWORK / "WPF" / "UIAutomationTypes.dll")))

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="lazy case ", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        shutil.copy2(LAUNCHER, self.fixture / "start.exe")

    def tearDown(self):
        subprocess.run(
            ["powershell", "-NoProfile", "-NonInteractive", "-Command",
             "Get-CimInstance Win32_Process | "
             "Where-Object { $_.ExecutablePath -like '" + str(self.fixture).replace("'", "''") + "*' } | "
             "ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }"],
            capture_output=True, text=True, errors="replace", timeout=60, check=False)
        for _ in range(5):
            try:
                self.temporary.cleanup()
                break
            except PermissionError:
                time.sleep(1.0)
        time.sleep(0.5)

    def install_tool(self, **config):
        tool = self.fixture / "tools" / "portable_runtime.exe"
        tool.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(TEST_CACHE / "portable_runtime.exe", tool)
        if config:
            self.configure(**config)

    def configure(self, **config):
        (self.fixture / "stub-config.txt").write_text(
            "".join(f"{k}={v}\n" for k, v in config.items()), encoding="utf-8")

    def run_launcher(self, *arguments):
        return subprocess.run(
            [str(self.fixture / "start.exe"), *arguments], capture_output=True,
            text=True, encoding="utf-8", errors="replace", timeout=60, check=False,
        )

    def install_root_interpreter(self):
        python_dir = self.fixture / "runtime" / "python"
        python_dir.mkdir(parents=True, exist_ok=True)
        for name in ("python.exe", "pythonw.exe"):
            shutil.copy2(TEST_CACHE / "recorder.exe", python_dir / name)

    def install_lazy_payload(self, generation="gen-a", corrupt_identity=False,
                             drop_archive=False):
        lazy = self.fixture / "var" / "cache" / "portable_runtime" / generation / "lazy"
        runtime = lazy / "runtime"
        app = runtime / "app"
        site = runtime / "site-packages"
        app.mkdir(parents=True, exist_ok=True)
        site.mkdir(parents=True, exist_ok=True)
        identity = "foreign\nlazy-v1\n" if corrupt_identity else f"{generation}\nlazy-v1\n"
        (lazy / "complete.pplcache").write_bytes(identity.encode("ascii"))
        (runtime / "portable_bootstrap.py").write_text("# lazy bootstrap\n", encoding="utf-8")
        (runtime / "_puripuly_native_runtime.py").write_text("# finder\n", encoding="utf-8")
        (app / "prompts").mkdir(exist_ok=True)
        (app / "prompts" / "p.txt").write_text("prompt\n", encoding="utf-8")
        if not drop_archive:
            (app / "python.zip").write_bytes(b"PK\x03\x04 lazy archive placeholder\n")

    def install_full_payload(self, generation="gen-a"):
        payload = self.fixture / "var" / "cache" / "portable_runtime" / generation / "payload"
        python_dir = payload / "runtime" / "python"
        python_dir.mkdir(parents=True, exist_ok=True)
        for name in ("python.exe", "pythonw.exe"):
            shutil.copy2(TEST_CACHE / "recorder.exe", python_dir / name)
        (python_dir / "cached_source_bootstrap.py").write_text("# full\n", encoding="utf-8")
        (python_dir / "portable_bootstrap.py").write_text("# full\n", encoding="utf-8")

    def seed_flags(self):
        state = self.fixture / "var" / "state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "launcher.json").write_text(json.dumps({
            "schema": "pplstate-launcher-state-v1", "state_hint": "ready",
            "first_run_ready": False, "prepared_cache": True, "recovery_pending": False,
            "requested_backend": "",
        }), encoding="utf-8")

    def gui(self):
        return subprocess.Popen([str(self.fixture / "start.exe")], cwd=self.fixture,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def audit(self, process):
        result = subprocess.run([str(TEST_CACHE / "gui-audit.exe"), str(process.pid)],
                                capture_output=True, text=True, encoding="utf-8",
                                errors="replace", timeout=60, check=False)
        return json.loads(result.stdout) if result.returncode == 0 else []

    def click(self, process, window_buttons, index):
        result = subprocess.run(
            [str(TEST_CACHE / "clicker.exe"), str(process.pid), str(window_buttons), str(index)],
            capture_output=True, text=True, encoding="utf-8", errors="replace",
            timeout=60, check=False)
        return result

    # ---------------- headless routing ----------------

    def test_launch_command_routes_lazy_by_cache_mode(self):
        self.install_tool(cache_mode="lazy", lazy_base="structurally-ok")
        self.install_root_interpreter()
        self.install_lazy_payload()
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["source"], "compact-cache")
        self.assertEqual(document["cache_mode"], "lazy")
        lazy = self.fixture / "var" / "cache" / "portable_runtime" / "gen-a" / "lazy"
        self.assertEqual(document["python"], str(self.fixture / "runtime" / "python" / "pythonw.exe"))
        arguments = document["arguments"]
        self.assertTrue(arguments.startswith(f'-I "{lazy / "runtime" / "portable_bootstrap.py"}"'), arguments)
        self.assertIn(f'--portable-root "{self.fixture}"', arguments)
        self.assertIn(f'--resource-root "{lazy / "runtime" / "app"}"', arguments)
        self.assertIn(f'--runtime-root "{lazy / "runtime"}"', arguments)
        self.assertIn(f'--archive "{lazy / "runtime" / "app" / "python.zip"}"', arguments)
        self.assertIn("--entry-module puripuly_heart.main", arguments)
        self.assertIn(" --", arguments)
        self.assertNotIn("cached_source_bootstrap", arguments)
        self.assertNotIn("--import-only", arguments)

    def test_launch_command_lazy_debug_uses_console_interpreter(self):
        self.install_tool(cache_mode="lazy", lazy_base="structurally-ok")
        self.install_root_interpreter()
        self.install_lazy_payload()
        result = self.run_launcher("--cli", "launch-command", "--debug", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["python"], str(self.fixture / "runtime" / "python" / "python.exe"))
        self.assertTrue(document["arguments"].endswith(" -- --debug-ui-preview"), document["arguments"])

    def test_launch_command_full_mode_keeps_cached_source_launch(self):
        self.install_tool(cache_mode="full")
        self.install_lazy_payload()  # must be ignored in full mode
        self.install_full_payload()
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["cache_mode"], "full")
        self.assertIn("cached_source_bootstrap.py", document["arguments"])

    def test_launch_command_legacy_tool_without_cache_mode_stays_full(self):
        # Older tools do not report cache_mode: historical behavior unchanged.
        self.install_tool(omit_cache_mode="true")
        self.install_full_payload()
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["cache_mode"], "full")
        self.assertIn("cached_source_bootstrap.py", document["arguments"])

    def test_launch_command_stage1_lazy_base_uses_cached_source_launch(self):
        # Stage 1 native lazy base: cache_mode=lazy with the payload layout
        # (no Stage-2 lazy marker) keeps the EXACT cached-source launch line.
        self.install_tool(cache_mode="lazy", lazy_base="structurally-ok")
        self.install_full_payload()
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["cache_mode"], "lazy")
        self.assertIn("cached_source_bootstrap.py", document["arguments"])

    def test_launch_command_foreign_lazy_marker_never_reroutes_indexed_zip(self):
        # A foreign <gen>/lazy marker with a valid Stage 1 lazy base must not
        # reroute into the indexed-ZIP launch; the cached-source line stands.
        self.install_tool(cache_mode="lazy", lazy_base="structurally-ok")
        self.install_lazy_payload(corrupt_identity=True)
        self.install_full_payload()
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["cache_mode"], "lazy")
        self.assertIn("cached_source_bootstrap.py", document["arguments"])

    def test_launch_command_rejects_lazy_without_archive(self):
        self.install_tool(cache_mode="lazy", lazy_base="invalid")
        self.install_root_interpreter()
        self.install_lazy_payload(drop_archive=True)
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 2)
        self.assertEqual(json.loads(result.stdout)["result"], "rejected")

    # ---------------- GUI launch on a lazy cache ----------------

    def test_gui_launch_runs_lazy_line_on_root_interpreter(self):
        self.install_tool(cache_mode="lazy", lazy_base="structurally-ok")
        self.install_root_interpreter()
        self.install_lazy_payload()
        self.seed_flags()
        proc = self.gui()
        try:
            main = wait_for(lambda: next(
                (w for w in self.audit(proc) if w["title"] == "PuriPuly Heart"), None))
            self.assertIsNotNone(main)
            click = self.click(proc, window_buttons=4, index=0)
            self.assertEqual(click.returncode, 0, click.stderr)
            launched = wait_for(lambda: (self.fixture / "launched.txt").exists(), timeout=8)
            self.assertTrue(launched, "the app must start via the lazy launch line")
            marker = (self.fixture / "launched.txt").read_text(encoding="utf-8")
            self.assertIn("portable_bootstrap.py", marker)
            self.assertIn("--archive", marker)
            self.assertIn("python.zip", marker)
            exited = proc.wait(timeout=15)
            self.assertEqual(exited, 0, "launcher exits cleanly after the app starts")
        finally:
            if proc.poll() is None:
                proc.kill(); proc.wait()

    # ---------------- source contract ----------------

    def test_source_contract_lazy_wiring(self):
        source = SOURCE.read_text(encoding="utf-8")
        for wording in (
            "public string CacheMode;", "ResolveLazyPayload", "BuildLazyLaunch",
            "LazyCacheIdentity", "lazy-v1", "complete.pplcache",
            "_puripuly_native_runtime.py", "python.zip", "CacheModeJson",
            "--resource-root", "--runtime-root", "--archive", "--entry-module",
            "--import-only", "cache_mode",
        ):
            self.assertIn(wording, source)
        lazy = source.split("static string ResolveLazyPayload(", 1)[1].split(
            "\n    }", 1)[0]
        self.assertIn("LazyCacheIdentity", lazy)
        self.assertIn("site-packages", lazy)
        builder = source.split("static LaunchCommand BuildLazyLaunch(", 1)[1].split(
            "\n    }", 1)[0]
        self.assertIn("Path.Combine(root, \"runtime\", \"python\")", builder)
        self.assertIn("--import-only", builder)
        # Indexed-ZIP launch only for a valid Stage-2 marker; the Stage 1
        # lazy base (and every full/legacy cache) keeps the cached-source
        # line. A foreign marker must not reroute into the indexed-ZIP launch.
        cli = source.split("static int RunCliLaunchCommand(", 1)[1].split(
            "static int RunCliLogPath(", 1)[0]
        branch = cli.split('(status.CacheMode ?? "full") == "lazy"', 1)[1]
        lazy_pos = branch.index("ResolveLazyPayload")
        full_pos = branch.index("ResolveCachedPayload")
        self.assertLess(lazy_pos, full_pos, "the Stage-2 marker wins when valid")
        self.assertIn('(status.CacheMode ?? "full")', cli)


if __name__ == "__main__":
    unittest.main(verbosity=2)
