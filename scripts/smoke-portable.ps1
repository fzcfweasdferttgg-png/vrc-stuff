#requires -Version 5.1
<#
.SYNOPSIS
    Smoke-tests a hex-vrc portable package in fresh clean directories.

.DESCRIPTION
    Copies the package produced by scripts/package-portable.ps1 into a fresh
    smoke directory and verifies it without touching the developer tree, user
    data, VRChat, or a GPU:

      1. Exact contents: every file matches the SHA-256 manifest (read as
         UTF-8, so non-ASCII names round-trip) and no unlisted file is
         present; hidden files are swept with -Force enumerations.
      2. Import posture (when dumpbin is available): no CUDA/ONNX dependency
         anywhere, the main executable and the probe import transcribe.dll
         (dynamic-backends posture), ggml-vulkan.dll imports vulkan-1.dll,
         the app-local MSVC CRT runtime DLLs are bundled, and every CRT
         import of a packaged binary is satisfied in that binary's OWN
         directory (Windows never searches the package root for a child in
         overlay/ or native/peer_capture/).
      3. `hex-vrc status --json` runs in the clean copy and reports the
         expected schema, with portableRoot equal to the clean copy's var.
         Every child runs without HEX_VRC_DATA_DIR: the variable is stripped
         from each child environment so a stray value in the invoking
         environment cannot leak in, and an isolation regression proves a
         foreign HEX_VRC_DATA_DIR is ignored.
      4. Safe degradation on independent COPIES of the package:
           - native/vad removed             -> default Silero/CPU path still initializes
           - ggml-vulkan.dll removed        -> CPU path still initializes
           - garbage vulkan-1.dll shadow    -> CPU path still initializes
           - every backend module removed   -> clean failure, never a crash
         The lightweight CPU signal is the transcribe command reaching the
         model-open stage (a controlled exit 1 with a "GGUF model is
         unavailable" error and a deliberately absent model proves CPU
         backend initialization survived the degradation; a crash during
         teardown cannot pass, because the controlled exit code is required);
         a real transcription is only run in -FullTranscription mode. When
         the package includes the probe, its `system` report adds real
         backend enumeration evidence.
      5. -FullTranscription (opt-in): runs a real CPU transcription of an
         explicit JFK WAV with an explicitly prepared local GGUF model and
         checks the known transcript, in the baseline and both
         Vulkan-degraded copies. Nothing is downloaded; the default mode
         never touches the ~886 MB model set.
      6. When the package includes the overlay child (overlay/), its pinned
         component SHA-256 identities are re-validated in the clean copy and
         the child runs --version and --check-startup-contract (neither
         needs SteamVR), asserting the exact v16 capability contracts the
         parent pins in overlay_protocol.rs. The real SteamVR/OpenVR launch
         is deliberately not exercised: an absent SteamVR is not a success
         criterion, so the smoke claims only the contract and version
         evidence.

    Self-test regressions run on every invocation: hidden files are
    manifested and hash-checked, hidden unlisted files are rejected,
    non-ASCII filenames round-trip through the UTF-8 manifest, a foreign
    HEX_VRC_DATA_DIR is ignored by smoke children, and a synthetic
    root-only CRT layout fails the directory-aware CRT check while the
    corrected beside-the-child layout passes (dumpbin-gated).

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
# Pinned identities of the packaged PuriPuly Heart OpenVR child (contract
# v16, puripuly-heart-overlay 2.10.0). These must match
# scripts/package-portable.ps1; the openvr_api.dll hash mirrors
# overlay_protocol::OPENVR_VENDOR_DLL_SHA256.
$script:OverlayPinnedFiles = [ordered]@{
    'PuriPulyHeartOverlay.exe' = '6142a4aace704a0038d976da69d6d105e15d4350466776cf2ec1737db69f93d9'
    'openvr_api.dll' = 'bab8ac6ef64e68a9ca53315b0014d131088584b2efdfa6db511d67ec03cfcb4a'
    'puripuly_heart/data/fonts/NotoSansCJK-Medium.ttc' = '197d5e1e019faca33a4d55931c7d68b8056f3b97cb862049f5cb8de9efdfb8ce'
}
$script:OverlayNoticeFiles = @(
    'NOTICE.txt',
    'licenses/LICENSE-PuriPuly-Heart-AGPL-3.0.txt',
    'licenses/LICENSE-OpenVR.txt',
    'licenses/LICENSE-NotoSansCJK-OFL-1.1.txt'
)
# The exact --check-startup-contract values the parent pins in
# overlay_protocol.rs: manifest contract v16 plus the execution, retry, and
# speaker-identity capability contracts.
$script:OverlayExpectedContractVersion = 16
# The app-local MSVC CRT set every package bundles (see
# scripts/package-portable.ps1); placement is directory-local because
# Windows searches a process's own directory, never the package root.
$script:CrtDlls = @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
$script:AllowedVadHelperSystemDlls = @('kernel32.dll', 'msvcrt.dll', 'advapi32.dll', 'ntdll.dll', 'api-ms-win-core-synch-l1-2-0.dll')
$script:VadHelperGgmlDlls = @('ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-vulkan.dll')
$script:VadHelperLicenses = @(
    'native/vad/licenses/LICENSE-vad.cpp',
    'native/vad/licenses/LICENSE-ggml',
    'native/vad/licenses/LICENSE-nlohmann-json'
)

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
#
# Every child runs without HEX_VRC_DATA_DIR: the clean copies must prove
# portable behavior on their own, so a stray value in the invoking
# environment must never leak into a smoke child.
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
    # The variable is removed (not emptied): AppPaths::discover treats a set
    # HEX_VRC_DATA_DIR as an override, so the child must not see it at all.
    $startInfo.EnvironmentVariables.Remove('HEX_VRC_DATA_DIR')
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

