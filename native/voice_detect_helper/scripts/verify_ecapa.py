#!/usr/bin/env python3
"""Opt-in real-model verification for prototype-1-voice-detect-helper.

Uses only the Python standard library. Verifies the exact ECAPA-TDNN GGUF
artifact, bitwise parity with the prototype-1 voice-detect lab golden vectors,
speaker verification on the lab speech clips, PCM/utterance bounds, queued
cancellation and expiry, and bounded clean shutdown.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import struct
import subprocess
import sys
import time
import wave
from pathlib import Path

EXPECTED_SIZE = 64_369_440
EXPECTED_SHA256 = "68046a1fdfb7843f460962db4739fbd381cc5c3ab93d1505e75e2f4c0dc19b8f"
EXPECTED_FAMILY = "voicedetect:ecapa_tdnn:speechbrain/spkrec-ecapa-voxceleb:192"
MAGIC = b"HXVE"


def write_envelope(proc: subprocess.Popen[bytes], kind: int, payload: bytes) -> None:
    assert len(payload) <= (256 * 1024 if kind == 1 else 16000 * 60 * 4)
    proc.stdin.write(MAGIC + struct.pack("<HHI", 1, kind, len(payload)) + payload)
    proc.stdin.flush()


def send_json(proc: subprocess.Popen[bytes], obj: dict) -> None:
    write_envelope(proc, 1, json.dumps(obj).encode("utf-8"))


def read_envelope(proc: subprocess.Popen[bytes]) -> tuple[int, bytes]:
    header = proc.stdout.read(12)
    if len(header) != 12:
        raise RuntimeError(f"unexpected helper EOF: {header!r}")
    magic, version, kind, length = struct.unpack("<4sHHI", header)
    if magic != MAGIC or version != 1:
        raise RuntimeError(f"bad envelope header: {header!r}")
    payload = proc.stdout.read(length)
    if len(payload) != length:
        raise RuntimeError("truncated helper payload")
    return kind, payload


def read_json(proc: subprocess.Popen[bytes]) -> dict:
    kind, payload = read_envelope(proc)
    if kind != 1:
        raise RuntimeError(f"expected JSON control envelope, got kind {kind}")
    return json.loads(payload)


def read_wav_f32(path: Path) -> bytes:
    with wave.open(str(path), "rb") as wav:
        if wav.getnchannels() != 1 or wav.getsampwidth() != 2 or wav.getframerate() != 16000:
            raise RuntimeError(f"fixture must be 16 kHz mono s16le: {path}")
        raw = wav.readframes(wav.getnframes())
    count = len(raw) // 2
    ints = struct.unpack(f"<{count}h", raw)
    return struct.pack(f"<{count}f", *(sample / 32768.0 for sample in ints))


def cosine_distance(a: list[float], b: list[float]) -> float:
    return 1.0 - sum(x * y for x, y in zip(a, b))


def spawn_clean(exe: Path) -> subprocess.Popen[bytes]:
    env = {"PATH": str(exe.parent), "SYSTEMROOT": os.environ.get("SYSTEMROOT", r"C:\Windows")}
    return subprocess.Popen(
        [str(exe)],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
    )


def verify_model_hash(model: Path) -> None:
    size = model.stat().st_size
    if size != EXPECTED_SIZE:
        raise RuntimeError(f"model size {size} != {EXPECTED_SIZE}")
    digest = hashlib.sha256(model.read_bytes()).hexdigest()
    if digest != EXPECTED_SHA256:
        raise RuntimeError(f"model sha256 {digest} != {EXPECTED_SHA256}")


def check_vulkan_rejected_without_fallback(exe: Path, model: Path) -> None:
    proc = spawn_clean(exe)
    try:
        send_json(proc, {"type": "list_devices"})
        devices = read_json(proc)["devices"]
        send_json(
            proc,
            {
                "type": "start",
                "protocol": 1,
                "model": str(model),
                "device": "vulkan",
                "device_id": "0000:03:00.0",
            },
        )
        reply = read_json(proc)
        if any(d["is_gpu"] and d.get("device_id") == "0000:03:00.0" for d in devices):
            if reply.get("type") != "ready" or reply.get("active_device") == "cpu":
                raise RuntimeError("Vulkan device present but helper fell back to CPU")
        else:
            if reply.get("type") != "error" or reply.get("code") not in (
                "vulkan_unavailable",
                "unknown_device",
            ):
                raise RuntimeError(f"expected clean Vulkan rejection, got {reply}")
        proc.wait(timeout=10)
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()


def run_real_checks(exe: Path, model: Path, fixtures: Path, lab_ref: Path | None, threads: int) -> dict:
    proc = spawn_clean(exe)
    try:
        send_json(proc, {"type": "list_devices"})
        devices = read_json(proc)
        send_json(
            proc,
            {
                "type": "start",
                "protocol": 1,
                "model": str(model),
                "device": "cpu",
                "threads": threads,
                "max_pending_jobs": 8,
                "expected_encoder_family": EXPECTED_FAMILY,
                "artifact_sha256": EXPECTED_SHA256,
            },
        )
        ready = read_json(proc)
        if ready.get("type") != "ready" or ready.get("encoder_family") != EXPECTED_FAMILY:
            raise RuntimeError(f"unexpected ready reply: {ready}")
        if ready.get("active_device") != "cpu":
            raise RuntimeError(f"explicit CPU selection activated {ready.get('active_device')}")

        vectors: dict[str, list[float]] = {}
        parity: dict[str, bool] = {}
        timings_ms: dict[str, float] = {}
        for index, name in enumerate(("clip_a", "clip_b_same", "clip_c_diff"), start=1):
            pcm = read_wav_f32(fixtures / f"{name}.wav")
            sample_count = len(pcm) // 4
            send_json(
                proc,
                {"type": "embed", "utterance_id": index, "sample_count": sample_count},
            )
            write_envelope(proc, 2, pcm)
            reply = read_json(proc)
            if reply.get("type") != "embedding" or reply.get("utterance_id") != index:
                raise RuntimeError(f"unexpected embedding reply: {reply}")
            vec = reply["vector"]
            if len(vec) != 192 or any(not math.isfinite(v) for v in vec):
                raise RuntimeError("invalid embedding vector")
            packed = struct.pack(f"<{len(vec)}f", *vec)
            if lab_ref is not None:
                golden = (lab_ref / f"{name}.pcm.f32").read_bytes()
                parity[name] = packed == golden
                if packed != golden:
                    raise RuntimeError(f"bitwise parity mismatch against lab for {name}")
            vectors[name] = vec
            timings_ms[name] = round(reply["compute_ms"], 2)

        dist_same = cosine_distance(vectors["clip_a"], vectors["clip_b_same"])
        dist_diff = cosine_distance(vectors["clip_a"], vectors["clip_c_diff"])
        if not (dist_same < 0.10 < dist_diff):
            raise RuntimeError(f"unexpected speaker distances: same={dist_same}, diff={dist_diff}")

        # Non-finite PCM (quiet NaN) must be rejected without killing the session.
        send_json(proc, {"type": "embed", "utterance_id": 50, "sample_count": 1600})
        bad_pcm = bytearray(struct.pack("<1600f", *([0.0] * 1600)))
        bad_pcm[4:8] = struct.pack("<I", 0x7FC00000)
        write_envelope(proc, 2, bytes(bad_pcm))
        if read_json(proc).get("code") != "non_finite_pcm":
            raise RuntimeError("NaN PCM was not rejected")

        # Non-16 kHz PCM is rejected at the control header.
        send_json(
            proc,
            {"type": "embed", "utterance_id": 51, "sample_count": 1600, "sample_rate": 44100},
        )
        if read_json(proc).get("code") != "unsupported_sample_rate":
            raise RuntimeError("44.1 kHz PCM was not rejected")

        # Oversized utterance header (> 60 s) is rejected.
        send_json(
            proc,
            {"type": "embed", "utterance_id": 52, "sample_count": 960_001},
        )
        if read_json(proc).get("code") != "invalid_command":
            raise RuntimeError("oversized sample_count was not rejected")

        # Long 30 s noise job occupies the worker while a second job with a
        # 100 ms queue budget expires and a third queued job is cancelled.
        noise = struct.pack("<480000f", *([0.125] * 480000))
        send_json(proc, {"type": "embed", "utterance_id": 60, "sample_count": 480000, "timeout_ms": 30000})
        write_envelope(proc, 2, noise)
        send_json(proc, {"type": "embed", "utterance_id": 61, "sample_count": 480000, "timeout_ms": 100})
        write_envelope(proc, 2, noise)
        send_json(proc, {"type": "embed", "utterance_id": 62, "sample_count": 480000, "timeout_ms": 30000})
        write_envelope(proc, 2, noise)
        send_json(proc, {"type": "cancel", "utterance_id": 62})

        outcomes: dict[int, str] = {}
        deadline = time.monotonic() + 30.0
        while len(outcomes) < 3 and time.monotonic() < deadline:
            reply = read_json(proc)
            if reply.get("type") == "embedding":
                outcomes[reply["utterance_id"]] = "embedding"
            elif reply.get("type") == "cancelled":
                outcomes[reply["utterance_id"]] = "cancelled"
            elif reply.get("type") == "error":
                outcomes[reply["utterance_id"]] = reply["code"]
        if outcomes.get(60) != "embedding" or outcomes.get(61) != "job_expired" or outcomes.get(62) != "cancelled":
            raise RuntimeError(f"unexpected queue/cancel outcomes: {outcomes}")

        # Session remains healthy after rejections/cancellation.
        send_json(proc, {"type": "ping"})
        if read_json(proc).get("type") != "pong":
            raise RuntimeError("helper did not respond to ping after error cases")

        send_json(proc, {"type": "shutdown"})
        if read_json(proc).get("type") != "shutdown":
            raise RuntimeError("missing shutdown acknowledgement")
        exit_code = proc.wait(timeout=5)
        if exit_code != 0:
            raise RuntimeError(f"helper exited with {exit_code}")
        return {
            "devices": len(devices["devices"]),
            "encoder_family": ready["encoder_family"],
            "active_device": ready["active_device"],
            "dim": ready["dim"],
            "cosine_distance_same_speaker": round(dist_same, 6),
            "cosine_distance_different_speaker": round(dist_diff, 6),
            "bitwise_parity_with_lab": parity,
            "compute_ms": timings_ms,
            "queue_outcomes": outcomes,
        }
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--model", type=Path, required=True)
    parser.add_argument("--fixtures", type=Path, required=True)
    parser.add_argument("--lab-ref", type=Path)
    parser.add_argument("--threads", type=int, default=4)
    args = parser.parse_args()

    verify_model_hash(args.model)
    check_vulkan_rejected_without_fallback(args.exe, args.model)
    summary = run_real_checks(args.exe, args.model, args.fixtures, args.lab_ref, args.threads)
    print(json.dumps({"status": "PASS", **summary}, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
