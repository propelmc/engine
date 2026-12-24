#!/usr/bin/env bash
# Is this branch slower or bigger than `main` on this Mac? Hosted CI Macs run no VMs, so a pull request
# that touches the engine has this run by hand, and its table in the description.
#
#   tests/perf/mac.sh [--base REF] [ARG …]     # REF: origin/main; ARG: compare.py's, such as --only speed
#
# Builds the working tree and REF (in a worktree below target/perf, kept for the next time), then has
# compare.py run both in turn: some 15 minutes for the speed and 20 for the memory. Leave the Mac alone
# meanwhile: what else runs slows both, but not always both alike.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
target=aarch64-apple-darwin
[ "$(uname -sm)" = "Darwin arm64" ] || { echo "mac.sh: needs a Mac with Apple silicon" >&2; exit 2; }
ref=origin/main
if [ "${1-}" = --base ]; then
  ref=${2:?--base needs a ref}
  shift 2
fi
base=$(git merge-base HEAD "$ref")
perf=$PWD/target/perf
mkdir -p "$perf"

cargo xtask dist --target "$target" >&2
install -m 755 "target/dist/$target/propel-engine" "$perf/head"

if [ "$(cat "$perf/base.commit" 2> /dev/null || true)" != "$base" ]; then
  git worktree prune # target may have been cleaned
  if [ -d "$perf/src" ]; then
    git -C "$perf/src" checkout --quiet --detach "$base"
  else
    git worktree add --quiet --detach "$perf/src" "$base"
  fi
  (cd "$perf/src" && cargo xtask dist --target "$target") >&2
  install -m 755 "$perf/src/target/dist/$target/propel-engine" "$perf/base"
  echo "$base" > "$perf/base.commit"
fi

exec python3 tests/perf/compare.py "$perf/base" "$perf/head" \
  --names "$(git rev-parse --short "$base") (main),$(git rev-parse --short HEAD)$(git diff --quiet HEAD || echo ' + changes')" \
  --report "$perf/report.md" --json "$perf/report.json" "$@"
