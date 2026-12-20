#!/usr/bin/env python3
"""Time a release build with an empty target, then with dependencies already built.

The printed JSON is what benchmark-frontends.py takes as --gpui-build and --rune-build.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import time


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("backend", choices=("gpui", "rune"))
    p.add_argument("checkout", type=Path)
    p.add_argument("fresh_target", type=Path)
    p.add_argument("-j", type=int, default=12)
    p.add_argument("--install", type=Path, help="also copy the clean-build binary here, by atomic rename")
    p.add_argument("--dev", action="store_true",
                   help="also time a clean dev build and an incremental one after touching src/lib.rs")
    opts = p.parse_args()
    target = opts.fresh_target.resolve()
    target.mkdir(parents=True, exist_ok=False)
    env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_INCREMENTAL="0", RUSTC_WRAPPER="",
               CCACHE_DISABLE="1")
    cmd = ["cargo", "build", "--release", "--locked", "--offline", "-j", str(opts.j), "--bin", "mithshell"]

    def timed(cmd=cmd, env=env):
        start = time.perf_counter()
        subprocess.run(cmd, cwd=opts.checkout, env=env, check=True)
        return round(time.perf_counter() - start, 3)

    clean = timed()
    if opts.install:
        part = opts.install.with_name(f".{opts.install.name}.part")
        shutil.copy2(target / "release/mithshell", part)
        part.rename(opts.install)
    noop = timed()
    # This removes only the application artifacts, not any dependency.
    subprocess.run(["cargo", "clean", "--release", "-p", "mithshell", "--locked", "--offline"],
                   cwd=opts.checkout, env=env, check=True)
    warm = timed()
    dev = {}
    if opts.dev:
        command = [arg for arg in cmd if arg != "--release"]
        incremental = dict(env, CARGO_INCREMENTAL="1")
        dev["dev_clean_s"] = timed(command, incremental)
        # Cargo goes by the timestamp, so this rebuilds and relinks without editing the checkout.
        os.utime(opts.checkout / "src/lib.rs")
        dev["dev_touch_s"] = timed(command, incremental)
    print(json.dumps({
        "backend": opts.backend,
        "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=opts.checkout, text=True).strip(),
        "toolchain": subprocess.check_output(["rustc", "--version"], cwd=opts.checkout, text=True).strip(),
        "command": cmd, "clean_target_s": clean, "warm_dependencies_s": warm, "no_change_s": noop, **dev,
        "binary_bytes": (target / "release/mithshell").stat().st_size,
    }, indent=2))


if __name__ == "__main__":
    main()
