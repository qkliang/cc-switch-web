//! misc 领域路由（由 src-tauri/src/commands/config.rs / misc.rs / custom_icon.rs /
//! workspace.rs / terminal_launch.rs / profile.rs / deeplink.rs 对应命令移植）。
//!
//! 桌面专属能力在 Web 模式下的处理：
//! - 打开文件夹 / 链接 → `xdg-open` 子进程（继承 native-shell 传入的桌面环境变量）；
//! - Deep Link、目录选择器、桌面应用检测 → 明确错误或安全默认值；
//! - 工具生命周期（安装 / 升级 / 卸载）→ 桌面版的 `commands` 模块不可导出，仅保留版本探测。

use super::helpers;
use crate::Managers;
use cc_switch_lib::app_config::AppType;
use cc_switch_lib::config;
use cc_switch_lib::database::CustomIconEntry;
use cc_switch_lib::init_status;
use cc_switch_lib::openclaw_config::get_openclaw_dir;
use cc_switch_lib::services::profile::{ProfilePayload, ProfileScope, ProfileService};
use cc_switch_lib::services::ProviderService;
use cc_switch_lib::store::AppState;
use serde_json::{json, Map, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

type RouteResult = Result<Value, String>;

// ============================================================================
// 通用辅助
// ============================================================================

/// 用 `xdg-open` 打开路径（Web 模式替代桌面版 opener 插件）。
fn open_path(path: &Path) -> Result<(), String> {
    Command::new("xdg-open")
        .arg(path)
        .envs(crate::terminal_env())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开失败: {e}"))
}

/// 外部链接白名单：只允许 `http:` / `https:` / `mailto:`（桌面版 `validate_external_url`
/// 依赖 `url` crate，Web 侧无此依赖，这里手写等价的校验与裸域名补全）。
fn validate_external_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let invalid = || "链接格式无效".to_string();
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let rest = &raw[lower.find("://").unwrap() + 3..];
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        if host.is_empty() {
            return Err(invalid());
        }
        return Ok(raw.to_string());
    }
    if lower.starts_with("mailto:") {
        return Ok(raw.to_string());
    }
    // 其他自定义协议（javascript:、file: 等）一律拒绝
    if raw.contains(':') {
        return Err("只能打开 http、https 或 mailto 链接".to_string());
    }
    // 裸域名按旧行为补 `https://`
    let host = raw.split(['/', '?', '#']).next().unwrap_or("");
    if !host.is_empty() && (host.contains('.') || host == "localhost") && !raw.contains(char::is_whitespace) {
        Ok(format!("https://{raw}"))
    } else {
        Err(invalid())
    }
}

fn open_url(url: &str) -> Result<(), String> {
    let url = validate_external_url(url)?;
    open_path(Path::new(&url))
}

fn which_command(cmd: &str) -> bool {
    Command::new("which")
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// shell 里的一个词：只含安全字符时原样写，否则加单引号。
fn shell_word(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '='));
    if plain {
        value.to_string()
    } else {
        shell_single_quote(value)
    }
}

/// 同一进程里连开几个终端 / 写几个临时文件也不会撞名。
fn unique_temp_path(stem: &str, ext: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or_default();
    std::env::temp_dir().join(format!(
        "{stem}_{}_{nanos:x}{}.{ext}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ))
}

fn valid_shell_name(shell: &str) -> bool {
    matches!(
        shell.rsplit('/').next().unwrap_or(shell),
        "sh" | "bash" | "zsh" | "fish" | "dash"
    )
}

/// 用户默认 shell 的完整路径；异常或被污染的 SHELL 回退到 `/bin/bash`。
fn get_user_shell() -> String {
    std::env::var("SHELL")
        .ok()
        .filter(|shell| {
            !shell.is_empty()
                && shell.starts_with('/')
                && valid_shell_name(shell)
                && !shell.chars().any(char::is_control)
                && Path::new(shell).is_file()
        })
        .unwrap_or_else(|| "/bin/bash".to_string())
}

// ============================================================================
// 各应用配置目录（镜像 src-tauri 各 config 模块的 pub(crate) 路径函数）
// ============================================================================

fn settings_override(app: &AppType) -> Option<PathBuf> {
    cc_switch_lib::settings::get_override_dir(app)
}

fn home_dir() -> PathBuf {
    config::get_home_dir()
}

fn explicit_env_dir(name: &str) -> Option<PathBuf> {
    std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn dsh_data_dir() -> PathBuf {
    settings_override(&AppType::Dsh)
        .or_else(|| explicit_env_dir("DSH_HOME"))
        .unwrap_or_else(|| home_dir().join(".dsh"))
}

/// `dsh_config::config_path` 的 Web 镜像（首个存在的 profile 配置，默认 web）。
fn dsh_config_path() -> PathBuf {
    let data = dsh_data_dir();
    let mut fallback: Option<PathBuf> = None;
    for name in ["web", "desktop"] {
        let path = data.join("profiles").join(name).join("cordis.patch.yml");
        if path.exists() {
            return path;
        }
        if fallback.is_none() {
            fallback = Some(path);
        }
    }
    fallback.unwrap_or_else(|| data.join("profiles").join("web").join("cordis.patch.yml"))
}

fn kimi_data_dir() -> PathBuf {
    settings_override(&AppType::Kimi)
        .or_else(|| explicit_env_dir("KIMI_CODE_HOME"))
        .unwrap_or_else(|| home_dir().join(".kimi-code"))
}

fn mcode_data_dir() -> PathBuf {
    settings_override(&AppType::Mcode)
        .or_else(|| explicit_env_dir("MINIMAX_DATA_DIR").or_else(|| explicit_env_dir("MAVIS_DATA_DIR")))
        .unwrap_or_else(|| home_dir().join(".minimax"))
}

fn workbuddy_data_dir() -> PathBuf {
    settings_override(&AppType::WorkBuddy)
        .or_else(|| explicit_env_dir("WORKBUDDY_CONFIG_DIR"))
        .unwrap_or_else(|| home_dir().join(".workbuddy"))
}

fn codebuddy_data_dir() -> PathBuf {
    settings_override(&AppType::Codebuddy)
        .or_else(|| explicit_env_dir("CODEBUDDY_CONFIG_DIR"))
        .unwrap_or_else(|| home_dir().join(".codebuddy"))
}

fn pi_agent_dir() -> Result<PathBuf, String> {
    if let Some(dir) = settings_override(&AppType::Pi) {
        return Ok(dir);
    }
    if let Some(value) = std::env::var_os("PI_CODING_AGENT_DIR").filter(|v| !v.is_empty()) {
        let raw = value.to_string_lossy().into_owned();
        let path = if raw.starts_with('~') {
            home_dir().join(raw.trim_start_matches("~/"))
        } else {
            PathBuf::from(&raw)
        };
        if !path.is_absolute() {
            return Err(format!(
                "PI_CODING_AGENT_DIR must resolve to an absolute directory: {}",
                path.display()
            ));
        }
        return Ok(path);
    }
    Ok(home_dir().join(".pi").join("agent"))
}

fn omp_agent_dir() -> Result<PathBuf, String> {
    if let Some(dir) = settings_override(&AppType::Omp) {
        return Ok(dir);
    }
    // 桌面版按 omp 原生 profile 解析；Web 模式取默认 agent 目录
    Ok(home_dir().join(".omp").join("agent"))
}

fn omp_models_path() -> Result<PathBuf, String> {
    let agent = omp_agent_dir()?;
    for name in ["models.yml", "models.yaml"] {
        let path = agent.join(name);
        if path.exists() {
            return Ok(path);
        }
    }
    Ok(agent.join("models.yml"))
}

/// 每个应用的配置目录（镜像桌面版 `app_config_dir`；pub(crate) 的路径函数按源码镜像）。
fn app_config_dir_local(app: &str) -> Result<PathBuf, String> {
    Ok(match AppType::from_str(app).map_err(|_| format!("Invalid app type: {app}"))? {
        AppType::Claude => config::get_claude_config_dir(),
        AppType::ClaudeDesktop => {
            cc_switch_lib::claude_desktop_config::get_config_library_path()
                .map_err(|e| e.to_string())?
        }
        AppType::Codex => cc_switch_lib::codex_config::get_codex_config_dir(),
        AppType::Gemini => cc_switch_lib::gemini_config::get_gemini_dir(),
        AppType::GrokBuild => cc_switch_lib::grok_config::get_grok_config_dir(),
        AppType::OpenCode => cc_switch_lib::opencode_config::get_opencode_dir(),
        AppType::OpenClaw => get_openclaw_dir(),
        AppType::Hermes => cc_switch_lib::hermes_config::get_hermes_dir(),
        AppType::Pi => pi_agent_dir()?,
        AppType::Dsh => dsh_data_dir(),
        AppType::Kimi => kimi_data_dir(),
        AppType::Omp => omp_agent_dir()?,
        AppType::Mcode => mcode_data_dir(),
        AppType::Agy => cc_switch_lib::agy_config::effective_config_dir(),
        AppType::Copilot => cc_switch_lib::copilot_config::copilot_dir(),
        AppType::WorkBuddy => workbuddy_data_dir(),
        AppType::Codebuddy => codebuddy_data_dir(),
        AppType::ZCode => cc_switch_lib::zcode_config::get_zcode_dir(),
        AppType::Qoder => cc_switch_lib::qoder_config::data_dir(
            cc_switch_lib::qoder_config::current_edition(),
        ),
    })
}

// ============================================================================
// OpenClaw workspace（镜像 commands/workspace.rs）
// ============================================================================

/// Allowed workspace filenames (whitelist for security)
const ALLOWED_FILES: &[&str] = &[
    "AGENTS.md",
    "SOUL.md",
    "USER.md",
    "IDENTITY.md",
    "TOOLS.md",
    "MEMORY.md",
    "HEARTBEAT.md",
    "BOOTSTRAP.md",
    "BOOT.md",
];

fn validate_filename(filename: &str) -> Result<(), String> {
    if !ALLOWED_FILES.contains(&filename) {
        return Err(format!(
            "Invalid workspace filename: {filename}. Allowed: {}",
            ALLOWED_FILES.join(", ")
        ));
    }
    Ok(())
}

/// `^\d{4}-\d{2}-\d{2}\.md$`（Web 侧无 regex 依赖，手工校验）。
fn validate_daily_memory_filename(filename: &str) -> Result<(), String> {
    let bytes = filename.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        range.clone().count() > 0 && bytes[range].iter().all(u8::is_ascii_digit)
    };
    let ok = bytes.len() == 13
        && filename.ends_with(".md")
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && digits(0..4)
        && digits(5..7)
        && digits(8..10);
    if !ok {
        return Err(format!(
            "Invalid daily memory filename: {filename}. Expected: YYYY-MM-DD.md"
        ));
    }
    Ok(())
}

fn memory_dir() -> PathBuf {
    get_openclaw_dir().join("workspace").join("memory")
}

// ============================================================================
// 自定义图标库（镜像 services/provider/icon.rs；该模块 pub(crate) 不可导出）
// ============================================================================

const CUSTOM_ICON_PREFIX: &str = "data:image/png;base64,";
const MAX_CUSTOM_ICON_LENGTH: usize = 64 * 1024;
const MAX_LIBRARY_ICONS: usize = 100;
const MAX_LIBRARY_NAME_CHARS: usize = 64;

fn normalize_library_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("请给图标起个名字".to_string());
    }
    if name.chars().count() > MAX_LIBRARY_NAME_CHARS {
        return Err(format!("图标名称不能超过 {MAX_LIBRARY_NAME_CHARS} 个字符"));
    }
    Ok(name.to_string())
}

