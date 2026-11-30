[CmdletBinding()]
param(
    [Parameter(Mandatory = $true, Position = 0)]
    [ValidateSet('build', 'pack', 'unpack', 'pack02', 'update02', 'unpack02', 'verify02')]
    [string]$Action,

    [Alias('Input')]
    [string]$Archive,
    [string]$Output,
    [string]$VerifyAgainst,
    [string]$ZigPath,
    [switch]$Clean,
    [switch]$DryRun,
    [switch]$Status,
    [switch]$Full,
    [switch]$Cleanup,
    [switch]$Json
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$Root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
$Cache = Join-Path $Root 'var\cache\portable_lzham'
$BuildDir = Join-Path $Cache 'build'
$Executable = Join-Path $BuildDir 'portable_archive.exe'
$Vendor = Join-Path $Root 'native\third_party\lzham'
$ToolSource = Join-Path $Root 'native\portable_lzham'

function Resolve-ProjectPath([string]$Path) {
    if ([IO.Path]::IsPathRooted($Path)) { return $Path }
    return Join-Path $Root $Path
}

function Require-File([string]$Path, [string]$Description) {
    if (-not [IO.File]::Exists($Path)) {
        throw "$Description not found: $Path"
    }
    return $Path
}

function Invoke-Native([string]$FilePath, [string[]]$Arguments) {
    & $FilePath @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "Command failed with exit code ${LASTEXITCODE}: $FilePath"
    }
}

function Find-Zig {
    if ($ZigPath) {
        return Require-File (Resolve-ProjectPath $ZigPath) 'Zig executable'
    }
    $default = 'C:\Program Files\Zig\zig.exe'
    if ([IO.File]::Exists($default)) { return $default }
    $command = Get-Command zig.exe -ErrorAction SilentlyContinue
    if ($null -ne $command) { return $command.Source }
    throw 'Zig/Clang not found. Provide -ZigPath to an existing zig.exe; this script does not install tools.'
}

