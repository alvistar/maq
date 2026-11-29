#!/bin/sh
# SPDX-License-Identifier: Apache-2.0 OR MIT
# Compile a Quint model once to TLA+ and check it with tla-mc, the explicit-state checker written in Rust.
# Generalised from N-AndGroup/nand-update-agent models/tlamc.sh and candidates.sh at 37d11ee (its #138).
#
#   tlamc.sh install
#       Build the pinned tla-mc once per machine, shared by every repo and worktree. Needs cargo.
#   tlamc.sh compile <model dir> <main.qnt> <out dir> <init> <step> <invariant> [port]
#       Copy every .qnt of <model dir>, compile <main.qnt> to <out dir>/main.tla for tla-mc. The model
#       follows the skill's layout: one state variable `sys`, every init operator named init*.
#       Pass a port below 32768 when checks run in parallel (SKILL.md, "Make the checks fast enough to run").
#   tlamc.sh check <out dir> <run dir> <init> <step> <invariant> [flags off, comma-separated] [workers]
#       One tla-mc run on <out dir>/main.tla. Prints holds, cex (the named invariant is violated) or error,
#       and keeps the checker's output in <run dir>/out. A flag is a `pure val NAME = true` of the model,
#       turned off in the cfg (`CONSTANT NAME = FALSE`), so one compile serves every flag set.
#
# Quint writes to a file, never to a pipe: on macOS a Node program's writes to a pipe are asynchronous and
# process.exit can cut the verdict (SKILL.md, "Replay a trace and read the verdict").
set -u
here=$(cd "$(dirname "$0")" && pwd)
TLAMC_URL=https://github.com/ddalton/tla-mc
TLAMC_TAG=v0.3.0
TLAMC_REV=c8fce23493bb78fcd5405faf7b0653855db620ee
tlamc_home=${XDG_CACHE_HOME:-$HOME/.cache}/quint-modelling/tla-mc-$TLAMC_REV
tlamc=${TLAMC:-$tlamc_home/bin/tla-mc}

usage() { sed -n '5,15p' "$0" >&2; exit 2; }

install() {
  if [ -x "$tlamc_home/bin/tla-mc" ] && [ "$(cat "$tlamc_home/rev" 2>/dev/null)" = "$TLAMC_REV" ]; then
    echo "tla-mc $TLAMC_TAG: $tlamc_home/bin/tla-mc"; return 0
  fi
  rm -rf "$tlamc_home" && mkdir -p "$tlamc_home" || return 1
  # a shallow clone of the tag, refused when the tag no longer names the pinned commit
  git -c advice.detachedHead=false clone -q --depth 1 --branch "$TLAMC_TAG" "$TLAMC_URL" "$tlamc_home/src" || return 1
  got=$(git -C "$tlamc_home/src" rev-parse HEAD)
  [ "$got" = "$TLAMC_REV" ] || { echo "tlamc.sh: $TLAMC_TAG is $got, not the pinned $TLAMC_REV" >&2; return 1; }
  # the source stays: tla-mc -compile builds its generated checker against it
  cargo install --quiet --locked --path "$tlamc_home/src" --root "$tlamc_home" || return 1
  printf '%s\n' "$TLAMC_REV" >"$tlamc_home/rev"
  echo "tla-mc $TLAMC_TAG: $tlamc_home/bin/tla-mc"
}

compile() {
  [ $# -ge 6 ] || usage
  src=$(cd "$1" && pwd) main=$2 dir=$3 init=$4 step=$5 inv=$6 port=${7:-}
  mkdir -p "$dir/qnt" && dir=$(cd "$dir" && pwd) || return 1
  cp "$src"/*.qnt "$dir/qnt/" || return 1
  endpoint=""
  [ -n "$port" ] && endpoint="--server-endpoint=localhost:$port"
  # shellcheck disable=SC2086 # endpoint is one word or none
  if (cd "$dir/qnt" && quint compile "$main" --target tlaplus $endpoint \
        --init="$init" --step="$step" --invariant="$inv") >"$dir/compiled" 2>&1 &&
     awk -f "$here/unprime-inits.awk" "$dir/compiled" >"$dir/apalache.tla" &&
     python3 -I "$here/apa2tlamc.py" "$dir/apalache.tla" "$dir/main.tla" >>"$dir/compiled" 2>&1; then
    echo "compiled: $dir/main.tla"
  else
    echo "compile failed: read $dir/compiled" >&2; return 1
  fi
}

check() {
  [ $# -ge 5 ] || usage
  dir=$(cd "$1" && pwd) run=$2 init=$3 step=$4 inv=$5 off=${6:-none} workers=${7:-auto}
  [ -x "$tlamc" ] || { echo "tla-mc $TLAMC_TAG is not installed at $tlamc: run $0 install" >&2; echo error; return 1; }
  mkdir -p "$run" && run=$(cd "$run" && pwd) || { echo error; return 1; }
  off=$(echo "$off" | tr ',' ' ')
  [ "$off" = none ] && off=""
  for flag in $off; do
    # a misspelt flag would override nothing and pass: refuse it
    grep -q "pure val $flag = true" "$dir"/qnt/*.qnt || { echo "unknown flag: $flag" >"$run/out"; echo error; return 1; }
  done
  {
    # tla-mc has no -deadlock flag: the cfg turns the deadlock check off, as quint verify does
    printf 'INIT %s\nNEXT %s\nINVARIANT %s\nCHECK_DEADLOCK FALSE\n' "$init" "$step" "$inv"
    for flag in $off; do printf 'CONSTANT %s = FALSE\n' "$flag"; done
  } >"$run/main.cfg"
  if [ "$workers" = auto ]; then
    (cd "$run" && "$tlamc" -config "$run/main.cfg" "$dir/main.tla") >"$run/out" 2>&1
  else
    (cd "$run" && "$tlamc" -workers "$workers" -config "$run/main.cfg" "$dir/main.tla") >"$run/out" 2>&1
  fi
  status=$?
  # read verdicts from the file with grep >/dev/null, never printf | grep -q (Broken pipe on long output)
  if [ "$status" -eq 0 ] && grep '^Model checking completed. No error has been found\.' "$run/out" >/dev/null; then
    echo holds
  elif [ "$status" -eq 12 ] && grep -Fx "Error: Invariant $inv is violated." "$run/out" >/dev/null; then
    echo cex
  else
    echo error; return 1
  fi
}

cmd=${1:-}; [ $# -gt 0 ] && shift
case "$cmd" in
  install) install ;;
  compile) compile "$@" ;;
  check) check "$@" ;;
  *) usage ;;
esac
