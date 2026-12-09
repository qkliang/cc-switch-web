//! sync 领域路由（由 src-tauri/src/commands/webdav_sync.rs / s3_sync.rs 移植）。
//!
//! 桌面版的命令逻辑集中在 `commands::sync_support`（desktop-only）里，通过
//! `SyncBackend` trait 复用；Web 服务器无法访问该模块，这里按后端展开同样的
//! 流程：测试连接 / 上传 / 下载（下载含同锁后置同步）/ 保存 / 清除 / 远端信息。
//! lib 内部的 `sync_protocol::sync_mutex` 与 `AutoSyncSuppressionGuard` 均为
//! pub(crate)，无法直接复用，Web 模式改用本文件的全局同步锁串行化同步与
//! 导入/恢复操作（backup.rs 共用）。

use super::backup::{post_sync_warning_from_result, run_post_import_sync};
use super::helpers;
use crate::Managers;
use cc_switch_lib::settings::{S3SyncSettings, WebDavSyncSettings};
use cc_switch_lib::store::AppState;
use cc_switch_lib::AppError;
use serde_json::{json, Value};
use std::future::Future;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

/// 与桌面版 `services::sync_protocol::sync_mutex` 对应的 Web 模式全局同步锁。
pub(crate) fn sync_mutex() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));
    &LOCK
}

async fn with_sync_lock<T, F>(operation: F) -> Result<T, AppError>
where
    F: Future<Output = Result<T, AppError>>,
{
    let _guard = sync_mutex().lock().await;
    operation.await
}

fn localized_error([key, zh, en]: [&'static str; 3]) -> String {
    AppError::localized(key, zh, en).to_string()
}

// ─── S3 ──────────────────────────────────────────────────────

const S3_NOT_CONFIGURED: [&'static str; 3] = [
    "s3.sync.not_configured",
    "未配置 S3 同步",
    "S3 sync is not configured.",
];
const S3_DISABLED: [&'static str; 3] =
    ["s3.sync.disabled", "S3 同步未启用", "S3 sync is disabled."];

fn require_s3_settings() -> Result<S3SyncSettings, String> {
    let settings = cc_switch_lib::settings::get_s3_sync_settings()
        .ok_or_else(|| localized_error(S3_NOT_CONFIGURED))?;
    if !settings.enabled {
        return Err(localized_error(S3_DISABLED));
    }
    Ok(settings)
}

fn parse_s3_settings(args: Option<&Value>) -> Result<S3SyncSettings, String> {
    helpers::parse_json(helpers::required_value(args, "settings")?, "settings")
}

/// 上传/下载失败时把错误写入该后端的同步状态（不覆盖凭据）。
fn persist_s3_sync_error(settings: &mut S3SyncSettings, error: &AppError) {
    settings.status.last_error = Some(error.to_string());
    settings.status.last_error_source = Some("manual".to_string());
    let _ = cc_switch_lib::settings::update_s3_sync_status(settings.status.clone());
}

pub async fn s3_test_connection(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let mut incoming = parse_s3_settings(args)?;
    // 前端未重新输入密钥时该字段为空，回填已保存的密钥再测试。
    let preserve_empty = helpers::optional_bool(args, "preserveEmptyPassword").unwrap_or(true);
    if preserve_empty && incoming.secret_access_key.is_empty() {
        if let Some(existing) = cc_switch_lib::settings::get_s3_sync_settings() {
            incoming.secret_access_key = existing.secret_access_key;
        }
    }

    cc_switch_lib::services::s3_sync::check_connection(&incoming)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "success": true,
        "message": "S3 connection ok"
    }))
}

pub async fn s3_sync_upload(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let allow_plaintext_overwrite =
        helpers::bool_or_default(args, "allowPlaintextOverwrite", false);
    let db = state.db.clone();
    let mut settings = require_s3_settings()?;

    let result = with_sync_lock(cc_switch_lib::services::s3_sync::upload(
        &db,
        &mut settings,
        allow_plaintext_overwrite,
    ))
    .await;
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            persist_s3_sync_error(&mut settings, &error);
            Err(error.to_string())
        }
    }
}

