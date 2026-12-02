//! 服务配置：环境变量优先，命令行参数可覆盖关键项。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use nsk_file_store::FileStoreConfig;
use nsk_judge::verdict::VerdictMode;
use nsk_judge::JudgeConfig;

/// 配置错误。
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

impl ConfigError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// 执行后端选择。
///
/// 真实内核与桩后端的切换必须是**显式**的：`nsk` 缺失内核时启动失败，
/// 绝不悄悄退回 `mock`——那会让部署方以为自己在跑沙箱。
///
/// **默认是 `nsk`**（P0-4 的决策）：这个服务的存在意义就是执行受限程序，
/// 默认跑一个"什么都返回不了"的桩后端等于默认交付一个假服务。代价是没装
/// 内核的机器上必须显式 `NSK_BACKEND=mock` 才能启动——这正是我们要的：
/// 想跑桩后端的人一定知道自己为什么跑。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// 桩后端：校验收发都真实，但不执行任何程序。**必须显式选择**。
    Mock,
    /// 真实 NSK 内核（默认）。
    #[default]
    Nsk,
}

impl BackendKind {
    /// 序列化用名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mock => "mock",
            Self::Nsk => "nsk",
        }
    }

    fn parse(raw: &str, source: &str) -> Result<Self, ConfigError> {
        match raw {
            "mock" => Ok(Self::Mock),
            "nsk" => Ok(Self::Nsk),
            other => Err(ConfigError::new(format!(
                "{source} must be 'mock' or 'nsk', got {other}"
            ))),
        }
    }
}

/// CORS（跨域）策略。
///
/// 浏览器判定同源只看 `协议 + 主机 + 端口`：页面在 `http://host`（80），
/// API 在 `http://host:5050`，对浏览器来说就是**跨域**。预检不通过，
/// `fetch` 直接以 `Failed to fetch` 失败，页面上只会看到"连不上执行服务"。
/// 前端与后端同机不同端口部署（本项目的线上形态）时必须放开，否则页面永远连不上。
///
/// 取值（`NSK_CORS_ORIGINS` / `--cors-origins`）：
///
/// - 不设置或 `*` → 任意来源（默认，见下）；
/// - 空串 → 不下发 CORS 头，只适合同源反向代理（最安全）；
/// - 逗号分隔清单 → 精确匹配的来源，如 `https://judge.example.com`。
///
/// 默认放开任意来源是一个**有意的取舍**：这个服务默认不鉴权、端口直接对公网开放，
/// 任何人都能 `curl` 调 `/api/run`，CORS 并不是它的鉴权边界。真正需要限制的是鉴权与
/// 网络层；CORS 只决定"浏览器里的 JS 能不能读响应"。要收紧来源就配清单，
/// 要收紧调用方就配 `NSK_AUTH_TOKEN`。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CorsOrigins {
    /// 允许任意来源（`Access-Control-Allow-Origin: *`）。
    #[default]
    Any,
    /// 不下发任何 CORS 头。
    Disabled,
    /// 精确匹配的来源白名单。
    List(Vec<String>),
}

impl CorsOrigins {
    /// 序列化用名称（启动日志与 `/api/config` 展示）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Disabled => "disabled",
            Self::List(_) => "list",
        }
    }

    fn parse(raw: &str, source: &str) -> Result<Self, ConfigError> {
        let trimmed = raw.trim();
        if trimmed == "*" {
            return Ok(Self::Any);
        }
        if trimmed.is_empty() {
            return Ok(Self::Disabled);
        }
        let mut list = Vec::new();
        for item in trimmed.split(',') {
            let origin = item.trim();
            if origin.is_empty() {
                continue;
            }
            // 非法头值等到运行时才发现就太晚了：一个拼错的来源会让整层失效。
            if axum::http::HeaderValue::from_str(origin).is_err() {
                return Err(ConfigError::new(format!(
                    "{source} contains an invalid origin: {origin}"
                )));
            }
            list.push(origin.to_string());
        }
        if list.is_empty() {
            return Ok(Self::Disabled);
        }
        Ok(Self::List(list))
    }
}

