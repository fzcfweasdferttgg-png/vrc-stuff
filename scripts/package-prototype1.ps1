#requires -Version 5.1
<#
.SYNOPSIS
    Assembles a clean local prototype-1 portable package under var/packages/prototype-1.

.DESCRIPTION
    Copies the verified release artifacts into one fail-closed portable tree:
      * prototype-1.exe (GUI + noninteractive CLI) and RUN-PROTOTYPE-1.bat;
      * the exact 13-DLL transcribe.cpp CPU/Vulkan backend set staged by
        build.rs under target/<profile>/portable-runtime (flat beside the exe);
      * the app-local MSVC CRT runtime + Microsoft's Redist.txt notice;
      * the Sortformer and voice-detect.cpp helpers, each isolated in its own
        native/<engine>/ directory with its own pinned ggml CPU/Vulkan modules
        and verbatim upstream license notices (the two helpers pin different
        ggml revisions and both link the system MinGW CRT statically);
      * assets/fonts (pinned Noto Sans CJK KR OTF + OFL/NOTICE) and
        assets/prompts (including LICENSE-PuriPuly-Heart);
      * docs/ (architecture, pipeline, setup, testing);
      * build-info.json and a relative-path SHA256SUMS.txt manifest.

    No models, var/, settings, secrets, logs, Rust sources, CUDA/ONNX payloads,
    or fake placeholders are ever staged. Inference never downloads implicitly.

.PARAMETER Configuration
    Cargo profile to package from. Default: release.

.PARAMETER OutputDir
    Package destination. Default: var/packages/prototype-1.

.PARAMETER BuildId
    Optional explicit build_id (default: UTC timestamp + short git revision).

.PARAMETER Force
    Replace an existing package directory previously created by this script
    (marked with .prototype-1-portable-package).

