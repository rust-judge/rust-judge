#!/usr/bin/env bash
# Cargo linker wrapper for static musl builds.
#
# Rust's musl targets normally link through `cc`. On a cross-build host that
# resolves to the host clang/ld, which cannot handle rustc's GNU ld flags, so
# we drive Zig's clang + lld instead.
#
# rustc also passes its own self-contained musl crt objects together with
# -nostartfiles/-nodefaultlibs. Zig supplies its own musl startup files and
# libc; leaving both in produces duplicate `_start` symbols. We therefore drop
# Rust's crt objects and the self-contained -L path, while keeping Rust's
# compiler_builtins and libunwind.
#
# cc/rustc emit --fix-cortex-a53-843419 for aarch64 Linux targets. Zig's lld
# supports it, but Zig 0.17's `zig cc` argument validator rejects it before the
# flag reaches lld, so we strip it here to keep cross-builds working.
set -euo pipefail

: "${NSK_ZIG_TARGET:?NSK_ZIG_TARGET must be set, e.g. x86_64-linux-musl}"

args=()
skip_next=0
for ((i = 1; i <= $#; i++)); do
  arg=${!i}
  if ((skip_next)); then
    skip_next=0
    continue
  fi
  case "$arg" in
    */self-contained/crt*.o) continue ;;
    -nostartfiles | -nodefaultlibs) continue ;;
    -Wl,--fix-cortex-a53-843419 | --fix-cortex-a53-843419) continue ;;
  esac
  if [[ "$arg" == "-L" && $((i + 1)) -le $# ]]; then
    j=$((i + 1))
    next=${!j}
    if [[ "$next" == */self-contained ]]; then
      skip_next=1
      continue
    fi
  fi
  args+=("$arg")
done

exec zig cc -target "$NSK_ZIG_TARGET" -fuse-ld=lld "${args[@]}"
