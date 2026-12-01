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
TEST_CACHE = CACHE / "tests-launcher-recovery"
LAUNCHER = TEST_CACHE / "start-recovery-test.exe"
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


# Configurable native stand-in with a recovery block and a recover-standard
# command (stateful through stub-config.txt).
TOOL_STUB = r'''
using System;
using System.IO;
class NativeStub
{
    static int Main(string[] args)
    {
        string command = args.Length > 0 ? args[0] : "";
        string root = Environment.CurrentDirectory;
        string joined = String.Join(" ", args);
        File.AppendAllText(Path.Combine(root, "native-log.txt"), joined + "\n");
        string configPath = Path.Combine(root, "stub-config.txt");
        string observed = "development", selected = "development", generation = "gen-a";
        string recoveryAction = "rollback";
        bool canLaunch = true, recoveryRequired = false, needsYes = false, failRecover = false;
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
                else if (key == "recovery_required") recoveryRequired = value == "true";
                else if (key == "recovery_action") recoveryAction = value;
                else if (key == "recover_needs_yes") needsYes = value == "true";
                else if (key == "fail_recover") failRecover = value == "true";
            }
        }
        if (command == "recover-standard")
        {
            if (failRecover)
            {
                Console.Error.WriteLine("RECOVERY_UNSAFE");
                return 2;
            }
            if (needsYes && joined.IndexOf(" --yes") < 0)
            {
                Console.Error.WriteLine("CONFIRMATION_REQUIRED");
                Console.WriteLine("{\"schema\":\"pplstate-recovery-v1\",\"result\":\"rejected\",\"action\":\"none\",\"issue_codes\":[\"CONFIRMATION_REQUIRED\"]}");
                return 2;
            }
            File.WriteAllLines(configPath, new string[]
            {
                "observed=" + observed, "selected=" + selected, "generation=" + generation,
                "can_launch=true", "recovery_required=false", "recovery_action=none",
            });
            Console.WriteLine("{\"schema\":\"pplstate-recovery-v1\",\"result\":\"recovered\",\"action\":\""
                + recoveryAction + "\",\"recovered_state\":\"" + observed
                + "\",\"generation_id\":\"" + generation + "\",\"journal_present\":false,"
                + "\"can_launch\":true,\"issue_codes\":[]}");
            return 0;
        }
        if (command == "transition-standard")
        {
            Console.WriteLine("transition=PASS layout=standard-v1 target=" + (args.Length > 2 ? args[2] : ""));
            return 0;
        }
        string codes = recoveryRequired ? ",\"issue_codes\":[\"TRANSITION_INTERRUPTED\"]" : ",\"issue_codes\":[]";
        string recovery = recoveryRequired
            ? ",\"recovery\":{\"required\":true,\"action\":\"" + recoveryAction + "\"}"
            : ",\"recovery\":{\"required\":false,\"action\":\"none\"}";
        Console.WriteLine("{\"schema\":\"pplstate-status-v1\",\"command\":\"" + command
            + "\",\"observed_state\":\"" + observed + "\",\"selected_mode\":\"" + selected
            + "\",\"generation_id\":\"" + generation + "\",\"can_launch\":" + (canLaunch ? "true" : "false")
            + ",\"prepared_cache\":false,\"first_run\":false"
            + recovery
            + ",\"operation\":{\"state\":\"" + (recoveryRequired ? "interrupted" : "idle")
            + "\",\"journal_present\":" + (recoveryRequired ? "true" : "false") + "}"
            + codes
            + ",\"pack_health\":{\"python\":\"verified\",\"disk\":\"verified\",\"sources\":\"verified\"}}");
        return 0;
    }
}
'''

# Recorder for the ordinary root launch (runtime/python/pythonw.exe).
RECORDER = r'''
using System;
using System.IO;
class Recorder
{
    static int Main(string[] args)
    {
        File.WriteAllText(Path.Combine(Environment.CurrentDirectory, "launched.txt"), "ok\n");
        return 0;
    }
}
'''

