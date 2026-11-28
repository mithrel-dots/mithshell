#!/usr/bin/env python3
"""Check theme image errors over real CLI/daemon IPC. Each file/mode gets a fresh private daemon.

    python3 -B scripts/check-wallpaper.py --gtk "$GTK_BIN" --gpui "$GPUI_BIN"

Uses the check-native-parity.py sandbox and Python 3.11+. Use e.g. --gate transient-truncated
to run one case. A complete 8193x1 PNG crosses the 8192-pixel limit using only one scanline.
Recovery uses a solid PNG named .jpg via a private symlink: the CLI resolves the link and
the daemon must detect the content and extract the actual color.
"""
from functools import partial
import hashlib
import importlib
import json
import os
from pathlib import Path
import resource
import select
import socket
import subprocess
import sys
import tomllib

from PIL import Image

sys.dont_write_bytecode = True
native = importlib.import_module("check-native-parity")
require = native.require
SEED = "#504172"
COLOR = "#109844"


def check(ctx, case, persistent, evidence):
    pid, _ = ctx.daemon_peer
    with Path(f"/proc/{pid}/exe").open("rb") as binary:
        evidence["sha256"] = hashlib.file_digest(binary, "sha256").hexdigest()
    evidence["pid"] = pid
    socket_path = Path(os.environ["MITHSHELL_SOCKET"])
    identity = socket_path.stat()

    def status():
        with socket.socket(socket.AF_UNIX) as sock:
            sock.settimeout(2)
            sock.connect(str(socket_path))
            require(native.peer_credentials(sock) == ctx.daemon_peer and os.path.samestat(identity, socket_path.stat()),
                    "daemon peer or IPC socket changed")
        return ctx.status()

    def current():
        return json.loads(ctx.cli("theme", "current", "--json"))["data"]

    state_dir = Path(os.environ["XDG_STATE_HOME"]) / "mithshell"
    override = state_dir / "theme.toml"
    exported = state_dir / "palette.json"
    require(ctx.cli("theme", "set", "--color", SEED, "--persist").strip() == b"theme override saved",
            "could not seed the durable override")
    original, saved, published = current(), override.read_bytes(), exported.read_bytes()
    require(original["source"] == SEED and json.loads(published) == original
            and tomllib.loads(saved.decode())["source"] == {"kind": "color", "value": SEED},
            "seed palette and durable state disagree")

    good = ctx.runtime / "green.jpg"
    Image.new("RGB", (8, 8), COLOR).save(good, format="PNG")
    link = ctx.runtime / "wallpaper-link.png"
    link.symlink_to(good.name)
    path = ctx.runtime / f"{case}.png"
    if case == "truncated":
        path.write_bytes(good.read_bytes()[:33])  # Complete PNG header, no image data.
    elif case == "corrupt":
        path.write_bytes(b"not an image\n")
    else:
        Image.new("RGB", (8193, 1), COLOR).save(path)
    flags = ["--persist"] if persistent else []
    invalid = evidence["invalid"] = {"file": path.name}
    expected_error = f"failed to read theme image {path}"

    def settled():
        state = status()
        theme = state["theme"]
        invalid.update(pending=theme["pending"], error=theme["error"], palette_preserved=state["palette"] == original)
        return theme["pending"] is False and (theme["error"] is not None or not invalid["palette_preserved"])

    pidfd = os.pidfd_open(pid)
    try:
        try:
            result = subprocess.run([ctx.binary, "theme", "set", "--image", path, *flags],
                                    capture_output=True, text=True, timeout=7)
            reply = (result.stderr or result.stdout).strip()
            invalid.update(cli_exit=result.returncode, reply=reply)
            if persistent:
                require(settled(), "persistent request returned before terminal status")
                require(result.returncode != 0 and expected_error in reply, "expected a synchronous image error")
            else:
                require(result.returncode == 0 and result.stdout.strip() == "theme generation started",
                        "expected dispatch acknowledgement")
                native.wait("terminal status for dispatched image", settled)
            error = invalid["error"] or ""
            require(expected_error in error and (case != "wide" or "limit" in error.lower()),
                    f"expected an image error for {path.name}; got {error!r}")
            require(invalid["palette_preserved"] and current() == original, "live palette changed on failure")
        finally:
            invalid["override_preserved"] = override.is_file() and override.read_bytes() == saved
            invalid["export_preserved"] = exported.is_file() and exported.read_bytes() == published
        require(invalid["override_preserved"] and invalid["export_preserved"], "failure changed durable state")

        reply = ctx.cli("theme", "set", "--image", link, *flags).decode().strip()
        require(reply == ("theme override saved" if persistent else "theme generation started"),
                f"valid image: {reply}")

        def recovered():
            state = status()
            theme, palette = state["theme"], state["palette"]
            evidence["recovery"] = {"reply": reply, "source": palette["source"], **theme}
            if theme["pending"] is False and theme["error"] is None and palette["source"] == COLOR:
                return palette

        palette = recovered() if persistent else native.wait("valid image clears the previous error", recovered)
        require(palette and palette == current() == json.loads(exported.read_bytes()),
                "valid image did not publish the source-correlated palette")
        if persistent:
            source = tomllib.loads(override.read_text())["source"]
            require(source == {"kind": "image", "path": str(good)}, "did not persist the canonical image target")
        else:
            require(override.read_bytes() == saved, "valid transient image overwrote durable state")
        evidence["recovery"]["override"] = "canonical image target saved" if persistent else "original bytes retained"
    finally:
        try:
            status()
            evidence["same_socket_usable"] = True
        except (OSError, subprocess.SubprocessError, ValueError, KeyError, AssertionError) as exc:
            evidence.update(same_socket_usable=False, ipc_error=str(exc))
        # An abort can close IPC just before the process has fully exited.
        grace = 0 if evidence["same_socket_usable"] else 2
        evidence["pid_alive"] = not select.select([pidfd], [], [], grace)[0]
        os.close(pidfd)
    require(evidence["pid_alive"] and evidence["same_socket_usable"], "original daemon or socket was lost")


if __name__ == "__main__":
    evidence = {}
    native.HERE, native.__doc__ = Path(__file__).resolve(), __doc__
    native.GATES = {f"{mode}-{case}": partial(check, case=case, persistent=mode == "persistent", evidence=evidence)
                    for mode in ("transient", "persistent") for case in ("corrupt", "truncated", "wide")}
    if sys.argv[1:2] != ["--inside"]:
        sys.exit(native.main())

    backend, binary, gate_name = sys.argv[2:]
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    record = {"binary": binary, "ok": True, "evidence": evidence}
    try:
        native.inside(backend, binary, gate_name)
    except Exception as exc:
        record.update(ok=False, error=str(exc))
    if "pid" in evidence:  # Only read logs from a fixture whose IPC peer was verified.
        log = Path(os.environ["XDG_RUNTIME_DIR"]) / "shell.log"
        with log.open(errors="replace") as lines:
            panics = [line.strip() for line in lines
                      if "panicked at" in line or "Task polled after completion" in line or "fatal runtime error:" in line]
        evidence["panic_log"] = panics[:6]
        if panics:
            record["ok"] = False
            record.setdefault("error", "panic in daemon log")
    print(json.dumps(record))
    sys.exit(int(not record["ok"]))
