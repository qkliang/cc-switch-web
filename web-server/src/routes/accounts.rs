//! accounts 领域路由（由 src-tauri/src/commands/{auth,agy_account,claude_account,
//! codebuddy_account,workbuddy_account,qoder_auth,qoder,kimi_oauth,dsh,copilot,
//! xai_oauth,codex_oauth,copilot_vscode}.rs 对应命令移植）。
//!
//! 账号管理器（agy / workbuddy / codebuddy / claude / copilot / kimi）走 `cc_switch_lib`
//! 的 services 层；Codex / xAI 的 OAuth 管理器挂在 `AppState` 上。桌面专属能力
//! （托盘刷新、Tauri 终端启动器的首选终端记忆、Qoder 的桌面端账号存储）在此模式下
//! 不可用，返回明确错误。

use super::helpers;
use crate::Managers;
use cc_switch_lib::app_config::AppType;
use cc_switch_lib::config;
use cc_switch_lib::copilot_vscode;
use cc_switch_lib::error::AppError;
use cc_switch_lib::proxy::providers::codex_oauth_auth::CodexOAuthError;
use cc_switch_lib::proxy::providers::copilot_auth::CopilotAuthError;
use cc_switch_lib::proxy::providers::copilot_auth::{GitHubAccount, GitHubDeviceCodeResponse};
use cc_switch_lib::proxy::providers::xai_oauth_auth::XaiOAuthError;
use cc_switch_lib::services::subscription::{self, SubscriptionQuota};
use cc_switch_lib::services::workbuddy_account::{WorkBuddyAccount, WorkBuddyAccountManager};
use cc_switch_lib::services::ProviderService;
use cc_switch_lib::store::AppState;
use cc_switch_lib::{agy_config, proxy};
use serde_json::{json, Value};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

type RouteResult = Result<Value, String>;

const WEB_UNSUPPORTED: &str = "Web 模式暂不支持该操作";
const WEB_LOGIN_UNSUPPORTED: &str = "Web 模式暂不支持该登录流程";
#[cfg_attr(target_os = "linux", allow(dead_code))]
const DESKTOP_LOGIN_REQUIRED: &str = "该登录方式需要桌面环境，请在 Web 模式外使用 CLI 登录";

// ── auth provider 常量（同 commands/auth.rs）──
const AUTH_PROVIDER_GITHUB_COPILOT: &str = "github_copilot";
const AUTH_PROVIDER_CODEX_OAUTH: &str = "codex_oauth";
const AUTH_PROVIDER_XAI_OAUTH: &str = "xai_oauth";
const AUTH_PROVIDER_AGY_OAUTH: &str = "agy_oauth";
const AUTH_PROVIDER_WORKBUDDY_ACCOUNT: &str = "workbuddy_account";
const AUTH_PROVIDER_CODEBUDDY_OAUTH: &str = "codebuddy_oauth";
const AUTH_PROVIDER_CLAUDE_OFFICIAL: &str = "claude_official";

const AGY_QUOTA_REUSE: Duration = Duration::from_secs(20);

// ════════════════════════ 序列化辅助 ════════════════════════
// commands/auth.rs 里的 ManagedAuthAccount / ManagedAuthStatus /
// ManagedAuthDeviceCodeResponse 没有 rename_all：字段按 snake_case 序列化，
// Option 字段只有标注了 skip_serializing_if 的才在 None 时省略。

#[allow(clippy::too_many_arguments)]
fn account_value(
    provider: &str,
    id: &str,
    login: &str,
    avatar_url: Option<&String>,
    authenticated_at: i64,
    is_default: bool,
    github_domain: &str,
    reauth_required: bool,
    requires_reauth: bool,
    account_kind: Option<String>,
    login_expires_at: Option<i64>,
    plan: Option<String>,
    rate_limit_tier: Option<String>,
) -> Value {
    let mut value = json!({
        "id": id,
        "provider": provider,
        "login": login,
        "avatar_url": avatar_url,
        "authenticated_at": authenticated_at,
        "is_default": is_default,
        "github_domain": github_domain,
        "reauth_required": reauth_required,
        "requires_reauth": requires_reauth,
    });
    if let Some(kind) = account_kind {
        value["account_kind"] = json!(kind);
    }
    if let Some(expires_at) = login_expires_at {
        value["login_expires_at"] = json!(expires_at);
    }
    if let Some(plan) = plan {
        value["plan"] = json!(plan);
    }
    if let Some(tier) = rate_limit_tier {
        value["rate_limit_tier"] = json!(tier);
    }
    value
}

fn github_account_value(
    provider: &str,
    account: &GitHubAccount,
    default_account_id: Option<&str>,
) -> Value {
    account_value(
        provider,
        &account.id,
        &account.login,
        account.avatar_url.as_ref(),
        account.authenticated_at,
        default_account_id == Some(account.id.as_str()),
        &account.github_domain,
        account.reauth_required,
        false,
        None,
        None,
        None,
        None,
    )
}

fn agy_account_value(
    account: &cc_switch_lib::services::agy_account::AgyAccount,
    current_account_id: Option<&str>,
) -> Value {
    account_value(
        AUTH_PROVIDER_AGY_OAUTH,
        &account.id,
        &account.label(),
        None,
        account.authenticated_at,
        current_account_id == Some(account.id.as_str()),
        "google.com",
        false,
        account.requires_reauth,
        None,
        None,
        None,
        None,
    )
}

fn workbuddy_account_value(account: &WorkBuddyAccount, current_account_id: Option<&str>) -> Value {
    account_value(
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT,
        &account.id,
        &account.label(),
        None,
        account.added_at,
        current_account_id == Some(account.id.as_str()),
        "workbuddy",
        false,
        account.expired,
        account.plan.clone().or(account.kind.clone()),
        None,
        None,
        None,
    )
}

fn codebuddy_account_value(
    account: &cc_switch_lib::services::codebuddy_account::CodebuddyAccount,
    current_account_id: Option<&str>,
) -> Value {
    account_value(
        AUTH_PROVIDER_CODEBUDDY_OAUTH,
        &account.id,
        &account.label(),
        None,
        account.authenticated_at,
        current_account_id == Some(account.id.as_str()),
        &account.domain.clone().unwrap_or_default(),
        false,
        account.expired,
        None,
        None,
        None,
        None,
    )
}

fn claude_account_value(account: &cc_switch_lib::services::claude_account::ClaudeAccount) -> Value {
    account_value(
        AUTH_PROVIDER_CLAUDE_OFFICIAL,
        &account.id,
        &account.label(),
        None,
        account.authenticated_at,
        false,
        "claude.ai",
        false,
        account.requires_reauth,
        None,
        account.login_expires_at,
        account.plan.clone(),
        account.rate_limit_tier.clone(),
    )
}

fn managed_status_value(
    provider: &str,
    authenticated: bool,
    default_account_id: Option<String>,
    migration_error: Option<String>,
    accounts: Vec<Value>,
    uncollected_login: Option<String>,
) -> Value {
    let mut value = json!({
        "provider": provider,
        "authenticated": authenticated,
        "default_account_id": default_account_id,
        "migration_error": migration_error,
        "accounts": accounts,
    });
    if let Some(login) = uncollected_login {
        value["uncollected_login"] = json!(login);
    }
    value
}