.PARAMETER TranscribeCppSource
    Pinned transcribe.cpp checkout for ggml/third-party notices (auto-detected
    from the Cargo git cache using Cargo.toml's rev).

.PARAMETER SortformerHelperDir
    Default: native/sortformer_helper/build.

.PARAMETER VoiceDetectHelperDir
    Default: native/voice_detect_helper/build.

.PARAMETER CrtDir
    x64 Microsoft.VC143.CRT redist folder. Default: newest VS 2022 redist.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File scripts/package-prototype1.ps1 -Force
#>
[CmdletBinding()]
param(
    [string]$Configuration = 'release',
    [string]$OutputDir,
    [string]$BuildId,
    [switch]$Force,
    [string]$TranscribeCppSource,
    [string]$SortformerHelperDir,
    [string]$VoiceDetectHelperDir,
    [string]$CrtDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$script:RequiredBackendDlls = @('transcribe.dll', 'ggml.dll', 'ggml-base.dll', 'ggml-vulkan.dll')
$script:ExpectedBackendDllCount = 13
$script:HelperGgmlDlls = @('ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-vulkan.dll')
$script:PackageMarker = '.prototype-1-portable-package'
$script:CrtDlls = @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
$script:CrtRedistNoticeName = 'LICENSE-MSVC-CRT-Redist.txt'
$script:NotoFontBytes = 16433112
$script:NotoFontSha256 = '6bcb2a0703aa137e874fc2dffa85f6c21ba9a67fa329e81b8c801663af7e992a'
$script:Utf8NoBom = [Text.UTF8Encoding]::new($false)

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

function Fail {
    param([string]$Message)
    throw "package-prototype1: $Message"
}

function Resolve-RepoRoot {
    $scriptDir = Split-Path -Parent $PSCommandPath
    $root = Split-Path -Parent $scriptDir
    if (-not (Test-Path -LiteralPath (Join-Path $root 'Cargo.toml'))) {
        Fail "could not locate the repository root above $scriptDir"
    }
    return (Resolve-Path -LiteralPath $root).Path
}

function Assert-File {
    param([string]$Path, [string]$What)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        Fail "$What is missing: $Path"
    }
}

function Get-PinnedTranscribeCppRev {
    param([string]$RepoRoot)
    $manifest = Get-Content -LiteralPath (Join-Path $RepoRoot 'Cargo.toml') -Raw -Encoding UTF8
    $match = [regex]::Match($manifest, 'transcribe-cpp\s*=\s*\{[^}]*?rev\s*=\s*"([0-9a-f]{40})"')
    if (-not $match.Success) {
        Fail 'could not find the pinned transcribe-cpp rev in Cargo.toml'
    }
    return $match.Groups[1].Value
}

function Resolve-TranscribeCppSource {
    param([string]$RepoRoot, [string]$Override)
    if ($Override) {
        $resolved = (Resolve-Path -LiteralPath $Override).Path
        Assert-File (Join-Path $resolved 'ggml/LICENSE') 'ggml license in -TranscribeCppSource'
        return $resolved
    }
    $rev = Get-PinnedTranscribeCppRev -RepoRoot $RepoRoot
    $cargoHome = $env:CARGO_HOME
    if (-not $cargoHome) { $cargoHome = Join-Path $env:USERPROFILE '.cargo' }
    $checkoutsRoot = Join-Path $cargoHome 'git/checkouts'
    if (Test-Path -LiteralPath $checkoutsRoot) {
        foreach ($checkout in (Get-ChildItem -LiteralPath $checkoutsRoot -Directory -Filter 'transcribe.cpp-*')) {
            foreach ($child in (Get-ChildItem -LiteralPath $checkout.FullName -Directory)) {
                if ($rev.StartsWith($child.Name, [StringComparison]::OrdinalIgnoreCase) -and
                    (Test-Path -LiteralPath (Join-Path $child.FullName 'ggml/LICENSE'))) {
                    return $child.FullName
                }
            }
        }
    }
    Fail "the pinned transcribe.cpp checkout (rev $rev) was not found under $checkoutsRoot"
}

function Get-ValidatedBackendDlls {
    param([string]$RuntimeDir)
    if (-not (Test-Path -LiteralPath $RuntimeDir -PathType Container)) {
        Fail "the staged backend runtime is missing: $RuntimeDir (build with default dynamic-backends)"
    }
    $dlls = @()
    foreach ($item in (Get-ChildItem -LiteralPath $RuntimeDir -Force)) {
        if ($item.PSIsContainer) {
            Fail "unexpected directory in the staged backend runtime: $($item.Name)"
        }
        $name = $item.Name.ToLowerInvariant()
        $isRequired = $script:RequiredBackendDlls -contains $name
        $isCpuTier = $name.StartsWith('ggml-cpu-') -and $name.EndsWith('.dll')
        if (-not ($isRequired -or $isCpuTier)) {
            Fail "unexpected file in the staged backend runtime: $($item.Name); refusing a possible CUDA/ONNX payload"
        }
        $dlls += $item
    }
    foreach ($required in $script:RequiredBackendDlls) {
        if (-not ($dlls | Where-Object { $_.Name -ieq $required })) {
            Fail "the staged backend runtime is missing the required DLL $required"
        }
    }
    if (-not ($dlls | Where-Object { $_.Name -like 'ggml-cpu-*.dll' })) {
        Fail 'the staged backend runtime has no ggml-cpu-*.dll tier module'
    }
    if ($dlls.Count -ne $script:ExpectedBackendDllCount) {
        Fail ("the staged backend runtime has $($dlls.Count) DLLs, expected $script:ExpectedBackendDllCount; " +
            'revalidate the native backend contract')
    }
    return $dlls
}

function Get-ValidatedHelperSet {
    param([string]$BuildDir, [string]$ExeName, [string]$Engine)
    $exe = Join-Path $BuildDir $ExeName
    Assert-File $exe "$Engine helper executable (build native/$Engine first)"
    $binDir = Join-Path $BuildDir 'bin'
    $dlls = @()
    foreach ($dll in $script:HelperGgmlDlls) {
        $candidate = Join-Path $BuildDir $dll
        if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
            $candidate = Join-Path $binDir $dll
        }
        Assert-File $candidate "$Engine helper ggml module $dll"
        $dlls += $candidate
    }
    foreach ($file in (Get-ChildItem -LiteralPath $BuildDir -File -Force)) {
        if ($file.Extension -in @('.gguf', '.onnx') -or $file.Name -match '(?i)cuda|onnx') {
            Fail "forbidden payload beside the $Engine helper: $($file.Name)"
        }
    }
    return [PSCustomObject]@{ Exe = $exe; Dlls = $dlls }
}

