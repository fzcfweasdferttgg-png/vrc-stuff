#Requires -Version 5.1
[CmdletBinding()]
param(
    [string]$BuildDir = "",
    [string]$ModelDir = "",
    [string]$NemotronModel = "",
    [string]$WavPath = "",
    [switch]$SkipNativeTests
)
$ErrorActionPreference = "Stop"

$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if (-not $BuildDir) { $BuildDir = Join-Path $repoRoot "native\vad_helper\build" }
$BuildDir = [System.IO.Path]::GetFullPath($BuildDir)
if (-not $ModelDir) { $ModelDir = Join-Path $repoRoot "var\lab\vad-artifact-research\converted" }
if (-not $NemotronModel) { $NemotronModel = Join-Path $repoRoot "var\lab\vad-cpp-spike\models\Nemotron-3-Diarization.q8_0.gguf" }
if (-not $WavPath) { $WavPath = Join-Path $repoRoot "var\lab\vad-cpp-spike\vad.cpp\assets\jfk.wav" }
$exe = Join-Path $BuildDir "hex-vrc-vad-helper.exe"
if (-not (Test-Path $exe)) { throw "Helper not found: $exe (run scripts\build-vad-helper.ps1 first)" }

$script:checks = 0
function Assert-True([bool]$cond, [string]$what) {
    $script:checks++
    if (-not $cond) { throw "Assertion failed: $what" }
}

# ---------------------------------------------------------------- WAV reader
function Read-WavMono16k([string]$path) {
    $bytes = [System.IO.File]::ReadAllBytes($path)
    Assert-True ($bytes.Length -gt 44 -and [System.Text.Encoding]::ASCII.GetString($bytes, 0, 4) -eq "RIFF") "valid RIFF WAV"
    $pos = 12; $fmt = $null; $dataOffset = -1; $dataLen = 0
    while ($pos + 8 -le $bytes.Length) {
        $id = [System.Text.Encoding]::ASCII.GetString($bytes, $pos, 4)
        $size = [BitConverter]::ToInt32($bytes, $pos + 4)
        if ($id -eq "fmt ") { $fmt = $pos + 8 }
        elseif ($id -eq "data") { $dataOffset = $pos + 8; $dataLen = $size; break }
        $pos += 8 + $size + ($size % 2)
    }
    Assert-True ($fmt -ge 0 -and $dataOffset -ge 0) "WAV has fmt and data chunks"
    $audioFormat = [BitConverter]::ToUInt16($bytes, $fmt)
    $channels = [BitConverter]::ToUInt16($bytes, $fmt + 2)
    $rate = [BitConverter]::ToInt32($bytes, $fmt + 4)
    $bits = [BitConverter]::ToUInt16($bytes, $fmt + 14)
    Assert-True ($audioFormat -eq 1 -and $channels -eq 1 -and $rate -eq 16000 -and $bits -eq 16) "16 kHz mono PCM16 fixture"
    $count = [int]($dataLen / 2)
    $samples = New-Object float[] $count
    for ($i = 0; $i -lt $count; $i++) {
        $samples[$i] = [float]([BitConverter]::ToInt16($bytes, $dataOffset + $i * 2)) / 32768.0
    }
    return ,$samples
}

# ------------------------------------------------------------- protocol client
function Start-VadHelper {
    param([string]$HelperPath = $exe)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $HelperPath
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    # Launch with a clean environment (no toolchain DLL directories).
    $psi.EnvironmentVariables.Clear()
    $psi.EnvironmentVariables["SystemRoot"] = $env:SystemRoot
    $psi.EnvironmentVariables["windir"] = $env:SystemRoot
    $p = New-Object System.Diagnostics.Process
    $p.StartInfo = $psi
    [void]$p.Start()
    $errTask = $p.StandardError.ReadToEndAsync()
    return @{ Proc = $p; In = $p.StandardInput.BaseStream; Out = $p.StandardOutput.BaseStream; Err = $errTask }
}

function Write-Raw([System.IO.Stream]$s, [byte[]]$buf, [int]$offset, [int]$count) {
    $s.Write($buf, $offset, $count)
    $s.Flush()
}