fn device_code_value(provider: &str, response: GitHubDeviceCodeResponse) -> Value {
    json!({
        "provider": provider,
        "device_code": response.device_code,
        "user_code": response.user_code,
        "verification_uri": response.verification_uri,
        "expires_in": response.expires_in,
        "interval": response.interval,
    })
}

fn not_found_quota(tool: &str) -> SubscriptionQuota {
    SubscriptionQuota {
        tool: tool.to_string(),
        credential_status: subscription::CredentialStatus::NotFound,
        credential_message: None,
        success: false,
        tiers: vec![],
        extra_usage: None,
        reset_credits: None,
        credits_balance: None,
        plan_name: None,
        error: None,
        queried_at: None,
    }
}

// ════════════════════════ 终端 / 桌面端启动 ════════════════════════

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// 同 services/claude_account/login.rs 的 `global_proxy_env`（pub(crate)，这里复刻）。
fn global_proxy_env(
    url: &str,
    socks: bool,
    is_set: impl Fn(&str) -> bool,
) -> Vec<(&'static str, String)> {
    let url = url.trim();
    let scheme = url
        .split_once("://")
        .map(|(scheme, _)| scheme.to_ascii_lowercase())
        .unwrap_or_default();
    let url = match scheme.as_str() {
        "http" | "https" => url.to_string(),
        "socks5" if socks => url.to_string(),
        "socks5h" if socks => format!("socks5{}", &url["socks5h".len()..]),
        _ => return Vec::new(),
    };
    let mut vars: Vec<(&'static str, String)> =
        ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
            .into_iter()
            .map(|key| (key, url.clone()))
            .collect();
    if !is_set("NO_PROXY") && !is_set("no_proxy") {
        for key in ["NO_PROXY", "no_proxy"] {
            vars.push((key, "localhost,127.0.0.1,::1".to_string()));
        }
    }
    vars
}

/// agy 登录终端用的代理变量（Go 版 agy 不读系统代理，含 SOCKS5）。
fn agy_login_proxy_vars() -> Vec<(&'static str, String)> {
    match proxy::http_client::get_current_proxy_url() {
        Some(url) => global_proxy_env(&url, true, |key| std::env::var_os(key).is_some()),
        None => Vec::new(),
    }
}

/// 普通登录终端用的代理变量（http/https，不覆盖用户已设的）。
fn plain_login_proxy_vars() -> Vec<(&'static str, String)> {
    match proxy::http_client::get_current_proxy_url() {
        Some(url) => global_proxy_env(&url, false, |_| false),
        None => Vec::new(),
    }
}

/// 同 commands/agy_account.rs 的 `format_unix_login_command`：`env -u` 去掉残留 Key，
/// 完整路径探测在 Web 模式不可用（pub(crate)），退回裸 `agy` 交给 shell 的 PATH 解析。
fn format_agy_login_command(proxy_vars: &[(&'static str, String)]) -> String {
    let mut parts = vec!["env -u GEMINI_API_KEY -u GOOGLE_GEMINI_BASE_URL".to_string()];
    for (key, value) in proxy_vars {
        parts.push(format!("{key}={}", shell_single_quote(value)));
    }
    parts.push("agy".to_string());
    parts.join(" ")
}

fn which_command(cmd: &str) -> bool {
    std::process::Command::new("which")
        .arg(cmd)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "linux")]
fn linux_terminal_candidates() -> Vec<(&'static str, Vec<&'static str>)> {
    vec![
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
    ]
}

/// Web 模式下的登录终端启动器：把可信命令行写进 0700 临时脚本，依次尝试常见
/// Linux 终端拉起 `sh <script>`，进程环境带上传入的桌面环境变量（DISPLAY 等）。
/// 同桌面版 `launch_terminal_running_with_exit_file` 的 Linux 分支，但不读
/// 桌面设置里的首选终端（该设置属于 Tauri 前端）。
#[cfg(target_os = "linux")]
fn launch_login_terminal(
    command_line: &str,
    label: &str,
    proxy_env: &[(&'static str, String)],
    exit_file: Option<&std::path::Path>,
) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::process::{Command, Stdio};

    let script_file = {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!(
            "cc_switch_{label}_{}_{nanos:x}.sh",
            std::process::id()
        ))
    };

    let cleanup = shell_single_quote(&format!(
        "rm -f -- {}",
        shell_single_quote(&script_file.to_string_lossy())
    ));
    let proxy: String = proxy_env
        .iter()
        .map(|(name, value)| format!("export {name}={}\n", shell_single_quote(value)))
        .collect();
    let exit_record = exit_file
        .map(|path| {
            let exit_q = shell_single_quote(&path.to_string_lossy());
            let tmp_q = shell_single_quote(&format!("{}.tmp", path.to_string_lossy()));
            format!(
                "_cc_switch_rc=$?\nprintf '%s\\n' \"$_cc_switch_rc\" > {tmp_q} && mv -f {tmp_q} {exit_q} || rm -f -- {tmp_q}\n"
            )
        })
        .unwrap_or_default();
    let content = format!(
        "#!/usr/bin/env sh\ntrap {cleanup} EXIT\ncd \"$HOME\" 2>/dev/null || true\necho \"[cc-switch] Starting: {label}\"\necho \"\"\n{proxy}{command_line}\n{exit_record}echo \"\"\necho \"[cc-switch] Command exited. Press Enter to close.\"\nread -r _\n"
    );

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&script_file)
        .map_err(|e| format!("写入启动脚本失败: {e}"))?;
    file.write_all(content.as_bytes())
        .map_err(|e| format!("写入启动脚本失败: {e}"))?;
    drop(file);

    let mut last_error = "未找到可用的终端".to_string();
    for (terminal, args) in linux_terminal_candidates() {
        let terminal_exists = ["/usr/bin", "/bin", "/usr/local/bin"]
            .iter()
            .any(|dir| std::path::Path::new(&format!("{dir}/{terminal}")).exists())
            || which_command(terminal);
        if !terminal_exists {
            continue;
        }
        let mut command = Command::new(terminal);
        command.args(args).arg("sh").arg(&script_file);
        for (key, value) in crate::terminal_env() {
            command.env(key, value);
        }
        match command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => return Ok(()),
            Err(e) => last_error = format!("执行 {terminal} 失败: {e}"),
        }
    }

    let _ = std::fs::remove_file(&script_file);
    Err(last_error)
}

