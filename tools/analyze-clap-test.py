#!/usr/bin/env python3
"""Analyse a recording made by tools/mic-array-clap-test.py.

Step 0 of docs/DIRECTION-SPEC.md, the half that runs on a laptop. For every
speech take it measures the time difference of arrival between each mic pair
(GCC-PHAT, 300-3500 Hz, sub-sample interpolation), then:

* checks the delays are physical (tau01 + tau12 = tau02 — "closure"),
* fits every channel order on a square array and reports the best ones with
  the azimuth each take implies, so the LED a person stood at picks the
  order that is right,
* re-runs the same estimate at 16 kHz to show whether 48 kHz capture buys
  anything,
* prints a loudness timeline per take, so a missed clap or a clipped one is
  obvious before anyone trusts the numbers.

    uv run --no-project --with numpy python tools/analyze-clap-test.py ~/clap-test-20261128-1150
    uv run --no-project --with numpy python tools/analyze-clap-test.py DIR --geometry \
        packages/voice-assistant/config/mic-arrays/respeaker-4mic.json

With --geometry it skips the search and reports azimuth against that file —
the check to run after moving the HAT, or for step 6 (8 marked positions).

Claps are timelined but not used for direction: at ~10 cm they saturate the
AC108 for ~50 ms on all four channels, and the edge before the clip sits in
the board's electrical noise. Speech from ~1 m is clean and far-field.
"""

from __future__ import annotations

import argparse
import itertools
import json
import wave
from pathlib import Path

import numpy as np

PAIRS = [(0, 1), (0, 2), (0, 3), (1, 2), (1, 3), (2, 3)]
BAND = (300.0, 3500.0)
DIAGONAL_M = 0.0813  # Seeed's figure for the 4-mic HAT
C = 343.0


def load(path: Path) -> tuple[np.ndarray, int]:
    with wave.open(str(path)) as w:
        rate, n, ch, width = w.getframerate(), w.getnframes(), w.getnchannels(), w.getsampwidth()
        raw = w.readframes(n)
    dtype = {2: "<i2", 4: "<i4"}[width]
    x = np.frombuffer(raw, dtype).reshape(-1, ch).astype(np.float64) / 2 ** (8 * width - 1)
    x = x[int(0.3 * rate) :]  # arecord start-up click
    return x - x.mean(0), rate


def tdoa_us(a: np.ndarray, b: np.ndarray, rate: int, up: int = 16, max_us: float = 600) -> float:
    """t_a - t_b in microseconds: positive means the sound reached b first."""
    n = 1 << int(np.ceil(np.log2(2 * len(a))))
    spec = np.fft.rfft(a, n) * np.conj(np.fft.rfft(b, n))
    spec /= np.abs(spec) + 1e-20
    f = np.fft.rfftfreq(n, 1 / rate)
    spec[(f < BAND[0]) | (f > BAND[1])] = 0
    cc = np.fft.irfft(spec, n * up)
    m = int(max_us * 1e-6 * rate * up)
    cc = np.concatenate((cc[-m:], cc[: m + 1]))
    return (int(np.argmax(cc)) - m) / (rate * up) * 1e6


def bandpass(x: np.ndarray, rate: int) -> np.ndarray:
    spec = np.fft.rfft(x, axis=0)
    f = np.fft.rfftfreq(len(x), 1 / rate)
    spec[(f < BAND[0]) | (f > BAND[1])] = 0
    return np.fft.irfft(spec, len(x), axis=0)


def decimate3(x: np.ndarray) -> np.ndarray:
    spec = np.fft.rfft(x, axis=0)
    spec[int(len(spec) * 7500 / 24000) :] = 0
    return np.fft.irfft(spec, len(x), axis=0)[::3]


