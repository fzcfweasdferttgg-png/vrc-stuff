#Requires -Version 5.1
[CmdletBinding()]
param(
    [string]$BuildDir = "",
    [string]$LlvmMingwBin = "",
    [string]$NinjaPath = "",
    [string]$VulkanSdk = "",
    [string]$StageDir = "",
    [switch]$SkipVulkan,
    [switch]$Clean
)
$ErrorActionPreference = "Stop"

$helperDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$repoRoot = (Resolve-Path (Join-Path $helperDir "..\..")).Path
if (-not $BuildDir) { $BuildDir = Join-Path $helperDir "build" }
$BuildDir = [System.IO.Path]::GetFullPath($BuildDir)

if (-not $LlvmMingwBin) {
    $toolRoots = @(
        (Join-Path $repoRoot "var\tools\llvm-mingw"),
        (Join-Path (Split-Path -Parent $repoRoot) "hex-vrc\var\tools\llvm-mingw")
    )
    foreach ($toolRoot in $toolRoots) {
        $candidate = Get-ChildItem $toolRoot -Directory -Filter "llvm-mingw-*-x86_64" -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending | Select-Object -First 1
        if ($candidate) { $LlvmMingwBin = Join-Path $candidate.FullName "bin"; break }
    }
}

if ($LlvmMingwBin) {
    $cc = Join-Path $LlvmMingwBin "x86_64-w64-mingw32-clang.exe"
    $cxx = Join-Path $LlvmMingwBin "x86_64-w64-mingw32-clang++.exe"
    if (-not (Test-Path $cc) -or -not (Test-Path $cxx)) { throw "llvm-mingw clang not found under $LlvmMingwBin" }
    $env:PATH = "$LlvmMingwBin;$env:PATH"
} else {
    $cc = (Get-Command clang.exe -ErrorAction Stop).Source
    $cxx = (Get-Command clang++.exe -ErrorAction Stop).Source
}

if (-not $NinjaPath) {
    $ninjaCmd = Get-Command ninja.exe -ErrorAction SilentlyContinue
    if ($ninjaCmd) { $NinjaPath = $ninjaCmd.Source }
}
if (-not $NinjaPath) {
    $sharedNinja = Join-Path (Split-Path -Parent $repoRoot) "hex-vrc\var\tools\ninja\ninja.exe"
    if (Test-Path $sharedNinja) { $NinjaPath = $sharedNinja }
}
if (-not $NinjaPath) {
    $ninjaZip = Join-Path $repoRoot "var\tools\downloads\ninja-win.zip"
    if (Test-Path $ninjaZip) {
        $toolsDir = Join-Path $BuildDir "_tools"
        New-Item -ItemType Directory -Force -Path $toolsDir | Out-Null
        $NinjaPath = Join-Path $toolsDir "ninja.exe"
        if (-not (Test-Path $NinjaPath)) { Expand-Archive -Path $ninjaZip -DestinationPath $toolsDir -Force }
    }
}
if (-not $NinjaPath) { throw "ninja.exe not found; pass -NinjaPath" }
# ggml-vulkan's vulkan-shaders-gen ExternalProject spawns a nested CMake that
# locates Ninja and clang through PATH.
$env:PATH = "$(Split-Path -Parent $NinjaPath);$env:PATH"

$useVulkan = -not $SkipVulkan
if ($useVulkan) {
    if (-not $VulkanSdk) { $VulkanSdk = $env:VULKAN_SDK }
    if (-not $VulkanSdk -and (Test-Path "C:\VulkanSDK")) {
        $sdkDir = Get-ChildItem "C:\VulkanSDK" -Directory -ErrorAction SilentlyContinue |
            Where-Object { Test-Path (Join-Path $_.FullName "Bin\glslc.exe") } |
            Sort-Object Name -Descending | Select-Object -First 1
        if ($sdkDir) { $VulkanSdk = $sdkDir.FullName }
    }
    if (-not $VulkanSdk -or -not (Test-Path (Join-Path $VulkanSdk "Bin\glslc.exe")) -or
        -not (Test-Path (Join-Path $VulkanSdk "Lib\vulkan-1.lib"))) {
        throw "Vulkan SDK (glslc.exe + Lib\vulkan-1.lib) not found; pass -VulkanSdk or -SkipVulkan"
    }
    $VulkanSdk = [System.IO.Path]::GetFullPath($VulkanSdk)
    $env:VULKAN_SDK = $VulkanSdk
}

