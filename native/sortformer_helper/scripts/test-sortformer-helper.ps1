#Requires -Version 5.1
[CmdletBinding()]
param(
    [string]$BuildDir = "",
    [string]$ModelDir = "",
    [string]$NemotronModel = "",
    [string]$WavPath = "",
    [string]$FixtureDir = "",
    [switch]$SkipNativeTests
)
$ErrorActionPreference = "Stop"

$helperDir = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$repoRoot = (Resolve-Path (Join-Path $helperDir "..\..")).Path
$workspaceRoot = Split-Path -Parent $repoRoot
if (-not $BuildDir) { $BuildDir = Join-Path $helperDir "build" }
$BuildDir = [System.IO.Path]::GetFullPath($BuildDir)
if (-not $ModelDir) { $ModelDir = Join-Path $workspaceRoot "hex-vrc\var\lab\vad-artifact-research\converted" }
if (-not $NemotronModel) { $NemotronModel = Join-Path $workspaceRoot "hex-vrc\var\lab\vad-cpp-spike\models\Nemotron-3-Diarization.q8_0.gguf" }
if (-not $WavPath) { $WavPath = Join-Path $workspaceRoot "prototype-1-vendors\vad.cpp\assets\jfk.wav" }
if (-not $FixtureDir) { $FixtureDir = Join-Path $BuildDir "test-fixtures" }
$exe = Join-Path $BuildDir "prototype-1-sortformer-helper.exe"
if (-not (Test-Path $exe)) { throw "Helper not found: $exe (run build-sortformer-helper.ps1 first)" }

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