/// 服务配置。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// 执行后端。
    pub backend: BackendKind,
    /// 监听地址。
    pub bind: SocketAddr,
    /// 访问令牌；`None` 表示不鉴权（仅建议在 127.0.0.1 上使用）。
    pub auth_token: Option<String>,
    /// 跨域策略；默认放开任意来源（见 [`CorsOrigins`]）。
    pub cors: CorsOrigins,
    /// 沙箱工作区的基准目录；`None` 用内核默认（`<tmp>/nsk-workspaces`）。
    ///
    /// 生产上指向一块专用磁盘（避免 /tmp 被写满），测试里指向临时目录，
    /// 好让“执行结束没有残留工作区”这类断言有确定的观察对象。
    pub workspace_base: Option<PathBuf>,
    /// 请求体字节上限。
    pub max_body_bytes: usize,
    /// 并发执行预算。
    pub max_parallelism: usize,
    /// 单次请求输出上限（stdout + stderr）。
    pub max_output_bytes: u64,
    /// 单个读回文件 / 缓存文件的大小上限。
    pub max_file_bytes: u64,
    /// 文件缓存总字节上限。
    pub file_store_bytes: u64,
    /// 文件缓存 TTL。
    pub file_ttl: Duration,
    /// 后台清扫间隔。
    pub sweep_interval: Duration,
    /// 服务层保护性超时。
    pub request_timeout: Duration,
    /// 是否允许请求摘除不支持的能力要求。
    pub allow_relax_unsupported: bool,
    /// 启动后是否在后台预热工具链（见 `NskBackend::warm_toolchains`）。
    ///
    /// 预热把「编译器/标准库从云盘读进 page cache」的冷启动成本从用户第一次
    /// 切到某语言，挪到服务启动时。它不影响任何能力判定，失败只 WARN。
    pub warmup: bool,
    /// verdict 输出口径。
    pub verdict_mode: VerdictMode,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            backend: BackendKind::default(),
            bind: "127.0.0.1:5050".parse().expect("static addr"),
            auth_token: None,
            cors: CorsOrigins::default(),
            workspace_base: None,
            max_body_bytes: 32 * 1024 * 1024,
            max_parallelism: 8,
            max_output_bytes: 8 * 1024 * 1024,
            max_file_bytes: 64 * 1024 * 1024,
            file_store_bytes: 512 * 1024 * 1024,
            file_ttl: Duration::from_secs(30 * 60),
            sweep_interval: Duration::from_secs(60),
            request_timeout: Duration::from_secs(30),
            allow_relax_unsupported: false,
            warmup: true,
            verdict_mode: VerdictMode::Extended,
        }
    }
}