pub async fn s3_sync_download(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let app_state_for_sync = state.clone();
    let mut settings = require_s3_settings()?;

    // 后置 live 配置刷新与下载在同一把全局同步锁内执行（与桌面版
    // run_download_with_lock 一致）：否则另一个 WebDAV/S3 恢复可能在
    // 数据库已替换但 live 文件尚未投影完成时启动。
    let sync_result = with_sync_lock(async {
        let result = cc_switch_lib::services::s3_sync::download(&db, &mut settings).await?;
        let post_sync_result =
            tokio::task::spawn_blocking(move || run_post_import_sync(&app_state_for_sync))
                .await
                .map_err(|e| e.to_string());
        Ok((result, post_sync_result))
    })
    .await;

    let (mut result, post_sync_result) = match sync_result {
        Ok(pair) => pair,
        Err(error) => {
            persist_s3_sync_error(&mut settings, &error);
            return Err(error.to_string());
        }
    };

    // 后置同步是尽力而为：快照恢复本身已成功。
    let warning = post_sync_warning_from_result(post_sync_result.flatten());
    if let Some(message) = warning.as_ref() {
        log::warn!("[S3] post-download sync warning: {message}");
    }
    if let (Some(message), Some(obj)) = (warning, result.as_object_mut()) {
        obj.insert("warning".to_string(), Value::String(message));
    }

    Ok(result)
}

pub async fn s3_sync_save_settings(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let password_touched = helpers::optional_bool(args, "passwordTouched").unwrap_or(false);
    let mut existing = cc_switch_lib::settings::get_s3_sync_settings();
    // status 由服务端维护，不被前端提交的值覆盖。
    let existing_status = existing.as_ref().map(|s| s.status.clone());

    let mut sync_settings = parse_s3_settings(args)?;
    // 用户未改动密钥时前端发空值，保留服务端已存的密钥。
    if let Some(existing_settings) = existing.as_mut() {
        if !password_touched && sync_settings.secret_access_key.is_empty() {
            sync_settings.secret_access_key =
                std::mem::take(&mut existing_settings.secret_access_key);
        }
    }
    if let Some(status) = existing_status {
        sync_settings.status = status;
    }

    sync_settings.normalize();
    sync_settings.validate().map_err(|e| e.to_string())?;
    cc_switch_lib::settings::set_s3_sync_settings(Some(sync_settings))
        .map_err(|e| e.to_string())?;
    Ok(json!({ "success": true }))
}

/// Forget the saved config (connection, credentials, remote root, status) on
/// this device. Remote snapshots are left untouched.
pub async fn s3_sync_clear_settings(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let _guard = sync_mutex().lock().await;
    cc_switch_lib::settings::set_s3_sync_settings(None).map_err(|e| e.to_string())?;
    Ok(json!({ "success": true }))
}

pub async fn s3_sync_fetch_remote_info(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let settings = require_s3_settings()?;
    let info = cc_switch_lib::services::s3_sync::fetch_remote_info(&settings)
        .await
        .map_err(|e| e.to_string())?;
    Ok(info.unwrap_or(json!({ "empty": true })))
}

// ─── WebDAV ──────────────────────────────────────────────────

const WEBDAV_NOT_CONFIGURED: [&'static str; 3] = [
    "webdav.sync.not_configured",
    "未配置 WebDAV 同步",
    "WebDAV sync is not configured.",
];
const WEBDAV_DISABLED: [&'static str; 3] = [
    "webdav.sync.disabled",
    "WebDAV 同步未启用",
    "WebDAV sync is disabled.",
];

fn require_webdav_settings() -> Result<WebDavSyncSettings, String> {
    let settings = cc_switch_lib::settings::get_webdav_sync_settings()
        .ok_or_else(|| localized_error(WEBDAV_NOT_CONFIGURED))?;
    if !settings.enabled {
        return Err(localized_error(WEBDAV_DISABLED));
    }
    Ok(settings)
}

fn parse_webdav_settings(args: Option<&Value>) -> Result<WebDavSyncSettings, String> {
    helpers::parse_json(helpers::required_value(args, "settings")?, "settings")
}

