#!/usr/bin/env python3
"""Build and verify the HIP code objects of several AMD targets side by side.

What: for each target, tools/build_hip.py (the C++ kernels, built twice and
compared) and tools/build_rust_amd.py (the shared Rust engine) fill
hip/build/<target>/, and SHA256SUMS.txt there lists the result.
Why: each of those compilers uses a single processor, so one target at a time
leaves the rest of the machine idle.
Look here if: a target fails; every build's output is printed when it ends,
and the other builds still finish.
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import time

ROOT = Path(__file__).resolve().parents[1]


def commands(arch: str) -> list[list[str]]:
    """The builds of one target, the longer one first."""
    return [
        [sys.executable, "tools/build_rust_amd.py", "--arch", arch],
        [sys.executable, "tools/build_hip.py", "--arch", arch, "--check-reproducible"],
    ]


def run(command: list[str]) -> tuple[bool, str, float]:
    started = time.monotonic()
    result = subprocess.run(
        command, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, errors="replace"
    )
    return result.returncode == 0, result.stdout, time.monotonic() - started


def write_checksums(directory: Path) -> str:
    """List every code object as `sha256sum *.hsaco | sort -k2` does."""
    sums = "".join(
        f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n"
        for path in sorted(directory.glob("*.hsaco"))
    )
    (directory / "SHA256SUMS.txt").write_text(sums, encoding="utf-8", newline="\n")
    return sums


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("archs", nargs="+", metavar="arch", help="AMD GPU target, e.g. gfx1100")
    parser.add_argument("--jobs", type=int, default=os.cpu_count() or 1, help="builds at the same time")
    args = parser.parse_args()

    # All Rust builds before the shorter C++ ones, so none is left to run alone.
    queue = [command for pair in zip(*map(commands, args.archs)) for command in pair]
    failed = []
    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        running = {pool.submit(run, command): " ".join(command[1:]) for command in queue}
        for build in as_completed(running):
            passed, output, seconds = build.result()
            print(f"== {running[build]}: {'ok' if passed else 'FAILED'} after {seconds:.0f} s")
            print(output, flush=True)
            if not passed:
                failed.append(running[build])
    if failed:
        print("error: " + "; ".join(sorted(failed)), file=sys.stderr)
        return 1

    for arch in args.archs:
        print(f"== {arch}\n{write_checksums(ROOT / 'hip' / 'build' / arch)}", end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
