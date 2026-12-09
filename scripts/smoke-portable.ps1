#requires -Version 5.1
<#
.SYNOPSIS
    Smoke-tests a hex-vrc portable package in fresh clean directories.

.DESCRIPTION
    Copies the package produced by scripts/package-portable.ps1 into a fresh
    smoke directory and verifies it without touching the developer tree, user
    data, VRChat, or a GPU:

      1. Exact contents: every file matches the SHA-256 manifest and no
         unlisted file is present.
      2. Import posture (when dumpbin is available): no CUDA/ONNX dependency
         anywhere, the main executable and the probe import transcribe.dll
         (dynamic-backends posture), and ggml-vulkan.dll imports vulkan-1.dll.
      3. `hex-vrc status --json` runs in the clean copy and reports the
         expected schema.
      4. Safe degradation on independent COPIES of the package:
           - ggml-vulkan.dll removed        -> CPU path still initializes
           - garbage vulkan-1.dll shadow    -> CPU path still initializes
           - every backend module removed   -> clean failure, never a crash
         The lightweight CPU signal is the transcribe command reaching the
         model-open stage (a controlled "GGUF model is unavailable" error
         with a deliberately absent model proves CPU backend initialization
         survived the degradation); a real transcription is only run in
         -FullTranscription mode. When the package includes the probe, its
         `system` report adds real backend enumeration evidence.
      5. -FullTranscription (opt-in): runs a real CPU transcription of an
         explicit JFK WAV with an explicitly prepared local GGUF model and
         checks the known transcript, in the baseline and both
         Vulkan-degraded copies. Nothing is downloaded; the default mode
         never touches the ~886 MB model set.

    All child processes run with bounded timeouts; a crash (any exit code
    outside the controlled 0/1/2 set) fails the smoke.

    This script is internal build tooling, not public release documentation.

.PARAMETER PackageDir
    Package to test. Default: var/packages/hex-vrc-portable.

.PARAMETER SmokeRoot
    Parent directory for the fresh copies. Default:
    var/packages/smoke-<timestamp>. Removed on success unless
    -KeepSmokeDirs is set; always kept on failure for inspection.

.PARAMETER FullTranscription
    Enable the opt-in real transcription test. Requires -WavPath and
    -ModelPath. Uses only explicit local files; never downloads.

.PARAMETER WavPath
    Explicit path to the JFK WAV fixture (PCM16 mono 16 kHz, ~11 s).

.PARAMETER ModelPath
    Explicit path to an already-prepared whisper GGUF model.

.PARAMETER KeepSmokeDirs
    Keep the smoke copies even on success.

.PARAMETER DumpbinPath
    Explicit dumpbin.exe path. Default: newest Visual Studio 2022 MSVC
    dumpbin; import checks are skipped when none is found.

.EXAMPLE
    powershell -NoProfile -File scripts/smoke-portable.ps1

.EXAMPLE
    powershell -NoProfile -File scripts/smoke-portable.ps1 -FullTranscription `
        -WavPath U:\kimi\hex-vrc\var\test-fixtures\jfk.wav `
        -ModelPath U:\kimi\hex-vrc\var\models\asr\whisper-large-v3-turbo-Q8_0.gguf