function Resolve-CrtDir {
    param([string]$Override)
    if ($Override) {
        $resolved = (Resolve-Path -LiteralPath $Override).Path
    } else {
        $vsRoot = 'C:\Program Files\Microsoft Visual Studio\2022'
        $candidates = @()
        if (Test-Path -LiteralPath $vsRoot) {
            foreach ($edition in (Get-ChildItem -LiteralPath $vsRoot -Directory)) {
                $redist = Join-Path $edition.FullName 'VC\Redist\MSVC'
                if (-not (Test-Path -LiteralPath $redist)) { continue }
                foreach ($versionDir in (Get-ChildItem -LiteralPath $redist -Directory)) {
                    $crt = Join-Path $versionDir.FullName 'x64\Microsoft.VC143.CRT'
                    $parsed = $null
                    if ([version]::TryParse($versionDir.Name, [ref]$parsed) -and
                        (Test-Path -LiteralPath $crt)) {
                        $candidates += [PSCustomObject]@{ Version = $parsed; Path = $crt }
                    }
                }
            }
        }
        if ($candidates.Count -eq 0) {
            Fail 'no Visual Studio 2022 x64 MSVC CRT redist folder was found; pass -CrtDir'
        }
        $resolved = ($candidates | Sort-Object Version -Descending | Select-Object -First 1).Path
    }
    foreach ($dll in $script:CrtDlls) {
        Assert-File (Join-Path $resolved $dll) "MSVC CRT redist DLL $dll"
    }
    return $resolved
}

function Resolve-CrtRedistNotice {
    param([string]$CrtDir)
    $current = $CrtDir
    while ($current) {
        $candidate = Join-Path $current 'Licenses\1033\Redist.txt'
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
        $parent = Split-Path -Parent $current
        if (-not $parent -or $parent -eq $current) { break }
        $current = $parent
    }
    Fail "Microsoft's Redist.txt notice was not found above $CrtDir; pass -CrtDir inside VS 2022"
}

function Invoke-IsolatedVersionCheck {
    param([string]$Exe, [string]$WorkDir)
    $foreignCwd = Join-Path $WorkDir 'version-cwd'
    New-Item -ItemType Directory -Path $foreignCwd -Force | Out-Null
    $psi = [Diagnostics.ProcessStartInfo]::new((Resolve-Path -LiteralPath $Exe).Path, '--version')
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.WorkingDirectory = $foreignCwd
    $proc = [Diagnostics.Process]::Start($psi)
    try {
        $outTask = $proc.StandardOutput.ReadToEndAsync()
        $errTask = $proc.StandardError.ReadToEndAsync()
        if (-not $proc.WaitForExit(15000)) {
            $proc.Kill()
            Fail "$Exe --version timed out"
        }
        $stdout = $outTask.Result.Trim()
        $stderr = $errTask.Result.Trim()
        if ($proc.ExitCode -ne 0) {
            Fail "$Exe --version failed (exit $($proc.ExitCode)): $stderr"
        }
        if (@(Get-ChildItem -LiteralPath $foreignCwd -Force).Count -ne 0) {
            Fail "$Exe --version created files in its working directory"
        }
        return $stdout
    } finally {
        $proc.Dispose()
    }
}