$cmake = (Get-Command cmake.exe -ErrorAction Stop).Source
if ($Clean -and (Test-Path $BuildDir)) { Remove-Item -Recurse -Force $BuildDir }
New-Item -ItemType Directory -Force -Path $BuildDir | Out-Null

$cmakeArgs = @(
    "-S", $helperDir,
    "-B", $BuildDir,
    "-G", "Ninja",
    "-DCMAKE_MAKE_PROGRAM=$($NinjaPath.Replace('\', '/'))",
    "-DCMAKE_C_COMPILER=$($cc.Replace('\', '/'))",
    "-DCMAKE_CXX_COMPILER=$($cxx.Replace('\', '/'))",
    "-DCMAKE_BUILD_TYPE=Release",
    "-DVOICE_DETECT_HELPER_VULKAN=$(if ($useVulkan) { 'ON' } else { 'OFF' })"
)
& $cmake @cmakeArgs
if ($LASTEXITCODE -ne 0) { throw "CMake configure failed ($LASTEXITCODE)" }

& $cmake --build $BuildDir --target prototype-1-voice-detect-helper voice_detect_protocol_tests vulkan_identity_tests --parallel
if ($LASTEXITCODE -ne 0) { throw "CMake build failed ($LASTEXITCODE)" }

$exe = Join-Path $BuildDir "prototype-1-voice-detect-helper.exe"
# Static CPU-only builds link ggml directly into the executable (no ggml DLLs).
$ggmlDlls = @()
if ($useVulkan) { $ggmlDlls = @("ggml.dll", "ggml-base.dll", "ggml-cpu.dll", "ggml-vulkan.dll") }
$binDir = Join-Path $BuildDir "bin"
foreach ($dll in $ggmlDlls) {
    $source = Join-Path $binDir $dll
    if (-not (Test-Path $source)) { throw "expected ggml runtime module missing: $source" }
    Copy-Item -LiteralPath $source -Destination $BuildDir -Force
}
# Remove stale shared modules when switching back to a static CPU-only build.
if (-not $useVulkan) {
    foreach ($stale in @("ggml.dll", "ggml-base.dll", "ggml-cpu.dll", "ggml-vulkan.dll")) {
        $stalePath = Join-Path $BuildDir $stale
        if (Test-Path $stalePath) { Remove-Item -LiteralPath $stalePath -Force }
    }
}

Write-Host "Built $exe"
& $exe --version
if ($LASTEXITCODE -ne 0) { throw "Helper --version failed ($LASTEXITCODE)" }

if ($StageDir) {
    $StageDir = [System.IO.Path]::GetFullPath($StageDir)
    $licenseDest = Join-Path $StageDir "licenses"
    New-Item -ItemType Directory -Force -Path $licenseDest | Out-Null
    Copy-Item -LiteralPath $exe -Destination $StageDir -Force
    foreach ($dll in $ggmlDlls) {
        Copy-Item -LiteralPath (Join-Path $BuildDir $dll) -Destination $StageDir -Force
    }
    if (-not $useVulkan) {
        foreach ($stale in @("ggml.dll", "ggml-base.dll", "ggml-cpu.dll", "ggml-vulkan.dll")) {
            $stagedStale = Join-Path $StageDir $stale
            if (Test-Path $stagedStale) { Remove-Item -LiteralPath $stagedStale -Force }
        }
    }
    foreach ($license in @("LICENSE-voice-detect.cpp", "LICENSE-ggml", "LICENSE-nlohmann-json")) {
        Copy-Item -LiteralPath (Join-Path $helperDir "licenses\$license") -Destination $licenseDest -Force
    }
    Write-Host "Staged voice-detect helper, ggml modules, and licenses at $StageDir"
}