/// 桌面版会完整解码 PNG 校验签名 / 块校验和 / 像素上限；Web 侧无 png 解码依赖，
/// 退化为前缀 + 长度校验（前端上传前已校验图片本身）。
fn is_valid_custom_icon_basic(data: &str) -> bool {
    data.starts_with(CUSTOM_ICON_PREFIX) && data.len() <= MAX_CUSTOM_ICON_LENGTH
}

fn new_icon_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    format!(
        "web-{millis:x}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

// ============================================================================
// 项目 Profile（镜像 commands/profile.rs）
// ============================================================================

/// 项目的写入口互相串行（镜像桌面版 PROFILE_LOCK）。
static PROFILE_LOCK: LazyLock<tokio::sync::Mutex<()>> =
    LazyLock::new(|| tokio::sync::Mutex::new(()));

/// 镜像 ProfileDto 序列化：payload 解析成 JSON 值，时间戳为 None 时省略字段。
fn profile_dto(profile: cc_switch_lib::database::Profile) -> Value {
    let payload = serde_json::from_str::<ProfilePayload>(&profile.payload)
        .map(|p| serde_json::to_value(p).unwrap_or(Value::Null))
        .unwrap_or_else(|e| {
            log::warn!("解析 profile '{}' payload 失败，使用默认值: {e}", profile.id);
            serde_json::to_value(ProfilePayload::default()).unwrap_or(Value::Null)
        });
    let mut obj = Map::new();
    obj.insert("id".into(), Value::String(profile.id));
    obj.insert("name".into(), Value::String(profile.name));
    obj.insert("payload".into(), payload);
    if let Some(created) = profile.created_at {
        obj.insert("createdAt".into(), json!(created));
    }
    if let Some(updated) = profile.updated_at {
        obj.insert("updatedAt".into(), json!(updated));
    }
    Value::Object(obj)
}

fn parse_scope(scope: &str) -> Result<ProfileScope, String> {
    ProfileScope::parse(scope).map_err(|e| e.to_string())
}

// ============================================================================
// 供应商终端启动（镜像 commands/terminal_launch.rs 的 POSIX 路径；
// claude_official / codex_terminal / agy_direct / copilot_direct 均 pub(crate)
// 不可导出，按可用的 pub API 镜像各分支）
// ============================================================================

struct ProviderLaunch {
    /// 启动前打印的说明
    title: String,
    /// 说明下面打印的路径
    detail: Option<PathBuf>,
    program: String,
    args: Vec<String>,
    /// 只给这一个进程的环境变量；`None` 表示要先清掉（用户 rc 里可能 export 过同名变量）。
    env: Vec<(String, Option<String>)>,
    /// 退出时删除的临时文件
    cleanup: Vec<PathBuf>,
}

impl ProviderLaunch {
    fn skip_permissions(&mut self) {
        let flag = match self.program.as_str() {
            "codex" => "--dangerously-bypass-approvals-and-sandbox",
            "grok" => "--always-approve",
            "copilot" => "--allow-all",
            _ => "--dangerously-skip-permissions",
        };
        self.args.push(flag.to_string());
    }
}

/// 从提供商配置中提取环境变量（镜像桌面版同名函数）。
fn extract_env_vars_from_config(config_json: &Value, app_type: &AppType) -> Vec<(String, String)> {
    let mut env_vars = Vec::new();
    let Some(obj) = config_json.as_object() else {
        return env_vars;
    };

    if let Some(env) = obj.get("env").and_then(|v| v.as_object()) {
        for (key, value) in env {
            if let Some(str_val) = value.as_str() {
                env_vars.push((key.clone(), str_val.to_string()));
            }
        }
        let base_url_key = match app_type {
            AppType::Claude | AppType::ClaudeDesktop => Some("ANTHROPIC_BASE_URL"),
            AppType::Gemini => Some("GOOGLE_GEMINI_BASE_URL"),
            _ => None,
        };
        if let Some(key) = base_url_key {
            if let Some(url_str) = env.get(key).and_then(|v| v.as_str()) {
                env_vars.push((key.to_string(), url_str.to_string()));
            }
        }
    }

    if *app_type == AppType::Codex {
        if let Some(auth) = obj.get("auth").and_then(|v| v.as_str()) {
            env_vars.push(("OPENAI_API_KEY".to_string(), auth.to_string()));
        }
    }

    if *app_type == AppType::Gemini {
        if let Some(api_key) = obj.get("api_key").and_then(|v| v.as_str()) {
            env_vars.push(("GEMINI_API_KEY".to_string(), api_key.to_string()));
        }
    }

    env_vars
}

/// 把附加参数按空白拆开：单引号或双引号括起来的部分算同一个参数（镜像桌面版）。
fn split_launch_args(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    for c in input.chars() {
        if c.is_control() && !(quote.is_none() && c.is_whitespace()) {
            return Err("附加参数里不能有换行等控制字符".to_string());
        }
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => current.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                in_word = true;
            }
            None if c.is_whitespace() => {
                if in_word {
                    args.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            None => {
                current.push(c);
                in_word = true;
            }
        }
    }
    if quote.is_some() {
        return Err("附加参数里的引号没有配对".to_string());
    }
    if in_word {
        args.push(current);
    }
    if args.len() > 16 {
        return Err("附加参数最多 16 个".to_string());
    }
    Ok(args)
}

fn resolve_launch_cwd(cwd: Option<String>) -> Result<Option<PathBuf>, String> {
    let Some(raw_path) = cwd.filter(|value| !value.trim().is_empty()) else {
        return Ok(None);
    };
    if raw_path.contains('\n') || raw_path.contains('\r') {
        return Err("目录路径包含非法换行符".to_string());
    }
    let path = Path::new(&raw_path);
    if !path.exists() {
        return Err(format!("目录不存在: {raw_path}"));
    }
    let resolved = std::fs::canonicalize(path).map_err(|e| format!("解析目录失败: {e}"))?;
    if !resolved.is_dir() {
        return Err(format!("选择的路径不是文件夹: {}", resolved.display()));
    }
    Ok(Some(resolved))
}

/// Grok Build：直接跑 `grok`，只能打开当前供应商（镜像桌面版 grok_terminal_launch）。
fn grok_terminal_launch(db: &AppState, provider: &cc_switch_lib::provider::Provider) -> Result<ProviderLaunch, String> {
    use cc_switch_lib::mode::current::{self, Purpose};
    let in_use = current::provider_for(&db.db, &AppType::GrokBuild, Purpose::InUse)
        .map_err(|e| e.to_string())?;
    if in_use.as_deref() != Some(provider.id.as_str()) {
        return Err(format!(
            "Grok Build 不能只对一个终端换供应商：请先切换到「{}」，再打开终端",
            provider.name
        ));
    }
    Ok(ProviderLaunch {
        title: "Starting Grok Build with its current config".to_string(),
        detail: None,
        program: "grok".to_string(),
        args: Vec::new(),
        env: vec![(
            "GROK_HOME".to_string(),
            Some(
                cc_switch_lib::grok_config::get_grok_config_dir()
                    .to_string_lossy()
                    .into_owned(),
            ),
        )],
        cleanup: Vec::new(),
    })
}

/// GitHub Copilot CLI：官方卡传 `--model` / `--reasoning-effort`；自带模型卡必须已添加进
/// providers.json（镜像桌面版 copilot_terminal_launch，BYOK 卡 `COPILOT_PROVIDER_*` 的
/// 清理依赖进程环境枚举，Web 侧不处理）。
async fn copilot_terminal_launch(
    managers: &Arc<Managers>,
    provider: &cc_switch_lib::provider::Provider,
) -> Result<ProviderLaunch, String> {
    let settings = &provider.settings_config;
    let byok = settings.get("provider").is_some_and(Value::is_object);
    let official = provider.has_official_category() || !byok;
    let mut env: Vec<(String, Option<String>)> = Vec::new();
    let mut args: Vec<String> = Vec::new();
    let title;

    if official {
        title = "Starting GitHub Copilot CLI with your GitHub sign-in".to_string();
        if let Some(model) = settings
            .get("env")
            .and_then(|env| env.get("COPILOT_MODEL"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            if model.chars().any(char::is_control) {
                return Err(format!(
                    "「{}」的模型名里有换行等控制字符，不能用来启动",
                    provider.name
                ));
            }
            args.push(format!("--model={model}"));
        }
        if let Some(effort) = settings
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            args.push(format!("--reasoning-effort={effort}"));
        }
        // 官方卡绑定了授权中心账号时经环境变量只给这一个进程传令牌
        if let Some(account_id) = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.managed_account_id_for("github_copilot"))
            .filter(|id| !id.trim().is_empty())
        {
            let credentials = managers
                .copilot_auth
                .read()
                .await
                .github_credentials_for_account(&account_id)
                .await;
            match credentials {
                Some((token, domain)) => {
                    env.push(("COPILOT_GITHUB_TOKEN".to_string(), Some(token)));
                    env.push(("COPILOT_GH_HOST".to_string(), Some(domain)));
                }
                None => {
                    return Err(format!(
                        "「{}」绑定的 GitHub 账号不在授权中心里：请先在授权中心添加它，或编辑这张卡改选账号",
                        provider.name
                    ))
                }
            }
        }
    } else {
        title = "Starting GitHub Copilot CLI with this provider's model".to_string();
        let path = cc_switch_lib::copilot_config::providers_path();
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let exists = value
            .as_object()
            .map(|m| m.contains_key(&provider.id))
            .unwrap_or(false);
        if !exists {
            return Err(format!(
                "「{}」还没有添加到 GitHub Copilot CLI：先点「添加」再打开终端",
                provider.name
            ));
        }
        if let Some(model_id) = settings
            .get("models")
            .and_then(Value::as_array)
            .and_then(|models| models.first())
            .and_then(|model| model.get("id"))
            .and_then(Value::as_str)
        {
            args.push(format!("--model={}/{}", provider.id, model_id));
        }
    }

    Ok(ProviderLaunch {
        title,
        detail: None,
        program: "copilot".to_string(),
        args,
        env,
        cleanup: Vec::new(),
    })
}

