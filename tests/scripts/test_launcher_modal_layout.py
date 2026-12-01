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
TEST_CACHE = CACHE / "tests-modal-layout"
LAUNCHER = TEST_CACHE / "start-modal-test.exe"
AUDIT = TEST_CACHE / "modal-audit.exe"
CSC = Path(os.environ.get("WINDIR", r"C:\Windows")) / "Microsoft.NET/Framework64/v4.0.30319/csc.exe"
FRAMEWORK = CSC.parent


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


# Read-only native stand-in: an unprepared Compact installation with
# first_run pending, so opening the GUI shows the preparation modal.
STATUS_STUB = r'''
using System;
class NativeStub
{
    static int Main(string[] args)
    {
        Console.WriteLine("{\"schema\":\"pplstate-status-v1\",\"command\":\"status-standard\","
            + "\"observed_state\":\"ready\",\"selected_mode\":\"ready\",\"can_launch\":false,"
            + "\"first_run\":true,\"prepared_cache\":false,\"legacy_selected_mode\":null,"
            + "\"operation\":{\"state\":\"idle\",\"journal_present\":false},\"issue_codes\":[]}");
        return 0;
    }
}
'''

# UI Automation audit helper: finds the modal window of the given process,
# maps its client area to screen coordinates, and dumps every button
# bounding rectangle (the title-bar Close button is excluded by AutomationId).
AUDIT_SOURCE = r'''
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Threading;
using System.Web.Script.Serialization;
using System.Windows.Automation;

class ModalAudit
{
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr hWnd, out RECT lpRect);
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr hWnd, ref POINT lpPoint);
    [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();

    struct RECT { public int Left; public int Top; public int Right; public int Bottom; }
    struct POINT { public int X; public int Y; }

    static int CountButtons(AutomationElement window)
    {
        int count = 0;
        foreach (AutomationElement element in window.FindAll(TreeScope.Descendants,
            new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Button)))
        {
            if (element.Current.AutomationId == "Close") continue;
            count++;
        }
        return count;
    }

    static int Main(string[] args)
    {
        int pid = int.Parse(args[0]);
        AutomationElement dialog = null;
        DateTime deadline = DateTime.UtcNow.AddSeconds(30);
        while (DateTime.UtcNow < deadline && dialog == null)
        {
            try
            {
                // The owned modal can be exposed either as a top-level window
                // or as a child of the main window in the UIA tree, so search
                // descendants and pick the window with exactly the modal's two
                // action buttons (the main window has four).
                AutomationElementCollection windows = AutomationElement.RootElement.FindAll(
                    TreeScope.Descendants,
                    new AndCondition(
                        new PropertyCondition(AutomationElement.ProcessIdProperty, pid),
                        new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Window)));
                // Only the preparation modal qualifies: exactly its two action
                // buttons. Never fall back to the main window (it may be the
                // foreground window long before the modal appears).
                foreach (AutomationElement window in windows)
                {
                    if ((IntPtr)window.Current.NativeWindowHandle == IntPtr.Zero) continue;
                    if (CountButtons(window) == 2) { dialog = window; break; }
                }
            }
            catch { }
            if (dialog == null) Thread.Sleep(200);
        }
        if (dialog == null)
        {
            Console.Error.WriteLine("DIALOG_NOT_FOUND");
            return 2;
        }
        IntPtr native = (IntPtr)dialog.Current.NativeWindowHandle;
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
        foreach (AutomationElement element in dialog.FindAll(TreeScope.Descendants,
            new PropertyCondition(AutomationElement.ControlTypeProperty, ControlType.Button)))
        {
            if (element.Current.AutomationId == "Close") continue;
            System.Windows.Rect r = element.Current.BoundingRectangle;
            buttons.Add(new Dictionary<string, object>
            {
                { "name", element.Current.Name },
                { "left", (int)r.Left }, { "top", (int)r.Top },
                { "right", (int)r.Right }, { "bottom", (int)r.Bottom },
            });
        }
        var document = new Dictionary<string, object> { { "client", client }, { "buttons", buttons } };
        Console.Out.WriteLine(new JavaScriptSerializer().Serialize(document));
        return 0;
    }
}
'''


class ModalLayoutTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        TEST_CACHE.mkdir(parents=True, exist_ok=True)
        # Defensive sweep: a leaked fixture launcher holds the single-instance
        # GUI mutex and would make every subsequent instance exit immediately.
        sweep = subprocess.run(
            [
                "powershell", "-NoProfile", "-NonInteractive", "-Command",
                "Get-CimInstance Win32_Process -Filter \"Name='start.exe'\" | "
                "Where-Object { $_.ExecutablePath -like '" + str(TEST_CACHE).replace("'", "''") + "*' } | "
                "ForEach-Object { Stop-Process -Id $_.ProcessId -Force }",
            ],
            capture_output=True, text=True, errors="replace", timeout=60, check=False,
        )
        compile_cs(
            SOURCE, LAUNCHER,
            ("System.dll", "System.Drawing.dll", "System.Windows.Forms.dll",
             "System.Core.dll", "System.Web.Extensions.dll"),
        )
        stub = TEST_CACHE / "native-stub.cs"
        stub.write_text(STATUS_STUB, encoding="utf-8")
        compile_cs(stub, TEST_CACHE / "portable_runtime.exe", ("System.dll",))
        audit = TEST_CACHE / "modal-audit.cs"
        audit.write_text(AUDIT_SOURCE, encoding="utf-8")
        compile_cs(
            audit, AUDIT,
            ("System.dll", "System.Core.dll", "System.Web.Extensions.dll",
             str(FRAMEWORK / "WPF" / "WindowsBase.dll"),
             str(FRAMEWORK / "WPF" / "UIAutomationClient.dll"),
             str(FRAMEWORK / "WPF" / "UIAutomationTypes.dll")),
        )

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="modal case ", dir=TEST_CACHE)
        self.fixture = Path(self.temporary.name)
        self.launcher = self.fixture / "start.exe"
        shutil.copy2(LAUNCHER, self.launcher)
        tool = self.fixture / "tools" / "portable_runtime.exe"
        tool.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(TEST_CACHE / "portable_runtime.exe", tool)
        state = self.fixture / "var" / "state"
        state.mkdir(parents=True, exist_ok=True)
        (state / "launcher.json").write_text(
            '{"schema":"pplstate-launcher-state-v1","state_hint":"ready",'
            '"first_run_ready":true,"prepared_cache":false}\n', encoding="utf-8",
        )

    def tearDown(self):
        self.temporary.cleanup()
        time.sleep(0.5)

    def audit_modal(self, scale=None):
        environment = os.environ.copy()
        environment.pop("PURIPULY_UI_TEST_SCALE", None)
        if scale is not None:
            environment["PURIPULY_UI_TEST_SCALE"] = str(scale)
        process = subprocess.Popen(
            [str(self.launcher)], cwd=self.fixture, env=environment,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            result = subprocess.run(
                [str(AUDIT), str(process.pid)],
                capture_output=True, text=True, encoding="utf-8", errors="replace",
                timeout=60, check=False,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)
        finally:
            process.kill()
            process.wait(timeout=10)

    def assert_buttons_fit(self, document, expect_scaled):
        client = document["client"]
        self.assertGreater(client["right"] - client["left"], 300)
        buttons = document["buttons"]
        # The preparation modal has exactly the Continue and Exit buttons.
        self.assertEqual(len(buttons), 2, buttons)
        ordered = sorted(buttons, key=lambda b: b["left"])
        for button in ordered:
            self.assertGreaterEqual(button["left"], client["left"] - 1, button)
            self.assertGreaterEqual(button["top"], client["top"] - 1, button)
            self.assertLessEqual(button["right"], client["right"] + 1, button)
            self.assertLessEqual(button["bottom"], client["bottom"] + 1, button)
        first, second = ordered
        # Sensible margins and spacing: fully inside, not overlapping, with a
        # real right margin rather than touching or crossing the border.
        self.assertGreaterEqual(first["left"] - client["left"], 8, first)
        self.assertGreaterEqual(client["right"] - second["right"], 8, second)
        self.assertGreaterEqual(second["left"] - first["right"], 4, (first, second))
        self.assertGreaterEqual(first["top"] - client["top"], 100, first)
        if expect_scaled:
            # The 150% run must actually be scaled well beyond the ambient
            # system scaling, otherwise the assertion above is vacuous.
            self.assertGreater(second["bottom"] - second["top"], 50, second)
        else:
            self.assertLessEqual(second["bottom"] - second["top"], 50, second)

    def test_ready_modal_buttons_fit_client_area_default(self):
        document = self.audit_modal()
        self.assert_buttons_fit(document, expect_scaled=False)

    def test_ready_modal_buttons_fit_client_area_scaled_150_percent(self):
        document = self.audit_modal(scale=150)
        self.assert_buttons_fit(document, expect_scaled=True)

    def test_source_contract_action_buttons_right_anchored(self):
        source = SOURCE.read_text(encoding="utf-8")
        dialog = source.split("static DialogResult ShowReadyDialog(", 1)[1].split(
            "static bool ConfirmDestructiveState(", 1)[0]
        # Buttons are sized to localized text and re-anchored to the real
        # client area on Shown, so scaling cannot overflow the border.
        self.assertIn("DialogButtonWidth(btnContinue.Text, btnContinue.Font, 140)", dialog)
        self.assertIn("DialogButtonWidth(btnCancel.Text, btnCancel.Font, 140)", dialog)
        self.assertIn("dialog.Shown += delegate", dialog)
        self.assertIn("dialog.ClientSize.Width - DialogActionMargin - btnCancel.Width", dialog)
        self.assertIn("btnCancel.Left - DialogActionGap - btnContinue.Width", dialog)
        # The old overflowing geometry must not return.
        self.assertNotIn("new Point(330, 226)", dialog)
        self.assertIn("ApplyUiTestScale(dialog);", dialog)
        # The test-only scale hook is geometry-only and opt-in.
        scale_hook = source.split("static void ApplyUiTestScale(", 1)[1].split(
            "static DialogResult ShowErrorDialog(", 1)[0]
        self.assertIn('Environment.GetEnvironmentVariable("PURIPULY_UI_TEST_SCALE")', scale_hook)
        self.assertIn("dialog.PerformAutoScale();", scale_hook)
        # The same right-anchoring applies to the Installation state dialog
        # and the error dialog.
        install = source.split("static DialogResult ShowInstallationStateDialog(", 1)[1].split(
            'target = optCompact.Checked ? "ready" : "unpacked";', 1)[0]
        self.assertIn("dialog.ClientSize.Width - DialogActionMargin - btnCancel.Width", install)
        error = source.split("static DialogResult ShowErrorDialog(", 1)[1].split(
            "static string ErrorDetails(", 1)[0]
        self.assertIn("alignButtons();", error)
        self.assertIn("dialog.Shown += delegate", error)
        self.assertNotIn("new Point(408, 112)", error)


if __name__ == "__main__":
    unittest.main(verbosity=2)
