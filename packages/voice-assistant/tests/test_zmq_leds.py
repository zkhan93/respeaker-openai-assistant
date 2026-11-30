"""Event → LED decisions for the ZMQ LED consumer (no hardware, no sockets)."""

import threading
import time

import pytest

pytest.importorskip("zmq")

from voice_assistant.consumers.led.zmq_leds import Command, LedLogic, Ring


def test_hotword_wakes_towards_default_direction():
    logic = LedLogic(default_direction=90)
    cmd = logic.on_event({"type": "hotword_detected", "hotword": "alexa"}, now=10.0)
    assert cmd == Command("wakeup", direction=90.0)


def direction(azimuth, trigger="hotword", confidence=0.5):
    return {
        "type": "direction",
        "azimuth": azimuth,
        "confidence": confidence,
        "trigger": trigger,
        "settled": trigger == "hotword",
    }


def run(logic, events, now=0.0):
    """Feed events 10 ms apart; return the non-None commands."""
    out = []
    for i, event in enumerate(events):
        cmd = logic.on_event(event, now=now + i * 0.01)
        if cmd:
            out.append(cmd)
    return out


def test_the_ring_points_at_the_speaker_and_follows_them():
    # The sequence pi-bot published on 2026-11-28, from the zmq-watch log.
    logic = LedLogic()
    logic._core_sends_direction = True  # seen earlier in the session
    cmds = run(
        logic,
        [
            {"type": "hotword_detected", "hotword": "alexa"},
            {"type": "state", "pattern": "listen"},
            direction(285.1),
            direction(284.3, "voice"),
            direction(283.4, "voice"),
            {"type": "voice_stopped", "source": "vad"},
            {"type": "state", "pattern": "think"},
            {"type": "transcript", "text": "Alexa, what time is it?"},
            {"type": "state", "pattern": "off"},
        ],
    )
    assert [c.pattern for c in cmds] == ["listen", "point", "point", "point", "think", "off"]
    assert cmds[0].delay > 0, "listen is held so the bearing can replace it"
    assert [c.direction for c in cmds[1:4]] == [285.1, 284.3, 283.4]


def test_a_length_cut_keeps_the_ring_listening():
    # pi-bot, 2026-11-29 20:33: a turn ran past --max-seconds 25 and was
    # cut three times. Each cut is `think` → result → nothing; only the
    # real end has a `vad` stop in front of its `think`.
    logic = LedLogic()
    logic._core_sends_direction = True
    cut = [
        {"type": "state", "pattern": "think"},
        {"type": "transcription_failed", "message": "HTTP 500", "seconds": 25.0},
    ]
    cmds = run(
        logic,
        [
            {"type": "hotword_detected", "hotword": "alexa"},
            {"type": "state", "pattern": "listen"},
            direction(90.0),
            *cut,
            direction(120.0, "voice"),  # still followed after a cut
            *cut,
            {"type": "voice_stopped", "source": "recorder"},  # not the turn's end
            *cut,
            {"type": "voice_stopped", "source": "vad"},
            {"type": "state", "pattern": "think"},
            {"type": "transcript", "text": "a long one", "seconds": 17.4},
            {"type": "state", "pattern": "off"},
        ],
    )
    assert [c.pattern for c in cmds] == ["listen", "point", "point", "think", "off"]
    assert cmds[2].direction == 120.0


def test_a_lost_stop_cannot_leave_the_ring_stuck():
    # The `vad` stop was dropped: the last piece shows as listening, and
    # the `off` after its result still closes the turn.
    logic = LedLogic()
    cmds = run(
        logic,
        [
            {"type": "state", "pattern": "listen"},
            {"type": "state", "pattern": "think"},
            {"type": "transcript", "text": "hi"},
            {"type": "state", "pattern": "off"},
        ],
    )
    assert [c.pattern for c in cmds] == ["listen", "off"]
    assert logic.on_event({"type": "state", "pattern": "think"}, now=9.0).pattern == "think", (
        "the next turn starts clean"
    )


def test_hotkey_release_is_the_end_of_a_turn():
    logic = LedLogic()
    cmds = run(
        logic,
        [
            {"type": "state", "pattern": "armed"},
            {"type": "state", "pattern": "think"},  # a cut while the key is held
            {"type": "state", "pattern": "disarmed"},
            {"type": "state", "pattern": "think"},
            {"type": "state", "pattern": "off"},
        ],
    )
    assert [c.pattern for c in cmds] == ["listen", "think", "off"]


