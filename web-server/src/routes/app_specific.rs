//! app_specific 领域路由（由 src-tauri/src/commands/openclaw.rs、hermes.rs、zcode.rs 移植）。
//!
//! OpenClaw / Hermes / ZCode 的配置读写直接走 `cc_switch_lib` 对应的 config 模块；
//! 导入命令走 `services::provider` 的 live 导入，放阻塞线程池跑。

use super::helpers;
use crate::Managers;
use cc_switch_lib::hermes_config;
use cc_switch_lib::openclaw_config;
use cc_switch_lib::services::provider as provider_service;
use cc_switch_lib::store::AppState;
use cc_switch_lib::zcode_config;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

type RouteResult = Result<Value, String>;

/// Error string returned when `open_hermes_web_ui` cannot reach the Hermes
/// FastAPI server. Kept in sync with the `HERMES_WEB_OFFLINE_ERROR` constant
/// in `src/hooks/useHermes.ts` so the frontend can branch on it.
const HERMES_WEB_OFFLINE_ERROR: &str = "hermes_web_offline";

/// 解析必需的结构化参数（前端传 camelCase JSON）。
fn required_typed<T: DeserializeOwned>(
    args: Option<&Value>,
    key: &str,
    what: &str,
) -> Result<T, String> {
    let v = helpers::required_value(args, key)?;
    helpers::parse_json(v, what)
}

/// 数据库任务放阻塞线程池里跑（同 commands::run_db_task）。
async fn run_db_task<T, F>(state: &Arc<AppState>, task: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&AppState) -> Result<T, cc_switch_lib::AppError> + Send + 'static,
{
    let state = state.clone();
    tokio::task::spawn_blocking(move || task(&state))
        .await
        .map_err(|e| format!("数据库任务失败: {e}"))?
        .map_err(|e| e.to_string())
}

// ============================================================================
// OpenClaw Provider Commands
// ============================================================================

/// Import providers from OpenClaw live config to database.
///
/// OpenClaw uses additive mode — users may already have providers
/// configured in openclaw.json.
pub async fn import_openclaw_providers_from_live(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let count = run_db_task(state, |state| {
        provider_service::import_openclaw_providers_from_live(state)
    })
    .await?;
    helpers::to_value(count)
}

/// Get provider IDs in the OpenClaw live config.
pub async fn get_openclaw_live_provider_ids(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let ids = openclaw_config::get_providers()
        .map(|providers| providers.keys().cloned().collect::<Vec<String>>())
        .map_err(|e| e.to_string())?;
    helpers::to_value(ids)
}

/// Get a single OpenClaw provider fragment from live config.
pub async fn get_openclaw_live_provider(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?;
    let provider = openclaw_config::get_provider(provider_id).map_err(|e| e.to_string())?;
    helpers::to_value(provider)
}

/// Scan openclaw.json for known configuration hazards.
pub async fn scan_openclaw_config_health(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let warnings = openclaw_config::scan_openclaw_config_health().map_err(|e| e.to_string())?;
    helpers::to_value(warnings)
}

// ============================================================================
// OpenClaw Agents Configuration Commands
// ============================================================================

/// Get OpenClaw default model config (agents.defaults.model)
pub async fn get_openclaw_default_model(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let model = openclaw_config::get_default_model().map_err(|e| e.to_string())?;
    helpers::to_value(model)
}

/// Set OpenClaw default model config (agents.defaults.model)
pub async fn set_openclaw_default_model(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let model: openclaw_config::OpenClawDefaultModel =
        required_typed(args, "model", "default model")?;
    let outcome = openclaw_config::set_default_model(&model).map_err(|e| e.to_string())?;
    helpers::to_value(outcome)
}

/// Get OpenClaw model catalog/allowlist (agents.defaults.models)
pub async fn get_openclaw_model_catalog(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let catalog = openclaw_config::get_model_catalog().map_err(|e| e.to_string())?;
    helpers::to_value(catalog)
}

/// Set OpenClaw model catalog/allowlist (agents.defaults.models)
pub async fn set_openclaw_model_catalog(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let catalog: HashMap<String, openclaw_config::OpenClawModelCatalogEntry> =
        required_typed(args, "catalog", "model catalog")?;
    let outcome = openclaw_config::set_model_catalog(&catalog).map_err(|e| e.to_string())?;
    helpers::to_value(outcome)
}

