#!/usr/bin/env bash
# Every file that carries isb's version says what Cargo.toml says. CI runs
# this, so a bump that misses a file fails on the PR and not on the tag, after
# the GitHub release and before npm and PyPI. scripts/bump.sh writes them all.
set -euo pipefail
cd "$(dirname "$0")/.."

v=$(grep -m1 '^version = ' Cargo.toml | cut -d'"' -f2)
bad=0
# expect FILE COUNT VERSIONS: the COUNT versions found in FILE are all $v.
# COUNT is "any" where the file may rightly hold none.
expect() {
  local found n
  found=$(grep . <<<"$3" || true)
  n=$(grep -c . <<<"$found" || true)
  if { [ "$2" != any ] && [ "$n" != "$2" ]; } || grep . <<<"$found" | grep -qvxF "$v"; then
    printf '%s: want %s of %s, found: %s\n' "$1" "$2" "$v" "$(echo $found)" >&2
    bad=1
  fi
}

expect Cargo.toml 6 "$(sed -nE 's/^isb-[a-z]+ = \{ path = .*version = "=([^"]+)".*/\1/p' Cargo.toml)"
expect Cargo.lock 7 "$(grep -A1 -E '^name = "isb(-[a-z]+)?"$' Cargo.lock | sed -nE 's/^version = "(.*)"$/\1/p')"
for f in sdk/python/pyproject.toml sdk/typescript/package.json \
  sdk/typescript/npm/*/package.json sdk/alchemy/package.json; do
  expect "$f" 1 "$(sed -nE 's/^(version = |  "version": )"([^"]+)",?$/\2/p' "$f")"
done
f=sdk/python/src/isb/__init__.py
expect "$f" 1 "$(sed -nE 's/^__version__ = "(.*)"$/\1/p' "$f")"
f=sdk/python/uv.lock
expect "$f" 1 "$(grep -A1 '^name = "isb-sdk"$' "$f" | sed -nE 's/^version = "(.*)"$/\1/p')"
# The platform packages: what the SDK asks for, and whatever its lockfile
# resolved (nothing, until this version is on npm).
for f in sdk/typescript/package.json sdk/typescript/bun.lock; do
  expect "$f" 2 "$(sed -nE 's/^ *"@execution-associates\/isb-linux-[a-z0-9]+": "([^"]+)",?$/\1/p' "$f")"
done
f=sdk/typescript/bun.lock
expect "$f resolved" any "$(grep -oE '"@execution-associates/isb-linux-[a-z0-9]+@[^"]+' "$f" | sed 's/.*@//' || true)"
for f in sdk/python/tests/test_unit.py docs/reference/rpc.md; do
  expect "$f" any "$(grep -oE '\{"isb": ?"[^"]+", ?"protocol": ?1\}' "$f" | cut -d'"' -f4 || true)"
done

[ "$bad" = 0 ] && echo "versions agree: $v"
exit "$bad"