function Write-Envelope([System.IO.Stream]$s, [uint16]$kind, [byte[]]$payload) {
    $hdr = New-Object byte[] 12
    [System.Text.Encoding]::ASCII.GetBytes("HXVD").CopyTo($hdr, 0)
    [BitConverter]::GetBytes([uint16]1).CopyTo($hdr, 4)
    [BitConverter]::GetBytes($kind).CopyTo($hdr, 6)
    [BitConverter]::GetBytes([uint32]$payload.Length).CopyTo($hdr, 8)
    $s.Write($hdr, 0, 12)
    if ($payload.Length -gt 0) { $s.Write($payload, 0, $payload.Length) }
    $s.Flush()
}

function Send-Json($ctx, $obj) {
    $bytes = [System.Text.Encoding]::UTF8.GetBytes(($obj | ConvertTo-Json -Compress))
    Write-Envelope $ctx.In 1 $bytes
}

function Send-RawJson($ctx, [string]$raw) {
    Write-Envelope $ctx.In 1 ([System.Text.Encoding]::UTF8.GetBytes($raw))
}

function Read-Exact([System.IO.Stream]$s, [int]$n) {
    $buf = New-Object byte[] $n
    $read = 0
    while ($read -lt $n) {
        $k = $s.Read($buf, $read, $n - $read)
        if ($k -le 0) { return $null }
        $read += $k
    }
    return ,$buf
}

function Read-Envelope($ctx) {
    $hdr = Read-Exact $ctx.Out 12
    if ($null -eq $hdr) { return $null }
    Assert-True ([System.Text.Encoding]::ASCII.GetString($hdr, 0, 4) -eq "HXVD") "response magic HXVD"
    Assert-True ([BitConverter]::ToUInt16($hdr, 4) -eq 1) "response version 1"
    $kind = [BitConverter]::ToUInt16($hdr, 6)
    $len = [BitConverter]::ToInt32($hdr, 8)
    $payload = if ($len -gt 0) { Read-Exact $ctx.Out $len } else { New-Object byte[] 0 }
    Assert-True ($null -ne $payload) "full response payload"
    return @{ Kind = $kind; Payload = $payload }
}

function Read-Json($ctx) {
    $env = Read-Envelope $ctx
    Assert-True ($null -ne $env -and $env.Kind -eq 1) "expected control envelope"
    return ([System.Text.Encoding]::UTF8.GetString($env.Payload) | ConvertFrom-Json)
}

function Send-Push($ctx, [uint32]$id, [float[]]$samples, [int]$offset, [int]$count) {
    $payload = New-Object byte[] (8 + $count * 4)
    [BitConverter]::GetBytes($id).CopyTo($payload, 0)
    [BitConverter]::GetBytes([uint32]$count).CopyTo($payload, 4)
    if ($count -gt 0) { [Buffer]::BlockCopy($samples, $offset * 4, $payload, 8, $count * 4) }
    Write-Envelope $ctx.In 2 $payload
}

function Read-PushResponse($ctx, [uint32]$expectedId) {
    $env = Read-Envelope $ctx
    if ($null -ne $env -and $env.Kind -eq 1) {
        $err = [System.Text.Encoding]::UTF8.GetString($env.Payload) | ConvertFrom-Json
        throw "Expected audio response for stream $expectedId, got error: $($err | ConvertTo-Json -Compress)"
    }
    Assert-True ($env.Kind -eq 2 -and $env.Payload.Length -ge 16) "audio push response"
    $id = [BitConverter]::ToUInt32($env.Payload, 0)
    $first = [BitConverter]::ToUInt64($env.Payload, 4)
    $n = [BitConverter]::ToUInt32($env.Payload, 12)
    Assert-True ($id -eq $expectedId) "response stream_id matches"
    Assert-True ($env.Payload.Length -eq 16 + $n * 4) "response byte length matches frame_count"
    $probs = New-Object float[] $n
    if ($n -gt 0) { [Buffer]::BlockCopy($env.Payload, 16, $probs, 0, $n * 4) }
    return @{ FirstFrame = $first; Probs = $probs }
}