impl ServerConfig {
    /// 从环境变量读取配置。
    ///
    /// 支持的变量见 README「配置」一节；未知变量忽略，非法值直接报错
    /// （配置错误不应该在运行时才暴露）。
    pub fn from_env() -> Result<Self, ConfigError> {
        let mut config = Self::default();

        if let Ok(value) = std::env::var("NSK_BACKEND") {
            config.backend = BackendKind::parse(&value, "NSK_BACKEND")?;
        }
        if let Ok(value) = std::env::var("NSK_BIND") {
            config.bind = value.parse().map_err(|_| {
                ConfigError::new(format!("NSK_BIND is not a valid socket address: {value}"))
            })?;
        }
        if let Ok(value) = std::env::var("NSK_WORKSPACE_BASE") {
            if !value.is_empty() {
                config.workspace_base = Some(PathBuf::from(value));
            }
        }
        if let Ok(value) = std::env::var("NSK_AUTH_TOKEN") {
            if !value.is_empty() {
                config.auth_token = Some(value);
            }
        }
        if let Ok(value) = std::env::var("NSK_CORS_ORIGINS") {
            config.cors = CorsOrigins::parse(&value, "NSK_CORS_ORIGINS")?;
        }
        if let Ok(value) = std::env::var("NSK_MAX_BODY_BYTES") {
            config.max_body_bytes = parse_usize("NSK_MAX_BODY_BYTES", &value)?;
        }
        if let Ok(value) = std::env::var("NSK_MAX_PARALLELISM") {
            config.max_parallelism = parse_usize("NSK_MAX_PARALLELISM", &value)?;
        }
        if let Ok(value) = std::env::var("NSK_MAX_OUTPUT_BYTES") {
            config.max_output_bytes = parse_u64("NSK_MAX_OUTPUT_BYTES", &value)?;
        }
        if let Ok(value) = std::env::var("NSK_MAX_FILE_BYTES") {
            config.max_file_bytes = parse_u64("NSK_MAX_FILE_BYTES", &value)?;
        }
        if let Ok(value) = std::env::var("NSK_FILE_STORE_BYTES") {
            config.file_store_bytes = parse_u64("NSK_FILE_STORE_BYTES", &value)?;
        }
        if let Ok(value) = std::env::var("NSK_FILE_TTL_SECS") {
            config.file_ttl = Duration::from_secs(parse_u64("NSK_FILE_TTL_SECS", &value)?);
        }
        if let Ok(value) = std::env::var("NSK_REQUEST_TIMEOUT_SECS") {
            config.request_timeout =
                Duration::from_secs(parse_u64("NSK_REQUEST_TIMEOUT_SECS", &value)?);
        }
        if let Ok(value) = std::env::var("NSK_ALLOW_RELAX_UNSUPPORTED") {
            config.allow_relax_unsupported = parse_bool("NSK_ALLOW_RELAX_UNSUPPORTED", &value)?;
        }
        if let Ok(value) = std::env::var("NSK_WARMUP") {
            config.warmup = parse_bool("NSK_WARMUP", &value)?;
        }
        if let Ok(value) = std::env::var("NSK_VERDICT_MODE") {
            config.verdict_mode = match value.as_str() {
                "extended" => VerdictMode::Extended,
                "go-judge" | "gojudge" | "compat" => VerdictMode::GoJudgeCompat,
                other => {
                    return Err(ConfigError::new(format!(
                        "NSK_VERDICT_MODE must be 'extended' or 'go-judge', got {other}"
                    )))
                }
            };
        }

        config.validate()?;
        Ok(config)
    }

    /// 应用命令行参数。未知参数直接报错，避免“看起来生效其实没生效”。
    pub fn apply_args(&mut self, args: &[String]) -> Result<(), ConfigError> {
        let mut index = 0;
        while index < args.len() {
            let arg = args[index].as_str();
            match arg {
                "--backend" => {
                    let value = next_value(args, &mut index, arg)?;
                    self.backend = BackendKind::parse(value, "--backend")?;
                }
                "--bind" | "-b" => {
                    let value = next_value(args, &mut index, arg)?;
                    self.bind = value.parse().map_err(|_| {
                        ConfigError::new(format!("--bind expects a socket address, got {value}"))
                    })?;
                }
                "--workspace-base" => {
                    let value = next_value(args, &mut index, arg)?;
                    if value.is_empty() {
                        return Err(ConfigError::new("--workspace-base must not be empty"));
                    }
                    self.workspace_base = Some(PathBuf::from(value));
                }
                "--auth-token" | "-t" => {
                    let value = next_value(args, &mut index, arg)?;
                    self.auth_token = Some(value.to_string());
                }
                "--cors-origins" => {
                    let value = next_value(args, &mut index, arg)?;
                    self.cors = CorsOrigins::parse(value, "--cors-origins")?;
                }
                "--parallelism" | "-p" => {
                    let value = next_value(args, &mut index, arg)?;
                    self.max_parallelism = parse_usize("--parallelism", value)?;
                }
                "--allow-relax-unsupported" => {
                    self.allow_relax_unsupported = true;
                }
                "--no-warmup" => {
                    self.warmup = false;
                }
                "--verdict-mode" => {
                    let value = next_value(args, &mut index, arg)?;
                    self.verdict_mode = match value {
                        "extended" => VerdictMode::Extended,
                        "go-judge" => VerdictMode::GoJudgeCompat,
                        other => {
                            return Err(ConfigError::new(format!(
                                "--verdict-mode must be 'extended' or 'go-judge', got {other}"
                            )))
                        }
                    };
                }
                other => {
                    return Err(ConfigError::new(format!(
                        "unknown argument {other}; see --help"
                    )))
                }
            }
            index += 1;
        }

        self.validate()
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.max_parallelism == 0 {
            return Err(ConfigError::new("max_parallelism must be greater than 0"));
        }
        if self.max_body_bytes == 0 {
            return Err(ConfigError::new("max_body_bytes must be greater than 0"));
        }
        if self.request_timeout.is_zero() {
            return Err(ConfigError::new("request_timeout must be greater than 0"));
        }
        if self.file_ttl.is_zero() {
            return Err(ConfigError::new("file_ttl must be greater than 0"));
        }
        Ok(())
    }

