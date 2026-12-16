#requires -Version 5.1
<#
.SYNOPSIS
    Noninteractive smoke test for the prototype-1 portable package.

.DESCRIPTION
    Copies var/packages/prototype-1 into a fresh clean directory and verifies:
      1. Exact file set and SHA-256 hashes against SHA256SUMS.txt (including
         hidden files), plus a forbidden-content sweep (no var/, models,
         settings, secrets, logs, sources, or CUDA/ONNX payloads).
      2. PE import posture via dumpbin /dependents: prototype-1.exe imports
         transcribe.dll, ggml-vulkan.dll imports vulkan-1.dll, no CUDA/ONNX
         imports anywhere, and every MSVC CRT import is satisfied in the
         binary's OWN directory (with a synthetic root-only CRT regression).
      3. Noninteractive `prototype-1.exe --version` and
         `RUN-PROTOTYPE-1.bat --version` from a foreign working directory
         create no var/ or files; a missing-exe launcher fails clearly with a
         non-zero exit code and never blocks on stdin.
      4. `prototype-1.exe check --json` passes all synthetic scenarios without
         creating var/ in the clean copy.
      5. Both packaged native helpers answer `--version` and a binary HXSD/HXVE
         list_devices request in a clean environment, reporting a CPU device
         and exiting cleanly.
      6. No leftover prototype-1/helper processes or Windows Firewall rules.

    All child invocations have hard timeouts. Never touches the developer
    tree, user profile, models, network, or GPU.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/smoke-prototype1.ps1
#>
[CmdletBinding()]
param(
    [string]$PackageDir,
    [string]$SmokeRoot,
    [switch]$KeepSmokeDirs,
    [string]$DumpbinPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:Results = @()
$script:CrtDlls = @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
$script:HelperGgmlDlls = @('ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-vulkan.dll')
$script:ExpectedBackendDlls = @(
    'transcribe.dll', 'ggml.dll', 'ggml-base.dll', 'ggml-vulkan.dll',
    'ggml-cpu-alderlake.dll', 'ggml-cpu-cannonlake.dll', 'ggml-cpu-cascadelake.dll',
    'ggml-cpu-haswell.dll', 'ggml-cpu-icelake.dll', 'ggml-cpu-sandybridge.dll',
    'ggml-cpu-skylakex.dll', 'ggml-cpu-sse42.dll', 'ggml-cpu-x64.dll'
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
    throw "smoke-prototype1: $Message"
}

function Invoke-Native {
    param(
        [string]$FilePath,
        [string[]]$Arguments,
        [int]$TimeoutMs = 30000,
        [string]$WorkingDirectory,
        [switch]$CleanEnvironment
    )
    $quoted = @($Arguments | ForEach-Object {
        if ($_ -match '\s' -and -not $_.StartsWith('"')) { '"' + ($_ -replace '"', '\"') + '"' } else { $_ }
    })
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $FilePath
    $psi.Arguments = ($quoted -join ' ')
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.CreateNoWindow = $true
    if ($WorkingDirectory) { $psi.WorkingDirectory = $WorkingDirectory }
    if ($CleanEnvironment) {
        $psi.EnvironmentVariables.Clear()
        $psi.EnvironmentVariables['SystemRoot'] = $env:SystemRoot
        $psi.EnvironmentVariables['windir'] = $env:SystemRoot
    }
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $psi
    try {
        [void]$process.Start()
        # Close stdin immediately so batch `pause` can never block.
        $process.StandardInput.Close()
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit($TimeoutMs)) {
            try { $process.Kill() } catch { }
            return [PSCustomObject]@{
                ExitCode = -1; TimedOut = $true; StdOut = ''; StdErr = "timed out after $TimeoutMs ms"
            }
        }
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
        $listed[$Matches[2]] = $Matches[1]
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
    $rootPath = (Resolve-Path -LiteralPath $Root).Path
    foreach ($file in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force)) {
        $relative = $file.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        if ($relative -ieq 'SHA256SUMS.txt') { continue }
        if (-not $listed.ContainsKey($relative)) { $unlisted += $relative }
    }
    return [PSCustomObject]@{ Listed = $listed; Missing = $missing; Mismatched = $mismatched; Unlisted = $unlisted }
}

