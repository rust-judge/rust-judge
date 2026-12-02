#!/usr/bin/env bash
# 在 Linux 容器里跑 P0-3 真机集成测试。
#
#   ./dev/linux-it/run.sh                 # 全部用例
#   ./dev/linux-it/run.sh sigterm         # 只跑匹配名字的用例
#
# 需要：docker（Linux 容器）、宿主机有 rust-judge 与内核仓库的同级检出。
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
parent=$(cd "$repo/.." && pwd)
image=${NSK_IT_IMAGE:-nsk-linux-it:local}

if [ ! -d "$parent/erustcn" ]; then
  echo "内核仓库应检出在同级目录：$parent/erustcn" >&2
  exit 1
fi

docker build -t "$image" "$here"

# --privileged + --cgroupns=host：容器里的 /sys/fs/cgroup 就是宿主 cgroup v2 根，
# 根 cgroup 不受 no-internal-process 约束，探测与限额写入才成立。
exec docker run --rm \
  --privileged \
  --cgroupns=host \
  -v "$parent":/src \
  -v "${CARGO_HOME:-$HOME/.cargo}/registry":/usr/local/cargo/registry \
  -w /src/rust-judge \
  -e CARGO_TARGET_DIR=/src/rust-judge/target/linux-it \
  -e RUST_BACKTRACE=1 \
  "$image" \
  cargo test -p nsk-server --features linux-integration -- --nocapture "$@"
