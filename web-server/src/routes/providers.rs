//! providers 领域路由（由 src-tauri/src/commands/provider.rs / model_fetch.rs / omo.rs /
//! stream_check.rs 对应命令移植）。
//!
//! 与桌面版的差异：
//! - 跳过 `emit` 事件（usage-cache-updated、universal-provider-synced）与托盘刷新；
//!   成功的用量快照仍会写进 `usage_cache`，托盘语义由 Web 前端自行处理。
//! - `agy_direct`（Agy 供应商保存/切换）直接复用库内服务，账号管理器来自 `Managers`。

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr;
use std::sync::Arc;

use super::helpers;
use crate::Managers;
use cc_switch_lib::app_config::AppType;
use cc_switch_lib::claude_desktop_config;
use cc_switch_lib::database::{CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID, GROKBUILD_OFFICIAL_PROVIDER_ID};
use cc_switch_lib::error::AppError;
use cc_switch_lib::provider::{
    parse_custom_user_agent, ClaudeDesktopMode, ClaudeDesktopModelRoute, Provider, ProviderMeta,
    UniversalProvider, UsageData, UsageResult,
};
use cc_switch_lib::provider_kind::ProviderKind;
use cc_switch_lib::services::model_fetch::FetchedModel;
use cc_switch_lib::services::omo::{OmoService, SLIM, STANDARD};
use cc_switch_lib::services::provider::agy_direct;
use cc_switch_lib::services::provider::EditorSave;
use cc_switch_lib::services::stream_check::{StreamCheckConfig, StreamCheckService};
use cc_switch_lib::services::{ProviderService, ProviderSortUpdate, SpeedtestService, SwitchResult};
use cc_switch_lib::store::AppState;
use serde_json::{json, Value};

type RouteResult = Result<Value, String>;

// 常量定义（与 commands/provider.rs 同源）
const TEMPLATE_TYPE_GITHUB_COPILOT: &str = "github_copilot";
const TEMPLATE_TYPE_TOKEN_PLAN: &str = "token_plan";
const TEMPLATE_TYPE_BALANCE: &str = "balance";
const TEMPLATE_TYPE_OFFICIAL_SUBSCRIPTION: &str = "official_subscription";
const COPILOT_UNIT_PREMIUM: &str = "requests";

/// 排序就是故障转移队列的优先级：改完还要同步聚合名单。整段串行，两次拖动的
/// 逐行写入不能交错。
static SORT_ORDER_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// 统一供应商的保存 / 删除 / 同步是读整份映射再写回，必须串行，连点「复制」时
/// 后写者不能覆盖前者。
static UNIVERSAL_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ============================================================================
// 模型列表获取（commands/model_fetch.rs）
// ============================================================================

/// 在 PATH（含登录 shell PATH）里定位 CLI 工具。
fn find_tool_path(tool: &str) -> Option<std::path::PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(tool);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    // 登录 shell PATH：桌面版会缓存 login shell 探测结果，Web 模式兜底现场解析一次。
    let output = std::process::Command::new("sh")
        .arg("-lc")
        .arg(format!("command -v {tool}"))
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let resolved = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if resolved.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(resolved))
    }
}

/// 为 agy API-key 模式造一个一次性 scratch 目录（桌面版用 tempfile，Web crate
/// 没有该依赖，手动在系统临时目录下建唯一目录）。
fn make_scratch_dir() -> Result<std::path::PathBuf, String> {
    let base = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for attempt in 0..100u32 {
        let dir = base.join(format!(
            "cc-switch-web-agy-{}-{}-{}",
            std::process::id(),
            nanos,
            attempt
        ));
        if !dir.exists() && std::fs::create_dir_all(&dir).is_ok() {
            return Ok(dir);
        }
    }
    Err("创建 Antigravity 模型发现临时目录失败".to_string())
}

fn parse_agy_models(output: &str) -> Vec<FetchedModel> {
    let mut names = BTreeMap::new();
    for line in output.lines() {
        let Some((id, name)) = line.trim().split_once('\t') else {
            continue;
        };
        let name = name.trim();
        if id.is_empty()
            || !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':'))
            || name.is_empty()
            || name.chars().any(char::is_control)
        {
            continue;
        }
        names
            .entry(id.to_string())
            .or_insert_with(|| name.to_string());
    }
    // Native settings.json stores the display name, unlike the --model flag
    // which accepts the first-column CLI alias. Persisting that alias silently
    // falls back to the runtime's default model in account-login mode.
    names
        .into_values()
        .map(|id| FetchedModel { id, owned_by: None })
        .collect()
}