#>
[CmdletBinding()]
param(
    [string]$PackageDir,
    [string]$SmokeRoot,
    [switch]$FullTranscription,
    [string]$WavPath,
    [string]$ModelPath,
    [switch]$KeepSmokeDirs,
    [string]$DumpbinPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:Results = @()
$script:StatusTimeoutMs = 60000
$script:TranscribeTimeoutMs = 300000
$script:KnownTranscript = 'ask not what your country can do for you'
# Exit codes a controlled hex-vrc run may produce; anything else (for example
# 0xC0000005 as a negative Int32) is a crash.
$script:CleanExitCodes = @(0, 1, 2)

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

function Add-Result {
    param([string]$Name, [bool]$Passed, [string]$Detail = '')
    $script:Results += [PSCustomObject]@{ Name = $Name; Passed = $Passed; Detail = $Detail }
    $mark = if ($Passed) { 'PASS' } else { 'FAIL' }
    $line = "  [$mark] $Name"
    if ($Detail) { $line += " -- $Detail" }
    Write-Host $line
}

function Fail {
    param([string]$Message)
    throw "smoke-portable: $Message"
}

# Run a native command with separated output streams and a hard timeout.
# Returns exit code plus captured stdout/stderr. Uses
# System.Diagnostics.Process directly: Start-Process -PassThru can return a
# process object whose ExitCode stays empty in Windows PowerShell 5.1.
function Invoke-Native {
    param(
        [string]$FilePath,
        [string[]]$Arguments,
        [int]$TimeoutMs = 60000,
        [string]$WorkingDirectory
    )
    # ProcessStartInfo joins Arguments into one command line without quoting,
    # so quote every argument that contains whitespace ourselves.
    $quoted = @($Arguments | ForEach-Object {
        if ($_ -match '\s') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ }
    })
    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $FilePath
    $startInfo.Arguments = ($quoted -join ' ')
    $startInfo.UseShellExecute = $false
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $startInfo.CreateNoWindow = $true
    if ($WorkingDirectory) { $startInfo.WorkingDirectory = $WorkingDirectory }
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    try {
        [void]$process.Start()
        # Read both streams asynchronously so a full pipe buffer cannot
        # deadlock the child while we wait on it.
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit($TimeoutMs)) {
            try { $process.Kill() } catch { }
            return [PSCustomObject]@{
                ExitCode = -1; TimedOut = $true; StdOut = ''; StdErr = "timed out after $TimeoutMs ms"
            }
        }
        # Let the asynchronous stream readers drain to EOF.
        $process.WaitForExit()
        return [PSCustomObject]@{
            ExitCode = $process.ExitCode
            TimedOut = $false
            StdOut = $stdoutTask.Result
            StdErr = $stderrTask.Result
        }
    } finally {
        $process.Dispose()
    }
}

# Verify the package against its own SHA-256 manifest: every listed file
# exists with the listed hash, and no unlisted file is present.
function Test-PackageIntegrity {
    param([string]$Root)
    $manifestPath = Join-Path $Root 'SHA256SUMS.txt'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        Fail "the package has no SHA256SUMS.txt: $Root"
    }
    $listed = @{}
    foreach ($line in (Get-Content -LiteralPath $manifestPath)) {
        if (-not $line.Trim()) { continue }
        if ($line -notmatch '^([0-9a-f]{64})  (.+)$') {
            Fail "malformed manifest line: $line"
        }
        $relative = $Matches[2]
        if ($relative -match '^([A-Za-z]:|/|\\\\)') {
            Fail "manifest path is not relative: $relative"
        }
        $listed[$relative] = $Matches[1]
    }
    $missing = @()
    $mismatched = @()
    foreach ($relative in $listed.Keys) {
        $path = Join-Path $Root ($relative -replace '/', '\')
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            $missing += $relative
            continue
        }
        $actual = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        if ($actual -ne $listed[$relative]) { $mismatched += $relative }
    }
    $unlisted = @()
    foreach ($file in (Get-ChildItem -LiteralPath $Root -Recurse -File)) {
        $relative = $file.FullName.Substring((Resolve-Path -LiteralPath $Root).Path.Length)
        $relative = $relative.TrimStart('\', '/') -replace '\\', '/'
        if ($relative -ieq 'SHA256SUMS.txt') { continue }
        if (-not $listed.ContainsKey($relative)) { $unlisted += $relative }
    }
    Add-Result 'manifest covers every packaged file' ($missing.Count -eq 0 -and $unlisted.Count -eq 0) `
        ("missing: [{0}] unlisted: [{1}]" -f ($missing -join ', '), ($unlisted -join ', '))
    Add-Result 'manifest SHA-256 hashes match' ($mismatched.Count -eq 0) `
        ("mismatched: [{0}]" -f ($mismatched -join ', '))
    return ($missing.Count -eq 0 -and $mismatched.Count -eq 0 -and $unlisted.Count -eq 0)
}

