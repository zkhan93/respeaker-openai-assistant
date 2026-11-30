#!/usr/bin/env python3
"""Synthesise a multichannel fixture: a mono clip arriving from a known direction.

Step 1 of docs/DIRECTION-SPEC.md. The conformance suite needs spatial audio
whose true azimuth is *known exactly*, which no recording can give (where a
person stands is ±20°, §8.1). So this takes a mono fixture and renders it as
a plane wave over a mic array described by a geometry file — the same file
the shell hands the core — with sub-sample delays applied in the frequency
domain.

    uv run --no-project --with numpy python tools/make-direction-fixture.py \
        --azimuth 225 --out protocol/fixtures/direction-225.wav

Defaults: protocol/fixtures/wake-word.wav, the measured ReSpeaker geometry,
25° elevation (what a standing speaker 1 m away looked like on pi-bot), and
the two noise traits measured on the real board, so the fixture is not
easier than the hardware:

* **common-mode noise above 4 kHz**, identical on every channel. Whitened by
  PHAT it votes for zero lag; an estimator that does not band-limit reports
  ~0 delay everywhere, which is how the first analysis of real data failed.
* independent noise per channel, the ordinary kind.

Output is 16 kHz PCM16, channels interleaved in geometry order — exactly
what the spatial socket carries. Channel 0 is the mono stream (§6: the shell
writes channel 0 to the mono socket), so a harness derives the mono socket's
audio from the same file and the two are sample-aligned by construction.

The noise is seeded, so the output is identical on every run and machine:
regenerating must produce a byte-identical file, and `--check` verifies the
committed fixture still is. That is why generating these is allowed even
though protocol/README.md commits recorded fixtures rather than generating
them — the argument there is about `say` varying per machine, which this
does not.

After writing, it estimates the direction back from the file (GCC-PHAT,
300-3500 Hz) and fails if it is more than 5° off: a fixture whose own
answer is wrong would make every implementation fail for the wrong reason.
"""

from __future__ import annotations

import argparse
import hashlib
import importlib.util
import json
import sys
import wave
from pathlib import Path

import numpy as np

REPO = Path(__file__).resolve().parent.parent
DEFAULT_SOURCE = REPO / "protocol/fixtures/wake-word.wav"
DEFAULT_GEOMETRY = REPO / "packages/voice-assistant/config/mic-arrays/respeaker-4mic.json"
RATE = 16000
COMMON_MODE_DBFS = -45.0  # above 4 kHz, same on every channel
INDEPENDENT_DBFS = -60.0  # per channel, full band
SEED = 20261128


def read_mono(path: Path) -> np.ndarray:
    with wave.open(str(path)) as w:
        if (w.getframerate(), w.getnchannels(), w.getsampwidth()) != (RATE, 1, 2):
            sys.exit(f"{path} must be 16 kHz mono PCM16")
        return np.frombuffer(w.readframes(w.getnframes()), "<i2").astype(np.float64) / 32768


def arrival_offsets(mics: np.ndarray, azimuth_deg: float, elevation_deg: float, c: float):
    """Seconds each mic hears the wave relative to the array centre (negative = earlier)."""
    az, el = np.radians(azimuth_deg), np.radians(elevation_deg)
    towards_source = np.array([np.cos(el) * np.cos(az), np.cos(el) * np.sin(az)])
    return -(mics @ towards_source) / c


def delayed(x: np.ndarray, seconds: float, pad: int) -> np.ndarray:
    """x delayed by a fractional number of samples (frequency-domain phase shift)."""
    n = len(x) + 2 * pad
    spectrum = np.fft.rfft(np.pad(x, (pad, pad)), n)
    f = np.fft.rfftfreq(n, 1 / RATE)
    return np.fft.irfft(spectrum * np.exp(-2j * np.pi * f * seconds), n)[pad:-pad]


