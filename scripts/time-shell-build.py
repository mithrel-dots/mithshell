#!/usr/bin/env python3
"""Time a release build with an empty target, then with dependencies already built."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import time


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("backend", choices=("gtk", "gpui"))
    p.add_argument("checkout", type=Path)
    p.add_argument("fresh_target", type=Path)
    p.add_argument("-j", type=int, default=12)
    opts = p.parse_args()
    target = opts.fresh_target.resolve()
    target.mkdir(parents=True, exist_ok=False)
    env = dict(os.environ, CARGO_TARGET_DIR=str(target), CARGO_INCREMENTAL="0", RUSTC_WRAPPER="")
    cmd = ["cargo", "build", "--release", "--locked", "--offline", "-j", str(opts.j), "--bin", "mithshell"]
    if opts.backend == "gpui":
        cmd.extend(["--no-default-features", "--features", "gpui-shell"])

    def timed():
        start = time.perf_counter()
        subprocess.run(cmd, cwd=opts.checkout, env=env, check=True)
        return round(time.perf_counter() - start, 3)

    clean = timed()
    noop = timed()
    # This removes only the application artifacts, not any dependency.
    subprocess.run(["cargo", "clean", "--release", "-p", "mithshell", "--locked", "--offline"],
                   cwd=opts.checkout, env=env, check=True)
    warm = timed()
    print(json.dumps({
        "backend": opts.backend,
        "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=opts.checkout, text=True).strip(),
        "command": cmd, "clean_target_s": clean, "warm_dependencies_s": warm, "no_change_s": noop,
        "binary_bytes": (target / "release/mithshell").stat().st_size,
    }, indent=2))


if __name__ == "__main__":
    main()