#[cfg(not(target_os = "linux"))]
fn launch_login_terminal(
    _command_line: &str,
    _label: &str,
    _proxy_env: &[(&'static str, String)],
    _exit_file: Option<&std::path::Path>,
) -> Result<(), String> {
    Err(DESKTOP_LOGIN_REQUIRED.to_string())
}

/// 以脱离进程的方式启动 GUI 程序（桌面端 / WorkBuddy），带桌面环境变量。
fn spawn_detached_gui(path: &std::path::Path) -> Result<(), String> {
    let mut command = std::process::Command::new(path);
    for (key, value) in crate::terminal_env() {
        command.env(key, value);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("启动失败: {error}"))
}

// ════════════════════════ agy 额度缓存 ════════════════════════

struct AgyLiveQuery {
    account_id: Option<String>,
    at: Instant,
    result: Result<SubscriptionQuota, String>,
}

static LAST_AGY_LIVE_QUERY: LazyLock<tokio::sync::Mutex<Option<AgyLiveQuery>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(None));

/// `~/.gemini/config/config.json` 顶层的 Enterprise Gateway 是否启用
///（同 services/subscription_agy::gateway_in_use，后者 pub(crate)）。
async fn agy_gateway_enabled() -> bool {
    tokio::task::spawn_blocking(|| {
        std::fs::read_to_string(agy_config::gateway_config_path())
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|doc| doc.pointer("/gateway/enabled").and_then(Value::as_bool))
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

fn agy_quota_value(quota: SubscriptionQuota, gateway_in_use: bool) -> Result<Value, String> {
    // AgyAccountQuota = flatten(quota) + 可选 gatewayInUse
    let mut value = helpers::to_value(quota)?;
    if gateway_in_use {
        value["gatewayInUse"] = json!(true);
    }
    Ok(value)
}

// ════════════════════════ copilot CLI 登录读取 ════════════════════════

/// 极简 JSONC 读取（同 copilot_config::read_json_document 的公开替代）：先按纯 JSON
/// 解析，失败时剥掉字符串外的 // 与 /* */ 注释后重试。
fn read_jsonc_file(path: &std::path::Path) -> Option<Value> {
    let raw = std::fs::read_to_string(path).ok()?;
    if let Ok(value) = serde_json::from_str::<Value>(&raw) {
        return Some(value);
    }
    let mut stripped = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(c) = chars.next() {
        if in_string {
            stripped.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                stripped.push(c);
            }
            '/' if chars.peek() == Some(&'/') => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        stripped.push('\n');
                        break;
                    }
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '*' && chars.peek() == Some(&'/') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => stripped.push(c),
        }
    }
    serde_json::from_str::<Value>(&stripped).ok()
}

/// 同 commands/copilot.rs 的 `copilot_cli_login`：读 `~/.copilot/config.json` 的
/// `lastLoggedInUser`，返回 (login, github domain)。
fn copilot_cli_login() -> Option<(String, String)> {
    let path = cc_switch_lib::copilot_config::copilot_dir().join("config.json");
    let config = read_jsonc_file(&path)?;
    let user = config.get("lastLoggedInUser")?;
    let login = user.get("login")?.as_str()?.trim().to_string();
    if login.is_empty() {
        return None;
    }
    let host = user
        .get("host")
        .and_then(Value::as_str)
        .unwrap_or("https://github.com");
    let domain = match host.split_once("://") {
        Some((_, rest)) => rest
            .split(['/', '?', '#'])
            .next()
            .unwrap_or(rest)
            .trim_end_matches('/')
            .to_string(),
        None => host.trim().trim_end_matches('/').to_string(),
    };
    if domain.is_empty() {
        return None;
    }
    Some((login, domain))
}

// ════════════════════════ 通用账号 helper ════════════════════════

async fn run_workbuddy<T: Send + 'static>(
    manager: &Arc<WorkBuddyAccountManager>,
    job: impl FnOnce(&WorkBuddyAccountManager) -> Result<T, AppError> + Send + 'static,
) -> Result<T, String> {
    let manager = Arc::clone(manager);
    tokio::task::spawn_blocking(move || job(&manager))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

/// xAI：要用的账号 = 显式指定的 > 默认账号 > 没有。
async fn resolve_xai_account_id(
    manager: &cc_switch_lib::proxy::providers::xai_oauth_auth::XaiOAuthManager,
    account_id: Option<String>,
) -> Option<String> {
    match account_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        Some(id) => Some(id.to_string()),
        None => manager.default_account_id().await,
    }
}

fn codex_account_id_arg(account_id: Option<String>) -> Option<String> {
    account_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

// ════════════════════════ DSH（DeepSeek 账号）════════════════════════

pub async fn dsh_account_status(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let remote = helpers::bool_or_default(args, "remote", false);
    helpers::to_value(cc_switch_lib::services::dsh_account::status(remote).await?)
}

pub async fn dsh_account_sign_out(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    cc_switch_lib::services::dsh_account::sign_out().await?;
    helpers::ok()
}

pub async fn dsh_account_login_start(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(cc_switch_lib::services::dsh_account::start_login().await?)
}

pub async fn dsh_account_login_poll(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let flow_id = helpers::required_str(args, "flowId")?;
    let completed = cc_switch_lib::services::dsh_account::poll_login(flow_id)?;
    Ok(json!(completed))
}

pub async fn dsh_account_login_cancel(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let flow_id = helpers::required_str(args, "flowId")?;
    cc_switch_lib::services::dsh_account::cancel_login(flow_id);
    helpers::ok()
}

// ════════════════════════ CodeBuddy ════════════════════════

pub async fn codebuddy_account_live(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let summary = managers
        .codebuddy_account
        .live_summary()
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(summary)
}

pub async fn codebuddy_account_import_current(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let account = managers
        .codebuddy_account
        .import_current()
        .await
        .map_err(|e| e.to_string())?;
    // 刚收录的就是 CodeBuddy 现在登着的号
    Ok(codebuddy_account_value(&account, Some(&account.id)))
}

pub async fn codebuddy_account_open_login_terminal(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // 桌面版用 tool_discovery 定位绝对路径；Web 模式退回裸 `codebuddy`
    // 交给终端 PATH 解析（桌面版定位失败时同样退回裸命令名）。
    let proxy_env = plain_login_proxy_vars();
    launch_login_terminal("codebuddy", "codebuddy_login", &proxy_env, None)?;
    helpers::ok()
}

/// CodeBuddy 官方登录卡绑定的账号（同 codebuddy_config 的 pub(crate) 判定逻辑）。
fn official_card_account_id(
    provider: &cc_switch_lib::provider::Provider,
) -> Result<String, String> {
    if provider.category.as_deref() != Some("official") {
        return Err("这张卡不是 CodeBuddy 官方登录卡".to_string());
    }
    provider
        .meta
        .as_ref()
        .and_then(|meta| meta.managed_account_id_for("codebuddy_oauth"))
        .map(|id| id.trim().to_string())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "这张卡还没有选择 CodeBuddy 账号，请编辑卡片选择一个".to_string())
}

pub async fn codebuddy_account_switch_provider(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?;
    let provider = state
        .db
        .get_provider_by_id(provider_id, &AppType::Codebuddy)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("供应商 {provider_id} 不存在"))?;
    let account_id = official_card_account_id(&provider)?;
    managers
        .codebuddy_account
        .switch_to(&account_id)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!(account_id))
}

pub async fn codebuddy_account_quota(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?;
    let lang = helpers::optional_str_owned(args, "lang").unwrap_or_else(|| "zh".to_string());
    let force = helpers::bool_or_default(args, "force", false);
    let quota = managers
        .codebuddy_account
        .quota(account_id, &lang, force)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(quota)
}

// ════════════════════════ GitHub Copilot ════════════════════════

pub async fn copilot_get_models(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let auth_manager = managers.copilot_auth.read().await;
    let options = auth_manager
        .fetch_model_options()
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(options)
}

pub async fn copilot_get_models_for_account(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?;
    let auth_manager = managers.copilot_auth.read().await;
    let options = auth_manager
        .fetch_model_options_for_account(account_id)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(options)
}

pub async fn copilot_get_usage(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let auth_manager = managers.copilot_auth.read().await;
    let usage = auth_manager
        .fetch_usage()
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(usage)
}

pub async fn copilot_get_usage_for_account(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?;
    let auth_manager = managers.copilot_auth.read().await;
    let usage = auth_manager
        .fetch_usage_for_account(account_id)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(usage)
}

