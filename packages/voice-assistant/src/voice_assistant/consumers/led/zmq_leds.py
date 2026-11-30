"""Drive the ReSpeaker LED ring from the core's ZeroMQ events.

A consumer in the sense of docs/ARCHITECTURE.md: it subscribes to the
``event`` topic that ``raneen-core --zmq-pub`` publishes and turns it into
``LedConsumer`` patterns. It shares nothing with the core but the wire, so
it runs the same whether the core is on this Pi or another machine, and a
crash here cannot take the microphone down.

    python3 -m voice_assistant.consumers.led.zmq_leds [--endpoint tcp://127.0.0.1:5555]

Needs only ``pyzmq``, ``spidev`` and ``gpiozero`` — Raspberry Pi OS ships
all three for the system Python, so the Pi needs no virtualenv for this.

What the ring shows:

==========================  ==============================================
core event                  ring
==========================  ==============================================
``direction`` (hotword)     ``point`` — dim blue, the speaker's side lit
``direction`` (voice)       ``point`` moves, while the turn is listening
``hotword_detected``        nothing if the core sends ``direction`` (its
                            bearing follows within a frame); otherwise
                            ``wakeup`` at ``--default-direction``
``state: listen / armed``   ``listen`` — all dim blue (held back briefly
                            after a wake word, so a bearing arriving just
                            after can replace it)
``state: think``            ``think`` — rotating, while STT runs; but not
                            for a length cut (below): the ring keeps
                            listening
``state: off``              ``off``
anything stuck on           ``off`` after ``--idle-timeout`` seconds
==========================  ==============================================

Plain ``voice_started`` / ``voice_stopped`` are ignored on purpose: without
a wake word in front of them they are background chatter, and lighting up
for every sentence in the room would make the ring meaningless.

**Direction** (docs/DIRECTION-SPEC.md). A core fed all four mics publishes
``direction`` events: one for the wake word (``trigger: hotword``), then
running ones while the person keeps talking (``trigger: voice``). The ring
points at the first and follows the rest until the turn stops listening.
Bearings below ``--min-confidence`` are ignored, and ``voice`` bearings
outside a turn are too — the same rule as plain ``voice_started``. The
azimuth needs no offset: the geometry file's frame puts LED *k* at *k*·30°.

**A length cut is not the end of a turn.** The core cuts a turn that runs
past ``--max-seconds``, transcribes that piece and keeps listening. It
says ``think`` for the piece and then, on purpose, nothing — the person
never stopped — so a ring that took every ``think`` as "done" sat on think
until the next wake word. On the wire the two differ only in what comes
before the ``think``:

======================  ===================================================
real end of a turn      ``voice_stopped`` (``vad``) → ``think`` →
                        ``transcript`` → ``off``
                        (hotkey: ``disarmed`` → ``think`` → …)
length cut, still on    ``think`` → ``transcript`` → nothing
======================  ===================================================

So a ``think`` counts only once the turn has ended: a ``vad`` stop or a
``disarmed`` since it opened. Otherwise it is a cut, and the ring keeps
pointing and following. This relies on the core publishing the stop
before the ``think`` it causes, which it does in the same frame on one
socket (serve.rs, the turn loop); ``test_a_length_cut_keeps_the_ring_listening``
replays the real sequence. If a stop is lost (PUB/SUB may drop), the
ring shows listening for the half-second the last piece takes, and the
``off`` after it still closes the turn — it cannot get stuck.
"""

from __future__ import annotations

import argparse
import json
import logging
import signal
import threading
import time
from dataclasses import dataclass
from typing import Callable, Optional

import zmq

logger = logging.getLogger("zmq_leds")

# How long the wake-up LED stays before ``listen`` replaces it. The core
# publishes ``state: listen`` ~0.2 ms after ``hotword_detected``, so without
# a hold the direction pattern would never be on screen long enough to see.
WAKEUP_HOLD_S = 0.6

