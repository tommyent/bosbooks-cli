#!/bin/sh
# Usage: tools/gen-catalog.sh <a BosBooks checkout with its dependencies installed>
# Rewrites catalog.json from that checkout's server code. `git diff catalog.json` then shows what
# changed in the API; with --check it fails when the committed file is out of date.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
out="$here/catalog.json"
[ "${2:-}" = "--check" ] && out="$here/target/catalog.check.json" && mkdir -p "$here/target"
cd "$1"
pnpm exec vpx "$here/tools/gen-catalog.ts" "$out"
[ "${2:-}" != "--check" ] || cmp "$out" "$here/catalog.json"