function Copy-Tree {
    param([string]$Source, [string]$Destination)
    if (-not (Test-Path -LiteralPath $Source -PathType Container)) {
        Fail "asset directory is missing: $Source"
    }
    New-Item -ItemType Directory -Path (Split-Path -Parent $Destination) -Force | Out-Null
    Copy-Item -LiteralPath $Source -Destination $Destination -Recurse -Force
}

function Copy-Helper {
    param(
        [PSCustomObject]$Helper,
        [string]$Destination,
        [hashtable]$Licenses
    )
    $licenseDest = Join-Path $Destination 'licenses'
    New-Item -ItemType Directory -Path $licenseDest -Force | Out-Null
    Copy-Item -LiteralPath $Helper.Exe -Destination $Destination
    foreach ($dll in $Helper.Dlls) {
        Copy-Item -LiteralPath $dll -Destination $Destination
    }
    foreach ($name in $Licenses.Keys) {
        Assert-File $Licenses[$name] "helper license $name"
        Copy-Item -LiteralPath $Licenses[$name] -Destination (Join-Path $licenseDest $name)
    }
}

function Assert-PackageIsClean {
    param([string]$PackageRoot)
    $forbiddenName = '(?i)cuda|onnx'
    $forbiddenSegments = @('var', 'models', 'target', 'deps', '.git', 'logs', 'config')
    $forbiddenFiles = @('settings.json', 'secrets.json')
    $forbiddenExtensions = @('.log', '.pdb', '.rs', '.bk', '.tmp', '.partial', '.rlib', '.gguf', '.onnx', '.bin')
    $rootPath = (Resolve-Path -LiteralPath $PackageRoot).Path
    foreach ($file in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force)) {
        $relative = $file.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        if ($relative -match $forbiddenName) {
            Fail "forbidden CUDA/ONNX-named file in the package: $relative"
        }
        foreach ($segment in ($relative -split '/')) {
            if ($forbiddenSegments -contains $segment.ToLowerInvariant()) {
                Fail "forbidden path segment '$segment' in the package: $relative"
            }
        }
        $leaf = ($relative -split '/')[-1].ToLowerInvariant()
        if ($forbiddenFiles -contains $leaf) {
            Fail "forbidden settings/secrets file in the package: $relative"
        }
        if ($forbiddenExtensions -contains [IO.Path]::GetExtension($leaf)) {
            Fail "forbidden file type in the package: $relative"
        }
    }
}

function Write-Sha256Manifest {
    param([string]$PackageRoot)
    $rootPath = (Resolve-Path -LiteralPath $PackageRoot).Path
    $manifestPath = Join-Path $rootPath 'SHA256SUMS.txt'
    $lines = @()
    foreach ($file in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force)) {
        if ($file.FullName -ieq $manifestPath) { continue }
        $relative = $file.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $lines += "$hash  $relative"
    }
    $sorted = $lines | Sort-Object
    [IO.File]::WriteAllText($manifestPath, ($sorted -join "`n") + "`n", $script:Utf8NoBom)
    return $manifestPath
}

$repoRoot = Resolve-RepoRoot
$profileDir = Join-Path $repoRoot "target/$Configuration"
if (-not $OutputDir) { $OutputDir = Join-Path $repoRoot 'var/packages/prototype-1' }
$OutputDir = [IO.Path]::GetFullPath($OutputDir)

Write-Step "Validating inputs (profile: $Configuration)"
$mainExe = Join-Path $profileDir 'prototype-1.exe'
Assert-File $mainExe 'main executable (build with: cargo build --release --locked)'

$scratch = Join-Path $env:TEMP ("prototype-1-pkg-check-" + [guid]::NewGuid().ToString('N'))
try {
    $versionText = Invoke-IsolatedVersionCheck -Exe $mainExe -WorkDir $scratch
    $expectedVersion = "prototype-1 $((Select-String -LiteralPath (Join-Path $repoRoot 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value)"
    if ($versionText -ne $expectedVersion) {
        Fail "prototype-1.exe --version reported '$versionText', expected '$expectedVersion'"
    }
} finally {
    Remove-Item -LiteralPath $scratch -Recurse -Force -ErrorAction SilentlyContinue
}