# Quiet core of the package integrity check so the self-test regressions can
# reuse it without touching the result list. The manifest is UTF-8 without a
# BOM (package-portable.ps1 writes it with [IO.File]::WriteAllText); PS 5.1's
# default read would mis-decode non-ASCII paths, so read it as UTF-8.
function Get-PackageIntegrity {
    param([string]$Root)
    $manifestPath = Join-Path $Root 'SHA256SUMS.txt'
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        Fail "the package has no SHA256SUMS.txt: $Root"
    }
    $listed = @{}
    foreach ($line in (Get-Content -LiteralPath $manifestPath -Encoding UTF8)) {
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
    # -Force: hidden files are package content too; an unlisted hidden file
    # must be rejected, not silently shipped.
    foreach ($file in (Get-ChildItem -LiteralPath $Root -Recurse -File -Force)) {
        $relative = $file.FullName.Substring((Resolve-Path -LiteralPath $Root).Path.Length)
        $relative = $relative.TrimStart('\', '/') -replace '\\', '/'
        if ($relative -ieq 'SHA256SUMS.txt') { continue }
        if (-not $listed.ContainsKey($relative)) { $unlisted += $relative }
    }
    return [PSCustomObject]@{
        Missing    = $missing
        Mismatched = $mismatched
        Unlisted   = $unlisted
    }
}

# Verify the package against its own SHA-256 manifest: every listed file
# exists with the listed hash, and no unlisted file is present.
function Test-PackageIntegrity {
    param([string]$Root)
    $report = Get-PackageIntegrity -Root $Root
    Add-Result 'manifest covers every packaged file' `
        ($report.Missing.Count -eq 0 -and $report.Unlisted.Count -eq 0) `
        ("missing: [{0}] unlisted: [{1}]" -f ($report.Missing -join ', '), ($report.Unlisted -join ', '))
    Add-Result 'manifest SHA-256 hashes match' ($report.Mismatched.Count -eq 0) `
        ("mismatched: [{0}]" -f ($report.Mismatched -join ', '))
    return ($report.Missing.Count -eq 0 -and $report.Mismatched.Count -eq 0 -and
        $report.Unlisted.Count -eq 0)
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

# Directory-aware CRT satisfaction: a packaged binary's CRT imports must be
# satisfied by files in the binary's OWN directory. Windows searches the
# application's directory first, and a child process in a subdirectory (the
# overlay child in overlay/, the peer-capture helper in native/peer_capture/)
# never sees the package root, so a root-only CRT layout leaves those
# children broken on a machine without the Visual C++ redist. Returns one
# "<relative binary> -> <dll>" entry per unsatisfied import.
function Get-UnsatisfiedCrtImports {
    param([string]$Root, [string]$Dumpbin)
    $rootPath = (Resolve-Path -LiteralPath $Root).Path
    $failures = @()
    $binaries = Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force |
        Where-Object { $_.Extension -in @('.exe', '.dll') }
    foreach ($binary in $binaries) {
        foreach ($dependency in (Get-Dependents -Dumpbin $Dumpbin -Binary $binary.FullName)) {
            if ($dependency -notmatch '^(msvcp|vcruntime|vccorlib|concrt)140.*\.dll$') { continue }
            if (-not (Test-Path -LiteralPath (Join-Path $binary.Directory.FullName $dependency) -PathType Leaf)) {
                $relative = $binary.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
                $failures += "$relative -> $dependency"
            }
        }
    }
    return $failures
}

function Test-ImportPosture {
    param([string]$Root, [string]$Dumpbin)
    # -Force: hidden binaries must be import-checked too.
    $binaries = @(Get-ChildItem -LiteralPath $Root -Recurse -File -Force |
        Where-Object { $_.Extension -in @('.exe', '.dll') })
    $forbidden = '(?i)cuda|onnx|cudart|cublas|cudnn|nvinfer|tensorrt'
    $offenders = @()
    # Key by package-relative path, never by basename: root ggml*.dll and
    # native/vad/ggml*.dll have identical filenames and must both be checked.
    $rootPath = (Resolve-Path -LiteralPath $Root).Path
    $dependencyMap = @{}
    foreach ($binary in $binaries) {
        $relative = $binary.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        $dependencies = Get-Dependents -Dumpbin $Dumpbin -Binary $binary.FullName
        $dependencyMap[$relative.ToLowerInvariant()] = $dependencies
        foreach ($dependency in $dependencies) {
            if ($dependency -match $forbidden) {
                $offenders += "$relative -> $dependency"
            }
        }
    }
    Add-Result 'no CUDA/ONNX imports in any packaged binary' ($offenders.Count -eq 0) `
        ($offenders -join ', ')
    $vadBinaryKeys = @('hex-vrc-vad-helper.exe') + $script:VadHelperGgmlDlls |
        ForEach-Object { "native/vad/$($_.ToLowerInvariant())" }
    $missingVadChecks = @($vadBinaryKeys | Where-Object { -not $dependencyMap.ContainsKey($_) })
    Add-Result 'every packaged binary import-checked without basename collisions' `
        ($dependencyMap.Count -eq $binaries.Count -and $missingVadChecks.Count -eq 0) `
        ("binaries=$($binaries.Count) mapped=$($dependencyMap.Count) missingVad=[$($missingVadChecks -join ', ')]")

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

    # The package must carry the MSVC CRT app-locally: the default native
    # artifacts import it, and a machine without the redist installed must
    # still start the package.
    $crtDlls = @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
    $missingCrt = @($crtDlls | Where-Object { -not $dependencyMap.ContainsKey($_) })
    Add-Result 'package bundles the app-local MSVC CRT runtime' ($missingCrt.Count -eq 0) `
        ("missing: [{0}]" -f ($missingCrt -join ', '))

    $transcribeDeps = $dependencyMap['transcribe.dll']
    Add-Result 'transcribe.dll imports the MSVC CRT (app-local runtime required)' `
        ($null -ne $transcribeDeps -and
        $transcribeDeps -contains 'msvcp140.dll' -and
        $transcribeDeps -contains 'vcruntime140.dll' -and
        $transcribeDeps -contains 'vcruntime140_1.dll')
    $helperDeps = $dependencyMap['native/peer_capture/hex-vrc-peer-capture.exe']
    Add-Result 'peer-capture helper imports vcruntime140.dll' `
        ($null -ne $helperDeps -and $helperDeps -contains 'vcruntime140.dll')
    if ($dependencyMap.ContainsKey('native/vad/hex-vrc-vad-helper.exe')) {
        $vadDeps = $dependencyMap['native/vad/hex-vrc-vad-helper.exe']
        $allowedHelper = @($script:AllowedVadHelperSystemDlls) + @('ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll')
        $unexpectedVadDeps = @($vadDeps | Where-Object { $allowedHelper -notcontains $_ })
        Add-Result 'vad.cpp helper imports only system DLLs and its pinned ggml modules' `
            ($unexpectedVadDeps.Count -eq 0) ($unexpectedVadDeps -join ', ')
        foreach ($dll in $script:VadHelperGgmlDlls) {
            $dllDeps = $dependencyMap["native/vad/$($dll.ToLowerInvariant())"]
            $allowed = @($script:AllowedVadHelperSystemDlls) + @('ggml-base.dll')
            if ($dll -ieq 'ggml-vulkan.dll') { $allowed += 'vulkan-1.dll' }
            $bad = @($dllDeps | Where-Object { $allowed -notcontains $_ })
            Add-Result "native/vad/$dll has no MinGW/CUDA/ONNX imports" `
                ($null -ne $dllDeps -and $bad.Count -eq 0) ($bad -join ', ')
        }
        Add-Result 'native/vad/ggml-vulkan.dll imports the system vulkan-1.dll loader' `
            ($dependencyMap['native/vad/ggml-vulkan.dll'] -contains 'vulkan-1.dll')
    }

    # Every CRT import must be satisfied in the binary's own directory (see
    # Get-UnsatisfiedCrtImports): a CRT import only satisfied by the build
    # machine's installed redist would break the package on a clean machine.
    $unsatisfiedCrt = @(Get-UnsatisfiedCrtImports -Root $Root -Dumpbin $Dumpbin)
    Add-Result 'CRT imports of packaged binaries are satisfied beside each binary' `
        ($unsatisfiedCrt.Count -eq 0) ($unsatisfiedCrt -join ', ')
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
    # The clean copy must resolve its own var, not a data dir from the
    # invoking environment (see the HEX_VRC_DATA_DIR isolation regression).
    $expectedRoot = [IO.Path]::GetFullPath((Join-Path $Root 'var'))
    $actualRoot = ''
    $rootProperty = $status.PSObject.Properties['portableRoot']
    if ($null -ne $rootProperty -and $rootProperty.Value) {
        $actualRoot = [IO.Path]::GetFullPath([string]$rootProperty.Value)
    }
    $rootOk = $actualRoot.Equals($expectedRoot, [StringComparison]::OrdinalIgnoreCase)
    Add-Result "$Label`: status portableRoot is the clean copy's var" $rootOk `
        "portableRoot=$actualRoot"
    return ($schemaOk -and $rootOk)
}

# Lightweight CPU reachability proxy: with a deliberately absent model the
# transcribe command must get past CPU/Vulkan backend initialization and fail
# only at model open. The controlled failure is exit code 1 with the
# model-open error: requiring the exit code means a teardown crash (any code
# outside the controlled set) cannot pass just because the error text made it
# to stderr before the process died.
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
    if ($result.ExitCode -eq 1 -and $stderr -match 'GGUF model is unavailable') {
        Add-Result "$Label`: CPU backend reachable (controlled exit 1 at model open)" $true
    } else {
        Add-Result "$Label`: CPU backend reachable (controlled exit 1 at model open)" $false `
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

# Packaged PuriPuly Heart OpenVR child: pinned component identities
# re-validated in the clean copy, then --version and
# --check-startup-contract. Neither flag needs SteamVR; the real
# SteamVR/OpenVR launch is deliberately not exercised, because an absent
# SteamVR is not a success criterion.
function Test-OverlayChild {
    param([string]$Root, [string]$Label)
    $overlayDir = Join-Path $Root 'overlay'
    foreach ($relative in $script:OverlayPinnedFiles.Keys) {
        $path = Join-Path $overlayDir ($relative -replace '/', '\')
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            Add-Result "$Label`: overlay component $relative present" $false 'missing'
            continue
        }
        $actual = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        Add-Result "$Label`: overlay component $relative matches the pinned SHA-256" `
            ($actual -eq $script:OverlayPinnedFiles[$relative]) "sha256=$actual"
    }
    $missingNotices = @($script:OverlayNoticeFiles | Where-Object {
        -not (Test-Path -LiteralPath (Join-Path $overlayDir ($_ -replace '/', '\')) -PathType Leaf) })
    Add-Result "$Label`: overlay licenses and NOTICE ship" ($missingNotices.Count -eq 0) `
        ("missing: [{0}]" -f ($missingNotices -join ', '))

    # The child is its own process and imports all three CRT DLLs: Windows
    # searches overlay/, not the package root, so the CRT must sit beside the
    # child (directory-local rule; the dumpbin-based per-binary check in
    # Test-ImportPosture enforces the same for every binary).
    $missingCrt = @($script:CrtDlls | Where-Object {
        -not (Test-Path -LiteralPath (Join-Path $overlayDir $_) -PathType Leaf) })
    Add-Result "$Label`: overlay child has the app-local CRT beside it" ($missingCrt.Count -eq 0) `
        ("missing: [{0}]" -f ($missingCrt -join ', '))

    $childExe = Join-Path $overlayDir 'PuriPulyHeartOverlay.exe'
    $version = Invoke-Native -FilePath $childExe -Arguments @('--version') `
        -TimeoutMs $script:StatusTimeoutMs
    $versionText = $version.StdOut.Trim()
    Add-Result "$Label`: overlay --version" `
        ($version.ExitCode -eq 0 -and $versionText -match '^\d+\.\d+\.\d+$') `
        "exit $($version.ExitCode); version=$versionText"

    $contractResult = Invoke-Native -FilePath $childExe -Arguments @('--check-startup-contract') `
        -TimeoutMs $script:StatusTimeoutMs
    if ($contractResult.ExitCode -ne 0) {
        Add-Result "$Label`: overlay --check-startup-contract" $false `
            "exit $($contractResult.ExitCode); stderr: $($contractResult.StdErr.Trim())"
        return
    }
    try {
        $contract = $contractResult.StdOut | ConvertFrom-Json
    } catch {
        Add-Result "$Label`: overlay startup contract parses" $false $_.Exception.Message
        return
    }
    # The exact capability contracts the parent requires
    # (overlay_protocol.rs OVERLAY_*_CONTRACT_* constants).
    $contractOk = $contract.contract_version -eq $script:OverlayExpectedContractVersion -and
        $contract.execution_contract.version -eq 1 -and
        $contract.execution_contract.revision -eq 'r2' -and
        $contract.native_presentation_retry.version -eq 2 -and
        $contract.native_presentation_retry.ownership -eq 'exclusive' -and
        $contract.speaker_identity_presentation.version -eq 2 -and
        $contract.speaker_identity_presentation.policy -eq 'immutable_first_readable_style'
    Add-Result "$Label`: overlay startup contract matches the pinned v16 capabilities" $contractOk `
        "contract_version=$($contract.contract_version); app_version=$($contract.app_version)"
    Write-Host '  [SKIP] overlay SteamVR/OpenVR launch is not exercised (no-SteamVR is not a success); only the startup contract and version are validated'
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

# Isolation regression: with HEX_VRC_DATA_DIR pointing at a foreign root in
# the invoking environment, a smoke child must still resolve its own portable
# var, because Invoke-Native strips the variable from every child
# environment. The foreign root must stay untouched.
function Test-DataDirIsolation {
    param([string]$Root, [string]$Label, [string]$ForeignRoot)
    New-Item -ItemType Directory -Path $ForeignRoot -Force | Out-Null
    $saved = $env:HEX_VRC_DATA_DIR
    $env:HEX_VRC_DATA_DIR = $ForeignRoot
    try {
        $result = Invoke-Native -FilePath (Join-Path $Root 'hex-vrc.exe') `
            -Arguments @('status', '--json') -TimeoutMs $script:StatusTimeoutMs
    } finally {
        if ($null -eq $saved) {
            Remove-Item -LiteralPath 'Env:HEX_VRC_DATA_DIR' -ErrorAction SilentlyContinue
        } else {
            $env:HEX_VRC_DATA_DIR = $saved
        }
    }
    if ($result.ExitCode -ne 0) {
        Add-Result "$Label`: HEX_VRC_DATA_DIR isolation" $false `
            "exit $($result.ExitCode); stderr: $($result.StdErr.Trim())"
        return
    }
    try {
        $status = $result.StdOut | ConvertFrom-Json
    } catch {
        Add-Result "$Label`: HEX_VRC_DATA_DIR isolation" $false $_.Exception.Message
        return
    }
    $expectedRoot = [IO.Path]::GetFullPath((Join-Path $Root 'var'))
    $actualRoot = ''
    $rootProperty = $status.PSObject.Properties['portableRoot']
    if ($null -ne $rootProperty -and $rootProperty.Value) {
        $actualRoot = [IO.Path]::GetFullPath([string]$rootProperty.Value)
    }
    $foreignFiles = @(Get-ChildItem -LiteralPath $ForeignRoot -Recurse -Force -File)
    $isolated = $actualRoot.Equals($expectedRoot, [StringComparison]::OrdinalIgnoreCase) -and
        $foreignFiles.Count -eq 0
    Add-Result "$Label`: HEX_VRC_DATA_DIR isolation (foreign root ignored)" $isolated `
        "portableRoot=$actualRoot; foreign files: $($foreignFiles.Count)"
}

# Self-test regressions for the integrity checker itself, run on every
# invocation against tiny fixtures:
#   * hidden files: a manifest built the way package-portable.ps1 builds it
#     (-Force enumeration, UTF-8 no BOM) covers a hidden file, an unlisted
#     hidden file is rejected, and a tampered hidden file is caught;
#   * non-ASCII filenames round-trip through the UTF-8 manifest on PS 5.1.
function Test-IntegrityRegressions {
    param([string]$WorkDir)

    $hiddenDir = Join-Path $WorkDir 'hidden-fixture'
    New-Item -ItemType Directory -Path $hiddenDir -Force | Out-Null
    $shownFile = Join-Path $hiddenDir 'shown.dll'
    $hiddenListed = Join-Path $hiddenDir 'hidden-listed.dll'
    [IO.File]::WriteAllBytes($shownFile, [Text.Encoding]::ASCII.GetBytes('shown fixture'))
    [IO.File]::WriteAllBytes($hiddenListed, [Text.Encoding]::ASCII.GetBytes('hidden listed fixture'))
    [IO.File]::SetAttributes($hiddenListed, [IO.FileAttributes]::Hidden)
    # Same enumeration and write the package script uses for the manifest.
    $lines = @()
    foreach ($file in (Get-ChildItem -LiteralPath $hiddenDir -Recurse -File -Force)) {
        $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $lines += "$hash  $($file.Name)"
    }
    [IO.File]::WriteAllText((Join-Path $hiddenDir 'SHA256SUMS.txt'), ($lines -join "`n") + "`n")
    $report = Get-PackageIntegrity -Root $hiddenDir
    $listedHiddenOk = $report.Missing.Count -eq 0 -and $report.Mismatched.Count -eq 0 -and
        $report.Unlisted.Count -eq 0
    Add-Result 'self-test: listed hidden files are manifested and hash-checked' $listedHiddenOk `
        ("missing=[{0}] mismatched=[{1}] unlisted=[{2}]" -f `
        ($report.Missing -join ', '), ($report.Mismatched -join ', '), ($report.Unlisted -join ', '))

    $hiddenUnlisted = Join-Path $hiddenDir 'hidden-unlisted.dll'
    [IO.File]::WriteAllBytes($hiddenUnlisted, [Text.Encoding]::ASCII.GetBytes('hidden unlisted fixture'))
    [IO.File]::SetAttributes($hiddenUnlisted, [IO.FileAttributes]::Hidden)
    $report = Get-PackageIntegrity -Root $hiddenDir
    $unlistedHiddenOk = $report.Unlisted -contains 'hidden-unlisted.dll'
    Add-Result 'self-test: unlisted hidden files are rejected' $unlistedHiddenOk `
        ("unlisted: [{0}]" -f ($report.Unlisted -join ', '))

    Remove-Item -LiteralPath $hiddenUnlisted -Force
    # CREATE_ALWAYS cannot overwrite a hidden file; delete it first.
    Remove-Item -LiteralPath $hiddenListed -Force
    [IO.File]::WriteAllBytes($hiddenListed, [Text.Encoding]::ASCII.GetBytes('tampered hidden fixture'))
    $report = Get-PackageIntegrity -Root $hiddenDir
    $tamperedHiddenOk = $report.Mismatched -contains 'hidden-listed.dll'
    Add-Result 'self-test: tampered hidden files fail the hash check' $tamperedHiddenOk `
        ("mismatched: [{0}]" -f ($report.Mismatched -join ', '))

    # The non-ASCII name is built from code points so this script stays pure
    # ASCII: PS 5.1 misreads a BOM-less UTF-8 script file.
    $unicodeDir = Join-Path $WorkDir 'unicode-fixture'
    New-Item -ItemType Directory -Path $unicodeDir -Force | Out-Null
    $unicodeName = 'caf' + [char]0x00E9 + '-' + [char]0x8CC7 + [char]0x6599 + '.md'
    $unicodeFile = Join-Path $unicodeDir $unicodeName
    [IO.File]::WriteAllBytes($unicodeFile, [Text.Encoding]::UTF8.GetBytes('non-ascii name fixture'))
    $hash = (Get-FileHash -LiteralPath $unicodeFile -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $unicodeDir 'SHA256SUMS.txt'), "$hash  $unicodeName`n")
    $report = Get-PackageIntegrity -Root $unicodeDir
    $unicodeOk = $report.Missing.Count -eq 0 -and $report.Mismatched.Count -eq 0 -and
        $report.Unlisted.Count -eq 0
    Add-Result 'self-test: non-ASCII filenames round-trip through the UTF-8 manifest' $unicodeOk `
        ("missing=[{0}] mismatched=[{1}] unlisted=[{2}]" -f `
        ($report.Missing -join ', '), ($report.Mismatched -join ', '), ($report.Unlisted -join ', '))

    # Basename-collision regression: root and native/vad ship same-named ggml
    # DLLs. Package-relative keys must keep both entries distinct.
    $collisionDir = Join-Path $WorkDir 'collision-fixture'
    $collisionVad = Join-Path $collisionDir 'native\vad'
    New-Item -ItemType Directory -Path $collisionVad -Force | Out-Null
    [IO.File]::WriteAllBytes((Join-Path $collisionDir 'ggml-vulkan.dll'), [byte[]](1, 2, 3))
    [IO.File]::WriteAllBytes((Join-Path $collisionVad 'ggml-vulkan.dll'), [byte[]](4, 5, 6))
    $collisionRoot = (Resolve-Path -LiteralPath $collisionDir).Path
    $collisionMap = @{}
    foreach ($file in (Get-ChildItem -LiteralPath $collisionDir -Recurse -File -Filter '*.dll')) {
        $rel = $file.FullName.Substring($collisionRoot.Length).TrimStart('\', '/') -replace '\\', '/'
        $collisionMap[$rel.ToLowerInvariant()] = [IO.File]::ReadAllBytes($file.FullName)[0]
    }
    $collisionOk = $collisionMap.Count -eq 2 -and
        $collisionMap['ggml-vulkan.dll'] -eq 1 -and
        $collisionMap['native/vad/ggml-vulkan.dll'] -eq 4
    Add-Result 'self-test: relative import-map keys avoid root/native-vad basename collisions' $collisionOk `
        "keys=[$($collisionMap.Keys -join ', ')]"
}

# Directory-aware CRT regression on a synthetic layout built from real
# packaged binaries: a root-only CRT layout must FAIL the check for a child
# in a subdirectory, and the corrected layout (the same CRT beside the
# child) must pass. Uses the peer-capture helper as the subdirectory child
# because it imports vcruntime140.dll and ships in every package. Gated on
# dumpbin like the import posture checks.
function Test-CrtLayoutRegression {
    param([string]$WorkDir, [string]$PackageRoot, [string]$Dumpbin)
    $helperSource = Join-Path $PackageRoot 'native\peer_capture\hex-vrc-peer-capture.exe'
    if (-not (Test-Path -LiteralPath $helperSource -PathType Leaf)) {
        Fail "the packaged peer-capture helper is missing: $helperSource"
    }
    $layout = Join-Path $WorkDir 'crt-layout'
    $subDir = Join-Path $layout 'sub'
    New-Item -ItemType Directory -Path $subDir -Force | Out-Null
    # Root-only CRT: the subdirectory child must be reported unsatisfied.
    foreach ($dll in $script:CrtDlls) {
        Copy-Item -LiteralPath (Join-Path $PackageRoot $dll) -Destination $layout
    }
    Copy-Item -LiteralPath $helperSource -Destination $subDir
    $rootOnly = @(Get-UnsatisfiedCrtImports -Root $layout -Dumpbin $Dumpbin)
    $expectedFailure = 'sub/hex-vrc-peer-capture.exe -> vcruntime140.dll'
    Add-Result 'self-test: root-only CRT layout fails for a subdirectory child' `
        ($rootOnly -contains $expectedFailure) ($rootOnly -join ', ')
    # Corrected layout: the same CRT beside the child satisfies the import.
    Copy-Item -LiteralPath (Join-Path $PackageRoot 'vcruntime140.dll') -Destination $subDir
    $corrected = @(Get-UnsatisfiedCrtImports -Root $layout -Dumpbin $Dumpbin)
    Add-Result 'self-test: CRT beside the child passes the directory-aware check' `
        ($corrected.Count -eq 0) ($corrected -join ', ')
}

# Send one HXVD v1 JSON control message to the packaged vad.cpp helper and
# read its first JSON reply, with a hard timeout and guaranteed cleanup.
function Invoke-VadHelperControl {
    param([string]$Exe, [hashtable]$Message)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $Exe
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.EnvironmentVariables.Clear()
    $psi.EnvironmentVariables['SystemRoot'] = $env:SystemRoot
    $psi.EnvironmentVariables['windir'] = $env:SystemRoot
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $psi
    try {
        [void]$process.Start()
        $body = [Text.Encoding]::UTF8.GetBytes(($Message | ConvertTo-Json -Compress))
        $header = New-Object byte[] 12
        [Text.Encoding]::ASCII.GetBytes('HXVD').CopyTo($header, 0)
        [BitConverter]::GetBytes([uint16]1).CopyTo($header, 4)
        [BitConverter]::GetBytes([uint16]1).CopyTo($header, 6)
        [BitConverter]::GetBytes([uint32]$body.Length).CopyTo($header, 8)
        $process.StandardInput.BaseStream.Write($header, 0, 12)
        $process.StandardInput.BaseStream.Write($body, 0, $body.Length)
        $process.StandardInput.BaseStream.Flush()
        $process.StandardInput.Close()
        $stream = $process.StandardOutput.BaseStream
        $readHeader = New-Object byte[] 12
        $offset = 0
        while ($offset -lt 12) {
            $task = $stream.ReadAsync($readHeader, $offset, 12 - $offset)
            if (-not $task.Wait(10000) -or $task.Result -le 0) { break }
            $offset += $task.Result
        }
        $reply = $null
        if ($offset -eq 12) {
            $payloadLen = [BitConverter]::ToInt32($readHeader, 8)
            if ($payloadLen -gt 0 -and $payloadLen -le 65536) {
                $payload = New-Object byte[] $payloadLen
                $read = 0
                while ($read -lt $payloadLen) {
                    $task = $stream.ReadAsync($payload, $read, $payloadLen - $read)
                    if (-not $task.Wait(10000) -or $task.Result -le 0) { break }
                    $read += $task.Result
                }
                if ($read -eq $payloadLen) {
                    $reply = [Text.Encoding]::UTF8.GetString($payload) | ConvertFrom-Json
                }
            }
        }
        if (-not $process.WaitForExit(5000)) { try { $process.Kill() } catch { } }
        $exitCode = if ($process.HasExited) { $process.ExitCode } else { -1 }
        return [PSCustomObject]@{ ExitCode = $exitCode; Reply = $reply }
    } finally {
        if (-not $process.HasExited) { try { $process.Kill() } catch { } }
        $process.Dispose()
    }
}

function Test-VadHelper {
    param([string]$Root, [string]$Label, [bool]$ExpectVulkanModule = $true)
    $vadDir = Join-Path $Root 'native\vad'
    $exe = Join-Path $vadDir 'hex-vrc-vad-helper.exe'
    Add-Result "$Label`: vad.cpp helper ships in native/vad" (Test-Path -LiteralPath $exe -PathType Leaf)
    $missingLicenses = @($script:VadHelperLicenses | Where-Object {
        -not (Test-Path -LiteralPath (Join-Path $Root ($_ -replace '/', '\')) -PathType Leaf)
    })
    Add-Result "$Label`: vad.cpp helper licenses ship" ($missingLicenses.Count -eq 0) `
        ("missing: [{0}]" -f ($missingLicenses -join ', '))
    $expectedDlls = @($script:VadHelperGgmlDlls)
    if (-not $ExpectVulkanModule) { $expectedDlls = @($expectedDlls | Where-Object { $_ -ne 'ggml-vulkan.dll' }) }
    $missingDlls = @($expectedDlls | Where-Object { -not (Test-Path -LiteralPath (Join-Path $vadDir $_) -PathType Leaf) })
    Add-Result "$Label`: expected native/vad ggml modules ship" ($missingDlls.Count -eq 0) `
        ("missing: [{0}]" -f ($missingDlls -join ', '))
    $allowedNames = @($expectedDlls)
    $unexpected = @(
        Get-ChildItem -LiteralPath $vadDir -File -Force |
            Where-Object { ($_.Extension -eq '.dll' -and $allowedNames -notcontains $_.Name) -or $_.Extension -in @('.gguf', '.onnx') }
    )
    Add-Result "$Label`: native/vad has no unexpected DLLs (no system vulkan-1.dll) or models" ($unexpected.Count -eq 0) `
        (($unexpected | ForEach-Object { $_.Name }) -join ', ')
    $version = Invoke-Native -FilePath $exe -Arguments @('--version') -TimeoutMs $script:StatusTimeoutMs
    Add-Result "$Label`: vad.cpp helper --version exits 0 with protocol=1" `
        ($version.ExitCode -eq 0 -and $version.StdOut -match 'hex-vrc-vad-helper protocol=1') `
        "exit $($version.ExitCode); stdout=$($version.StdOut.Trim())"

    $listed = Invoke-VadHelperControl -Exe $exe -Message @{ type = 'list_devices' }
    $hasCpu = $null -ne $listed.Reply -and $listed.Reply.type -eq 'devices' -and
        @($listed.Reply.devices | Where-Object { $_.device_type -eq 'cpu' }).Count -gt 0
    Add-Result "$Label`: vad.cpp list_devices reports CPU" ($listed.ExitCode -eq 0 -and $hasCpu) `
        "exit $($listed.ExitCode)"
    $vulkan = Invoke-VadHelperControl -Exe $exe -Message @{
        type = 'start'; protocol = 1; model = 'absent.gguf'; device = 'vulkan'
    }
    $vulkanClean = if ($ExpectVulkanModule) {
        ($vulkan.ExitCode -eq 1 -and $vulkan.Reply.type -eq 'error' -and
            $vulkan.Reply.code -in @('vulkan_unavailable', 'model_load_failed'))
    } else {
        ($vulkan.ExitCode -eq 1 -and $vulkan.Reply.type -eq 'error' -and $vulkan.Reply.code -eq 'vulkan_unavailable')
    }
    Add-Result "$Label`: vad.cpp Vulkan start is explicit (never silent CPU fallback)" $vulkanClean `
        "exit $($vulkan.ExitCode); code=$(if ($vulkan.Reply) { $vulkan.Reply.code } else { 'none' })"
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
$hasOverlay = Test-Path -LiteralPath (Join-Path $PackageDir 'overlay/PuriPulyHeartOverlay.exe') -PathType Leaf
Write-Step "Package: $PackageDir"
Write-Step "Smoke root: $SmokeRoot"
Write-Step "Probe component: $(if ($hasProbe) { 'present' } else { 'absent' })"
Write-Step "Overlay component: $(if ($hasOverlay) { 'present' } else { 'absent' })"
Write-Step "Full transcription: $(if ($FullTranscription) { 'enabled' } else { 'disabled (lightweight mode, no downloads)' })"

Write-Step 'Running smoke-script self-tests (regressions)'
Test-IntegrityRegressions -WorkDir (Join-Path $SmokeRoot 'self-tests')

Write-Step 'Verifying exact package contents against the manifest'
$integrityOk = Test-PackageIntegrity -Root $PackageDir
Add-Result 'MSVC CRT redistribution notice ships with the package' `
    (Test-Path -LiteralPath (Join-Path $PackageDir 'LICENSE-MSVC-CRT-Redist.txt') -PathType Leaf)

$baseline = Join-Path $SmokeRoot 'baseline'
Write-Step 'Copying the package to a fresh clean directory'
Copy-Package -Source $PackageDir -Destination $baseline

$dumpbin = Find-Dumpbin -Override $DumpbinPath
if ($dumpbin) {
    Write-Step "Checking import posture with $dumpbin"
    Test-ImportPosture -Root $baseline -Dumpbin $dumpbin
    Write-Step 'Running the directory-aware CRT layout regression'
    Test-CrtLayoutRegression -WorkDir (Join-Path $SmokeRoot 'self-tests') `
        -PackageRoot $PackageDir -Dumpbin $dumpbin
} else {
    Write-Host '  [SKIP] dumpbin not found; import posture and CRT layout regression checks skipped'
}

$tinyWav = Join-Path $SmokeRoot 'tiny.wav'
New-TinyWav -Path $tinyWav
$absentModel = Join-Path $SmokeRoot 'deliberately-absent-model.gguf'

Write-Step 'Baseline: status and CPU backend reachability'
Test-Status -Root $baseline -Label 'baseline' | Out-Null
Test-DataDirIsolation -Root $baseline -Label 'baseline' `
    -ForeignRoot (Join-Path $SmokeRoot 'foreign-data-root')
Test-CpuBackendReachable -Root $baseline -Label 'baseline' -TinyWav $tinyWav -AbsentModel $absentModel
Test-VadHelper -Root $baseline -Label 'baseline'
if ($hasProbe) {
    Test-ProbeSystem -Root $baseline -Label 'baseline' -ExpectCpuDevice $true
}
if ($hasOverlay) {
    Write-Step 'Overlay child: pinned identities, version, and startup contract'
    Test-OverlayChild -Root $baseline -Label 'overlay'
}

Write-Step 'Degradation: optional vad.cpp helper removed (on a copy)'
$noVadHelper = Join-Path $SmokeRoot 'no-vad-helper'
Copy-Package -Source $PackageDir -Destination $noVadHelper
Remove-Item -LiteralPath (Join-Path $noVadHelper 'native\vad') -Recurse -Force
Test-Status -Root $noVadHelper -Label 'no-vad-helper' | Out-Null
Test-CpuBackendReachable -Root $noVadHelper -Label 'no-vad-helper' -TinyWav $tinyWav -AbsentModel $absentModel

Write-Step 'Degradation: ggml-vulkan.dll removed (on a copy)'
$noVulkan = Join-Path $SmokeRoot 'no-vulkan-module'
Copy-Package -Source $PackageDir -Destination $noVulkan
Remove-Item -LiteralPath (Join-Path $noVulkan 'ggml-vulkan.dll') -Force
Remove-Item -LiteralPath (Join-Path $noVulkan 'native\vad\ggml-vulkan.dll') -Force
Test-Status -Root $noVulkan -Label 'no-vulkan-module' | Out-Null
Test-CpuBackendReachable -Root $noVulkan -Label 'no-vulkan-module' -TinyWav $tinyWav -AbsentModel $absentModel
Test-VadHelper -Root $noVulkan -Label 'no-vulkan-module' -ExpectVulkanModule $false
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
# -Force: a hidden tier module must be removed too, or the copy would not be
# the intended no-backends degradation.
foreach ($tier in (Get-ChildItem -LiteralPath $noBackends -Filter 'ggml-cpu-*.dll' -File -Force)) {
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
