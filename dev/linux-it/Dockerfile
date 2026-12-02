# P0-3 测试环境：能真正建立隔离的 Linux（bubblewrap + cgroup v2）。
#
# 注意与 to-do「工程债」里的 Dockerfile 区分：那个是**生产**镜像，
# 按设计稿 §10.1 精确授予 cgroup / namespace 能力、不允许 --privileged；
# 这里只是测试夹具，故意用 --privileged 换掉整整一类"环境不对"的噪音。
FROM rust:1.90-bookworm

RUN apt-get update \
 && apt-get install -y --no-install-recommends bubblewrap procps ca-certificates \
 && rm -rf /var/lib/apt/lists/*

# 构建期只能证明二进制存在：构建容器没有 namespace 权限，
# 真正的"能不能起沙箱"由测试用例自己断言（`require_linux_sandbox_host`）。
RUN bwrap --version

WORKDIR /src/rust-judge