function Copy-Package {
    param([string]$Source, [string]$Destination)
    if (Test-Path -LiteralPath $Destination) {
        Remove-Item -LiteralPath $Destination -Recurse -Force
    }
    Copy-Item -LiteralPath $Source -Destination $Destination -Recurse -Force
}

function Find-Dumpbin {
    param([string]$Override)
    if ($Override) {
        if (Test-Path -LiteralPath $Override -PathType Leaf) { return (Resolve-Path -LiteralPath $Override).Path }
        Fail "-DumpbinPath does not exist: $Override"
    }
    $candidates = @()
    $vsRoot = 'C:\Program Files\Microsoft Visual Studio\2022'
    if (Test-Path -LiteralPath $vsRoot) {
        foreach ($edition in (Get-ChildItem -LiteralPath $vsRoot -Directory)) {
            $msvc = Join-Path $edition.FullName 'VC\Tools\MSVC'
            if (-not (Test-Path -LiteralPath $msvc)) { continue }
            foreach ($versionDir in (Get-ChildItem -LiteralPath $msvc -Directory)) {
                $tool = Join-Path $versionDir.FullName 'bin\Hostx64\x64\dumpbin.exe'
                $parsed = $null
                if ([version]::TryParse($versionDir.Name, [ref]$parsed) -and
                    (Test-Path -LiteralPath $tool -PathType Leaf)) {
                    $candidates += [PSCustomObject]@{ Version = $parsed; Path = $tool }
                }
            }
        }
    }
    if ($candidates.Count -eq 0) { return $null }
    return ($candidates | Sort-Object Version -Descending | Select-Object -First 1).Path
}

# Direct DLL dependencies of one binary, parsed from dumpbin /dependents.
function Get-Dependents {
    param([string]$Dumpbin, [string]$Binary)
    $output = & $Dumpbin '/dependents' $Binary 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        Fail "dumpbin failed on $Binary (exit $LASTEXITCODE)"
    }
    $dependencies = @()
    $inList = $false
    foreach ($line in ($output -split "`r?`n")) {
        if ($line -match 'dependencies:') { $inList = $true; continue }
        if ($line -match '^\s*Summary') { $inList = $false; continue }
        if ($inList -and $line -match '^\s+([A-Za-z0-9_.+-]+\.dll)\s*$') {
            $dependencies += $Matches[1].ToLowerInvariant()
        }
    }
    return $dependencies
}

function Test-ImportPosture {
    param([string]$Root, [string]$Dumpbin)
    $binaries = Get-ChildItem -LiteralPath $Root -Recurse -File |
        Where-Object { $_.Extension -in @('.exe', '.dll') }
    $forbidden = '(?i)cuda|onnx|cudart|cublas|cudnn|nvinfer|tensorrt'
    $offenders = @()
    $dependencyMap = @{}
    foreach ($binary in $binaries) {
        $dependencies = Get-Dependents -Dumpbin $Dumpbin -Binary $binary.FullName
        $dependencyMap[$binary.Name.ToLowerInvariant()] = $dependencies
        foreach ($dependency in $dependencies) {
            if ($dependency -match $forbidden) {
                $offenders += "$($binary.Name) -> $dependency"
            }
        }
    }
    Add-Result 'no CUDA/ONNX imports in any packaged binary' ($offenders.Count -eq 0) `
        ($offenders -join ', ')

    $mainDeps = $dependencyMap['hex-vrc.exe']
    Add-Result 'hex-vrc.exe imports transcribe.dll (dynamic posture)' `
        ($null -ne $mainDeps -and $mainDeps -contains 'transcribe.dll')
    $vulkanDeps = $dependencyMap['ggml-vulkan.dll']
    Add-Result 'ggml-vulkan.dll imports vulkan-1.dll' `
        ($null -ne $vulkanDeps -and $vulkanDeps -contains 'vulkan-1.dll')
    if ($dependencyMap.ContainsKey('hex-vrc-probe.exe')) {
        Add-Result 'hex-vrc-probe.exe imports transcribe.dll' `
            ($dependencyMap['hex-vrc-probe.exe'] -contains 'transcribe.dll')
    }
}