/// Read the current runtime's model list. No shell and no credential values in errors.
pub async fn get_agy_models(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let api_key = helpers::optional_str_owned(args, "apiKey").filter(|key| !key.trim().is_empty());
    let base_url = helpers::optional_str_owned(args, "baseUrl").filter(|url| !url.trim().is_empty());
    // 登录态不在 settings.json 里：首次使用、只用官方登录时它可能还不存在，列模型只依赖
    // CLI 自己。文件在但坏了照样报错，免得静默略过。
    if api_key.is_none() && cc_switch_lib::agy_config::settings_path().exists() {
        cc_switch_lib::agy_config::read_live_settings()
            .map_err(|e| e.to_string())?;
    }
    let path =
        find_tool_path("agy").ok_or_else(|| "Antigravity CLI not found; install agy first".to_string())?;
    let mut command = tokio::process::Command::new(&path);
    command
        .kill_on_drop(true)
        .env_remove("GEMINI_API_KEY")
        .env_remove("GOOGLE_GEMINI_BASE_URL");
    // Dropped (and removed) after the command finishes.
    let scratch = match &api_key {
        Some(key) => {
            let dir = make_scratch_dir()?;
            let settings = dir.join("antigravity-cli").join("settings.json");
            std::fs::create_dir_all(dir.join("antigravity-cli"))
                .map_err(|e| e.to_string())?;
            std::fs::write(&settings, br#"{"modelProvider":"gemini"}"#)
                .map_err(|e| e.to_string())?;
            command
                .arg(format!("--gemini_dir={}", dir.display()))
                .current_dir(&dir)
                .env("GEMINI_API_KEY", key);
            if let Some(url) = &base_url {
                command.env("GOOGLE_GEMINI_BASE_URL", url);
            }
            Some(dir)
        }
        None => None,
    };
    command.arg("models");
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), command.output())
        .await
        .map_err(|_| "Antigravity model discovery timed out".to_string())?
        .map_err(|_| "Antigravity CLI not found; install agy first".to_string())?;
    if let Some(dir) = scratch {
        let _ = std::fs::remove_dir_all(dir);
    }
    if !output.status.success() {
        return Err("Antigravity could not list models. Check the API key and endpoint, or sign in with agy for official models.".into());
    }
    let models = parse_agy_models(&String::from_utf8_lossy(&output.stdout));
    helpers::to_value(models)
}

fn parse_opencode_models(output: &str) -> Vec<Value> {
    output
        .lines()
        .filter_map(|line| {
            let (provider_id, model_id) = line.trim().split_once('/')?;
            if provider_id.is_empty()
                || model_id.is_empty()
                || !provider_id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                || model_id
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
            {
                return None;
            }
            Some((provider_id.to_string(), model_id.to_string()))
        })
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .map(|(provider_id, model_id)| {
            json!({ "providerId": provider_id, "modelId": model_id })
        })
        .collect()
}

/// 获取 OpenCode 当前运行时可用的模型（执行 `opencode models`）。
pub async fn get_opencode_models(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // Align runtime discovery with the OpenCode config directory that
    // cc-switch already uses for live read/write (settings override included).
    let config_dir = cc_switch_lib::opencode_config::get_opencode_dir();
    let opencode_bin = find_tool_path("opencode")
        .ok_or_else(|| "OpenCode CLI not found; install opencode first".to_string())?;
    let mut command = tokio::process::Command::new(&opencode_bin);
    command
        .arg("models")
        .current_dir(&config_dir)
        .env("OPENCODE_CONFIG_DIR", config_dir.to_string_lossy().into_owned())
        .env("OPENCODE_DISABLE_PROJECT_CONFIG", "true")
        // stdin 置 null：继承来的终端会让要确认的 CLI 一直等到超时。
        .stdin(std::process::Stdio::null());
    let output = tokio::time::timeout(std::time::Duration::from_secs(20), command.output())
        .await
        .map_err(|_| "OpenCode model discovery timed out".to_string())?
        .map_err(|e| format!("Failed to run opencode: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if stderr.is_empty() { stdout } else { stderr };
        return Err(if detail.is_empty() {
            "Failed to load OpenCode models".to_string()
        } else {
            format!("Failed to load OpenCode models: {detail}")
        });
    }
    let models = parse_opencode_models(&String::from_utf8_lossy(&output.stdout));
    Ok(json!(models))
}

/// 获取供应商的可用模型列表（OpenAI 兼容的 GET /v1/models）。
pub async fn fetch_models_for_config(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let base_url = helpers::required_str(args, "baseUrl")?.to_string();
    let api_key = helpers::required_str(args, "apiKey")?.to_string();
    let is_full_url = helpers::bool_or_default(args, "isFullUrl", false);
    let models_url = helpers::optional_str_owned(args, "modelsUrl");
    let custom_user_agent = helpers::optional_str_owned(args, "customUserAgent");
    let api_format = helpers::optional_str_owned(args, "apiFormat");
    let request_headers: Option<BTreeMap<String, String>> = match helpers::optional_value(args, "requestHeaders") {
        Some(v) => Some(helpers::parse_json(v, "requestHeaders")?),
        None => None,
    };
    let include_non_chat_models = helpers::bool_or_default(args, "includeNonChatModels", false);
    // 与转发 / 检测路径共用 parse_custom_user_agent：非法 UA 静默忽略（不阻断取模型）。
    let user_agent = parse_custom_user_agent(custom_user_agent.as_deref())
        .ok()
        .flatten();
    let models = cc_switch_lib::services::model_fetch::fetch_models(
        &base_url,
        &api_key,
        is_full_url,
        models_url.as_deref(),
        user_agent,
        api_format.as_deref(),
        request_headers.as_ref(),
        include_non_chat_models,
    )
    .await?;
    helpers::to_value(models)
}

// ============================================================================
// 供应商列表 / 当前供应商（commands/provider.rs）
// ============================================================================

pub async fn get_providers(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let providers = ProviderService::list(state, app_type).map_err(|e| e.to_string())?;
    helpers::to_value(providers)
}

/// 库里读不出来的供应商（只给界面展示、删除）。
pub async fn get_unreadable_providers(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let entries = ProviderService::list_unreadable(state, app_type).map_err(|e| e.to_string())?;
    helpers::to_value(entries)
}

pub async fn get_current_provider(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let current = ProviderService::current(state, app_type).map_err(|e| e.to_string())?;
    Ok(Value::String(current))
}

pub async fn delete_provider(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let id = helpers::required_str(args, "id")?;
    ProviderService::delete(state, app_type, id).map_err(|e| e.to_string())?;
    Ok(Value::Bool(true))
}

pub async fn add_provider_to_live_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let id = helpers::required_str(args, "id")?;
    ProviderService::add_to_live_config(state, app_type, id).map_err(|e| e.to_string())?;
    Ok(Value::Bool(true))
}

