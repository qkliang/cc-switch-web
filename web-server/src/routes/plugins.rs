//! plugins 领域路由（由 src-tauri/src/commands/plugin_manager.rs 与 plugin.rs 移植）。
//!
//! 插件管理命令每条会起一次 CLI 子进程，放到阻塞线程池里跑，不占 async 运行时。

use super::helpers;
use crate::Managers;
use cc_switch_lib::services::plugin_manager::{self, PluginApp};
use cc_switch_lib::store::AppState;
use serde_json::Value;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

async fn blocking<T, F>(f: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("Plugin task failed: {e}"))?
}

/// 解析前端传来的应用 id（`PluginApp`，小写序列化名）。
fn parse_app(args: Option<&Value>) -> Result<PluginApp, String> {
    let v = helpers::required_value(args, "app")?;
    helpers::parse_json(v, "plugin app")
}

// ───────────────────────── Claude 插件配置（plugin.rs） ─────────────────────────

/// Claude 插件：写入/清除固定配置
pub async fn apply_claude_plugin_config(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let official = helpers::bool_or_default(args, "official", false);
    let changed = if official {
        cc_switch_lib::claude_plugin::clear_claude_config()
    } else {
        cc_switch_lib::claude_plugin::write_claude_config()
    }
    .map_err(|e| e.to_string())?;
    helpers::to_value(changed)
}

/// Claude Code：跳过初次安装确认（写入 ~/.claude.json 的 hasCompletedOnboarding=true）
pub async fn apply_claude_onboarding_skip(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let changed =
        cc_switch_lib::claude_mcp::set_has_completed_onboarding().map_err(|e| e.to_string())?;
    helpers::to_value(changed)
}

/// Claude Code：恢复初次安装确认（删除 ~/.claude.json 的 hasCompletedOnboarding 字段）
pub async fn clear_claude_onboarding_skip(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let changed =
        cc_switch_lib::claude_mcp::clear_has_completed_onboarding().map_err(|e| e.to_string())?;
    helpers::to_value(changed)
}

// ───────────────────────── 插件管理（plugin_manager.rs） ─────────────────────────

pub async fn list_installed_plugins(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    helpers::to_value(blocking(move || plugin_manager::list_installed(app)).await?)
}

pub async fn list_plugin_catalog(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    helpers::to_value(blocking(move || plugin_manager::list_catalog(app)).await?)
}

pub async fn list_plugin_marketplaces(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    helpers::to_value(blocking(move || plugin_manager::list_marketplaces(app)).await?)
}

pub async fn install_plugin(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    let id = helpers::required_str(args, "id")?.to_string();
    helpers::to_value(blocking(move || plugin_manager::install_plugin(app, &id)).await?)
}

pub async fn uninstall_plugin(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    let id = helpers::required_str(args, "id")?.to_string();
    let db = state.db.clone();
    helpers::to_value(blocking(move || plugin_manager::uninstall_plugin(&db, app, &id)).await?)
}

pub async fn set_plugin_enabled(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    let id = helpers::required_str(args, "id")?.to_string();
    let enabled = helpers::optional_bool(args, "enabled")
        .ok_or_else(|| "Missing required argument: enabled".to_string())?;
    let db = state.db.clone();
    helpers::to_value(
        blocking(move || plugin_manager::set_plugin_enabled(&db, app, &id, enabled)).await?,
    )
}

pub async fn update_plugin(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    let id = helpers::required_str(args, "id")?.to_string();
    let db = state.db.clone();
    helpers::to_value(blocking(move || plugin_manager::update_plugin(&db, app, &id)).await?)
}

pub async fn add_plugin_marketplace(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    let source = helpers::required_str(args, "source")?.to_string();
    helpers::to_value(blocking(move || plugin_manager::add_marketplace(app, &source)).await?)
}

pub async fn remove_plugin_marketplace(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    let name = helpers::required_str(args, "name")?.to_string();
    helpers::to_value(blocking(move || plugin_manager::remove_marketplace(app, &name)).await?)
}

pub async fn refresh_plugin_marketplaces(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = parse_app(args)?;
    helpers::to_value(blocking(move || plugin_manager::refresh_marketplaces(app)).await?)
}
