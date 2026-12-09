#requires -Version 5.1
<#
.SYNOPSIS
    Assembles a clean local hex-vrc portable package under var/packages/.

.DESCRIPTION
    Copies the already-built dynamic-backends artifacts into one portable
    directory: the main executable, the exact validated backend DLL set staged
    by build.rs under target/<profile>/portable-runtime (flat, beside the
    executable, matching the native loader's resolution), the native
    peer-capture helper, the prompt/VAD assets, and the license notices that
    must travel with those binaries.

    The script is deliberately fail-closed:
      * the backend DLL set must match the build.rs naming contract exactly
        (transcribe.dll, ggml.dll, ggml-base.dll, ggml-vulkan.dll plus
        ggml-cpu-*.dll ISA tiers) with the expected total count, so an
        unexpected DLL (CUDA, ONNX, ...) aborts packaging instead of shipping;
      * the assembled package is swept for forbidden content (var/, models,
        settings/secrets, logs, debug symbols, Rust sources, CUDA/ONNX names)
        before the manifest is written;
      * the SHA-256 manifest lists relative paths only, never build-machine
        source paths.

    License notices are copied verbatim from the sources that own them; no
    notice text is invented here:
      * LICENSE, LICENSE-transcribe.cpp, THIRD_PARTY_NOTICES.md from the repo;
      * LICENSE-PuriPuly-Heart and the Silero VAD notices from assets/;
      * the ggml MIT license and transcribe.cpp's own third-party license
        roundup from the pinned transcribe.cpp source checkout that produced
        the staged DLLs (located through the Cargo git cache, overridable with
        -TranscribeCppSource);
      * Microsoft's own Redist.txt redistribution notice for the bundled CRT
        files, from the Licenses folder of the Visual Studio installation that
        owns the redist folder.

    Every package bundles the app-local MSVC CRT runtime DLLs (msvcp140.dll,
    vcruntime140.dll, vcruntime140_1.dll): the main executable, the probe,
    transcribe.dll, ggml.dll, ggml-vulkan.dll, and the ggml-cpu-* tiers import
    MSVCP140/VCRUNTIME140/VCRUNTIME140_1 and the peer-capture helper imports
    VCRUNTIME140, so the package must carry the runtime to start on a machine
    without the Visual C++ redistributable installed. The CRT files are
    unmodified Microsoft Visual C++ redistributable binaries copied from the
    installed Visual Studio redist folder; their redistribution is covered by
    the Visual Studio license terms and listed in the bundled Redist.txt, so
    no CRT license text is fabricated.

    With -IncludeProbe the optional hex-vrc-probe.exe diagnostics component is
    added beside the main executable (where probe_client.rs looks for it).

    This script is internal build tooling, not public release documentation.

.PARAMETER Configuration
    Cargo profile to package from. Default: release.

.PARAMETER OutputDir
    Package destination. Default: var/packages/hex-vrc-portable.

.PARAMETER IncludeProbe
    Also package hex-vrc-probe.exe (requires a build with --features probe).

.PARAMETER Force
    Replace an existing package directory. Only directories previously
    created by this script (marked with .hex-vrc-portable-package) are
    replaced; anything else is refused.

.PARAMETER TranscribeCppSource
    Path to the pinned transcribe.cpp source checkout used for the ggml and
    third-party license notices. Default: auto-detected from the Cargo git
    cache using the revision pinned in Cargo.toml.

.PARAMETER CrtDir
    Path to the x64 Microsoft.VC143.CRT redist folder. Default: newest
    installed Visual Studio 2022 redist. Microsoft's Redist.txt notice is
    resolved from the Licenses folder of the enclosing Visual Studio
    installation.

.EXAMPLE
    powershell -NoProfile -File scripts/package-portable.ps1

.EXAMPLE
    powershell -NoProfile -File scripts/package-portable.ps1 -IncludeProbe -Force
#>
[CmdletBinding()]
param(
    [string]$Configuration = 'release',
    [string]$OutputDir,
    [switch]$IncludeProbe,
    [switch]$Force,
    [string]$TranscribeCppSource,
    [string]$CrtDir
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

# The backend naming contract mirrors build.rs: the required libraries plus
# the per-ISA ggml-cpu-*.dll tier modules, nothing else. The count is pinned
# so a changed native backend set fails packaging loudly instead of silently
# shipping a different runtime than the one that was validated.
$script:RequiredBackendDlls = @('transcribe.dll', 'ggml.dll', 'ggml-base.dll', 'ggml-vulkan.dll')
$script:ExpectedBackendDllCount = 13
$script:PackageMarker = '.hex-vrc-portable-package'
$script:CrtDlls = @('msvcp140.dll', 'vcruntime140.dll', 'vcruntime140_1.dll')
# Bundled verbatim from the Visual Studio Licenses folder (see
# Resolve-CrtRedistNotice); the name follows the other bundled notices.
$script:CrtRedistNoticeName = 'LICENSE-MSVC-CRT-Redist.txt'

function Write-Step {
    param([string]$Message)
    Write-Host "==> $Message"
}

function Fail {
    param([string]$Message)
    throw "package-portable: $Message"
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

# Read the transcribe.cpp revision pinned in Cargo.toml so the license
# notices come from exactly the source that produced the staged DLLs.
function Get-PinnedTranscribeCppRev {
    param([string]$RepoRoot)
    # Read as UTF-8: PS 5.1's default read mis-decodes non-ASCII content.
    $manifest = Get-Content -LiteralPath (Join-Path $RepoRoot 'Cargo.toml') -Raw -Encoding UTF8
    $match = [regex]::Match($manifest, 'transcribe-cpp\s*=\s*\{[^}]*?rev\s*=\s*"([0-9a-f]{40})"')
    if (-not $match.Success) {
        Fail 'could not find the pinned transcribe-cpp rev in Cargo.toml'
    }
    return $match.Groups[1].Value
}

# Locate the Cargo git checkout of the pinned transcribe.cpp revision. The
# checkout directory name is the short revision, so match a child directory
# whose name is a prefix of the pinned full revision.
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
    Fail ("the pinned transcribe.cpp source checkout (rev $rev) was not found under " +
        "$checkoutsRoot; build once so Cargo fetches it, or pass -TranscribeCppSource")
}

# Validate the staged backend runtime against the build.rs contract and
# return the exact DLL file list. Any unexpected file aborts packaging: a
# CUDA/ONNX payload must never slip into the portable package.
function Get-ValidatedBackendDlls {
    param([string]$RuntimeDir)
    if (-not (Test-Path -LiteralPath $RuntimeDir -PathType Container)) {
        Fail ("the staged backend runtime is missing: $RuntimeDir " +
            '(build with the default dynamic-backends features first)')
    }
    $dlls = @()
    # -Force: hidden files in the staging directory are content too; an
    # unexpected hidden file must abort packaging, not slip past validation.
    foreach ($item in (Get-ChildItem -LiteralPath $RuntimeDir -Force)) {
        if ($item.PSIsContainer) {
            Fail "unexpected directory in the staged backend runtime: $($item.Name)"
        }
        $file = $item
        $name = $file.Name.ToLowerInvariant()
        $isRequired = $script:RequiredBackendDlls -contains $name
        $isCpuTier = $name.StartsWith('ggml-cpu-') -and $name.EndsWith('.dll')
        if (-not ($isRequired -or $isCpuTier)) {
            Fail ("unexpected file in the staged backend runtime: $($file.Name); only the " +
                'CPU/Vulkan backend set may ship, refusing a possible CUDA/ONNX payload')
        }
        $dlls += $file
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
        Fail ("the staged backend runtime has $($dlls.Count) DLLs, expected exactly " +
            "$($script:ExpectedBackendDllCount); the native backend set changed and the " +
            'package contract must be revalidated')
    }
    return $dlls
}

# Newest installed x64 MSVC CRT redist folder, unless overridden.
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

# Microsoft's own redistribution notice for the CRT files. The installed
# Visual Studio carries it at <edition>\Licenses\1033\Redist.txt; walk up
# from the CRT folder so an explicit -CrtDir anywhere inside a VS 2022
# installation still resolves. The file is bundled verbatim; no notice text
# is fabricated here.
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
    Fail ("Microsoft's Redist.txt redistribution notice was not found above $CrtDir; " +
        'pass -CrtDir inside a Visual Studio 2022 installation so the notice can ship ' +
        'with the CRT files')
}

function Copy-Tree {
    param([string]$Source, [string]$Destination)
    if (-not (Test-Path -LiteralPath $Source -PathType Container)) {
        Fail "asset directory is missing: $Source"
    }
    Copy-Item -LiteralPath $Source -Destination $Destination -Recurse -Force
}

# Forbidden-content sweep over the assembled package. Defense in depth on top
# of the explicit copy list: nothing matching these rules may ship.
function Assert-PackageIsClean {
    param([string]$PackageRoot)
    $forbiddenName = '(?i)cuda|onnx'
    $forbiddenSegments = @('var', 'models', 'target', 'deps', '.git')
    $forbiddenFiles = @('settings.json', 'secrets.json')
    $forbiddenExtensions = @('.log', '.pdb', '.rs', '.bk', '.tmp', '.partial', '.rlib')
    $rootPath = (Resolve-Path -LiteralPath $PackageRoot).Path
    # -Force: hidden files are package content too and must be swept.
    foreach ($file in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force)) {
        $relative = $file.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        if ($relative -match $forbiddenName) {
            Fail "forbidden CUDA/ONNX-named file in the package: $relative"
        }
        $segments = $relative -split '/'
        foreach ($segment in $segments) {
            if ($forbiddenSegments -contains $segment.ToLowerInvariant()) {
                Fail "forbidden path segment '$segment' in the package: $relative"
            }
        }
        $leaf = $segments[-1].ToLowerInvariant()
        if ($forbiddenFiles -contains $leaf) {
            Fail "forbidden settings/secrets file in the package: $relative"
        }
        if ($forbiddenExtensions -contains [IO.Path]::GetExtension($leaf)) {
            Fail "forbidden file type in the package: $relative"
        }
    }
}