# Deterministic 0.5 s 440 Hz PCM16 mono 16 kHz WAV for the backend checks.
function New-TinyWav {
    param([string]$Path)
    $sampleRate = 16000
    $sampleCount = 8000
    $dataSize = $sampleCount * 2
    $stream = New-Object IO.MemoryStream
    $writer = New-Object IO.BinaryWriter($stream)
    $writer.Write([Text.Encoding]::ASCII.GetBytes('RIFF'))
    $writer.Write([int](36 + $dataSize))
    $writer.Write([Text.Encoding]::ASCII.GetBytes('WAVE'))
    $writer.Write([Text.Encoding]::ASCII.GetBytes('fmt '))
    $writer.Write([int]16)
    $writer.Write([int16]1)              # PCM
    $writer.Write([int16]1)              # mono
    $writer.Write([int]$sampleRate)
    $writer.Write([int]($sampleRate * 2)) # byte rate
    $writer.Write([int16]2)              # block align
    $writer.Write([int16]16)             # bits per sample
    $writer.Write([Text.Encoding]::ASCII.GetBytes('data'))
    $writer.Write([int]$dataSize)
    for ($i = 0; $i -lt $sampleCount; $i++) {
        $writer.Write([int16]([Math]::Round(8000 * [Math]::Sin(2 * [Math]::PI * 440 * $i / $sampleRate))))
    }
    $writer.Flush()
    [IO.File]::WriteAllBytes($Path, $stream.ToArray())
    $writer.Dispose()
    $stream.Dispose()
}

function Test-Status {
    param([string]$Root, [string]$Label)
    $result = Invoke-Native -FilePath (Join-Path $Root 'hex-vrc.exe') `
        -Arguments @('status', '--json') -TimeoutMs $script:StatusTimeoutMs
    if ($result.ExitCode -ne 0) {
        Add-Result "$Label`: status --json exits 0" $false `
            "exit $($result.ExitCode); stderr: $($result.StdErr.Trim())"
        return $false
    }
    try {
        $status = $result.StdOut | ConvertFrom-Json
    } catch {
        Add-Result "$Label`: status --json emits JSON" $false $_.Exception.Message
        return $false
    }
    $schemaOk = $status.schema -eq 'hex-vrc-status-v1' -and $status.portable -eq $true
    Add-Result "$Label`: status --json schema" $schemaOk "schema=$($status.schema)"
    return $schemaOk
}

