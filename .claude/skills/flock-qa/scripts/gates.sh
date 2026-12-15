#!/usr/bin/env bash
# Usage: gates.sh WORK
#
# Runs the CI checks (fmt, clippy, test) on the head build in WORK.

source "$(dirname "$0")/lib.sh"

[ $# -eq 1 ] || { echo "usage: gates.sh WORK" >&2; exit 2; }
cd "$1/head" || exit 2
status=0
echo "== cargo fmt --all --check"
cargo fmt --all --check >/dev/null 2>&1 && echo ok || { echo FAILED; status=1; }
echo "== cargo clippy"
out=$(cargo clippy --all-targets --locked -- -D warnings 2>&1)
if echo "$out" | grep -q '^error'; then echo "$out" | grep -A8 '^error' | head -60; status=1; else echo ok; fi
echo "== cargo test"
out=$(cargo test --locked 2>&1)
echo "$out" | grep -E '^test result|FAILED|panicked'
echo "$out" | grep -q 'FAILED\|^error' && status=1
exit $status
