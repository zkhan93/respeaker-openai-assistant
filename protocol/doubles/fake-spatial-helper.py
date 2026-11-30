#!/usr/bin/env python3
"""A stand-in helper that takes spatial audio — for testing the harness, not a core.

conform.py's direction support (docs/DIRECTION-SPEC.md, step 1) exists
before any core implements direction, and a harness nobody has run against
anything is a guess. This double speaks just enough of the protocol to
exercise it, and checks what only the receiving end can see:

* both sockets arrive **in lockstep** — never more than one frame apart;
* channel 0 of the spatial stream is **byte-identical** to the mono stream,
  which is what "sample-aligned" means (§4.1).

It cannot hear direction. It reports whatever `--report-azimuth` says, so a
run proves conform.py judges events correctly, not that anything estimates
them. Stdlib only, like the other doubles.

    conform.py --spatial-wav fixtures/direction-225.wav --expect-azimuth 225 \\
      --helper "python3 doubles/fake-spatial-helper.py --audio-socket {socket} \\
                --spatial-socket {spatial_socket} --channels 4 --report-azimuth 225"
"""

from __future__ import annotations

import argparse
import json
import socket
import sys
import threading

FRAME = 1280  # samples per 80 ms frame


def emit(event: dict) -> None:
    sys.stdout.write(json.dumps(event) + "\n")
    sys.stdout.flush()


def connect(path: str) -> socket.socket:
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(path)
    return s


def read_exact(s: socket.socket, n: int) -> bytes | None:
    buf = bytearray()
    while len(buf) < n:
        chunk = s.recv(n - len(buf))
        if not chunk:
            return None
        buf += chunk
    return bytes(buf)


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--audio-socket", required=True)
    p.add_argument("--spatial-socket", default=None)
    p.add_argument("--channels", type=int, default=4)
    p.add_argument("--report-azimuth", type=float, default=None)
    p.add_argument("--no-spatial-in-ready", action="store_true",
                   help="behave like a helper without direction")
    args = p.parse_args()

    mono = connect(args.audio_socket)
    spatial = connect(args.spatial_socket) if args.spatial_socket else None
    ready = {"event": "ready", "engine": "fake-spatial", "model": "none", "sample_rate": 16000,
             "audio": {"sample_rate": 16000, "channels": 1, "sample_width": 2,
                       "chunk_size": FRAME}, "capture": "host"}
    if spatial and not args.no_spatial_in_ready:
        ready["spatial"] = {"channels": args.channels, "sample_rate": 16000,
                            "geometry": "fake"}
    emit(ready)

    problems: list[str] = []
    frames = 0

    def pump() -> None:
        nonlocal frames
        while True:
            m = read_exact(mono, FRAME * 2)
            if m is None:
                return
            if spatial is not None:
                sp = read_exact(spatial, FRAME * 2 * args.channels)
                if sp is None:
                    problems.append(f"spatial stream ended before mono, at frame {frames}")
                    return
                ch0 = memoryview(sp).cast("h")[0::args.channels].tobytes()
                if ch0 != m and not problems:
                    problems.append(f"frame {frames}: spatial channel 0 differs from mono")
            frames += 1
            emit({"event": "level", "peak": 0, "rms": [0, 0, 0, 0]})

    reader = threading.Thread(target=pump, daemon=True)
    reader.start()

    for line in sys.stdin:
        cmd = json.loads(line).get("cmd")
        if cmd == "quit":
            break
        if cmd == "disarm" or cmd == "arm":
            continue
        emit({"event": "error", "message": f"unknown command {cmd!r}"})
    reader.join(timeout=1)

    seconds = frames * FRAME / 16000
    if problems:
        emit({"event": "error", "message": "; ".join(problems)})
        emit({"event": "transcript", "text": "lockstep broken"})
    else:
        emit({"event": "transcript", "text": f"{frames} frames in lockstep"})
    if spatial is not None and args.report_azimuth is not None:
        emit({"event": "direction", "azimuth": args.report_azimuth % 360, "confidence": 0.9,
              "trigger": "hotword", "settled": True, "started_at": 0.0, "ended_at": seconds})
    emit({"event": "bye"})
    sys.exit(1 if problems else 0)


if __name__ == "__main__":
    main()