pub async fn remove_provider_from_live_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let id = helpers::required_str(args, "id")?;
    ProviderService::remove_from_live_config(state, app_type, id).map_err(|e| e.to_string())?;
    Ok(Value::Bool(true))
}

pub async fn import_default_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;

    if matches!(app_type, AppType::GrokBuild) {
        // 官方登录态（live 语法合法且无自定义模型表）+ 用户手动导入：
        // 导入的正确结果是让 Grok Official 成为当前供应商，而非报错。
        if let Ok(settings) = cc_switch_lib::grok_config::read_grok_live_settings() {
            let config = settings
                .get("config")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if cc_switch_lib::grok_config::is_official_live_config(config) {
                state.db.ensure_official_seed_by_id(
                    GROKBUILD_OFFICIAL_PROVIDER_ID,
                    AppType::GrokBuild,
                )?;
                state.db.set_current_provider(&app_type, GROKBUILD_OFFICIAL_PROVIDER_ID)?;
                cc_switch_lib::settings::set_current_provider(
                    &app_type,
                    Some(GROKBUILD_OFFICIAL_PROVIDER_ID),
                )?;
                return Ok(Value::Bool(true));
            }
        }

        // Safety net: 用户主动点导入是"重新整理该表"的隐式信号，把官方入口补回来。
        // 失败只 warn，不影响导入主流程。
        if let Err(e) = state.db.ensure_official_seed_by_id(
            GROKBUILD_OFFICIAL_PROVIDER_ID,
            AppType::GrokBuild,
        ) {
            log::warn!("Failed to ensure grokbuild-official seed during import: {e}");
        }
    }

    let imported = ProviderService::import_default_config(state, app_type.clone())
        .map_err(|e| e.to_string())?;

    if imported {
        // Extract common config snippet (mirrors old startup logic in lib.rs)
        if state
            .db
            .should_auto_extract_config_snippet(&app_type)
            .map_err(|e| e.to_string())?
        {
            match ProviderService::extract_common_config_snippet(state, app_type.clone()) {
                Ok(snippet) if !snippet.is_empty() && snippet != "{}" => {
                    let _ = state.db.set_config_snippet(&app_type, Some(snippet));
                    let _ = state.db.set_config_snippet_cleared(&app_type, false);
                }
                _ => {}
            }
        }

        ProviderService::migrate_legacy_common_config_usage_if_needed(state, app_type.clone())
            .map_err(|e| e.to_string())?;
    }

    Ok(Value::Bool(imported))
}

// ============================================================================
// Claude Desktop（commands/provider.rs）
// ============================================================================

pub async fn get_claude_desktop_status(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let proxy_running = state.proxy_service.is_running().await;
    let status = claude_desktop_config::get_status(state.db.as_ref(), proxy_running)?;
    helpers::to_value(status)
}

pub async fn get_claude_desktop_default_routes(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let routes = claude_desktop_config::default_proxy_routes();
    helpers::to_value(routes)
}

fn claude_provider_models_are_claude_safe(provider: &Provider) -> bool {
    let Some(env) = provider
        .settings_config
        .get("env")
        .and_then(|value| value.as_object())
    else {
        return true;
    };

    [
        "ANTHROPIC_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
    ]
    .into_iter()
    .filter_map(|key| env.get(key).and_then(|value| value.as_str()))
    .map(str::trim)
    .filter(|value| !value.is_empty())
    .all(claude_desktop_config::is_claude_safe_model_id)
}

