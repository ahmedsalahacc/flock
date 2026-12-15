#!/usr/bin/env bash
# Usage: build.sh BASE HEAD
#
# Exports BASE and HEAD (any git refs) into a work folder with `git archive`,
# so the checkout is never touched, and builds both in debug and release.
# Prints the work folder on the last line. Rebuilding an existing pair only
# recompiles what changed.
#
# For a PR: BASE is the head of the PR below it in the stack (or the merge
# base with main), HEAD is the PR's head. Fetch first: `git fetch origin`.

source "$(dirname "$0")/lib.sh"

[ $# -eq 2 ] || { echo "usage: build.sh BASE HEAD" >&2; exit 2; }
WORK=$(work_dir "$1" "$2")
mkdir -p "$WORK"

for side in base head; do
  ref=$1
  [ $side = head ] && ref=$2
  if [ ! -f "$WORK/$side/Cargo.toml" ]; then
    mkdir -p "$WORK/$side"
    git -C "$REPO" archive "$ref" | tar -x -C "$WORK/$side" || exit 1
  fi
  for profile in debug release; do
    flag=""
    [ $profile = release ] && flag="--release"
    echo "== building $side ($ref) $profile" >&2
    (cd "$WORK/$side" && cargo build --locked $flag 2>&1 | grep -E '^(error|warning: unused)|Finished' >&2)
    [ -x "$(bin "$WORK" $side $profile)" ] || { echo "build failed: $side $profile" >&2; exit 1; }
  done
done
echo "$WORK"
