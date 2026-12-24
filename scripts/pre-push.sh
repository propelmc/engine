#!/usr/bin/env bash
# The checks CI runs on every push, run locally before pushing (any host with a Rust toolchain).
#
#   scripts/pre-push.sh                # everything this host can run; missing tools are skipped
#   scripts/pre-push.sh --fast         # no cross-target clippy (minutes when its cache is cold)
#   scripts/pre-push.sh --strict       # a skipped check fails the run (all tools required)
#   scripts/pre-push.sh --shell-only   # the shell checks alone (ci.yml's lint job runs this)
#
# The git hook (.githooks/pre-push, installed by scripts/install-hooks.sh) runs it with --hook:
# it reads the refs being pushed from stdin and runs the Rust checks only when a pushed file can
# change what cargo builds or tests, and shellcheck only when a pushed file is a shell script, so
# a docs push takes seconds. PROPEL_PRE_PUSH_FAST=1 makes the hook --fast; `git push --no-verify`
# skips it. Like a manual run, it checks the working tree, not the pushed commits.
#
# What it runs, mirroring .github/workflows:
#   privacy      scripts/privacy-check.sh on tracked files and on every commit in HEAD (ci.yml)
#   fmt          cargo fmt --all --check (ci.yml, macos.yml)
#   clippy       cargo clippy --workspace --all-targets -D warnings, on this host (ci.yml, …)
#   test         cargo test --workspace (ci.yml, macos.yml; windows.yml's on a Windows host)
#   cross        clippy for aarch64/x86_64-unknown-linux-musl and x86_64-pc-windows-gnu through
#                cargo-zigbuild (needs cargo-zigbuild, zig and the rustup targets)
#   shell        bash -n and shellcheck -x on every script (ci.yml's lint job)
#
# Not covered (CI or a KVM host only): the coverage of new modules (ci.yml: `cargo xtask
# coverage-gate` over a `cargo llvm-cov` report), the PR title (pr-title.yml), the KVM
# integration tests (kvm-it.yml: dispatch the affected ones with `gh workflow run kvm-it.yml
# --ref BRANCH -f only="it15w it17"`), the root-only `--ignored` tests, tests on real Windows and
# macOS, and the reproducible jar builds (`cargo xtask agent --check`, also `flush-plugin`,
# `renew-agent` and `load-agent`; they need the pinned JDK).
set -uo pipefail

fast=0
strict=0
hook=0
shell_only=0
for a in "$@"; do
  case $a in
    --fast) fast=1 ;;
    --strict) strict=1 ;;
    --hook) hook=1 ;;
    --shell-only) shell_only=1 ;;
    -h | --help)
      sed -n '2,/^set -uo/p' "$0" | sed '$d; s/^# \{0,1\}//'
      exit 0
      ;;
    --*)
      echo "pre-push: unknown option $a (see --help)" >&2
      exit 2
      ;;
    *) ;; # a git hook's remote name and URL
  esac
done

cd "$(git rev-parse --show-toplevel)" || exit 2
# A hook inherits the repository git exports to it (GIT_DIR: in a linked worktree an absolute
# path; GIT_INDEX_FILE, GIT_CONFIG_PARAMETERS, …). Every git below finds the repository from the
# working directory instead, and a test that runs git in a temp repository of its own must never
# reach this one through them: every variable git itself names as tying it to one repository.
# shellcheck disable=SC2046 # one variable name per word
unset $(git rev-parse --local-env-vars)
cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
case ":$PATH:" in *":$cargo_bin:"*) ;; *) [ -d "$cargo_bin" ] && PATH="$cargo_bin:$PATH" ;; esac

case "$(uname -s)" in
  MINGW* | MSYS* | CYGWIN*) host=windows ;;
  Darwin) host=macos ;;
  *) host=linux ;;
esac

results=()
failed=0
skipped=0

# `pushed_files`: every path the refs on stdin (git's `<local ref> <local oid> <remote ref>
# <remote oid>` lines) change against what the remote has, a move as both of its paths; `*`
# when that can't be told.
pushed_files() {
  local _lref lsha _rref rsha base
  while read -r _lref lsha _rref rsha; do
    case $lsha in *[!0]*) ;; *) continue ;; esac # a deletion pushes nothing
    case $rsha in
      *[!0]*) base=$rsha ;;
      *) base= ;; # a new branch: compare with the remote's default branch
    esac
    if [ -z "$base" ] || ! git cat-file -e "$base^{commit}" 2> /dev/null; then
      base=$(git merge-base "$lsha" origin/HEAD 2> /dev/null || git merge-base "$lsha" origin/main 2> /dev/null) || {
        echo '*'
        return
      }
    fi
    git diff --name-only --no-renames "$base" "$lsha" || echo '*'
  done
}

