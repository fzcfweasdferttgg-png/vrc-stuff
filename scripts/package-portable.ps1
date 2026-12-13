#requires -Version 5.1
<#
.SYNOPSIS
    Assembles a clean local hex-vrc portable package under var/packages/.

.DESCRIPTION
    Copies the already-built dynamic-backends artifacts into one portable
    directory: the main executable, the exact validated backend DLL set staged
    by build.rs under target/<profile>/portable-runtime (flat, beside the
    executable, matching the native loader's resolution), the native
    peer-capture helper, the optional vad.cpp VAD helper with its pinned
    ggml CPU/Vulkan modules (no system Vulkan loader or MinGW runtime DLLs),
    the prompt/VAD assets, and the license notices that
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

    CRT placement is directory-local: Windows searches a process's own
    directory, never the package root, so each child process gets the CRT it
    imports beside its own executable — the peer-capture helper gets
    vcruntime140.dll in native/peer_capture/, and the overlay child (which
    imports all three) gets the full set in overlay/. The overlay source
    package allowlist is unchanged; those copies come from the same validated
    Visual Studio redist folder as the root set.

    With -IncludeProbe the optional hex-vrc-probe.exe diagnostics component is
    added beside the main executable (where probe_client.rs looks for it).

    With -IncludeOverlay the verified PuriPuly Heart OpenVR child package
    (default var/packages/overlay-child) is validated component-by-component
    against pinned SHA-256 identities and copied to overlay/
    (PuriPulyHeartOverlay.exe, openvr_api.dll,
    puripuly_heart/data/fonts/, licenses/, NOTICE.txt), matching the layout
    overlay_process.rs launches from. Any missing, mismatched, or unexpected
    component refuses packaging.

    This script is internal build tooling, not public release documentation.

.PARAMETER Configuration
    Cargo profile to package from. Default: release.

.PARAMETER OutputDir
    Package destination. Default: var/packages/hex-vrc-portable.

.PARAMETER IncludeProbe
    Also package hex-vrc-probe.exe (requires a build with --features probe).

.PARAMETER IncludeOverlay
    Also package the verified PuriPuly Heart OpenVR child from
    -OverlaySource into overlay/, after validating every component against
    the pinned SHA-256 identities.

.PARAMETER OverlaySource
    Path to the verified overlay child package. Default:
    var/packages/overlay-child.

.PARAMETER Force
    Replace an existing package directory. Only directories previously
    created by this script (marked with .hex-vrc-portable-package) are
    replaced; anything else is refused.

.PARAMETER TranscribeCppSource
    Path to the pinned transcribe.cpp source checkout used for the ggml and
    third-party license notices. Default: auto-detected from the Cargo git
    cache using the revision pinned in Cargo.toml.

.PARAMETER VadHelperDir
    Directory containing the built hex-vrc-vad-helper.exe. Default:
    native/vad_helper/build (produced by scripts/build-vad-helper.ps1).

.PARAMETER CrtDir
    Path to the x64 Microsoft.VC143.CRT redist folder. Default: newest
    installed Visual Studio 2022 redist. Microsoft's Redist.txt notice is
    resolved from the Licenses folder of the enclosing Visual Studio
    installation.

.EXAMPLE
    powershell -NoProfile -File scripts/package-portable.ps1

.EXAMPLE
    powershell -NoProfile -File scripts/package-portable.ps1 -IncludeProbe -Force

.EXAMPLE
    powershell -NoProfile -File scripts/package-portable.ps1 -IncludeOverlay -Force
#>
[CmdletBinding()]
param(
    [string]$Configuration = 'release',
    [string]$OutputDir,
    [switch]$IncludeProbe,
    [switch]$IncludeOverlay,
    [string]$OverlaySource,
    [switch]$Force,
    [string]$TranscribeCppSource,
    [string]$VadHelperDir,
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
# Pinned identities of the verified PuriPuly Heart OpenVR child package
# (contract v16, puripuly-heart-overlay 2.10.0). The openvr_api.dll hash
# mirrors overlay_protocol::OPENVR_VENDOR_DLL_SHA256; the executable and
# font hashes are the build provenance recorded in the overlay-child package
# NOTICE.txt (PuriPuly-heart 9d21a6ce). Shipping a rebuilt or updated child
# requires a deliberate pin update here.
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

# Validate the verified overlay child package fail-closed: every expected
# component present, the three binary components matching their pinned
# SHA-256, and nothing unexpected inside. A rebuilt, tampered, or incomplete
# child must never ship silently.
function Assert-OverlayChildPackage {
    param([string]$Source)
    if (-not (Test-Path -LiteralPath $Source -PathType Container)) {
        Fail ("the overlay child package is missing: $Source (expected the verified " +
            'overlay-child package; pass -OverlaySource)')
    }
    $expected = @{}
    foreach ($key in $script:OverlayPinnedFiles.Keys) { $expected[$key] = $script:OverlayPinnedFiles[$key] }
    foreach ($notice in $script:OverlayNoticeFiles) { $expected[$notice] = $null }
    $rootPath = (Resolve-Path -LiteralPath $Source).Path
    foreach ($file in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force)) {
        $relative = $file.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        if (-not $expected.ContainsKey($relative)) {
            Fail "unexpected file in the overlay child package: $relative"
        }
    }
    foreach ($relative in $expected.Keys) {
        $path = Join-Path $rootPath ($relative -replace '/', '\')
        Assert-File $path "overlay child component $relative"
        $pin = $expected[$relative]
        if ($null -ne $pin) {
            $actual = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($actual -ne $pin) {
                Fail ("overlay child component $relative does not match the pinned SHA-256 " +
                    "$pin (got $actual); refusing to package an unverified overlay child")
            }
        }
    }
}

# Copy the validated overlay child into overlay/, preserving the relative
# layout the child resolves at runtime (font under
# <exe_dir>/puripuly_heart/data/fonts/, openvr_api.dll beside the exe).
function Copy-OverlayChild {
    param([string]$Source, [string]$PackageRoot)
    $rootPath = (Resolve-Path -LiteralPath $Source).Path
    foreach ($file in (Get-ChildItem -LiteralPath $rootPath -Recurse -File -Force)) {
        $relative = $file.FullName.Substring($rootPath.Length).TrimStart('\', '/') -replace '\\', '/'
        $destination = Join-Path $PackageRoot ('overlay\' + ($relative -replace '/', '\'))
        New-Item -ItemType Directory -Path (Split-Path -Parent $destination) -Force | Out-Null
        Copy-Item -LiteralPath $file.FullName -Destination $destination
    }
}

# Forbidden-content sweep over the assembled package. Defense in depth on top
# of the explicit copy list: nothing matching these rules may ship.
function Assert-PackageIsClean {
    param([string]$PackageRoot)
    $forbiddenName = '(?i)cuda|onnx'
    $forbiddenSegments = @('var', 'models', 'target', 'deps', '.git')
    $forbiddenFiles = @('settings.json', 'secrets.json')
    $forbiddenExtensions = @('.log', '.pdb', '.rs', '.bk', '.tmp', '.partial', '.rlib', '.gguf', '.onnx', '.bin')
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
if (-not $VadHelperDir) { $VadHelperDir = Join-Path $repoRoot 'native/vad_helper/build' }
$vadHelperExe = Join-Path $VadHelperDir 'hex-vrc-vad-helper.exe'
Assert-File $vadHelperExe 'vad.cpp helper (build with: powershell -NoProfile -ExecutionPolicy Bypass -File scripts/build-vad-helper.ps1)'
# The vad.cpp helper ships as one executable plus its four pinned ggml
# runtime modules (ggml.dll, ggml-base.dll, ggml-cpu.dll, ggml-vulkan.dll)
# and its three MIT license notices. The system Vulkan loader (vulkan-1.dll)
# and MinGW runtimes are never bundled.
$script:VadHelperGgmlDlls = @('ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-vulkan.dll')
$vadBinDir = Join-Path $VadHelperDir 'bin'
foreach ($dll in $script:VadHelperGgmlDlls) {
    $candidate = Join-Path $VadHelperDir $dll
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        $candidate = Join-Path $vadBinDir $dll
    }
    Assert-File $candidate "vad.cpp helper ggml runtime module $dll (rebuild with scripts/build-vad-helper.ps1)"
}
$vadLicensesSource = Join-Path $repoRoot 'native/vad_helper/licenses'
foreach ($license in @('LICENSE-vad.cpp', 'LICENSE-ggml', 'LICENSE-nlohmann-json')) {
    Assert-File (Join-Path $vadLicensesSource $license) "vad.cpp helper license $license"
}

$noticeFiles = @('LICENSE', 'LICENSE-transcribe.cpp', 'THIRD_PARTY_NOTICES.md')
foreach ($notice in $noticeFiles) {
    Assert-File (Join-Path $repoRoot $notice) "license notice $notice"
}
$promptsDir = Join-Path $repoRoot 'assets/prompts'
Assert-File (Join-Path $promptsDir 'LICENSE-PuriPuly-Heart') 'PuriPuly prompt license'
$vadAssets = Join-Path $repoRoot 'assets/vad'
Assert-File (Join-Path $vadAssets 'LICENSE-silero-vad') 'Silero VAD license'
Assert-File (Join-Path $vadAssets 'LICENSE-FireRedVAD') 'FireRedVAD license'
Assert-File (Join-Path $vadAssets 'NOTICE.md') 'VAD notice'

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

if ($IncludeOverlay) {
    if (-not $OverlaySource) { $OverlaySource = Join-Path $repoRoot 'var/packages/overlay-child' }
    Assert-OverlayChildPackage -Source $OverlaySource
    Write-Step "Validated the overlay child package at $OverlaySource (pinned SHA-256 identities)"
}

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
Copy-Item -LiteralPath (Join-Path $vadAssets 'LICENSE-FireRedVAD') -Destination $vadDest
Copy-Item -LiteralPath (Join-Path $vadAssets 'NOTICE.md') -Destination $vadDest

$helperDest = Join-Path $OutputDir 'native/peer_capture'
New-Item -ItemType Directory -Path $helperDest -Force | Out-Null
Copy-Item -LiteralPath $helperExe -Destination $helperDest
# The helper is its own process and imports vcruntime140.dll: Windows
# searches ITS directory, not the package root, so the same validated CRT
# file ships beside it (directory-local CRT rule).
Copy-Item -LiteralPath (Join-Path $crtDir 'vcruntime140.dll') -Destination $helperDest

# CPU/Vulkan vad.cpp helper: one executable, the exact pinned ggml module set,
# and its license notices. The system vulkan-1.dll loader is never bundled.
$vadHelperDest = Join-Path $OutputDir 'native/vad'
$vadHelperLicensesDest = Join-Path $vadHelperDest 'licenses'
New-Item -ItemType Directory -Path $vadHelperLicensesDest -Force | Out-Null
Copy-Item -LiteralPath $vadHelperExe -Destination $vadHelperDest
foreach ($dll in $script:VadHelperGgmlDlls) {
    $source = Join-Path $VadHelperDir $dll
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { $source = Join-Path $vadBinDir $dll }
    Copy-Item -LiteralPath $source -Destination $vadHelperDest
}
foreach ($license in @('LICENSE-vad.cpp', 'LICENSE-ggml', 'LICENSE-nlohmann-json')) {
    Copy-Item -LiteralPath (Join-Path $vadLicensesSource $license) -Destination $vadHelperLicensesDest
}

foreach ($notice in $noticeFiles) {
    Copy-Item -LiteralPath (Join-Path $repoRoot $notice) -Destination $OutputDir
}
# ggml (the backend DLLs) and the components vendored into transcribe.dll
# keep their own notices, copied verbatim from the pinned source checkout.
Copy-Item -LiteralPath (Join-Path $transcribeCppSource 'ggml/LICENSE') `
    -Destination (Join-Path $OutputDir 'LICENSE-ggml')
Copy-Item -LiteralPath (Join-Path $transcribeCppSource 'THIRD-PARTY-LICENSES.md') `
    -Destination (Join-Path $OutputDir 'THIRD-PARTY-LICENSES-transcribe.cpp.md')

if ($IncludeOverlay) {
    Write-Step 'Copying the validated overlay child into overlay/'
    Copy-OverlayChild -Source $OverlaySource -PackageRoot $OutputDir
    # The overlay child is its own process and imports all three CRT DLLs:
    # Windows searches overlay/, not the package root, so the same validated
    # CRT files ship beside it. The overlay source allowlist is unchanged;
    # these copies come from the Visual Studio redist like the root set.
    foreach ($dll in $script:CrtDlls) {
        Copy-Item -LiteralPath (Join-Path $crtDir $dll) -Destination (Join-Path $OutputDir 'overlay')
    }
}

# The shipped native/vad directory is an exact allowlist: the helper
# executable, the four pinned ggml modules, and three license files. Any
# unexpected DLL (vulkan-1.dll, MinGW runtimes, CUDA/ONNX) or build artifact
# fails packaging.
function Assert-VadHelperLayout {
    param([string]$PackageRoot)
    $vadDir = Join-Path $PackageRoot 'native/vad'
    $expected = @(
        'hex-vrc-vad-helper.exe',
        'ggml.dll',
        'ggml-base.dll',
        'ggml-cpu.dll',
        'ggml-vulkan.dll',
        'licenses/LICENSE-vad.cpp',
        'licenses/LICENSE-ggml',
        'licenses/LICENSE-nlohmann-json'
    )
    $actual = @(
        Get-ChildItem -LiteralPath $vadDir -Recurse -File -Force |
            ForEach-Object { $_.FullName.Substring($vadDir.Length).TrimStart('\', '/') -replace '\\', '/' }
    )
    $extra = @($actual | Where-Object { $expected -notcontains $_ })
    $missing = @($expected | Where-Object { $actual -notcontains $_ })
    if ($extra.Count -gt 0 -or $missing.Count -gt 0) {
        Fail ("native/vad must contain only the helper, its ggml modules, and licenses; " +
            "unexpected: [$($extra -join ', ')] missing: [$($missing -join ', ')]")
    }
}

Write-Step 'Validating native/vad layout and sweeping for forbidden content'
Assert-VadHelperLayout -PackageRoot $OutputDir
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
$crtLocations = @('root', 'native/peer_capture')
if ($IncludeOverlay) { $crtLocations += 'overlay' }
Write-Output "CRT:      app-local MSVC runtime beside each binary ($($crtLocations -join ', ')) + Microsoft Redist.txt notice"
Write-Output "VAD:      vad.cpp helper + ggml CPU/Vulkan modules in native/vad (no models or system Vulkan loader bundled)"
Write-Output "Probe:    $(if ($IncludeProbe) { 'included' } else { 'not included' })"
Write-Output "Overlay:  $(if ($IncludeOverlay) { 'included (overlay/, pinned SHA-256 validated)' } else { 'not included' })"