/// Codex：直连跑 `codex`，Key 经环境变量传（codex_terminal 的 `-c` 覆盖链路依赖
/// pub(crate) 的 TOML 编辑，Web 侧退化为 CODEX_HOME + OPENAI_API_KEY）。
fn codex_terminal_launch(provider: &cc_switch_lib::provider::Provider) -> ProviderLaunch {
    let mut env = vec![(
        "CODEX_HOME".to_string(),
        Some(
            cc_switch_lib::codex_config::get_codex_config_dir()
                .to_string_lossy()
                .into_owned(),
        ),
    )];
    if let Some(auth) = provider.settings_config.get("auth").and_then(Value::as_str) {
        env.push(("OPENAI_API_KEY".to_string(), Some(auth.to_string())));
    }
    ProviderLaunch {
        title: "Starting Codex".to_string(),
        detail: None,
        program: "codex".to_string(),
        args: Vec::new(),
        env,
        cleanup: Vec::new(),
    }
}

/// Claude：把卡上的 env 写进 0600 的临时 settings 文件，`claude --settings <文件>` 启动
/// （镜像桌面版 claude_terminal_launch；drops / modelPicker 依赖 pub(crate) API，不写入）。
fn claude_terminal_launch(provider: &cc_switch_lib::provider::Provider) -> Result<ProviderLaunch, String> {
    let env_vars = extract_env_vars_from_config(&provider.settings_config, &AppType::Claude);
    let config_file = unique_temp_path("claude_web", "json");
    let mut env_obj = Map::new();
    for (key, value) in env_vars {
        env_obj.entry(key).or_insert_with(|| Value::String(value));
    }
    let config_json = serde_json::to_string_pretty(&json!({ "env": env_obj }))
        .map_err(|e| format!("序列化配置失败: {e}"))?;
    config::atomic_write_private(&config_file, config_json.as_bytes())
        .map_err(|e| format!("写入配置文件失败: {e}"))?;
    Ok(ProviderLaunch {
        title: "Using provider-specific claude config:".to_string(),
        detail: Some(config_file.clone()),
        program: "claude".to_string(),
        args: vec![
            "--settings".to_string(),
            config_file.to_string_lossy().into_owned(),
        ],
        env: Vec::new(),
        cleanup: vec![config_file],
    })
}

