#!/usr/bin/env python3
"""Record the ReSpeaker 4-mic array while you clap next to each LED.

Step 0 of docs/DIRECTION-SPEC.md: before writing any direction-of-arrival
code, measure the hardware — which ALSA channel is which mic, where the mics
sit relative to the LED ring, and what real claps and speech look like on
four channels. This script produces that data set; analysis happens later,
on a laptop.

Run on the Pi (it stops raneen-core and raneen-leds while it runs, and
starts them again at the end, even on Ctrl-C):

    python3 tools/mic-array-clap-test.py            # 12 claps + 4 speech takes
    python3 tools/mic-array-clap-test.py --no-speech
    python3 tools/mic-array-clap-test.py --leds 0 3 6 9

No screen needed — the ring tells you what to do:

    white  x3          starting / a 5 s silence take is being recorded (stay quiet)
    amber  blinking    get your hand next to THIS LED
    green  solid       CLAP ONCE, sharply, ~10 cm from the LED, at board height
    blue   solid       SPEAK from ~1 m away in the direction of this LED:
                       "Alexa, what time is it?"
    red    flash       take saved, moving on
    all green x3       finished

Output: ~/clap-test-<timestamp>/ with one WAV per take (raw S32_LE, 4
channels, exactly as the chip delivers them — nothing converted) and
manifest.json describing every take. Copy it to the laptop with the scp
line printed at the end.

Needs only the system Python on Raspberry Pi OS (spidev, gpiozero) and
`arecord`. Nothing here asserts; it is a tool a human runs (tools/README.md).
"""

from __future__ import annotations

import argparse
import atexit
import json
import os
import signal
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO / "packages/voice-assistant/src"))

DEVICE = "hw:seeed4micvoicec"
CHANNELS = 4
FORMAT = "S32_LE"  # the AC108 refuses anything else on the raw device
RATES = (48000, 16000)  # prefer 48 kHz: 3x finer inter-mic timing
SERVICES = ("raneen-leds", "raneen-core")
PIXELS = 12

AMBER, GREEN, BLUE, RED, WHITE = (
    (255, 120, 0),
    (0, 255, 0),
    (0, 0, 255),
    (255, 0, 0),
    (255, 255, 255),
)


class Ring:
    def __init__(self, brightness: int):
        from gpiozero import LED

        from voice_assistant.consumers.led.apa102_driver import APA102

        self.power = LED(5)
        self.power.on()
        self.dev = APA102(num_led=PIXELS, global_brightness=brightness, bus=0, device=1)
        self.off()

    def show(self, colours: dict[int, tuple[int, int, int]]) -> None:
        for i in range(PIXELS):
            r, g, b = colours.get(i, (0, 0, 0))
            self.dev.set_pixel(i, r, g, b)
        self.dev.show()

    def one(self, led: int, colour) -> None:
        self.show({led: colour})

    def all(self, colour) -> None:
        self.show({i: colour for i in range(PIXELS)})

    def off(self) -> None:
        self.show({})

    def blink(self, colour, times: int, led: int | None = None, on=0.25, off=0.25) -> None:
        for _ in range(times):
            self.all(colour) if led is None else self.one(led, colour)
            time.sleep(on)
            self.off()
            time.sleep(off)

    def close(self) -> None:
        try:
            self.dev.clear_strip()
            self.dev.cleanup()
            self.power.off()
        except Exception:
            pass


def services(action: str) -> None:
    for name in SERVICES if action == "stop" else reversed(SERVICES):
        subprocess.run(["sudo", "systemctl", action, name], check=False)


def pick_rate() -> int:
    for rate in RATES:
        probe = subprocess.run(
            [
                "arecord",
                "-q",
                "-D",
                DEVICE,
                "-f",
                FORMAT,
                "-c",
                str(CHANNELS),
                "-r",
                str(rate),
                "-d",
                "1",
                "-t",
                "raw",
                "/dev/null",
            ],
            capture_output=True,
        )
        if probe.returncode == 0:
            return rate
        print(f"  {rate} Hz not available: {probe.stderr.decode().strip()[:100]}")
    sys.exit("no usable capture rate — is raneen-core still holding the mic?")


def start_recording(path: Path, rate: int, seconds: float) -> subprocess.Popen:
    return subprocess.Popen(
        [
            "arecord",
            "-q",
            "-D",
            DEVICE,
            "-f",
            FORMAT,
            "-c",
            str(CHANNELS),
            "-r",
            str(rate),
            "-d",
            str(int(seconds)),
            str(path),
        ]
    )


