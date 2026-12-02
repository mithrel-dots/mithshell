#!/usr/bin/python3
"""Test-only wpctl/pactl. Reads and writes only a disposable fixture directory."""
import os
from pathlib import Path
import sys
import time

runtime = Path(os.environ["XDG_RUNTIME_DIR"])
root = runtime / "test-audio"
if runtime != Path.home() or not runtime.is_absolute() or not root.is_dir():
    sys.exit("refusing to run outside the private audio fixture")

program, *args = sys.argv
if Path(program).name == "pactl" and args == ["subscribe"]:
    with os.fdopen(os.open(root / "events", os.O_RDWR), "rb", buffering=0) as events:
        (root / "subscribed").touch()
        while events.read(1):
            print("Event 'change' on sink #0", flush=True)
    sys.exit()

if Path(program).name != "wpctl" or args[1:2] != ["@DEFAULT_AUDIO_SINK@"]:
    sys.exit("unsupported fixture command")
attempts = root / "timed-attempts"
if args[0] in ("set-volume", "set-mute") and attempts.exists():
    with attempts.open("a") as log:
        print(time.monotonic_ns(), *args, file=log)
try:
    volume, mute = map(int, (root / "state").read_text().split())
except FileNotFoundError:
    sys.exit("fixture has no default sink")
if args[0] == "get-volume":
    print(f"Volume: {volume / 100:.2f}" + (" [MUTED]" if mute else ""))
    sys.exit()
if args[0] == "set-volume":
    volume = int(args[2].removesuffix("%"))
    assert 0 <= volume <= 100
elif args[0] == "set-mute" and args[2] in {"toggle", "0"}:
    mute = int(not mute) if args[2] == "toggle" else 0
else:
    sys.exit("unsupported fixture mutation")

temp = root / f"state.{os.getpid()}"
temp.write_text(f"{volume} {mute}\n")
temp.replace(root / "state")
with (root / "mutations").open("a") as log:
    print(args[0], args[2], file=log)
with os.fdopen(os.open(root / "events", os.O_NONBLOCK | os.O_WRONLY), "wb") as events:
    events.write(b"1")
