#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Verify the messages emitted by the Dynamic Debug regression in qemu.log."""

import argparse
import re
from pathlib import Path


def check(lines, backend):
    # Match only the descriptors reserved by dynamic_debug.c. Other tests and
    # the guest assertion messages also print to this console.
    ansi = re.compile(r"\x1b\[[0-9;]*m")
    prefix = {"procfs": "9810", "debugfs": "9820"}[backend]
    message = re.compile(rf"\bDEBUG[ \t]*:[ \t]*(.*raw_fd = {prefix}[1-7]\b.*)")
    location = r"sys_fchdir:kernel/core/src/syscall/chdir\.rs:[1-9][0-9]*: "
    fd = f"raw_fd = {prefix}"
    module = "aster_core::syscall::chdir:"
    expected = [
        fd + "1",
        module + " " + fd + "2",
        module + location + fd + "3",
        # The fourth call runs with printing disabled. Re-enabling preserves fsl.
        location + fd + "5",
        r"\[[0-9]+\] " + fd + r"6 \[stack: \[[0-9a-f]+(?:, [0-9a-f]+){0,11}\]\]",
        fd + "7",
    ]
    count = 0
    for number, line in enumerate(lines, 1):
        if "raw_fd" not in line:
            continue
        match = message.search(ansi.sub("", line.rstrip("\r\n")))
        if not match:
            continue
        actual = match[1]
        if count == len(expected):
            raise SystemExit(f"{backend} line {number}: extra Debug message {actual!r}")
        if not re.fullmatch(expected[count], actual):
            raise SystemExit(
                f"{backend} line {number}: expected {expected[count]!r}, got {actual!r}"
            )
        count += 1
    if count != len(expected):
        raise SystemExit(f"{backend}: missing Debug message matching {expected[count]!r}")
    print(f"{backend}: Dynamic Debug output flags passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("log", type=Path)
    parser.add_argument(
        "--backend", choices=["procfs", "debugfs", "both"], default="procfs"
    )
    args = parser.parse_args()
    backends = ["procfs", "debugfs"] if args.backend == "both" else [args.backend]
    for backend in backends:
        with args.log.open(errors="replace") as log:
            check(log, backend)
