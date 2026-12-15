#!/usr/bin/env bash
# Usage: compare.sh WORK PROGRAM.flk...
#
# Runs each probe program with the base and the head debug builds and shows
# both outputs (stdout and stderr together). SAME means the PR didn't change
# what the program does; DIFFERENT needs a reason: the PR's intended change,
# or a regression. Programs run from their own folder, with a time limit
# ($LIMIT seconds, default 60). PROFILE=release uses the release builds, for
# programs that print their own `clock()` timings.

source "$(dirname "$0")/lib.sh"

[ $# -ge 2 ] || { echo "usage: compare.sh WORK PROGRAM.flk..." >&2; exit 2; }
WORK=$1
shift
LIMIT=${LIMIT:-60}
for prog in "$@"; do
  dir=$(cd "$(dirname "$prog")" && pwd)
  file=$(basename "$prog")
  b=$(cd "$dir" && with_limit "$LIMIT" "$(bin "$WORK" base "${PROFILE:-debug}")" run "$file" 2>&1; echo "[exit $?]")
  h=$(cd "$dir" && with_limit "$LIMIT" "$(bin "$WORK" head "${PROFILE:-debug}")" run "$file" 2>&1; echo "[exit $?]")
  if [ "$b" = "$h" ]; then
    echo "=== $prog: SAME"
    echo "$h" | head -${LINES_SHOWN:-15}
  else
    echo "=== $prog: DIFFERENT"
    echo "--- base"
    echo "$b" | head -${LINES_SHOWN:-15}
    echo "--- head"
    echo "$h" | head -${LINES_SHOWN:-15}
  fi
done