pub async fn copilot_cli_signed_in_account(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let Some((login, github_domain)) = copilot_cli_login() else {
        return Ok(Value::Null);
    };
    let auth_manager = managers.copilot_auth.read().await;
    let accounts = auth_manager.list_accounts().await;
    let account_id = accounts
        .iter()
        .find(|account| {
            account.login.eq_ignore_ascii_case(&login)
                && account.github_domain.eq_ignore_ascii_case(&github_domain)
        })
        .map(|account| account.id.clone());
    Ok(json!({
        "login": login,
        "githubDomain": github_domain,
        "accountId": account_id,
    }))
}

// ════════════════════════ Qoder ════════════════════════
// Qoder 的账号存储（qoder_accounts）与 CLI 进程探测（detected_tool_command）都是
// 库内部（pub(crate)）模块，桌面状态机 QoderAuthState 也无法在 Web 模式重建。

pub async fn get_qoder_auth_status(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err(WEB_UNSUPPORTED.to_string())
}

pub async fn use_qoder_account(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err(WEB_UNSUPPORTED.to_string())
}

pub async fn delete_qoder_account(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err(WEB_UNSUPPORTED.to_string())
}

pub async fn start_qoder_login(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err(WEB_LOGIN_UNSUPPORTED.to_string())
}

pub async fn poll_qoder_login(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err(WEB_LOGIN_UNSUPPORTED.to_string())
}

pub async fn cancel_qoder_login(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err(WEB_LOGIN_UNSUPPORTED.to_string())
}

pub async fn import_current_qoder_account(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err(WEB_UNSUPPORTED.to_string())
}

pub async fn set_qoder_default_model(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?;
    let model = helpers::optional_str_owned(args, "model");
    ProviderService::set_qoder_default(state, provider_id, model.as_deref())
        .map_err(|error| error.to_string())?;
    helpers::ok()
}

// ════════════════════════ Claude 官方账号 ════════════════════════

pub async fn claude_account_submit_paste(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let flow_id = helpers::required_str(args, "flowId")?;
    let pasted = helpers::required_str(args, "pasted")?;
    managers
        .claude_account
        .submit_paste(flow_id, pasted)
        .await
        .map_err(|error| error.to_string())?;
    helpers::ok()
}

pub async fn get_claude_default_plan(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let plan = tokio::task::spawn_blocking(subscription::read_claude_default_plan)
        .await
        .map_err(|error| error.to_string())?;
    helpers::to_value(plan)
}

