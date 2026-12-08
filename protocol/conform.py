#!/usr/bin/env python3
"""Drive any AD-15 helper through one turn and report what came back.

The anti-drift mechanism for AD-17. Two implementations of one protocol
diverge unless something keeps checking that they agree, and the only
thing that can check both is a harness belonging to neither.

See README.md in this directory for the contract being checked.

    ./conform.py --wav fixtures/spike.wav \
      --helper "…/raneen-core serve {model} --audio-socket {socket}" \
      --model ~/.cache/raneen/models/ggml-base.en-q5_1.bin

    ./conform.py --wav fixtures/spike.wav --settle 8 \
      --helper "voice-desktop serve --model base.en --no-sound --audio-socket {socket}"

`{socket}` and `{model}` are substituted into the command.

**Direction (optional, docs/DIRECTION-SPEC.md).** `--spatial-wav` takes a
multichannel fixture (tools/make-direction-fixture.py) and serves it on a
second socket, `{spatial_socket}`, in lockstep with the mono socket — which
gets channel 0 of the same file, so the two are sample-aligned by
construction, as a real shell's are. `--expect-azimuth` then checks the
`direction` events. A helper whose `ready` has no `spatial` field does not
offer direction, and the check is skipped (reported, not silent) unless
`--require-spatial` says it must.

Exit status is 0 when the turn completed: `ready`, at least one
transcript, levels seen, and a clean exit. `--expect-transcripts N` and
`--expect-text SUBSTRING` turn it from a smoke test into a regression
test, which is what CI runs.
"""

import argparse
import collections
import json
import math
import os
import shlex
import socket
import subprocess
import sys
import threading
import time
import wave