/// 其余应用：按卡上的 env 环境变量直接启动对应 CLI。
fn generic_terminal_launch(app_type: &AppType, provider: &cc_switch_lib::provider::Provider) -> ProviderLaunch {
    let env_vars = extract_env_vars_from_config(&provider.settings_config, app_type);
    let env = env_vars
        .into_iter()
        .map(|(key, value)| (key, Some(value)))
        .collect();
    let program = match app_type {
        AppType::Agy => "agy".to_string(),
        other => other.as_str().to_string(),
    };
    ProviderLaunch {
        title: format!("Starting {program} with this provider's config"),
        detail: None,
        program,
        args: Vec::new(),
        env,
        cleanup: Vec::new(),
    }
}

/// 写好启动脚本（和需要时的 0600 环境变量文件），返回两者路径。
fn write_unix_launcher(
    launch: &ProviderLaunch,
    cwd: Option<&Path>,
) -> Result<(PathBuf, PathBuf), String> {
    use std::os::unix::fs::PermissionsExt;

    let shell = get_user_shell();
    let script_file = unique_temp_path("cc_switch_web_launcher", "sh");
    let env_file = unique_temp_path("cc_switch_web_env", "sh");

    let has_env = launch.env.iter().any(|(_, value)| value.is_some());
    if has_env {
        let mut content = String::new();
        for (name, value) in &launch.env {
            if let Some(value) = value {
                content.push_str(&format!("{name}={}\n", shell_single_quote(value)));
            }
        }
        config::atomic_write_private(&env_file, content.as_bytes())
            .map_err(|e| format!("写入启动环境失败: {e}"))?;
    }

    let mut temp_files: Vec<String> = launch
        .cleanup
        .iter()
        .map(|file| shell_single_quote(&file.to_string_lossy()))
        .collect();
    temp_files.push(shell_single_quote(&script_file.to_string_lossy()));
    if has_env {
        temp_files.push(shell_single_quote(&env_file.to_string_lossy()));
    }
    let remove_temp_files = format!("rm -f -- {}", temp_files.join(" "));

    let mut script = String::from("#!/usr/bin/env sh\n");
    script.push_str(&format!("trap {} EXIT\n", shell_single_quote(&remove_temp_files)));
    if has_env {
        let quoted = shell_single_quote(&env_file.to_string_lossy());
        script.push_str(&format!("set -a\n. {quoted}\nset +a\nrm -f -- {quoted}\n"));
    }
    let unset_names: Vec<&str> = launch
        .env
        .iter()
        .filter(|(_, value)| value.is_none())
        .map(|(name, _)| name.as_str())
        .collect();
    if !unset_names.is_empty() {
        script.push_str(&format!("unset {}\n", unset_names.join(" ")));
    }
    script.push_str(&format!("echo {}\n", shell_single_quote(&launch.title)));
    if let Some(detail) = &launch.detail {
        script.push_str(&format!(
            "echo {}\n",
            shell_single_quote(&detail.to_string_lossy())
        ));
    }
    if let Some(dir) = cwd {
        script.push_str(&format!(
            "cd {} || exit 1\n",
            shell_single_quote(&dir.to_string_lossy())
        ));
    }
    script.push_str(&launch.program);
    for arg in &launch.args {
        script.push(' ');
        script.push_str(&shell_word(arg));
    }
    script.push('\n');
    script.push_str(&remove_temp_files);
    script.push('\n');
    script.push_str(&format!("exec {}\n", shell_single_quote(&shell)));

    std::fs::write(&script_file, &script).map_err(|e| format!("写入启动脚本失败: {e}"))?;
    std::fs::set_permissions(&script_file, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("设置脚本权限失败: {e}"))?;
    Ok((script_file, env_file))
}

/// Linux：按候选列表探测并启动终端（镜像桌面版 linux_terminal_candidates）。
/// 每项后面跟的是「其余参数整段当 argv 执行」的标志：调用方在后面接 `sh <脚本>`。
fn linux_terminal_candidates(preferred: Option<&str>) -> Vec<(String, Vec<&'static str>)> {
    let default_terminals: [(&str, Vec<&'static str>); 15] = [
        ("gnome-terminal", vec!["--"]),
        ("konsole", vec!["-e"]),
        ("xfce4-terminal", vec!["-x"]),
        ("mate-terminal", vec!["--"]),
        ("lxterminal", vec!["-e"]),
        ("alacritty", vec!["-e"]),
        ("kitty", vec!["-e"]),
        ("ghostty", vec!["-e"]),
        ("ptyxis", vec!["--"]),
        ("kgx", vec!["--"]),
        ("terminator", vec!["-x"]),
        ("wezterm", vec!["start", "--"]),
        ("foot", vec![]),
        ("x-terminal-emulator", vec!["-e"]),
        ("xdg-terminal-exec", vec!["--"]),
    ];

    if let Some(preferred) = preferred {
        let pref_args = default_terminals
            .iter()
            .find(|(name, _)| *name == preferred)
            .map(|(_, args)| args.clone())
            .unwrap_or_else(|| vec!["-e"]);
        let mut list = vec![(preferred.to_string(), pref_args)];
        for (name, args) in &default_terminals {
            if *name != preferred {
                list.push(((*name).to_string(), args.clone()));
            }
        }
        list
    } else {
        default_terminals
            .iter()
            .map(|(name, args)| ((*name).to_string(), args.clone()))
            .collect()
    }
}

fn launch_linux_terminal(script_file: &Path) -> Result<(), String> {
    let preferred = cc_switch_lib::settings::get_preferred_terminal();
    let terminals_to_try = linux_terminal_candidates(preferred.as_deref());

    let mut last_error = String::from("未找到可用的终端");
    for (terminal, args) in terminals_to_try {
        let terminal_exists = Path::new(&format!("/usr/bin/{terminal}")).exists()
            || Path::new(&format!("/bin/{terminal}")).exists()
            || Path::new(&format!("/usr/local/bin/{terminal}")).exists()
            || which_command(&terminal);

        if terminal_exists {
            let result = Command::new(&terminal)
                .args(&args)
                .arg("sh")
                .arg(script_file)
                .envs(crate::terminal_env())
                .spawn();
            match result {
                Ok(_) => return Ok(()),
                Err(e) => last_error = format!("执行 {terminal} 失败: {e}"),
            }
        }
    }
    Err(last_error)
}

fn launch_provider_terminal(launch: &ProviderLaunch, cwd: Option<&Path>) -> Result<(), String> {
    let (script_file, env_file) = write_unix_launcher(launch, cwd)?;
    let result = launch_linux_terminal(&script_file);
    if result.is_err() {
        for file in launch.cleanup.iter().chain([&script_file, &env_file]) {
            let _ = std::fs::remove_file(file);
        }
    }
    result
}

// ============================================================================
// CLI 工具版本探测（镜像 commands/misc.rs 的 TOOLS 表与返回结构）
// ============================================================================

/// 「应用」页管理的一个 CLI 工具（id, display_name），顺序与桌面版 TOOLS 一致。
const TOOLS: [(&str, &str); 17] = [
    ("claude", "Claude Code"),
    ("codex", "Codex"),
    ("gemini", "Gemini CLI"),
    ("grok", "Grok Build"),
    ("opencode", "OpenCode"),
    ("openclaw", "OpenClaw"),
    ("hermes", "Hermes"),
    ("pi", "Pi"),
    ("mcode", "MiniMax Code"),
    ("kimi", "Kimi Code"),
    ("dsh", "DeepSeek Harness"),
    ("agy", "Antigravity CLI"),
    ("omp", "Oh My Pi"),
    ("copilot", "GitHub Copilot CLI"),
    ("codebuddy", "CodeBuddy"),
    ("qoder", "Qoder CLI"),
    ("qodercn", "Qoder CLI CN"),
];

/// 工具 ID 对应的可执行文件名（镜像桌面版 tool_executable）。
fn tool_executable(tool: &str) -> &str {
    match tool {
        "qoder" => "qodercli",
        "qodercn" => "qoderclicn",
        _ => tool,
    }
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

fn tool_version_json(
    id: &str,
    version: Option<String>,
    error: Option<String>,
    installed_but_broken: bool,
) -> Value {
    json!({
        "name": id,
        "version": version,
        "latest_version": Value::Null,
        "error": error,
        "installed_but_broken": installed_but_broken,
        "env_type": "linux",
        "wsl_distro": Value::Null,
        "update_blocked_by_node": Value::Null,
    })
}

fn probe_single_tool(id: &str) -> Value {
    let exe = tool_executable(id);
    match Command::new(exe).arg("--version").envs(crate::terminal_env()).output() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tool_version_json(id, None, None, false)
        }
        Err(e) => tool_version_json(id, None, Some(format!("运行 {exe} 失败: {e}")), false),
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first_line = stdout
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(String::from);
            if output.status.success() {
                if first_line.is_some() {
                    tool_version_json(id, first_line, None, false)
                } else {
                    // 装了但 `--version` 没输出：按已安装·无法运行处理
                    tool_version_json(id, None, Some(last_lines(stderr.trim(), 3)), true)
                }
            } else {
                let raw = if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                };
                tool_version_json(id, first_line, Some(last_lines(raw, 8)), true)
            }
        }
    }
}