    /// 转换为编排层配置。
    pub fn judge_config(&self) -> JudgeConfig {
        JudgeConfig {
            max_parallelism: self.max_parallelism,
            max_output_bytes: self.max_output_bytes,
            max_file_bytes: self.max_file_bytes,
            request_timeout: self.request_timeout,
            max_copy_out_files: 16,
            verdict_mode: self.verdict_mode,
            allow_relax_unsupported: self.allow_relax_unsupported,
        }
    }

    /// 转换为文件缓存配置。
    pub fn file_store_config(&self) -> FileStoreConfig {
        FileStoreConfig {
            max_file_bytes: self.max_file_bytes,
            max_total_bytes: self.file_store_bytes,
            max_entries: 4096,
            ttl: self.file_ttl,
        }
    }

    /// 人类可读的帮助信息。
    pub fn help() -> &'static str {
        "\
nsk-server - NSK 执行服务

USAGE:
    nsk-server [OPTIONS]

OPTIONS:
        --backend <KIND>             执行后端：nsk（默认，真实内核）或 mock（桩后端，不执行程序）
    -b, --bind <ADDR>             监听地址，默认 127.0.0.1:5050
    -t, --auth-token <TOKEN>      Bearer 令牌鉴权
        --cors-origins <ORIGINS>  跨域来源：*（默认，任意来源）、空串（关闭，适合同源反代）
                                  或逗号分隔白名单，如 https://judge.example.com
    -p, --parallelism <N>         并发执行预算，默认 8
        --workspace-base <DIR>    沙箱工作区基准目录，默认 <tmp>/nsk-workspaces
        --allow-relax-unsupported 允许请求摘除本平台不支持的能力要求
        --no-warmup               启动后不预热工具链（默认预热，用于消除首次运行的冷读）
        --verdict-mode <MODE>     extended（默认）或 go-judge
    -h, --help                    显示帮助
    -V, --version                 显示版本

环境变量：
    NSK_BACKEND, NSK_BIND, NSK_AUTH_TOKEN, NSK_CORS_ORIGINS, NSK_WORKSPACE_BASE, NSK_MAX_BODY_BYTES, NSK_MAX_PARALLELISM,
    NSK_MAX_OUTPUT_BYTES, NSK_MAX_FILE_BYTES, NSK_FILE_STORE_BYTES,
    NSK_FILE_TTL_SECS, NSK_REQUEST_TIMEOUT_SECS, NSK_ALLOW_RELAX_UNSUPPORTED,
    NSK_WARMUP, NSK_VERDICT_MODE, RUST_LOG
"
    }
}

fn next_value<'a>(
    args: &'a [String],
    index: &mut usize,
    flag: &str,
) -> Result<&'a str, ConfigError> {
    *index += 1;
    args.get(*index)
        .map(String::as_str)
        .ok_or_else(|| ConfigError::new(format!("{flag} requires a value")))
}

fn parse_usize(name: &str, value: &str) -> Result<usize, ConfigError> {
    value.parse().map_err(|_| {
        ConfigError::new(format!(
            "{name} must be a non-negative integer, got {value}"
        ))
    })
}

fn parse_u64(name: &str, value: &str) -> Result<u64, ConfigError> {
    value.parse().map_err(|_| {
        ConfigError::new(format!(
            "{name} must be a non-negative integer, got {value}"
        ))
    })
}