function Read-StreamRun($ctx, [uint32]$id, [float[]]$audio, [int[]]$chunks) {
    $all = New-Object System.Collections.Generic.List[float]
    $pos = 0; $idx = 0; $expectedFrame = [uint64]0
    while ($pos -lt $audio.Length) {
        $len = [Math]::Min($chunks[$idx % $chunks.Length], $audio.Length - $pos)
        Send-Push $ctx $id $audio $pos $len
        $resp = Read-PushResponse $ctx $id
        Assert-True ($resp.FirstFrame -eq $expectedFrame) "frame position continuity"
        foreach ($p in $resp.Probs) { $all.Add($p) }
        $expectedFrame += [uint64]$resp.Probs.Length
        $pos += $len; $idx++
    }
    Send-Json $ctx @{ type = "flush_stream"; stream_id = $id }
    $tail = Read-PushResponse $ctx $id
    Assert-True ($tail.FirstFrame -eq $expectedFrame) "flush frame position continuity"
    foreach ($p in $tail.Probs) { $all.Add($p) }
    return ,$all.ToArray()
}

function Compare-ProbArrays([float[]]$a, [float[]]$b, [string]$label) {
    Assert-True ($a.Length -eq $b.Length) "$label frame count ($($a.Length) vs $($b.Length))"
    $maxDiff = 0.0
    for ($i = 0; $i -lt $a.Length; $i++) {
        $d = [Math]::Abs([double]$a[$i] - [double]$b[$i])
        if ($d -gt $maxDiff) { $maxDiff = $d }
    }
    Assert-True ($maxDiff -le 1e-6) "$label within 1e-6 (max diff $maxDiff)"
    Write-Host "  ${label}: $($a.Length) frames, max|diff| = $maxDiff"
}

function Stop-VadHelper($ctx, [bool]$sendShutdown) {
    if ($sendShutdown -and -not $ctx.Proc.HasExited) {
        Send-Json $ctx @{ type = "shutdown" }
        $ack = Read-Json $ctx
        Assert-True ($ack.type -eq "shutdown") "shutdown ack"
    }
    $ctx.In.Close()
    Assert-True ($ctx.Proc.WaitForExit(10000)) "helper exits promptly"
    $stderr = $ctx.Err.GetAwaiter().GetResult()
    return @{ ExitCode = $ctx.Proc.ExitCode; Stderr = $stderr }
}