fn normalize_requested_tools(tools: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    tools
        .iter()
        .filter(|tool| TOOLS.iter().any(|(id, _)| id == tool))
        .filter(|tool| seen.insert((*tool).clone()))
        .cloned()
        .collect()
}

// ============================================================================
// 命令路由实现
// ============================================================================

pub async fn open_provider_terminal(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::required_str(args, "app")?.to_string();
    let app_type = AppType::from_str(&app).map_err(|_| format!("Invalid app type: {app}"))?;
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let cwd = helpers::optional_str_owned(args, "cwd");
    let skip_permissions = helpers::optional_bool(args, "skipPermissions").unwrap_or(false);
    let extra_args_text = helpers::optional_str_owned(args, "extraArgs").unwrap_or_default();
    // agyUseCurrentLogin 需要换 agy 全局登录（agy_direct::switch_to_bound_account 为
    // pub(crate)），Web 侧不处理，保持当前登录。
    let _agy_use_current_login = helpers::optional_bool(args, "agyUseCurrentLogin");

    let launch_cwd = resolve_launch_cwd(cwd)?;
    let extra_args = split_launch_args(&extra_args_text)?;

    let state_for_list = state.clone();
    let app_for_list = app_type.clone();
    let providers = tokio::task::spawn_blocking(move || {
        ProviderService::list(&state_for_list, app_for_list)
    })
    .await
    .map_err(|e| format!("获取提供商列表任务失败: {e}"))?
    .map_err(|e| format!("获取提供商列表失败: {e}"))?;

    let provider = providers
        .get(&provider_id)
        .ok_or_else(|| format!("提供商 {provider_id} 不存在"))?
        .clone();

    let mut launch = match app_type {
        AppType::GrokBuild => grok_terminal_launch(state, &provider)?,
        AppType::Copilot => copilot_terminal_launch(managers, &provider).await?,
        AppType::Codex => codex_terminal_launch(&provider),
        AppType::Claude | AppType::ClaudeDesktop => claude_terminal_launch(&provider)?,
        _ => generic_terminal_launch(&app_type, &provider),
    };

    // 设置里的全局代理只注入给桌面版的终端启动（global_proxy_env 为 pub(crate)），Web 侧跳过。

    if skip_permissions {
        launch.skip_permissions();
    }
    launch.args.extend(extra_args);

    launch_provider_terminal(&launch, launch_cwd.as_deref())
        .map_err(|e| format!("启动终端失败: {e}"))?;

    Ok(json!(true))
}

pub async fn list_daily_memory_files(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    tokio::task::spawn_blocking(move || {
        let dir = memory_dir();
        if !dir.exists() {
            return Ok(json!([]));
        }
        let mut files: Vec<Value> = Vec::new();
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("Failed to read memory directory: {e}"))?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".md") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let date = name.trim_end_matches(".md").to_string();
            let modified_at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let preview = std::fs::read_to_string(entry.path())
                .unwrap_or_default()
                .chars()
                .take(200)
                .collect::<String>();
            files.push(json!({
                "filename": name,
                "date": date,
                "sizeBytes": meta.len(),
                "modifiedAt": modified_at,
                "preview": preview,
            }));
        }
        files.sort_by(|a, b| {
            b.get("filename")
                .and_then(Value::as_str)
                .cmp(&a.get("filename").and_then(Value::as_str))
        });
        Ok(Value::Array(files))
    })
    .await
    .map_err(|e| format!("list daily memory files task failed: {e}"))?
}

pub async fn read_daily_memory_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filename = helpers::required_str(args, "filename")?.to_string();
    validate_daily_memory_filename(&filename)?;
    let path = memory_dir().join(&filename);
    tokio::task::spawn_blocking(move || {
        if !path.exists() {
            return Ok(Value::Null);
        }
        std::fs::read_to_string(&path)
            .map(Value::String)
            .map_err(|e| format!("Failed to read daily memory file {filename}: {e}"))
    })
    .await
    .map_err(|e| format!("read daily memory file task failed: {e}"))?
}

pub async fn write_daily_memory_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filename = helpers::required_str(args, "filename")?.to_string();
    let content = helpers::required_value(args, "content")?
        .as_str()
        .ok_or_else(|| "Missing required argument: content".to_string())?
        .to_string();
    validate_daily_memory_filename(&filename)?;
    let dir = memory_dir();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create memory directory: {e}"))?;
        config::write_text_file(&dir.join(&filename), &content)
            .map_err(|e| format!("Failed to write daily memory file {filename}: {e}"))
    })
    .await
    .map_err(|e| format!("write daily memory file task failed: {e}"))??;
    Ok(Value::Null)
}

