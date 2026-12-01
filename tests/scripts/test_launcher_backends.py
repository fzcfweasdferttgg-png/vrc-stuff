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
TEST_CACHE = CACHE / "tests-launcher-backends"
LAUNCHER = TEST_CACHE / "start-backends-test.exe"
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


# Configurable native stand-in with a backends block and ensure-backend-standard.
TOOL_STUB = r'''
using System;
using System.IO;
class NativeStub
{
    static string BackendEntry(string state, string generation)
    {
        return "{\"state\":\"" + state + "\",\"present\":" + (state == "absent" ? "false" : "true")
            + ",\"verified\":" + (state == "verified" ? "true" : "false")
            + ",\"generation\":\"" + generation + "\"}";
    }

    static int Main(string[] args)
    {
        string command = args.Length > 0 ? args[0] : "";
        string root = Environment.CurrentDirectory;
        string joined = String.Join(" ", args);
        File.AppendAllText(Path.Combine(root, "native-log.txt"), joined + "\n");
        string configPath = Path.Combine(root, "stub-config.txt");
        string observed = "ready", selected = "ready", generation = "gen-a";
        string backendResult = "prepared", backendCode = "", featureArg = "";
        bool canLaunch = true, prepared = true;
        string cpu = "absent", vulkan = "absent", cuda = "absent";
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
                else if (key == "backend_result") backendResult = value;
                else if (key == "backend_code") backendCode = value;
                else if (key == "cpu") cpu = value;
                else if (key == "vulkan") vulkan = value;
                else if (key == "cuda") cuda = value;
            }
        }
        if (command == "ensure-backend-standard")
        {
            featureArg = args.Length > 2 ? args[2] : "";
            string featureKey = featureArg == "asr-vulkan" ? "vulkan" : (featureArg == "asr-cuda" ? "cuda" : "cpu");
            if (backendResult != "prepared")
            {
                Console.Error.WriteLine(backendCode.Length > 0 ? backendCode : "BACKEND_INVALID");
                Console.WriteLine("{\"schema\":\"pplstate-backend-v1\",\"feature\":\"" + featureArg
                    + "\",\"result\":\"" + backendResult + "\",\"action\":\"none\",\"generation_id\":\""
                    + generation + "\",\"issue_codes\":[\"" + (backendCode.Length > 0 ? backendCode : "BACKEND_INVALID") + "\"]}");
                return 2;
            }
            File.WriteAllLines(configPath, new string[]
            {
                "observed=" + observed, "selected=" + selected, "generation=" + generation,
                "can_launch=true", "prepared_cache=true",
                "cpu=" + (featureKey == "cpu" ? "verified" : cpu),
                "vulkan=" + (featureKey == "vulkan" ? "verified" : vulkan),
                "cuda=" + (featureKey == "cuda" ? "verified" : cuda),
            });
            Console.WriteLine("{\"schema\":\"pplstate-backend-v1\",\"feature\":\"" + featureArg
                + "\",\"result\":\"prepared\",\"action\":\"materialized\",\"generation_id\":\""
                + generation + "\",\"issue_codes\":[]}");
            return 0;
        }
        if (command == "transition-standard")
        {
            Console.WriteLine("transition=PASS layout=standard-v1 target=" + (args.Length > 2 ? args[2] : ""));
            return 0;
        }
        Console.WriteLine("{\"schema\":\"pplstate-status-v1\",\"command\":\"" + command
            + "\",\"observed_state\":\"" + observed + "\",\"selected_mode\":\"" + selected
            + "\",\"generation_id\":\"" + generation + "\",\"can_launch\":" + (canLaunch ? "true" : "false")
            + ",\"prepared_cache\":" + (prepared ? "true" : "false") + ",\"first_run\":false"
            + ",\"legacy_selected_mode\":null"
            + ",\"operation\":{\"state\":\"idle\",\"journal_present\":false}"
            + ",\"recovery\":{\"required\":false,\"action\":\"none\"}"
            + ",\"backends\":{\"asr-cpu\":" + BackendEntry(cpu, generation)
            + ",\"asr-vulkan\":" + BackendEntry(vulkan, generation)
            + ",\"asr-cuda\":" + BackendEntry(cuda, generation) + "}"
            + ",\"issue_codes\":[],"
            + "\"pack_health\":{\"python\":\"verified\",\"disk\":\"verified\",\"sources\":\"verified\"}}");
        return 0;
    }
}
'''