def band_noise(rng: np.random.Generator, n: int, dbfs: float, lo: float = 0.0) -> np.ndarray:
    spectrum = np.fft.rfft(rng.standard_normal(n))
    spectrum[np.fft.rfftfreq(n, 1 / RATE) < lo] = 0
    noise = np.fft.irfft(spectrum, n)
    return noise / noise.std() * 10 ** (dbfs / 20)


def render(source: np.ndarray, geometry: dict, azimuth: float, elevation: float) -> bytes:
    mics = np.array(geometry["mics"], dtype=np.float64)
    c = float(geometry.get("speed_of_sound", 343.0))
    # azimuth is relative to forward; the geometry's frame is rotated by forward_deg
    offsets = arrival_offsets(mics, azimuth + geometry.get("forward_deg", 0.0), elevation, c)
    rng = np.random.default_rng(SEED)
    n = len(source)
    common = band_noise(rng, n, COMMON_MODE_DBFS, lo=4000.0)
    channels = [
        delayed(source, t, pad=64) + common + band_noise(rng, n, INDEPENDENT_DBFS) for t in offsets
    ]
    pcm = np.clip(np.round(np.stack(channels, 1) * 32768), -32768, 32767).astype("<i2")
    return pcm.tobytes()


def write(path: Path, pcm: bytes, channels: int) -> None:
    with wave.open(str(path), "wb") as w:
        w.setnchannels(channels)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(pcm)


def estimate(path: Path, mics: np.ndarray) -> tuple[float, float]:
    """Azimuth back from the file, with the same estimator the analysis tool uses."""
    spec = importlib.util.spec_from_file_location("act", REPO / "tools/analyze-clap-test.py")
    act = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(act)
    with wave.open(str(path)) as w:
        raw = w.readframes(w.getnframes())
        x = np.frombuffer(raw, "<i2").reshape(-1, w.getnchannels()).astype(np.float64) / 32768
    azs = []
    for s, b in act.loudest_frames(x, RATE):
        taus = np.array(
            [act.tdoa_us(x[s : s + b, a], x[s : s + b, c], RATE, up=48) for a, c in act.PAIRS]
        )
        azs.append(act.azimuth(act.arrivals(taus)[0], mics)[0])
    return act.circ_mean(np.array(azs))


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("--azimuth", type=float, required=True, help="degrees, relative to forward")
    p.add_argument("--elevation", type=float, default=25.0)
    p.add_argument("--source", type=Path, default=DEFAULT_SOURCE)
    p.add_argument("--geometry", type=Path, default=DEFAULT_GEOMETRY)
    p.add_argument("--out", type=Path, required=True)
    p.add_argument("--check", action="store_true", help="verify --out is what this would write")
    args = p.parse_args()

    geometry = json.loads(args.geometry.read_text())
    mics = np.array(geometry["mics"], dtype=np.float64)
    pcm = render(read_mono(args.source), geometry, args.azimuth, args.elevation)

    if args.check:
        with wave.open(str(args.out)) as w:
            same = w.readframes(w.getnframes()) == pcm and w.getnchannels() == len(mics)
        print(f"{args.out}: {'identical' if same else 'DIFFERS from a fresh render'}")
        sys.exit(0 if same else 1)

    write(args.out, pcm, len(mics))
    got, spread = estimate(args.out, mics)
    err = abs((got - args.azimuth - geometry.get("forward_deg", 0.0) + 180) % 360 - 180)
    digest = hashlib.sha256(args.out.read_bytes()).hexdigest()[:12]
    print(
        f"{args.out}: {len(mics)} ch, {len(pcm) // (2 * len(mics)) / RATE:.2f} s, "
        f"azimuth {args.azimuth:.0f}° → estimated {got:.1f}° ±{spread:.1f} (sha256 {digest}…)"
    )
    if err > 5:
        sys.exit(f"self-check failed: {err:.1f}° off")


if __name__ == "__main__":
    main()