# Core ``state`` patterns → LedConsumer patterns. ``armed`` is the hotkey
# equivalent of ``listen``; the ring has no separate look for it.
# Bearings below this are not drawn. Lower than the protocol's ~0.3 "ignore"
# line on purpose: the ring is a rough "which side", and on pi-bot a person
# a few metres away scored 0.12–0.20 at a steady, plausible bearing.
MIN_CONFIDENCE = 0.1

STATE_TO_PATTERN = {
    "listen": "listen",
    "armed": "listen",
    "think": "think",
    "speak": "speak",
    "off": "off",
}


@dataclass
class Command:
    """One instruction for the ring: a pattern, maybe after a delay."""

    pattern: str
    direction: Optional[float] = None
    delay: float = 0.0


class LedLogic:
    """Event → ring decisions, with no I/O, so it can be tested directly."""

    def __init__(
        self,
        default_direction: float = 0.0,
        wakeup_hold: float = WAKEUP_HOLD_S,
        min_confidence: float = MIN_CONFIDENCE,
    ):
        self.default_direction = default_direction
        self.wakeup_hold = wakeup_hold
        self.min_confidence = min_confidence
        self._wakeup_at = float("-inf")
        # Once a direction event has been seen, the core is known to send
        # them, and a wake word waits for its bearing instead of lighting
        # the default LED — which would flash the wrong side first.
        self._core_sends_direction = False
        # A turn is open from the wake word until `think`/`off`; only then
        # do running bearings move the ring.
        self._in_turn = False
        self._pointing_at: Optional[float] = None
        # A length cut vs a real end (module docstring): is a turn open,
        # and has anything ended it since?
        self._listening = False
        self._stop_seen = False

    def on_event(self, event: dict, now: float) -> Optional[Command]:
        kind = event.get("type")

        if kind == "voice_stopped" and event.get("source") == "vad":
            self._stop_seen = True
            return None

        if kind == "hotword_detected":
            self._listening, self._stop_seen = True, False
            self._wakeup_at = now
            self._in_turn = True
            self._pointing_at = None
            if self._core_sends_direction:
                return None  # its `direction` follows within a frame
            return Command("wakeup", direction=self.default_direction)

        if kind == "direction":
            self._core_sends_direction = True
            azimuth, confidence = event.get("azimuth"), event.get("confidence")
            if not isinstance(azimuth, (int, float)) or not isinstance(confidence, (int, float)):
                return None
            if confidence < self.min_confidence:
                return None
            trigger = event.get("trigger")
            if trigger == "hotword":
                self._in_turn = True
            elif trigger != "voice" or not self._in_turn:
                return None  # somebody talking without a wake word
            self._pointing_at = float(azimuth)
            return Command("point", direction=self._pointing_at)

        if kind == "state":
            core = event.get("pattern", "")
            if core in ("listen", "armed"):
                self._listening, self._stop_seen = True, False
            elif core == "disarmed":
                self._stop_seen = True  # the hotkey's end of a turn
            pattern = STATE_TO_PATTERN.get(core)
            if pattern is None:
                return None
            if core == "think" and self._listening and not self._stop_seen:
                return None  # a length cut: still listening, leave the ring
            if pattern in ("think", "speak", "off"):
                self._listening = False
                self._in_turn = False
                self._pointing_at = None
            if pattern == "listen" and self._pointing_at is not None:
                # Already pointing: listening *is* the pointing pattern.
                return Command("point", direction=self._pointing_at)
            # Keep the wake-up LED on screen for a moment before listen —
            # and give a bearing that is about to arrive the chance to
            # replace it (a newer command cancels a delayed one).
            remaining = self._wakeup_at + self.wakeup_hold - now
            delay = remaining if pattern == "listen" and remaining > 0 else 0.0
            return Command(pattern, delay=delay)

        return None


