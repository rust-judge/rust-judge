#!/usr/bin/env bash
# 构建可单独投递的 Linux 静态二进制（Rust crate + NSK 内核 + musl libc 全部链入一个 ELF）。
#
#   ./dev/single-binary/build.sh              # x86_64 + aarch64
#   ./dev/single-binary/build.sh x86_64       # 只构建 x86_64
#   ./dev/single-binary/build.sh aarch64      # 只构建 aarch64
#
# 产物：dist/nsk-server-<arch>-linux-musl
#
# 注意：这里的“单二进制”指服务自身。bubblewrap、gcc/g++、cgroup v2 仍是宿主
# 操作系统能力，不能也不需要编进 Rust 可执行文件；见 README「单二进制部署」。
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
dist="$repo/dist"
wrapper="$here/link-musl.sh"

command -v zig >/dev/null 2>&1 || {
  echo "zig is required (used as the musl linker driver): https://ziglang.org/download/" >&2
  exit 1
}

case "${1:-all}" in
  x86_64 | amd64) arches=(x86_64) ;;
  aarch64 | arm64) arches=(aarch64) ;;
  all) arches=(x86_64 aarch64) ;;
  *)
    echo "usage: $0 [x86_64|aarch64|all]" >&2
    exit 2
    ;;
esac

mkdir -p "$dist"

for arch in "${arches[@]}"; do
  case "$arch" in
    x86_64)
      target=x86_64-unknown-linux-musl
      zig_target=x86_64-linux-musl
      env_prefix=CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL
      ;;
    aarch64)
      target=aarch64-unknown-linux-musl
      zig_target=aarch64-linux-musl
      env_prefix=CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL
      ;;
  esac

  if ! rustup target list --installed | grep -qx "$target"; then
    echo "installing Rust target $target"
    rustup target add "$target"
  fi

  echo "==> building $target"
  env \
    NSK_ZIG_TARGET="$zig_target" \
    "${env_prefix}_LINKER=$wrapper" \
    RUSTFLAGS='-C target-feature=+crt-static -C relocation-model=static' \
    cargo build --release --manifest-path "$repo/Cargo.toml" --target "$target" -p nsk-server

  src="$repo/target/$target/release/nsk-server"
  out="$dist/nsk-server-$arch-linux-musl"
  cp "$src" "$out"
  chmod +x "$out"

  if command -v file >/dev/null 2>&1; then
    file "$out" | grep -q 'statically linked' || {
      echo "error: $out is not statically linked" >&2
      exit 1
    }
  else
    echo "warning: 'file' not installed; skipping static-link verification" >&2
  fi

  echo "==> $out ($(du -h "$out" | cut -f1))"
done