FRAME_SAMPLES = 1280  # 80 ms at 16 kHz
CHUNK_BYTES = FRAME_SAMPLES * 2  # one frame of mono PCM16
DIRECTION_TRIGGERS = {"hotword", "voice"}
# Seconds a helper may take to connect to the audio socket: model loading
# included (whisper base.en, CAM++, the wake-word chain), on a cold CI
# runner. Generous on purpose; its job is to end a hang, not to time startup.
CONNECT_TIMEOUT = 90
# Seconds one frame may wait to be accepted by a helper that stopped reading.
SEND_TIMEOUT = 20


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--wav", default=None,
                        help="16 kHz mono fixture (default with --spatial-wav: its channel 0)")
    parser.add_argument("--spatial-wav", default=None,
                        help="16 kHz multichannel fixture for {spatial_socket}")
    parser.add_argument("--helper", required=True, help="command, with {socket} and {model}")
    parser.add_argument("--model", default="")
    parser.add_argument("--settle", type=float, default=4.0,
                        help="seconds to wait for a transcript")
    parser.add_argument("--quiet", action="store_true", help="suppress helper stderr")
    parser.add_argument("--no-arm", action="store_true",
                        help="do not send arm/disarm — for triggers that own their boundaries")
    parser.add_argument("--expect-transcripts", type=int, default=None,
                        help="fail unless exactly N transcripts arrive")
    parser.add_argument("--expect-speakers", type=int, default=None,
                        help="fail unless exactly N DISTINCT speaker ids are identified")
    parser.add_argument("--min-speaker-events", type=int, default=None,
                        help="fail unless at least N speaker_identified events arrive")
    parser.add_argument("--expect-speaker-ids", default=None,
                        help="comma-separated ids the speaker events must name exactly "
                             "— 'unknown' is the reserved one for a voice nobody knows")
    parser.add_argument("--expect-text", default=None,
                        help="fail unless this appears in a transcript (case-insensitive)")
    parser.add_argument("--expect-azimuth", type=float, default=None,
                        help="direction events must report this azimuth (degrees)")
    parser.add_argument("--azimuth-tolerance", type=float, default=15.0)
    parser.add_argument("--min-confidence", type=float, default=0.3,
                        help="direction events below this are reported but not judged")
    parser.add_argument("--expect-direction-trigger", default="hotword",
                        help="at least one judged direction event must have this trigger")
    parser.add_argument("--require-spatial", action="store_true",
                        help="fail, rather than skip, when ready has no 'spatial' field")
    parser.add_argument("--send-try", action="store_true",
                        help="send {\"cmd\":\"try\"} before the audio: one command turn, "
                             "no wake word (AD-26)")
    parser.add_argument("--expect-command", default=None,
                        help="fail unless exactly one command event arrives, with this name")
    parser.add_argument("--expect-slot", action="append", default=[],
                        help="NAME=VALUE the command event's slots must carry (repeatable)")
    parser.add_argument("--expect-trial", choices=["true", "false"], default=None,
                        help="the command event's trial flag")
    args = parser.parse_args()
    if args.wav is None and args.spatial_wav is None:
        parser.error("--wav or --spatial-wav is required")

    sock_path = f"/tmp/conform-{os.getpid()}.sock"
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind(sock_path)
    listener.listen(1)

    spatial_path = f"/tmp/conform-{os.getpid()}-spatial.sock"
    spatial_listener = None
    if args.spatial_wav:
        spatial_listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        spatial_listener.bind(spatial_path)
        spatial_listener.listen(1)

    command = shlex.split(args.helper.format(
        socket=sock_path, model=args.model, spatial_socket=spatial_path))
    print(f"  $ {' '.join(command)}")

    proc = subprocess.Popen(
        command,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        bufsize=1,
    )
    # stderr is always read, and its tail kept, even under --quiet: when a
    # helper dies the last lines it wrote are the only explanation there is,
    # and --quiet used to send them to /dev/null.
    stderr_tail: collections.deque[str] = collections.deque(maxlen=15)

    def read_stderr() -> None:
        for ln in proc.stderr:
            stderr_tail.append(ln.rstrip())
            if not args.quiet:
                print(f"  [helper] {ln.rstrip()}", file=sys.stderr)

    threading.Thread(target=read_stderr, daemon=True).start()

    def fail_early(why: str) -> int:
        if proc.poll() is None:
            proc.kill()
        print(f"  !! {why}")
        for ln in stderr_tail:
            print(f"  [helper] {ln}")
        print("  RESULT     : FAIL")
        for path in (sock_path, spatial_path):
            if os.path.exists(path):
                os.unlink(path)
        return 1

    events: list[dict] = []
    levels = 0

    def read_events() -> None:
        nonlocal levels
        for line in proc.stdout:
            try:
                event = json.loads(line)
            except ValueError:
                print(f"  !! non-JSON on stdout: {line!r}")
                continue
            if event.get("event") == "level":
                levels += 1
                continue
            events.append(event)

    reader = threading.Thread(target=read_events, daemon=True)
    reader.start()

    # Bounded. An unbounded accept() turned a helper that died on startup
    # into a CI job that sat for six hours until GitHub killed it, saying
    # nothing about which case or why. Now it fails in a minute, naming both.
    listener.settimeout(0.5)
    connect_deadline = time.time() + CONNECT_TIMEOUT
    conn = None
    while conn is None:
        try:
            conn, _ = listener.accept()
        except socket.timeout:
            if proc.poll() is not None:
                return fail_early(
                    f"helper exited (code {proc.returncode}) before connecting to the audio socket")
            if time.time() > connect_deadline:
                return fail_early(
                    f"helper did not connect to the audio socket within {CONNECT_TIMEOUT}s")
    conn.settimeout(None)
    os.unlink(sock_path)
    # A helper that stops reading would otherwise block sendall() forever.
    conn.settimeout(SEND_TIMEOUT)

    # The helper may connect the two sockets in either order; a connection
    # it made first is already waiting in the backlog. One that never comes
    # means the helper is not taking spatial audio — judged below by
    # whether `ready` offered it, not here.
    spatial_conn = None
    if spatial_listener is not None:
        spatial_listener.settimeout(3.0)
        try:
            spatial_conn, _ = spatial_listener.accept()
        except socket.timeout:
            print("  !! helper never connected to the spatial socket")
        spatial_listener.close()
        os.unlink(spatial_path)

    def send(command: dict) -> None:
        proc.stdin.write(json.dumps(command) + "\n")
        proc.stdin.flush()

    if not args.no_arm:
        send({"cmd": "arm"})
    if args.send_try:
        send({"cmd": "try"})

    spatial, channels = b"", 0
    if args.spatial_wav:
        with wave.open(args.spatial_wav) as w:
            channels = w.getnchannels()
            if w.getframerate() != 16000 or w.getsampwidth() != 2 or channels < 2:
                print(f"  !! {args.spatial_wav} must be 16 kHz PCM16 with 2+ channels")
                return 2
            spatial = w.readframes(w.getnframes())
    if args.wav:
        with wave.open(args.wav) as w:
            if w.getframerate() != 16000 or w.getnchannels() != 1:
                print(f"  !! {args.wav} must be 16 kHz mono")
                return 2
            audio = w.readframes(w.getnframes())
    else:
        # Channel 0, as a shell does it (DIRECTION-SPEC §6).
        audio = memoryview(spatial).cast("h")[0::channels].tobytes()
    if spatial and len(audio) * channels != len(spatial):
        print("  !! --wav and --spatial-wav differ in length; they must be the same capture")
        return 2

    # Pad to a whole frame: a real microphone never stops mid-frame, and a
    # partial tail would sit in the helper's carry buffer forever. Dropping
    # it changed the *first* word of the transcript — see AD-17 finding 2.
    if remainder := len(audio) % CHUNK_BYTES:
        audio += b"\x00" * (CHUNK_BYTES - remainder)
        spatial += b"\x00" * ((CHUNK_BYTES - remainder) * channels) if spatial else b""

    # Lockstep: frame n on one socket is frame n on the other, which is the
    # contract — the core pairs them by count, never by arrival time.
    spatial_chunk = CHUNK_BYTES * channels
    if spatial_conn is not None:
        spatial_conn.settimeout(SEND_TIMEOUT)
    try:
        for frame, offset in enumerate(range(0, len(audio), CHUNK_BYTES)):
            conn.sendall(audio[offset:offset + CHUNK_BYTES])
            if spatial_conn is not None:
                spatial_conn.sendall(spatial[frame * spatial_chunk:(frame + 1) * spatial_chunk])
            time.sleep(0.08)
    except (socket.timeout, BrokenPipeError, ConnectionResetError) as err:
        return fail_early(f"streaming audio failed at frame {frame}: {err!r}")

    if not args.no_arm:
        send({"cmd": "disarm"})

    deadline = time.time() + args.settle
    while time.time() < deadline:
        # Settle fully rather than stopping at the first transcript: a
        # VAD-triggered stream produces one per sentence.
        pass
        time.sleep(0.1)

    resident = rss_mb(proc.pid)
    send({"cmd": "quit"})
    try:
        proc.wait(timeout=5)
        exited = f"exit {proc.returncode}"
        reader.join(timeout=2)  # lines written just before exit are still in the pipe
    except subprocess.TimeoutExpired:
        proc.kill()
        exited = "DID NOT EXIT within 5s"

    transcripts = [e["text"] for e in events if e.get("event") == "transcript"]
    kinds = [e.get("event") for e in events]
    ready = next((e for e in events if e.get("event") == "ready"), {})

    print(f"  engine     : {ready.get('engine')} / {ready.get('model')}")
    states = [e["pattern"] for e in events if e.get("event") == "state"]
    print(f"  events     : {kinds}")
    print(f"  states     : {states}")
    print(f"  levels     : {levels}")
    print(f"  rss        : {resident:.0f} MB (with model resident)")
    print(f"  shutdown   : {exited}")
    speakers = [e for e in events if e.get("event") == "speaker_identified"]
    distinct = sorted({e.get("speaker") for e in speakers})
    if speakers:
        settled = sum(1 for e in speakers if e.get("settled"))
        print(f"  speakers   : {distinct} ({len(speakers)} events, {settled} settled)")
    if transcripts:
        for i, text in enumerate(transcripts, 1):
            print(f"  transcript {i}: {text!r}")
    else:
        print("  transcript : NONE")

    # The message, not just the fact.
    #
    # An `error` event used to appear in the `events` list and nowhere else, so
    # a case failed with "expected 1 transcripts, got 0" while the helper had
    # already said exactly what went wrong. Diagnosing a CI failure then meant
    # reasoning from which case failed rather than reading the reason.
    for event in events:
        if event.get("event") == "error":
            print(f"  error      : {event.get('message')!r}")
    commands = [e for e in events if e.get("event") == "command"]
    for event in events:
        if event.get("event") == "command":
            print(f"  command    : {event.get('name')} {event.get('slots')} "
                  f"via {event.get('via')}, trial={event.get('trial')}, "
                  f"heard {event.get('text')!r}")
        elif event.get("event") == "command_unmatched":
            print(f"  unmatched  : {event.get('reason')} — {event.get('detail')} "
                  f"(heard {event.get('text')!r}, shape {event.get('shape')!r})")

    failures = []
    if "ready" not in kinds:
        failures.append("no ready event")
    if not levels:
        failures.append("no level events")
    if not exited.startswith("exit 0"):
        failures.append(f"shutdown: {exited}")
    if args.expect_transcripts is None:
        if not transcripts:
            failures.append("no transcript")
    elif len(transcripts) != args.expect_transcripts:
        failures.append(f"expected {args.expect_transcripts} transcripts, got {len(transcripts)}")
    if args.min_speaker_events is not None and len(speakers) < args.min_speaker_events:
        failures.append(
            f"expected at least {args.min_speaker_events} speaker events, got {len(speakers)}")
    if args.expect_speakers is not None and len(distinct) != args.expect_speakers:
        failures.append(
            f"expected {args.expect_speakers} distinct speakers, got {len(distinct)}: {distinct}")
    if args.expect_speaker_ids is not None:
        # Whether a voice became a profile or stayed 'unknown' is the
        # difference between two whole policies, and counting distinct
        # ids cannot see it — both are 1.
        wanted = sorted(x for x in args.expect_speaker_ids.split(",") if x)
        if distinct != wanted:
            failures.append(f"expected speakers {wanted}, got {distinct}")
    if args.expect_text:
        joined = " ".join(transcripts).lower()
        if args.expect_text.lower() not in joined:
            failures.append(f"expected text {args.expect_text!r} not found")

    if args.spatial_wav:
        failures += check_direction(args, events, ready)

    if args.expect_command is not None:
        # Exactly one: a command turn yields one answer, and a second one
        # means the same words were acted on twice.
        if len(commands) != 1:
            failures.append(f"expected 1 command event, got {len(commands)}")
        else:
            command = commands[0]
            if command.get("name") != args.expect_command:
                failures.append(
                    f"expected command {args.expect_command!r}, got {command.get('name')!r}")
            for pair in args.expect_slot:
                name, _, value = pair.partition("=")
                got = command.get("slots", {}).get(name)
                if str(got) != value:
                    failures.append(f"expected slot {name}={value}, got {got!r}")
            if args.expect_trial is not None and \
                    command.get("trial") is not (args.expect_trial == "true"):
                failures.append(f"expected trial={args.expect_trial}, got {command.get('trial')}")

    for reason in failures:
        print(f"  ✗ {reason}")
    print("  RESULT     : PASS\n" if not failures else "  RESULT     : FAIL\n")
    return 0 if not failures else 1