# ---------------------------------------------------- two-speaker fixture builder
# Builds an 18 s 16 kHz mono fixture with real male speech (Speaker A, JFK),
# a distinct synthesized voice (Speaker B), a deliberate 4 s overlap region,
# and a final return of Speaker A to verify Arrival-Order Speaker Cache stability.
function New-MultiSpeakerFixture([string]$dir) {
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $fixtureWavPath = Join-Path $dir "multi-speaker-overlap.wav"
    $sr = 16000
    $total = 18 * $sr
    $mix = New-Object float[] $total
    $jfk = Read-WavMono16k $WavPath

    # Speaker A: JFK real speech (1.0-5.0 s, 9.5-13.5 s overlap, 14.0-17.5 s return)
    $segLen = 4 * $sr
    for ($i = 0; $i -lt $segLen; $i++) {
        $s = 0.75 * $jfk[$i]
        $mix[16000 + $i] += $s
        $mix[152000 + $i] += $s
    }
    for ($i = 0; $i -lt (3.5 * $sr); $i++) {
        $mix[224000 + $i] += 0.75 * $jfk[$i]
    }

    # Speaker B: prefer a distinct Windows SAPI voice; otherwise fall back to a
    # pitch-raised + time-shifted speech mix so the test stays deterministic.
    $bStart = 5.5 * $sr
    $bLen = 3.5 * $sr
    $bBuf = New-Object float[] $bLen
    $usedVoice = $null
    try {
        Add-Type -AssemblyName System.Speech -ErrorAction Stop
        $synth = New-Object System.Speech.Synthesis.SpeechSynthesizer
        $voice = $synth.GetInstalledVoices() | Where-Object { $_.Enabled -and $_.VoiceInfo.Name -eq "Microsoft Zira Desktop" } |
            Select-Object -First 1
        if ($null -eq $voice) {
            $voice = $synth.GetInstalledVoices() | Where-Object { $_.Enabled -and $_.VoiceInfo.Gender -eq "Female" } |
                Select-Object -First 1
        }
        if ($null -ne $voice) {
            $synth.SelectVoice($voice.VoiceInfo.Name)
            $synth.Rate = -2
            $ms = New-Object System.IO.MemoryStream
            $synth.SetOutputToWaveStream($ms)
            $synth.Speak("The quarterly engineering review starts with the audio pipeline latency measurements and speaker attribution results. We compare the arrival ordered speaker cache against the reference recording.")
            $synth.SetOutputToNull()
            $raw = $ms.ToArray()
            $ms.Dispose()
            # Parse the RIFF data chunk and resample linearly from SAPI's 22050 Hz to 16 kHz.
            $pos = 12; $dOff = -1; $dLen = 0
            while ($pos + 8 -le $raw.Length) {
                $id = [System.Text.Encoding]::ASCII.GetString($raw, $pos, 4)
                $sz = [BitConverter]::ToInt32($raw, $pos + 4)
                if ($id -eq "data") { $dOff = $pos + 8; $dLen = $sz; break }
                $pos += 8 + $sz + ($sz % 2)
            }
            $srcRate = [BitConverter]::ToInt32($raw, 24)
            $srcBits = [BitConverter]::ToUInt16($raw, 34)
            if ($dOff -ge 0 -and $dLen -ge 4 -and $srcBits -eq 16) {
                $srcCount = [int]($dLen / 2)
                $dstCount = [int][Math]::Floor($srcCount * 16000.0 / $srcRate)
                $n = [Math]::Min($bLen, $dstCount)
                for ($i = 0; $i -lt $n; $i++) {
                    $srcPos = $i * ($srcRate / 16000.0)
                    $i0 = [int][Math]::Floor($srcPos)
                    $i1 = [Math]::Min($srcCount - 1, $i0 + 1)
                    $frac = $srcPos - $i0
                    $s0 = [BitConverter]::ToInt16($raw, $dOff + $i0 * 2)
                    $s1 = [BitConverter]::ToInt16($raw, $dOff + $i1 * 2)
                    $bBuf[$i] = 0.85 * (($s0 * (1.0 - $frac) + $s1 * $frac) / 32768.0)
                }
                $usedVoice = $voice.VoiceInfo.Name
            }
            $synth.Dispose()
        }
    } catch {
        $usedVoice = $null
    }
    if ($null -eq $usedVoice) {
        # Deterministic fallback: non-linearly warped JFK speech (2.0x playback
        # speed raises pitch by one octave, changing the spectral envelope).
        for ($i = 0; $i -lt $bLen; $i++) {
            $idx = [int](($i * 2) % ($jfk.Length - 1))
            $bBuf[$i] = 0.8 * $jfk[$idx]
        }
        $usedVoice = "warped-jfk-fallback"
    }
    # Place B in 5.5-9.0 s, 9.5-13.5 s (overlap with A), and keep silent at 14.0-17.5 s.
    for ($i = 0; $i -lt $bLen; $i++) {
        $mix[88000 + $i] += $bBuf[$i]
        $mix[152000 + $i] += $bBuf[$i]
    }
    # Scale to prevent clipping while preserving relative levels.
    $peak = 0.0
    foreach ($v in $mix) { if ([Math]::Abs($v) -gt $peak) { $peak = [Math]::Abs($v) } }
    $gain = if ($peak -gt 0.95) { 0.95 / $peak } else { 1.0 }
    $pcm = New-Object byte[] ($total * 2)
    for ($i = 0; $i -lt $total; $i++) {
        $v = [int][Math]::Round($mix[$i] * $gain * 32767.0)
        [BitConverter]::GetBytes([int16]$v).CopyTo($pcm, $i * 2)
    }
    $hdr = New-Object byte[] 44
    [System.Text.Encoding]::ASCII.GetBytes("RIFF").CopyTo($hdr, 0)
    [BitConverter]::GetBytes([uint32](36 + $pcm.Length)).CopyTo($hdr, 4)
    [System.Text.Encoding]::ASCII.GetBytes("WAVEfmt ").CopyTo($hdr, 8)
    [BitConverter]::GetBytes([uint32]16).CopyTo($hdr, 16)
    [BitConverter]::GetBytes([uint16]1).CopyTo($hdr, 20)
    [BitConverter]::GetBytes([uint16]1).CopyTo($hdr, 22)
    [BitConverter]::GetBytes([uint32]$sr).CopyTo($hdr, 24)
    [BitConverter]::GetBytes([uint32]($sr * 2)).CopyTo($hdr, 28)
    [BitConverter]::GetBytes([uint16]2).CopyTo($hdr, 32)
    [BitConverter]::GetBytes([uint16]16).CopyTo($hdr, 34)
    [System.Text.Encoding]::ASCII.GetBytes("data").CopyTo($hdr, 36)
    [BitConverter]::GetBytes([uint32]$pcm.Length).CopyTo($hdr, 40)
    [System.IO.File]::WriteAllBytes($fixtureWavPath, $hdr + $pcm)
    return @{ Path = $fixtureWavPath; Voice = $usedVoice; Peak = $peak * $gain }
}

# ------------------------------------------------------------- protocol client
function Start-SortformerHelper {
    param([string]$HelperPath = $exe)
    $psi = New-Object System.Diagnostics.ProcessStartInfo
    $psi.FileName = $HelperPath
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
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
    [System.Text.Encoding]::ASCII.GetBytes("HXSD").CopyTo($hdr, 0)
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
    Assert-True ([System.Text.Encoding]::ASCII.GetString($hdr, 0, 4) -eq "HXSD") "response magic HXSD"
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
    Assert-True ($env.Kind -eq 2 -and $env.Payload.Length -ge 32) "audio push response"
    $id = [BitConverter]::ToUInt32($env.Payload, 0)
    $first = [BitConverter]::ToUInt64($env.Payload, 4)
    $n = [BitConverter]::ToUInt32($env.Payload, 12)
    $nOut = [BitConverter]::ToUInt32($env.Payload, 16)
    $endSample = [BitConverter]::ToUInt64($env.Payload, 20)
    $buffered = [BitConverter]::ToUInt32($env.Payload, 28)
    Assert-True ($id -eq $expectedId) "response stream_id matches"
    Assert-True ($nOut -eq 8) "response output_count is 8"
    Assert-True ($endSample -eq (($first + 1) * 160)) "response first_frame_end_sample matches 10 ms hop"
    Assert-True ($env.Payload.Length -eq 32 + $n * $nOut * 4) "response byte length matches frame_count * output_count"
    $probs = New-Object float[] ($n * $nOut)
    if ($n -gt 0) { [Buffer]::BlockCopy($env.Payload, 32, $probs, 0, $n * $nOut * 4) }
    return @{ FirstFrame = $first; FrameCount = $n; OutputCount = $nOut; EndSample = $endSample; Buffered = $buffered; Probs = $probs }
}

