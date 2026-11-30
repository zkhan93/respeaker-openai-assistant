"""Feed the Rust core from the ReSpeaker: mono on one socket, every channel on another.

The core never opens a device (AD-16). It *connects* to sockets the shell
listens on and reads PCM16 / 16 kHz from them. This is the shell side, for an
array microphone (docs/DIRECTION-SPEC.md §6):

```
arecord -c N ──▶ one read ──┬─ channel 0 ──────────▶ mono socket     (unchanged contract)
                            └─ all N, interleaved ──▶ spatial socket  (direction)
```

**Both streams come from the same read**, so frame *n* on one is frame *n* on
the other by construction — the core pairs them by frame count and never by
arrival time (protocol/README.md, "Spatial audio"). Nothing here keeps time.

The channel count is not a setting: it is the length of ``mics`` in the
geometry file the core is also given, so the two cannot disagree.

Stdlib only, so it runs on the Pi's system Python next to the LED service.
It exits when the capture or either reader goes away; the launcher's
supervisor (systemd) restarts the pair, so the core never sits deaf.

    python3 core_feeder.py --mono-socket /run/raneen/audio.sock \\
        --spatial-socket /run/raneen/spatial.sock --geometry respeaker-4mic.json
"""

from __future__ import annotations

import argparse
import array
import json
import os
import shlex
import signal
import socket
import subprocess
import sys

RATE = 16_000
SAMPLE_BYTES = 2
# 20 ms per read. The core re-blocks to its 80 ms frames itself (AD-16), so
# this only sets how much latency the shell adds — and every read is a whole
# number of sample frames, which is what keeps channel 0 on channel 0.
BLOCK_FRAMES = 320
# How long the core may take to connect its second socket after the first.
# It connects both before reading anything, so this is generous.
SPATIAL_CONNECT_TIMEOUT = 10.0


def channels_from_geometry(path: str) -> int:
    """The channel count the core will expect: one per mic, in order."""
    with open(path) as f:
        mics = json.load(f).get("mics")
    if not isinstance(mics, list) or len(mics) < 2:
        raise ValueError(f'{path}: needs "mics": [[x, y], …] with at least 2 entries')
    return len(mics)


def capture_command(device: str, channels: int) -> list[str]:
    # `plughw`, not `hw`: the AC108 only does S32_LE at 48 kHz natively, and
    # the plug layer converts to what the core reads — the same path the
    # mono-only capture has always used.
    return [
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
    ]


def channel_zero(block: bytes, channels: int) -> bytes:
    """Channel 0 of an interleaved PCM16 block — the mono stream."""
    # Picking every Nth two-byte sample never looks at the values, so the
    # host's byte order does not matter: little-endian in, little-endian out.
    samples = array.array("h")
    samples.frombytes(block)
    return samples[0::channels].tobytes()


def listen(path: str) -> socket.socket:
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass
    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(path)
    server.listen(1)
    return server


def read_exact(stream, size: int) -> bytes | None:
    """Exactly ``size`` bytes, or None at end of stream."""
    buf = bytearray()
    while len(buf) < size:
        chunk = stream.read(size - len(buf))
        if not chunk:
            return None
        buf += chunk
    return bytes(buf)


def run(mono_path: str, spatial_path: str | None, channels: int, command: list[str]) -> int:
    mono_server = listen(mono_path)
    spatial_server = listen(spatial_path) if spatial_path else None
    print(
        f"core-feeder: listening on {mono_path}"
        + (f" and {spatial_path} ({channels} channels)" if spatial_path else ""),
        file=sys.stderr,
        flush=True,
    )

    mono, _ = mono_server.accept()
    spatial = None
    if spatial_server is not None:
        # The core connects mono first, then spatial, before it reads
        # either. Capture starts only once both are here, so frame 0 is
        # frame 0 on both sockets.
        spatial_server.settimeout(SPATIAL_CONNECT_TIMEOUT)
        try:
            spatial, _ = spatial_server.accept()
        except TimeoutError:
            print(
                "core-feeder: the core connected for mono but never for spatial audio "
                "— is it running without --spatial-socket?",
                file=sys.stderr,
            )
            return 1
    print("core-feeder: core connected; capturing", file=sys.stderr, flush=True)

    block_bytes = BLOCK_FRAMES * channels * SAMPLE_BYTES
    capture = subprocess.Popen(command, stdout=subprocess.PIPE, bufsize=0)
    try:
        while True:
            block = read_exact(capture.stdout, block_bytes)
            if block is None:
                print(f"core-feeder: capture ended (exit {capture.poll()})", file=sys.stderr)
                return 1
            try:
                # Mono first: it is the stream dictation depends on, and the
                # core drains both without doing anything else on the way in,
                # so neither send waits on the other for long.
                mono.sendall(channel_zero(block, channels) if channels > 1 else block)
                if spatial is not None:
                    spatial.sendall(block)
            except (BrokenPipeError, ConnectionResetError):
                print("core-feeder: the core went away", file=sys.stderr)
                return 1
    finally:
        capture.terminate()
        try:
            capture.wait(timeout=2)
        except subprocess.TimeoutExpired:
            capture.kill()
        for path in (mono_path, spatial_path):
            if path:
                try:
                    os.unlink(path)
                except FileNotFoundError:
                    pass


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--mono-socket", required=True)
    parser.add_argument("--spatial-socket", help="also send every channel here; needs --geometry")
    parser.add_argument("--geometry", help="the mic-array JSON the core is given")
    parser.add_argument("--device", default=os.environ.get("RANEEN_MIC", "plughw:seeed4micvoicec"))
    parser.add_argument(
        "--capture-command",
        help="override the capture (tests): a shell-quoted command "
        "that writes raw interleaved PCM16 to stdout",
    )
    args = parser.parse_args(argv)

    if args.spatial_socket and not args.geometry:
        parser.error("--spatial-socket needs --geometry")
    channels = channels_from_geometry(args.geometry) if args.geometry else 1
    command = (
        shlex.split(args.capture_command)
        if args.capture_command
        else capture_command(args.device, channels)
    )

    return run(args.mono_socket, args.spatial_socket, channels, command)


if __name__ == "__main__":
    # SIGTERM from systemd: leave through `finally`, so arecord is stopped
    # and the device is free for the restart.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    sys.exit(main())