def test_first_wake_word_lights_the_default_until_the_core_shows_it_sends_direction():
    logic = LedLogic(default_direction=90)
    cmd = logic.on_event({"type": "hotword_detected", "hotword": "alexa"}, now=0.0)
    assert cmd == Command("wakeup", direction=90.0)
    assert logic.on_event(direction(200.0), now=0.01) == Command("point", direction=200.0)
    # From now on a wake word waits for its bearing instead of flashing 90°.
    logic.on_event({"type": "state", "pattern": "off"}, now=1.0)
    assert logic.on_event({"type": "hotword_detected"}, now=2.0) is None


def test_running_bearings_outside_a_turn_are_ignored():
    logic = LedLogic()
    assert logic.on_event(direction(100.0, "voice"), now=0.0) is None
    run(logic, [direction(10.0), {"type": "state", "pattern": "think"}])
    assert logic.on_event(direction(100.0, "voice"), now=5.0) is None, "turn closed"


def test_weak_bearings_are_not_drawn():
    logic = LedLogic(min_confidence=0.1)
    assert logic.on_event(direction(274.6, confidence=0.05), now=0.0) is None
    assert logic.on_event(direction(274.6, confidence=0.2), now=0.0).pattern == "point"


def test_listen_after_pointing_keeps_pointing():
    logic = LedLogic()
    run(logic, [direction(120.0)])
    assert logic.on_event({"type": "state", "pattern": "listen"}, now=1.0) == Command(
        "point", direction=120.0
    )


def test_listen_right_after_hotword_is_held_back():
    logic = LedLogic(wakeup_hold=0.6)
    logic.on_event({"type": "hotword_detected"}, now=10.0)
    cmd = logic.on_event({"type": "state", "pattern": "listen"}, now=10.1)
    assert cmd.pattern == "listen"
    assert cmd.delay == pytest.approx(0.5)


def test_listen_without_recent_hotword_is_immediate():
    logic = LedLogic()
    assert logic.on_event({"type": "state", "pattern": "listen"}, now=5.0).delay == 0.0


@pytest.mark.parametrize("core, ring", [("think", "think"), ("off", "off"), ("armed", "listen")])
def test_state_mapping(core, ring):
    assert LedLogic().on_event({"type": "state", "pattern": core}, now=0.0).pattern == ring


@pytest.mark.parametrize(
    "event",
    [
        {"type": "voice_started", "source": "vad"},
        {"type": "voice_stopped", "source": "recorder"},
        {"type": "transcript", "text": "hello"},
        {"type": "state", "pattern": "something-new"},
    ],
)
def test_chatter_and_unknown_events_leave_the_ring_alone(event):
    assert LedLogic().on_event(event, now=0.0) is None


def test_newer_command_cancels_a_pending_listen():
    shown = []
    done = threading.Event()

    def set_pattern(pattern, **kwargs):
        shown.append(pattern)
        if pattern == "think":
            done.set()

    ring = Ring(set_pattern, idle_timeout=30)
    ring.apply(Command("listen", delay=0.2))
    ring.apply(Command("think"))
    done.wait(1)
    time.sleep(0.3)  # past the listen timer
    assert shown == ["think"]


def test_idle_watchdog_turns_the_ring_off():
    shown = []
    ring = Ring(lambda p, **k: shown.append(p), idle_timeout=0.05)
    ring.apply(Command("listen"))
    time.sleep(0.1)
    ring.check_idle()
    assert shown == ["listen", "off"]


@pytest.mark.parametrize("azimuth, lit", [(0, 0), (14, 0), (16, 1), (90, 3), (285.1, 10), (355, 0)])
def test_point_lights_the_led_at_the_bearing_and_its_neighbours(azimuth, lit):
    from voice_assistant.consumers.led.led_pattern import AlexaLedPattern

    shown = []
    AlexaLedPattern(show=shown.append).point(azimuth)
    green = [shown[0][i * 4 + 2] for i in range(12)]
    assert green[lit] == 64
    assert green[(lit - 1) % 12] == green[(lit + 1) % 12] == 16
    assert sum(1 for g in green if g) == 3