function Read-StreamRun($ctx, [uint32]$id, [float[]]$audio, [int[]]$chunks) {
    $all = New-Object System.Collections.Generic.List[float]
    $pos = 0; $idx = 0; $expectedFrame = [uint64]0
    while ($pos -lt $audio.Length) {
        $len = [Math]::Min($chunks[$idx % $chunks.Length], $audio.Length - $pos)
        Send-Push $ctx $id $audio $pos $len
        $resp = Read-PushResponse $ctx $id
        Assert-True ($resp.FirstFrame -eq $expectedFrame) "frame position continuity"
        Assert-True ($resp.Buffered -le 16640 + 1280) "buffered samples bounded by chunk + lookahead"
        for ($k = 0; $k -lt $resp.Probs.Length; $k++) { $all.Add($resp.Probs[$k]) }
        $expectedFrame += [uint64]$resp.FrameCount
        $pos += $len; $idx++
    }
    Send-Json $ctx @{ type = "flush_stream"; stream_id = $id }
    $tail = Read-PushResponse $ctx $id
    Assert-True ($tail.FirstFrame -eq $expectedFrame) "flush frame position continuity"
    for ($k = 0; $k -lt $tail.Probs.Length; $k++) { $all.Add($tail.Probs[$k]) }
    return ,$all.ToArray()
}

function Compare-ProbArrays([float[]]$a, [float[]]$b, [string]$label) {
    Assert-True ($a.Length -eq $b.Length) "$label value count ($($a.Length) vs $($b.Length))"
    $maxDiff = 0.0
    for ($i = 0; $i -lt $a.Length; $i++) {
        $d = [Math]::Abs([double]$a[$i] - [double]$b[$i])
        if ($d -gt $maxDiff) { $maxDiff = $d }
    }
    Assert-True ($maxDiff -le 1e-6) "$label within 1e-6 (max diff $maxDiff)"
    Write-Host "  ${label}: $($a.Length / 8) frames x 8 speakers, max|diff| = $maxDiff"
}

function Stop-SortformerHelper($ctx, [bool]$sendShutdown) {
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
    $ctx = Start-SortformerHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = $modelPath; threads = 4 }
    $err = Read-Json $ctx
    Assert-SanitizedError $err $expectedCode $true
    $res = Stop-SortformerHelper $ctx $false
    Assert-True ($res.ExitCode -eq 1) "fatal start exits 1 ($expectedCode)"
}

function Start-Nemotron($modelPath, $slice = 0, $lookahead = -1) {
    $ctx = Start-SortformerHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = $modelPath; device = "cpu"; threads = 4;
                      slice_samples = $slice; lookahead_samples = $lookahead }
    $ready = Read-Json $ctx
    Assert-True ($ready.type -eq "ready" -and $ready.protocol -eq 1) "ready handshake"
    return @{ Ctx = $ctx; Ready = $ready }
}

$script:inv = [System.Globalization.CultureInfo]::InvariantCulture
function Summarize-Frames([float[]]$probs, [int]$hopFrames = 100) {
    $frames = [int]($probs.Length / 8)
    $lines = @()
    for ($start = 0; $start -lt $frames; $start += $hopFrames) {
        $end = [Math]::Min($frames, $start + $hopFrames)
        $maxP = New-Object float[] 8
        $sumP = New-Object float[] 8
        for ($f = $start; $f -lt $end; $f++) {
            for ($s = 0; $s -lt 8; $s++) {
                $v = $probs[$f * 8 + $s]
                $sumP[$s] += $v
                if ($v -gt $maxP[$s]) { $maxP[$s] = $v }
            }
        }
        $n = $end - $start
        $parts = for ($s = 0; $s -lt 3; $s++) { [System.String]::Format($script:inv, "{0:N3}/{1:N3}", @(($sumP[$s] / $n), $maxP[$s])) }
        $lines += [System.String]::Format($script:inv, "  {0,5:N1}-{1,5:N1}s  spk0..2 mean/max: {2}", @(($start / 100.0), ($end / 100.0), ($parts -join "  ")))
    }
    return $lines
}

