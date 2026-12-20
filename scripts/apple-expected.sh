#!/usr/bin/env bash
# Regenerate (or with --check, verify) the expected output of tests/apple/cases
# from the `pkl` CLI. Each case is a directory with a main.pkl. The expected
# output is never written by hand:
#   expected.json   `pkl eval -f json main.pkl` succeeded
#   expected.error  pkl refused it; the first message of its error
# Usage: scripts/apple-expected.sh [--check] [case...]
set -euo pipefail
cd "$(dirname "$0")/../tests/apple/cases"
shopt -s nullglob

check=0
if [[ ${1:-} == --check ]]; then check=1; shift; fi
PKL=${PKL:-pkl}
want=$(sed -n 's/^pkl = "\(.*\)"/\1/p' ../../../mise.toml)
have=$("$PKL" --version | sed -n 's/^Pkl \([^ ]*\).*/\1/p')
if [[ $have != "$want" ]]; then
  echo "pkl $have found, mise.toml pins $want" >&2
  exit 2
fi

cases=("$@")
if ((${#cases[@]} == 0)); then
  cases=()
  for d in */; do cases+=("${d%/}"); done
fi

bad=0
err=$(mktemp)
trap 'rm -f "$err"' EXIT
for name in "${cases[@]}"; do
  dir=$name
  if out=$(cd "$dir" && "$PKL" eval -f json main.pkl 2>"$err"); then
    file=expected.json
    stale=expected.error
  else
    # The first line after the header names the failure; later lines hold paths.
    out=$(sed -n '2p' "$err")
    file=expected.error
    stale=expected.json
  fi
  if ((check)); then
    if [[ ! -f $dir/$file || -e $dir/$stale || "$out" != "$(cat "$dir/$file")" ]]; then
      echo "stale: $dir" >&2
      bad=1
    fi
  else
    printf '%s\n' "$out" >"$dir/$file"
    rm -f "$dir/$stale"
  fi
done
exit $bad