# Lightweight CPU reachability proxy: with a deliberately absent model the
# transcribe command must get past CPU/Vulkan backend initialization and fail
# only at model open. A backend-initialization error here means the
# degradation broke the CPU path.
function Test-CpuBackendReachable {
    param([string]$Root, [string]$Label, [string]$TinyWav, [string]$AbsentModel)
    $result = Invoke-Native -FilePath (Join-Path $Root 'hex-vrc.exe') -Arguments @(
        'transcribe', '--model', $AbsentModel, '--language', 'en', '--backend', 'cpu', $TinyWav
    ) -TimeoutMs $script:StatusTimeoutMs
    $stderr = $result.StdErr
    if ($result.TimedOut) {
        Add-Result "$Label`: CPU backend reachable" $false 'transcribe timed out'
        return
    }
    if ($stderr -match 'GGUF model is unavailable') {
        Add-Result "$Label`: CPU backend reachable (fails only at model open)" $true
    } else {
        Add-Result "$Label`: CPU backend reachable (fails only at model open)" $false `
            "exit $($result.ExitCode); stderr: $($stderr.Trim())"
    }
}

# All backend modules gone: the run must fail with a controlled hex-vrc error
# and a clean exit code, never with a crash.
function Test-CleanFailureWithoutBackends {
    param([string]$Root, [string]$Label, [string]$TinyWav, [string]$Model)
    $result = Invoke-Native -FilePath (Join-Path $Root 'hex-vrc.exe') -Arguments @(
        'transcribe', '--model', $Model, '--language', 'en', '--backend', 'cpu', $TinyWav
    ) -TimeoutMs $script:StatusTimeoutMs
    if ($result.TimedOut) {
        Add-Result "$Label`: fails cleanly without backend modules" $false 'transcribe timed out'
        return
    }
    $clean = $script:CleanExitCodes -contains $result.ExitCode
    $controlled = $result.ExitCode -ne 0 -and $result.StdErr -match 'hex-vrc:'
    Add-Result "$Label`: fails cleanly without backend modules" ($clean -and $controlled) `
        "exit $($result.ExitCode); stderr: $($result.StdErr.Trim())"
}

# Optional probe evidence: the `system` report enumerates real backends
# without a model. Baseline and Vulkan-degraded copies must still list a CPU
# device when the vulkan stage completes; the no-modules copy only has to
# produce a parseable report without crashing.
function Test-ProbeSystem {
    param([string]$Root, [string]$Label, [bool]$ExpectCpuDevice)
    $reportDir = Join-Path $Root 'var'
    New-Item -ItemType Directory -Path $reportDir -Force | Out-Null
    $reportPath = Join-Path $reportDir 'probe-smoke-report.json'
    $result = Invoke-Native -FilePath (Join-Path $Root 'hex-vrc.exe') -Arguments @(
        'probe', 'system', '--output', $reportPath
    ) -TimeoutMs $script:TranscribeTimeoutMs
    if ($result.TimedOut) {
        Add-Result "$Label`: probe system completes" $false 'probe timed out'
        return
    }
    if (-not ($script:CleanExitCodes -contains $result.ExitCode)) {
        Add-Result "$Label`: probe system completes without crashing" $false `
            "exit $($result.ExitCode); stderr: $($result.StdErr.Trim())"
        return
    }
    if (-not (Test-Path -LiteralPath $reportPath -PathType Leaf)) {
        Add-Result "$Label`: probe system writes a report" $false 'no report file'
        return
    }
    try {
        $report = Get-Content -LiteralPath $reportPath -Raw | ConvertFrom-Json
    } catch {
        Add-Result "$Label`: probe system report parses" $false $_.Exception.Message
        return
    }
    if ($report.schema -ne 'hex-vrc-probe-report-v1') {
        Add-Result "$Label`: probe system report schema" $false "schema=$($report.schema)"
        return
    }
    if (-not $ExpectCpuDevice) {
        Add-Result "$Label`: probe system report (exit $($result.ExitCode), no crash)" $true
        return
    }
    $vulkanStage = $report.stages | Where-Object { $_.name -eq 'vulkan' } | Select-Object -First 1
    $cpuDevices = @()
    if ($null -ne $vulkanStage -and $vulkanStage.status -eq 'ok' -and $null -ne $vulkanStage.data) {
        $cpuDevices = @($vulkanStage.data.devices | Where-Object { $_.deviceType -eq 'cpu' })
    }
    Add-Result "$Label`: probe enumerates a CPU device" ($cpuDevices.Count -gt 0) `
        "vulkan stage status: $(if ($vulkanStage) { $vulkanStage.status } else { 'missing' })"
}

function Test-FullTranscription {
    param([string]$Root, [string]$Label, [string]$Wav, [string]$Model)
    $result = Invoke-Native -FilePath (Join-Path $Root 'hex-vrc.exe') -Arguments @(
        'transcribe', '--model', $Model, '--language', 'en', '--backend', 'cpu', $Wav
    ) -TimeoutMs $script:TranscribeTimeoutMs
    if ($result.TimedOut) {
        Add-Result "$Label`: CPU transcription of the JFK fixture" $false 'timed out'
        return
    }
    if ($result.ExitCode -ne 0) {
        Add-Result "$Label`: CPU transcription of the JFK fixture" $false `
            "exit $($result.ExitCode); stderr: $($result.StdErr.Trim())"
        return
    }
    try {
        $transcript = $result.StdOut | ConvertFrom-Json
    } catch {
        Add-Result "$Label`: transcription JSON parses" $false $_.Exception.Message
        return
    }
    $text = [string]$transcript.text
    $matches = $transcript.schema -eq 'hex-vrc-transcript-v1' -and
        $text.IndexOf($script:KnownTranscript, [StringComparison]::OrdinalIgnoreCase) -ge 0
    Add-Result "$Label`: CPU transcription matches the known transcript" $matches `
        "rtf=$($transcript.realTimeFactor); text: $($text.Substring(0, [Math]::Min(80, $text.Length)))..."
}

# ---------------------------------------------------------------------------

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSCommandPath)
if (-not $PackageDir) { $PackageDir = Join-Path $repoRoot 'var/packages/hex-vrc-portable' }
$PackageDir = [IO.Path]::GetFullPath($PackageDir)
if (-not (Test-Path -LiteralPath $PackageDir -PathType Container)) {
    Fail "package directory not found: $PackageDir (run scripts/package-portable.ps1 first)"
}
if (-not $SmokeRoot) {
    $SmokeRoot = Join-Path $repoRoot ('var/packages/smoke-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
}
$SmokeRoot = [IO.Path]::GetFullPath($SmokeRoot)
if (Test-Path -LiteralPath $SmokeRoot) {
    Fail "smoke root already exists (refusing to reuse a dirty directory): $SmokeRoot"
}
New-Item -ItemType Directory -Path $SmokeRoot -Force | Out-Null

if ($FullTranscription) {
    if (-not $WavPath) { Fail '-FullTranscription requires an explicit -WavPath (JFK fixture)' }
    if (-not $ModelPath) { Fail '-FullTranscription requires an explicit -ModelPath (prepared GGUF)' }
    if (-not (Test-Path -LiteralPath $WavPath -PathType Leaf)) { Fail "WAV not found: $WavPath" }
    if (-not (Test-Path -LiteralPath $ModelPath -PathType Leaf)) { Fail "model not found: $ModelPath" }
    $WavPath = (Resolve-Path -LiteralPath $WavPath).Path
    $ModelPath = (Resolve-Path -LiteralPath $ModelPath).Path
}

$hasProbe = Test-Path -LiteralPath (Join-Path $PackageDir 'hex-vrc-probe.exe') -PathType Leaf
Write-Step "Package: $PackageDir"
Write-Step "Smoke root: $SmokeRoot"
Write-Step "Probe component: $(if ($hasProbe) { 'present' } else { 'absent' })"
Write-Step "Full transcription: $(if ($FullTranscription) { 'enabled' } else { 'disabled (lightweight mode, no downloads)' })"

Write-Step 'Verifying exact package contents against the manifest'
$integrityOk = Test-PackageIntegrity -Root $PackageDir

$baseline = Join-Path $SmokeRoot 'baseline'
Write-Step 'Copying the package to a fresh clean directory'
Copy-Package -Source $PackageDir -Destination $baseline

$dumpbin = Find-Dumpbin -Override $DumpbinPath
if ($dumpbin) {
    Write-Step "Checking import posture with $dumpbin"
    Test-ImportPosture -Root $baseline -Dumpbin $dumpbin
} else {
    Write-Host '  [SKIP] dumpbin not found; import posture checks skipped'
}

$tinyWav = Join-Path $SmokeRoot 'tiny.wav'
New-TinyWav -Path $tinyWav
$absentModel = Join-Path $SmokeRoot 'deliberately-absent-model.gguf'

Write-Step 'Baseline: status and CPU backend reachability'
Test-Status -Root $baseline -Label 'baseline' | Out-Null
Test-CpuBackendReachable -Root $baseline -Label 'baseline' -TinyWav $tinyWav -AbsentModel $absentModel
if ($hasProbe) {
    Test-ProbeSystem -Root $baseline -Label 'baseline' -ExpectCpuDevice $true
}

Write-Step 'Degradation: ggml-vulkan.dll removed (on a copy)'
$noVulkan = Join-Path $SmokeRoot 'no-vulkan-module'
Copy-Package -Source $PackageDir -Destination $noVulkan
Remove-Item -LiteralPath (Join-Path $noVulkan 'ggml-vulkan.dll') -Force
Test-Status -Root $noVulkan -Label 'no-vulkan-module' | Out-Null
Test-CpuBackendReachable -Root $noVulkan -Label 'no-vulkan-module' -TinyWav $tinyWav -AbsentModel $absentModel
if ($hasProbe) {
    Test-ProbeSystem -Root $noVulkan -Label 'no-vulkan-module' -ExpectCpuDevice $true
}

Write-Step 'Degradation: garbage vulkan-1.dll shadow (on a copy)'
$garbageVulkan = Join-Path $SmokeRoot 'garbage-vulkan-loader'
Copy-Package -Source $PackageDir -Destination $garbageVulkan
# A non-PE vulkan-1.dll beside the executable shadows any real loader and
# makes the ggml-vulkan module fail to load; the CPU path must be unaffected.
[IO.File]::WriteAllBytes((Join-Path $garbageVulkan 'vulkan-1.dll'),
    [Text.Encoding]::ASCII.GetBytes('not a PE file; deliberate garbage for the loader-shadow smoke'))
Test-Status -Root $garbageVulkan -Label 'garbage-vulkan-loader' | Out-Null
Test-CpuBackendReachable -Root $garbageVulkan -Label 'garbage-vulkan-loader' -TinyWav $tinyWav -AbsentModel $absentModel
if ($hasProbe) {
    Test-ProbeSystem -Root $garbageVulkan -Label 'garbage-vulkan-loader' -ExpectCpuDevice $true
}

Write-Step 'Degradation: every backend module removed (on a copy)'
$noBackends = Join-Path $SmokeRoot 'no-backend-modules'
Copy-Package -Source $PackageDir -Destination $noBackends
Remove-Item -LiteralPath (Join-Path $noBackends 'ggml-vulkan.dll') -Force
foreach ($tier in (Get-ChildItem -LiteralPath $noBackends -Filter 'ggml-cpu-*.dll' -File)) {
    Remove-Item -LiteralPath $tier.FullName -Force
}
Test-Status -Root $noBackends -Label 'no-backend-modules' | Out-Null
if ($FullTranscription) {
    Test-CleanFailureWithoutBackends -Root $noBackends -Label 'no-backend-modules' -TinyWav $tinyWav -Model $ModelPath
} else {
    Test-CleanFailureWithoutBackends -Root $noBackends -Label 'no-backend-modules' -TinyWav $tinyWav -Model $absentModel
}
if ($hasProbe) {
    Test-ProbeSystem -Root $noBackends -Label 'no-backend-modules' -ExpectCpuDevice $false
}

if ($FullTranscription) {
    Write-Step 'Full transcription: baseline and Vulkan-degraded copies (CPU, explicit local model)'
    Test-FullTranscription -Root $baseline -Label 'baseline' -Wav $WavPath -Model $ModelPath
    Test-FullTranscription -Root $noVulkan -Label 'no-vulkan-module' -Wav $WavPath -Model $ModelPath
    Test-FullTranscription -Root $garbageVulkan -Label 'garbage-vulkan-loader' -Wav $WavPath -Model $ModelPath
}

Write-Step 'Smoke summary'
$failed = @($script:Results | Where-Object { -not $_.Passed })
$passed = @($script:Results | Where-Object { $_.Passed })
Write-Output ("Passed: {0}  Failed: {1}  (integrity gate: {2})" -f `
    $passed.Count, $failed.Count, $(if ($integrityOk) { 'ok' } else { 'FAILED' }))
foreach ($failure in $failed) {
    Write-Output "FAILED: $($failure.Name) -- $($failure.Detail)"
}

if ($failed.Count -eq 0 -and $integrityOk) {
    if (-not $KeepSmokeDirs) {
        Remove-Item -LiteralPath $SmokeRoot -Recurse -Force
        Write-Output 'Smoke directories removed.'
    } else {
        Write-Output "Smoke directories kept at $SmokeRoot"
    }
    Write-Output 'SMOKE PASS'
    exit 0
}
Write-Output "SMOKE FAIL (copies kept at $SmokeRoot)"
exit 1