def check_direction(args, events: list[dict], ready: dict) -> list[str]:
    """The `direction` contract: field shapes always, azimuth when asked."""
    spatial = ready.get("spatial")
    directions = [e for e in events if e.get("event") == "direction"]
    if not spatial:
        if args.require_spatial:
            return ["ready has no 'spatial' field, and --require-spatial was given"]
        print("  direction  : SKIPPED — ready offers no 'spatial' (helper without direction)")
        return []
    print(f"  spatial    : {spatial}")

    failures = []
    for e in directions:
        problems = []
        az, conf = e.get("azimuth"), e.get("confidence")
        if not isinstance(az, (int, float)) or not 0 <= az < 360:
            problems.append(f"azimuth {az!r} not in [0, 360)")
        if not isinstance(conf, (int, float)) or not 0 <= conf <= 1:
            problems.append(f"confidence {conf!r} not in [0, 1]")
        if e.get("trigger") not in DIRECTION_TRIGGERS:
            problems.append(f"trigger {e.get('trigger')!r}")
        if not isinstance(e.get("settled"), bool):
            problems.append("settled is not a boolean")
        if not (isinstance(e.get("started_at"), (int, float))
                and isinstance(e.get("ended_at"), (int, float))
                and e["started_at"] <= e["ended_at"]):
            problems.append("started_at/ended_at missing or reversed")
        failures += [f"direction event {problems[0]}: {e}"] if problems else []

    judged = [e for e in directions
              if isinstance(e.get("confidence"), (int, float))
              and e["confidence"] >= args.min_confidence]
    for e in directions:
        mark = "" if e in judged else "  (below --min-confidence, not judged)"
        print(f"  direction  : {e.get('trigger')} {e.get('azimuth')}° "
              f"conf {e.get('confidence')} settled={e.get('settled')}{mark}")
    if not directions:
        failures.append("ready offers spatial, but no direction event arrived")
    elif args.expect_azimuth is not None:
        if not judged:
            failures.append(f"no direction event with confidence >= {args.min_confidence}")
        for e in judged:
            err = angle_error(e["azimuth"], args.expect_azimuth)
            if err > args.azimuth_tolerance:
                failures.append(f"direction {e['azimuth']}° is {err:.0f}° from "
                                f"{args.expect_azimuth:.0f}° "
                                f"(tolerance {args.azimuth_tolerance:.0f}°)")
        if args.expect_direction_trigger and not any(
                e.get("trigger") == args.expect_direction_trigger for e in judged):
            failures.append(f"no judged direction event with trigger "
                            f"{args.expect_direction_trigger!r}")
    return failures


def angle_error(a: float, b: float) -> float:
    """Smallest difference between two bearings, in degrees — 355° and 5° are 10° apart."""
    return abs(math.remainder(a - b, 360.0))


def rss_mb(pid: int) -> float:
    out = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)],
                         capture_output=True, text=True).stdout.strip()
    return int(out) / 1024 if out else 0.0


if __name__ == "__main__":
    sys.exit(main())