def loudest_frames(x: np.ndarray, rate: int, count: int = 12, frame_s: float = 0.085):
    b = int(frame_s * rate)
    xb = bandpass(x[:, :1], rate)[:, 0]
    starts = list(range(0, len(x) - b, b // 2))
    energy = [np.sqrt(np.mean(xb[s : s + b] ** 2)) for s in starts]
    return [(starts[i], b) for i in np.argsort(energy)[-count:]]


INCIDENCE = np.zeros((len(PAIRS) + 1, 4))
for r, (a, b) in enumerate(PAIRS):
    INCIDENCE[r, a], INCIDENCE[r, b] = 1, -1
INCIDENCE[-1] = 1  # mean arrival time = 0


def arrivals(taus_us: np.ndarray) -> tuple[np.ndarray, float]:
    """Pairwise delays → per-mic arrival times (s, mean 0) and closure error (us)."""
    t, *_ = np.linalg.lstsq(INCIDENCE, np.r_[taus_us * 1e-6, 0], rcond=None)
    closure = np.sqrt(np.mean((INCIDENCE[:-1] @ t - taus_us * 1e-6) ** 2)) * 1e6
    return t, closure


def azimuth(t: np.ndarray, mics: np.ndarray) -> tuple[float, float, float]:
    """Plane wave: t_c = -p_c . v. Returns azimuth deg, elevation deg, fit rms us."""
    v, *_ = np.linalg.lstsq(-mics, t, rcond=None)
    rms = np.sqrt(np.mean((-mics @ v - t) ** 2)) * 1e6
    az = np.degrees(np.arctan2(v[1], v[0])) % 360
    el = np.degrees(np.arccos(min(1.0, np.linalg.norm(v) * C)))
    return az, el, rms


def circ_mean(deg: np.ndarray) -> tuple[float, float]:
    mean = np.degrees(np.angle(np.mean(np.exp(1j * np.radians(deg))))) % 360
    spread = np.degrees(np.std(np.angle(np.exp(1j * np.radians(deg - mean)))))
    return mean, spread


def timeline(x: np.ndarray, rate: int) -> str:
    b = rate // 10
    blocks = np.abs(x[: len(x) // b * b]).reshape(-1, b, x.shape[1]).max((1, 2))
    ramp = " .:-=+*#%@"
    return "".join(ramp[min(9, int(max(0, 20 * np.log10(v + 1e-9) + 40) / 4))] for v in blocks)


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("dir", type=Path)
    p.add_argument(
        "--geometry", type=Path, help="report against this mic-array JSON instead of searching"
    )
    args = p.parse_args()
    manifest = json.loads((args.dir / "manifest.json").read_text())
    takes = manifest["takes"]

    print("Loudness per 100 ms (each char ≈ 4 dB; @ = full scale)")
    data = {}
    for take in takes:
        x, rate = load(args.dir / take["file"])
        clipped = int((np.abs(x) > 0.99).any(1).sum())
        print(
            f"  {take['file']:18s} {timeline(x, rate)}"
            + (f"  clipped {clipped}" if clipped else "")
        )
        data[take["file"]] = (take, x, rate)

    speech = []
    print("\nSpeech takes — median TDOA (us, t_a - t_b) over the loudest frames")
    for name, (take, x, rate) in data.items():
        if take["kind"] != "speech":
            continue
        frames = loudest_frames(x, rate)
        per_frame = np.array(
            [[tdoa_us(x[s : s + b, a], x[s : s + b, c], rate) for a, c in PAIRS] for s, b in frames]
        )
        taus = np.median(per_frame, 0)
        t, closure = arrivals(taus)
        level = 20 * np.log10(np.abs(x).max() + 1e-12)
        usable = level > -30 and closure < 15
        print(
            f"  LED {take['led']:2d}: "
            + " ".join(f"{a}{c}:{v:+5.0f}" for (a, c), v in zip(PAIRS, taus))
            + f"  closure {closure:4.1f} us  peak {level:5.1f} dBFS"
            + ("" if usable else "  — SKIPPED")
        )
        if usable:
            speech.append((take["led"], x, rate, frames, t))
    if not speech:
        raise SystemExit("no usable speech takes")
    led_deg = 360 / manifest.get("led_count", 12)

    if args.geometry:
        candidates = [("file", np.array(json.loads(args.geometry.read_text())["mics"]))]
    else:
        r = DIAGONAL_M / 2
        candidates, seen = [], set()
        for perm in itertools.permutations(range(4)):
            for sense in (1, -1):
                deg = tuple((45 + 90 * perm[c] * sense) % 360 for c in range(4))
                if deg in seen:
                    continue
                seen.add(deg)
                ang = np.radians(deg)
                candidates.append((perm, np.c_[np.cos(ang), np.sin(ang)] * r))

    scored = []
    for label, mics in candidates:
        fits = [(led, *azimuth(t, mics)) for led, _, _, _, t in speech]
        err = [abs((az - led * led_deg + 180) % 360 - 180) for led, az, _, _ in fits]
        rms = np.sqrt(np.mean([f[3] ** 2 for f in fits]))
        scored.append((np.mean(err), rms, label, mics, fits))
    scored.sort(key=lambda s: (round(s[1], 1), s[0]))

    print("\nGeometry (azimuth frame: +x at LED 0, increasing with LED index)")
    for err, rms, label, mics, fits in scored[: 1 if args.geometry else 4]:
        angles = [f"{np.degrees(np.arctan2(m[1], m[0])) % 360:.0f}" for m in mics]
        print(
            f"  fit {rms:4.1f} us rms, mean error vs LED {err:5.1f}°  mic angles ch0..3 = {angles}"
        )
        for led, az, el, _ in fits:
            print(
                f"      LED {led:2d} (expect {led * led_deg:5.1f}°): {az:5.1f}°"
                f"  elevation ~{el:4.1f}°"
            )
    best = min(scored, key=lambda s: (round(s[1], 1), s[0]))
    mics = best[3]
    best_deg = [round(float(np.degrees(np.arctan2(m[1], m[0])) % 360)) for m in mics]
    print(f"\nBest order: mic angles ch0..3 = {best_deg}")
    print("  mics (m):", json.dumps(np.round(mics, 5).tolist()))

    print("\nPer-frame azimuth, native rate vs 16 kHz")
    for led, x, rate, frames, _ in speech:
        line = f"  LED {led:2d}:"
        for label, xs, rs in (
            [(f"{rate // 1000} kHz", x, rate), ("16 kHz", decimate3(x), 16000)]
            if rate == 48000
            else [(f"{rate // 1000} kHz", x, rate)]
        ):
            k = rs / rate
            azs = []
            for s, b in frames:
                s2, b2 = int(s * k), int(b * k)
                taus = np.array(
                    [
                        tdoa_us(xs[s2 : s2 + b2, a], xs[s2 : s2 + b2, c], rs, up=16 * rate // rs)
                        for a, c in PAIRS
                    ]
                )
                azs.append(azimuth(arrivals(taus)[0], mics)[0])
            mean, spread = circ_mean(np.array(azs))
            line += f"  {label}: {mean:5.1f}° ±{spread:3.1f}"
        print(line)


if __name__ == "__main__":
    main()
