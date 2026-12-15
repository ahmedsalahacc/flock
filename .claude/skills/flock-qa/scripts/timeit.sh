#!/usr/bin/env bash
# Usage: timeit.sh WORK PROGRAM.flk...
#
# Times each program with the base and head release builds: the best of
# $RUNS runs (default 3), with a limit of $LIMIT seconds (default 120).
# Prints base, head and head/base. A ratio well above 1 on a program that
# should be unaffected is a performance regression.
#
# For timings inside one program, print `clock()` differences from Flock
# itself and run it through compare.sh with the release builds instead:
#   PROFILE=release compare.sh WORK prog.flk   (see SKILL.md)

source "$(dirname "$0")/lib.sh"

[ $# -ge 2 ] || { echo "usage: timeit.sh WORK PROGRAM.flk..." >&2; exit 2; }
WORK=$1
shift
RUNS=${RUNS:-3}
LIMIT=${LIMIT:-120}

best() { # side prog
  local min="" t0 t1 t rc dir file
  dir=$(cd "$(dirname "$2")" && pwd)
  file=$(basename "$2")
  for _ in $(seq "$RUNS"); do
    t0=$(now)
    (cd "$dir" && with_limit "$LIMIT" "$(bin "$WORK" "$1" release)" run "$file" >/dev/null 2>&1)
    rc=$?
    t1=$(now)
    [ $rc -eq 142 ] && { echo "${LIMIT}+"; return; }
    t=$(echo "$t1 - $t0" | bc)
    if [ -z "$min" ] || [ "$(echo "$t < $min" | bc)" = 1 ]; then min=$t; fi
  done
  printf '%.3f\n' "$min"
}

printf '%-40s %10s %10s %8s\n' program base head ratio
for prog in "$@"; do
  b=$(best base "$prog")
  h=$(best head "$prog")
  ratio="-"
  case "$b$h" in
    *+*) ;;
    *) [ "$(echo "$b > 0" | bc)" = 1 ] && ratio=$(printf '%.2f' "$(echo "scale=4; $h / $b" | bc)") ;;
  esac
  printf '%-40s %10s %10s %8s\n' "$(basename "$prog")" "$b" "$h" "$ratio"
done