fn suggested_claude_desktop_routes(
    provider: &Provider,
) -> Option<HashMap<String, ClaudeDesktopModelRoute>> {
    let env = provider
        .settings_config
        .get("env")
        .and_then(|value| value.as_object())?;
    let mut routes = HashMap::new();
    let supports_1m_default = ProviderKind::declared(provider).is_none();

    fn add_route(
        routes: &mut HashMap<String, ClaudeDesktopModelRoute>,
        env: &serde_json::Map<String, serde_json::Value>,
        route_key: &str,
        env_key: &str,
        supports_1m_default: bool,
    ) {
        let Some(raw_model) = env
            .get(env_key)
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            return;
        };

        // Claude 端 env 值可能带 [1M] 后缀；Claude Desktop schema 不接受后缀，
        // 改用 supports1m 字段表达 1M 能力。在 import 边界做单向翻译。
        let marker = claude_desktop_config::ONE_M_CONTEXT_MARKER.as_bytes();
        let raw_bytes = raw_model.as_bytes();
        let has_1m_marker = raw_bytes.len() >= marker.len()
            && raw_bytes[raw_bytes.len() - marker.len()..].eq_ignore_ascii_case(marker);
        let stripped_model: &str = if has_1m_marker {
            raw_model[..raw_model.len() - marker.len()].trim_end()
        } else {
            raw_model
        };
        if stripped_model.is_empty() {
            return;
        }
        let effective_supports_1m = supports_1m_default || has_1m_marker;
        let explicit_label_override = env
            .get(&format!("{env_key}_NAME"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let label_override = explicit_label_override.clone().or_else(|| {
            (!claude_desktop_config::is_claude_safe_model_id(stripped_model))
                .then(|| stripped_model.to_string())
        });

        // 何时覆盖既有 label_override：原本为空 / 这次来的是 explicit _NAME /
        // 既有值只是 stripped_model 派生的占位（被 explicit 或更具体的值挤掉）。
        let should_overwrite = |existing: Option<&str>| {
            existing.is_none()
                || explicit_label_override.is_some()
                || existing == Some(stripped_model)
        };

        let merge_into = |existing: &mut ClaudeDesktopModelRoute| {
            let merged = existing.supports_1m.unwrap_or(false) || effective_supports_1m;
            existing.supports_1m = Some(merged);
            if should_overwrite(existing.label_override.as_deref()) {
                existing.label_override = label_override.clone();
            }
        };

        if let Some(existing) = routes
            .values_mut()
            .find(|existing| existing.model == stripped_model)
        {
            merge_into(existing);
            return;
        }

        routes
            .entry(route_key.to_string())
            .and_modify(merge_into)
            .or_insert_with(|| ClaudeDesktopModelRoute {
                model: stripped_model.to_string(),
                label_override,
                supports_1m: Some(effective_supports_1m),
            });
    }

    for spec in claude_desktop_config::DEFAULT_PROXY_ROUTES {
        add_route(
            &mut routes,
            env,
            spec.route_id,
            spec.env_key,
            supports_1m_default,
        );
    }

    // 三个 default env_key 全空时用 ANTHROPIC_MODEL 派生兜底路由。
    if routes.is_empty() {
        let primary_route = claude_desktop_config::DEFAULT_PROXY_ROUTES[0].route_id;
        add_route(
            &mut routes,
            env,
            primary_route,
            "ANTHROPIC_MODEL",
            supports_1m_default,
        );
    }

    (!routes.is_empty()).then_some(routes)
}

pub async fn import_claude_desktop_providers_from_claude(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    // 读不出来的 Claude 供应商没法转换，跳过；它在 Claude 那边原样保留。
    let claude_providers = state
        .db
        .get_provider_rows(&AppType::Claude)?
        .into_readable("从 Claude 导入 Claude Desktop 供应商");
    let existing_ids = state.db.get_provider_ids(&AppType::ClaudeDesktop)?;

    let mut imported = 0usize;
    for provider in claude_providers.values() {
        if existing_ids.contains(&provider.id) {
            continue;
        }

        let mut desktop_provider = provider.clone();
        desktop_provider.in_failover_queue = false;
        let meta = desktop_provider.meta.get_or_insert_with(Default::default);

        if claude_desktop_config::is_compatible_direct_provider(provider)
            && claude_provider_models_are_claude_safe(provider)
        {
            meta.claude_desktop_mode = Some(ClaudeDesktopMode::Direct);
        } else if let Some(routes) = suggested_claude_desktop_routes(provider) {
            meta.claude_desktop_mode = Some(ClaudeDesktopMode::Proxy);
            meta.claude_desktop_model_routes = routes;
        } else {
            continue;
        }

        state
            .db
            .save_provider(&AppType::ClaudeDesktop, &desktop_provider)?;
        imported += 1;
    }

    // Safety net: 用户可能手动删除过 claude-desktop-official seed。
    // 失败只 warn，不影响 imported 主流程；imported 计数语义保持纯净。
    if let Err(e) = state.db.ensure_official_seed_by_id(
        CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID,
        AppType::ClaudeDesktop,
    ) {
        log::warn!("Failed to ensure claude-desktop-official seed during import: {e}");
    }

    Ok(json!(imported))
}

pub async fn ensure_claude_desktop_official_provider(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let ensured = state.db.ensure_official_seed_by_id(
        CLAUDE_DESKTOP_OFFICIAL_PROVIDER_ID,
        AppType::ClaudeDesktop,
    )?;
    Ok(Value::Bool(ensured))
}

pub async fn ensure_grokbuild_official_provider(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let ensured = state
        .db
        .ensure_official_seed_by_id(GROKBUILD_OFFICIAL_PROVIDER_ID, AppType::GrokBuild)?;
    Ok(Value::Bool(ensured))
}

// ============================================================================
// 用量查询（commands/provider.rs）
// ============================================================================

/// Resolve `(base_url, api_key)` for native usage queries, delegating to the
/// per-app resolver on `Provider`. Missing provider → empty credentials.
fn resolve_native_credentials(app_type: &AppType, provider: Option<&Provider>) -> (String, String) {
    provider
        .map(|p| p.resolve_usage_credentials(app_type))
        .unwrap_or_default()
}

fn resolve_coding_plan_credentials(
    app_type: &AppType,
    provider: Option<&Provider>,
    usage_script: Option<&cc_switch_lib::provider::UsageScript>,
) -> (String, String) {
    let is_zenmux = usage_script
        .and_then(|s| s.coding_plan_provider.as_deref())
        .map(|provider| provider.eq_ignore_ascii_case("zenmux"))
        .unwrap_or(false);

    if !is_zenmux {
        return resolve_native_credentials(app_type, provider);
    }

    let script_base_url = usage_script
        .and_then(|s| s.base_url.as_deref())
        .unwrap_or("")
        .trim_end_matches('/')
        .to_string();
    let script_api_key = usage_script
        .and_then(|s| s.api_key.as_deref())
        .unwrap_or("")
        .to_string();

    if !script_base_url.is_empty() && !script_api_key.is_empty() {
        return (script_base_url, script_api_key);
    }

    let native = resolve_native_credentials(app_type, provider);
    if !native.0.is_empty() && !native.1.is_empty() {
        native
    } else {
        (script_base_url, script_api_key)
    }
}

async fn query_provider_usage_inner(
    state: &AppState,
    managers: &Arc<Managers>,
    app_type: AppType,
    provider_id: &str,
) -> Result<UsageResult, String> {
    // 从数据库读取供应商信息，检查特殊模板类型
    let rows = state
        .db
        .get_provider_rows(&app_type)
        .map_err(|e| format!("Failed to get providers: {e}"))?;
    let provider = rows
        .get(provider_id)
        .map_err(|e| format!("Failed to get providers: {e}"))?;
    let usage_script = provider
        .and_then(|p| p.meta.as_ref())
        .and_then(|m| m.usage_script.as_ref());
    let template_type = usage_script
        .and_then(|s| s.template_type.as_deref())
        .unwrap_or("");

    // ── GitHub Copilot 专用路径 ──
    // 新建的 Copilot 反代卡不存用量配置（入口已隐藏），按卡认。
    let copilot_proxy =
        app_type != AppType::Copilot && provider.is_some_and(|p| p.is_github_copilot());
    if template_type == TEMPLATE_TYPE_GITHUB_COPILOT || copilot_proxy {
        let copilot_account_id = provider
            .and_then(|p| p.meta.as_ref())
            .and_then(|m| m.managed_account_id_for(TEMPLATE_TYPE_GITHUB_COPILOT));

        let auth_manager = managers.copilot_auth.read().await;
        let usage = match copilot_account_id.as_deref() {
            Some(account_id) => auth_manager
                .fetch_usage_for_account(account_id)
                .await
                .map_err(|e| format!("Failed to fetch Copilot usage: {e}"))?,
            None => auth_manager
                .fetch_usage()
                .await
                .map_err(|e| format!("Failed to fetch Copilot usage: {e}"))?,
        };
        let premium = &usage.quota_snapshots.premium_interactions;
        let used = premium.entitlement - premium.remaining;

        return Ok(UsageResult {
            success: true,
            data: Some(vec![UsageData {
                plan_name: Some(usage.copilot_plan),
                remaining: Some(premium.remaining as f64),
                total: Some(premium.entitlement as f64),
                used: Some(used as f64),
                unit: Some(COPILOT_UNIT_PREMIUM.to_string()),
                is_valid: Some(true),
                invalid_message: None,
                extra: Some(format!("Reset: {}", usage.quota_reset_date)),
            }]),
            error: None,
        });
    }

    // ── Coding Plan 专用路径 ──
    if template_type == TEMPLATE_TYPE_TOKEN_PLAN {
        let (base_url, api_key) =
            resolve_coding_plan_credentials(&app_type, provider, usage_script);

        let access_key_id = usage_script.and_then(|s| s.access_key_id.clone());
        let secret_access_key = usage_script.and_then(|s| s.secret_access_key.clone());
        let coding_plan_provider = usage_script.and_then(|s| s.coding_plan_provider.clone());
        let team_organization_id = usage_script.and_then(|s| s.team_organization_id.clone());
        let team_project_id = usage_script.and_then(|s| s.team_project_id.clone());

        // 注：桌面版用 `coding_plan::query_coding_plan`（pub(crate)），在智谱
        // 「无套餐」时改查账户余额；Web crate 复用不了该内部接口（余额查询
        // `balance::query_zhipu_balance` 同为 pub(crate)），故这里用公开的
        // `get_coding_plan_quota` 直接透出结果。
        let quota = cc_switch_lib::services::coding_plan::get_coding_plan_quota(
            &base_url,
            &api_key,
            access_key_id.as_deref(),
            secret_access_key.as_deref(),
            coding_plan_provider.as_deref(),
            team_organization_id.as_deref(),
            team_project_id.as_deref(),
        )
        .await
        .map_err(|e| format!("Failed to query coding plan: {e}"))?;

        if !quota.success {
            return Ok(UsageResult {
                success: false,
                data: None,
                error: quota.error,
            });
        }

        // ZenMux 的 tier 携带 USD 额度信息，需要编码为 JSON extra
        let has_usd = quota
            .tiers
            .first()
            .map(|t| t.used_value_usd.is_some())
            .unwrap_or(false);
        let plan_label = quota
            .credential_message
            .as_deref()
            .and_then(|msg| msg.split(' ').next())
            .map(|tier| format!("ZenMux·{}", tier.to_uppercase()));
        let mut first_tier = true;

        let data: Vec<UsageData> = quota
            .tiers
            .iter()
            .map(|tier| {
                let total = 100.0;
                let used = tier.utilization;
                let remaining = total - used;
                let extra = if has_usd {
                    let mut extra_json = json!({
                        "resetsAt": tier.resets_at,
                    });
                    if let Some(v) = tier.used_value_usd {
                        extra_json["usedValueUsd"] = json!(v);
                    }
                    if let Some(v) = tier.max_value_usd {
                        extra_json["maxValueUsd"] = json!(v);
                    }
                    if first_tier {
                        if let Some(ref label) = plan_label {
                            extra_json["planLabel"] = json!(label);
                        }
                        first_tier = false;
                    }
                    Some(extra_json.to_string())
                } else {
                    tier.resets_at.clone()
                };
                UsageData {
                    plan_name: Some(tier.name.clone()),
                    remaining: Some(remaining),
                    total: Some(total),
                    used: Some(used),
                    unit: Some("%".to_string()),
                    is_valid: Some(true),
                    invalid_message: None,
                    extra,
                }
            })
            .collect();

        return Ok(UsageResult {
            success: true,
            data: if data.is_empty() { None } else { Some(data) },
            error: None,
        });
    }

    // ── 官方余额查询路径 ──
    if template_type == TEMPLATE_TYPE_BALANCE {
        // 按 app 区分的凭据存储格式提取 Base URL 与 API Key
        let (base_url, api_key) = resolve_native_credentials(&app_type, provider);

        return cc_switch_lib::services::balance::get_balance(&base_url, &api_key)
            .await
            .map_err(|e| format!("Failed to query balance: {e}"));
    }

    // ── 官方订阅额度查询路径 ──
    if template_type == TEMPLATE_TYPE_OFFICIAL_SUBSCRIPTION {
        if !usage_script.map(|s| s.enabled).unwrap_or(false) {
            return Ok(UsageResult {
                success: false,
                data: None,
                error: Some("Usage query is disabled".to_string()),
            });
        }

        // xAI OAuth 托管供应商的额度属绑定的 SuperGrok 账号。桌面版按 token 查
        // grok.com 账单端点（`subscription_grok::query_grok_quota_with_plan`，
        // pub(crate)），Web crate 无法复用该内部 HTTP 客户端路径，此子路径明确报错；
        // Grok Build 官方卡走 Grok CLI 凭据的公开查询（失去授权中心账号兜底）。
        if provider.is_some_and(|p| p.is_xai_oauth()) {
            return Err("Web 模式暂不支持查询 xAI OAuth 托管账号的订阅额度".to_string());
        }
        let tool = if matches!(app_type, AppType::GrokBuild) {
            "grokbuild"
        } else {
            app_type.as_str()
        };
        let quota = cc_switch_lib::services::subscription::get_subscription_quota(tool)
            .await
            .map_err(|e| format!("Failed to query subscription quota: {e}"))?;

        if !quota.success {
            return Ok(UsageResult {
                success: false,
                data: None,
                error: quota.error.or(quota.credential_message),
            });
        }

        let data: Vec<UsageData> = quota
            .tiers
            .iter()
            .map(|tier| UsageData {
                plan_name: Some(tier.name.clone()),
                remaining: Some(100.0 - tier.utilization),
                total: Some(100.0),
                used: Some(tier.utilization),
                unit: Some("%".to_string()),
                is_valid: Some(true),
                invalid_message: None,
                extra: tier.resets_at.clone(),
            })
            .collect();

        return Ok(UsageResult {
            success: true,
            data: if data.is_empty() { None } else { Some(data) },
            error: None,
        });
    }

    // ── 通用 JS 脚本路径 ──
    Ok(ProviderService::query_usage(state, app_type, provider_id).await?)
}

#[allow(non_snake_case)]
pub async fn queryProviderUsage(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    let inner =
        query_provider_usage_inner(state, managers, app_type.clone(), provider_id).await;
    match inner {
        Ok(snapshot) => {
            state
                .usage_cache
                .put_script(app_type, provider_id.to_string(), snapshot.clone());
            helpers::to_value(snapshot)
        }
        Err(err) => Err(err),
    }
}

#[allow(non_snake_case)]
pub async fn testUsageScript(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    let script_code = helpers::required_str(args, "scriptCode")?;
    let timeout = helpers::u64_or_default(args, "timeout").unwrap_or(10);
    let api_key = helpers::optional_str_owned(args, "apiKey");
    let base_url = helpers::optional_str_owned(args, "baseUrl");
    let access_token = helpers::optional_str_owned(args, "accessToken");
    let user_id = helpers::optional_str_owned(args, "userId");
    let template_type = helpers::optional_str_owned(args, "templateType");
    let result = ProviderService::test_usage_script(
        state,
        app_type,
        provider_id,
        script_code,
        timeout,
        api_key.as_deref(),
        base_url.as_deref(),
        access_token.as_deref(),
        user_id.as_deref(),
        template_type.as_deref(),
    )
    .await?;
    helpers::to_value(result)
}

// ============================================================================
// live 设置 / 端点测速 / 自定义端点（commands/provider.rs）
// ============================================================================

pub async fn read_live_provider_settings(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let settings = ProviderService::read_live_settings(app_type)?;
    helpers::to_value(settings)
}

pub async fn test_api_endpoints(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let urls: Vec<String> = helpers::parse_json(helpers::required_value(args, "urls")?, "urls")?;
    let timeout_secs = helpers::u64_or_default(args, "timeoutSecs");
    let results = SpeedtestService::test_endpoints(urls, timeout_secs)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(results)
}

pub async fn get_custom_endpoints(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    let endpoints = ProviderService::get_custom_endpoints(state, app_type, provider_id)
        .map_err(|e| e.to_string())?;
    helpers::to_value(endpoints)
}

pub async fn add_custom_endpoint(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    let url = helpers::required_str(args, "url")?;
    ProviderService::add_custom_endpoint(state, app_type, provider_id, url.to_string())
        .map_err(|e| e.to_string())?;
    helpers::ok()
}

pub async fn remove_custom_endpoint(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    let url = helpers::required_str(args, "url")?;
    ProviderService::remove_custom_endpoint(state, app_type, provider_id, url.to_string())
        .map_err(|e| e.to_string())?;
    helpers::ok()
}

// ============================================================================
// 统一供应商（Universal Provider）（commands/provider.rs）
// ============================================================================

pub async fn get_universal_providers(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let providers = ProviderService::list_universal(state).map_err(|e| e.to_string())?;
    helpers::to_value(providers)
}

pub async fn upsert_universal_provider(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider: UniversalProvider = helpers::parse_json(
        helpers::required_value(args, "provider")?,
        "universal provider",
    )?;
    let _serial = UNIVERSAL_LOCK.lock().await;
    let result = ProviderService::upsert_universal(state, provider).map_err(|e| e.to_string())?;
    Ok(Value::Bool(result))
}

pub async fn delete_universal_provider(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?;
    let _serial = UNIVERSAL_LOCK.lock().await;
    let result = ProviderService::delete_universal(state, id).map_err(|e| e.to_string())?;
    Ok(Value::Bool(result))
}

pub async fn sync_universal_provider(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?;
    let _serial = UNIVERSAL_LOCK.lock().await;
    let result = ProviderService::sync_universal_to_apps(state, id).map_err(|e| e.to_string())?;
    Ok(Value::Bool(result))
}

// ============================================================================
// OpenCode（commands/provider.rs）
// ============================================================================

pub async fn import_opencode_providers_from_live(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let count =
        cc_switch_lib::services::provider::import_opencode_providers_from_live(state)
            .map_err(|e| e.to_string())?;
    Ok(json!(count))
}

pub async fn get_opencode_live_provider_ids(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let providers = cc_switch_lib::opencode_config::get_providers().map_err(|e| e.to_string())?;
    let ids: Vec<String> = providers.keys().cloned().collect();
    Ok(json!(ids))
}

/// OpenCode 顶层 `model`（`<provider>/<model>`）
pub async fn get_opencode_default_model(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let model = cc_switch_lib::opencode_config::get_default_model().map_err(|e| e.to_string())?;
    Ok(json!(model))
}

pub async fn set_opencode_default_model(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let model = helpers::required_str(args, "model")?;
    cc_switch_lib::opencode_config::set_default_model(model).map_err(|e| e.to_string())?;
    helpers::ok()
}

// ============================================================================
// 连通性检查（commands/stream_check.rs）
// ============================================================================

/// 连通性检查（单个供应商）
pub async fn stream_check_provider(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type: AppType = AppType::from_str(helpers::required_str(args, "appType")?)
        .map_err(|e| e.to_string())?;
    let provider_id = helpers::required_str(args, "providerId")?;
    let rows = state.db.get_provider_rows(&app_type)?;
    let provider = rows
        .get(provider_id)?
        .ok_or_else(|| AppError::Message(format!("供应商 {provider_id} 不存在")))?;

    // Copilot 端点是动态的（随 OAuth token 解析），需预先取出 host 再探测；
    // 其余供应商传 None，由服务层从 settings_config 提取 base_url。无需鉴权。
    let is_full_url = provider
        .meta
        .as_ref()
        .and_then(|meta| meta.is_full_url)
        .unwrap_or(false);
    let base_url_override = if provider.is_github_copilot() && !is_full_url {
        let auth_manager = managers.copilot_auth.read().await;
        let account_id = provider
            .meta
            .as_ref()
            .and_then(|meta| meta.managed_account_id_for("github_copilot"));
        let endpoint = match account_id.as_deref() {
            Some(id) => auth_manager.get_api_endpoint(id).await,
            None => auth_manager.get_default_api_endpoint().await,
        };
        Some(endpoint)
    } else {
        None
    };
    let result = StreamCheckService::check_with_retry(
        &app_type,
        provider,
        &StreamCheckConfig::default(),
        base_url_override,
    )
    .await?;
    helpers::to_value(result)
}

// ============================================================================
// OMO（commands/omo.rs）
// ============================================================================

pub async fn read_omo_local_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let data = OmoService::read_local_file(&STANDARD).map_err(|e| e.to_string())?;
    helpers::to_value(data)
}