# SHA-256 manifest with relative forward-slash paths, sorted, in the
# sha256sum text format ("<hash><two spaces><path>"). Never absolute paths.
function Write-Sha256Manifest {
    param([string]$PackageRoot)
    $rootPath = (Resolve-Path -LiteralPath $PackageRoot).Path
    $manifestPath = Join-Path $rootPath 'SHA256SUMS.txt'
    $lines = @()
    # -Force: hidden files must be manifested, never silently unlisted.
    foreach ($file in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force)) {
        if ($file.FullName -ieq $manifestPath) { continue }
        $relative = $file.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        if ($relative -match '^([A-Za-z]:|/|\\\\)') {
            Fail "manifest path is not relative: $relative"
        }
        $hash = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
        $lines += "$hash  $relative"
    }
    $sorted = $lines | Sort-Object
    [IO.File]::WriteAllText($manifestPath, ($sorted -join "`n") + "`n")
    return $manifestPath
}

$repoRoot = Resolve-RepoRoot
$profileDir = Join-Path $repoRoot "target/$Configuration"
$runtimeDir = Join-Path $profileDir 'portable-runtime'
if (-not $OutputDir) {
    $OutputDir = Join-Path $repoRoot 'var/packages/hex-vrc-portable'
}
$OutputDir = [IO.Path]::GetFullPath($OutputDir)