$backendDlls = Get-ValidatedBackendDlls -RuntimeDir (Join-Path $profileDir 'portable-runtime')
if (-not $SortformerHelperDir) { $SortformerHelperDir = Join-Path $repoRoot 'native/sortformer_helper/build' }
if (-not $VoiceDetectHelperDir) { $VoiceDetectHelperDir = Join-Path $repoRoot 'native/voice_detect_helper/build' }
$sortformer = Get-ValidatedHelperSet -BuildDir $SortformerHelperDir `
    -ExeName 'prototype-1-sortformer-helper.exe' -Engine 'sortformer_helper'
$voiceDetect = Get-ValidatedHelperSet -BuildDir $VoiceDetectHelperDir `
    -ExeName 'prototype-1-voice-detect-helper.exe' -Engine 'voice_detect_helper'

$fontPath = Join-Path $repoRoot 'assets/fonts/NotoSansCJKkr-Regular.otf'
Assert-File $fontPath 'Noto Sans CJK KR font'
if ((Get-Item -LiteralPath $fontPath).Length -ne $script:NotoFontBytes -or
    (Get-FileHash -LiteralPath $fontPath -Algorithm SHA256).Hash.ToLowerInvariant() -ne $script:NotoFontSha256) {
    Fail 'assets/fonts/NotoSansCJKkr-Regular.otf does not match the pinned size and SHA-256'
}
Assert-File (Join-Path $repoRoot 'assets/prompts/LICENSE-PuriPuly-Heart') 'PuriPuly prompt license'
foreach ($doc in @('architecture.md', 'pipeline.md', 'setup.md', 'testing.md')) {
    Assert-File (Join-Path $repoRoot "docs/$doc") "documentation $doc"
}
foreach ($notice in @('LICENSE', 'LICENSE-transcribe.cpp', 'THIRD_PARTY_NOTICES.md')) {
    Assert-File (Join-Path $repoRoot $notice) "license notice $notice"
}

$transcribeCppSource = Resolve-TranscribeCppSource -RepoRoot $repoRoot -Override $TranscribeCppSource
$crtDir = Resolve-CrtDir -Override $CrtDir
$crtNotice = Resolve-CrtRedistNotice -CrtDir $crtDir

Write-Step "Assembling package at $OutputDir"
if (Test-Path -LiteralPath $OutputDir) {
    $marker = Join-Path $OutputDir $script:PackageMarker
    if (-not $Force) { Fail "$OutputDir exists; pass -Force to replace a package created by this script" }
    if (-not (Test-Path -LiteralPath $marker)) {
        Fail "refusing to replace $OutputDir because it lacks $($script:PackageMarker)"
    }
    Remove-Item -LiteralPath $OutputDir -Recurse -Force
}
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
New-Item -ItemType File -Path (Join-Path $OutputDir $script:PackageMarker) -Force | Out-Null

Copy-Item -LiteralPath $mainExe -Destination $OutputDir
Copy-Item -LiteralPath (Join-Path $repoRoot 'packaging/RUN-PROTOTYPE-1.bat') -Destination $OutputDir
foreach ($dll in $backendDlls) { Copy-Item -LiteralPath $dll.FullName -Destination $OutputDir }
foreach ($dll in $script:CrtDlls) { Copy-Item -LiteralPath (Join-Path $crtDir $dll) -Destination $OutputDir }