pub async fn search_daily_memory_files(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let query = helpers::required_str(args, "query")?.to_string();
    tokio::task::spawn_blocking(move || {
        let dir = memory_dir();
        if !dir.exists() || query.is_empty() {
            return Ok(json!([]));
        }
        let query_lower = query.to_lowercase();
        let mut results: Vec<Value> = Vec::new();
        let entries =
            std::fs::read_dir(&dir).map_err(|e| format!("Failed to read memory directory: {e}"))?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".md") {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let date = name.trim_end_matches(".md").to_string();
            let content = std::fs::read_to_string(entry.path()).unwrap_or_default();
            let content_lower = content.to_lowercase();
            let content_matches: Vec<usize> = content_lower
                .match_indices(&query_lower)
                .map(|(i, _)| i)
                .collect();
            let date_matches = date.to_lowercase().contains(&query_lower);
            if content_matches.is_empty() && !date_matches {
                continue;
            }

            // UTF-8 安全的片段截取（镜像桌面版 floor/ceil_char_boundary）
            let floor_boundary = |s: &str, mut i: usize| {
                if i >= s.len() {
                    return s.len();
                }
                while !s.is_char_boundary(i) {
                    i -= 1;
                }
                i
            };
            let ceil_boundary = |s: &str, mut i: usize| {
                if i >= s.len() {
                    return s.len();
                }
                while !s.is_char_boundary(i) {
                    i += 1;
                }
                i
            };
            let snippet = if let Some(&first_pos) = content_matches.first() {
                let start = if first_pos > 50 {
                    floor_boundary(&content, first_pos - 50)
                } else {
                    0
                };
                let end = ceil_boundary(&content, (first_pos + 70).min(content.len()));
                let mut s = String::new();
                if start > 0 {
                    s.push_str("...");
                }
                s.push_str(&content[start..end]);
                if end < content.len() {
                    s.push_str("...");
                }
                s
            } else {
                let end = ceil_boundary(&content, 120.min(content.len()));
                let mut s = content[..end].to_string();
                if end < content.len() {
                    s.push_str("...");
                }
                s
            };

            let modified_at = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            results.push(json!({
                "filename": name,
                "date": date,
                "sizeBytes": meta.len(),
                "modifiedAt": modified_at,
                "snippet": snippet,
                "matchCount": content_matches.len(),
            }));
        }
        results.sort_by(|a, b| {
            b.get("filename")
                .and_then(Value::as_str)
                .cmp(&a.get("filename").and_then(Value::as_str))
        });
        Ok(Value::Array(results))
    })
    .await
    .map_err(|e| format!("search daily memory files task failed: {e}"))?
}

pub async fn delete_daily_memory_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filename = helpers::required_str(args, "filename")?.to_string();
    validate_daily_memory_filename(&filename)?;
    let path = memory_dir().join(&filename);
    tokio::task::spawn_blocking(move || {
        if path.exists() {
            std::fs::remove_file(&path)
                .map_err(|e| format!("Failed to delete daily memory file {filename}: {e}"))?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("delete daily memory file task failed: {e}"))??;
    Ok(Value::Null)
}

pub async fn read_workspace_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filename = helpers::required_str(args, "filename")?.to_string();
    validate_filename(&filename)?;
    let path = get_openclaw_dir().join("workspace").join(&filename);
    tokio::task::spawn_blocking(move || {
        if !path.exists() {
            return Ok(Value::Null);
        }
        std::fs::read_to_string(&path)
            .map(Value::String)
            .map_err(|e| format!("Failed to read workspace file {filename}: {e}"))
    })
    .await
    .map_err(|e| format!("read workspace file task failed: {e}"))?
}

pub async fn write_workspace_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filename = helpers::required_str(args, "filename")?.to_string();
    let content = helpers::required_value(args, "content")?
        .as_str()
        .ok_or_else(|| "Missing required argument: content".to_string())?
        .to_string();
    validate_filename(&filename)?;
    let dir = get_openclaw_dir().join("workspace");
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create workspace directory: {e}"))?;
        config::write_text_file(&dir.join(&filename), &content)
            .map_err(|e| format!("Failed to write workspace file {filename}: {e}"))
    })
    .await
    .map_err(|e| format!("write workspace file task failed: {e}"))??;
    Ok(Value::Null)
}

/// Deep Link 模块在 cc_switch_lib 里是 desktop-gated，Web 模式不可用。
pub async fn peek_pending_deeplink(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Deep Link 在 Web 模式不可用".to_string())
}

pub async fn ack_pending_deeplink(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Deep Link 在 Web 模式不可用".to_string())
}

/// cc_switch_lib::deeplink（parse_and_merge_config）desktop-gated，无法导入解析。
pub async fn merge_deeplink_config(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Deep Link 配置合并在 Web 模式不可用".to_string())
}

pub async fn fetch_deeplink_icon(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Deep Link 图标获取在 Web 模式不可用".to_string())
}

pub async fn import_from_deeplink_unified(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Deep Link 导入在 Web 模式不可用".to_string())
}

pub async fn get_custom_icons(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let icons = tokio::task::spawn_blocking(move || db.get_custom_icons())
        .await
        .map_err(|e| format!("读取图标库任务失败: {e}"))?
        .map_err(|e| e.to_string())?;
    helpers::to_value(icons)
}

pub async fn add_custom_icon(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let name = helpers::required_str(args, "name")?.to_string();
    let data = helpers::required_str(args, "data")?.to_string();
    let name = normalize_library_name(&name)?;
    if !is_valid_custom_icon_basic(&data) {
        return Err("自定义图标无效，请重新上传".to_string());
    }

    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let mut icons = db.get_custom_icons().map_err(|e| e.to_string())?;
        if let Some(existing) = icons.iter().find(|icon| icon.data == data) {
            let existing = existing.clone();
            return Ok(json!({
                "icon": helpers::to_value(&existing)?,
                "existed": true,
            }));
        }
        if icons.len() >= MAX_LIBRARY_ICONS {
            return Err(format!("「我的图标」最多存 {MAX_LIBRARY_ICONS} 个，请先删掉一些"));
        }
        let icon = CustomIconEntry {
            id: new_icon_id(),
            name,
            data: data.clone(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_default(),
            extra: Map::new(),
        };
        icons.insert(0, icon.clone());
        db.save_custom_icons(&icons).map_err(|e| e.to_string())?;
        Ok(json!({
            "icon": helpers::to_value(&icon)?,
            "existed": false,
        }))
    })
    .await
    .map_err(|e| format!("添加图标任务失败: {e}"))?
}

pub async fn rename_custom_icon(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let name = helpers::required_str(args, "name")?.to_string();
    let name = normalize_library_name(&name)?;

    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let mut icons = db.get_custom_icons().map_err(|e| e.to_string())?;
        let icon = icons
            .iter_mut()
            .find(|icon| icon.id == id)
            .ok_or_else(|| "这个图标已经不在「我的图标」里了".to_string())?;
        icon.name = name;
        let renamed = icon.clone();
        db.save_custom_icons(&icons).map_err(|e| e.to_string())?;
        helpers::to_value(renamed)
    })
    .await
    .map_err(|e| format!("重命名图标任务失败: {e}"))?
}

pub async fn delete_custom_icon(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let mut icons = db.get_custom_icons().map_err(|e| e.to_string())?;
        let before = icons.len();
        icons.retain(|icon| icon.id != id);
        if icons.len() != before {
            db.save_custom_icons(&icons).map_err(|e| e.to_string())?;
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| format!("删除图标任务失败: {e}"))??;
    Ok(Value::Null)
}

pub async fn list_profiles(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let state = state.clone();
    tokio::task::spawn_blocking(move || list_profiles_blocking(&state))
        .await
        .map_err(|e| format!("读取项目列表任务失败: {e}"))?
}

/// AppState 是 Clone 的；从 db 字段重建轻量视图不可行，直接传整个 state。
fn list_profiles_blocking(state: &AppState) -> RouteResult {
    let profiles = ProfileService::list(state).map_err(|e| e.to_string())?;
    let current_ids = json!({
        "claude": db_current_profile(state, ProfileScope::Claude)?,
        "claudeDesktop": db_current_profile(state, ProfileScope::ClaudeDesktop)?,
        "codex": db_current_profile(state, ProfileScope::Codex)?,
    });
    Ok(json!({
        "profiles": profiles.into_iter().map(profile_dto).collect::<Vec<_>>(),
        "currentIds": current_ids,
    }))
}