Write-Step "Validating inputs (profile: $Configuration)"
$mainExe = Join-Path $profileDir 'hex-vrc.exe'
Assert-File $mainExe 'main executable (build with: cargo build --release)'
$backendDlls = Get-ValidatedBackendDlls -RuntimeDir $runtimeDir
$helperExe = Join-Path $repoRoot 'native/peer_capture/target/release/hex-vrc-peer-capture.exe'
Assert-File $helperExe 'peer-capture helper (build with: cargo build --release --locked in native/peer_capture)'

$noticeFiles = @('LICENSE', 'LICENSE-transcribe.cpp', 'THIRD_PARTY_NOTICES.md')
foreach ($notice in $noticeFiles) {
    Assert-File (Join-Path $repoRoot $notice) "license notice $notice"
}
$promptsDir = Join-Path $repoRoot 'assets/prompts'
Assert-File (Join-Path $promptsDir 'LICENSE-PuriPuly-Heart') 'PuriPuly prompt license'
$vadAssets = Join-Path $repoRoot 'assets/vad'
Assert-File (Join-Path $vadAssets 'LICENSE-silero-vad') 'Silero VAD license'
Assert-File (Join-Path $vadAssets 'NOTICE.md') 'Silero VAD notice'

$transcribeCppSource = Resolve-TranscribeCppSource -RepoRoot $repoRoot -Override $TranscribeCppSource
Write-Step "Using pinned transcribe.cpp notices from $transcribeCppSource"

$probeExe = $null
if ($IncludeProbe) {
    $probeExe = Join-Path $profileDir 'hex-vrc-probe.exe'
    Assert-File $probeExe 'probe executable (build with: cargo build --release --features probe)'
}

