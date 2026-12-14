#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# Run as root in an isolated guest with procfs and sysfs mounted.
# Pass the path to the dynamic_debug regression binary as the first argument.
set -eu
test_bin=${1:?missing dynamic_debug test binary}
dir=/sys/kernel/debug
dbg=$dir/dynamic_debug/control
proc=/proc/dynamic_debug/control
test ! -e "$dbg"
mount -t debugfs none "$dir"
trap 'umount "$dir"' EXIT
test "$(stat -c %a "$dir")" = 700
test "$(stat -c %a "$dbg")" = 644
ls "$dir" | grep -qx dynamic_debug
if mkdir "$dir/forbidden" 2>/dev/null; then exit 1; fi
echo 'file chdir.rs =pm' > "$dbg"
grep -q 'chdir.rs:.* =pm$' "$proc"
echo 'file chdir.rs -p' > "$proc"
grep -q 'chdir.rs:.* =m$' "$dbg"
umount "$dir"
trap - EXIT
test ! -e "$dbg"
grep -q 'chdir.rs:.* =m$' "$proc"
echo 'file chdir.rs +l' > "$proc"
mount -t debugfs none "$dir"
trap 'umount "$dir"' EXIT
grep -q 'chdir.rs:.* =ml$' "$dbg"
echo 'file chdir.rs =_' > "$dbg"
TEST_DEBUGFS=1 "$test_bin"
echo DEBUGFS_PASS