# ------------------------------------------------------------------ run tests
$artifact = Get-Item $NemotronModel
$hash = (Get-FileHash -Algorithm SHA256 $NemotronModel).Hash.ToLowerInvariant()
Assert-True ($artifact.Length -eq 107012128) "Nemotron Q8_0 artifact byte size"
Assert-True ($hash -eq "08456d9e22cd9a323c0364d98375f3746d6e68507ebb705cd46438c534c7a3a1") "Nemotron Q8_0 artifact SHA-256"

if (-not $SkipNativeTests) {
    $ctest = (Get-Command ctest.exe -ErrorAction Stop).Source
    & $ctest --test-dir $BuildDir --output-on-failure
    if ($LASTEXITCODE -ne 0) { throw "ctest failed" }
}

Write-Host "Building real two-speaker fixture (real JFK speech + distinct voice + overlap)..."
$fixture = New-MultiSpeakerFixture $FixtureDir
$meeting = Read-WavMono16k $fixture.Path
$jfk = Read-WavMono16k $WavPath
Write-Host "  fixture: $($fixture.Path) (Speaker B: $($fixture.Voice), samples: $($meeting.Length), peak: $($fixture.Peak))"

# ------------------------------------------------------- unsupported models
Write-Host "Testing model gating (speech VAD, smart-turn, non-causal FireRed, missing)..."
Expect-FatalStart (Join-Path $ModelDir "silero-v6.2-f32.gguf") "unsupported_output"
Expect-FatalStart (Join-Path $ModelDir "firered-stream-vad-f32.gguf") "unsupported_output"
Expect-FatalStart (Join-Path $ModelDir "smart-turn-v3.2-f32.gguf") "unsupported_output"
Expect-FatalStart (Join-Path $ModelDir "firered-vad-f32.gguf") "unsupported_output"
Expect-FatalStart (Join-Path $ModelDir "missing-model.gguf") "model_load_failed"

# --------------------------------------- streaming metadata presets (CPU only)
Write-Host "Testing Sortformer streaming presets and chunked metadata..."
foreach ($preset in @(
    @{ Slice = 0;    Lookahead = -1; WantSlice = 11520; WantLa = 5120; WantLat = 16640 },
    @{ Slice = 7680; Lookahead = -1; WantSlice = 7680;  WantLa = 2560; WantLat = 10240 },
    @{ Slice = 3840; Lookahead = -1; WantSlice = 3840;  WantLa = 1280; WantLat = 5120 }
)) {
    $r = Start-Nemotron $NemotronModel $preset.Slice $preset.Lookahead
    $ready = $r.Ready
    Assert-True ($ready.arch -eq "sortformer" -and $ready.device -eq "cpu") "arch and CPU device"
    Assert-True ($ready.sample_rate -eq 16000 -and $ready.hop_samples -eq 160 -and $ready.warmup_samples -eq 0) "10 ms hop, zero warmup"
    Assert-True ($ready.output_kind -eq "speakers" -and $ready.output_count -eq 8 -and $ready.max_speakers -eq 8) "8-speaker output metadata"
    Assert-True ($ready.max_lookahead_samples -eq 51200) "model max lookahead metadata (3.2 s)"
    Assert-True ($ready.slice_samples -eq $preset.WantSlice -and $ready.lookahead_samples -eq $preset.WantLa -and
                 $ready.input_buffer_latency_samples -eq $preset.WantLat) "resolved preset $($preset.WantSlice)/$($preset.WantLa)"
    Send-Json $r.Ctx @{ type = "create_stream"; stream_id = 1 }
    [void](Read-Json $r.Ctx)
    # First frame is not emitted before chunk + lookahead audio is available.
    Send-Push $r.Ctx 1 $jfk 0 ($preset.WantLat - 1)
    $early = Read-PushResponse $r.Ctx 1
    Assert-True ($early.FrameCount -eq 0) "no output before input buffer latency"
    $res = Stop-SortformerHelper $r.Ctx $true
    Assert-True ($res.ExitCode -eq 0) "preset clean shutdown"
}

# --------------------------------- real multi-speaker run + independent streams
Write-Host "Running real two-speaker fixture with interleaved independent stream IDs..."
$sw = [System.Diagnostics.Stopwatch]::StartNew()
$main = Start-Nemotron $NemotronModel
$ctx = $main.Ctx
Send-Json $ctx @{ type = "create_stream"; stream_id = 1 }
Assert-True ((Read-Json $ctx).type -eq "stream_created") "stream 1 created"
Send-Json $ctx @{ type = "create_stream"; stream_id = 2 }
Assert-True ((Read-Json $ctx).type -eq "stream_created") "stream 2 created"
Send-Json $ctx @{ type = "create_stream"; stream_id = 1 }
Assert-SanitizedError (Read-Json $ctx) "stream_exists" $false

