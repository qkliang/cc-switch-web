//! mcp 领域路由（由 src-tauri/src/commands/mcp.rs 对应命令移植）。

use super::helpers;
use crate::Managers;
use cc_switch_lib::services::mcp_connectivity;
use cc_switch_lib::services::McpService;
use cc_switch_lib::store::AppState;
use serde_json::Value;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

/// Start a bounded, one-shot batch only while the MCP page is mounted.
///
/// Web 模式没有 IPC Channel：同步执行检查并一次性返回结果数组；前端
/// tauri-mock 的 Channel 兼容层会把数组逐条推给 `channel.onmessage`。
pub async fn start_mcp_connectivity_checks(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let ids_value = helpers::required_value(args, "serverIds")?;
    let server_ids: Vec<String> = helpers::parse_json(ids_value, "serverIds")?;
    let servers: Vec<cc_switch_lib::app_config::McpServer> = McpService::get_all_servers(state)
        .map_err(|e| e.to_string())?
        .into_iter()
        // Use the page's enabled selection: app toggles update it optimistically,
        // so the database's enablement flags can still lag behind the UI.
        .filter(|(id, _)| server_ids.contains(id))
        .map(|(_, server)| server)
        .collect();

    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(mcp_connectivity::MAX_CONCURRENT_CHECKS));
    let mut handles = Vec::with_capacity(servers.len());
    for server in servers {
        let permit = match semaphore.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => break,
        };
        handles.push(tokio::spawn(async move {
            let _permit = permit;
            mcp_connectivity::ConnectivityResult {
                server_id: server.id.clone(),
                status: mcp_connectivity::check_server(
                    server.server,
                    mcp_connectivity::CHECK_TIMEOUT,
                )
                .await,
            }
        }));
    }
    let mut results = Vec::with_capacity(handles.len());
    for handle in handles {
        if let Ok(result) = handle.await {
            results.push(result);
        }
    }
    helpers::to_value(results)
}

pub async fn cancel_mcp_connectivity_checks(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let batch_id = helpers::required_str(args, "batchId")?;
    mcp_connectivity::cancel_checks(batch_id);
    helpers::ok()
}

/// 获取所有 MCP 服务器（统一结构）
pub async fn get_mcp_servers(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let servers = McpService::get_all_servers(state).map_err(|e| e.to_string())?;
    helpers::to_value(servers)
}

/// 库里读不出来的 MCP 服务器（只给界面展示、删除）。
pub async fn get_unreadable_mcp_servers(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let entries = McpService::list_unreadable(state).map_err(|e| e.to_string())?;
    helpers::to_value(entries)
}

pub async fn upsert_mcp_server(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let server = helpers::parse_mcp_server(args)?;
    McpService::upsert_server(state, server).map_err(|e| e.to_string())?;
    helpers::ok()
}

pub async fn delete_mcp_server(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?;
    let deleted = McpService::delete_server(state, id).map_err(|e| e.to_string())?;
    Ok(Value::Bool(deleted))
}

/// 切换 MCP 服务器在指定应用的启用状态
pub async fn toggle_mcp_app(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let server_id = helpers::required_str(args, "serverId")?.to_string();
    let app_ty = helpers::parse_app_type(args)?;
    let enabled = helpers::bool_or_default(args, "enabled", false);
    McpService::toggle_app_locked(state, &server_id, app_ty, enabled)
        .await
        .map_err(|e| e.to_string())?;
    helpers::ok()
}

/// 从所有应用导入 MCP 服务器（复用已有的导入逻辑）
pub async fn import_mcp_from_apps(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let count = McpService::import_from_all_apps(state).map_err(|e| e.to_string())?;
    Ok(serde_json::json!(count))
}

/// 按数据库里的开关把 MCP 重新写进各应用的 live 配置，逐应用返回结果。
///
/// `apps` 缺省或为空时同步全部受管应用。桌面版在写每个应用前会先拿该应用的
/// 切换锁（与切换供应商互斥），但 `ProxyService::lock_switch_for_app` 是
/// `pub(crate)`，Web 端拿不到；Web 模式下直接重同步。
pub async fn resync_mcp_to_apps(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let apps: Option<Vec<String>> = match helpers::optional_value(args, "apps") {
        Some(value) => Some(helpers::parse_json(value, "apps")?),
        None => None,
    };
    let targets = McpService::resync_targets(apps.as_deref()).map_err(|e| e.to_string())?;
    let mut outcomes = Vec::with_capacity(targets.len());
    for app in targets {
        outcomes.push(McpService::resync_app(state, &app));
    }
    helpers::to_value(outcomes)
}