pub async fn get_current_omo_provider_id(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let provider = state
        .db
        .get_current_omo_provider(&AppType::OpenCode, "omo")
        .map_err(|e| e.to_string())?;
    Ok(json!(provider.map(|p| p.id).unwrap_or_default()))
}

pub async fn read_omo_slim_local_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let data = OmoService::read_local_file(&SLIM).map_err(|e| e.to_string())?;
    helpers::to_value(data)
}

pub async fn get_current_omo_slim_provider_id(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let provider = state
        .db
        .get_current_omo_provider(&AppType::OpenCode, "omo-slim")
        .map_err(|e| e.to_string())?;
    Ok(json!(provider.map(|p| p.id).unwrap_or_default()))
}

pub async fn disable_current_omo(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    OmoService::disable_current(state, &STANDARD).map_err(|e| e.to_string())?;
    helpers::ok()
}

pub async fn disable_current_omo_slim(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    OmoService::disable_current(state, &SLIM).map_err(|e| e.to_string())?;
    helpers::ok()
}

// ============================================================================
// 供应商编辑 / 切换（commands/provider.rs）
// ============================================================================

pub async fn add_provider(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let provider: Provider = helpers::parse_provider(args)?;
    let add_to_live = helpers::bool_or_default(args, "addToLive", true);
    let editor_save: Option<EditorSave> = match helpers::optional_value(args, "editorSave") {
        Some(v) => Some(helpers::parse_json(v, "editorSave")?),
        None => None,
    };
    let result = if app_type == AppType::Agy && add_to_live {
        agy_direct::save_from_editor(state, &managers.agy_account, provider, editor_save)
            .map_err(|e| e.to_string())?
    } else {
        ProviderService::add_from_editor(state, app_type, provider, add_to_live, editor_save)
            .map_err(|e| e.to_string())?
    };
    Ok(Value::Bool(result))
}