def take(
    ring: Ring,
    out: Path,
    rate: int,
    manifest: list,
    *,
    kind: str,
    led: int | None,
    colour,
    seconds: float,
    cue: str,
) -> None:
    name = f"{kind}.wav" if led is None else f"{kind}_led{led:02d}.wav"
    if led is not None:
        print(f"[{kind} @ LED {led:2d}] get ready …", flush=True)
        ring.blink(AMBER, 3, led=led)
    print(f"[{kind} @ LED {led}] {cue}  ({seconds:.0f} s)", flush=True)
    started = datetime.now().astimezone().isoformat(timespec="milliseconds")
    proc = start_recording(out / name, rate, seconds)
    time.sleep(0.15)  # arecord is capturing before the cue appears
    ring.all(WHITE) if led is None else ring.one(led, colour)
    proc.wait()
    ring.blink(RED, 1, led=led, on=0.3, off=0.2)
    manifest.append(
        {
            "file": name,
            "kind": kind,
            "led": led,
            "seconds": seconds,
            "started_at": started,
            "arecord_exit": proc.returncode,
        }
    )


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument(
        "--leds",
        type=int,
        nargs="+",
        default=list(range(PIXELS)),
        help="LED indices to clap at (default: all 12)",
    )
    p.add_argument("--speech-leds", type=int, nargs="+", default=[0, 3, 6, 9])
    p.add_argument("--no-speech", action="store_true", help="skip the speech takes")
    p.add_argument("--clap-seconds", type=float, default=3)
    p.add_argument("--speech-seconds", type=float, default=5)
    p.add_argument("--brightness", type=int, default=8, help="APA102 global brightness 0-31")
    p.add_argument(
        "--out", type=Path, default=Path.home() / f"clap-test-{datetime.now():%Y%m%d-%H%M}"
    )
    args = p.parse_args()

    args.out.mkdir(parents=True, exist_ok=True)
    print(f"Stopping {', '.join(SERVICES)} for the duration of the test …")
    services("stop")
    ring: Ring | None = None

    def restore(*_):
        if ring:
            ring.close()
        print(f"Starting {', '.join(reversed(SERVICES))} again …")
        services("start")

    atexit.register(restore)
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))

    rate = pick_rate()
    ring = Ring(args.brightness)
    manifest: list = []
    meta = {
        "device": DEVICE,
        "format": FORMAT,
        "channels": CHANNELS,
        "sample_rate": rate,
        "led_count": PIXELS,
        "host": os.uname().nodename,
        "created_at": datetime.now().astimezone().isoformat(timespec="seconds"),
        "convention": "LED indices as addressed by APA102 set_pixel(); "
        "ALSA channel order as delivered by the AC108. Mapping is what we measure.",
        "instructions": {
            "clap": "one sharp clap ~10 cm from the lit LED, at board height",
            "speech": "'Alexa, what time is it?' from ~1 m in the LED's direction",
        },
        "takes": manifest,
    }

    print(f"Capturing {CHANNELS} ch {FORMAT} @ {rate} Hz → {args.out}")
    print("Walk to the Pi now. Starting in 5 s …", flush=True)
    time.sleep(int(os.environ.get("CLAP_TEST_LEAD", 5)))  # seconds to walk to the Pi
    ring.blink(WHITE, 3)

    take(
        ring,
        args.out,
        rate,
        manifest,
        kind="silence",
        led=None,
        colour=WHITE,
        seconds=5,
        cue="stay quiet: recording the noise floor",
    )
    for led in args.leds:
        take(
            ring,
            args.out,
            rate,
            manifest,
            kind="clap",
            led=led,
            colour=GREEN,
            seconds=args.clap_seconds,
            cue="CLAP once next to the green LED",
        )
    if not args.no_speech:
        for led in args.speech_leds:
            take(
                ring,
                args.out,
                rate,
                manifest,
                kind="speech",
                led=led,
                colour=BLUE,
                seconds=args.speech_seconds,
                cue="SAY 'Alexa, what time is it?' from ~1 m",
            )

    (args.out / "manifest.json").write_text(json.dumps(meta, indent=2))
    ring.blink(GREEN, 3)
    failed = [t["file"] for t in manifest if t["arecord_exit"] != 0]
    print(
        f"\nDone: {len(manifest)} takes in {args.out}" + (f"  (FAILED: {failed})" if failed else "")
    )
    print(f"Copy to the laptop:\n  scp -r pi-bot:{args.out} ~/")


if __name__ == "__main__":
    main()
