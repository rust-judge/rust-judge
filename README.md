# rust-judge

在 [NSK](#术语) 内核之上、参照 go-judge 协议形状构建的**代码执行服务**，为在线判题（OJ）、
在线运行、受限任务执行提供 REST 执行能力。

> **一句话**：借鉴 go-judge 的「壳」，保留 NSK 的「核」。
> 服务层负责协议、文件、编排与鉴权；NSK 负责隔离、限额、进程监管与状态判定。

设计稿：[`executor-service-design.md`](./executor-service-design.md)（本项目唯一的需求来源）。
任务清单：[`to-do.md`](./to-do.md)。

---

## 平台支持与依赖

> **只支持 Linux。** 这个服务的价值是「在沙箱里真正执行程序」，而真实执行依赖
> `bubblewrap` 的 namespace 与 cgroup v2 的限额 —— 两者都是 Linux 独有的宿主能力。
> macOS / Windows 只能当**构建机**（交叉编译出 Linux 静态二进制），不能当运行宿主。

| 场景 | 支持情况 |
| --- | --- |
| Linux x86_64（云服务器 / 容器） | ✅ 唯一验收通过的运行环境 |
| Linux aarch64 | ✅ 已发布静态二进制，沿用同一套 Linux 集成测试 |
| macOS / Windows | ⚠️ 仅作构建机：`--backend mock` 可联调协议；`--backend nsk` 能力不足，请求被 `422 NSK3000` |
| WSL2 / 其他 Linux 变体 | ⚠️ 未验收：取决于 cgroup v2 委派与 user namespace 是否开放 |

### 运行期依赖（部署到 Linux 宿主）

静态二进制里只有服务自身与 Rust / musl 依赖；下面这些是**宿主操作系统能力**，必须单独装好，
并且让沙箱看得见：

| 依赖 | 用途 | 缺失时的表现 |
| --- | --- | --- |
| `bubblewrap`（`bwrap`） | 文件系统 / 网络 / PID 等 namespace 隔离（`--unshare-all` 探针） | `/api/run` 直接 `422 NSK3000`，不会裸跑 |
| cgroup v2 + `cpu` / `memory` / `pids` 控制器（含委派） | CPU 时间、内存、进程数限额与 OOM / PID 证据 | 限额类能力 `failed`，相关请求被拒 |
| `gcc` + `binutils`（`ld`） | 编译 C | C 用例编译失败 |
| `g++` + `libstdc++` 头文件 | 编译 C++ | C++ 用例编译失败 |
| `python3` | 运行 Python | Python 用例失败 |
| `node` | 运行 JavaScript | Node 用例失败 |
| `go` | 编译 Go | Go 用例编译失败 |
| JDK 25（`javac` / `jar` / `java`） | 编译与运行 Java，[装法见下文](#jdk-25-的安装) | 报 `release version 25 not supported` |
| `rustc` | 编译 Rust | Rust 用例编译失败 |

Debian / Ubuntu：

```bash
sudo apt-get update
sudo apt-get install -y bubblewrap build-essential binutils python3 nodejs golang
# JDK 25：较老的发行版源里没有，装不上就看「JDK 25 的安装」
sudo apt-get install -y openjdk-25-jdk-headless
```

Fedora / RHEL：

```bash
sudo dnf install -y bubblewrap gcc gcc-c++ binutils python3 nodejs golang
# JDK 25：Fedora 43 起有 java-25-openjdk-devel；RHEL 9 源里最高到 21，走 tarball
sudo dnf install -y java-25-openjdk-devel
```

三条硬约束（踩过坑，写在这里省事）：

1. **工具链必须落在 `/usr/bin` 或 `/usr/local/bin`。** 沙箱只把 `/usr` 只读挂进来，
   `~/.cargo/bin`、`~/.nvm/...` 这类用户目录不在挂载范围内 —— 装在 home 下等于没装。
2. **`/etc` 在沙箱里是空 tmpfs**（只额外挂 `ld.so.cache` 与 `localtime`）。`/usr/bin/ld` 若是
   `→ /etc/alternatives/ld` 的符号链接（Fedora 默认），进沙箱就是断链，`gcc` 链接阶段报
   `collect2: fatal error: cannot find 'ld'`；宿主侧
   `sudo ln -sf "$(readlink -f /etc/alternatives/ld)" /usr/bin/ld` 可绕开。
3. **cgroup v2 必须能被服务进程写入。** systemd 托管就配 `Delegate=yes`，直接跑就用 root；
   否则 `lifecycle.cancel=failed`，取消与限额都不可靠。

装完先自检，`capabilities` 全为 `available` 才算真的能判题：

```bash
curl -s localhost:5050/api/config | jq '.capabilities'
```

### JDK 25 的安装

Java 用例固定按 `--release 25` 编译（`web/index.html` 与 `backend/nsk.rs` 的 `WARMUP_SCRIPTS`
写的是同一个版本号），所以宿主必须是 **JDK 25**；装成 21 / 17 会在编译期直接报

```
error: release version 25 not supported
```

要的是 **JDK 而不是 JRE**：`javac` 编译、`jar` 把 class 打成名字固定为 `a` 的 jar、`java -jar a`
运行，三个都得在沙箱的 `PATH` 里。判题宿主装 headless 包就够，不必装带 AWT 的完整版。

#### 方式一：发行版包（省事）

Debian 13（trixie）/ Ubuntu 25.10 及以后的官方源里有 `openjdk-25-jdk-headless`（在 main / universe）：

```bash
sudo apt-get update
sudo apt-get install -y openjdk-25-jdk-headless
```

Fedora 43 及以后：

```bash
sudo dnf install -y java-25-openjdk-devel
```

老发行版（Debian 12、RHEL 9 等）源里没有这个包；Ubuntu 24.04 这类 LTS 要看源里回填了没有，
先 `apt-cache policy openjdk-25-jdk-headless` 查一下，查不到就直接用方式二。

包会把 JDK 落到 `/usr/lib/jvm/java-25-openjdk-amd64`（aarch64 是 `-aarch64`，Fedora 是
`/usr/lib/jvm/java-25-openjdk`），再在 `/usr/bin/javac` 上挂一条 `→ /etc/alternatives/javac` 的
链。**这条链在沙箱里是断的**（`/etc` 是空 tmpfs，同上面第 2 条硬约束），所以包管理装完还得补一条
直连软链：

```bash
JDK=/usr/lib/jvm/java-25-openjdk-amd64    # aarch64 换成 -aarch64；Fedora 换成 /usr/lib/jvm/java-25-openjdk
for b in javac jar java; do sudo ln -sf "$JDK/bin/$b" "/usr/local/bin/$b"; done
```

放进 `/usr/local/bin` 而不是覆盖 `/usr/bin`：沙箱固定 PATH 里 `/usr/local/bin` 排在 `/usr/bin`
前面，既能压过那条断链，也不用和 `update-alternatives`、包升级抢同一个文件。

#### 方式二：Adoptium Temurin 25 tarball（推荐给判题宿主）

发行版包把一部分运行时配置放在 `/etc/java-25-openjdk/`，沙箱里同样看不见；Temurin 的配置全在
`conf/` 目录内自包含，不依赖 `/etc`，也不会被 `update-alternatives` 或包升级改掉。x86_64：

```bash
curl -fL -o /tmp/jdk25.tar.gz \
  "https://api.adoptium.net/v3/binary/latest/25/ga/linux/x64/jdk/hotspot/normal/eclipse"
sudo mkdir -p /usr/local/lib/jdk-25
sudo tar -xzf /tmp/jdk25.tar.gz -C /usr/local/lib/jdk-25 --strip-components=1
for b in javac jar java; do sudo ln -sf "/usr/local/lib/jdk-25/bin/$b" "/usr/local/bin/$b"; done
```

aarch64 只要把 URL 里的 `x64` 换成 `aarch64`。`latest/25/ga` 会跟着 25 的补丁版本走，重装一次就
算升级（软链指向同一个 `bin/`，不用改）。

#### 验证

按沙箱的态度验：用 `env -i` 清掉环境变量，别拿交互 shell 里 `export PATH` 过的 `javac` 自欺欺人。

```bash
env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin javac --version
# javac 25.0.x
env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin java -jar /dev/null
# 报 Unable to access jarfile 是正常的：能报这句说明 JVM 自己起来了
```

最后看服务的预热日志（默认启动即预热，见「工具链预热」）：`toolchain=javac elapsed_ms=... "toolchain warmed"`
说明沙箱里真的能编译；出现 `toolchain not installed on this host` 就是没挂进沙箱 —— 回去查软链是否
指向真实路径、`javac` 是否落在 `/usr/local/bin` 或 `/usr/bin`。

### 构建期依赖（从源码编译）

| 依赖 | 用途 |
| --- | --- |
| Rust `1.85+`（`rust-toolchain.toml` 固定 stable + `rustfmt` + `clippy`） | 编译 workspace |
| NSK 内核仓库检出在 `../erustcn` | `Cargo.toml` 里是 path 依赖，缺了直接编不过 |
| `zig`（仅交叉构建静态二进制时需要） | 作为 musl 链接器驱动，见「单二进制部署」 |
| `curl` + `jq`（仅自检脚本） | `dev/smoke/curl-tests.sh` |
| `docker`（仅 Linux 集成测试） | `dev/linux-it/run.sh` 起特权容器 |

```bash
git clone <nsk-repo> ../erustcn      # 与 rust-judge 同级
cargo build --release
```

---

## 当前状态：Phase 1 + 真实内核后端已接入

默认启动的是**真实内核**（`--backend nsk`，P0-4 起成为默认值）：`/api/run` 会真正在
NSK 沙箱里执行受限程序。桩后端（`MockBackend`，脚本化结果、不执行任何程序）仍然保留，
但**必须显式选择**：

```console
$ nsk-server                                     # 默认：真实内核，需要可用的 NSK provider
$ curl -s localhost:5050/api/version | jq .provider
{ "name": "linux", "platform": "linux", "version": "0.1.0", "real_kernel": true }
```

没装内核的机器上（CI、协议联调、开发机的功能验证）显式退回桩后端：

```console
$ nsk-server --backend mock                      # 桩后端：什么程序都不执行
```

后端不会自己"看起来能用"，两道启动守门：

1. 内核缺失 / provider 不可用 → **启动失败**，绝不退回桩后端；
2. `NSK_BACKEND=nsk` 却装配出内核自带的 mock provider（能装配、能力"看起来可用"，
   但什么都不执行）→ 同样**启动失败**。这正是设计稿 §9 禁止的静默降级。

`real_kernel: false` 是刻意的诚实上报 —— 部署方不该误以为自己在跑沙箱。

| 能力 | 状态 |
| --- | --- |
| REST 路由、鉴权、请求体限额 | ✅ 可用 |
| DTO 校验、路径安全、能力预检（fail-closed） | ✅ 可用 |
| 状态 → verdict 映射（含内核失败强制错误化） | ✅ 可用 |
| 文件缓存（`fileId` / TTL / 容量上限 / 作用域清理） | ✅ 可用（内存后端） |
| 并发预算（超限 `429`）、服务层超时（`504`） | ✅ 可用 |
| 真实进程执行与隔离（默认后端） | ✅ Linux 实机验收通过（bubblewrap + cgroup v2，见「Linux 集成测试」） |
| `/metrics`、gRPC、`/ws`、`/stream` | ⬜ Phase 2 / 3 |

启动日志分三段：一行摘要（后端 / provider / 平台 / 兼容版本 / `real_kernel` +
能力计数 `total / available / failed / unsupported`）、逐键能力明细、以及一条把全部
退化键压成一行的 WARN。`/api/config` 里是同一份快照。

---

## 架构

```mermaid
flowchart TB
    Client["OJ / API client"] --> HTTP["REST · axum<br/>nsk-server"]
    HTTP --> FS["文件缓存<br/>fileId · TTL · 容量"]
    HTTP --> EX["编排<br/>校验 · 预算 · 超时"]
    EX --> MAP["映射<br/>DTO → SandboxSpec<br/>状态 → verdict"]
    EX --> BE["ExecutorBackend"]
    BE --> MOCK["MockBackend<br/>（显式启用，不执行）"]
    BE --> NSK["NskBackend<br/>create → start → wait"]
    NSK --> RT["nsk-runtime<br/>SandboxManager"]
    RT --> PROV["Linux / macOS / Windows Provider"]
```

> 图中的 macOS / Windows provider 是**内核自身**的 provider 集合；本服务只在 Linux provider
> 上验收通过，其余平台不支持真实执行（见「平台支持与依赖」）。

### crate 边界

| crate | 职责 | 不允许做的事 |
| --- | --- | --- |
| `nsk-server` | axum 路由、中间件、配置、启动 | 不含业务映射逻辑 |
| `nsk-judge` | DTO ↔ `SandboxSpec` 映射、verdict 映射、编排 | 不做隔离与限额 |
| `nsk-file-store` | `fileId` 生成、TTL、容量、内存后端 | 不进入 workspace 或内核 |

依赖方向（单向，无环）：

```
nsk-server → nsk-judge → nsk-file-store
     ↓
nsk-server::backend::{MockBackend, NskBackend}
     ↓
nsk-runtime → nsk-provider → nsk-core
```

### 真空地带：为什么有一个 `ExecutorBackend` trait

协议与编排层**不直接**依赖 `nsk-runtime`，只依赖一个三方法的 trait；内核调用收敛在
`nsk-server::backend::nsk` 一个文件里。原因是工程性的：

1. 没有 NSK 检出时，协议层与编排层仍能编译、仍能被完整测试（`MockBackend`）；
2. 内核 API 演进时只改一个实现文件，不动协议契约；
3. 把「服务层不得绕过能力匹配与 fail-closed」这条约束落在类型上——后端必须先报能力，再执行。

`nsk-judge::types` 里的 `SandboxStatus` / `ResourceLimits` / `OutputPolicy` 是 `nsk-core`
对应类型的**镜像**，不是替代品。接入时做一次 1:1 映射，语义差异（尤其「退出码不是判据」）
在适配层里一次说清，而不是散落在各 handler 中。

---

## 目录结构

```
rust-judge/
├── Cargo.toml                       # workspace（resolver 2，共享依赖版本）
├── rust-toolchain.toml              # stable + rustfmt + clippy
├── executor-service-design.md       # 设计稿
├── README.md
├── to-do.md
└── crates/
    ├── nsk-file-store/
    │   └── src/{lib,id,store}.rs    # fileId 生成 / 内存缓存 / TTL 清扫
    ├── nsk-judge/
    │   └── src/
    │       ├── dto.rs               # 请求与响应结构（兼容 camelCase 别名）
    │       ├── types.rs             # 内核语义镜像类型 + 能力快照
    │       ├── mapping.rs           # DTO → SandboxSpec，结果 → 响应
    │       ├── verdict.rs           # 状态 → OJ verdict（含兼容折叠）
    │       ├── validate.rs          # 路径安全（两道校验）
    │       ├── backend.rs           # ExecutorBackend trait / CancelToken
    │       ├── executor.rs          # 编排：校验 → 预检 → 预算 → 执行 → 读回
    │       ├── mock.rs              # 桩后端（不执行真实程序）
    │       └── util.rs              # base64（非 UTF-8 文件回传）
    └── nsk-server/
        └── src/
            ├── backend/mod.rs       # 后端实现入口
            ├── backend/nsk.rs       # 真实内核后端（create→start→wait→cleanup）
            └── {main,lib,config,auth,handlers,error,state}.rs
```

---

## 快速开始

**以下步骤在 Linux 上执行**（依赖清单见上一节「平台支持与依赖」）；其他平台只能交叉构建
出 Linux 二进制，无法在这里跑真实执行。

需要 Rust `1.85+`（NSK crate 用 edition 2024；本地实测为 `1.96`）。

真实内核后端依赖 NSK 仓库，默认按同级目录检出（`../erustcn`）：

```bash
git clone <nsk-repo> ../erustcn      # 与 rust-judge 同级
cargo build --release
./target/release/nsk-server --bind 127.0.0.1:5050                   # 默认：真实内核
./target/release/nsk-server --bind 127.0.0.1:5050 --backend mock    # 桩后端（不执行程序）
```

`NSK_BACKEND=nsk` 与 `--backend nsk` 等价（且是默认值）；内核不可用时启动直接失败，不降级。
没有内核的机器（CI、只联调协议）要显式 `--backend mock`，否则启动就会报错退出。

### 单二进制部署

服务本身可以构建成**一个静态链接的 Linux ELF**：`nsk-server` crate、三个 workspace crate、
NSK 内核 crate 以及 musl libc 全部链进去，服务器上不需要 Rust 工具链、不需要 `../erustcn`
仓库、也不需要安装 glibc 运行库：

```bash
./dev/single-binary/build.sh          # x86_64 + aarch64
./dev/single-binary/build.sh x86_64   # 只构建一个架构

scp dist/nsk-server-x86_64-linux-musl user@server:/opt/nsk/nsk-server
ssh user@server 'chmod +x /opt/nsk/nsk-server && /opt/nsk/nsk-server --version'
```

构建依赖 [`zig`](https://ziglang.org/download/)（作为 musl 链接器驱动；macOS/Linux/Windows
宿主机都能交叉构建）与 Rust musl target（脚本会自动 `rustup target add`）。产物形如：

```text
dist/nsk-server-x86_64-linux-musl   # ELF 64-bit x86-64, statically linked, stripped
dist/nsk-server-aarch64-linux-musl  # ELF 64-bit ARM aarch64, statically linked, stripped
```

**边界要说清楚**：这个“单二进制”覆盖的是**后端服务自身的代码与 Rust/musl 依赖**。
下面三样是宿主操作系统能力，不属于可以编进 Rust ELF 的东西（完整清单见「平台支持与依赖」）：

- `bubblewrap`（`bwrap`）：仍需在服务器 `PATH` 中；
- cgroup v2 委派与 `cpu/memory/pids` 控制器：由内核与 systemd 配置决定；
- `gcc` / `g++` 及头文件、库：编译 C/C++ 时由沙箱从宿主只读挂载的 `/usr` 提供。

也就是说：部署从「两个源码仓库 + Rust 工具链 + cargo build」简化成「拷贝一个文件 + 配好宿主隔离能力」。
如果还要把 `bwrap` 甚至整套 C/C++ 工具链也塞进同一个文件，那是另一级需求（运行时自解压工具包），
当前没有实现。

**编译 C/C++ 的两个宿主坑**（Fedora/RHEL 上实测）：

- 沙箱只把 `/usr` 只读挂进来，`/etc` 是空 tmpfs（仅额外挂 `ld.so.cache`、`localtime`）。
  而 Fedora 的 `/usr/bin/ld` 是 `→ /etc/alternatives/ld` 的符号链接，进沙箱就是断链，
  `gcc` 链接阶段报 `collect2: fatal error: cannot find 'ld'`。宿主侧绕开：
  `sudo ln -sf "$(readlink -f /etc/alternatives/ld)" /usr/bin/ld`（`dnf update binutils` 可能把它改回去）。
- `gcc-c++` 默认不装，`g++`/`c++` 根本不存在；判 C++ 要 `sudo dnf install -y gcc-c++`。

上面两条在 Fedora 43 上实测已解决：`gcc` 与 `g++`（`-std=c++17`）编译运行均返回 `verdict=Accepted`，
`dev/smoke/curl-tests.sh` 对着线上实例 34 项全通。

根治办法在内核侧：把 `/etc/alternatives` 加进 `SystemMountSet::readonly_roots`（`nsk-provider-linux/src/mount.rs`），
所有 alternatives 管理的工具就不会再断链；这属于 NSK 仓库的改动，需要重编内核后随二进制一起升级。

### 前端支持的语言与宿主工具链

`web/index.html` 的语言下拉框内置 7 种语言。新增的 Go / Java 按最新稳定版对齐：

| 语言 | 版本标签 | 源文件 | 编译 / 运行依赖 |
| --- | --- | --- | --- |
| C++ | C++ 17 | `main.cpp` | `g++`（`-std=c++17`） |
| C | C 11 | `main.c` | `gcc`（`-std=c11`） |
| Go | Go 1.27 | `main.go` | `go`（单文件编译，显式 `GOCACHE=/tmp/nsk-go-build`） |
| Java | Java 25 | `Main.java` | JDK 25 的 `javac` / `jar` / `java`（`--release 25`） |
| Python | Python 3 | `main.py` | `python3` |
| Rust | Rust 2021 | `main.rs` | `rustc`（`--edition 2021`） |
| JavaScript | Node | `main.js` | `node` |

编译型语言统一走「编译 → 缓存产物 `a` → 用 `fileId` 二次运行」两段请求，汇报的耗时/内存只属于
被测程序：Go 产出二进制，Java 把 class 打成 `a` 这个 jar 后用 `java -jar a` 运行。

#### 按语言的内存下限

内核把 `memory_limit` **同时当作虚拟地址空间上限**（不是只看 RSS）。Go / Node / JVM 在启动阶段
就要预留远超实际用量的虚拟内存，限额给低了它们连初始化都过不去，表现为判题失败而不是 OOM：

| 运行时 | 启动期要预留 | 限额过低时的报错 | 前端下限 |
| --- | --- | --- | --- |
| Go | page summary | `fatal error: failed to reserve page summary memory` | 1024 MB |
| Node | JIT CodeRange | `Fatal process OOM in Failed to reserve virtual memory for CodeRange` | 1024 MB |
| JVM | compressed class space（默认 1 GB）+ metaspace + code cache | `Could not allocate compressed class space` / `Failed to reserve memory ... mark stack` | 4096 MB |

所以 `web/index.html` 的 `LANGS` 里给这三种语言标了 `minMemMB`，实际下发的限额取
`max(设置里的值, 该语言下限)`，运行结果右上角的「限额」显示的就是真正下发的那一组数字。
C / C++ / Python / Rust 没有这个下限，默认 256 MB 就够。

实测数据（同一台宿主，`--release` 与工具链不变，只改 `memory_limit_bytes`）：Go 在 256 MB 必失败、
1024 MB 通过；Node 在 256 MB 必失败、1024 MB 通过；JVM 在 1 GB / 2 GB 都起不来、4 GB 才能初始化。

宿主必须把工具链装在沙箱可见的 `PATH` 里（`/usr/bin` 或 `/usr/local/bin`；`~/.cargo/bin` 这类
用户目录不挂载）。沙箱用 `--clearenv` 清空环境变量并使用固定 PATH，不加载 shell profile：
手动解压安装的 JDK 只在交互 shell 里 `export PATH` 是不够的，还得给 `javac` / `jar` / `java` 建
软链接指向 JDK 的 `bin/`（放 `/usr/local/bin` 最稳）。可用
`env -i PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin javac --version` 验证。
Java 要求 JDK 25：版本更低时编译会报 `release version 25 not supported`，需要安装 JDK 25，
或同步修改 `web/index.html` 与 `WARMUP_SCRIPTS` 里的 `--release` 参数。装法见「[JDK 25 的安装](#jdk-25-的安装)」。
服务启动后会在后台预热上述工具链；日志里的 `toolchain not installed` 表示宿主缺该工具链，
对应用例会按原有语义失败（编译失败 / `422`），不会被静默降级。

### 编辑器快捷键与输入辅助

编辑器是 `web/index.html` 里 `textarea` + 高亮层的自研实现，没有引入 CodeMirror / Monaco。
键位按 **JetBrains 默认键位**排布：macOS 用 `⌘`，Windows / Linux 自动换成 `Ctrl`。
页面上按 `⌘⇧/`（右上的键盘按钮同效）可以随时打开速查表。

编辑：

| 快捷键 | 行为 |
| --- | --- |
| `⌘D` | 复制当前行；选中一段文字则复制该片段 |
| `⌘X`（`Ctrl+X`） | 剪切当前行（连换行一起进剪贴板）；有选区则只剪切选区 |
| `⌘⌫`（Windows `Ctrl+Y`） | 删除当前行 |
| `⇧↵` | 不拆当前行，在下方另起一行 |
| `⌥⌘↵` | 在上方另起一行 |
| `⌘/`（`Ctrl+/`） | 行注释开关（Python 用 `#`） |
| `⌥⌘/` | 块注释开关，再按一次拆掉 |
| `⇧⌘U` | 切换大小写 |
| `⇧⌥F`（Windows `Shift+Alt+F`） | 格式化：重排缩进、压掉多余空格、清理空行（工具栏「格式化」同效；有选区只排选中的行） |
| `⌥⌘L` | 只按括号层级重新缩进，行内一个字符都不动（Python 不支持，它靠缩进表达层级） |

多行与选区：

| 快捷键 | 行为 |
| --- | --- |
| `⌥↑` / `⌥↓` | 扩展 / 收缩选区（单词 → 整行 → 括号内 → 括号块 → 全文） |
| `⇧⌥↑` / `⇧⌥↓` | 整行或选中块上下移动 |
| `⌃⇧J` | 与下一行合并（行尾 `//` 注释会挪到合并后的行尾） |
| `Tab` / `⇧Tab` | 光标处补到下一个 4 空格制表位；有选区时整块缩进 / 反缩进（提示列表开着时 `Tab` 用来采纳提示） |
| `⌃M` | 跳到配对括号 |

查找与导航：

| 快捷键 | 行为 |
| --- | --- |
| `⌘F` | 查找，面板停在编辑区上方，命中处全部高亮 |
| `⌘R` | 查找并替换（`↵` 替换当前，`⌘↵` 全部替换） |
| `⌘G` / `⇧⌘G` | 下一个 / 上一个匹配 |
| `⌘L` | 跳到指定行 |
| `Home` / `End` | 跳到行首 / 行尾，只挪光标，不会带着视图上下滚（`⇧` 加选，`⌘`/`Ctrl` 到文首文末） |
| `⌘⇧/` | 快捷键速查表 |

输入辅助：

| 操作 | 行为 |
| --- | --- |
| 输入 `(` `[` `{` `"` `'` | 自动补全配对，光标停在中间；有选区时用配对把选区包起来 |
| 输入右括号 / 引号 | 后面已经是同一个字符时直接跨过，不会出现 `[[ ]]` |
| `Enter` | 沿用当前行缩进；光标夹在一对空括号中间时展开成三行 |
| `Backspace` | 空配对一次删两个；缩进里一次退一级 |
| `⌃Space` / `⌥/` | 手动弹出代码提示列表（`↑` `↓` 选择 · `Tab` 采纳 · `Esc` 关闭） |
| `⌘↵`（`Ctrl+↵`） | 运行 |

#### 代码提示

输入**两个及以上**字母时，光标下方会弹出提示列表，候选来自三处：

1. **本文档里的名字**——按各语言的声明写法扫出变量与函数（`int n`、`let mut total`、
   `total := 0`、`def f` / `for i in` 等），排在列表最前面，右侧注明「变量 · 本文件」；
2. **关键字与内置类型**——`KW` / `TYPES` 两张表，就是语法高亮用的同一份，改一处两边都生效；
3. **常用标准库**——每种语言手写一份精选条目（`std::vector`、`fmt.Fscan`、
   `System.out.println`、`println!`、`print`、`console.log` 等），带一行说明。

几处刻意的取舍：

- **只替换光标所在的这一段标识符**：写 `std::co` 采纳 `cout` 得到 `std::cout`，
  不会变成 `std::std::cout`；`console.lo` 同理。
- **函数类条目带括号**：采纳 `printf` 插入 `printf()`，光标落在括号中间；
  后面已经跟了 `(` 时不再补。
- **不在字符串 / 注释里弹**（按当前行扫一遍引号与 `//`、`#`、`/* */`），输入法组字期间也不弹。
- **`↵` 默认仍是换行**，只有先用 `↑` `↓` 选择过才采纳——列表一弹出来就把换行吃掉最难用；
  `Tab` 始终采纳当前项。
- **浮层贴着光标**定位（复用 `caretXAt` 的隐藏标尺量横向像素），到右边界改贴左侧，
  下方放不下就翻到光标上方。
- 采纳走 `applyEdit` → `execCommand`，和手打一样能进浏览器撤销栈。

词表是手写的精选集合，不是完整 stdlib；要加条目直接改 `BUILTIN`。
设置面板里的「代码提示」复选框可以整体关掉（关掉后 `⌃Space` 也不弹），选择存在 `localStorage`。

> `⌥↑` / `⌥↓` 现在是 JetBrains 的「扩展 / 收缩选区」，原来占用这两个键的「移动行」
> 改到 `⇧⌥↑` / `⇧⌥↓`（同样是 JetBrains 默认）；旧版的 `⇧⌥↓` 复制行统一收敛到 `⌘D`。

光标停在括号上时会高亮它的配对括号。所有文本改动都走 `document.execCommand`，
浏览器原生的撤销栈保持有效（直接给 `textarea.value` 赋值会把整段历史清掉）。
输入法组字期间（`compositionstart` ~ `compositionend`）不拦截任何按键。

### 工具栏

工具栏从左到右是「语言下拉 · 运行提示 · 隐藏顶栏 / 格式化 / 重置示例 / 运行」，几个按钮的行为值得说清楚：

- **隐藏顶栏**：把上面那条导航（品牌、服务状态、主题、设置）收起，整条高度让给代码区，
  屏幕小的时候尤其好使。收起后按钮自己还在工具栏里，再点一次就展开；状态存进
  `settings.topbarHidden`，下次打开沿用上次的选择。收起时只做高度 / 透明度的过渡，
  没有重排动画，切换不会带着编辑区抖一下。
- **重置示例**：恢复当前语言的**内置示例代码**，同时把标准输入也还原成这份示例配套的
  `SAMPLE_STDIN`。示例代码和它的输入是一套的，只还原代码会让程序读到上一轮的脏数据；
  两者都会写回 `localStorage`，刷新后仍是重置后的内容。
- **格式化**：与 `⇧⌥F` 同效，有选区时只排选中的行。

### 窄屏 / 手机布局

桌面是「左代码 · 右输入 + 输出」两栏；窗口窄于 900px 后换成**一次只看一块**：
代码 / 输入 / 输出三块之间用顶部切换条换，各自撑满剩余高度，页面整体不再上下滚。
手机屏幕只有一屏高，三块纵向堆起来要来回拖很久，这是刻意的取舍。

几处配套的处理：

- **点「运行」自动翻到「输出」**；如果运行时人已经切回「代码」，结果回来会在「输出」上点个小圆点。
- **切走再切回来不丢阅读位置**：`display: none` 会把 `textarea` 的 `scrollTop` 抹成 0，切走前先记下来、
  回到可见后再还原，顺带重排一次行号与高亮层。
- **`.editor` 字号用 `max(var(--code-size), 16px)` 兜底**：iOS / 微信 WebView 在字号小于 16px 的
  输入框聚焦时会把整页放大，代码区和标准输入都踩这个坑；桌面上的字号设置照旧生效。
- **高度用 `100dvh`**，配合 `viewport-fit=cover` 与 `env(safe-area-inset-bottom)`：地址栏收起、
  软键盘弹出、刘海与底部小白条都不会把布局顶出屏幕。
- 工具栏在窄屏压成一行——语言下拉吃掉剩余宽度，「隐藏顶栏」「格式化」「重置示例」只留图标
  （`title` / `aria-label` 保留），「运行」留在右侧；按钮高度 36px 起，`.mtab` 34px，够手指点。

改这块时注意：窄屏规则全部写在 `@media (max-width: 900px)` 里，靠 `body[data-panel="code|input|out"]`
控制哪一块可见，桌面端不受影响。

### Tag 自动发布

`.github/workflows/ci.yml` 在每个 tag push 时触发：

1. 跑全量测试（`fmt` + `clippy` + `test`）；
2. 矩阵构建 `x86_64` 与 `aarch64` 两个静态二进制；
3. 生成 `SHA256SUMS`；
4. 创建/更新同名 GitHub Release，并把 `nsk-server-*-linux-musl` 与 `SHA256SUMS` 传上去；
5. 部署到云服务器：上传并重启 x86_64 二进制，同时把 `web/index.html` **覆盖上传**到同一台机器的
   `DEPLOY_REMOTE_WEB_PATH`（详见下一节）。

```bash
git tag v0.1.0
git push origin v0.1.0
# 完成后在 GitHub Releases 页面下载两个架构的静态二进制
```

CI 默认从 `smile-yan/nsk` 的 `main` 分支取内核源码。若要把某个 tag 与特定内核版本绑定，
可在仓库 Variables 里设置 `NSK_REF`，CI 与发布构建都会用它作为内核检出 ref。

### 以二进制方式常驻（不装 systemd）

打 tag 后 CI 会通过 SSH 把 x86_64 静态二进制传到服务器并**直接运行**，不创建
`rust-judge.service`、也不调用 `systemctl`。手工做同样的事：

```bash
install -m 0755 nsk-server /opt/rust-judge/nsk-server
nohup env NSK_BIND=0.0.0.0:5050 /opt/rust-judge/nsk-server \
  >>/tmp/nsk-server.log 2>&1 </dev/null &
echo $! > /tmp/nsk-server.pid
curl -fsS http://127.0.0.1:5050/api/healthz
```

- 进程不注册为服务：**机器重启或进程崩溃后不会自动拉起**，需要重新部署或手工启动；
- PID / 日志在 `/tmp/nsk-server.{pid,log}`；重部署时 CI 按 `/proc/<pid>/exe` 精确找旧进程先停后起；
- 想开机自启就只能另加 systemd unit / supervisor，这不属于当前流水线的行为。

### 前端页面随 tag 一起发布

`web/index.html` 是纯静态页面，与后端跑在同一台机器上，由流水线在**每次打 tag** 时一起上传：

- 目标位置由仓库 Variable `DEPLOY_REMOTE_WEB_PATH` 指定，写**目录**即可，文件名固定 `index.html`：
  `/opt/rust-judge/frontend` → `/opt/rust-judge/frontend/index.html`；也可以直接写成以
  `.html` / `.htm` 结尾的完整路径。必须是绝对路径，缺失或写成相对路径会在部署前就报错退出，
  不会动线上文件；
- **已存在即强制覆盖**：先 `scp` 到远端 `/tmp`，`install -m 0644` 到同目录的 `.next` 暂存文件，
  校验 sha256 与本地一致后再 `mv -f` 原子替换——传坏了不会让线上出现半个页面，旧页面保持不变；
- 首次发布时目录不存在会自动 `install -d` 创建；权限走 `DEPLOY_SUDO`（默认 `sudo -n`），
  目录属主是 root（如 `/var/www/html`）时也能写；
- 不需要重启任何服务：nginx 之类直接读盘，刷新页面就是新版本；
- 页面内容会做基本校验（存在、非空、含 `<html`），避免把空文件或错误文件推上线。

手工做同样的事（`DEPLOY_REMOTE_WEB_PATH=/opt/rust-judge/frontend`）：

```bash
scp web/index.html user@server:/tmp/index.html
ssh user@server 'sudo -n install -d -m 0755 /opt/rust-judge/frontend \
  && sudo -n install -m 0644 /tmp/index.html /opt/rust-judge/frontend/index.html'
```

部署相关的 Secrets / Variables 全表见 `.github/workflows/ci.yml` 中 `deploy` job 的注释。

上线后先看 `GET /api/config` 的 `capabilities`，它决定 `/api/run` 能不能真的跑起来：

```bash
curl -s localhost:5050/api/config | jq '.capabilities'
```

- `isolation.*` 全为 `unsupported`：宿主没有 `bwrap`，或 `bwrap --unshare-all` 功能探针失败
  （常见于禁用了 user namespace）。此时 `/api/run` 直接被 422 `NSK3000` 拒绝，不会裸跑代码；
- `lifecycle.cancel=failed`：当前进程拿不到可写的 cgroup v2 子树（没做 `Delegate=` 或用非 root 跑）。

这两项都是**宿主能力**，不在静态二进制里，装 `bubblewrap` / 配好 cgroup 委派后才能判题。

### 鉴权：默认关闭

`--auth-token` / `NSK_AUTH_TOKEN` 是**可选**的：不配置时中间件直接放行（`/api/healthz` 本来就不鉴权），
外部用户可以匿名调用 `/api/run`。部署流水线为了对外直接可用，**不注入**任何令牌。

代价要说清楚：端口一旦对公网开放，任何人都能提交代码让服务器执行——沙箱隔离是唯一防线。
生产上至少做到：只暴露 5050、前置防火墙/安全组、在反向代理层加限流与来源限制，
需要身份时再给进程配 `NSK_AUTH_TOKEN`（无需改代码）。

### 前端连不上执行服务（浏览器报 `Failed to fetch`）

页面和 API 在**同一台机器**上，也不等于同源。浏览器只认 `协议 + 主机 + 端口`：
页面在 `http://host`（80），API 在 `http://host:5050`，端口不同就是跨域，预检不过
`fetch` 直接失败，页面只会显示"无法连接执行服务"。三层原因按顺序排掉：

1. **地址不能是 `127.0.0.1`。** 页面里的地址是在**访客浏览器**里解析的，写
   `http://127.0.0.1:5050` 指的是访客自己的电脑。前端默认值 `auto` 会取当前页面的
   主机名拼 5050（`http://host` → `http://host:5050`），只有 `file://` 直接打开时才退回本机。
2. **服务端要允许跨域。** 默认 `NSK_CORS_ORIGINS=*`；想收紧就配白名单
   （`NSK_CORS_ORIGINS=https://judge.example.com`）。别配完白名单忘了把页面地址写进去。
3. **https 页面不能直连 http 的 5050。** 混合内容会被浏览器硬拦，唯一出路是同源反代：

```caddyfile
# 页面与 API 同源：API 路径转发到本机 5050，其余交给静态页面。
# 前端「API 地址」留空即可（同源），不用改代码。
judge.example.com {
    @api path /api/*
    handle @api {
        reverse_proxy 127.0.0.1:5050
    }
    handle {
        root * /opt/rust-judge/frontend
        file_server
    }
}
```

这时服务端可以把 CORS 彻底关掉（`NSK_CORS_ORIGINS=` 空串）。

自检脚本里有一项专门守这个：预检 `OPTIONS /api/run` 必须 200 且带
`Access-Control-Allow-Origin`。同源反代部署（浏览器不跨域）用 `ORIGIN=none` 跳过：

```bash
ORIGIN=http://118.25.142.110 ./dev/smoke/curl-tests.sh http://118.25.142.110:5050
```

### 跑一次 `/api/run`

```bash
curl -s -X POST localhost:5050/api/run \
  -H 'content-type: application/json' \
  -d '{
    "request_id": "req-001",
    "cmd": [{
      "args": ["/bin/echo", "hello"],
      "stdin": { "content": "3\n" },
      "copy_out": ["stdout", "stderr"],
      "copy_out_cached": ["out.bin"],
      "cpu_limit_ns": 1000000000,
      "wall_time_ns": 5000000000,
      "memory_limit_bytes": 268435456,
      "process_limit": 16
    }]
  }' | jq
```

```json
{
  "request_id": "req-001",
  "status": "success",
  "verdict": "Accepted",
  "exit_status": 0,
  "time_ns": 1000000,
  "memory_bytes": 1048576,
  "wall_time_ns": 1200000,
  "files": { "stderr": "", "stdout": "3\n" },
  "file_ids": { "out.bin": "KT026KJGF7C3K1RQ" },
  "diagnostics": []
}
```

> 上面的响应示例来自桩后端（`--backend mock`）。`copy_out_cached` 的文件
> **只体现在 `file_ids` 里**，不会再被 base64 塞进 `files`——调用方要内容就去
> `GET /api/file/{file_id}`。一次 C++ 编译的产物约 24 kB，回传一份纯属浪费带宽和
> 一次序列化。同一路径若同时出现在 `copy_out` 和 `copy_out_cached` 里，按
> `copy_out` 的语义回内容（显式要求优先）。

### 工具链预热（首次运行不再慢）

服务启动后会在后台把 g++ / gcc / rustc / python3 / node 各跑一次「编译 + 链接
空程序」。原因很具体：云上冷启动的瓶颈**不是 CPU**——实测 `rustc -O` 第一次
`real 3.51s`，而 `user+sys` 只有 `0.20s`，95% 的时间是在等云盘把编译器、
sysroot 的 rlib、`cc1plus`、libstdc++ 头文件读进 page cache。预热把这笔一次性
成本挪到启动时，用户第一次「切到某个语言」就是热的。

预热是**优化，不是能力**：宿主没装某个工具链（`/bin/sh` 返回 127）记一条 INFO
跳过，其它失败记 WARN，两种都不阻塞启动、不占请求的并发预算；该语言原有的语义
（编译失败 / 422）完全不变。预热规格由内核自己的校验器在单测里把关
（`warmup_spec_satisfies_the_kernel_invariants`），不会出现「配置写错了、
预热安静地失效」。

```bash
journalctl -u nsk-server | grep 'toolchain warm'
# toolchain=g++      elapsed_ms=612  "toolchain warmed"
# toolchain=node     elapsed_ms=3    "toolchain not installed on this host; warmup skipped"
```

关掉它用 `--no-warmup` 或 `NSK_WARMUP=0`，代价是每次切到久未使用的语言都要
重新付这笔磁盘读成本。

### 文件缓存闭环

```bash
ID=$(curl -s -X POST 'localhost:5050/api/file?name=a.out' --data-binary 'compiled' | jq -r .file_id)
curl -s localhost:5050/api/file            # {"<id>":"a.out", ...}  id → 原始名称
curl -s localhost:5050/api/file/$ID        # 原始字节
curl -s -X DELETE localhost:5050/api/file/$ID -o /dev/null -w '%{http_code}\n'   # 204
```

`fileId` 可以喂给 `copy_in`，从而把「编译产物」搬到下一次执行：

```json
{ "cmd": [{ "args": ["/judge/a"], "copy_in": { "a": { "file_id": "KT026KJGF7C3K1RQ" } } }] }
```

### 测试

```bash
cargo test --workspace     # 113 个单元/集成测试 + 1 个 doctest（开发机）
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
```

### 线上自检：一条 curl 脚本

`dev/smoke/curl-tests.sh` 只用 `curl` + `jq`，对着**已运行**的实例做端到端自检
（探针、执行、文件缓存、错误码），每个用例打印 PASS/FAIL，失败退出码 1：

```bash
./dev/smoke/curl-tests.sh                              # 默认 http://127.0.0.1:5050
./dev/smoke/curl-tests.sh http://<公网IP>:5050          # 当前线上部署（无鉴权）
TOKEN=xxx ./dev/smoke/curl-tests.sh https://judge.example.com   # 开了令牌时
```

覆盖：`/api/healthz`、`/api/version`、`/api/config`（含能力矩阵断言）、`/api/run` 的 echo / stdin /
`copy_in` / `gcc 编译运行` / `g++ 编译运行` / 超时 / `copy_out_cached` + `fileId` 复用，以及
`/api/file` 上传→下载→删除、浏览器跨域预检、非法 JSON / 未知路径 / 空上传 / 未知字段四个错误码。
`real_kernel=false`（`--backend mock`）时执行类断言自动 SKIP，只验协议；
宿主没装 `g++` 时 C++ 那条自动 SKIP 而不是 FAIL。

手动打一发最小请求就够判断「通不通」：

```bash
curl -s -X POST http://<host>:5050/api/run -H 'content-type: application/json' -d '{
  "request_id":"t1",
  "cmd":[{"args":["/bin/echo","hello"],"copy_out":["stdout"],
          "cpu_limit_ns":1000000000,"wall_time_ns":5000000000,
          "memory_limit_bytes":268435456,"process_limit":16}]}' | jq
```

期望 `verdict: "Accepted"` 且 `files.stdout == "hello\n"`；若返回 `422 NSK3000`，
说明宿主机还缺 `bwrap` / cgroup 能力（见上面「以二进制方式常驻」一节的 `/api/config` 自检）。

测试分布：`nsk-file-store` 8、`nsk-judge` 40、`nsk-server` 46 + HTTP 集成 18（含 5 项跨域）。真实执行另有一套只在 Linux 目标主机上跑的用例，见下节。
其中 `backend::nsk` 的 30 项覆盖：13 个状态映射（含序列化名称 / `is_kernel_failure`
与内核逐变体对齐）、镜像边界常量与内核对齐、`NSK_COMPAT_VERSION` 与内核工作区版本对齐、
能力逐键映射、限额与工作区映射（含钳制与内核不变量）、relax 降级摘除策略域、
工作区路径与内核一致、fail-closed 拒绝，以及 create→copyIn→start→wait→copyOut→cleanup
全链路（成功 / 失败 / 取消 / relax 降级四条路径都会断言**不残留工作区**）。

后端选择（P0-4）另有 6 项：默认值落在 `nsk`、`mock` 只能显式选、取值字符串往返、
`nsk` 装配出桩 provider 时拒绝启动（`ensure_backend_is_honest`），以及能力摘要的
计数与退化清单。

### Linux 集成测试（P0-3）

`tests/http.rs` 跑在桩后端上；**真正执行程序**的验收在
`crates/nsk-server/tests/linux.rs`，由 `linux-integration` feature 开关：

```bash
# 目标主机：delegated cgroup v2 + bubblewrap
cargo test -p nsk-server --features linux-integration

# 没有目标主机时用容器（--privileged + --cgroupns=host）
./dev/linux-it/run.sh                  # 全部用例
./dev/linux-it/run.sh sigterm          # 只跑匹配名字的用例
```

每个用例拉起一个**真实的** `nsk-server` 进程（`NSK_BACKEND=nsk`），经 HTTP 打进去，
断言内核给出的状态、证据与副作用：

| 用例 | 断言的是什么 |
| --- | --- |
| `host_reports_a_real_kernel_and_the_required_capabilities` | `/api/version` 报 `real_kernel: true`，且 12 项能力全部 `available`（环境不对时这条先失败，给的是"缺什么"而不是超时） |
| `executes_a_real_program_and_returns_its_files` | copy_in → 执行 → copy_out 闭环、退出码、用量、**执行结束不残留工作区** |
| `wall_clock_limit_is_enforced` | 墙钟 1s 级别的 TLE，且 `wall_time_ns` 贴着限额而不是跑满程序自己的 sleep |
| `memory_limit_is_enforced_with_oom_evidence` | cgroup `memory.max` 触发 OOM，`memory_bytes` 贴着限额（不是靠退出码猜） |
| `process_limit_is_enforced` | `pids.max` 生效 → `Process Limit Exceeded` |
| `output_is_truncated_at_the_limit` | `Output Limit Exceeded`，且 `files.stdout` 恰好是被保留的前缀 |
| `disk_limit_is_enforced_by_the_workspace_watchdog` | 工作区超写被看门狗杀树（`NSK4300`），判定来自 `disk_limit_hits` 证据 |
| `copy_out_refuses_a_symlink_that_escapes_the_workspace` | 沙箱里 `ln -s /etc/passwd leak` 后读不回：`File Error` + `NSK1301`，响应里没有宿主内容 |
| `insufficient_capabilities_return_422_without_creating_a_sandbox` | 缺隔离机制时 `422` + `NSK3000`（预检拒绝，不是运行期 `NSK5001`）、**没有沙箱目录、没有 bwrap 进程** |
| `sigterm_cancels_in_flight_execution_and_reaps_the_process_tree` | `kill -TERM` 服务 → 在途执行被取消 → 进程树消失（按 `/proc` 里的标记断言）→ 工作区被回收 |

> 失败信息自带「服务端日志尾部 + 响应体」：看到的是 cgroup / bwrap 的具体报错，
> 而不是一个光秃秃的超时。

关停链路本身也在这一项里落地：`SIGTERM` 先置服务级 `CancelToken`（所有在途执行
通过 `CancelToken::child_of` 继承），再让 axum 停止收新连接并排空；排空有 15s 硬上限，
超时如实报失败并退出码非零，而不是假装自己还在服务。

---

## API（Phase 1）

所有接口都挂在 `/api` 前缀下（根路径留给同源反代的静态页面），下表路径已含该前缀。

| 方法 | 路径 | 说明 |
| --- | --- | --- |
| `POST` | `/api/run` | 执行一次受限程序（`cmd` 数组长度必须为 1） |
| `POST` | `/api/file` | 上传文件，返回 `fileId`（`?name=`、`?scope=`） |
| `GET` | `/api/file` | `fileId` → 原始名称的映射 |
| `GET` | `/api/file/{fileId}` | 下载内容 |
| `DELETE` | `/api/file/{fileId}` | 删除 |
| `GET` | `/api/version` | 版本与 provider 信息 |
| `GET` | `/api/config` | 能力快照与生效限额 |
| `GET` | `/api/healthz` | 存活探针（不需要令牌） |

请求字段同时接受 snake_case（本项目契约）与 go-judge 的 camelCase（`cpuLimit`、
`copyIn`、`procLimit`…），官方示例请求可以直接打进 `/api/run`。响应里 `status` 是 NSK 原始
状态名，`verdict` 是 go-judge 兼容判定 —— 两者都保留，前者用于调试与证据追溯。

`max_disk_bytes`（别名 `diskLimit`）是**工作区写入总量**上限：内核没有可移植的硬配额，
由工作区看门狗反应式执行（超限杀树，判定来自 `disk_limit_hits` 证据 → `Disk Limit Exceeded`，
超写量上界是"采样间隔 × 写入速率"）。未给出时沿用内核参考值 64 MiB —— 这是唯一一个
"没要求也有隐形上限"的字段，写放大的程序要显式抬高，或同时抬高 `memory_limit_bytes`
（写文件会占 cgroup 的 page cache，内存限额可能先于磁盘看门狗触发）。

### 错误响应

```json
{ "error": { "code": "NSK3000", "message": "...", "diagnostics": [...] } }
```

| code | HTTP | 含义 |
| --- | --- | --- |
| `NSK1000` | 400 | 请求结构非法 / 字段越界（可执行文件形式、参数与 env 边界同内核规则）/ `cmd` 长度不为 1 |
| `NSK1001` | 400 | 路径不安全（绝对路径、`..`、反斜杠、控制字符） |
| `NSK1002` | 400 | `copy_in` 引用的 `fileId` 非法或不存在 |
| `NSK1401` | 401 | 缺少或错误的 Bearer 令牌 |
| `NSK1404` | 404 | 无此端点 |
| `NSK2001` | 413 | 文件超过单文件上限 |
| `NSK2002` / `NSK2003` | 507 | 缓存容量 / 条目数耗尽 |
| `NSK2404` | 404 | 缓存 `fileId` 不存在（含已过期） |
| `NSK3000` | 422 | 平台能力不足，fail-closed 拒绝（**不会启动任何进程**） |
| `NSK4000` | 429 | 并发预算耗尽 |
| `NSK5000` | 504 | 服务层保护性超时（区别于沙箱自身 TLE） |
| `NSK5001` / `NSK5002` | 500 | 后端 / 内部错误 |

响应 `diagnostics` 里还会出现：`NSK3001`（能力被显式降级）、`NSK3100`（verdict 在兼容
模式下被折叠）、`NSK1200`（输出上限被服务端钳制）、`NSK1300`（文件非 UTF-8，已 base64）、
`NSK1003`（声明的 `copy_out` 文件没产出 → `File Error`）。

真实内核后端另外会产出：`NSK1211`（限额超出内核边界 / 违反内核不变量被钳制）、
`NSK1212`（进程被信号终止）、`NSK1213`（取消后跳过 `copy_out`）、`NSK1215`
（`relax_unsupported` 放行的要求域已在内核策略里摘除）、`NSK1216`（relax 的能力键
无法映射到内核策略，已忽略）、`NSK1301`（`copy_out` 文件读不到，不伪造内容）、
`NSK1500`（沙箱资源回收失败）；内核自己的诊断（`NSK4xxx` OOM / `NSK7xxx` 清理等）
原样透传，`detail` 里带 `source: "nsk"` 与严重级别。

---

## 配置

命令行优先于环境变量，环境变量优先于默认值。

| 参数 | 环境变量 | 默认 | 说明 |
| --- | --- | --- | --- |
| `--backend` | `NSK_BACKEND` | `nsk` | `nsk`（真实内核，默认）或 `mock`（脚本化结果，必须显式选）；`nsk` 不可用、或装配出内核的桩 provider 时启动失败 |
| `-b/--bind` | `NSK_BIND` | `127.0.0.1:5050` | 监听地址 |
| `-t/--auth-token` | `NSK_AUTH_TOKEN` | 无 | Bearer 令牌；**未配置即不鉴权**（全部接口匿名可调）；`/api/healthz` 始终除外 |
| `--cors-origins` | `NSK_CORS_ORIGINS` | `*` | 跨域来源：`*`（任意）、空串（关闭，适合同源反代）或逗号分隔白名单 |
| `-p/--parallelism` | `NSK_MAX_PARALLELISM` | `8` | 并发预算，超限 `429` |
| `--workspace-base` | `NSK_WORKSPACE_BASE` | 内核默认（`<tmp>/nsk-workspaces`） | 沙箱工作区基准目录；实际工作区在 `<base>/nsk-workspaces/<id>` |
| | `NSK_MAX_BODY_BYTES` | `32 MiB` | 请求体上限 |
| | `NSK_MAX_OUTPUT_BYTES` | `8 MiB` | 单请求输出上限（超出被钳制并记录诊断） |
| | `NSK_MAX_FILE_BYTES` | `64 MiB` | 单文件上限 |
| | `NSK_FILE_STORE_BYTES` | `512 MiB` | 缓存总量上限 |
| | `NSK_FILE_TTL_SECS` | `1800` | 缓存 TTL |
| | `NSK_REQUEST_TIMEOUT_SECS` | `30` | 服务层保护性超时 |
| `--allow-relax-unsupported` | `NSK_ALLOW_RELAX_UNSUPPORTED` | `false` | 允许请求摘除不支持的能力（每次降级都写诊断，且摘除会传导到内核策略） |
| `--no-warmup` | `NSK_WARMUP` | 预热开启（`NSK_WARMUP=0` 关闭） | 启动后在后台预热 g++/gcc/rustc/python3/node，消除首次运行的冷读；失败只 WARN |
| `--verdict-mode` | `NSK_VERDICT_MODE` | `extended` | `extended` 或 `go-judge`（后者折叠 NSK 独有状态） |
| | `RUST_LOG` | `info,tower_http=warn` | 日志级别 |

监听非 loopback 地址却没配令牌时，启动日志会告警 —— 那等于把执行能力开放给任何能连上端口的人。

---

## 设计约束（改代码前请先读）

1. **Fail-closed。** 能力不足就拒绝（`422`），不静默降级为无隔离执行。降级必须由请求显式
   声明（`relax_unsupported`）且服务端策略允许，并且**每一项降级都要出现在 `diagnostics` 里**。
2. **状态不靠退出码猜。** `MemoryLimitExceeded` / `ProcessLimitExceeded` / `DiskLimitExceeded`
   只由内核证据判定。所有 `is_kernel_failure()` 的状态强制映射为错误类 verdict，且有单测守着。
3. **不修改内核接口。** `nsk-core` / `nsk-policy` / `nsk-provider` 不为服务层让步；服务层只调用
   `nsk-runtime` 的公共 API。
4. **文件缓存留在服务层。** 不挂进 NSK workspace，不进内核。
5. **路径两道校验。** 字符串层拒绝绝对路径 / `..` / 反斜杠 / 控制字符；落盘时再
   `canonicalize()` + `starts_with(root)` 复核符号链接逃逸。
6. **诊断不丢。** 映射过程中不得吞掉内核 evidence，它们是判定与排障的唯一依据。

---

## 真实内核后端（`NskBackend`）

一个文件：`crates/nsk-server/src/backend/nsk.rs`。执行流程是设计稿 §8.1 的直译：

```
create(spec) → 写 copyIn → start(id) → wait(id)〔轮询 CancelToken → cancel(id)〕
             → 读 copyOut → cleanup(id)
```

几处必须解释的取舍：

1. **能力逐键映射，不压布尔值。** 内核 6 种状态压到 3 种时是保守的：
   `PermissionDenied` / `NotConfigured` / `Unknown` 都落到 `failed`，只有内核明说
   "本平台没有这个机制" 才是 `unsupported`。多个备选机制（cgroup / rlimit / watchdog）
   按 `available > failed > unsupported` 择优。
2. **五条路径都要 `cleanup`，但不靠人肉 review。** `SandboxCleanup` 在 `create`
   之前 arm，每条退出路径显式 `release(CleanupPath::*)`；`Drop` 兜住"服务层 504 把
   future 直接丢掉"这种情况（转后台任务）。审查方式：
   `git grep -n "CleanupPath::" crates/nsk-server/src/backend/nsk.rs`。
3. **工作区由服务层删。** `WorkspaceSpec::ephemeral()` 让内核建目录，但
   `cleanup_on_exit` 被显式关掉 —— `copyOut` 要在 `wait` 之后读，内核删了就读不到。
   路径按"同一份 `WorkspaceManagerConfig`"派生（`<base>/nsk-ws-<id8>`），有单测直接
   对着内核的 `prepare` 断言两边一致。
4. **写不进去/读不出来都要明说。** `copyIn` 落盘失败或越界直接失败；`copyOut` 读不到
   的路径**不放进** `files`（服务层判 `File Error`），绝不伪造空内容。
5. **取消要等到终态。** `cancel(id)` 之后仍然 `wait(id)`：只有见到终态才能确认进程树
   已死，这时 `cleanup` 才有意义。
6. **`relax_unsupported` 会传导到内核策略。** 能力预检放行的每一项降级都写进
   `SandboxSpec::relaxed_capabilities`，后端按它从内核策略里摘除对应的要求域
   （隔离域 / `no_new_privileges` / CPU 限额），服务层 `NSK3001` 与后端 `NSK1215`
   各留一条诊断。没有这一步，内核仍按全隔离 fail-closed，显式降级会被拒成 500。
   内存 / 进程数限额在内核是必填且零机制时必拒，没有「不限」的编码，relax 对它们
   保持原值、由内核自己裁决 —— 那仍然是 fail-closed，不是静默放行。
7. **映射对齐内核，而不是等内核拒绝。** 能拒成 400 的畸形输入（相对路径可执行文件、
   env 键字符集、参数 / env 越界）在映射层就拒掉；能钳制的限额（含内核不变量
   `cpu_time <= wall_time`、`max_output >= combined`）钳制并记 `NSK1211`。
   镜像常量（`nsk-judge::types::bounds`）与 `nsk-core::validation` 的一致性、
   13 个状态的序列化名称与 `is_kernel_failure` 分类，都有单测逐变体对着内核断言。

### 后端选择与启动守门（P0-4）

默认值是 `nsk`。理由是**交付诚实**：这个服务存在的意义就是执行受限程序，默认跑桩后端
等于默认交付一个"每个请求都返回脚本内容"的假服务；而显式选择 `mock` 的人一定知道
自己在干什么（联调协议、跑 CI、在没装内核的机器上看接口形状）。

三条启动规则：

| 情形 | 行为 |
| --- | --- |
| `--backend nsk`，provider 不可用（缺 bubblewrap / cgroup） | 启动失败，`ExitCode::FAILURE` |
| `--backend nsk`，装配出内核自带的 mock provider | 启动失败（`BackendSelectionError::StubKernelProvider`），不降级 |
| `--backend mock` | 启动，`real_kernel: false`，WARN 说明"什么都不执行" |

第二条是最容易漏的：内核的 mock provider 能成功装配、能力还全报 `available`，
唯一的区别是 `provider_name == "mock"`。只看"能不能装配"就会在这里静默降级，
所以 `ensure_backend_is_honest` 单独守这一条，并有单测钉住它是错误而非 WARN。

启动日志的形态：

```text
INFO  execution backend ready backend=nsk provider=macos platform=macos kernel_version=0.1.0 \
      real_kernel=true capabilities_total=12 capabilities_available=6 capabilities_failed=2 capabilities_unsupported=4
INFO  platform capability capability=isolation.filesystem state="failed"
...（逐键）
WARN  execution backend is degraded: requests requiring these capabilities are rejected with 422 \
      degraded=isolation.filesystem=failed, isolation.network=failed, ...
```

摘要行给出可直接检索的计数，逐键行保留 `failed` / `unsupported` 的区别，退化清单压成
一条 WARN —— 它决定请求会不会被 `422` 拒绝，不该混在一堆 INFO 里靠人翻。

### 版本兼容

`NskBackend` 编译时对齐的 NSK 版本写在 `NSK_COMPAT_VERSION`（当前 `0.1.0`，即
`../erustcn` 工作区的 crate 版本）。内核 crate 不在运行时暴露版本，所以用
`compat_version_matches_the_kernel_workspace` 单测直接读内核清单断言两者一致：
内核升级而常量没跟上时测试失败，而不是悄悄漂移。`/api/version` 的 `provider.version`
上报的就是这个值。

### P0-3 在真实主机上查出的内核缺陷（已在 `../erustcn` 修复）

真实执行一跑起来就暴露了两个问题，都是内核侧的，服务层绕不过去：

1. **沙箱进程从未进入自己的 cgroup。** `LinuxResources` 没有重写
   `ProviderResources::attach`（trait 默认是空实现），于是 `memory.max` / `pids.max` /
   `cpu.max` 全都写在**空组**上：限额不生效、`memory.current` 与 `pids.events` 恒为 0
   （OOM / PID / 磁盘的 §7.4 证据永远缺失）、`cgroup.kill` 没有对象可杀。
   内核自己的 `fork_bomb_hits_pid_limit` 把 `NonZeroExit` 也算通过，所以一直没被发现。
2. **`spawn` 之后再 attach 仍然会输给 bubblewrap 的早期 fork。** 实测子进程 100%
   落在父 cgroup 里（`cgroup.procs` 只有 bwrap 自己）。修法是让子进程在 **pre-exec
   钩子**里把自己写进 `cgroup.procs`（`ProcessSpec::cgroup_procs`），`exec` 之前就
   没有竞争窗口了；这个 open 必须在父进程完成，因为子进程此时已经套上了
   `RLIMIT_NOFILE`（常为 64），并发下会 `EMFILE`。

改完之后 `pids.current` / `memory.current` 才反映真实值，OOM / PID 超限 / 用量上报
才成立 —— P0-3 的 10 个用例里有 6 个直接依赖这两处修复。服务层仍然只调用内核的公共
API（没有把内核逻辑搬进服务层，也没有改内核的错误语义）。

已知缺口（已记进 `to-do.md`）：

- 内核 `SandboxManager` 没有公开的"移除注册表条目"接口，`create/start/wait` 直连的
  用法会在长跑服务里累积终态记录（`execute()` 内部会 remove，但我们需要在 start 前
  写 `copyIn`，用不了它）；

---

## 术语

- **NSK**（Native Sandbox Kernel）：Rust 编写、跨平台、操作系统原生的程序隔离执行内核。
  原则是 fail-closed、能力诚实上报、状态确定性判定。仓库外的独立项目。
- **go-judge**：把沙箱封装成 REST/gRPC 的执行服务，本项目协议形状的参照对象
  （[repo](https://github.com/criyle/go-judge)、[API](https://docs.goj.ac/api)）。
- **verdict**：面向 OJ 的判定（`Accepted`、`Time Limit Exceeded`…），是 `SandboxStatus` 的
  一种面向客户端的投影。

---

## 参考

- 设计稿：[`executor-service-design.md`](./executor-service-design.md)
- 任务清单：[`to-do.md`](./to-do.md)
- go-judge：<https://github.com/criyle/go-judge> ｜ <https://docs.goj.ac/api> ｜ <https://docs.goj.ac/example>