# Successful app: just marks the launch.
RECORDER_OK = r'''
using System;
using System.IO;
class RecorderOk
{
    static int Main(string[] args)
    {
        File.WriteAllText(Path.Combine(Environment.CurrentDirectory, "launched.txt"), "ok\n");
        return 0;
    }
}
'''

# App whose saved provider needs an unmaterialized backend: writes the
# structured backend_request diagnostic (matched by operation id) and fails.
RECORDER_BACKEND = r'''
using System;
using System.IO;
class RecorderBackend
{
    static int Main(string[] args)
    {
        string root = Environment.CurrentDirectory;
        string operationId = Environment.GetEnvironmentVariable("PURIPULY_OPERATION_ID") ?? "";
        string logs = Path.Combine(root, "var", "data_user", "logs");
        Directory.CreateDirectory(logs);
        File.AppendAllText(Path.Combine(logs, "portable.log"),
            "{\"schema\":\"pplstate-log-v1\",\"level\":\"error\",\"event\":\"backend_request\","
            + "\"operation_id\":\"" + operationId + "\",\"message\":\"ASR_BACKEND_MISSING\","
            + "\"data\":{\"feature\":\"asr-vulkan\",\"backend\":\"vulkan\"}}\n");
        return 3;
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
                    IntPtr native = (IntPtr)w.Current.NativeWindowHandle;
                    RECT rc;
                    GetClientRect(native, out rc);
                    POINT origin = new POINT { X = rc.Left, Y = rc.Top };
                    ClientToScreen(native, ref origin);
                    var client = new Dictionary<string, int>
                    {
                        { "left", origin.X }, { "top", origin.Y },
                        { "right", origin.X + (rc.Right - rc.Left) },
                        { "bottom", origin.Y + (rc.Bottom - rc.Top) },
                    };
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
                        { "title", Safe(w.Current.Name) }, { "client", client }, { "buttons", buttons },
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
        // UIA enumeration can race dialog construction/destruction; retry.
        for (int attempt = 0; attempt < 4; attempt++)
        {
            int code = Run(args);
            if (code != 9) return code;
            Thread.Sleep(400);
        }
        return 9;
    }

    static string Safe(string value)
    {
        var builder = new System.Text.StringBuilder(value.Length);
        foreach (char c in value)
            builder.Append(c < 0x20 ? '?' : c);
        return builder.ToString();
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
        Console.Out.WriteLine("CLICKED " + Safe(ordered[index].Current.Name));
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


class BackendPreparationTests(unittest.TestCase):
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
        for name, source in (("recorder-ok", RECORDER_OK), ("recorder-backend", RECORDER_BACKEND)):
            recorder = TEST_CACHE / (name + ".cs")
            recorder.write_text(source, encoding="utf-8")
            compile_cs(recorder, TEST_CACHE / (name + ".exe"), ("System.dll",))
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
        self.temporary = tempfile.TemporaryDirectory(prefix="backend case ", dir=TEST_CACHE)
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

    def native_log(self):
        path = self.fixture / "native-log.txt"
        return path.read_text(encoding="utf-8").splitlines() if path.exists() else []

    def seed_flags(self, requested_backend=""):
        state = self.fixture / "var" / "state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "launcher.json").write_text(json.dumps({
            "schema": "pplstate-launcher-state-v1", "state_hint": "ready",
            "first_run_ready": False, "prepared_cache": True, "recovery_pending": False,
            "requested_backend": requested_backend,
        }), encoding="utf-8")

    def read_flags(self):
        path = self.fixture / "var" / "state" / "launcher.json"
        return json.loads(path.read_text(encoding="utf-8")) if path.exists() else None

    def install_cache_payload(self, recorder):
        payload = self.fixture / "var" / "cache" / "portable_runtime" / "gen-a" / "payload"
        python_dir = payload / "runtime" / "python"
        python_dir.mkdir(parents=True, exist_ok=True)
        for name in ("python.exe", "pythonw.exe"):
            shutil.copy2(recorder, python_dir / name)
        (python_dir / "cached_source_bootstrap.py").write_text("# b\n", encoding="utf-8")
        (python_dir / "portable_bootstrap.py").write_text("# b\n", encoding="utf-8")

    def gui(self):
        return subprocess.Popen([str(self.fixture / "start.exe")], cwd=self.fixture,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def audit(self, process):
        result = subprocess.run([str(TEST_CACHE / "gui-audit.exe"), str(process.pid)],
                                capture_output=True, text=True, encoding="utf-8",
                                errors="replace", timeout=60, check=False)
        return json.loads(result.stdout) if result.returncode == 0 else []

    def click(self, process, window_buttons, index, wait_window=10):
        ready = wait_for(
            lambda: next((True for w in self.audit(process)
                          if len(w["buttons"]) == window_buttons), None),
            timeout=wait_window)
        if not ready:
            return subprocess.CompletedProcess(args=["clicker"], returncode=3,
                                               stdout="", stderr="WINDOW_NEVER_APPEARED")
        return subprocess.run(
            [str(TEST_CACHE / "clicker.exe"), str(process.pid), str(window_buttons), str(index)],
            capture_output=True, text=True, encoding="utf-8", errors="replace",
            timeout=60, check=False)

    def open_maintenance(self, process):
        main = wait_for(lambda: next(
            (w for w in self.audit(process) if w["title"] == "PuriPuly Heart"), None))
        self.assertIsNotNone(main, "main window must appear")
        click = self.click(process, window_buttons=4, index=2)
        self.assertEqual(click.returncode, 0, click.stderr)
        return wait_for(lambda: next(
            (w for w in self.audit(process)
             if w["title"] == "PuriPuly Heart" and len(w["buttons"]) == 6), None))

    # ---------------- headless contract ----------------

    def test_cli_ensure_backend_forwards_contract(self):
        self.install_tool(cpu="absent", vulkan="absent", cuda="absent",
                          backend_result="prepared")
        result = self.run_launcher("--cli", "ensure-backend", "asr-vulkan", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["schema"], "pplstate-backend-v1")
        self.assertEqual(document["feature"], "asr-vulkan")
        self.assertEqual(document["result"], "prepared")
        self.assertEqual(document["action"], "materialized")
        mutations = [line for line in self.native_log() if line.startswith("ensure-backend-standard")]
        self.assertEqual(mutations, [f"ensure-backend-standard {self.fixture} asr-vulkan --json --production"])
        self.assertNotIn("--yes", mutations[0], "backend preparation never takes --yes")

    def test_cli_ensure_backend_usage_and_feature_whitelist(self):
        self.install_tool()
        for arguments in (
            ("--cli", "ensure-backend"),
            ("--cli", "ensure-backend", "bogus"),
            ("--cli", "ensure-backend", "asr-cpu", "--bogus"),
            ("--cli", "ensure-backend", "asr-cpu", "--json", "--json"),
        ):
            result = self.run_launcher(*arguments)
            self.assertEqual(result.returncode, 2, arguments)
            self.assertIn("Usage:", result.stderr)
        self.assertFalse(any(line.startswith("ensure-backend-standard") for line in self.native_log()))

    def test_cli_ensure_backend_failure_forwarded_and_flag_kept(self):
        self.install_tool(backend_result="failed", backend_code="BACKEND_INVALID")
        result = self.run_launcher("--cli", "ensure-backend", "asr-cuda", "--json")
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "failed")
        self.assertEqual(document["issue_codes"], ["BACKEND_INVALID"])
        self.assertIn("BACKEND_INVALID", result.stderr)
        flags = self.read_flags()
        self.assertEqual(flags["requested_backend"], "asr-cuda",
                         "a failed preparation keeps the Maintenance action visible")

    def test_absent_backend_allows_base_launch_and_no_materialization(self):
        self.install_tool(cpu="verified", vulkan="absent", cuda="absent")
        self.install_cache_payload(TEST_CACHE / "recorder-ok.exe")
        result = self.run_launcher("--cli", "launch-command", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["source"], "compact-cache")
        self.assertFalse(document["backends"]["asr-vulkan"]["present"],
                         "absent backends are reported but never block base launch")
        self.assertTrue(document["backends"]["asr-cpu"]["present"])
        self.assertFalse(any(line.startswith("ensure-backend-standard") for line in self.native_log()),
                         "no background materialization")

    # ---------------- GUI flows (PID-filtered UIA) ----------------

    def test_gui_maintenance_prepare_action_flow(self):
        self.install_tool(vulkan="absent", backend_result="prepared")
        self.seed_flags(requested_backend="asr-vulkan")
        proc = self.gui()
        try:
            maint = self.open_maintenance(proc)
            self.assertIsNotNone(maint, "maintenance panel with Prepare action must appear")
            names = " ".join(b["name"] for b in maint["buttons"])
            self.assertIn("ASR", names, "the Prepare action must be offered")
            click = self.click(proc, window_buttons=6, index=5)
            self.assertEqual(click.returncode, 0, click.stderr)
            invoked = wait_for(
                lambda: any(line.startswith("ensure-backend-standard") for line in self.native_log()),
                timeout=10)
            ensure_lines = [line for line in self.native_log() if line.startswith("ensure-backend-standard")]
            self.assertTrue(ensure_lines, "Prepare action must invoke ensure-backend-standard for the sighted feature")
            self.assertIn("asr-vulkan", ensure_lines[0], "the sighted feature is prepared")
            # The operation returns to the main window; the sighted request is
            # cleared, and reopening Maintenance no longer offers the action.
            returned = wait_for(lambda: next(
                (w for w in self.audit(proc)
                 if w["title"] == "PuriPuly Heart" and len(w["buttons"]) == 4), None), timeout=10)
            self.assertIsNotNone(returned, "the operation must return to the main window")
            flags = wait_for(lambda: (self.read_flags() or {}).get("requested_backend") == "", timeout=8)
            self.assertTrue(flags, "successful preparation clears the sighted request")
            click = self.click(proc, window_buttons=4, index=2)
            self.assertEqual(click.returncode, 0, click.stderr)
            maint = wait_for(lambda: next(
                (w for w in self.audit(proc)
                 if w["title"] == "PuriPuly Heart" and len(w["buttons"]) == 5), None), timeout=10)
            self.assertIsNotNone(maint, "Prepare action must disappear after success")
            names = " ".join(b["name"] for b in maint["buttons"])
            self.assertNotIn("ASR", names)
        finally:
            proc.kill(); proc.wait()

    def test_gui_backend_switch_updates_action(self):
        self.install_tool()
        for feature in ("asr-cpu", "asr-cuda"):
            self.seed_flags(requested_backend=feature)
            proc = self.gui()
            try:
                maint = self.open_maintenance(proc)
                self.assertIsNotNone(maint,
                                     f"Prepare action must appear for the sighted feature {feature}")
                flags = self.read_flags()
                self.assertEqual(flags["requested_backend"], feature)
            finally:
                proc.kill(); proc.wait()
            time.sleep(0.5)

    def test_gui_launch_failure_retry_routes_into_preparation(self):
        self.install_tool(vulkan="absent", backend_result="prepared")
        self.seed_flags()
        self.install_cache_payload(TEST_CACHE / "recorder-backend.exe")
        proc = self.gui()
        try:
            main = wait_for(lambda: next(
                (w for w in self.audit(proc) if w["title"] == "PuriPuly Heart"), None))
            self.assertIsNotNone(main)
            click = self.click(proc, window_buttons=4, index=0)
            self.assertEqual(click.returncode, 0, click.stderr)
            # The app died with a backend_request diagnostic inside the grace
            # window: the friendly error dialog appears (4 small buttons).
            error_dialog = wait_for(lambda: next(
                (w for w in self.audit(proc)
                 if len(w["buttons"]) == 4
                 and max(b["bottom"] - b["top"] for b in w["buttons"]) < 48), None), timeout=12)
            self.assertIsNotNone(error_dialog, "backend failure must surface the friendly dialog")
            retry = self.click(proc, window_buttons=4, index=2)
            self.assertEqual(retry.returncode, 0, retry.stderr)
            invoked = wait_for(
                lambda: any(line.startswith("ensure-backend-standard") for line in self.native_log()),
                timeout=10)
            self.assertTrue(invoked, "Retry must route into backend preparation")
            cleared = wait_for(lambda: (self.read_flags() or {}).get("requested_backend") == "", timeout=8)
            self.assertTrue(cleared, "successful preparation clears the sighted request")
        finally:
            proc.kill(); proc.wait()

    def test_gui_successful_launch_no_materialization_and_clean_exit(self):
        self.install_tool(vulkan="absent")
        self.seed_flags()
        self.install_cache_payload(TEST_CACHE / "recorder-ok.exe")
        proc = self.gui()
        try:
            main = wait_for(lambda: next(
                (w for w in self.audit(proc) if w["title"] == "PuriPuly Heart"), None))
            self.assertIsNotNone(main)
            click = self.click(proc, window_buttons=4, index=0)
            self.assertEqual(click.returncode, 0, click.stderr)
            launched = wait_for(lambda: (self.fixture / "launched.txt").exists(), timeout=8)
            self.assertTrue(launched)
            exited = proc.wait(timeout=15)
            self.assertEqual(exited, 0, "launcher exits cleanly after a successful launch")
            self.assertFalse(any(line.startswith("ensure-backend-standard") for line in self.native_log()),
                             "a successful launch must not materialize backends")
            flags = self.read_flags()
            self.assertEqual(flags.get("requested_backend", ""), "",
                             "a clean launch never invents a backend request")
        finally:
            if proc.poll() is None:
                proc.kill(); proc.wait()

    # ---------------- source contract ----------------

    def test_source_contract_backend_wiring(self):
        source = SOURCE.read_text(encoding="utf-8")
        for wording in (
            "RunNativeEnsureBackend", "ensure-backend-standard", "RunCliEnsureBackend",
            "KnownBackendFeature", "StartEnsureBackend", "NoteBackendResult",
            "ReadBackendRequest", "backend_request", "WatchLaunchFailure",
            "btnPrepareBackend", "requested_backend", "BackendsJson",
            "asr-cpu", "asr-vulkan", "asr-cuda", "pplstate-backend-v1",
            "Prepare ASR ({0})", "Подготовить ASR ({0})",
        ):
            self.assertIn(wording, source)
        native_call = source.split("static NativeResult RunNativeEnsureBackend(", 1)[1].split(
            "\n    }", 1)[0]
        self.assertIn("--json", native_call)
        self.assertNotIn("--yes", native_call)
        cli = source.split("static int RunCliEnsureBackend(", 1)[1].split(
            "static int RunCliLaunchCommand(", 1)[0]
        self.assertIn("!KnownBackendFeature(feature)", cli)
        self.assertIn("NoteBackendResult(root, feature, true);", cli)
        usage = source.split("static int CliUsage(", 1)[1].split("return 2;", 1)[0]
        self.assertIn("ensure-backend asr-cpu|asr-vulkan|asr-cuda", usage)
        logged = source.split("bool loggedCommand", 1)[1].split(";", 1)[0]
        self.assertIn('command == "ensure-backend"', logged)
        # On-demand only: the launcher never inspects user data and never
        # rejects base launch proactively.
        launch = source.split("static int RunCliLaunchCommand(", 1)[1].split(
            "static int RunCliLogPath(", 1)[0]
        self.assertNotIn("BACKEND_MISSING", launch)
        self.assertIn("BackendsJson(status)", launch)
        # Retry routing: the watch surfaces backend_request and Retry prepares.
        watch = source.split("static void WatchLaunchFailure(", 1)[1].split(
            "static bool StartResolvedProgram(", 1)[0]
        self.assertIn("ReadBackendRequest(uiRoot ?? \"\", operationId)", watch)
        self.assertIn("StartEnsureBackend(feature);", watch)
        self.assertIn("LaunchGraceMs", source)
        # Model readiness stays app-owned: the StatusInfo backends block
        # carries no required/natively-derived user intent.
        self.assertIn("public Dictionary<string, Dictionary<string, object>> Backends;", source)
        self.assertNotIn("BackendRequired", source)
        self.assertNotIn("RequiredBackend", source)


if __name__ == "__main__":
    unittest.main(verbosity=2)
