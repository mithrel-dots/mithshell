#!/usr/bin/env python3
"""Run real launcher EditableText calls on an isolated Wayland seat and AT-SPI bus.

    python3 scripts/check-native-editable-text.py /path/to/frozen-gtk /path/to/gpui
    python3 scripts/check-native-editable-text.py --gtk-only target/release/mithshell

Requires the native accessibility gate's dependencies plus wl-copy/wl-paste.
Each binary gets a fresh private session per presentation. No network is used.
"""
import json
from pathlib import Path
import runpy
import select
import subprocess
import sys
from functools import partial


HERE = Path(__file__).resolve()


def exercise(native, backend, mode, tree, wire, monitor, daemon, _ime):
    wait, output, ipc = (native[key] for key in ("wait", "output", "ipc"))
    role, state = native["Role"], native["StateType"]
    connector = monitor["name"]

    def client():
        window = json.loads(output("hyprctl", "-j", "activewindow"))
        return (window.get("pid") == daemon.pid and window.get("mapped")
                and not window["xwayland"] and window["title"] == "Mithshell Launcher")

    def mounted():
        layers = json.loads(output("hyprctl", "-j", "layers"))[connector]["levels"]
        owned = [layer for level in layers.values() for layer in level
                 if layer["pid"] == daemon.pid and layer.get("mapped", True)]
        if mode == "integrated":
            return (ipc(daemon.pid, "status")["windows"][connector]["view"] == "search"
                    and any(layer["namespace"] in ("mithshell-island", "mithshell")
                            for layer in owned))
        return any(layer["namespace"] == "mithshell-search" for layer in owned)

    def editor():
        return tree.find("focused launcher editor", lambda node:
                         node.role in (role.ENTRY, role.TEXT, role.COMBO_BOX)
                         and node.has(state.EDITABLE) and node.has(state.FOCUSED))

    def set_clipboard(data, mime="text/plain;charset=utf-8"):
        subprocess.run(["wl-copy", "--type", mime], input=data, check=True, timeout=3,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    def clipboard(expected):
        def check_clipboard():
            result = subprocess.run(["wl-paste", "--no-newline", "--type", "text"],
                                    capture_output=True, timeout=2)
            return result.returncode == 0 and result.stdout == expected.encode()
        wait(f"private clipboard equals {expected!r}", check_clipboard, 3)

    def no_query():
        assert not wire.buffer and not select.select([wire.socket], [], [], .2)[0], (
            "an invalid edit or copy wrote to TarraGon")

    def check_editor(host):
        path = editor().path
        edit = partial(tree.call, path, "EditableText")
        text = partial(tree.call, path, "Text")

        def value(expected):
            wait(f"AT-SPI text is {expected!r}", lambda: text("GetText", "ii", 0, -1) == expected, 2)

        def caret():
            return native["call"](tree.bus, tree.owner, path, native["PROPS"], "Get", "ss",
                                  native["SPI"] + "Text", "CaretOffset")

        def changed(expected, offset):
            wire.expect("query", text=expected)
            value(expected)
            if backend == "gpui":
                assert text("GetNSelections") == 0 and caret() == offset

        sample, selected = "A🙂e\u0301Z", "🙂e\u0301"
        assert edit("SetTextContents", "s", sample)
        wire.expect("query", text=sample)
        value(sample)
        if backend == "gpui":
            # No press has reached this surface yet. A cut cannot delete
            # anything if it cannot submit the clipboard offer.
            assert not edit("CutText", "ii", 1, 4)
            value(sample)
            no_query()
        # A legitimate recent key press supplies the Wayland selection serial.
        output("wtype", "-k", "Home")
        wait("native key reaches this editor", lambda: caret() == 0, 2)
        assert text("AddSelection", "ii", 1, 4)
        wait("selected Unicode scalars", lambda: tuple(text("GetSelection", "i", 0)) == (1, 4), 2)
        assert text("GetText", "ii", 1, 4) == selected
        edit("CopyText", "ii", 1, 4)
        clipboard(selected)
        value(sample)
        no_query()
        if backend == "gpui":
            assert tuple(text("GetSelection", "i", 0)) == (1, 4)

        # Ranges are explicit; the prior selection is not substituted.
        set_clipboard(b"before cut")
        clipboard("before cut")
        output("wtype", "-k", "End")
        wait("cut has a current Wayland serial", lambda: caret() == 5, 2)
        assert text("AddSelection", "ii", 0, 1)
        wait("a different selection", lambda: tuple(text("GetSelection", "i", 0)) == (0, 1), 2)
        assert edit("CutText", "ii", 1, 4)
        changed("AZ", 1)
        clipboard(selected)

        # Paste a real external Wayland offer, not an application-local string.
        external = "🙂o\u0301"
        set_clipboard(external.encode())
        clipboard(external)
        assert edit("PasteText", "i", 1)
        changed("A" + external + "Z", 4)
        assert edit("DeleteText", "ii", 3, 4)
        changed("A🙂oZ", 3)
        assert edit("InsertText", "isi", 2, "!", 1)
        changed("A🙂!oZ", 3)
        # The frozen GTK inserts both scalars for ("éΩ", 2). GPUI follows
        # libatspi's documented byte length, separate from the scalar position.
        assert edit("InsertText", "isi", 2, "éΩ" if backend == "gpui" else "é", 2)
        current = "A🙂é!oZ"
        changed(current, 3)
        if backend == "gpui":
            assert not edit("InsertText", "isi", -1, "!", 1)
            assert not edit("InsertText", "isi", 1, "éΩ", 1)
            assert not edit("InsertText", "isi", 1, "!", -2)
            assert not edit("DeleteText", "ii", 4, 2)
            assert not edit("CutText", "ii", 1, 99)
            assert not edit("PasteText", "i", 99)
            try:
                edit("CopyText", "ii", -1, 4)
            except native["DBusException"] as error:
                assert error.get_dbus_name() == native["DBUS"] + ".Error.Failed", error
            else:
                raise AssertionError("invalid copy accepted")
            value(current)
            assert caret() == 3
            clipboard(external)
            no_query()

        set_clipboard(b"private non-text offer", "application/octet-stream")
        wait("non-text offer reaches the private clipboard", lambda:
             "application/octet-stream" in output("wl-paste", "--list-types"), 3)
        pasted = edit("PasteText", "i", 1)
        if backend == "gpui":
            assert not pasted and caret() == 3
        value(current)
        no_query()
        if backend == "gpui":
            set_clipboard(b"valid prefix \xff")
            wait("invalid UTF-8 offer reaches the private clipboard", lambda:
                 "text/plain;charset=utf-8" in output("wl-paste", "--list-types"), 3)
            assert not edit("PasteText", "i", 1) and caret() == 3
            value(current)
            no_query()
        print(f"PASS {backend} {mode} {host}: EditableText, Unicode selection and private clipboard",
              flush=True)

    ipc(daemon.pid, "search", connector)
    wait("mounted launcher owned by the private daemon", mounted)
    check_editor("mounted")
    output("wtype", "-M", "ctrl", "-M", "shift", "-k", "o")
    wait("focused private detached launcher", client)
    assert not mounted()
    check_editor("detached")
    return []


if __name__ == "__main__":
    if HERE == Path("/editable-gate.py"):
        backend, mode = sys.argv[1:]
        native = runpy.run_path("/gate.py")
        native["main"](partial(exercise, native, backend, mode), presentation=mode)
    else:
        harness = runpy.run_path(str(HERE.with_name("check-native-accessibility.py")))
        if len(sys.argv) == 5 and sys.argv[1] == "--nested":
            harness["nested"](sys.argv[2], HERE, sys.argv[3:])
        if len(sys.argv) != 3:
            sys.exit(__doc__)
        backends = (("gtk", sys.argv[2]),) if sys.argv[1] == "--gtk-only" else zip(
            ("gtk", "gpui"), sys.argv[1:])
        for backend, binary in backends:
            for mode in ("independent", "integrated"):
                if result := harness["run_private"](HERE, binary, backend, mode):
                    sys.exit(result)