function Assert-SanitizedError($err, [string]$code, [bool]$fatal) {
    Assert-True ($err.type -eq "error" -and $err.code -eq $code -and $err.fatal -eq $fatal) "error code $code (got $($err | ConvertTo-Json -Compress))"
    $msg = [string]$err.message
    Assert-True ($msg.Length -gt 0 -and $msg.Length -lt 256 -and -not $msg.Contains(":\") -and -not $msg.Contains("/")) "sanitized error message"
}

function Expect-FatalStart($modelPath, [string]$expectedCode) {
    Write-Host "  expect fatal start: $(Split-Path $modelPath -Leaf) -> $expectedCode"
    $ctx = Start-VadHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = $modelPath; threads = 2 }
    $err = Read-Json $ctx
    Assert-SanitizedError $err $expectedCode $true
    $res = Stop-VadHelper $ctx $false
    Assert-True ($res.ExitCode -eq 1) "fatal start exits 1 ($expectedCode)"
}

# ------------------------------------------------------------------ run tests
if (-not $SkipNativeTests) {
    $ctest = (Get-Command ctest.exe -ErrorAction Stop).Source
    & $ctest --test-dir $BuildDir --output-on-failure
    if ($LASTEXITCODE -ne 0) { throw "ctest failed" }
}

$jfk = Read-WavMono16k $WavPath
$peer = New-Object float[] $jfk.Length
for ($i = 0; $i -lt $peer.Length; $i++) { $peer[$i] = [float](0.2 * [Math]::Sin(2.0 * [Math]::PI * 440.0 * $i / 16000.0)) }
$hopChunks = @(137, 999, 320, 1501, 64, 2048, 333)

foreach ($case in @(
    @{ File = "silero-v6.2-f32.gguf"; Hop = 512; Warmup = 0 },
    @{ File = "firered-stream-vad-f32.gguf"; Hop = 160; Warmup = 240 }
)) {
    $model = Join-Path $ModelDir $case.File
    Assert-True (Test-Path $model) "model exists: $model"
    Write-Host "Testing $($case.File)..."
    $ctx = Start-VadHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = $model; device = "cpu"; threads = 4 }
    $ready = Read-Json $ctx
    Assert-True ($ready.type -eq "ready" -and $ready.protocol -eq 1) "ready handshake"
    Assert-True ($ready.sample_rate -eq 16000 -and $ready.hop_samples -eq $case.Hop -and $ready.frame_samples -eq $case.Hop) "hop metadata"
    Assert-True ($ready.warmup_samples -eq $case.Warmup -and $ready.max_lookahead_samples -eq 0) "causal metadata"
    Assert-True ($ready.output_kind -eq "speech" -and $ready.output_count -eq 1) "speech output metadata"

    Send-Json $ctx @{ type = "create_stream"; stream_id = 1 }
    Assert-True ((Read-Json $ctx).type -eq "stream_created") "stream 1 created"
    Send-Json $ctx @{ type = "create_stream"; stream_id = 2 }
    Assert-True ((Read-Json $ctx).type -eq "stream_created") "stream 2 created"

    # Duplicate stream creation is a bounded non-fatal error.
    Send-Json $ctx @{ type = "create_stream"; stream_id = 1 }
    Assert-SanitizedError (Read-Json $ctx) "stream_exists" $false

    # Interleave self (exact 512-sample hops) and peer (arbitrary chunks).
    $selfProbs = New-Object System.Collections.Generic.List[float]
    $peerProbs = New-Object System.Collections.Generic.List[float]
    $posA = 0; $posB = 0; $idxB = 0
    $frameA = [uint64]0; $frameB = [uint64]0
    while ($posA -lt $jfk.Length -or $posB -lt $peer.Length) {
        if ($posA -lt $jfk.Length) {
            $lenA = [Math]::Min(512, $jfk.Length - $posA)
            Send-Push $ctx 1 $jfk $posA $lenA
            $rA = Read-PushResponse $ctx 1
            Assert-True ($rA.FirstFrame -eq $frameA) "self frame position"
            foreach ($p in $rA.Probs) { $selfProbs.Add($p) }
            $frameA += [uint64]$rA.Probs.Length
            $posA += $lenA
        }
        if ($posB -lt $peer.Length) {
            $lenB = [Math]::Min($hopChunks[$idxB % $hopChunks.Length], $peer.Length - $posB)
            Send-Push $ctx 2 $peer $posB $lenB
            $rB = Read-PushResponse $ctx 2
            Assert-True ($rB.FirstFrame -eq $frameB) "peer frame position"
            foreach ($p in $rB.Probs) { $peerProbs.Add($p) }
            $frameB += [uint64]$rB.Probs.Length
            $posB += $lenB; $idxB++
        }
    }
    Send-Json $ctx @{ type = "flush_stream"; stream_id = 1 }
    $tailA = Read-PushResponse $ctx 1
    foreach ($p in $tailA.Probs) { $selfProbs.Add($p) }
    Send-Json $ctx @{ type = "flush_stream"; stream_id = 2 }
    $tailB = Read-PushResponse $ctx 2
    foreach ($p in $tailB.Probs) { $peerProbs.Add($p) }
    $selfInter = $selfProbs.ToArray()
    $peerInter = $peerProbs.ToArray()
    $effective = $jfk.Length - [int]$ready.warmup_samples
    $expectedFrames = [int][Math]::Floor($effective / $case.Hop) + $(if (($effective % $case.Hop) -ne 0) { 1 } else { 0 })
    Assert-True ($selfInter.Length -eq $expectedFrames) "self frame count includes flush (got $($selfInter.Length), want $expectedFrames)"
    Assert-True ($peerInter.Length -eq $expectedFrames) "peer frame count includes flush (got $($peerInter.Length), want $expectedFrames)"

    # Malformed / non-finite pushes must not advance stream state.
    $nanPayload = New-Object byte[] (8 + 4)
    [BitConverter]::GetBytes([uint32]1).CopyTo($nanPayload, 0)
    [BitConverter]::GetBytes([uint32]1).CopyTo($nanPayload, 4)
    [BitConverter]::GetBytes([float]::NaN).CopyTo($nanPayload, 8)
    Write-Envelope $ctx.In 2 $nanPayload
    Assert-SanitizedError (Read-Json $ctx) "non_finite_pcm" $false
    $infPayload = New-Object byte[] (8 + 8)
    [BitConverter]::GetBytes([uint32]1).CopyTo($infPayload, 0)
    [BitConverter]::GetBytes([uint32]2).CopyTo($infPayload, 4)
    [BitConverter]::GetBytes([float]::PositiveInfinity).CopyTo($infPayload, 8)
    [BitConverter]::GetBytes([float]::NegativeInfinity).CopyTo($infPayload, 12)
    Write-Envelope $ctx.In 2 $infPayload
    Assert-SanitizedError (Read-Json $ctx) "non_finite_pcm" $false

    $shortPayload = New-Object byte[] (8 + 4)
    [BitConverter]::GetBytes([uint32]1).CopyTo($shortPayload, 0)
    [BitConverter]::GetBytes([uint32]2).CopyTo($shortPayload, 4)
    Write-Envelope $ctx.In 2 $shortPayload
    Assert-SanitizedError (Read-Json $ctx) "invalid_frame" $false

    Send-Push $ctx 99 $jfk 0 512
    Assert-SanitizedError (Read-Json $ctx) "unknown_stream" $false
    Send-RawJson $ctx "{not json"
    Assert-SanitizedError (Read-Json $ctx) "invalid_json" $false
    Send-Json $ctx @{ type = "no_such_command" }
    Assert-SanitizedError (Read-Json $ctx) "unknown_command" $false

    # Reset restores stream 1 to its initial state and frame numbering.
    Send-Json $ctx @{ type = "reset_stream"; stream_id = 1 }
    $resetAck = Read-Json $ctx
    Assert-True ($resetAck.type -eq "stream_reset" -and $resetAck.stream_id -eq 1) "reset ack"
    $resetProbs = New-Object System.Collections.Generic.List[float]
    $pos = 0; $expectedFrame = [uint64]0
    while ($pos -lt 8192) {
        Send-Push $ctx 1 $jfk $pos 512
        $rr = Read-PushResponse $ctx 1
        Assert-True ($rr.FirstFrame -eq $expectedFrame) "post-reset frame numbering"
        foreach ($p in $rr.Probs) { $resetProbs.Add($p) }
        $expectedFrame += [uint64]$rr.Probs.Length
        $pos += 512
    }
    $expectedReset = $selfInter[0..15]
    for ($i = 0; $i -lt 16; $i++) {
        Assert-True ($resetProbs[$i] -eq $expectedReset[$i]) "post-reset probability $i matches"
    }

    # Closing stream 1 leaves stream 2 usable.
    Send-Json $ctx @{ type = "close_stream"; stream_id = 1 }
    Assert-True ((Read-Json $ctx).type -eq "stream_closed") "close stream 1"
    Send-Push $ctx 1 $jfk 0 512
    Assert-SanitizedError (Read-Json $ctx) "unknown_stream" $false
    Send-Push $ctx 2 $peer 0 320
    $afterClose = Read-PushResponse $ctx 2
    Assert-True ($afterClose.FirstFrame -eq ($frameB + 1)) "peer continues after self close"

    $res = Stop-VadHelper $ctx $true
    Assert-True ($res.ExitCode -eq 0) "clean shutdown exit 0"

    # Isolated runs in one-hop and arbitrary-chunk modes must match interleaved.
    foreach ($mode in @(@{ Name = "isolated exact-hop"; Chunks = @($case.Hop) }, @{ Name = "isolated arbitrary-chunk"; Chunks = $hopChunks })) {
        $iso = Start-VadHelper
        Send-Json $iso @{ type = "start"; protocol = 1; model = $model; threads = 4 }
        [void](Read-Json $iso)
        Send-Json $iso @{ type = "create_stream"; stream_id = 7 }
        [void](Read-Json $iso)
        $got = Read-StreamRun $iso 7 $jfk $mode.Chunks
        Compare-ProbArrays $selfInter $got "$($case.File) $($mode.Name)"
        $isoRes = Stop-VadHelper $iso $true
        Assert-True ($isoRes.ExitCode -eq 0) "isolated shutdown exit 0"
    }
    $isoPeer = Start-VadHelper
    Send-Json $isoPeer @{ type = "start"; protocol = 1; model = $model; threads = 4 }
    [void](Read-Json $isoPeer)
    Send-Json $isoPeer @{ type = "create_stream"; stream_id = 1 }
    [void](Read-Json $isoPeer)
    $gotPeer = Read-StreamRun $isoPeer 1 $peer $hopChunks
    Compare-ProbArrays $peerInter $gotPeer "$($case.File) isolated peer"
    [void](Stop-VadHelper $isoPeer $true)
}