foreach ($notice in @('LICENSE', 'LICENSE-transcribe.cpp', 'THIRD_PARTY_NOTICES.md')) {
    Copy-Item -LiteralPath (Join-Path $repoRoot $notice) -Destination $OutputDir
}
Copy-Item -LiteralPath (Join-Path $transcribeCppSource 'ggml/LICENSE') -Destination (Join-Path $OutputDir 'LICENSE-ggml')
Copy-Item -LiteralPath (Join-Path $transcribeCppSource 'THIRD-PARTY-LICENSES.md') `
    -Destination (Join-Path $OutputDir 'THIRD-PARTY-LICENSES-transcribe.cpp.md')
Copy-Item -LiteralPath $crtNotice -Destination (Join-Path $OutputDir $script:CrtRedistNoticeName)

$voiceLicenses = Join-Path $repoRoot 'native/voice_detect_helper/licenses'
$vadCppLicense = Join-Path $SortformerHelperDir '_deps/vadcpp-src/LICENSE'
Copy-Helper -Helper $sortformer -Destination (Join-Path $OutputDir 'native/sortformer') -Licenses @{
    'LICENSE-vad.cpp' = $vadCppLicense
    'LICENSE-ggml' = (Join-Path $voiceLicenses 'LICENSE-ggml')
    'LICENSE-nlohmann-json' = (Join-Path $voiceLicenses 'LICENSE-nlohmann-json')
}
Copy-Helper -Helper $voiceDetect -Destination (Join-Path $OutputDir 'native/voice_detect') -Licenses @{
    'LICENSE-voice-detect.cpp' = (Join-Path $voiceLicenses 'LICENSE-voice-detect.cpp')
    'LICENSE-ggml' = (Join-Path $voiceLicenses 'LICENSE-ggml')
    'LICENSE-nlohmann-json' = (Join-Path $voiceLicenses 'LICENSE-nlohmann-json')
}

Copy-Tree -Source (Join-Path $repoRoot 'assets/fonts') -Destination (Join-Path $OutputDir 'assets/fonts')
Copy-Tree -Source (Join-Path $repoRoot 'assets/prompts') -Destination (Join-Path $OutputDir 'assets/prompts')
Copy-Tree -Source (Join-Path $repoRoot 'docs') -Destination (Join-Path $OutputDir 'docs')

Write-Step 'Sweeping for forbidden content and writing build-info.json + SHA256SUMS.txt'
Assert-PackageIsClean -PackageRoot $OutputDir

$packageVersion = (Select-String -LiteralPath (Join-Path $repoRoot 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches.Groups[1].Value
$gitRevision = (& git -C $repoRoot rev-parse HEAD 2>$null)
if (-not $gitRevision) { $gitRevision = 'nogit' }
$gitRevision = $gitRevision.Trim()
if (-not $BuildId) {
    $short = if ($gitRevision.Length -ge 8) { $gitRevision.Substring(0, 8) } else { $gitRevision }
    $BuildId = (Get-Date).ToUniversalTime().ToString('yyyyMMdd-HHmmss') + '-' + $short
}
$payloadFiles = @(Get-ChildItem -LiteralPath $OutputDir -Recurse -File -Force)
$payloadBytes = [int64](($payloadFiles | Measure-Object -Property Length -Sum).Sum)
$buildInfo = [ordered]@{
    schema = 'prototype-1-build-info-v1'
    version = $packageVersion
    build_id = $BuildId
    git_revision = $gitRevision
    configuration = $Configuration
    backend_posture = 'dynamic-backends'
    file_count = $payloadFiles.Count
    total_bytes = $payloadBytes
} | ConvertTo-Json
[IO.File]::WriteAllText((Join-Path $OutputDir 'build-info.json'), $buildInfo + "`n", $script:Utf8NoBom)
$manifestPath = Write-Sha256Manifest -PackageRoot $OutputDir
$manifestLines = (Get-Content -LiteralPath $manifestPath -Encoding UTF8).Count

Write-Step 'Package complete'
Write-Output "Package:  $OutputDir"
Write-Output "Entry:    $(Join-Path $OutputDir 'RUN-PROTOTYPE-1.bat')"
Write-Output "Files:    $manifestLines (plus SHA256SUMS.txt)"
Write-Output "Bytes:    $((Get-ChildItem -LiteralPath $OutputDir -Recurse -File -Force | Measure-Object -Property Length -Sum).Sum)"
Write-Output "Manifest: $manifestPath"
