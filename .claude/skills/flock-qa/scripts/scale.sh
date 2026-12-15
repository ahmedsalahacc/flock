#!/usr/bin/env bash
# Usage: scale.sh WORK TEMPLATE.flk N1 N2 N3...
#
# Checks how a program's time grows with its input size. TEMPLATE.flk
# contains the placeholder __N__; for each N it is replaced and the result
# timed with the base and head release builds (best of $RUNS, default 3).
#
# Read the head column: when N doubles, time roughly doubling is linear,
# roughly quadrupling is quadratic. Use sizes where the time is well above
# process start-up (> 0.1 s) and stays under $LIMIT (default 120 s).

source "$(dirname "$0")/lib.sh"

[ $# -ge 3 ] || { echo "usage: scale.sh WORK TEMPLATE.flk N..." >&2; exit 2; }
WORK=$1
TEMPLATE=$2
shift 2
grep -q __N__ "$TEMPLATE" || { echo "$TEMPLATE has no __N__" >&2; exit 2; }
dir=$(cd "$(dirname "$TEMPLATE")" && pwd)
stem=$(basename "$TEMPLATE" .flk)
files=()
for n in "$@"; do
  f="$dir/${stem}_$n.flk"
  sed "s/__N__/$n/g" "$TEMPLATE" >"$f"
  files+=("$f")
done
"$(dirname "$0")/timeit.sh" "$WORK" "${files[@]}"
rm -f "${files[@]}"