pub async fn get_claude_login_switch(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    use cc_switch_lib::services::claude_account::snapshot;
    let status = tokio::task::spawn_blocking(|| {
        let blocked = snapshot::blocked_reason();
        json!({
            "active": blocked.is_none(),
            "blocked": blocked,
            "live": snapshot::default_owner(&snapshot::store::Slot::default_slot()),
        })
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(status)
}

pub async fn get_claude_account_quota(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?.trim().to_string();
    let result =
        subscription::get_claude_account_quota(config::get_app_config_dir(), account_id.clone())
            .await;
    if let Ok(quota) = &result {
        // 桌面版同时写托盘缓存；Web 模式没有托盘，只写用量缓存
        state
            .usage_cache
            .put_claude_account(account_id, quota.quota.clone());
    }
    helpers::to_value(result?)
}

// ════════════════════════ Antigravity（agy）════════════════════════

pub async fn agy_account_last_quota(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?;
    let quota = managers.agy_account.last_quota(account_id).await;
    helpers::to_value(quota)
}

pub async fn agy_account_import_current(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let account = managers
        .agy_account
        .import_current()
        .await
        .map_err(|e| e.to_string())?;
    Ok(agy_account_value(&account, Some(&account.id)))
}

pub async fn agy_account_open_login_terminal(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let exit_file = managers.agy_account.renew_login_exit_file().await;
    if let Some(path) = exit_file.as_deref() {
        let _ = std::fs::remove_file(path);
    }
    let proxy_vars = agy_login_proxy_vars();
    let command = format_agy_login_command(&proxy_vars);
    launch_login_terminal(&command, "agy_login", &[], exit_file.as_deref())?;
    helpers::ok()
}

pub async fn agy_account_open_desktop(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let target = agy_config::desktop_launch_target();
    match target {
        Some(path) => spawn_detached_gui(&path)?,
        // 只检测到用户数据目录（装在非标准位置）：交给用户手动打开（同桌面版 Linux 行为）
        None => {
            return Err(
                "未能自动启动 Antigravity 桌面端，请手动打开它并在其中登录要添加的账号。"
                    .to_string(),
            )
        }
    }
    helpers::ok()
}

pub async fn agy_account_submit_paste(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let flow_id = helpers::required_str(args, "flowId")?;
    let value = helpers::required_str(args, "value")?;
    managers
        .agy_account
        .submit_paste(flow_id, value)
        .await
        .map_err(|error| error.to_string())?;
    helpers::ok()
}

pub async fn agy_account_quota(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::optional_str_owned(args, "accountId");
    let force = helpers::bool_or_default(args, "force", false);
    let manager = &managers.agy_account;
    let gateway = agy_gateway_enabled().await;

    let quota = if !cc_switch_lib::services::agy_account::keychain::supported() {
        // 无钥匙串平台：网关在用时官方登录没在用，给 not_found；否则照常查 agy /usage
        if gateway {
            not_found_quota("agy")
        } else {
            subscription::get_subscription_quota("agy").await?
        }
    } else {
        let current = manager.current_account_id().await;
        let snapshot_only = gateway
            || account_id
                .as_deref()
                .is_some_and(|requested| current.as_deref() != Some(requested));
        if snapshot_only {
            let shown = account_id.as_deref().or(current.as_deref());
            let last = match shown {
                Some(id) => manager.last_quota(id).await,
                None => None,
            };
            last.unwrap_or_else(|| not_found_quota("agy"))
        } else {
            // 实时查 agy /usage：查询期间持锁排队（同桌面版），结果按当前登录缓存
            let mut last = LAST_AGY_LIVE_QUERY.lock().await;
            if !force {
                if let Some(query) = last.as_ref() {
                    if query.account_id == current && query.at.elapsed() < AGY_QUOTA_REUSE {
                        // 缓存的失败也照桌面版语义以 Err 传播（前端 retry + 保留上次成功值）
                        return match &query.result {
                            Ok(quota) => agy_quota_value(quota.clone(), false),
                            Err(error) => Err(error.clone()),
                        };
                    }
                }
            }
            let result = subscription::get_subscription_quota("agy").await;
            // 查询期间切了号的话，这份实时结果不能归到任何账号上
            let still_current = manager.current_account_id().await == current;
            if let (Ok(quota), true) = (&result, still_current) {
                if quota.success {
                    if let Some(id) = current.as_deref() {
                        manager.record_quota(id, quota).await;
                    }
                }
            }
            if still_current {
                *last = Some(AgyLiveQuery {
                    account_id: current.clone(),
                    at: Instant::now(),
                    result: result.clone(),
                });
            }
            result?
        }
    };

    if let Some(id) = account_id.as_deref().filter(|_| {
        cc_switch_lib::services::agy_account::keychain::supported()
    }) {
        if quota.success {
            state
                .usage_cache
                .put_agy_account(id.to_string(), quota.clone());
        }
    }
    agy_quota_value(quota, false)
}

// ════════════════════════ Kimi OAuth ════════════════════════

pub async fn kimi_oauth_status(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let identify = helpers::bool_or_default(args, "identify", false);
    helpers::to_value(managers.kimi_oauth.status(identify).await?)
}

pub async fn kimi_oauth_start(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let region: cc_switch_lib::services::kimi_oauth::KimiRegion =
        helpers::parse_json(helpers::required_value(args, "region")?, "region")?;
    let account_id = helpers::optional_str_owned(args, "accountId");
    let start = managers.kimi_oauth.start(region, account_id).await?;
    helpers::to_value(start)
}

pub async fn kimi_oauth_poll(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let flow_id = helpers::required_str(args, "flowId")?;
    let poll = managers.kimi_oauth.poll(flow_id).await?;
    helpers::to_value(poll)
}

pub async fn kimi_oauth_cancel(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let flow_id = helpers::required_str(args, "flowId")?;
    let cancelled = managers.kimi_oauth.cancel(flow_id).await;
    Ok(json!(cancelled))
}

pub async fn kimi_oauth_remove(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?.to_string();
    // 桌面版先拿 kimi 供应商切换锁（pub(crate)，Web 模式不可用）；这里仍保证
    // 删除账号时同步删掉它的官方供应商卡。
    managers
        .kimi_oauth
        .remove(&account_id, || {
            state
                .db
                .delete_provider(&AppType::Kimi, &account_id)
                .map_err(|error| error)
        })
        .await?;
    helpers::ok()
}

pub async fn kimi_oauth_quota(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?;
    let quota = managers.kimi_oauth.quota(account_id).await?;
    helpers::to_value(quota)
}

pub async fn kimi_oauth_models(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?;
    let models = managers.kimi_oauth.models(account_id).await?;
    Ok(Value::Object(models))
}

pub async fn kimi_oauth_use_account(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?;
    managers.kimi_oauth.use_account(account_id).await?;
    helpers::ok()
}

// ════════════════════════ Copilot VS Code 同步 ════════════════════════

pub async fn get_copilot_vscode_targets(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let targets = tokio::task::spawn_blocking(copilot_vscode::discover_vscode_targets)
        .await
        .map_err(|error| format!("VS Code profile discovery task failed: {error}"))?;
    helpers::to_value(targets)
}

pub async fn sync_copilot_vscode(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // copilot_config::sync_vscode 是库内部（pub(crate)）函数
    Err(WEB_UNSUPPORTED.to_string())
}

pub async fn get_copilot_vscode_sync_status(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // copilot_config::vscode_sync_status 是库内部（pub(crate)）函数
    Err(WEB_UNSUPPORTED.to_string())
}

// ════════════════════════ Codex OAuth（AppState 管理）════════════════════════

pub async fn get_codex_oauth_models(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let manager = &state.codex_oauth_manager;
    let id = match codex_account_id_arg(helpers::optional_str_owned(args, "accountId")) {
        Some(id) => Some(id),
        None => manager.default_account_id().await,
    };
    let Some(id) = id else {
        return Err("No ChatGPT account available".to_string());
    };
    let token = manager
        .get_valid_token_for_account(&id)
        .await
        .map_err(|e| format!("Codex OAuth token unavailable: {e}"))?;
    let chatgpt_account_id = manager
        .chatgpt_account_id_for_account(&id)
        .await
        .map_err(|e| e.to_string())?;
    let models = cc_switch_lib::services::codex_oauth_models::fetch_models_with_token(
        &token,
        &chatgpt_account_id,
    )
    .await?;
    helpers::to_value(models)
}

pub async fn get_codex_oauth_quota(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let manager = &state.codex_oauth_manager;
    let id = match codex_account_id_arg(helpers::optional_str_owned(args, "accountId")) {
        Some(id) => Some(id),
        None => manager.default_account_id().await,
    };
    let Some(id) = id else {
        // 没有任何账号：前端 SubscriptionQuotaView 静默不渲染
        return helpers::to_value(not_found_quota("codex_oauth"));
    };
    // wham/usage 协议实现（subscription::query_codex_quota）是库内部（pub(crate)），
    // Web 模式无法复用；至少确认该账号的令牌可刷新，避免把「没登录」误报成「不支持」。
    if let Err(e) = manager.get_valid_token_for_account(&id).await {
        return Err(format!("Codex OAuth token unavailable: {e}"));
    }
    Err("Web 模式暂不支持 Codex OAuth 额度实时查询".to_string())
}

// ════════════════════════ WorkBuddy ════════════════════════

pub async fn workbuddy_model_owners(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // workbuddy_config::model_owners 是库内部（pub(crate)）函数
    Err(WEB_UNSUPPORTED.to_string())
}

pub async fn workbuddy_account_live_state(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let state = run_workbuddy(&managers.workbuddy_account, |manager| {
        Ok(manager.live_state())
    })
    .await?;
    helpers::to_value(state)
}

pub async fn workbuddy_account_import_current(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let result = run_workbuddy(&managers.workbuddy_account, |manager| {
        let outcome = manager.import_current()?;
        let current = manager.status()?.current_account_id;
        Ok(json!({
            "account": workbuddy_account_value(&outcome.account, current.as_deref()),
            "created": outcome.created,
        }))
    })
    .await?;
    Ok(result)
}

pub async fn workbuddy_account_prepare_new_login(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let reauth_account_id = helpers::optional_str_owned(args, "reauthAccountId");
    let captured = run_workbuddy(&managers.workbuddy_account, move |manager| {
        let captured = match reauth_account_id.as_deref() {
            Some(account_id) => manager.prepare_reauth(account_id)?,
            None => manager.prepare_new_login()?,
        };
        Ok(captured.map(|account| workbuddy_account_value(&account, None)))
    })
    .await?;
    Ok(captured.unwrap_or(Value::Null))
}

pub async fn workbuddy_account_open_app(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // 同桌面版 Linux 分支：尝试拉起 `workbuddy`，失败让用户手动打开
    let mut command = std::process::Command::new("workbuddy");
    for (key, value) in crate::terminal_env() {
        command.env(key, value);
    }
    if command.stdin(std::process::Stdio::null()).spawn().is_ok() {
        helpers::ok()
    } else {
        Err("没能打开 WorkBuddy，请手动打开。".to_string())
    }
}

pub async fn workbuddy_account_quota(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let account_id = helpers::required_str(args, "accountId")?.to_string();
    let force = helpers::bool_or_default(args, "force", false);
    let quota = cc_switch_lib::services::workbuddy_account::account_quota(
        Arc::clone(&managers.workbuddy_account),
        account_id,
        force,
    )
    .await
    .map_err(|error| error.to_string())?;
    helpers::to_value(quota)
}

// ════════════════════════ xAI OAuth（AppState 管理）════════════════════════

pub async fn get_xai_oauth_models(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    use cc_switch_lib::proxy::providers::XAI_API_BASE_URL;

    let manager = state.xai_oauth_manager.read().await;
    let account_id =
        resolve_xai_account_id(&manager, helpers::optional_str_owned(args, "accountId"))
            .await
            .ok_or_else(|| "No usable xAI account available".to_string())?;
    let token = manager
        .get_valid_token_for_account(&account_id)
        .await
        .map_err(|error| format!("xAI OAuth token unavailable: {error}"))?;
    drop(manager);

    let response = proxy::http_client::get()
        .get(format!("{XAI_API_BASE_URL}/models"))
        .bearer_auth(token)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|error| format!("xAI models request failed: {error}"))?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!("xAI models request failed: HTTP {status}"));
    }
    #[derive(serde::Deserialize)]
    struct ModelsResponse {
        #[serde(default)]
        data: Vec<ModelEntry>,
    }
    #[derive(serde::Deserialize)]
    struct ModelEntry {
        id: String,
        #[serde(default)]
        owned_by: Option<String>,
    }
    let payload: ModelsResponse = response
        .json()
        .await
        .map_err(|_| "xAI models response was not valid JSON".to_string())?;
    let mut models: Vec<cc_switch_lib::services::model_fetch::FetchedModel> = payload
        .data
        .into_iter()
        .map(|model| cc_switch_lib::services::model_fetch::FetchedModel {
            id: model.id,
            owned_by: model.owned_by,
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    helpers::to_value(models)
}

pub async fn get_xai_oauth_quota(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let manager = state.xai_oauth_manager.read().await;
    let id = resolve_xai_account_id(&manager, helpers::optional_str_owned(args, "accountId")).await;
    let Some(id) = id else {
        // 没有任何账号：前端 SubscriptionQuotaView 静默不渲染
        return helpers::to_value(not_found_quota("xai_oauth"));
    };
    // grok.com 账单端点协议实现（subscription_grok::query_grok_quota_with_plan）
    // 是库内部（pub(crate)），Web 模式无法复用；至少确认令牌可刷新。
    if let Err(e) = manager.get_valid_token_for_account(&id).await {
        return Err(format!("xAI OAuth token unavailable: {e}"));
    }
    Err("Web 模式暂不支持 xAI OAuth 额度实时查询".to_string())
}

// ════════════════════════ 授权中心通用 auth_* ════════════════════════

fn ensure_auth_provider(auth_provider: &str) -> Result<&'static str, String> {
    match auth_provider {
        AUTH_PROVIDER_GITHUB_COPILOT => Ok(AUTH_PROVIDER_GITHUB_COPILOT),
        AUTH_PROVIDER_CODEX_OAUTH => Ok(AUTH_PROVIDER_CODEX_OAUTH),
        AUTH_PROVIDER_XAI_OAUTH => Ok(AUTH_PROVIDER_XAI_OAUTH),
        AUTH_PROVIDER_AGY_OAUTH => Ok(AUTH_PROVIDER_AGY_OAUTH),
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => Ok(AUTH_PROVIDER_WORKBUDDY_ACCOUNT),
        AUTH_PROVIDER_CODEBUDDY_OAUTH => Ok(AUTH_PROVIDER_CODEBUDDY_OAUTH),
        AUTH_PROVIDER_CLAUDE_OFFICIAL => Ok(AUTH_PROVIDER_CLAUDE_OFFICIAL),
        _ => Err(format!("Unsupported auth provider: {auth_provider}")),
    }
}

