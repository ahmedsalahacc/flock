#!/usr/bin/env bash
# Usage: fail_before.sh BASE HEAD
#
# For every golden test added or changed between BASE and HEAD
# (tests/programs/NAME.flk, .out, .err), runs it with the base binary and the
# head binary, exactly as tests/golden.rs does (from the repo root, comparing
# stdout and the whole stderr). Prints one line per test:
#
#   NAME  base:FAIL head:PASS   <- a fix test, as CLAUDE.md requires
#   NAME  base:PASS head:PASS   <- proves nothing about a fix: fine only for
#                                  a guard or coverage test, say which
#   NAME  head:FAIL             <- the PR's own test fails
#
# Also runs every tests/perf program the PR adds or changes on both sides.
# Unit tests (#[test] in src/) can't be checked here: copy a new test into
# the base tree and run `cargo test --lib NAME` there (see SKILL.md).
# Run build.sh first.

source "$(dirname "$0")/lib.sh"

[ $# -eq 2 ] || { echo "usage: fail_before.sh BASE HEAD" >&2; exit 2; }
WORK=$(work_dir "$1" "$2")
[ -x "$(bin "$WORK" base)" ] || { echo "run build.sh $1 $2 first" >&2; exit 2; }
LIMIT=${LIMIT:-120}
TMP=$(mktemp -d)

names=$(git -C "$REPO" diff --name-only "$1" "$2" -- 'tests/programs/*' |
  sed -nE 's#^tests/programs/([^/]*)\.(flk|out|err)$#\1#p' | sort -u)

# Does SIDE's binary give what tests/programs/NAME.{out,err} expect?
golden() {
  local side=$1 name=$2 root="$WORK/head" rc
  (cd "$root" && with_limit "$LIMIT" "$(bin "$WORK" "$side")" run "tests/programs/$name.flk" \
    >"$TMP/out" 2>"$TMP/err")
  rc=$?
  [ $rc -eq 142 ] && { echo TIMEOUT; return; }
  local exp_out="$root/tests/programs/$name.out" exp_err="$root/tests/programs/$name.err"
  if ! diff -q <(tr -d '\r' <"$TMP/out") <(tr -d '\r' <"$exp_out" 2>/dev/null) >/dev/null; then echo FAIL; return; fi
  if [ -f "$exp_err" ]; then
    diff -q <(tr -d '\r' <"$TMP/err") <(tr -d '\r' <"$exp_err") >/dev/null || { echo FAIL; return; }
    [ $rc -ne 0 ] || { echo FAIL; return; }
  elif [ $rc -ne 0 ]; then
    echo FAIL; return
  fi
  echo PASS
}

echo "== golden tests added or changed"
for n in $names; do
  [ -f "$WORK/head/tests/programs/$n.flk" ] || continue
  printf '%-45s base:%-7s head:%s\n' "$n" "$(golden base "$n")" "$(golden head "$n")"
done

perf=$(git -C "$REPO" diff --name-only "$1" "$2" -- 'tests/perf/*.flk')
if [ -n "$perf" ]; then
  echo "== perf programs added or changed (release builds, seconds)"
  for f in $perf; do
    for side in base head; do
      t0=$(now)
      (cd "$WORK/head" && with_limit "$LIMIT" "$(bin "$WORK" $side release)" run "$f" >/dev/null 2>&1)
      rc=$?
      t1=$(now)
      printf '%-45s %s: %6.2fs%s\n' "$(basename "$f")" $side "$(echo "$t1 - $t0" | bc)" \
        "$([ $rc -eq 142 ] && echo ' (stopped at the limit)')"
    done
  done
fi
rm -rf "$TMP"
