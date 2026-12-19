"""Decode --verify-offline output and verify the six test tones without playback.

Usage: python tools/check_channels.py ffmpeg.exe result.spdif
Only the Python standard library and the supplied FFmpeg binary are needed.
"""

import argparse
from array import array
import json
import math
from pathlib import Path
import subprocess
import sys


RATE = 48000
CHANNELS = ("FL", "FR", "FC", "LFE", "SL", "SR")
FREQUENCIES = (440, 554, 659, 60, 784, 988)
BURST_BYTES = 6144
FRAMES = 1536
SEGMENT = 32 * FRAMES


def decode(ffmpeg, path):
    # One additional AC-3 frame may be flushed on EOF by newer encoders.
    bursts, remainder = divmod(path.stat().st_size, BURST_BYTES)
    if remainder or bursts not in (192, 193):
        raise ValueError("expected 192 complete IEC 61937 bursts plus at most one flush burst")
    raw = path.read_bytes()
    for i in range(bursts):
        b = raw[i * BURST_BYTES : (i + 1) * BURST_BYTES]
        # Word-swapped AC-3: 640 kbps, 48 kHz, 3/2 channel mode, LFE present.
        if (
            b[:5] != bytes.fromhex("72 f8 1f 4e 01")
            or b[5] & 0x80
            or b[6:10] != bytes.fromhex("00 50 77 0b")
            or b[12] >> 3 > 8
            or b[13] not in (36, 37)
            or b[15] & 0xE1 != 0xE1
            or any(b[2568:])
        ):
            raise ValueError(f"invalid 48 kHz 5.1 AC-3 carrier at burst {i}")
    # No resampling or remixing. A wrong decoded format must fail the checks.
    result = subprocess.run(
        [str(ffmpeg), "-v", "error", "-xerror", "-f", "spdif", "-i", "pipe:0",
         "-map", "0:a:0", "-c:a", "pcm_f32le", "-f", "f32le", "pipe:1"],
        input=raw, capture_output=True, timeout=30,
        creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
    )
    if result.returncode:
        raise ValueError("FFmpeg failed: " + result.stderr.decode(errors="replace").strip())
    pcm = array("f")
    pcm.frombytes(result.stdout)
    if sys.byteorder != "little":
        pcm.byteswap()
    if len(pcm) != bursts * FRAMES * 6 or not all(map(math.isfinite, pcm)):
        raise ValueError("decoded frame count or sample values are invalid")
    return pcm, bursts


def rms(samples):
    return math.sqrt(sum(x * x for x in samples) / len(samples))


def db(value):
    return 20 * math.log10(max(value, 1e-12))


def verify(pcm, bursts):
    results = []
    for ch, (name, hz) in enumerate(zip(CHANNELS, FREQUENCIES)):
        start = ch * SEGMENT
        # Stay clear of fades and codec delay. The 500 ms analysis window
        # gives orthogonal sin and cos bases for all six integer frequencies.
        lo, hi = 6 * (start + 7200), 6 * (start + 31200)
        tone = pcm[lo + ch : hi : 6]
        energy = rms(tone)
        step = math.tau * hz / RATE
        i = sum(x * math.cos(step * k) for k, x in enumerate(tone))
        q = sum(x * math.sin(step * k) for k, x in enumerate(tone))
        amplitude = 2 * math.hypot(i, q) / len(tone)
        purity = amplitude / max(1e-12, math.sqrt(2) * energy)
        leak = max(rms(pcm[lo + c : hi : 6]) for c in range(6) if c != ch)
        isolation = db(energy) - db(leak)
        # Check all channels after 900 ms, including the optional flush tail.
        end = len(pcm) if ch == 5 else 6 * (start + SEGMENT)
        quiet = db(max(map(abs, pcm[6 * (start + 43200) : end])))
        row = dict(channel=name, hz=hz, amplitude=round(amplitude, 6),
                   purity=round(purity, 6), isolation_db=round(isolation, 2),
                   silence_peak_dbfs=round(quiet, 2))
        if not (0.04 <= amplitude <= 0.06 and purity >= 0.99
                and isolation >= 50 and quiet <= -80):
            raise ValueError(f"channel verification failed: {row}")
        results.append(row)
    return dict(passed=True, bursts=bursts, sample_rate=RATE, channels=results)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ffmpeg", type=Path)
    parser.add_argument("carrier", type=Path)
    args = parser.parse_args()
    try:
        report = verify(*decode(args.ffmpeg, args.carrier))
    except (ValueError, OSError, subprocess.TimeoutExpired) as exc:
        parser.exit(1, f"{exc}\n")
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()