fn unsupported_provider_error(auth_provider: &str) -> String {
    format!("Unsupported auth provider: {auth_provider}")
}

/// 启动 Antigravity 桌面端让用户登录（同桌面版 LoginSurface::Desktop 分支）。
async fn agy_desktop_login_start(managers: &Arc<Managers>) -> Result<Value, String> {
    let installed = tokio::task::spawn_blocking(|| agy_config::desktop_status().installed)
        .await
        .unwrap_or(false);
    if !installed {
        return Err(
            "未找到 Antigravity CLI（agy），也没有检测到 Antigravity 桌面端。请先安装其中一个，再点「添加账号」。"
                .to_string(),
        );
    }
    let start = managers
        .agy_account
        .start_login_desktop()
        .await
        .map_err(|e| e.to_string())?;
    if !start.already_signed_in {
        // 打开失败不取消：用户手动打开桌面端也能完成这次登录
        if let Some(target) = agy_config::desktop_launch_target() {
            if let Err(error) = spawn_detached_gui(&target) {
                log::warn!("[AgyAccount] 自动打开 Antigravity 桌面端失败: {error}");
            }
        }
    }
    let mut value = json!({
        "provider": AUTH_PROVIDER_AGY_OAUTH,
        "device_code": start.flow_id,
        "user_code": "",
        "verification_uri": "",
        "expires_in": start.expires_in,
        "interval": 2,
    });
    value["login_surface"] = json!("desktop");
    Ok(value)
}

pub async fn auth_start_login(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let auth_provider = ensure_auth_provider(helpers::required_str(args, "authProvider")?)?;
    let github_domain = helpers::optional_str_owned(args, "githubDomain");
    let target_account_id = helpers::optional_str_owned(args, "targetAccountId");
    let login_method = helpers::optional_str_owned(args, "loginMethod");
    let browser_login = match login_method.as_deref().unwrap_or("device_code") {
        "device_code" => false,
        "browser" if auth_provider == AUTH_PROVIDER_CODEX_OAUTH => true,
        // Claude 官方账号：只给链接、不打开浏览器
        "copy_link" if auth_provider == AUTH_PROVIDER_CLAUDE_OFFICIAL => false,
        _ => return Err("Unsupported login method for this auth provider".into()),
    };
    let copy_link = login_method.as_deref() == Some("copy_link");
    match auth_provider {
        AUTH_PROVIDER_GITHUB_COPILOT => {
            if target_account_id.is_some() {
                return Err("Targeted re-authentication is only supported for Codex OAuth".into());
            }
            let auth_manager = managers.copilot_auth.read().await;
            let response = auth_manager
                .start_device_flow(github_domain.as_deref())
                .await
                .map_err(|e| e.to_string())?;
            Ok(device_code_value(auth_provider, response))
        }
        AUTH_PROVIDER_CODEX_OAUTH => {
            let auth_manager = &state.codex_oauth_manager;
            let response = if browser_login {
                auth_manager
                    .start_browser_flow(target_account_id.as_deref())
                    .await
            } else {
                auth_manager
                    .start_device_flow(target_account_id.as_deref())
                    .await
            }
            .map_err(|e| e.to_string())?;
            Ok(device_code_value(auth_provider, response))
        }
        AUTH_PROVIDER_XAI_OAUTH => {
            if target_account_id.is_some() {
                return Err("Targeted re-authentication is only supported for Codex OAuth".into());
            }
            let auth_manager = state.xai_oauth_manager.read().await;
            let response = auth_manager
                .start_device_flow()
                .await
                .map_err(|e| e.to_string())?;
            Ok(device_code_value(auth_provider, response))
        }
        AUTH_PROVIDER_AGY_OAUTH => agy_desktop_login_start(managers).await,
        AUTH_PROVIDER_CLAUDE_OFFICIAL => {
            if target_account_id.is_some() {
                return Err("Targeted re-authentication is only supported for Codex OAuth".into());
            }
            let start = managers.claude_account.start_login(!copy_link).await?;
            let mut value = json!({
                "provider": auth_provider,
                "device_code": start.flow_id,
                "user_code": "",
                "verification_uri": start.auth_url,
                "expires_in": start.expires_in,
                "interval": 1,
            });
            if start.browser_opened {
                value["browser_opened"] = json!(true);
            }
            Ok(value)
        }
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => {
            Err("WorkBuddy accounts are added from the desktop app's current sign-in".to_string())
        }
        AUTH_PROVIDER_CODEBUDDY_OAUTH => {
            let start = managers
                .codebuddy_account
                .start_login()
                .await
                .map_err(|e| e.to_string())?;
            // 终端登录：打开终端跑 `codebuddy`，凭据文件变了就收录
            let proxy_env = plain_login_proxy_vars();
            if let Err(error) =
                launch_login_terminal("codebuddy", "codebuddy_login", &proxy_env, None)
            {
                // 终端没打开：把刚写的登出标记收回去，原来的登录不受影响
                if let Err(restore) = managers
                    .codebuddy_account
                    .cancel_login(&start.flow_id)
                    .await
                {
                    log::warn!("[CodebuddyAccount] 终端打开失败后恢复原登录失败: {restore}");
                }
                return Err(error);
            }
            Ok(json!({
                "provider": auth_provider,
                "device_code": start.flow_id,
                "user_code": "",
                "verification_uri": "",
                "expires_in": start.expires_in,
                "interval": 2,
            }))
        }
        _ => Err(unsupported_provider_error(auth_provider)),
    }
}

