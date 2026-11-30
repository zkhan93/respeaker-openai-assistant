#!/usr/bin/env python3
"""Which ALSA channel is which physical mic, and which LED is next to it.

The geometry file (config/mic-arrays/respeaker-4mic.json) says where each
capture channel's mic sits relative to the LED ring. That mapping was first
inferred from speech recorded around the room, which walls and echoes can
fool. This test needs no acoustics: you scratch or tap right next to one mic
hole, and the channel that gets loud *is* that mic.

For each mic you tap, the ring lights where the file thinks that channel's
mic is, and you say whether it's right. Reference LEDs while you do it:

    LED 0  red     where the numbering starts
    LED 3  green   which way it counts (0 -> 3 is a quarter turn)

The mic and the LEDs both belong to running services, so stop them first:

    sudo systemctl stop raneen-core raneen-leds
    python3 mic-tap-test.py
    sudo systemctl start raneen-leds raneen-core

Stdlib only (the Pi's system Python has no numpy). Writes the answers to
~/mic-tap-result.json as well as printing them.
"""

from __future__ import annotations

import argparse
import array
import json
import math
import os
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
PKG = os.path.join(HERE, "..", "packages", "voice-assistant")
sys.path.insert(0, os.path.join(PKG, "src"))

RATE = 16_000
SECONDS = 3
N_LEDS = 12


class Ring:
    def __init__(self) -> None:
        from gpiozero import LED

        from voice_assistant.consumers.led.apa102_driver import APA102

        self.power = LED(5)
        self.power.on()
        self.dev = APA102(num_led=N_LEDS, global_brightness=31, bus=0, device=1)

    def show(self, lit: dict[int, tuple[int, int, int]]) -> None:
        for i in range(N_LEDS):
            self.dev.set_pixel(i, *lit.get(i, (0, 0, 0)))
        self.dev.show()

    def close(self) -> None:
        self.show({})
        self.dev.cleanup()
        self.power.off()


RED, GREEN, YELLOW = (60, 0, 0), (0, 40, 0), (70, 50, 0)
REFERENCE = {0: RED, 3: GREEN}


def predicted_leds(mic: list[float]) -> list[int]:
    """The LED(s) nearest a mic position, in the file's frame (LED k at k*30 deg)."""
    azimuth = math.degrees(math.atan2(mic[1], mic[0])) % 360
    step = 360 / N_LEDS
    lo = int(azimuth // step) % N_LEDS
    frac = azimuth / step - math.floor(azimuth / step)
    if 0.25 < frac < 0.75:  # between two LEDs: light both
        return [lo, (lo + 1) % N_LEDS]
    return [round(azimuth / step) % N_LEDS]


def record(device: str, channels: int) -> list[array.array]:
    raw = subprocess.run(
        [
            "arecord",
            "-q",
            "-D",
            device,
            "-f",
            "S16_LE",
            "-r",
            str(RATE),
            "-c",
            str(channels),
            "-t",
            "raw",
            "-d",
            str(SECONDS),
        ],
        check=True,
        capture_output=True,
    ).stdout
    samples = array.array("h")
    samples.frombytes(raw[: len(raw) // (2 * channels) * 2 * channels])
    return [samples[c::channels] for c in range(channels)]


def tap_energy(channel: array.array) -> float:
    """Energy of the sample-to-sample difference: a crude high-pass, so the
    room's low hum doesn't count and a scratch on the grille does."""
    total = 0
    prev = channel[0] if channel else 0
    for s in channel:
        d = s - prev
        total += d * d
        prev = s
    return total / max(1, len(channel))


def ask(prompt: str) -> str:
    try:
        return input(prompt).strip().lower()
    except EOFError:
        return ""


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--device", default=os.environ.get("RANEEN_MIC", "plughw:seeed4micvoicec"))
    parser.add_argument(
        "--geometry",
        default=os.path.join(PKG, "config", "mic-arrays", "respeaker-4mic.json"),
    )
    parser.add_argument("--out", default=os.path.expanduser("~/mic-tap-result.json"))
    args = parser.parse_args()

    with open(args.geometry) as f:
        mics = json.load(f)["mics"]
    channels = len(mics)

    ring = Ring()
    results = []
    try:
        ring.show(REFERENCE)
        print(__doc__.split("\n\n")[2])
        print("\nThe ring now shows LED 0 RED and LED 3 GREEN.")
        print("Looking down at the board, does red -> green go clockwise or anticlockwise?")
        turn = ask("  [c]lockwise / [a]nticlockwise: ")

        for round_no in range(1, channels + 1):
            which = "your mic 1" if round_no == 1 else "a mic you have not tapped yet"
            print(f"\n--- Mic {round_no} of {channels}: {which} ---")
            ask(f"Press Enter, then scratch or tap right next to its hole for {SECONDS} s ")
            ring.show({**REFERENCE, **{i: (0, 0, 40) for i in range(N_LEDS) if i not in REFERENCE}})
            energy = [tap_energy(c) for c in record(args.device, channels)]
            ranked = sorted(range(channels), key=lambda c: energy[c], reverse=True)
            loud, runner = ranked[0], ranked[1]
            ratio = energy[loud] / max(energy[runner], 1e-9)
            db = [10 * math.log10(max(e, 1e-9)) for e in energy]
            print(
                "  level by channel (dB): "
                + "  ".join(f"ch{c} {db[c]:5.1f}" for c in range(channels))
            )
            print(f"  loudest: channel {loud} ({10 * math.log10(ratio):.1f} dB above the next)")
            if ratio < 2:
                print("  (not a clear winner — tap closer or harder, and try this one again)")

            guess = predicted_leds(mics[loud])
            ring.show({**REFERENCE, **{i: YELLOW for i in guess}})
            names = " and ".join(str(i) for i in guess)
            print(f"  The file puts channel {loud}'s mic next to LED {names} — now lit YELLOW.")
            ok = ask("  Is the yellow light next to the mic you tapped? [y/n]: ")
            nearest = None
            if not ok.startswith("y"):
                print(
                    "  Count LEDs from RED (0) towards GREEN (3): which number is nearest the mic?"
                )
                nearest = ask("  LED number (0-11, or two like 4,5 if it is between): ")
            results.append(
                {
                    "round": round_no,
                    "label": "user mic 1" if round_no == 1 else None,
                    "loudest_channel": loud,
                    "margin_db": round(10 * math.log10(ratio), 1),
                    "levels_db": [round(x, 1) for x in db],
                    "file_leds": guess,
                    "file_right": ok.startswith("y"),
                    "user_leds": nearest,
                }
            )
            ring.show(REFERENCE)
    finally:
        ring.close()

    summary = {
        "red_to_green": {"c": "clockwise", "a": "anticlockwise"}.get(turn[:1], turn),
        "taps": results,
    }
    with open(args.out, "w") as f:
        json.dump(summary, f, indent=2)
    print("\n" + json.dumps(summary, indent=2))
    print(f"\nSaved to {args.out}. Done — restart the services:")
    print("  sudo systemctl start raneen-leds raneen-core")
    return 0


if __name__ == "__main__":
    sys.exit(main())