/// Get full agents.defaults config (all fields)
pub async fn get_openclaw_agents_defaults(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let defaults = openclaw_config::get_agents_defaults().map_err(|e| e.to_string())?;
    helpers::to_value(defaults)
}

/// Set full agents.defaults config (all fields)
pub async fn set_openclaw_agents_defaults(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let defaults: openclaw_config::OpenClawAgentsDefaults =
        required_typed(args, "defaults", "agents defaults")?;
    let outcome = openclaw_config::set_agents_defaults(&defaults).map_err(|e| e.to_string())?;
    helpers::to_value(outcome)
}

// ============================================================================
// OpenClaw Env Configuration Commands
// ============================================================================

/// Get OpenClaw env config (env section of openclaw.json)
pub async fn get_openclaw_env(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let env = openclaw_config::get_env_config().map_err(|e| e.to_string())?;
    helpers::to_value(env)
}

/// Set OpenClaw env config (env section of openclaw.json)
pub async fn set_openclaw_env(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let env: openclaw_config::OpenClawEnvConfig = required_typed(args, "env", "env config")?;
    let outcome = openclaw_config::set_env_config(&env).map_err(|e| e.to_string())?;
    helpers::to_value(outcome)
}

// ============================================================================
// OpenClaw Tools Configuration Commands
// ============================================================================

/// Get OpenClaw tools config (tools section of openclaw.json)
pub async fn get_openclaw_tools(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let tools = openclaw_config::get_tools_config().map_err(|e| e.to_string())?;
    helpers::to_value(tools)
}

/// Set OpenClaw tools config (tools section of openclaw.json)
pub async fn set_openclaw_tools(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let tools: openclaw_config::OpenClawToolsConfig =
        required_typed(args, "tools", "tools config")?;
    let outcome = openclaw_config::set_tools_config(&tools).map_err(|e| e.to_string())?;
    helpers::to_value(outcome)
}

// ============================================================================
// Hermes Provider Commands
// ============================================================================

/// Import providers from Hermes live config to database.
///
/// Hermes uses additive mode — users may already have providers
/// configured in config.yaml.
pub async fn import_hermes_providers_from_live(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let count = run_db_task(state, |state| {
        provider_service::import_hermes_providers_from_live(state)
    })
    .await?;
    helpers::to_value(count)
}

/// Get provider names in the Hermes live config.
pub async fn get_hermes_live_provider_ids(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let ids = hermes_config::get_providers()
        .map(|providers| providers.keys().cloned().collect::<Vec<String>>())
        .map_err(|e| e.to_string())?;
    helpers::to_value(ids)
}

// ============================================================================
// Hermes Model Configuration Commands
// ============================================================================

/// Get Hermes model config (model section of config.yaml). Read-only — writes
/// happen implicitly through `apply_switch_defaults` when switching providers.
pub async fn get_hermes_model_config(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let config = hermes_config::get_model_config().map_err(|e| e.to_string())?;
    helpers::to_value(config)
}

// ============================================================================
// Hermes Memory Files Commands
// ============================================================================

fn parse_memory_kind(args: Option<&Value>) -> Result<hermes_config::MemoryKind, String> {
    let v = helpers::required_value(args, "kind")?;
    helpers::parse_json(v, "memory kind")
}

pub async fn get_hermes_memory(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let kind = parse_memory_kind(args)?;
    let content = hermes_config::read_memory(kind).map_err(|e| e.to_string())?;
    helpers::to_value(content)
}

pub async fn set_hermes_memory(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let kind = parse_memory_kind(args)?;
    let content = helpers::required_str(args, "content")?;
    hermes_config::write_memory(kind, content).map_err(|e| e.to_string())?;
    helpers::ok()
}

pub async fn get_hermes_memory_limits(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let limits = hermes_config::read_memory_limits().map_err(|e| e.to_string())?;
    helpers::to_value(limits)
}

pub async fn set_hermes_memory_enabled(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let kind = parse_memory_kind(args)?;
    let enabled = helpers::optional_bool(args, "enabled")
        .ok_or_else(|| "Missing required argument: enabled".to_string())?;
    let outcome = hermes_config::set_memory_enabled(kind, enabled).map_err(|e| e.to_string())?;
    helpers::to_value(outcome)
}

// ============================================================================
// Hermes Web UI launcher
// ============================================================================