fn parse_bool(name: &str, value: &str) -> Result<bool, ConfigError> {
    match value {
        "1" | "true" | "TRUE" | "yes" => Ok(true),
        "0" | "false" | "FALSE" | "no" => Ok(false),
        other => Err(ConfigError::new(format!(
            "{name} must be true/false, got {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_sane() {
        let config = ServerConfig::default();
        // 默认必须是真实内核：桩后端只能显式选（见 `stub_backend_must_be_explicit`）。
        assert_eq!(config.backend, BackendKind::Nsk);
        assert_eq!(config.max_parallelism, 8);
        assert!(config.auth_token.is_none());
        assert!(!config.allow_relax_unsupported);
        // 预热默认开：它只影响首次运行快慢，不改变任何能力语义。
        assert!(config.warmup, "toolchain warmup must default to on");
        assert_eq!(config.verdict_mode, VerdictMode::Extended);
    }

    #[test]
    fn warmup_can_be_disabled_by_flag() {
        let mut config = ServerConfig::default();
        config
            .apply_args(&["--no-warmup".to_string()])
            .expect("--no-warmup is a valid flag");
        assert!(!config.warmup);
    }

    #[test]
    fn stub_backend_must_be_explicit() {
        // 默认不落在桩后端上，且桩后端仍可显式选择（开发机 / 协议联调）。
        let mut config = ServerConfig::default();
        config
            .apply_args(&["--backend".to_string(), "mock".to_string()])
            .expect("mock is a valid backend");
        assert_eq!(config.backend, BackendKind::Mock);

        // 两个取值都能从字符串稳定往返，`/api/config` 上报的字符串不会被悄悄改掉。
        for kind in [BackendKind::Nsk, BackendKind::Mock] {
            assert_eq!(
                BackendKind::parse(kind.as_str(), "test").expect("own name parses"),
                kind
            );
        }
    }

    #[test]
    fn selects_backend_explicitly() {
        let mut config = ServerConfig::default();
        config
            .apply_args(&["--backend".to_string(), "nsk".to_string()])
            .expect("nsk is a valid backend");
        assert_eq!(config.backend, BackendKind::Nsk);

        // 绝不接受"猜一个"：未知取值直接报错，避免以为切换生效了其实没有。
        let err = config
            .apply_args(&["--backend".to_string(), "auto".to_string()])
            .unwrap_err();
        assert!(err.to_string().contains("must be 'mock' or 'nsk'"));
    }

    #[test]
    fn parses_cli_overrides() {
        let mut config = ServerConfig::default();
        let args = [
            "--bind".to_string(),
            "0.0.0.0:6000".to_string(),
            "--parallelism".to_string(),
            "2".to_string(),
            "--auth-token".to_string(),
            "secret".to_string(),
        ];
        config.apply_args(&args).expect("should parse");
        assert_eq!(config.bind.port(), 6000);
        assert_eq!(config.max_parallelism, 2);
        assert_eq!(config.auth_token.as_deref(), Some("secret"));
    }

    #[test]
    fn rejects_unknown_argument() {
        let mut config = ServerConfig::default();
        let err = config.apply_args(&["--nope".to_string()]).unwrap_err();
        assert!(err.to_string().contains("unknown argument"));
    }

    #[test]
    fn rejects_zero_parallelism() {
        let mut config = ServerConfig::default();
        let err = config
            .apply_args(&["--parallelism".to_string(), "0".to_string()])
            .unwrap_err();
        assert!(err.to_string().contains("max_parallelism"));
    }

    #[test]
    fn cors_defaults_to_any_origin() {
        // 前端与后端同机不同端口是默认部署形态，默认不放开就等于默认连不上。
        assert_eq!(ServerConfig::default().cors, CorsOrigins::Any);
    }

    #[test]
    fn parses_cors_origins() {
        assert_eq!(CorsOrigins::parse("*", "test").unwrap(), CorsOrigins::Any);
        assert_eq!(
            CorsOrigins::parse("  ", "test").unwrap(),
            CorsOrigins::Disabled,
            "空串显式关闭（同源反代部署）"
        );
        assert_eq!(
            CorsOrigins::parse(" https://a.example , https://b.example ", "test").unwrap(),
            CorsOrigins::List(vec![
                "https://a.example".to_string(),
                "https://b.example".to_string()
            ])
        );
        // 拼错的来源在启动时就要炸，而不是运行时静默失效。
        assert!(CorsOrigins::parse("https://a.example\nhttps://evil.example", "test").is_err());
    }

    #[test]
    fn cli_overrides_cors() {
        let mut config = ServerConfig::default();
        config
            .apply_args(&["--cors-origins".to_string(), "".to_string()])
            .expect("empty disables cors");
        assert_eq!(config.cors, CorsOrigins::Disabled);
    }
}