# PID-filtered UI Automation audit: dumps every window of the given process
# with its client rect, buttons (bounds + enabled), radios, and progress bars.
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

    static int Main(string[] args)
    {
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
                    int radios = 0, progress = 0;
                    foreach (AutomationElement element in w.FindAll(TreeScope.Descendants,
                        System.Windows.Automation.Condition.TrueCondition))
                    {
                        ControlType type = element.Current.ControlType;
                        System.Windows.Rect r = element.Current.BoundingRectangle;
                        if (type == ControlType.Button && element.Current.AutomationId != "Close")
                            buttons.Add(new Dictionary<string, object>
                            {
                                { "name", element.Current.Name },
                                { "left", (int)r.Left }, { "top", (int)r.Top },
                                { "right", (int)r.Right }, { "bottom", (int)r.Bottom },
                                { "enabled", element.Current.IsEnabled },
                            });
                        else if (type == ControlType.RadioButton) radios++;
                        else if (type == ControlType.ProgressBar) progress++;
                    }
                    windows.Add(new Dictionary<string, object>
                    {
                        { "title", w.Current.Name }, { "client", client },
                        { "buttons", buttons }, { "radios", radios }, { "progress", progress },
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
using System.Windows.Automation;

class Clicker
{
    const uint BM_CLICK = 0x00F5;
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr hWnd, uint Msg, IntPtr wParam, IntPtr lParam);

    static int Main(string[] args)
    {
        try { return Run(args); }
        catch (Exception ex) { Console.Error.WriteLine("CLICKER_ERROR " + ex.GetType().Name); return 9; }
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


class RecoveryAndMutexTests(unittest.TestCase):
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
        compile_cs(recorder, TEST_CACHE / "pythonw.exe", ("System.dll",))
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
        self.temporary = tempfile.TemporaryDirectory(prefix="case ", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        shutil.copy2(LAUNCHER, self.fixture / "start.exe")

    def tearDown(self):
        # Kill anything still holding files inside the fixture (recorder
        # children, strays) before deleting it, then retry briefly.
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

    # ---------------- per-root mutex ----------------

    def test_same_root_second_gui_instance_exits(self):
        self.install_tool(observed="development", selected="development")
        first = self.gui()
        try:
            time.sleep(1.5)
            self.assertIsNone(first.poll(), "first instance must stay running")
            second = self.gui()
            try:
                time.sleep(2.0)
                self.assertIsNotNone(second.poll(),
                                     "same-root second GUI instance must exit immediately")
            finally:
                second.kill(); second.wait()
        finally:
            first.kill(); first.wait()

    def test_different_root_gui_instances_coexist(self):
        other = RecoveryAndMutexTests._second_fixture(self)
        try:
            self.install_tool(observed="development", selected="development")
            other_tool = other / "tools" / "portable_runtime.exe"
            other_tool.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(TEST_CACHE / "portable_runtime.exe", other_tool)
            (other / "stub-config.txt").write_text(
                "observed=development\nselected=development\n", encoding="utf-8")
            first, second = self.gui(), subprocess.Popen(
                [str(other / "start.exe")], cwd=other,
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                time.sleep(2.5)
                self.assertIsNone(first.poll(), "first instance must stay running")
                self.assertIsNone(second.poll(),
                                  "different-root instance must be allowed to run")
            finally:
                first.kill(); first.wait()
                second.kill(); second.wait()
        finally:
            shutil.rmtree(other, ignore_errors=True)

    @staticmethod
    def _second_fixture(test):
        path = Path(tempfile.mkdtemp(prefix="other root ", dir=TEST_CACHE))
        shutil.copy2(LAUNCHER, path / "start.exe")
        return path

    def test_source_contract_mutex_is_root_scoped(self):
        source = SOURCE.read_text(encoding="utf-8")
        self.assertIn("static string LauncherMutexName(string root)", source)
        self.assertIn("PuriPuly-Heart-Portable-Launcher-", source)
        self.assertIn("Path.GetFullPath(root).ToUpperInvariant()", source)
        self.assertIn("new Mutex(true, LauncherMutexName(root), out createdNew)", source)
        # CLI invocations return before the GUI mutex section.
        main = source.split("static void Main(string[] args)", 1)[1]
        cli_branch = main.split("Mutex mutex", 1)[0]
        self.assertIn("RunCli(root, args)", cli_branch)
        self.assertIn("return;", cli_branch)

    # ---------------- --cli prepare honesty ----------------

    def test_cli_prepare_reports_recovery_required(self):
        self.install_tool(observed="development", selected="development",
                          can_launch="true", recovery_required="true",
                          recovery_action="rollback")
        result = self.run_launcher("--cli", "prepare", "--json")
        self.assertEqual(result.returncode, 3, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["schema"], "pplstate-launcher-v1")
        self.assertEqual(document["command"], "prepare")
        self.assertEqual(document["result"], "recovery_required")
        self.assertEqual(document["action"], "none")
        self.assertIn("TRANSITION_INTERRUPTED", document["issue_codes"])
        self.assertTrue(result.stderr.strip())
        self.assertFalse(any(line.startswith("transition-standard") for line in self.native_log()),
                         "no mutation may run while recovery is pending")

    def test_cli_prepare_normal_launchable_still_ok(self):
        self.install_tool(observed="development", selected="development", can_launch="true")
        result = self.run_launcher("--cli", "prepare", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "ok")
        self.assertEqual(document["action"], "none")

    # ---------------- --cli recover ----------------

    def test_cli_recover_rejected_when_nothing_pending(self):
        self.install_tool(observed="development", selected="development",
                          can_launch="true", recovery_required="false")
        result = self.run_launcher("--cli", "recover", "--json")
        self.assertEqual(result.returncode, 2)
        document = json.loads(result.stdout)
        self.assertEqual(document["result"], "rejected")
        self.assertEqual(document["issue_codes"], ["RECOVERY_JOURNAL_MISSING"])
        self.assertFalse(any(line.startswith("recover-standard") for line in self.native_log()),
                         "no mutation may run when nothing is pending")

    def test_cli_recover_requires_yes_for_volume_deleting_completion(self):
        self.install_tool(observed="unpacked", selected="unpacked", can_launch="true",
                          recovery_required="true", recovery_action="complete",
                          recover_needs_yes="true")
        unconfirmed = self.run_launcher("--cli", "recover", "--json")
        self.assertEqual(unconfirmed.returncode, 2)
        rejected = json.loads(unconfirmed.stdout)
        self.assertEqual(rejected["result"], "rejected")
        self.assertEqual(rejected["issue_codes"], ["CONFIRMATION_REQUIRED"])
        confirmed = self.run_launcher("--cli", "recover", "--yes", "--json")
        self.assertEqual(confirmed.returncode, 0, confirmed.stderr)
        recovered = json.loads(confirmed.stdout)
        self.assertEqual(recovered["schema"], "pplstate-recovery-v1")
        self.assertEqual(recovered["result"], "recovered")
        self.assertEqual(recovered["action"], "complete")
        mutations = [line for line in self.native_log() if line.startswith("recover-standard")]
        self.assertEqual(len(mutations), 2)
        self.assertIn("--yes", mutations[1])
        self.assertNotIn("--yes", mutations[0])

    def test_cli_recover_success_refreshes_launcher_flags(self):
        self.install_tool(observed="development", selected="development", can_launch="true",
                          recovery_required="true", recovery_action="rollback")
        state = self.fixture / "var" / "state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "launcher.json").write_text(json.dumps({
            "schema": "pplstate-launcher-state-v1", "state_hint": "development",
            "first_run_ready": False, "prepared_cache": False, "recovery_pending": True,
        }), encoding="utf-8")
        result = self.run_launcher("--cli", "recover", "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        flags = json.loads((state / "launcher.json").read_text(encoding="utf-8"))
        self.assertFalse(flags["recovery_pending"], "flags must be refreshed after recovery")

    def test_cli_recover_failure_is_forwarded(self):
        self.install_tool(observed="development", selected="development", can_launch="true",
                          recovery_required="true", recovery_action="rollback",
                          fail_recover="true")
        result = self.run_launcher("--cli", "recover", "--json")
        self.assertEqual(result.returncode, 2)
        self.assertIn("RECOVERY_UNSAFE", result.stderr)

    # ---------------- GUI recovery notice ----------------

    def test_gui_shows_notice_and_launch_stays_unblocked(self):
        self.install_tool(observed="development", selected="development", can_launch="true",
                          recovery_required="true", recovery_action="rollback")
        python_dir = self.fixture / "runtime" / "python"
        python_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(TEST_CACHE / "pythonw.exe", python_dir / "pythonw.exe")
        state = self.fixture / "var" / "state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "launcher.json").write_text(json.dumps({
            "schema": "pplstate-launcher-state-v1", "state_hint": "development",
            "first_run_ready": False, "prepared_cache": False, "recovery_pending": True,
        }), encoding="utf-8")
        proc = self.gui()
        try:
            main = wait_for(lambda: next(
                (w for w in self.audit(proc)
                 if w["title"] == "PuriPuly Heart" and len(w["buttons"]) == 6), None))
            self.assertIsNotNone(main, "main window with recovery notice must appear")
            # Development + recovery pending: 4 base buttons + Installation
            # state item + Recover action.
            self.assertEqual(len(main["buttons"]), 6, main["buttons"])
            # Ordinary launch is NOT blocked by the pending recovery.
            click = self.click(proc, window_buttons=6, index=0)
            self.assertEqual(click.returncode, 0, click.stderr)
            launched = wait_for(lambda: (self.fixture / "launched.txt").exists(), timeout=8)
            self.assertTrue(launched, "explicit Launch must still work while recovery is pending")
        finally:
            proc.kill(); proc.wait()

    def test_gui_recover_button_runs_recovery_and_clears_notice(self):
        self.install_tool(observed="development", selected="development", can_launch="true",
                          recovery_required="true", recovery_action="rollback")
        state = self.fixture / "var" / "state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "launcher.json").write_text(json.dumps({
            "schema": "pplstate-launcher-state-v1", "state_hint": "development",
            "first_run_ready": False, "prepared_cache": False, "recovery_pending": True,
        }), encoding="utf-8")
        proc = self.gui()
        try:
            main = wait_for(lambda: next(
                (w for w in self.audit(proc) if w["title"] == "PuriPuly Heart"
                 and len(w["buttons"]) == 6), None))
            self.assertIsNotNone(main, "recovery notice must offer the Recover action")
            click = self.click(proc, window_buttons=6, index=5)
            self.assertEqual(click.returncode, 0, click.stderr)
            recovered = wait_for(
                lambda: any(line.startswith("recover-standard") for line in self.native_log()),
                timeout=10)
            self.assertTrue(recovered, "recover-standard must be invoked")
            cleared = wait_for(lambda: next(
                (w for w in self.audit(proc) if w["title"] == "PuriPuly Heart"
                 and len(w["buttons"]) == 5), None), timeout=10)
            self.assertIsNotNone(cleared, "notice must disappear after recovery")
            flags = json.loads((state / "launcher.json").read_text(encoding="utf-8"))
            self.assertFalse(flags["recovery_pending"])
        finally:
            proc.kill(); proc.wait()

    def test_source_contract_recovery_wiring(self):
        source = SOURCE.read_text(encoding="utf-8")
        for wording in (
            "static NativeResult RunNativeRecover(", "recover-standard", "RunCliRecover",
            "StatusRecoveryPending", "RECOVERY_JOURNAL_MISSING", "recovery_required",
            "pplstate-recovery-v1", "StartRecovery(", "ConfirmRecovery(",
            "recovery_pending", "btnRecover", "recoveryLabel",
            "Восстановить состояние", "Recover state",
        ):
            self.assertIn(wording, source)
        # Retry runs recovery first when a recovery is pending.
        transition = source.split("static void StartTransition(", 1)[1].split(
            "static void ShowReadyFlow(", 1)[0]
        self.assertIn("RecoveryPendingNow()", transition)
        self.assertIn("StartRecovery(false)", transition)
        # Never delete journals or bypass recovery in the launcher.
        self.assertNotIn("File.Delete(", source.split("static void StartRecovery(", 1)[1].split(
            "// State-aware Launch", 1)[0])
        # GUI recover invokes the native command without --yes first.
        recovery = source.split("static void StartRecovery(", 1)[1].split(
            "static bool ConfirmRecovery(", 1)[0]
        self.assertIn("RunNativeRecover(uiRoot, yes)", recovery)
        self.assertIn("StartRecovery(true);", recovery)
        # Prepare and PlanPreparation refuse to run over a pending recovery.
        prepare = source.split("static int RunCliPrepare(", 1)[1].split(
            "static int RunCliRecover(", 1)[0]
        self.assertIn('\\"recovery_required\\"', prepare)
        self.assertIn("return 3;", prepare)
        plan = source.split("static string PlanPreparation(", 1)[1].split(
            "static string ReadObservedState(", 1)[0]
        self.assertIn("StatusRecoveryPending(status)", plan)


if __name__ == "__main__":
    unittest.main(verbosity=2)
