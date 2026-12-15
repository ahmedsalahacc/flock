#!/usr/bin/env bash
# Shared helpers for the flock-qa scripts. Source it; don't run it.

set -uo pipefail

REPO="$(git -C "$(dirname "${BASH_SOURCE[0]}")" rev-parse --show-toplevel)"

# Where builds go: $FLOCK_QA_DIR, else a folder under the system temp dir.
qa_root() {
  echo "${FLOCK_QA_DIR:-${TMPDIR:-/tmp}/flock-qa}"
}

# The work folder for one base/head pair: <root>/<base>-<head> (short shas).
work_dir() {
  local base head
  base=$(git -C "$REPO" rev-parse --short "$1") || exit 2
  head=$(git -C "$REPO" rev-parse --short "$2") || exit 2
  echo "$(qa_root)/$base-$head"
}

# The flock binary of one side: bin <work> <base|head> [debug|release]
bin() {
  echo "$1/$2/target/${3:-debug}/flock"
}

# Runs a command with a time limit in seconds (no `timeout` on macOS).
# Exit status 142 means it was stopped by the limit.
with_limit() {
  local secs=$1
  shift
  perl -e 'alarm shift; exec @ARGV' "$secs" "$@"
}

# Seconds since the epoch, with fractions.
now() {
  perl -MTime::HiRes=time -e 'printf "%.4f\n", time'
}
