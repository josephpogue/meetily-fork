#!/bin/bash
# The `full` tier: `bun test` in frontend/ and the Python tests of the scripts. TEST_GATE_FILES (set when the gate
# splits the run) narrows them to those files.
set -eu
ts=() py=()
if [ "${TEST_GATE_MODE:-}" = part ]; then
  while IFS= read -r f; do
    case "$f" in
      frontend/*) ts+=("./${f#frontend/}") ;;
      scripts/*) py+=("$f") ;;
    esac
  done <<<"$TEST_GATE_FILES"
else
  ts=(.)
  py=(scripts/test_*.py scripts/assistant-backfill/test_*.py)
fi
rc=0
if [ "${#ts[@]}" -gt 0 ]; then
  if [ "${ts[0]}" = . ]; then (cd frontend && bun test) || rc=1; else (cd frontend && bun test "${ts[@]}") || rc=1; fi
fi
for f in "${py[@]+"${py[@]}"}"; do
  (cd "$(dirname "$f")" && python3 -m unittest "$(basename "$f" .py)") || rc=1
done
exit "$rc"