/// Probe the local Hermes Web UI (FastAPI) and open it in the system browser.
///
/// Port discovery priority:
///   1. `HERMES_WEB_PORT` environment variable
///   2. Default 9119
///
/// 桌面版用 HTTP 探测 `/api/status`（200/401 都算在线）；web 模式没有 reqwest
/// 依赖，退化为 TCP 探测端口——连不上即视为 Hermes 服务未启动。
pub async fn open_hermes_web_ui(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let port = std::env::var("HERMES_WEB_PORT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .unwrap_or(9119);

    // 连接超时 / 拒绝连接都意味着服务没起来。
    let probe = tokio::time::timeout(
        Duration::from_millis(1200),
        tokio::net::TcpStream::connect(("127.0.0.1", port)),
    )
    .await;
    match probe {
        Ok(Ok(_)) => {}
        _ => return Err(HERMES_WEB_OFFLINE_ERROR.to_string()),
    }

    let base = format!("http://127.0.0.1:{port}");
    let path = helpers::optional_str_owned(args, "path");
    let target = match path.as_deref() {
        Some(p) if p.starts_with('/') => format!("{base}{p}"),
        Some(p) if !p.is_empty() => format!("{base}/{p}"),
        _ => format!("{base}/"),
    };

    tokio::task::spawn_blocking(move || open_url_in_browser(&target))
        .await
        .map_err(|e| format!("open task join error: {e}"))?;
    helpers::ok()
}

/// Open the preferred terminal and run `hermes dashboard`. Non-blocking —
/// callers should reinvoke `open_hermes_web_ui` once the server is ready,
/// since Hermes startup can take several seconds and may fail outright if
/// the `hermes-agent[web]` extras are missing.
pub async fn launch_hermes_dashboard(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    tokio::task::spawn_blocking(|| launch_terminal_running("hermes dashboard", "hermes_dashboard"))
        .await
        .map_err(|e| format!("launch task join error: {e}"))?;
    helpers::ok()
}

/// 用系统默认浏览器打开 URL（桌面版 `host_open::open_url` 的 web 模式替代）。
fn open_url_in_browser(url: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("failed to open Hermes Web UI: {e}"))
}

/// 在可用的终端模拟器里跑 `command_line`（用户登录交互 shell 执行，PATH 带
/// `~/.local/bin` 这类目录）。桌面版 `launch_terminal_running` 的 web 模式简化版；
/// 找不到终端模拟器时退化为后台进程，输出丢弃、不阻塞服务器。
fn launch_terminal_running(command_line: &str, _label: &str) -> Result<(), String> {
    use std::process::{Command, Stdio};

    let envs = crate::terminal_env();
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string());
    let shell_args = ["-lic".to_string(), command_line.to_string()];

    let terminals: &[(&str, &[&str])] = &[
        ("gnome-terminal", &["--"]),
        ("konsole", &["-e"]),
        ("xfce4-terminal", &["-x"]),
        ("x-terminal-emulator", &["-e"]),
        ("xterm", &["-e"]),
    ];

    let mut last_error = "no terminal emulator found".to_string();
    for (program, pre_args) in terminals {
        match Command::new(program)
            .args(pre_args.iter())
            .arg(&shell)
            .args(&shell_args)
            .envs(&envs)
            .spawn()
        {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                last_error = format!("{program} not found");
            }
            Err(e) => return Err(format!("Failed to launch {program}: {e}")),
        }
    }

    Command::new(&shell)
        .args(&shell_args)
        .envs(envs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Failed to launch '{command_line}': {e} ({last_error})"))
}

// ============================================================================
// ZCode Provider Commands
// ============================================================================

/// Import providers from ZCode live config to database.
///
/// ZCode uses additive mode — users may already have providers
/// configured in `~/.zcode/v2/provider_config.json`.
pub async fn import_zcode_providers_from_live(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let count = run_db_task(state, |state| {
        provider_service::import_zcode_providers_from_live(state)
    })
    .await?;
    helpers::to_value(count)
}

/// Get provider ids in the ZCode live config.
pub async fn get_zcode_live_provider_ids(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let ids = zcode_config::get_providers()
        .map(|providers| providers.keys().cloned().collect::<Vec<String>>())
        .map_err(|e| e.to_string())?;
    helpers::to_value(ids)
}