# Before flush: query mid-stream segments after pushing up to 13.5 s.
$chunks = @(137, 999, 320, 1501, 64, 2048, 333)
$probs1 = New-Object System.Collections.Generic.List[float]
$probs2 = New-Object System.Collections.Generic.List[float]
$posA = 0; $posB = 0; $idxB = 0
$frameA = [uint64]0; $frameB = [uint64]0
$peer = New-Object float[] $jfk.Length
for ($i = 0; $i -lt $peer.Length; $i++) { $peer[$i] = [float](0.15 * [Math]::Sin(2.0 * [Math]::PI * 330.0 * $i / 16000.0)) }
$maxBuffered = 0

$partial = $meeting[0..215999] # 13.5 s: turns + 4 s overlap, not yet flushed
while ($posA -lt $partial.Length -or $posB -lt $peer.Length) {
    if ($posA -lt $partial.Length) {
        $lenA = [Math]::Min(160, $partial.Length - $posA)
        Send-Push $ctx 1 $partial $posA $lenA
        $rA = Read-PushResponse $ctx 1
        Assert-True ($rA.FirstFrame -eq $frameA) "stream 1 exact-hop frame position"
        if ($rA.Buffered -gt $maxBuffered) { $maxBuffered = $rA.Buffered }
        for ($k = 0; $k -lt $rA.Probs.Length; $k++) { $probs1.Add($rA.Probs[$k]) }
        $frameA += [uint64]$rA.FrameCount
        $posA += $lenA
    }
    if ($posB -lt $peer.Length) {
        $lenB = [Math]::Min($chunks[$idxB % $chunks.Length], $peer.Length - $posB)
        Send-Push $ctx 2 $peer $posB $lenB
        $rB = Read-PushResponse $ctx 2
        Assert-True ($rB.FirstFrame -eq $frameB) "stream 2 arbitrary-chunk frame position (got $($rB.FirstFrame), want $frameB)"
        for ($k = 0; $k -lt $rB.Probs.Length; $k++) { $probs2.Add($rB.Probs[$k]) }
        $frameB += [uint64]$rB.FrameCount
        $posB += $lenB; $idxB++
    }
}
Send-Json $ctx @{ type = "get_segments"; stream_id = 1 }
$midSeg = Read-Json $ctx
Assert-True ($midSeg.type -eq "segments" -and $midSeg.flushed -eq $false) "mid-stream segments before flush"
Assert-True (@($midSeg.segments | Where-Object { $_.final -eq $false }).Count -ge 1) "trailing open segment marked final=false"

# Malformed / non-finite pushes must not advance stream state.
$nanPayload = New-Object byte[] (8 + 4)
[BitConverter]::GetBytes([uint32]1).CopyTo($nanPayload, 0)
[BitConverter]::GetBytes([uint32]1).CopyTo($nanPayload, 4)
[BitConverter]::GetBytes([float]::NaN).CopyTo($nanPayload, 8)
Write-Envelope $ctx.In 2 $nanPayload
Assert-SanitizedError (Read-Json $ctx) "non_finite_pcm" $false
Send-Push $ctx 99 $jfk 0 512
Assert-SanitizedError (Read-Json $ctx) "unknown_stream" $false
Send-RawJson $ctx "{not json"
Assert-SanitizedError (Read-Json $ctx) "invalid_json" $false

# Push the remaining 4.5 s of the meeting and flush stream 1.
$posA = 216000
while ($posA -lt $meeting.Length) {
    $lenA = [Math]::Min(2048, $meeting.Length - $posA)
    Send-Push $ctx 1 $meeting $posA $lenA
    $rA = Read-PushResponse $ctx 1
    Assert-True ($rA.FirstFrame -eq $frameA) "stream 1 tail frame position"
    for ($k = 0; $k -lt $rA.Probs.Length; $k++) { $probs1.Add($rA.Probs[$k]) }
    $frameA += [uint64]$rA.FrameCount
    $posA += $lenA
}
Send-Json $ctx @{ type = "flush_stream"; stream_id = 1 }
$tailA = Read-PushResponse $ctx 1
Assert-True ($tailA.FirstFrame -eq $frameA) "stream 1 flush frame position"
for ($k = 0; $k -lt $tailA.Probs.Length; $k++) { $probs1.Add($tailA.Probs[$k]) }
$frames1 = [uint64]$probs1.Count / 8
Assert-True ($frames1 -eq [uint64]([Math]::Floor($meeting.Length / 160))) "meeting frame count after flush ($frames1)"
Assert-True ($maxBuffered -gt 0) "chunked streaming buffered samples reported (max $maxBuffered)"
$sw.Stop()
$inv = [System.Globalization.CultureInfo]::InvariantCulture
Write-Host ("  18 s two-speaker fixture processed on CPU in {0} ms ({1}% of audio duration)" -f $sw.Elapsed.TotalMilliseconds.ToString("F1", $inv), (100.0 * $sw.Elapsed.TotalSeconds / 18.0).ToString("F1", $inv))