class Ring:
    """Applies commands to a LedConsumer, honouring delays and a watchdog.

    A delayed ``listen`` is cancelled if anything newer arrives first — a
    fast ``think`` must never be overwritten by a stale ``listen``.
    """

    def __init__(self, set_pattern: Callable[..., None], idle_timeout: float):
        self._set_pattern = set_pattern
        self._idle_timeout = idle_timeout
        self._lock = threading.Lock()
        self._generation = 0
        self._lit_since: Optional[float] = None

    def apply(self, command: Command) -> None:
        with self._lock:
            self._generation += 1
            generation = self._generation
        if command.delay > 0:
            timer = threading.Timer(command.delay, self._fire, args=(command, generation))
            timer.daemon = True
            timer.start()
        else:
            self._fire(command, generation)

    def _fire(self, command: Command, generation: int) -> None:
        with self._lock:
            if generation != self._generation:
                return  # superseded while waiting
            kwargs = {} if command.direction is None else {"direction": command.direction}
            logger.info("ring: %s%s", command.pattern, f" {kwargs}" if kwargs else "")
            self._set_pattern(command.pattern, **kwargs)
            self._lit_since = None if command.pattern == "off" else time.monotonic()

    def check_idle(self) -> None:
        """Turn the ring off if it has been lit too long without news."""
        with self._lock:
            lit_since = self._lit_since
        if lit_since is not None and time.monotonic() - lit_since > self._idle_timeout:
            logger.warning("ring: no 'off' for %.0fs — turning off", self._idle_timeout)
            self.apply(Command("off"))


def parse_args(argv=None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="LED ring driven by raneen-core ZMQ events")
    parser.add_argument(
        "--endpoint", default="tcp://127.0.0.1:5555", help="core's ZMQ PUB endpoint"
    )
    parser.add_argument("--brightness", type=int, default=10, help="APA102 global brightness 0-31")
    parser.add_argument(
        "--default-direction",
        type=float,
        default=0.0,
        help="degrees for wakeup when the core sends no direction events",
    )
    parser.add_argument(
        "--min-confidence",
        type=float,
        default=MIN_CONFIDENCE,
        help="ignore direction events below this confidence (0-1)",
    )
    parser.add_argument(
        "--idle-timeout",
        type=float,
        default=30.0,
        help="turn off if lit this long without an 'off' state",
    )
    parser.add_argument("--log-level", default="INFO")
    return parser.parse_args(argv)


def main(argv=None) -> None:
    args = parse_args(argv)
    logging.basicConfig(level=args.log_level, format="%(levelname)s %(name)s: %(message)s")

    # Imported here so `--help` and the tests work off-Pi.
    from voice_assistant.consumers.led import LedConsumer

    leds = LedConsumer(enabled=True, global_brightness=args.brightness)
    if not leds.enabled:
        logger.error(
            "LED hardware unavailable (need spidev + gpiozero and /dev/spidev0.1) — exiting"
        )
        raise SystemExit(1)

    logic = LedLogic(default_direction=args.default_direction, min_confidence=args.min_confidence)
    ring = Ring(leds.set_pattern, idle_timeout=args.idle_timeout)

    ctx = zmq.Context()
    sub = ctx.socket(zmq.SUB)
    sub.connect(args.endpoint)
    sub.subscribe(b"event")
    logger.info("listening for core events on %s", args.endpoint)

    running = True

    def stop(*_):
        nonlocal running
        running = False

    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    try:
        while running:
            if sub.poll(500):
                topic, payload = sub.recv_multipart()[:2]
                try:
                    event = json.loads(payload)
                except ValueError:
                    logger.warning("ignoring non-JSON event payload")
                    continue
                command = logic.on_event(event, time.monotonic())
                if command:
                    ring.apply(command)
            ring.check_idle()
    finally:
        leds.cleanup()
        sub.close(linger=0)
        ctx.term()
        logger.info("stopped")


if __name__ == "__main__":
    main()
