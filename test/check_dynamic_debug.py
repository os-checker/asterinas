#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check the serial log of the procfs dynamic_debug.c regression."""

import re
import sys
from pathlib import Path


def check(log):
    log = re.sub(r"\x1b\[[0-9;]*m", "", log)
    lines = re.findall(r"DEBUG\s*:\s*([^\r\n]*raw_fd = 9810[1-7][^\r\n]*)", log)
    location = r"sys_fchdir:kernel/core/src/syscall/chdir\.rs:[1-9][0-9]*: "
    expected = [
        "raw_fd = 98101",
        "aster_core::syscall::chdir: raw_fd = 98102",
        "aster_core::syscall::chdir:" + location + "raw_fd = 98103",
        # 98104 runs with printing disabled. Re-enabling preserves fsl.
        location + "raw_fd = 98105",
        r"\[[0-9]+\] raw_fd = 98106 \[stack: \[[0-9a-f]+(?:, [0-9a-f]+){0,11}\]\]",
        "raw_fd = 98107",
    ]
    if len(lines) != len(expected):
        raise SystemExit(f"unexpected Dynamic Debug messages: {lines}")
    for pattern, line in zip(expected, lines):
        if not re.fullmatch(pattern, line):
            raise SystemExit(f"expected {pattern!r}, got {line!r}")
    print("Dynamic Debug output flags passed")


if __name__ == "__main__":
    check(Path(sys.argv[1]).read_text(errors="replace"))