# Push after flush is rejected; reset restores frame numbering and clears history.
Send-Push $ctx 1 $jfk 0 512
Assert-SanitizedError (Read-Json $ctx) "stream_flushed" $false
Send-Json $ctx @{ type = "reset_stream"; stream_id = 1 }
$resetAck = Read-Json $ctx
Assert-True ($resetAck.type -eq "stream_reset") "reset ack"
Send-Json $ctx @{ type = "get_segments"; stream_id = 1 }
$clearedSeg = Read-Json $ctx
Assert-True ($clearedSeg.history_end_frame -eq 0 -and @($clearedSeg.segments).Count -eq 0) "reset clears segment history"

Send-Json $ctx @{ type = "get_segments"; stream_id = 1 }
[void](Read-Json $ctx)
Send-Json $ctx @{ type = "flush_stream"; stream_id = 2 }
$tailB = Read-PushResponse $ctx 2
for ($k = 0; $k -lt $tailB.Probs.Length; $k++) { $probs2.Add($tailB.Probs[$k]) }

# Closing stream 1 leaves stream 2 usable; pushing after flush is rejected on
# stream 2 as well, and reset restores stream 2 to frame 0.
Send-Json $ctx @{ type = "close_stream"; stream_id = 1 }
Assert-True ((Read-Json $ctx).type -eq "stream_closed") "close stream 1"
Send-Push $ctx 2 $peer 0 320
Assert-SanitizedError (Read-Json $ctx) "stream_flushed" $false
Send-Json $ctx @{ type = "reset_stream"; stream_id = 2 }
Assert-True ((Read-Json $ctx).type -eq "stream_reset") "reset stream 2"
Send-Push $ctx 2 $peer 0 320
$afterClose = Read-PushResponse $ctx 2
Assert-True ($afterClose.FirstFrame -eq 0 -and $afterClose.FrameCount -eq 0) "peer reset and continues after stream 1 close"
$res = Stop-SortformerHelper $ctx $true
Assert-True ($res.ExitCode -eq 0) "main helper clean shutdown exit 0"

# ----------------------------------------- analyze real diarization output
$probs1Arr = $probs1.ToArray()
$probs2Arr = $probs2.ToArray()
Write-Host "  Per-second speaker mean/max probabilities (stream 1):"
Summarize-Frames $probs1Arr 100 | ForEach-Object { Write-Host $_ }

$main2 = Start-Nemotron $NemotronModel
Send-Json $main2.Ctx @{ type = "create_stream"; stream_id = 7 }
[void](Read-Json $main2.Ctx)
$isoProbs = Read-StreamRun $main2.Ctx 7 $meeting @(28800, 16640, 4096)
Compare-ProbArrays $probs1Arr $isoProbs "arbitrary-chunk vs exact-hop streaming parity"
Send-Json $main2.Ctx @{ type = "get_segments"; stream_id = 7; threshold = 0.5; min_speech_ms = 150; min_silence_ms = 350; speech_pad_ms = 0 }
$segs = Read-Json $main2.Ctx
Assert-True ($segs.flushed -eq $true) "segments marked flushed after flush"
$spk0 = @($segs.segments | Where-Object { $_.speaker -eq 0 -and $_.mean_probability -gt 0.5 })
$spk1 = @($segs.segments | Where-Object { $_.speaker -eq 1 -and $_.mean_probability -gt 0.5 })
$fmtSeg = { param($s) [System.String]::Format($script:inv, "{0:N2}-{1:N2}s (p={2:N2})", @(($s.start_ms/1000), ($s.end_ms/1000), $s.mean_probability)) }
Write-Host "  Speaker 0 segments: $(@($spk0 | ForEach-Object { & $fmtSeg $_ }))"
Write-Host "  Speaker 1 segments: $(@($spk1 | ForEach-Object { & $fmtSeg $_ }))"
Write-Host "  Overlaps: $(@($segs.overlaps | ForEach-Object { [System.String]::Format($script:inv, "{0:N2}-{1:N2}s speakers=[{2}]", @(($_.start_ms/1000), ($_.end_ms/1000), ($_.speakers -join ','))) }))"