# ------------------------------------------------------- unsupported models
Expect-FatalStart (Join-Path $ModelDir "smart-turn-v3.2-f32.gguf") "unsupported_output"
Expect-FatalStart (Join-Path $ModelDir "firered-vad-f32.gguf") "non_causal_model"
if (Test-Path $NemotronModel) { Expect-FatalStart $NemotronModel "unsupported_output" }
Expect-FatalStart (Join-Path $ModelDir "missing-model.gguf") "model_load_failed"

# ------------------------------------------------------- framing / EOF edges
Write-Host "Testing framing errors, EOF, and clean-environment launches..."
foreach ($edge in @(
    @{ Name = "bad magic"; Bytes = ([byte[]](0x58,0x58,0x58,0x58,1,0,1,0,0,0,0,0)); Code = "bad_magic" },
    @{ Name = "bad version"; Bytes = ([byte[]](0x48,0x58,0x56,0x44,2,0,1,0,0,0,0,0)); Code = "unsupported_version" },
    @{ Name = "oversized audio"; Bytes = ([byte[]](0x48,0x58,0x56,0x44,1,0,2,0,0x09,0x00,0x04,0x00)); Code = "payload_too_large" }
)) {
    Write-Host "  framing case: $($edge.Name)"
    $ctx = Start-VadHelper
    Write-Raw $ctx.In $edge.Bytes 0 $edge.Bytes.Length
    $ctx.In.Close()
    Assert-SanitizedError (Read-Json $ctx) $edge.Code $true
    $res = Stop-VadHelper $ctx $false
    Assert-True ($res.ExitCode -eq 2) "fatal framing exits 2 ($($edge.Name))"
}
& {
    Write-Host "  framing case: truncated header"
    $ctx = Start-VadHelper
    $partial = [byte[]](0x48, 0x58, 0x56, 0x44, 1)
    Write-Raw $ctx.In $partial 0 $partial.Length
    $ctx.In.Close()
    Assert-SanitizedError (Read-Json $ctx) "truncated_header" $true
    $res = Stop-VadHelper $ctx $false
    Assert-True ($res.ExitCode -eq 2) "truncated header exit 2"
}
& {
    Write-Host "  framing case: truncated payload"
    $ctx = Start-VadHelper
    $hdr = [byte[]](0x48, 0x58, 0x56, 0x44, 1, 0, 1, 0, 20, 0, 0, 0, 0x7b)
    Write-Raw $ctx.In $hdr 0 $hdr.Length
    $ctx.In.Close()
    Assert-SanitizedError (Read-Json $ctx) "truncated_payload" $true
    $res = Stop-VadHelper $ctx $false
    Assert-True ($res.ExitCode -eq 2) "truncated payload exit 2"
}
& {
    Write-Host "  framing case: clean EOF after start"
    # Clean EOF right after start (no explicit shutdown) exits 0.
    $ctx = Start-VadHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = (Join-Path $ModelDir "silero-v6.2-f32.gguf"); threads = 2 }
    [void](Read-Json $ctx)
    $res = Stop-VadHelper $ctx $false
    Assert-True ($res.ExitCode -eq 0) "clean EOF exit 0"
}