function New-TrackedFileList([string]$Destination) {
    $git = Get-Command git.exe -ErrorAction SilentlyContinue
    if ($null -eq $git) { throw 'git.exe not found on PATH; it is required to select tracked portable files.' }
    $startInfo = New-Object System.Diagnostics.ProcessStartInfo
    $startInfo.FileName = $git.Source
    $startInfo.Arguments = "-C `"$Root`" -c core.quotepath=false ls-files -z"
    $startInfo.UseShellExecute = $false
    $startInfo.CreateNoWindow = $true
    $startInfo.RedirectStandardOutput = $true
    $startInfo.RedirectStandardError = $true
    $process = New-Object System.Diagnostics.Process
    $process.StartInfo = $startInfo
    $stream = [IO.File]::Create($Destination)
    try {
        $process.Start() | Out-Null
        $stderrTask = $process.StandardError.ReadToEndAsync()
        $process.StandardOutput.BaseStream.CopyTo($stream)
        $process.WaitForExit()
        $stderrTask.Wait()
        $stderr = $stderrTask.Result
        if ($process.ExitCode -ne 0) { throw "git ls-files failed: $stderr" }
    }
    finally {
        $stream.Dispose()
        $process.Dispose()
    }
}

switch ($Action) {
    'build' {
        $zig = Find-Zig
        if ($Clean -and (Test-Path -LiteralPath $BuildDir)) {
            Remove-Item -LiteralPath $BuildDir -Recurse -Force
        }
        $zigLocal = Join-Path $Cache 'zig-local'
        $zigGlobal = Join-Path $Cache 'zig-global'
        $temp = Join-Path $Cache 'tmp'
        foreach ($directory in @($BuildDir, $zigLocal, $zigGlobal, $temp)) {
            New-Item -ItemType Directory -Path $directory -Force | Out-Null
        }
        $env:ZIG_LOCAL_CACHE_DIR = $zigLocal
        $env:ZIG_GLOBAL_CACHE_DIR = $zigGlobal
        $env:TMP = $temp
        $env:TEMP = $temp

        Require-File (Join-Path $Vendor 'LICENSE') 'Vendored LZHAM license' | Out-Null
        Require-File (Join-Path $Vendor 'include\lzham.h') 'Vendored LZHAM public header' | Out-Null
        Require-File (Join-Path $ToolSource 'portable_archive.cpp') 'Portable archive source' | Out-Null
        Require-File (Join-Path $ToolSource 'portable_archive02.inc') 'PPLPAK02 format source' | Out-Null
        Require-File (Join-Path $ToolSource 'portable_archive02_ops.inc') 'PPLPAK02 operations source' | Out-Null
        Require-File (Join-Path $ToolSource 'portable_logging.inc') 'Portable operation logging source' | Out-Null
        Require-File (Join-Path $ToolSource 'portable_recovery.inc') 'Portable recovery source' | Out-Null
        Require-File (Join-Path $ToolSource 'portable_lazy.inc') 'Portable lazy payload source' | Out-Null
        Require-File (Join-Path $ToolSource 'portable_backend.inc') 'Portable backend materialization source' | Out-Null
        Require-File (Join-Path $ToolSource 'lzham_platform_mingw.cpp') 'MinGW compatibility source' | Out-Null

        $version = & $zig version
        if ($LASTEXITCODE -ne 0) { throw 'Unable to execute Zig compiler.' }
        Write-Output "zig_version=$version"

        $relativeSources = @(
            'lzhamlib\lzham_lib.cpp',
            'lzhamcomp\lzham_lzbase.cpp',
            'lzhamcomp\lzham_lzcomp.cpp',
            'lzhamcomp\lzham_lzcomp_internal.cpp',
            'lzhamcomp\lzham_lzcomp_state.cpp',
            'lzhamcomp\lzham_match_accel.cpp',
            'lzhamcomp\lzham_win32_threading.cpp',
            'lzhamdecomp\lzham_assert.cpp',
            'lzhamdecomp\lzham_checksum.cpp',
            'lzhamdecomp\lzham_huffman_codes.cpp',
            'lzhamdecomp\lzham_lzdecomp.cpp',
            'lzhamdecomp\lzham_lzdecompbase.cpp',
            'lzhamdecomp\lzham_mem.cpp',
            'lzhamdecomp\lzham_prefix_coding.cpp',
            'lzhamdecomp\lzham_symbol_codec.cpp',
            'lzhamdecomp\lzham_timer.cpp',
            'lzhamdecomp\lzham_vector.cpp'
        )
        $arguments = @(
            'c++', '-std=c++03', '-O3', '-DNDEBUG', '-DWIN32',
            '-fno-strict-aliasing', '-municode',
            "-I$(Join-Path $Vendor 'include')",
            "-I$(Join-Path $Vendor 'lzhamdecomp')",
            "-I$(Join-Path $Vendor 'lzhamcomp')"
        )
        foreach ($relative in $relativeSources) {
            $arguments += Require-File (Join-Path $Vendor $relative) 'Vendored LZHAM source'
        }
        $arguments += Join-Path $ToolSource 'lzham_platform_mingw.cpp'
        $arguments += Join-Path $ToolSource 'portable_archive.cpp'
        $arguments += @('-lpsapi', '-lbcrypt', '-o', $Executable)
        Invoke-Native $zig $arguments
        Write-Output "executable=$Executable"
    }
    'pack' {
        Require-File $Executable 'Portable archive executable; run the build action first' | Out-Null
        if (-not $Output) { $Output = Join-Path $Cache 'puripuly-portable.pplpak' }
        $artifact = Resolve-ProjectPath $Output
        if (Test-Path -LiteralPath $artifact) { throw "Pack output already exists: $artifact" }
        New-Item -ItemType Directory -Path $Cache -Force | Out-Null
        $fileList = Join-Path $Cache 'tracked-files.zlist'
        New-TrackedFileList $fileList
        Invoke-Native $Executable @('pack', $Root, $fileList, $artifact)
    }
    'unpack' {
        Require-File $Executable 'Portable archive executable; run the build action first' | Out-Null
        if (-not $Archive) { throw 'Unpack requires -Input <archive.pplpak>.' }
        if (-not $Output) { throw 'Unpack requires -Output <new-directory>.' }
        $archive = Require-File (Resolve-ProjectPath $Archive) 'Input archive'
        $destination = Resolve-ProjectPath $Output
        $arguments = @('unpack', $archive, $destination)
        if ($VerifyAgainst) {
            $verification = Resolve-ProjectPath $VerifyAgainst
            if (-not [IO.Directory]::Exists($verification)) { throw "Verification directory not found: $verification" }
            $arguments += (Resolve-Path -LiteralPath $verification).Path
        }
        Invoke-Native $Executable $arguments
    }
    'pack02' {
        Require-File $Executable 'Portable archive executable; run the build action first' | Out-Null
        if (-not $Output) { $Output = Join-Path $Cache 'packs02' }
        $packs = Resolve-ProjectPath $Output
        New-Item -ItemType Directory -Path $Cache -Force | Out-Null
        $fileList = Join-Path $Cache 'tracked-files.zlist'
        New-TrackedFileList $fileList
        Invoke-Native $Executable @('pack02', $Root, $fileList, $packs)
    }
    'update02' {
        Require-File $Executable 'Portable archive executable; run the build action first' | Out-Null
        if (-not $Output) { $Output = Join-Path $Cache 'packs02' }
        if ($DryRun -and $Status) { throw 'Use only one of -DryRun or -Status.' }
        $packs = Resolve-ProjectPath $Output
        New-Item -ItemType Directory -Path $Cache -Force | Out-Null
        $fileList = Join-Path $Cache 'tracked-files.zlist'
        New-TrackedFileList $fileList
        $arguments = @('update02', $Root, $fileList, $packs)
        if ($DryRun) { $arguments += '--dry-run' }
        if ($Status) { $arguments += '--status' }
        if ($Full) { $arguments += '--full' }
        if ($Cleanup) { $arguments += '--cleanup' }
        if ($Json) { $arguments += '--json' }
        Invoke-Native $Executable $arguments
    }
    'verify02' {
        Require-File $Executable 'Portable archive executable; run the build action first' | Out-Null
        if (-not $Archive) { throw 'Verify02 requires -Input <packs-directory>.' }
        $packs = Resolve-ProjectPath $Archive
        Invoke-Native $Executable @('verify02', $packs)
    }
    'unpack02' {
        Require-File $Executable 'Portable archive executable; run the build action first' | Out-Null
        if (-not $Archive) { throw 'Unpack02 requires -Input <packs-directory>.' }
        if (-not $Output) { throw 'Unpack02 requires -Output <new-directory>.' }
        $packs = Resolve-ProjectPath $Archive
        $destination = Resolve-ProjectPath $Output
        $arguments = @('unpack02', $packs, $destination)
        if ($VerifyAgainst) {
            $verification = Resolve-ProjectPath $VerifyAgainst
            if (-not [IO.Directory]::Exists($verification)) { throw "Verification directory not found: $verification" }
            $arguments += (Resolve-Path -LiteralPath $verification).Path
        }
        Invoke-Native $Executable $arguments
    }
}