Assert-True ($spk0.Count -ge 2) "speaker 0 has multiple distinct turns"
Assert-True ($spk1.Count -ge 1) "speaker 1 detected as a second distinct speaker track"
$firstTurn = $spk0[0]
$turn1Last = @($spk0 | Where-Object { $_.start_ms -lt 6000 })[-1]
Assert-True ($firstTurn.start_ms -le 1800 -and $turn1Last.end_ms -ge 4500) "speaker 0 turn 1 timestamps (got $($firstTurn.start_ms)-$($turn1Last.end_ms) ms)"
$returnTurn = $spk0[-1]
Assert-True ($returnTurn.start_ms -ge 13000 -and $returnTurn.end_ms -ge 16500) "speaker 0 return turn keeps channel 0 (AOSC retention)"
$overlapTurnStart = $spk1[0]
$overlapTurnEnd = $spk1[-1]
Assert-True ($overlapTurnStart.start_ms -le 6500 -and $overlapTurnEnd.end_ms -ge 12000) "speaker 1 turn spans 5.5-9.0 s and 9.5-13.5 s"
$ov = @($segs.overlaps | Where-Object { $_.start_ms -ge 9000 -and $_.end_ms -le 14000 -and ($_.speakers -contains 0) -and ($_.speakers -contains 1) })
Assert-True ($ov.Count -ge 1) "explicit 9.5-13.5 s overlap reported between speakers 0 and 1"
$ovTotalMs = 0
foreach ($o in $ov) { $ovTotalMs += ($o.end_ms - $o.start_ms) }
Assert-True ($ovTotalMs -ge 2000 -and $ovTotalMs -le 4000) "overlap duration matches simultaneous speech in the 4 s mixed region ($ovTotalMs ms)"
$ovSegs = @($segs.segments | Where-Object { $_.overlap -eq $true -and $_.overlap_samples -gt 0 })
Assert-True ($ovSegs.Count -ge 2) "segments crossing overlap are explicitly flagged"
Assert-True (@($segs.segments | Where-Object { $_.speaker -eq 1 -and $_.speaker_mask -eq 2 -and $_.peak_probability -ge $_.mean_probability }).Count -ge 1) "segment speaker_mask and peak_probability"
Assert-True (@($segs.overlaps | Where-Object { $_.speaker_mask -eq 3 -and $_.speaker_count -eq 2 }).Count -ge 1) "overlap speaker_mask=3 and speaker_count=2"
Send-Json $main2.Ctx @{ type = "get_segments"; stream_id = 7; clear = $true }
$afterClear = Read-Json $main2.Ctx
Assert-True ($afterClear.history_start_frame -eq 0 -and $afterClear.history_end_frame -eq 1800 -and
             @($afterClear.segments).Count -gt 0) "get_segments clear=true drains existing segments"
Send-Json $main2.Ctx @{ type = "get_segments"; stream_id = 7 }
$stillEmpty = Read-Json $main2.Ctx
Assert-True ($stillEmpty.history_start_frame -eq 1800 -and @($stillEmpty.segments).Count -eq 0) "cleared history stays empty without new frames"

# Isolated peer stream must match the interleaved peer stream (independence).
$isoPeer = Start-Nemotron $NemotronModel
Send-Json $isoPeer.Ctx @{ type = "create_stream"; stream_id = 3 }
[void](Read-Json $isoPeer.Ctx)
$gotPeer = Read-StreamRun $isoPeer.Ctx 3 $peer @(512, 137, 999)
Compare-ProbArrays $probs2Arr $gotPeer "independent stream 2 vs isolated run"
[void](Stop-SortformerHelper $isoPeer.Ctx $true)
[void](Stop-SortformerHelper $main2.Ctx $true)