fn persist_webdav_sync_error(settings: &mut WebDavSyncSettings, error: &AppError) {
    settings.status.last_error = Some(error.to_string());
    settings.status.last_error_source = Some("manual".to_string());
    let _ = cc_switch_lib::settings::update_webdav_sync_status(settings.status.clone());
}

pub async fn webdav_test_connection(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let mut incoming = parse_webdav_settings(args)?;
    // 前端未重新输入密码时该字段为空，回填已保存的密码再测试。
    let preserve_empty = helpers::optional_bool(args, "preserveEmptyPassword").unwrap_or(true);
    if preserve_empty && incoming.password.is_empty() {
        if let Some(existing) = cc_switch_lib::settings::get_webdav_sync_settings() {
            incoming.password = existing.password;
        }
    }

    cc_switch_lib::services::webdav_sync::check_connection(&incoming)
        .await
        .map_err(|e| e.to_string())?;
    Ok(json!({
        "success": true,
        "message": "WebDAV connection ok"
    }))
}

pub async fn webdav_sync_upload(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let allow_plaintext_overwrite =
        helpers::bool_or_default(args, "allowPlaintextOverwrite", false);
    let db = state.db.clone();
    let mut settings = require_webdav_settings()?;

    let result = with_sync_lock(cc_switch_lib::services::webdav_sync::upload(
        &db,
        &mut settings,
        allow_plaintext_overwrite,
    ))
    .await;
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            persist_webdav_sync_error(&mut settings, &error);
            Err(error.to_string())
        }
    }
}

pub async fn webdav_sync_download(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let app_state_for_sync = state.clone();
    let mut settings = require_webdav_settings()?;

    // 后置 live 配置刷新与下载在同一把全局同步锁内执行（与桌面版一致）。
    let sync_result = with_sync_lock(async {
        let result = cc_switch_lib::services::webdav_sync::download(&db, &mut settings).await?;
        let post_sync_result =
            tokio::task::spawn_blocking(move || run_post_import_sync(&app_state_for_sync))
                .await
                .map_err(|e| e.to_string());
        Ok((result, post_sync_result))
    })
    .await;

    let (mut result, post_sync_result) = match sync_result {
        Ok(pair) => pair,
        Err(error) => {
            persist_webdav_sync_error(&mut settings, &error);
            return Err(error.to_string());
        }
    };

    // 后置同步是尽力而为：快照恢复本身已成功。
    let warning = post_sync_warning_from_result(post_sync_result.flatten());
    if let Some(message) = warning.as_ref() {
        log::warn!("[WebDAV] post-download sync warning: {message}");
    }
    if let (Some(message), Some(obj)) = (warning, result.as_object_mut()) {
        obj.insert("warning".to_string(), Value::String(message));
    }

    Ok(result)
}

pub async fn webdav_sync_save_settings(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let password_touched = helpers::optional_bool(args, "passwordTouched").unwrap_or(false);
    let mut existing = cc_switch_lib::settings::get_webdav_sync_settings();
    let existing_status = existing.as_ref().map(|s| s.status.clone());

    let mut sync_settings = parse_webdav_settings(args)?;
    if let Some(existing_settings) = existing.as_mut() {
        if !password_touched && sync_settings.password.is_empty() {
            sync_settings.password = std::mem::take(&mut existing_settings.password);
        }
    }
    if let Some(status) = existing_status {
        sync_settings.status = status;
    }

    sync_settings.normalize();
    sync_settings.validate().map_err(|e| e.to_string())?;
    cc_switch_lib::settings::set_webdav_sync_settings(Some(sync_settings))
        .map_err(|e| e.to_string())?;
    Ok(json!({ "success": true }))
}

/// Forget the saved config (connection, credentials, remote root, status) on
/// this device. Remote snapshots are left untouched.
pub async fn webdav_sync_clear_settings(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let _guard = sync_mutex().lock().await;
    cc_switch_lib::settings::set_webdav_sync_settings(None).map_err(|e| e.to_string())?;
    Ok(json!({ "success": true }))
}

pub async fn webdav_sync_fetch_remote_info(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let settings = require_webdav_settings()?;
    let info = cc_switch_lib::services::webdav_sync::fetch_remote_info(&settings)
        .await
        .map_err(|e| e.to_string())?;
    Ok(info.unwrap_or(json!({ "empty": true })))
}