fn db_current_profile(state: &AppState, scope: ProfileScope) -> Result<Value, String> {
    let id = state
        .db
        .get_current_profile_id(scope.as_str())
        .map_err(|e| e.to_string())?;
    Ok(id.map(Value::String).unwrap_or(Value::Null))
}

pub async fn create_profile(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let name = helpers::required_str(args, "name")?.to_string();
    let scope = parse_scope(helpers::required_str(args, "scope")?)?;
    let _serial = PROFILE_LOCK.lock().await;
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        ProfileService::create(&state, &name, scope)
            .map(profile_dto)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("创建项目任务失败: {e}"))?
}

pub async fn update_profile(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let name = helpers::optional_str_owned(args, "name");
    let resnapshot = helpers::optional_bool(args, "resnapshot").unwrap_or(false);
    let scope = match helpers::optional_str_owned(args, "scope") {
        Some(s) => Some(parse_scope(&s)?),
        None => None,
    };
    let _serial = PROFILE_LOCK.lock().await;
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        ProfileService::update(&state, &id, name, resnapshot, scope)
            .map(profile_dto)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("更新项目任务失败: {e}"))?
}

pub async fn delete_profile(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let _serial = PROFILE_LOCK.lock().await;
    let state = state.clone();
    tokio::task::spawn_blocking(move || ProfileService::delete(&state, &id).map_err(|e| e.to_string()))
        .await
        .map_err(|e| format!("删除项目任务失败: {e}"))??;
    Ok(Value::Null)
}

pub async fn clear_current_profile(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let scope = parse_scope(helpers::required_str(args, "scope")?)?;
    let _serial = PROFILE_LOCK.lock().await;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db.set_current_profile_id(scope.as_str(), None)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("清除当前项目任务失败: {e}"))??;
    Ok(Value::Null)
}

pub async fn get_config_status(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::required_str(args, "app")?.to_string();
    let app_type = AppType::from_str(&app).map_err(|_| format!("Invalid app type: {app}"))?;
    let status = match app_type {
        AppType::Claude => config::get_claude_config_status(),
        AppType::ClaudeDesktop => {
            let proxy_running = state.proxy_service.is_running().await;
            let status = cc_switch_lib::claude_desktop_config::get_status(
                &state.db,
                proxy_running,
            )
            .map_err(|e| e.to_string())?;
            config::ConfigStatus {
                exists: status.configured,
                path: status.config_library_path.unwrap_or_default(),
            }
        }
        AppType::Codex => {
            let auth_path = cc_switch_lib::codex_config::get_codex_auth_path();
            let config_text = cc_switch_lib::codex_config::read_codex_config_text()
                .unwrap_or_default();
            config::ConfigStatus {
                exists: auth_path.exists() || !config_text.trim().is_empty(),
                path: cc_switch_lib::codex_config::get_codex_config_dir()
                    .to_string_lossy()
                    .into_owned(),
            }
        }
        AppType::Gemini => {
            let env_path = cc_switch_lib::gemini_config::get_gemini_env_path();
            config::ConfigStatus {
                exists: env_path.exists(),
                path: cc_switch_lib::gemini_config::get_gemini_dir()
                    .to_string_lossy()
                    .into_owned(),
            }
        }
        AppType::GrokBuild => {
            let config_path = cc_switch_lib::grok_config::get_grok_config_path();
            config::ConfigStatus {
                exists: config_path.exists(),
                path: cc_switch_lib::grok_config::get_grok_config_dir()
                    .to_string_lossy()
                    .into_owned(),
            }
        }
        AppType::OpenCode => {
            let config_path = cc_switch_lib::opencode_config::get_opencode_config_path()
                .map_err(|e| e.to_string())?;
            config::ConfigStatus {
                exists: config_path.try_exists().map_err(|e| e.to_string())?,
                path: cc_switch_lib::opencode_config::get_opencode_dir()
                    .to_string_lossy()
                    .into_owned(),
            }
        }
        AppType::OpenClaw => {
            let config_path = cc_switch_lib::openclaw_config::get_openclaw_config_path();
            config::ConfigStatus {
                exists: config_path.exists(),
                path: get_openclaw_dir().to_string_lossy().into_owned(),
            }
        }
        AppType::Hermes => {
            let config_path = cc_switch_lib::hermes_config::get_hermes_config_path();
            config::ConfigStatus {
                exists: config_path.exists(),
                path: cc_switch_lib::hermes_config::get_hermes_dir()
                    .to_string_lossy()
                    .into_owned(),
            }
        }
        AppType::Dsh => {
            let file = dsh_config_path();
            config::ConfigStatus {
                exists: file.exists(),
                path: file.to_string_lossy().into_owned(),
            }
        }
        AppType::Kimi => {
            let file = kimi_data_dir().join("config.toml");
            config::ConfigStatus {
                exists: file.exists(),
                path: file.to_string_lossy().into_owned(),
            }
        }
        AppType::Mcode => {
            config::ConfigStatus {
                exists: mcode_data_dir().join("config.yaml").exists(),
                path: mcode_data_dir().to_string_lossy().into_owned(),
            }
        }
        AppType::Pi => {
            let config_path = pi_agent_dir()?.join("models.json");
            config::ConfigStatus {
                exists: config_path.exists(),
                path: pi_agent_dir()?.to_string_lossy().into_owned(),
            }
        }
        AppType::Agy => cc_switch_lib::agy_config::config_status(),
        AppType::Omp => {
            let config_path = omp_models_path()?;
            config::ConfigStatus {
                exists: config_path.exists(),
                path: omp_agent_dir()?.to_string_lossy().into_owned(),
            }
        }
        AppType::Copilot => {
            let dir = cc_switch_lib::copilot_config::copilot_dir();
            config::ConfigStatus {
                exists: dir.exists(),
                path: dir.to_string_lossy().into_owned(),
            }
        }
        AppType::WorkBuddy => config::ConfigStatus {
            exists: workbuddy_data_dir().join("models.json").exists(),
            path: workbuddy_data_dir().to_string_lossy().into_owned(),
        },
        AppType::Codebuddy => {
            let dir = codebuddy_data_dir();
            config::ConfigStatus {
                exists: dir.join("models.json").exists() || dir.join("settings.json").exists(),
                path: dir.to_string_lossy().into_owned(),
            }
        }
        AppType::Qoder => {
            let directory = cc_switch_lib::qoder_config::data_dir(
                cc_switch_lib::qoder_config::current_edition(),
            );
            config::ConfigStatus {
                exists: directory.join("settings.json").exists(),
                path: directory.to_string_lossy().into_owned(),
            }
        }
        AppType::ZCode => {
            let provider_config = cc_switch_lib::zcode_config::get_zcode_provider_config_path();
            config::ConfigStatus {
                exists: provider_config.exists(),
                path: cc_switch_lib::zcode_config::get_zcode_dir()
                    .to_string_lossy()
                    .into_owned(),
            }
        }
    };
    helpers::to_value(status)
}

/// 桌面版查本机安装的桌面应用（WorkBuddy / ZCode）；Web 模式退化为查 PATH 里的同名 CLI。
pub async fn is_desktop_app_installed(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::required_str(args, "app")?.to_string();
    let app_type = AppType::from_str(&app).map_err(|_| format!("Invalid app type: {app}"))?;
    let binary = match app_type {
        AppType::WorkBuddy => "workbuddy",
        AppType::ZCode => "zcode",
        other => return Err(format!("{} 不支持桌面应用检测", other.as_str())),
    };
    Ok(json!(which_command(binary)))
}