# ------------------------------------------- framing / EOF / device edges
Write-Host "Testing framing errors, clean EOF, list_devices, and Vulkan degradation..."
foreach ($edge in @(
    @{ Name = "bad magic"; Bytes = ([byte[]](0x58,0x58,0x58,0x58,1,0,1,0,0,0,0,0)); Code = "bad_magic" },
    @{ Name = "speech VAD magic HXVD"; Bytes = ([byte[]](0x48,0x58,0x56,0x44,1,0,1,0,0,0,0,0)); Code = "bad_magic" },
    @{ Name = "bad version"; Bytes = ([byte[]](0x48,0x58,0x53,0x44,2,0,1,0,0,0,0,0)); Code = "unsupported_version" },
    @{ Name = "oversized audio"; Bytes = ([byte[]](0x48,0x58,0x53,0x44,1,0,2,0,0x09,0x00,0x04,0x00)); Code = "payload_too_large" }
)) {
    $ctx = Start-SortformerHelper
    Write-Raw $ctx.In $edge.Bytes 0 $edge.Bytes.Length
    $ctx.In.Close()
    Assert-SanitizedError (Read-Json $ctx) $edge.Code $true
    $res = Stop-SortformerHelper $ctx $false
    Assert-True ($res.ExitCode -eq 2) "fatal framing exits 2 ($($edge.Name))"
}
& {
    $ctx = Start-SortformerHelper
    $partialHdr = [byte[]](0x48, 0x58, 0x53, 0x44, 1)
    Write-Raw $ctx.In $partialHdr 0 $partialHdr.Length
    $ctx.In.Close()
    Assert-SanitizedError (Read-Json $ctx) "truncated_header" $true
    $res = Stop-SortformerHelper $ctx $false
    Assert-True ($res.ExitCode -eq 2) "truncated header exit 2"
}
& {
    $ctx = Start-SortformerHelper
    $hdr = [byte[]](0x48, 0x58, 0x53, 0x44, 1, 0, 1, 0, 20, 0, 0, 0, 0x7b)
    Write-Raw $ctx.In $hdr 0 $hdr.Length
    $ctx.In.Close()
    Assert-SanitizedError (Read-Json $ctx) "truncated_payload" $true
    $res = Stop-SortformerHelper $ctx $false
    Assert-True ($res.ExitCode -eq 2) "truncated payload exit 2"
}
& {
    $r = Start-Nemotron $NemotronModel
    $res = Stop-SortformerHelper $r.Ctx $false
    Assert-True ($res.ExitCode -eq 0) "clean EOF after start exits 0"
    Assert-True (-not $res.Stderr.Contains(":\") -and -not $res.Stderr.Contains("sortformer.cpp")) "stderr has no source/model path leak"
}

$ctx = Start-SortformerHelper
Send-Json $ctx @{ type = "list_devices" }
$devReply = Read-Json $ctx
Assert-True ($devReply.type -eq "devices" -and $devReply.protocol -eq 1) "list_devices reply"
$cpuDevices = @($devReply.devices | Where-Object { $_.device_type -eq "cpu" })
Assert-True ($cpuDevices.Count -ge 1) "list_devices reports at least one CPU device"
$vulkanDevices = @($devReply.devices | Where-Object { $_.backend -eq "Vulkan" })
Write-Host "  enumerated devices: $(@($devReply.devices | ForEach-Object { "$($_.name) [$($_.backend)]" }) -join ', ')"
$res = Stop-SortformerHelper $ctx $true
Assert-True ($res.ExitCode -eq 0) "list_devices clean shutdown"

if ($vulkanDevices.Count -eq 0) {
    Write-Host "  no Vulkan ICD on this host: verifying explicit vulkan_unavailable / unknown_device without GPU inference claims"
    $ctx = Start-SortformerHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = $NemotronModel; device = "vulkan" }
    Assert-SanitizedError (Read-Json $ctx) "vulkan_unavailable" $true
    $res = Stop-SortformerHelper $ctx $false
    Assert-True ($res.ExitCode -eq 1) "Vulkan without ICD exits 1"
    $ctx = Start-SortformerHelper
    Send-Json $ctx @{ type = "start"; protocol = 1; model = $NemotronModel; device = "vulkan"; device_id = "0000:ff:00.0" }
    Assert-SanitizedError (Read-Json $ctx) "unknown_device" $true
    $res = Stop-SortformerHelper $ctx $false
    Assert-True ($res.ExitCode -eq 1) "missing Vulkan PCI id exits 1"
} else {
    Write-Host "  Vulkan device enumerated; GPU inference is opt-in and not claimed by this CPU test"
}

# Remove ggml-vulkan.dll on an isolated copy: CPU inference must keep working.
$noVkDir = Join-Path $BuildDir "no-vulkan-test"
if (Test-Path $noVkDir) { Remove-Item -Recurse -Force $noVkDir }
New-Item -ItemType Directory -Force -Path $noVkDir | Out-Null
foreach ($file in @("prototype-1-sortformer-helper.exe", "ggml.dll", "ggml-base.dll", "ggml-cpu.dll")) {
    Copy-Item -LiteralPath (Join-Path $BuildDir $file) -Destination $noVkDir
}
$noVkExe = Join-Path $noVkDir "prototype-1-sortformer-helper.exe"
$ctx = Start-SortformerHelper -HelperPath $noVkExe
Send-Json $ctx @{ type = "list_devices" }
$devReply = Read-Json $ctx
Assert-True (@($devReply.devices | Where-Object { $_.backend -eq "Vulkan" }).Count -eq 0) "no Vulkan devices after module removal"
Send-Json $ctx @{ type = "start"; protocol = 1; model = $NemotronModel; device = "cpu"; threads = 2 }
$ready = Read-Json $ctx
Assert-True ($ready.type -eq "ready" -and $ready.device -eq "cpu" -and $ready.output_count -eq 8) "CPU loads after Vulkan module removal"
Send-Json $ctx @{ type = "create_stream"; stream_id = 1 }
[void](Read-Json $ctx)
$probs = Read-StreamRun $ctx 1 $jfk @(512, 137, 999)
$maxProb = 0.0
foreach ($p in $probs) { if ($p -gt $maxProb) { $maxProb = $p } }
Assert-True ($probs.Length / 8 -eq [int][Math]::Floor($jfk.Length / 160) -and $maxProb -gt 0.5) "CPU diarizes speech after Vulkan module removal"
$res = Stop-SortformerHelper $ctx $true
Assert-True ($res.ExitCode -eq 0) "CPU-only degraded helper clean shutdown"
Remove-Item -Recurse -Force $noVkDir

Write-Host "PASS: $script:checks checks passed"