# `affects_rust PATH`: whether a change to PATH can change what cargo builds or tests. Rust
# embeds or reads files of any kind under the crates and the guest, asset, Lima and WSL
# directories, and propel-core's resume-word test scans every .rs, .sh, .toml, .yml and .json in
# the tree; what is left is a file of another kind elsewhere (docs, Markdown, the examples' Java).
affects_rust() {
  case $1 in
    crates/* | xtask/* | guest/* | assets/* | lima/* | wsl/* | .cargo/*) return 0 ;;
    *.rs | *.sh | *.toml | *.yml | *.json | Cargo.lock) return 0 ;;
    *.md | *.py | *.java | *.xml | *.properties | *.txt | LICENSE* | .gitignore | .gitattributes) return 1 ;;
    *) return 0 ;;
  esac
}

# `is_shell PATH`: whether PATH is one of the scripts the shell checks read.
is_shell() {
  case $1 in
    *.sh | .githooks/*) return 0 ;;
    *) return 1 ;;
  esac
}

rust=1
shell=1
if [ "$hook" = 1 ]; then
  [ "${PROPEL_PRE_PUSH_FAST:-0}" = 1 ] && fast=1
  rust=0
  shell=0
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    affects_rust "$f" && rust=1
    is_shell "$f" && shell=1
  done < <(pushed_files)
fi

# `step NAME COMMAND…`: runs COMMAND, recording pass or fail with its time.
step() {
  local name=$1 t0 rc
  shift
  printf '\n\033[1m== %s\033[0m: %s\n' "$name" "$*"
  t0=$(date +%s)
  "$@"
  rc=$?
  if [ "$rc" = 0 ]; then
    results+=("ok    $name ($(($(date +%s) - t0)) s)")
  else
    results+=("FAIL  $name (exit $rc)")
    failed=$((failed + 1))
  fi
}

# `skip NAME WHY`: records a check this host can't run.
skip() {
  printf '\n\033[1m== %s\033[0m: skipped: %s\n' "$1" "$2"
  results+=("skip  $1: $2")
  skipped=$((skipped + 1))
}

have() { command -v "$1" > /dev/null 2>&1; }

# `rust_checks`: fmt, clippy and the tests on this host, then clippy for the cross targets
# installed: one cargo run for all of them (separate runs would wait on each other's build lock),
# and the guest init (Linux only) on the musl targets in a second.
rust_checks() {
  step fmt cargo fmt --all --check
  if [ "$host" = windows ]; then
    step clippy cargo clippy --workspace --exclude propel-guest-init --all-targets -- -D warnings
    step test cargo test --workspace --exclude propel-guest-init --no-fail-fast
  else
    step clippy cargo clippy --workspace --all-targets -- -D warnings
    step test cargo test --workspace
  fi
  if [ "$fast" = 1 ]; then
    skip cross "--fast"
    return
  fi
  if ! have cargo-zigbuild || ! have zig; then
    skip cross "needs cargo-zigbuild and zig on PATH (cargo install cargo-zigbuild; zig from ziglang.org)"
    return
  fi
  local installed t all=() musl=()
  installed=$(rustup target list --installed 2> /dev/null || true)
  for t in aarch64-unknown-linux-musl x86_64-unknown-linux-musl x86_64-pc-windows-gnu; do
    if ! grep -qx "$t" <<< "$installed"; then
      skip "cross $t" "rustup target add $t"
      continue
    fi
    all+=(--target "$t")
    case $t in *-musl) musl+=(--target "$t") ;; esac
  done
  if [ "${#all[@]}" -gt 0 ]; then
    step cross cargo-zigbuild clippy --workspace --exclude propel-guest-init --all-targets "${all[@]}" -- -D warnings
  fi
  if [ "${#musl[@]}" -gt 0 ]; then
    step "cross guest init" cargo-zigbuild clippy -p propel-guest-init --all-targets "${musl[@]}" -- -D warnings
  fi
}

# `shell_checks`: bash -n and shellcheck over every script (ci.yml's lint job runs these alone).
shell_checks() {
  local scripts=(tests/it/*.sh scripts/*.sh .githooks/* examples/*/*.sh .github/actions/*/*.sh third_party/*/*.sh)
  # shellcheck disable=SC2016 # expanded by the inner bash
  step "shell syntax" bash -c 'for f in "$@"; do bash -n "$f" || exit 1; done' _ "${scripts[@]}"
  if [ "$shell" = 0 ]; then
    skip shellcheck "the push changes no shell script"
  elif have shellcheck; then
    step shellcheck shellcheck -x "${scripts[@]}"
  else
    skip shellcheck "install shellcheck"
  fi
}

if [ "$shell_only" = 0 ]; then
  step "privacy (files)" scripts/privacy-check.sh
  step "privacy (commits)" scripts/privacy-check.sh --commits HEAD
  if [ "$rust" = 1 ]; then
    rust_checks
  else
    skip rust "the push changes nothing cargo builds or tests"
  fi
fi
shell_checks

printf '\n\033[1m== summary\033[0m\n'
printf '  %s\n' "${results[@]}"
if [ "$failed" -gt 0 ]; then
  echo "pre-push: $failed check(s) failed"
  exit 1
fi
if [ "$strict" = 1 ] && [ "$skipped" -gt 0 ]; then
  echo "pre-push: $skipped check(s) skipped (--strict)"
  exit 1
fi
if [ "$skipped" -gt 0 ]; then
  echo "pre-push: all run checks passed ($skipped skipped)"
else
  echo "pre-push: all checks passed"
fi