# The MSVC CRT runtime ships in every package: the default native artifacts
# (main executable, transcribe/ggml backend DLLs, peer-capture helper) import
# it, so without these app-local DLLs the package would only start on machines
# that already have the Visual C++ redistributable installed.
$crtDir = Resolve-CrtDir -Override $CrtDir
$crtNotice = Resolve-CrtRedistNotice -CrtDir $crtDir
Write-Step "Using MSVC CRT redist from $crtDir"
Write-Step "Using Microsoft's CRT redistribution notice $crtNotice"

Write-Step "Assembling package at $OutputDir"
if (Test-Path -LiteralPath $OutputDir) {
    $marker = Join-Path $OutputDir $script:PackageMarker
    if (-not $Force) {
        Fail "$OutputDir exists; pass -Force to replace a package created by this script"
    }
    if (-not (Test-Path -LiteralPath $marker)) {
        Fail ("refusing to replace $OutputDir because it was not created by this script " +
            "(missing $($script:PackageMarker))")
    }
    Remove-Item -LiteralPath $OutputDir -Recurse -Force
}
New-Item -ItemType Directory -Path $OutputDir -Force | Out-Null
New-Item -ItemType File -Path (Join-Path $OutputDir $script:PackageMarker) -Force | Out-Null

# Flat backend layout: the executable and the exact validated DLL set sit
# together, matching the loader's same-directory module resolution.
Copy-Item -LiteralPath $mainExe -Destination $OutputDir
foreach ($dll in $backendDlls) {
    Copy-Item -LiteralPath $dll.FullName -Destination $OutputDir
}
if ($IncludeProbe) {
    Copy-Item -LiteralPath $probeExe -Destination $OutputDir
}
# Unmodified Microsoft CRT redist binaries, beside the executables that
# import them, plus Microsoft's own redistribution notice verbatim.
foreach ($dll in $script:CrtDlls) {
    Copy-Item -LiteralPath (Join-Path $crtDir $dll) -Destination $OutputDir
}
Copy-Item -LiteralPath $crtNotice -Destination (Join-Path $OutputDir $script:CrtRedistNoticeName)

Copy-Tree -Source $promptsDir -Destination (Join-Path $OutputDir 'assets/prompts')
$vadDest = Join-Path $OutputDir 'assets/vad'
New-Item -ItemType Directory -Path $vadDest -Force | Out-Null
Copy-Item -LiteralPath (Join-Path $vadAssets 'LICENSE-silero-vad') -Destination $vadDest
Copy-Item -LiteralPath (Join-Path $vadAssets 'NOTICE.md') -Destination $vadDest

$helperDest = Join-Path $OutputDir 'native/peer_capture'
New-Item -ItemType Directory -Path $helperDest -Force | Out-Null
Copy-Item -LiteralPath $helperExe -Destination $helperDest

foreach ($notice in $noticeFiles) {
    Copy-Item -LiteralPath (Join-Path $repoRoot $notice) -Destination $OutputDir
}
# ggml (the backend DLLs) and the components vendored into transcribe.dll
# keep their own notices, copied verbatim from the pinned source checkout.
Copy-Item -LiteralPath (Join-Path $transcribeCppSource 'ggml/LICENSE') `
    -Destination (Join-Path $OutputDir 'LICENSE-ggml')
Copy-Item -LiteralPath (Join-Path $transcribeCppSource 'THIRD-PARTY-LICENSES.md') `
    -Destination (Join-Path $OutputDir 'THIRD-PARTY-LICENSES-transcribe.cpp.md')

Write-Step 'Sweeping the package for forbidden content'
Assert-PackageIsClean -PackageRoot $OutputDir

Write-Step 'Writing the SHA-256 manifest'
$manifestPath = Write-Sha256Manifest -PackageRoot $OutputDir
$manifestLines = (Get-Content -LiteralPath $manifestPath -Encoding UTF8).Count
$totalBytes = (Get-ChildItem -LiteralPath $OutputDir -Recurse -File -Force |
    Measure-Object -Property Length -Sum).Sum

Write-Step 'Package complete'
Write-Output "Package:  $OutputDir"
Write-Output "Files:    $manifestLines (plus SHA256SUMS.txt)"
Write-Output "Bytes:    $totalBytes"
Write-Output "Manifest: $manifestPath"
Write-Output 'CRT:      app-local MSVC runtime bundled (msvcp140/vcruntime140/vcruntime140_1 + Microsoft Redist.txt notice)'
Write-Output "Probe:    $(if ($IncludeProbe) { 'included' } else { 'not included' })"