pub async fn update_provider(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let provider: Provider = helpers::parse_provider(args)?;
    let original_id = helpers::optional_str_owned(args, "originalId");
    let editor_save: Option<EditorSave> = match helpers::optional_value(args, "editorSave") {
        Some(v) => Some(helpers::parse_json(v, "editorSave")?),
        None => None,
    };
    let result = if app_type == AppType::Agy
        && original_id.as_ref().is_none_or(|id| id == &provider.id)
    {
        agy_direct::save_from_editor(state, &managers.agy_account, provider, editor_save)
            .map_err(|e| e.to_string())?
    } else {
        ProviderService::update_from_editor(
            state,
            app_type,
            original_id.as_deref(),
            provider,
            editor_save,
        )
        .map_err(|e| e.to_string())?
    };
    Ok(Value::Bool(result))
}

/// 供应商编辑器底部 JSON 的显示内容：切到这个供应商之后配置文件会是什么样。
pub async fn get_provider_editor_view(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let settings_config = helpers::required_value(args, "settingsConfig")?.clone();
    let category = helpers::optional_str_owned(args, "category");
    let provider_id = helpers::optional_str_owned(args, "providerId");
    let meta: Option<ProviderMeta> = match helpers::optional_value(args, "meta") {
        Some(v) => Some(helpers::parse_json(v, "meta")?),
        None => None,
    };
    let category = ProviderService::editor_category(
        state,
        &app_type,
        provider_id.as_deref(),
        category,
    )?;
    let view = ProviderService::editor_view_with_meta(
        state,
        app_type,
        &settings_config,
        category.as_deref(),
        provider_id.as_deref(),
        meta.as_ref(),
    )
    .map_err(|e| e.to_string())?;
    helpers::to_value(view)
}