pub async fn auth_poll_for_account(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let auth_provider = ensure_auth_provider(helpers::required_str(args, "authProvider")?)?;
    let device_code = helpers::required_str(args, "deviceCode")?;
    let github_domain = helpers::optional_str_owned(args, "githubDomain");
    let account = match auth_provider {
        AUTH_PROVIDER_GITHUB_COPILOT => {
            let auth_manager = managers.copilot_auth.write().await;
            match auth_manager
                .poll_for_token(device_code, github_domain.as_deref())
                .await
            {
                Ok(account) => {
                    let default_account_id = auth_manager.get_status().await.default_account_id;
                    Ok(account.map(|account| {
                        github_account_value(auth_provider, &account, default_account_id.as_deref())
                    }))
                }
                Err(CopilotAuthError::AuthorizationPending) => Ok(None),
                Err(e) => Err(e.to_string()),
            }
        }
        AUTH_PROVIDER_CODEX_OAUTH => {
            let auth_manager = &state.codex_oauth_manager;
            match auth_manager.poll_for_token(device_code, || async {}).await {
                Ok(account) => {
                    let default_account_id = auth_manager.get_status().await.default_account_id;
                    Ok(account.map(|account| {
                        github_account_value(auth_provider, &account, default_account_id.as_deref())
                    }))
                }
                Err(CodexOAuthError::AuthorizationPending) => Ok(None),
                Err(e) => Err(e.to_string()),
            }
        }
        AUTH_PROVIDER_XAI_OAUTH => {
            let auth_manager = state.xai_oauth_manager.write().await;
            match auth_manager.poll_for_token(device_code).await {
                Ok(account) => {
                    let default_account_id = auth_manager.get_status().await.default_account_id;
                    Ok(account.map(|account| {
                        let is_default = default_account_id.as_deref() == Some(account.id.as_str());
                        account_value(
                            auth_provider,
                            &account.id,
                            &account.login,
                            account.avatar_url.as_ref(),
                            account.authenticated_at,
                            is_default,
                            &account.github_domain,
                            false,
                            account.requires_reauth,
                            None,
                            None,
                            None,
                            None,
                        )
                    }))
                }
                Err(XaiOAuthError::AuthorizationPending) => Ok(None),
                Err(e) => Err(e.to_string()),
            }
        }
        AUTH_PROVIDER_AGY_OAUTH => {
            let Some(account) = managers
                .agy_account
                .poll_login(device_code)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(Value::Null);
            };
            let current = managers
                .agy_account
                .status()
                .await
                .ok()
                .and_then(|status| status.current_account_id);
            Ok(Some(agy_account_value(&account, current.as_deref())))
        }
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => {
            Err("WorkBuddy accounts are added from the desktop app's current sign-in".to_string())
        }
        AUTH_PROVIDER_CODEBUDDY_OAUTH => {
            let Some(account) = managers
                .codebuddy_account
                .poll_login(device_code)
                .await
                .map_err(|e| e.to_string())?
            else {
                return Ok(Value::Null);
            };
            let current = managers
                .codebuddy_account
                .status()
                .await
                .ok()
                .and_then(|status| status.current_account_id);
            Ok(Some(codebuddy_account_value(&account, current.as_deref())))
        }
        AUTH_PROVIDER_CLAUDE_OFFICIAL => {
            let account = managers.claude_account.poll_login(device_code).await?;
            // 桌面版此处刷新绑定官方卡的 live 登录（services::provider::claude_official
            // 是 pub(crate)）；Web 模式跳过，卡片在下次切换时自愈。
            Ok(account.map(|account| claude_account_value(&account)))
        }
        _ => Err(unsupported_provider_error(auth_provider)),
    };
    match account {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Ok(Value::Null),
        Err(error) => Err(error),
    }
}

pub async fn auth_cancel_login(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let auth_provider = ensure_auth_provider(helpers::required_str(args, "authProvider")?)?;
    let device_code = helpers::required_str(args, "deviceCode")?;
    match auth_provider {
        AUTH_PROVIDER_CODEX_OAUTH => {
            let cancelled = state
                .codex_oauth_manager
                .cancel_device_flow(device_code)
                .await;
            Ok(json!(cancelled))
        }
        AUTH_PROVIDER_GITHUB_COPILOT | AUTH_PROVIDER_XAI_OAUTH => {
            Err("Login cancellation is only supported for Codex OAuth".to_string())
        }
        AUTH_PROVIDER_AGY_OAUTH => {
            let cancelled = managers.agy_account.cancel_login(device_code).await;
            Ok(json!(cancelled))
        }
        AUTH_PROVIDER_CODEBUDDY_OAUTH => {
            let cancelled = managers
                .codebuddy_account
                .cancel_login(device_code)
                .await
                .map_err(|e| e.to_string())?;
            Ok(json!(cancelled))
        }
        AUTH_PROVIDER_CLAUDE_OFFICIAL => {
            let cancelled = managers.claude_account.cancel_login(device_code).await;
            Ok(json!(cancelled))
        }
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => {
            Err("Login cancellation is only supported for Codex OAuth".to_string())
        }
        _ => Err(unsupported_provider_error(auth_provider)),
    }
}

