#!/usr/bin/env bash
# Checks that `install-wsl.sh --help` prints the script's whole header comment and nothing else.
#
#   bash scripts/tests/install-wsl-help.sh

set -euo pipefail

script="$(dirname "${BASH_SOURCE[0]}")/../install-wsl.sh"

expected="$(awk 'NR == 1 { next } !/^#/ { exit } { sub(/^# ?/, ""); print }' "$script")"
[ -n "$expected" ] || { echo "FAIL: no header comment found in $script" >&2; exit 1; }

for flag in --help -h; do
  actual="$(bash "$script" "$flag")"
  if [ "$actual" != "$expected" ]; then
    echo "FAIL: install-wsl.sh $flag does not match the header comment (< expected, > printed):" >&2
    diff <(printf '%s\n' "$expected") <(printf '%s\n' "$actual") >&2 || true
    exit 1
  fi
done
echo "PASS: install-wsl.sh --help prints only the header comment"