/// Codex：切换前后各看一次新会话落在哪组，跨组时提示（新版 Codex 会锁住另一组）。
fn switch_provider_internal(
    state: &AppState,
    app_type: AppType,
    id: &str,
) -> Result<SwitchResult, String> {
    let codex_bucket_before = matches!(app_type, AppType::Codex)
        .then(cc_switch_lib::codex_history_migration::codex_live_history_bucket)
        .flatten();
    let mut result =
        ProviderService::switch(state, app_type.clone(), id).map_err(|e| e.to_string())?;
    if matches!(app_type, AppType::Codex) {
        result.codex_history_split =
            cc_switch_lib::codex_history_migration::codex_history_split_hint(
                codex_bucket_before.as_deref(),
            );
    }
    Ok(result)
}

pub async fn switch_provider(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let id = helpers::required_str(args, "id")?;
    let result = if app_type == AppType::Agy {
        agy_direct::switch_with_login(state, &managers.agy_account, id)
            .map_err(|e| e.to_string())?
    } else {
        switch_provider_internal(state, app_type, id)?
    };
    helpers::to_value(result)
}

/// 排序就是故障转移队列的优先级：整段串行；聚合名单发布失败时报错
/// （排序已经存下），再拖一次就会重试发布。
pub async fn update_providers_sort_order(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::parse_app_type(args)?;
    let updates: Vec<ProviderSortUpdate> = helpers::parse_json(
        helpers::required_value(args, "updates")?,
        "updates",
    )?;
    let _serial = SORT_ORDER_LOCK.lock().await;
    let changed = ProviderService::update_sort_order(state, app_type.clone(), updates)
        .map_err(|e| e.to_string())?;
    let synced = cc_switch_lib::mode::controller::sync_stack_order(state, &app_type).await;
    synced.map_err(|error| {
        format!("排序已保存，但聚合模型顺序没能更新: {error} (Sort order saved, but the aggregated model order could not be updated)")
    })?;
    Ok(Value::Bool(changed))
}