pub async fn auth_get_status(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let auth_provider = ensure_auth_provider(helpers::required_str(args, "authProvider")?)?;
    match auth_provider {
        AUTH_PROVIDER_GITHUB_COPILOT => {
            let auth_manager = managers.copilot_auth.read().await;
            let status = auth_manager.get_status().await;
            let default_account_id = status.default_account_id.clone();
            Ok(managed_status_value(
                auth_provider,
                status.authenticated,
                default_account_id.clone(),
                status.migration_error,
                status
                    .accounts
                    .iter()
                    .map(|account| {
                        github_account_value(auth_provider, account, default_account_id.as_deref())
                    })
                    .collect(),
                None,
            ))
        }
        AUTH_PROVIDER_CODEX_OAUTH => {
            let auth_manager = &state.codex_oauth_manager;
            let status = auth_manager.get_status().await;
            let default_account_id = status.default_account_id.clone();
            Ok(managed_status_value(
                auth_provider,
                status.authenticated,
                default_account_id.clone(),
                None,
                status
                    .accounts
                    .iter()
                    .map(|account| {
                        github_account_value(auth_provider, account, default_account_id.as_deref())
                    })
                    .collect(),
                None,
            ))
        }
        AUTH_PROVIDER_XAI_OAUTH => {
            let auth_manager = state.xai_oauth_manager.read().await;
            let status = auth_manager.get_status().await;
            let default_account_id = status.default_account_id.clone();
            Ok(managed_status_value(
                auth_provider,
                status.authenticated,
                default_account_id.clone(),
                None,
                status
                    .accounts
                    .iter()
                    .map(|account| {
                        let is_default = default_account_id.as_deref() == Some(account.id.as_str());
                        account_value(
                            auth_provider,
                            &account.id,
                            &account.login,
                            account.avatar_url.as_ref(),
                            account.authenticated_at,
                            is_default,
                            &account.github_domain,
                            false,
                            account.requires_reauth,
                            None,
                            None,
                            None,
                            None,
                        )
                    })
                    .collect(),
                None,
            ))
        }
        // 「默认账号」在这里是 agy 当前登录的那个号
        AUTH_PROVIDER_AGY_OAUTH => {
            let status = managers
                .agy_account
                .status()
                .await
                .map_err(|e| e.to_string())?;
            let current = status.current_account_id.clone();
            Ok(managed_status_value(
                auth_provider,
                !status.accounts.is_empty(),
                current.clone(),
                None,
                status
                    .accounts
                    .iter()
                    .map(|account| agy_account_value(account, current.as_deref()))
                    .collect(),
                status.uncollected_login,
            ))
        }
        // 「默认账号」是 WorkBuddy 桌面端当前登录的那个号
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => {
            let status =
                run_workbuddy(&managers.workbuddy_account, |manager| manager.status()).await?;
            let current = status.current_account_id.clone();
            Ok(managed_status_value(
                auth_provider,
                !status.accounts.is_empty(),
                current.clone(),
                None,
                status
                    .accounts
                    .iter()
                    .map(|account| workbuddy_account_value(account, current.as_deref()))
                    .collect(),
                None,
            ))
        }
        AUTH_PROVIDER_CODEBUDDY_OAUTH => {
            let status = managers
                .codebuddy_account
                .status()
                .await
                .map_err(|e| e.to_string())?;
            let current = status.current_account_id.clone();
            Ok(managed_status_value(
                auth_provider,
                !status.accounts.is_empty(),
                current.clone(),
                None,
                status
                    .accounts
                    .iter()
                    .map(|account| codebuddy_account_value(account, current.as_deref()))
                    .collect(),
                None,
            ))
        }
        AUTH_PROVIDER_CLAUDE_OFFICIAL => {
            // Claude 官方账号没有「默认账号」：用哪个号由绑定它的官方卡决定。
            let accounts = managers.claude_account.list().await;
            Ok(managed_status_value(
                auth_provider,
                !accounts.is_empty(),
                None,
                None,
                accounts.iter().map(claude_account_value).collect(),
                None,
            ))
        }
        _ => Err(unsupported_provider_error(auth_provider)),
    }
}

pub async fn auth_remove_account(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let auth_provider = ensure_auth_provider(helpers::required_str(args, "authProvider")?)?;
    let account_id = helpers::required_str(args, "accountId")?.to_string();
    match auth_provider {
        AUTH_PROVIDER_GITHUB_COPILOT => {
            let auth_manager = managers.copilot_auth.write().await;
            auth_manager
                .remove_account(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_CODEX_OAUTH => {
            // 桌面版还拿切换锁并解绑 db 里的 Codex 供应商（unbind_codex_managed_accounts
            // 与 lock_switch_for_app 是 pub(crate)）；这里先删托管账号本体。
            state
                .codex_oauth_manager
                .remove_account(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_XAI_OAUTH => {
            // 只要读锁：联网刷新不挡代理和额度查询
            let auth_manager = state.xai_oauth_manager.read().await;
            auth_manager
                .remove_account(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        // 只删 CC Switch 里的副本，不替平台登出
        AUTH_PROVIDER_AGY_OAUTH => {
            managers
                .agy_account
                .remove(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => {
            run_workbuddy(&managers.workbuddy_account, move |manager| {
                manager.remove(&account_id)
            })
            .await?;
        }
        AUTH_PROVIDER_CODEBUDDY_OAUTH => {
            managers
                .codebuddy_account
                .remove(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        // 删目录和凭据条目（不吊销、不登出）；正在用它的官方卡退回默认登录
        AUTH_PROVIDER_CLAUDE_OFFICIAL => {
            managers.claude_account.remove(&account_id).await?;
            // live 刷新（claude_official::refresh_live_after_account_change）pub(crate)，
            // Web 模式跳过；官方卡在下次切换时自愈。
        }
        _ => return Err(unsupported_provider_error(auth_provider)),
    }
    helpers::ok()
}

pub async fn auth_set_default_account(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let auth_provider = ensure_auth_provider(helpers::required_str(args, "authProvider")?)?;
    let account_id = helpers::required_str(args, "accountId")?.to_string();
    match auth_provider {
        AUTH_PROVIDER_GITHUB_COPILOT => {
            let auth_manager = managers.copilot_auth.write().await;
            auth_manager
                .set_default_account(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_CODEX_OAUTH => {
            state
                .codex_oauth_manager
                .set_default_account(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_XAI_OAUTH => {
            let auth_manager = state.xai_oauth_manager.write().await;
            auth_manager
                .set_default_account(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_AGY_OAUTH => {
            // 桌面版走 agy_direct::switch_account（连带切换绑号的供应商卡，
            // pub(crate)）；Web 模式只切钥匙串登录本身。
            managers
                .agy_account
                .switch_to(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        // 还原这个账号的那组凭据文件（要求 WorkBuddy 已退出）
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => {
            run_workbuddy(&managers.workbuddy_account, move |manager| {
                manager.switch_to(&account_id)
            })
            .await?;
        }
        // 切 CodeBuddy 的全局登录（写凭据文件，运行中的 CLI 会自己换号）
        AUTH_PROVIDER_CODEBUDDY_OAUTH => {
            managers
                .codebuddy_account
                .switch_to(&account_id)
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_CLAUDE_OFFICIAL => {
            return Err(
                "Claude accounts are used through the official provider card bound to them".into(),
            );
        }
        _ => return Err(unsupported_provider_error(auth_provider)),
    }
    helpers::ok()
}

pub async fn auth_logout(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let auth_provider = ensure_auth_provider(helpers::required_str(args, "authProvider")?)?;
    match auth_provider {
        AUTH_PROVIDER_GITHUB_COPILOT => {
            let auth_manager = managers.copilot_auth.write().await;
            auth_manager.clear_auth().await.map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_CODEX_OAUTH => {
            // 桌面版还解绑本机账号的 Codex 供应商（pub(crate)）；这里只清托管凭据。
            state
                .codex_oauth_manager
                .clear_auth()
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_XAI_OAUTH => {
            let auth_manager = state.xai_oauth_manager.read().await;
            auth_manager.clear_auth().await.map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_AGY_OAUTH => {
            managers
                .agy_account
                .remove_all()
                .await
                .map_err(|e| e.to_string())?;
        }
        AUTH_PROVIDER_WORKBUDDY_ACCOUNT => return Err("WorkBuddy 账号请逐个删除".to_string()),
        AUTH_PROVIDER_CODEBUDDY_OAUTH => return Err("CodeBuddy 账号请逐个删除".to_string()),
        AUTH_PROVIDER_CLAUDE_OFFICIAL => {
            managers
                .claude_account
                .remove_all()
                .await
                .map_err(|e| e.to_string())?;
        }
        _ => return Err(unsupported_provider_error(auth_provider)),
    }
    helpers::ok()
}