# ------------------------------------------------ device enumeration & Vulkan
Write-Host "Testing list_devices, Vulkan selection, and CPU degradation without ggml-vulkan.dll..."
$ctx = Start-VadHelper
Send-Json $ctx @{ type = "list_devices" }
$devReply = Read-Json $ctx
Assert-True ($devReply.type -eq "devices" -and $devReply.protocol -eq 1) "list_devices reply"
$cpuDevices = @($devReply.devices | Where-Object { $_.device_type -eq "cpu" })
Assert-True ($cpuDevices.Count -ge 1) "list_devices reports at least one CPU device"
$vulkanDevices = @($devReply.devices | Where-Object { $_.backend -eq "Vulkan" })
foreach ($vd in $vulkanDevices) {
    Assert-True ($vd.name.StartsWith("Vulkan") -and -not [string]::IsNullOrEmpty($vd.description)) "Vulkan device metadata"
}
$res = Stop-VadHelper $ctx $true
Assert-True ($res.ExitCode -eq 0) "list_devices clean shutdown"

if ($vulkanDevices.Count -eq 0) {
    Write-Host "  no Vulkan ICD on this host: expecting explicit vulkan_unavailable / unknown_device"
    $ctx = Start-VadHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = (Join-Path $ModelDir "firered-stream-vad-f32.gguf"); device = "vulkan" }
    Assert-SanitizedError (Read-Json $ctx) "vulkan_unavailable" $true
    $res = Stop-VadHelper $ctx $false
    Assert-True ($res.ExitCode -eq 1) "Vulkan without ICD exits 1"
    $ctx = Start-VadHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = (Join-Path $ModelDir "firered-stream-vad-f32.gguf"); device = "vulkan"; device_id = "0000:ff:00.0" }
    Assert-SanitizedError (Read-Json $ctx) "unknown_device" $true
    $res = Stop-VadHelper $ctx $false
    Assert-True ($res.ExitCode -eq 1) "missing Vulkan PCI id exits 1"
} else {
    $ctx = Start-VadHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = (Join-Path $ModelDir "firered-stream-vad-f32.gguf"); device = "vulkan"; threads = 2 }
    $ready = Read-Json $ctx
    Assert-True ($ready.type -eq "ready" -and $ready.device.StartsWith("Vulkan")) "auto Vulkan selects a real Vulkan device"
    $res = Stop-VadHelper $ctx $true
    Assert-True ($res.ExitCode -eq 0) "Vulkan model clean shutdown"
}