pub async fn get_agy_desktop_status(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let status = tokio::task::spawn_blocking(cc_switch_lib::agy_config::desktop_status)
        .await
        .map_err(|e| format!("检测 Antigravity 桌面应用失败: {e}"))?;
    helpers::to_value(status)
}

pub async fn get_agy_admin_gateway_path(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let path = tokio::task::spawn_blocking(cc_switch_lib::agy_config::admin_gateway_path)
        .await
        .map_err(|e| format!("检测 Antigravity 系统级配置失败: {e}"))?;
    Ok(match path {
        Some(path) => Value::String(path.to_string_lossy().into_owned()),
        None => Value::Null,
    })
}

pub async fn get_config_dir(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::required_str(args, "app")?.to_string();
    let edition = args
        .and_then(|a| a.get("qoderEdition"))
        .and_then(Value::as_str)
        .and_then(cc_switch_lib::qoder_config::QoderEdition::parse);
    if app == "qoder" {
        if let Some(edition) = edition {
            return Ok(Value::String(
                cc_switch_lib::qoder_config::data_dir(edition)
                    .to_string_lossy()
                    .into_owned(),
            ));
        }
    }
    Ok(Value::String(
        app_config_dir_local(&app)?.to_string_lossy().into_owned(),
    ))
}

pub async fn reveal_app_log_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let log_dir = cc_switch_lib::panic_hook::get_log_dir();
    let log_file = log_dir.join("cc-switch.log");

    let target = if log_file.exists() {
        log_file
    } else {
        std::fs::create_dir_all(&log_dir).map_err(|e| format!("创建目录失败: {e}"))?;
        log_dir
    };

    open_path(&target).map_err(|e| format!("打开文件夹失败: {e}"))?;
    Ok(json!(true))
}

pub async fn copy_text_to_clipboard(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let text = helpers::required_str(args, "text")?.to_string();
    tokio::task::spawn_blocking(move || copy_text_to_clipboard_blocking(&text))
        .await
        .map_err(|e| format!("剪贴板任务执行失败: {e}"))?;
    helpers::ok()
}

/// 依次尝试 `xclip -selection clipboard` 与 `wl-copy`；两者都不存在时返回 false。
fn copy_text_to_clipboard_blocking(text: &str) -> Result<bool, String> {
    let env = crate::terminal_env();
    let attempt = |program: &str, args: &[&str]| -> Option<Result<bool, String>> {
        if !which_command(program) {
            return None;
        }
        let child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .envs(env.clone())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => return Some(Err(format!("写入系统剪贴板失败: {e}"))),
        };
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(text.as_bytes()) {
                return Some(Err(format!("写入系统剪贴板失败: {e}")));
            }
        }
        match child.wait() {
            Ok(status) => Some(Ok(status.success())),
            Err(e) => Some(Err(format!("写入系统剪贴板失败: {e}"))),
        }
    };

    if let Some(result) = attempt("xclip", &["-selection", "clipboard"]) {
        return result;
    }
    if let Some(result) = attempt("wl-copy", &[]) {
        return result;
    }
    Ok(false)
}

pub async fn is_portable_mode(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(json!(false))
}

pub async fn get_init_error(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(init_status::get_init_error())
}

pub async fn get_migration_result(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(json!(init_status::take_migration_success()))
}

pub async fn get_skills_migration_result(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(init_status::take_skills_migration_result())
}

pub async fn get_tool_versions(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let requested: Vec<String> = match args.and_then(|a| a.get("tools")) {
        Some(Value::Array(tools)) => {
            let names: Vec<String> = tools
                .iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect();
            normalize_requested_tools(&names)
        }
        _ => TOOLS.iter().map(|(id, _)| id.to_string()).collect(),
    };

    tokio::task::spawn_blocking(move || {
        let results: Vec<Value> = requested
            .iter()
            .map(|id| probe_single_tool(id))
            .collect();
        Ok(Value::Array(results))
    })
    .await
    .map_err(|e| format!("tool version probe task failed: {e}"))?
}

/// 工具生命周期（卸载计划 / 安装分布 / 批量执行）依赖桌面版 `commands::misc` 内部模块，
/// Web 模式不提供。
pub async fn prepare_tool_uninstall(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Web 模式不支持卸载计划（prepare_tool_uninstall）".to_string())
}

pub async fn probe_tool_installations(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Web 模式不支持安装分布探测（probe_tool_installations）".to_string())
}

pub async fn list_tool_installations(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Web 模式不支持安装概览（list_tool_installations）".to_string())
}

pub async fn set_window_theme(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // 窗口主题是桌面标题栏能力，Web 模式无窗口可设置
    Ok(Value::Null)
}

pub async fn open_workspace_directory(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let subdir = helpers::optional_str_owned(args, "subdir").unwrap_or_default();
    let dir = match subdir.as_str() {
        "memory" => get_openclaw_dir().join("workspace").join("memory"),
        _ => get_openclaw_dir().join("workspace"),
    };
    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("Failed to create directory: {e}"))?;
    }
    open_path(&dir).map_err(|e| format!("Failed to open directory: {e}"))?;
    Ok(json!(true))
}

pub async fn apply_profile(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let scope = parse_scope(helpers::required_str(args, "scope")?)?;
    let _serial = PROFILE_LOCK.lock().await;
    let state = state.clone();
    let warnings = tokio::task::spawn_blocking(move || {
        ProfileService::apply(&state, &id, scope).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("应用项目任务失败: {e}"))??;
    // 桌面版收尾会发 provider-switched / profile-applied 事件并刷新托盘；Web 模式跳过。
    Ok(json!(warnings))
}

/// Web 模式没有系统目录选择器；前端的浏览器文件选择 mock 在请求到达后端前已拦截。
pub async fn pick_directory(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(Value::Null)
}

pub async fn open_app_config_folder(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let config_dir = config::get_app_config_dir();
    if !config_dir.exists() {
        std::fs::create_dir_all(&config_dir).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    open_path(&config_dir).map_err(|e| format!("打开文件夹失败: {e}"))?;
    Ok(json!(true))
}

pub async fn open_external(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let url = helpers::required_str(args, "url")?;
    open_url(url).map_err(|e| format!("打开链接失败: {e}"))?;
    Ok(json!(true))
}

pub async fn check_for_updates(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    open_url("https://github.com/farion1231/cc-switch/releases/latest")
        .map_err(|e| format!("打开更新页面失败: {e}"))?;
    Ok(json!(true))
}

/// 便携版新版本压缩包的下载地址（镜像桌面版 portable_zip_url；Web 模式固定 x64 命名）。
fn portable_zip_url(version: &str, arm64: bool) -> Option<String> {
    let version = version.trim().trim_start_matches('v');
    let looks_like_version = version.starts_with(|c: char| c.is_ascii_digit())
        && version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'));
    if !looks_like_version {
        return None;
    }
    let suffix = if arm64 { "-arm64" } else { "" };
    Some(format!(
        "https://github.com/farion1231/cc-switch/releases/download/v{version}/CC-Switch-v{version}-Windows{suffix}-Portable.zip"
    ))
}

pub async fn open_portable_update_download(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let version = helpers::required_str(args, "version")?.to_string();
    let url = portable_zip_url(&version, false)
        .unwrap_or_else(|| "https://github.com/farion1231/cc-switch/releases/latest".to_string());
    open_url(&url).map_err(|e| format!("打开更新页面失败: {e}"))?;
    Ok(json!(true))
}

pub async fn run_tool_lifecycle_action(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("Web 模式不支持工具生命周期操作（run_tool_lifecycle_action）".to_string())
}
