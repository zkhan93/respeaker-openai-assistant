"""The Pi's core feeder: one capture, two sockets, in lockstep (no hardware)."""

import array
import json
import socket
import sys
import threading
import time

import pytest

from voice_assistant.adapters import core_feeder

CHANNELS = 4
FRAMES = 4000  # 0.25 s, deliberately not a multiple of the 320-frame block


def pattern() -> bytes:
    """Interleaved PCM16 where every sample says which frame and channel it is."""
    samples = array.array(
        "h", [((f % 4000) * 8 + c) - 16000 for f in range(FRAMES) for c in range(CHANNELS)]
    )
    return samples.tobytes()


def fake_capture(tmp_path) -> str:
    """A capture command that writes the pattern in awkward-sized pieces, then exits."""
    raw = tmp_path / "capture.raw"
    raw.write_bytes(pattern())
    script = tmp_path / "capture.py"
    script.write_text(
        "import sys\n"
        f"data = open({str(raw)!r}, 'rb').read()\n"
        "for i in range(0, len(data), 777):\n"  # splits samples and frames
        "    sys.stdout.buffer.write(data[i:i + 777]); sys.stdout.buffer.flush()\n"
    )
    return f"{sys.executable} {script}"


def geometry(tmp_path) -> str:
    path = tmp_path / "array.json"
    path.write_text(json.dumps({"mics": [[0, 0], [0.05, 0], [0.05, 0.05], [0, 0.05]]}))
    return str(path)


def connect(path: str, deadline: float = 5.0) -> socket.socket:
    end = time.monotonic() + deadline
    while True:
        try:
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(path)
            return s
        except (FileNotFoundError, ConnectionRefusedError):
            s.close()
            if time.monotonic() > end:
                raise
            time.sleep(0.02)


def drain(s: socket.socket, out: bytearray) -> None:
    while chunk := s.recv(65536):
        out += chunk


def test_channels_come_from_the_geometry(tmp_path):
    assert core_feeder.channels_from_geometry(geometry(tmp_path)) == 4
    bad = tmp_path / "bad.json"
    bad.write_text('{"mics": [[0, 0]]}')
    with pytest.raises(ValueError):
        core_feeder.channels_from_geometry(str(bad))


def test_channel_zero_picks_every_nth_sample():
    block = array.array("h", [1, 2, 3, 4, -5, 6, 7, 8]).tobytes()
    assert array.array("h", core_feeder.channel_zero(block, 4)).tolist() == [1, -5]


def test_capture_asks_for_every_channel_at_16k_pcm16():
    cmd = core_feeder.capture_command("plughw:seeed4micvoicec", 4)
    assert cmd[:2] == ["arecord", "-q"]
    for flag, value in (("-c", "4"), ("-r", "16000"), ("-f", "S16_LE"), ("-t", "raw")):
        assert cmd[cmd.index(flag) + 1] == value


def test_mono_is_channel_zero_and_spatial_is_everything_in_lockstep(tmp_path):
    mono_path, spatial_path = str(tmp_path / "a.sock"), str(tmp_path / "s.sock")
    result = {}
    feeder = threading.Thread(
        target=lambda: result.setdefault(
            "rc",
            core_feeder.main(
                [
                    "--mono-socket",
                    mono_path,
                    "--spatial-socket",
                    spatial_path,
                    "--geometry",
                    geometry(tmp_path),
                    "--capture-command",
                    fake_capture(tmp_path),
                ]
            ),
        )
    )
    feeder.start()

    # The core's order: mono, then spatial, then read both.
    mono = connect(mono_path)
    spatial = connect(spatial_path)
    got_mono, got_spatial = bytearray(), bytearray()
    readers = [
        threading.Thread(target=drain, args=(mono, got_mono)),
        threading.Thread(target=drain, args=(spatial, got_spatial)),
    ]
    for r in readers:
        r.start()
    feeder.join(timeout=10)
    for r in readers:
        r.join(timeout=5)

    assert result["rc"] == 1, "capture ending is an exit the supervisor restarts"
    # Whole 320-frame blocks only: 12 of them from 4000 frames.
    sent = 12 * core_feeder.BLOCK_FRAMES
    expected = pattern()[: sent * CHANNELS * 2]
    assert bytes(got_spatial) == expected
    assert bytes(got_mono) == core_feeder.channel_zero(expected, CHANNELS)
    # Lockstep: the same number of sample frames on both.
    assert len(got_mono) * CHANNELS == len(got_spatial)


def test_mono_only_without_a_spatial_socket(tmp_path):
    mono_path = str(tmp_path / "a.sock")
    raw = tmp_path / "mono.raw"
    raw.write_bytes(array.array("h", range(-3200, 3200)).tobytes())
    feeder = threading.Thread(
        target=core_feeder.main,
        args=(
            [
                "--mono-socket",
                mono_path,
                "--capture-command",
                f"cat {raw}",
            ],
        ),
    )
    feeder.start()
    got = bytearray()
    drain(connect(mono_path), got)
    feeder.join(timeout=10)
    assert bytes(got) == raw.read_bytes()  # 6400 samples = 20 blocks, all sent


def test_spatial_socket_needs_a_geometry(tmp_path):
    with pytest.raises(SystemExit):
        core_feeder.main(
            ["--mono-socket", str(tmp_path / "a"), "--spatial-socket", str(tmp_path / "s")]
        )