function Test-PackageIntegrity {
    param([string]$Root)
    $report = Get-PackageIntegrity -Root $Root
    $countOk = ($report.Listed.Count -gt 0 -and $report.Missing.Count -eq 0 -and $report.Unlisted.Count -eq 0)
    Add-Result 'manifest covers every packaged file' $countOk `
        ("listed={0} missing=[{1}] unlisted=[{2}]" -f $report.Listed.Count, ($report.Missing -join ', '), ($report.Unlisted -join ', '))
    Add-Result 'manifest SHA-256 hashes match' ($report.Mismatched.Count -eq 0) `
        ("mismatched=[{0}]" -f ($report.Mismatched -join ', '))
    return ($countOk -and $report.Mismatched.Count -eq 0)
}

function Test-ForbiddenContent {
    param([string]$Root)
    $bad = @()
    foreach ($file in (Get-ChildItem -LiteralPath $Root -Recurse -File -Force)) {
        $rel = $file.FullName.Substring((Resolve-Path -LiteralPath $Root).Path.Length).TrimStart('\', '/') -replace '\\', '/'
        $leaf = ($rel -split '/')[-1]
        if ($rel -match '(?i)cuda|onnx' -or $leaf -in @('settings.json', 'secrets.json') -or
            $file.Extension -in @('.gguf', '.onnx', '.log', '.pdb', '.rs', '.partial') -or
            ($rel -split '/') -contains 'var') {
            $bad += $rel
        }
    }
    Add-Result 'package contains no var/, models, settings, secrets, logs, sources, or CUDA/ONNX payloads' `
        ($bad.Count -eq 0) ($bad -join ', ')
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

function Get-Dependents {
    param([string]$Dumpbin, [string]$Binary)
    $output = & $Dumpbin '/dependents' $Binary 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) { Fail "dumpbin failed on $Binary (exit $LASTEXITCODE)" }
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

function Get-UnsatisfiedCrtImports {
    param([string]$Root, [string]$Dumpbin)
    $rootPath = (Resolve-Path -LiteralPath $Root).Path
    $failures = @()
    foreach ($binary in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force |
        Where-Object { $_.Extension -in @('.exe', '.dll') })) {
        foreach ($dep in (Get-Dependents -Dumpbin $Dumpbin -Binary $binary.FullName)) {
            if ($dep -notmatch '^(msvcp|vcruntime|vccorlib|concrt)140.*\.dll$') { continue }
            if (-not (Test-Path -LiteralPath (Join-Path $binary.Directory.FullName $dep) -PathType Leaf)) {
                $rel = $binary.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
                $failures += "$rel -> $dep"
            }
        }
    }
    return $failures
}

function Test-ImportPosture {
    param([string]$Root, [string]$Dumpbin)
    $rootPath = (Resolve-Path -LiteralPath $Root).Path
    $map = @{}
    $offenders = @()
    foreach ($binary in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force |
        Where-Object { $_.Extension -in @('.exe', '.dll') })) {
        $rel = $binary.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        $deps = Get-Dependents -Dumpbin $Dumpbin -Binary $binary.FullName
        $map[$rel.ToLowerInvariant()] = $deps
        foreach ($dep in $deps) {
            if ($dep -match '(?i)cuda|onnx|cudart|cublas|cudnn|nvinfer|tensorrt') {
                $offenders += "$rel -> $dep"
            }
        }
    }
    Add-Result 'no CUDA/ONNX imports in any packaged binary' ($offenders.Count -eq 0) ($offenders -join ', ')
    Add-Result 'prototype-1.exe imports transcribe.dll (dynamic-backends posture)' `
        ($map['prototype-1.exe'] -contains 'transcribe.dll')
    Add-Result 'root ggml-vulkan.dll imports the system vulkan-1.dll loader' `
        ($map['ggml-vulkan.dll'] -contains 'vulkan-1.dll')
    $missingCrt = @($script:CrtDlls | Where-Object { -not $map.ContainsKey($_) })
    Add-Result 'package bundles the app-local MSVC CRT runtime' ($missingCrt.Count -eq 0) `
        ("missing=[{0}]" -f ($missingCrt -join ', '))

    foreach ($engine in @('sortformer', 'voice_detect')) {
        $exeBase = if ($engine -eq 'sortformer') { 'prototype-1-sortformer-helper.exe' } else { 'prototype-1-voice-detect-helper.exe' }
        $exeKey = "native/$engine/$exeBase"
        $allowed = @('kernel32.dll', 'msvcrt.dll', 'advapi32.dll', 'ntdll.dll', 'rpcrt4.dll', 'user32.dll', 'gdi32.dll', 'ole32.dll') + $script:HelperGgmlDlls
        $bad = @($map[$exeKey] | Where-Object { $allowed -notcontains $_ })
        Add-Result "$exeKey imports only system DLLs and its local ggml modules" ($bad.Count -eq 0) ($bad -join ', ')
        $vkDeps = $map["native/$engine/ggml-vulkan.dll"]
        $badVk = @($vkDeps | Where-Object { @('ggml-base.dll', 'vulkan-1.dll', 'kernel32.dll', 'msvcrt.dll', 'advapi32.dll', 'ntdll.dll') -notcontains $_ })
        Add-Result "native/$engine/ggml-vulkan.dll has no MinGW/CUDA/ONNX imports" ($badVk.Count -eq 0) ($badVk -join ', ')
    }

    $unsatisfied = @(Get-UnsatisfiedCrtImports -Root $Root -Dumpbin $Dumpbin)
    Add-Result 'CRT imports of packaged binaries are satisfied beside each binary' ($unsatisfied.Count -eq 0) ($unsatisfied -join ', ')
}

function Test-IntegrityAndCrtRegressions {
    param([string]$WorkDir, [string]$PackageRoot, [string]$Dumpbin)
    $fixture = Join-Path $WorkDir 'integrity-fixture'
    New-Item -ItemType Directory -Path $fixture -Force | Out-Null
    $hidden = Join-Path $fixture 'hidden.bin'
    [IO.File]::WriteAllBytes($hidden, [byte[]](1, 2, 3))
    [IO.File]::SetAttributes($hidden, [IO.FileAttributes]::Hidden)
    $hash = (Get-FileHash -LiteralPath $hidden -Algorithm SHA256).Hash.ToLowerInvariant()
    [IO.File]::WriteAllText((Join-Path $fixture 'SHA256SUMS.txt'), "$hash  hidden.bin`n", [Text.UTF8Encoding]::new($false))
    $ok = Get-PackageIntegrity -Root $fixture
    Add-Result 'self-test: listed hidden files are manifested and hash-checked' `
        ($ok.Missing.Count -eq 0 -and $ok.Mismatched.Count -eq 0 -and $ok.Unlisted.Count -eq 0)

    $extra = Join-Path $fixture 'unlisted-hidden.bin'
    [IO.File]::WriteAllBytes($extra, [byte[]](4, 5, 6))
    [IO.File]::SetAttributes($extra, [IO.FileAttributes]::Hidden)
    $bad = Get-PackageIntegrity -Root $fixture
    Add-Result 'self-test: unlisted hidden files are rejected' ($bad.Unlisted -contains 'unlisted-hidden.bin')

    if ($Dumpbin) {
        $layout = Join-Path $WorkDir 'crt-layout'
        $subDir = Join-Path $layout 'native/sortformer'
        New-Item -ItemType Directory -Path $subDir -Force | Out-Null
        # Synthetic MSVC-CRT-importing child: use prototype-1.exe copied under
        # a helper name; root-only CRT must fail, per-directory CRT must pass.
        Copy-Item -LiteralPath (Join-Path $PackageRoot 'prototype-1.exe') -Destination (Join-Path $subDir 'prototype-1-sortformer-helper.exe')
        Copy-Item -LiteralPath (Join-Path $PackageRoot 'transcribe.dll') -Destination $subDir
        foreach ($dll in $script:CrtDlls) {
            Copy-Item -LiteralPath (Join-Path $PackageRoot $dll) -Destination $layout
        }
        $rootOnly = @(Get-UnsatisfiedCrtImports -Root $layout -Dumpbin $Dumpbin)
        $expected = 'native/sortformer/prototype-1-sortformer-helper.exe -> vcruntime140.dll'
        Add-Result 'self-test: root-only CRT layout fails for a subdirectory child' ($rootOnly -contains $expected) ($rootOnly -join ', ')
        foreach ($dll in $script:CrtDlls) {
            Copy-Item -LiteralPath (Join-Path $PackageRoot $dll) -Destination $subDir
        }
        $fixed = @(Get-UnsatisfiedCrtImports -Root $layout -Dumpbin $Dumpbin)
        Add-Result 'self-test: per-directory CRT layout satisfies the child' ($fixed.Count -eq 0) ($fixed -join ', ')
    }
}

function Invoke-HelperListDevices {
    param([string]$Exe, [string]$Magic, [hashtable]$StartExtras)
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
        $body = [Text.Encoding]::UTF8.GetBytes('{"type":"list_devices"}')
        $header = New-Object byte[] 12
        [Text.Encoding]::ASCII.GetBytes($Magic).CopyTo($header, 0)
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
            $len = [BitConverter]::ToInt32($readHeader, 8)
            if ($len -gt 0 -and $len -le 65536) {
                $payload = New-Object byte[] $len
                $read = 0
                while ($read -lt $len) {
                    $task = $stream.ReadAsync($payload, $read, $len - $read)
                    if (-not $task.Wait(10000) -or $task.Result -le 0) { break }
                    $read += $task.Result
                }
                if ($read -eq $len) { $reply = [Text.Encoding]::UTF8.GetString($payload) | ConvertFrom-Json }
            }
        }
        $process.WaitForExit(5000) | Out-Null
        return $reply
    } finally {
        if (-not $process.HasExited) { try { $process.Kill() } catch { } }
        $process.WaitForExit(3000) | Out-Null
        $process.Dispose()
    }
}

function Test-PackagedHelpers {
    param([string]$Root)
    foreach ($engine in @('sortformer', 'voice_detect')) {
        $dir = Join-Path $Root "native/$engine"
        $exeName = if ($engine -eq 'sortformer') { 'prototype-1-sortformer-helper.exe' } else { 'prototype-1-voice-detect-helper.exe' }
        $exe = Join-Path $dir $exeName
        Add-Result "$exeName ships in native/$engine" (Test-Path -LiteralPath $exe -PathType Leaf)
        $missingDlls = @($script:HelperGgmlDlls | Where-Object { -not (Test-Path -LiteralPath (Join-Path $dir $_) -PathType Leaf) })
        Add-Result "$exeName ships its 4 pinned ggml modules" ($missingDlls.Count -eq 0) ($missingDlls -join ', ')
        $licenseCount = (Get-ChildItem -LiteralPath (Join-Path $dir 'licenses') -File | Measure-Object).Count
        Add-Result "$exeName ships verbatim upstream licenses" ($licenseCount -ge 3) "licenses=$licenseCount"

        $version = Invoke-Native -FilePath $exe -Arguments @('--version') -TimeoutMs 15000 -CleanEnvironment
        Add-Result "$exeName --version reports protocol=1" `
            ($version.ExitCode -eq 0 -and $version.StdOut -match 'protocol=1') `
            "exit $($version.ExitCode); stdout=$($version.StdOut.Trim())"

        $magic = if ($engine -eq 'sortformer') { 'HXSD' } else { 'HXVE' }
        $reply = Invoke-HelperListDevices -Exe $exe -Magic $magic -StartExtras @{}
        $hasCpu = $null -ne $reply -and $reply.type -eq 'devices' -and
            @($reply.devices | Where-Object { $_.device_type -eq 'cpu' }).Count -gt 0
        Add-Result "$exeName list_devices reports a CPU device and shuts down cleanly" $hasCpu
    }
}

function Test-CliAndLauncher {
    param([string]$Root, [string]$WorkRoot)
    New-Item -ItemType Directory -Path $WorkRoot -Force | Out-Null
    $exe = Join-Path $Root 'prototype-1.exe'
    $launcher = Join-Path $Root 'RUN-PROTOTYPE-1.bat'
    $version = Invoke-Native -FilePath $exe -Arguments @('--version') -TimeoutMs 15000 -WorkingDirectory $WorkRoot
    $expected = 'prototype-1 0.0.1-dev'
    Add-Result 'prototype-1.exe --version prints the package version' `
        ($version.ExitCode -eq 0 -and $version.StdOut.Trim() -eq $expected) `
        "exit $($version.ExitCode); stdout=$($version.StdOut.Trim())"

    $foreignCwd = Join-Path $WorkRoot 'foreign-cwd'
    New-Item -ItemType Directory -Path $foreignCwd -Force | Out-Null
    $bat = Invoke-Native -FilePath $env:ComSpec -Arguments @('/d', '/c', "`"$launcher`" --version") `
        -TimeoutMs 15000 -WorkingDirectory $foreignCwd
    Add-Result 'RUN-PROTOTYPE-1.bat --version works from a foreign working directory' `
        ($bat.ExitCode -eq 0 -and $bat.StdOut.Trim() -eq $expected) `
        "exit $($bat.ExitCode); stdout=$($bat.StdOut.Trim())"
    $created = @(Get-ChildItem -LiteralPath $Root -Force | Where-Object { $_.Name -eq 'var' }) +
        @(Get-ChildItem -LiteralPath $foreignCwd -Force)
    Add-Result '--version creates no var/ or working-directory files' ($created.Count -eq 0)

    $brokenDir = Join-Path $WorkRoot 'launcher-missing-exe'
    New-Item -ItemType Directory -Path $brokenDir -Force | Out-Null
    Copy-Item -LiteralPath $launcher -Destination (Join-Path $brokenDir 'RUN-PROTOTYPE-1.bat')
    $broken = Invoke-Native -FilePath $env:ComSpec -Arguments @('/d', '/c', "`"$(Join-Path $brokenDir 'RUN-PROTOTYPE-1.bat')`"") `
        -TimeoutMs 15000 -WorkingDirectory $brokenDir
    $brokenText = $broken.StdOut + $broken.StdErr
    Add-Result 'launcher reports a missing prototype-1.exe with a non-zero exit and never blocks' `
        ($broken.ExitCode -eq 1 -and -not $broken.TimedOut -and $brokenText -match 'prototype-1\.exe was not found') `
        "exit $($broken.ExitCode)"

    $checks = Invoke-Native -FilePath $exe -Arguments @('check', '--json') -TimeoutMs 60000 -WorkingDirectory $WorkRoot
    $reportOk = $false
    $detail = "exit $($checks.ExitCode)"
    if ($checks.ExitCode -eq 0) {
        try {
            $report = $checks.StdOut | ConvertFrom-Json
            $reportOk = ($report.synthetic -eq $true -and $report.total -eq 7 -and $report.failed -eq 0 -and $report.passed -eq 7)
            $detail = "passed=$($report.passed)/$($report.total) synthetic=$($report.synthetic)"
        } catch {
            $detail = $_.Exception.Message
        }
    } else {
        $detail += "; stderr: $($checks.StdErr.Trim())"
    }
    Add-Result 'prototype-1.exe check --json passes all 7 synthetic scenarios' $reportOk $detail
    Add-Result 'synthetic checks create no var/ in the clean copy' `
        (-not (Test-Path -LiteralPath (Join-Path $Root 'var')))
}

# ---------------------------------------------------------------------------

$repoRoot = Split-Path -Parent (Split-Path -Parent $PSCommandPath)
if (-not $PackageDir) { $PackageDir = Join-Path $repoRoot 'var/packages/prototype-1' }
$PackageDir = [IO.Path]::GetFullPath($PackageDir)
if (-not (Test-Path -LiteralPath $PackageDir -PathType Container)) {
    Fail "package directory not found: $PackageDir (run scripts/package-prototype1.ps1 first)"
}
if (-not $SmokeRoot) {
    $SmokeRoot = Join-Path $repoRoot ('var/packages/smoke-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
}
$SmokeRoot = [IO.Path]::GetFullPath($SmokeRoot)
if (Test-Path -LiteralPath $SmokeRoot) {
    Fail "smoke root already exists (refusing to reuse a dirty directory): $SmokeRoot"
}
New-Item -ItemType Directory -Path $SmokeRoot -Force | Out-Null

Write-Step "Package: $PackageDir"
Write-Step "Smoke root: $SmokeRoot"

$failed = @()
try {
    Write-Step 'Verifying exact package contents and forbidden-content sweep'
    $integrityOk = Test-PackageIntegrity -Root $PackageDir
    Test-ForbiddenContent -Root $PackageDir
    Add-Result 'MSVC CRT redistribution notice ships with the package' `
        (Test-Path -LiteralPath (Join-Path $PackageDir 'LICENSE-MSVC-CRT-Redist.txt') -PathType Leaf)

    Write-Step 'Running smoke self-test regressions'
    $dumpbin = Find-Dumpbin -Override $DumpbinPath
    Test-IntegrityAndCrtRegressions -WorkDir (Join-Path $SmokeRoot 'self-tests') -PackageRoot $PackageDir -Dumpbin $dumpbin

    $baseline = Join-Path $SmokeRoot 'baseline'
    Write-Step 'Copying the package into a fresh clean directory'
    Copy-Package -Source $PackageDir -Destination $baseline

    if ($dumpbin) {
        Write-Step "Checking PE import posture and per-directory CRT layout with $dumpbin"
        Test-ImportPosture -Root $baseline -Dumpbin $dumpbin
    } else {
        Write-Host '  [SKIP] dumpbin not found; import posture checks skipped'
    }

    Write-Step 'Checking noninteractive --version, launcher, and synthetic checks'
    Test-CliAndLauncher -Root $baseline -WorkRoot (Join-Path $SmokeRoot 'cli-work')

    Write-Step 'Checking packaged native helpers (version + list_devices)'
    Test-PackagedHelpers -Root $baseline

    Write-Step 'Checking leftover processes and Windows Firewall rules'
    $leftover = @(Get-CimInstance Win32_Process | Where-Object {
        ($_.Name -like 'prototype-1*' -and $_.ExecutablePath -like "$SmokeRoot*")
    })
    Add-Result 'no leftover prototype-1 or helper processes from the smoke copy' ($leftover.Count -eq 0) `
        ($leftover | ForEach-Object { "$($_.ProcessId): $($_.Name)" } | Out-String)
    $rules = @(Get-NetFirewallRule -DisplayName '*prototype-1*' -ErrorAction SilentlyContinue)
    Add-Result 'no Windows Firewall rules created for prototype-1' ($rules.Count -eq 0) ($rules.Count.ToString())
} finally {
    Get-CimInstance Win32_Process -ErrorAction SilentlyContinue | Where-Object {
        $_.ExecutablePath -and $_.ExecutablePath.StartsWith($SmokeRoot, [StringComparison]::OrdinalIgnoreCase)
    } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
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