# Remove ggml-vulkan.dll on an isolated copy: CPU inference must keep working.
$noVkDir = Join-Path $BuildDir "no-vulkan-test"
if (Test-Path $noVkDir) { Remove-Item -Recurse -Force $noVkDir }
New-Item -ItemType Directory -Force -Path $noVkDir | Out-Null
foreach ($file in @("hex-vrc-vad-helper.exe", "ggml.dll", "ggml-base.dll", "ggml-cpu.dll")) {
    Copy-Item -LiteralPath (Join-Path $BuildDir $file) -Destination $noVkDir
}
$noVkExe = Join-Path $noVkDir "hex-vrc-vad-helper.exe"
$ctx = Start-VadHelper -HelperPath $noVkExe
Send-Json $ctx @{ type = "list_devices" }
$devReply = Read-Json $ctx
Assert-True (@($devReply.devices | Where-Object { $_.backend -eq "Vulkan" }).Count -eq 0) "no Vulkan devices after module removal"
Send-Json $ctx @{ type = "start"; protocol = 1; model = (Join-Path $ModelDir "firered-stream-vad-f32.gguf"); device = "cpu"; threads = 2 }
$ready = Read-Json $ctx
Assert-True ($ready.type -eq "ready" -and $ready.device -eq "cpu" -and $ready.hop_samples -eq 160) "CPU loads after Vulkan module removal"
Send-Json $ctx @{ type = "create_stream"; stream_id = 1 }
[void](Read-Json $ctx)
$probs = Read-StreamRun $ctx 1 $jfk @(512, 137, 999)
Assert-True ($probs.Count -gt 100 -and ($probs | Measure-Object -Maximum).Maximum -gt 0.5) "CPU scores speech after Vulkan module removal"
Send-Json $ctx @{ type = "start"; protocol = 1; model = (Join-Path $ModelDir "firered-stream-vad-f32.gguf"); device = "vulkan" }
Assert-SanitizedError (Read-Json $ctx) "already_started" $false
$res = Stop-VadHelper $ctx $true
Assert-True ($res.ExitCode -eq 0) "CPU-only degraded helper clean shutdown"
Remove-Item -Recurse -Force $noVkDir

Write-Host "PASS: $script:checks checks passed"
