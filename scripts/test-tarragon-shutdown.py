#!/usr/bin/env python3
r"""Run each case against a fresh compositor, from the repository root:

    python3 scripts/run-outside-dismiss-hyprland.py --private-client \
        python3 -B scripts/test-tarragon-shutdown.py resume /absolute/path/to/mithshell

Repeat with `stall` and `isolated` (--no-global-services) instead of `resume`.
Uses the native smoke fixture's socket checks, sandbox, private bus and daemon.
"""
from functools import partial
import importlib
import json
import os
from pathlib import Path
import select
import signal
import socket
import sys
import time
from unittest.mock import patch

smoke = importlib.import_module("smoke-shell")


def stop_compositor(compositor):
    # Only the harness compositor is stopped. The daemon takes its
    # normal Wayland-disconnect → event-loop return → shutdown path.
    signal.pidfd_send_signal(compositor, signal.SIGTERM)
    assert select.select([compositor], [], [], 3)[0], "private compositor did not exit"


def isolated(compositor, binary, config, connector, server, process):
    smoke.wait("private IPC socket", lambda: Path(os.environ["MITHSHELL_SOCKET"]).is_socket(),
               process=process)
    state = json.loads(smoke.output(binary, "status", "--json"))["data"]
    assert state["backend"] in ("rune", "gpui") and not state["tarragon"]["connected"]
    stop_compositor(compositor)
    assert process.wait(timeout=3) == 1, "Wayland disconnect must surface as a daemon error"
    assert not select.select([server], [], [], 0)[0], "disabled listener contacted TarraGon"
    print("PASS: --no-global-services exited without contacting TarraGon")


def exercise(case, compositor, binary, config, monitor, desktop, server, process):
    name = monitor["name"]

    def search_mapped():
        return any(connector == name for connector, _ in smoke.mapped_layers(smoke.SEARCH, ("2", "3")))

    def connected():
        state = json.loads(smoke.output(binary, "status", "--json"))["data"]
        return state["tarragon"]["connected"] and name in state["windows"]

    with server.accept()[0] as peer, peer.makefile("rb") as incoming:
        peer.settimeout(8)
        assert json.loads(incoming.readline())["type"] == "status"
        smoke.wait("connected island", connected, process=process)
        smoke.output(binary, "search", "--monitor", name)
        smoke.wait("focused launcher layer", search_mapped)
        smoke.output("wtype", "x")
        assert json.loads(incoming.readline())["text"] == "x"

        # Forgetting an acknowledged query writes its ID back in an End. The
        # frame exceeds the UNIX send buffer; peek proves the write has begun.
        query_id = "q" * (4 * 1024 * 1024)
        peer.sendall(json.dumps({"type": "ack", "query_id": query_id}).encode() + b"\n")
        smoke.output("wtype", "-k", "BackSpace")
        assert peer.recv(32, socket.MSG_PEEK).startswith(b'{"type":"end","query_id":"')
        smoke.output("wtype", "queued", "-k", "Escape")
        smoke.wait("queued keys delivered through Escape", lambda: not search_mapped())
        assert b"\n" not in peer.recv(len(query_id) + 128, socket.MSG_PEEK), "End fit in send buffer"

        started = time.monotonic()
        stop_compositor(compositor)
        if case == "resume":
            time.sleep(.65)  # longer than the shell's 200 ms quit-observer allowance
            assert process.poll() is None, "daemon exited before the peer resumed reading"
            assert json.loads(incoming.readline()) == {"type": "end", "query_id": query_id}
            assert json.loads(incoming.readline()) == {"type": "detach", "client_id": "mithshell"}
            assert incoming.read(1) == b"", "traffic after detach"

        # Five seconds for the whole transport shutdown, plus scheduling and
        # wrapper exit; two successive five-second write timeouts must fail.
        assert process.wait(timeout=max(0, started + 7 - time.monotonic())) == 1
        if case == "stall":
            assert time.monotonic() - started >= 4, "daemon abandoned the stalled write early"
        print(f"PASS: {case} with an in-flight End and queued searches; daemon reported display loss")


if __name__ == "__main__":
    if len(sys.argv) != 3 or sys.argv[1] not in ("resume", "stall", "isolated"):
        sys.exit(__doc__)
    case = sys.argv.pop(1)
    if not (pid := os.environ.get("MITHSHELL_NESTED_PID")):
        sys.exit("requires run-outside-dismiss-hyprland.py --private-client")
    compositor = os.pidfd_open(int(pid))
    try:
        if f"PPid:\t{os.getppid()}" not in Path(f"/proc/{pid}/status").read_text().splitlines():
            sys.exit("the compositor and fixture must both be children of the private harness")
        # smoke.main verifies both Wayland and Hyprland sockets belong to this
        # PID before it starts the sandbox and invokes the scenario.
        if case == "isolated":
            sys.argv.insert(1, "--offline-commands")
            scenario = patch.object(smoke, "offline_commands", partial(isolated, compositor))
        else:
            scenario = patch.object(smoke, "exercise", partial(exercise, case, compositor))
        with scenario:
            smoke.main()
    finally:
        os.close(compositor)
