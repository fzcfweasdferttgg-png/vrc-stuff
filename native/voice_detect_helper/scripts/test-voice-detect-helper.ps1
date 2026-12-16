#Requires -Version 5.1
[CmdletBinding()]
param(
    [string]$BuildDir = "",
    [string]$ModelPath = "",
    [string]$FixturesDir = "",
    [string]$LabRefDir = "",
    [int]$Threads = 4,
    [switch]$SkipRealModel
)
$ErrorActionPreference = "Stop"

$helperDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$repoRoot = (Resolve-Path (Join-Path $helperDir "..\..")).Path
if (-not $BuildDir) { $BuildDir = Join-Path $helperDir "build" }

& ctest --test-dir $BuildDir --output-on-failure
if ($LASTEXITCODE -ne 0) { throw "Native protocol tests failed ($LASTEXITCODE)" }
Write-Host "Model-free native protocol tests passed."

if ($SkipRealModel) { return }
if (-not $ModelPath) { $ModelPath = Join-Path $repoRoot "var\models\ecapa-tdnn-voxceleb.gguf" }
if (-not (Test-Path $ModelPath)) {
    throw "Verified ECAPA model not found at $ModelPath; pass -ModelPath or -SkipRealModel"
}
if (-not $FixturesDir) {
    $candidate = Join-Path (Split-Path -Parent $repoRoot) "prototype-1-vendors\voice-detect-lab\fixtures"
    if (Test-Path $candidate) { $FixturesDir = $candidate }
}
if (-not $FixturesDir) { throw "Fixtures directory not found; pass -FixturesDir" }
if (-not $LabRefDir) {
    $candidate = Join-Path (Split-Path -Parent $repoRoot) "prototype-1-vendors\voice-detect-lab\ref\ecapa-tdnn-voxceleb"
    if (Test-Path $candidate) { $LabRefDir = $candidate }
}

$exe = Join-Path $BuildDir "prototype-1-voice-detect-helper.exe"
$pythonCmd = Get-Command python.exe -ErrorAction SilentlyContinue
$python = if ($pythonCmd -and $pythonCmd.Source -notlike "*\WindowsApps\*") { $pythonCmd.Source } else { $null }
$pyPrefix = @()
if (-not $python) {
    $localPython = Get-ChildItem (Join-Path $env:LOCALAPPDATA "Python\pythoncore-*\python.exe") -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending | Select-Object -First 1
    if ($localPython) { $python = $localPython.FullName }
}
if (-not $python) {
    $pyLauncher = Get-Command py.exe -ErrorAction SilentlyContinue
    if ($pyLauncher) { $python = $pyLauncher.Source; $pyPrefix = @("-3") }
}
if (-not $python) {
    Write-Warning "Python 3 not found; skipping optional lab-parity script (native ctest already passed)."
    return
}
$verifyArgs = @(
    "-I", (Join-Path $PSScriptRoot "verify_ecapa.py"),
    "--exe", $exe,
    "--model", $ModelPath,
    "--fixtures", $FixturesDir,
    "--threads", $Threads.ToString()
)
if ($LabRefDir) { $verifyArgs += @("--lab-ref", $LabRefDir) }
& $python @pyPrefix @verifyArgs
if ($LASTEXITCODE -ne 0) { throw "Real ECAPA verification failed ($LASTEXITCODE)" }
