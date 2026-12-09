//! backup 领域路由（由 src-tauri/src/commands/import_export.rs 移植）。
//!
//! 桌面版的文件对话框命令（save_file_dialog / open_file_dialog）在 Web 模式下
//! 不可用：前端 mock 层改为调用 `export_sql_string` 拿到 SQL 文本自行下载，
//! 导入则通过 `import_sql_content` 直接传 SQL 内容。原 `*_config_to_file /
//! *_config_from_file` 命令在此接受显式 `filePath`（或 `path`）参数。
//!
//! v4 的"配置导入导出"本质上是数据库 SQL 全量导入导出（`db.export_sql` /
//! `db.import_sql`），因此 config 级与 SQL 级助手共用同一实现。

use super::helpers;
use super::sync::sync_mutex;
use crate::Managers;
use cc_switch_lib::store::AppState;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

// ─── Post-import sync（桌面版 commands::sync_support::run_post_import_sync 的
// Web 模式复刻；`skill_state_write_guard` 与 `AutoSyncSuppressionGuard` 为
// pub(crate)，无法从外部 crate 复用，此处仅依赖路由层的全局同步锁） ───

/// 桌面版 commands::global_proxy::reload_global_proxy_from_db 的 Web 模式复刻。
static PROXY_UPDATE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn reload_global_proxy_from_db(db: &cc_switch_lib::Database) -> Result<(), String> {
    let _update = PROXY_UPDATE
        .lock()
        .map_err(|_| "Failed to lock global proxy update".to_string())?;
    let stored = db.get_global_proxy_url().map_err(|e| e.to_string())?;
    cc_switch_lib::proxy::http_client::apply_proxy(stored.as_deref())
}

/// 导入/恢复完成后，把数据库快照重新投影到各 live 配置与运行态。
pub(crate) fn run_post_import_sync(app_state: &AppState) -> Result<(), String> {
    let mut failures = Vec::new();

    if let Err(error) = cc_switch_lib::services::ProviderService::sync_current_to_live(app_state) {
        failures.push(format!("live configuration: {error}"));
    }
    if let Err(error) = cc_switch_lib::services::PromptService::sync_all_to_live(app_state) {
        failures.push(format!("prompts: {error}"));
    }
    if let Err(error) =
        cc_switch_lib::services::model_pricing::sync_local_model_pricing(&app_state.db)
    {
        failures.push(format!("model pricing: {error}"));
    }
    if let Err(error) = cc_switch_lib::settings::reload_settings() {
        failures.push(format!("settings cache: {error}"));
    }

    match app_state.db.get_log_config() {
        Ok(log_config) => log::set_max_level(log_config.to_level_filter()),
        Err(error) => {
            log::set_max_level(log::LevelFilter::Info);
            failures.push(format!("runtime log level: {error}"));
        }
    }
    if let Err(error) = reload_global_proxy_from_db(&app_state.db) {
        failures.push(format!("global proxy: {error}"));
    }
    app_state.usage_cache.invalidate_all();

    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("部分导入后同步失败: {}", failures.join("; ")))
    }
}

fn post_sync_warning<E: std::fmt::Display>(err: E) -> String {
    cc_switch_lib::AppError::localized(
        "sync.post_operation_sync_failed",
        format!("后置同步状态失败: {err}"),
        format!("Post-operation synchronization failed: {err}"),
    )
    .to_string()
}

pub(crate) fn post_sync_warning_from_result(result: Result<(), String>) -> Option<String> {
    match result {
        Ok(()) => None,
        Err(err) => Some(post_sync_warning(err)),
    }
}

fn success_payload_with_warning(backup_id: String, warning: Option<String>) -> Value {
    let mut payload = json!({
        "success": true,
        "message": "SQL imported successfully",
        "backupId": backup_id
    });
    if let Some(message) = warning {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("warning".to_string(), Value::String(message));
        }
    }
    payload
}

// ─── File import/export ──────────────────────────────────────

fn path_arg(args: Option<&Value>) -> Result<String, String> {
    helpers::optional_str_owned(args, "filePath")
        .or_else(|| helpers::optional_str_owned(args, "path"))
        .ok_or_else(|| "Missing required argument: filePath".to_string())
}

/// 导出数据库为 SQL 备份（桌面版 export_config_to_file，接受显式路径）
pub async fn export_config_to_file(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let file_path = path_arg(args)?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let target_path = PathBuf::from(&file_path);
        db.export_sql(&target_path).map_err(|e| e.to_string())?;
        Ok(json!({
            "success": true,
            "message": "SQL exported successfully",
            "filePath": file_path
        }))
    })
    .await
    .map_err(|e| format!("导出配置失败: {e}"))?
}

/// 从 SQL 备份导入数据库（桌面版 import_config_from_file，接受显式路径）
pub async fn import_config_from_file(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let file_path = path_arg(args)?;
    let app_state_for_sync = state.clone();
    let db = state.db.clone();

    // 与桌面版一致：全局同步锁覆盖"换库 + 后置同步"整个操作。
    let _sync_guard = sync_mutex().lock().await;
    let (backup_id, warning) = tokio::task::spawn_blocking(move || {
        // SQL restore replaces the `skills` table. The desktop build also holds
        // the (crate-internal) skill state write guard here; the global sync
        // lock above serializes against local mutations in web mode.
        let path_buf = PathBuf::from(&file_path);
        let backup_id = db.import_sql(&path_buf).map_err(|e| e.to_string())?;
        let warning = post_sync_warning_from_result(run_post_import_sync(&app_state_for_sync));
        if let Some(msg) = warning.as_ref() {
            log::warn!("[Import] post-import sync warning: {msg}");
        }
        Ok::<_, String>((backup_id, warning))
    })
    .await
    .map_err(|e| format!("导入配置失败: {e}"))??;

    Ok(success_payload_with_warning(backup_id, warning))
}

// ─── Web 模式专属：无文件对话框的导入导出 ────────────────────

/// 导出数据库为 SQL 文本（前端下载；替代桌面版 save_file_dialog 流程）
pub async fn export_sql_string(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let sql =
        tokio::task::spawn_blocking(move || db.export_sql_string().map_err(|e| e.to_string()))
            .await
            .map_err(|e| format!("导出配置失败: {e}"))??;
    Ok(Value::String(sql))
}

/// v4 配置导出与 SQL 导出同源（JSON 配置已并入数据库），直接复用。
pub async fn export_config_string(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    export_sql_string(state, managers, args).await
}

/// 从 SQL 文本导入数据库（替代桌面版 open_file_dialog 流程）
pub async fn import_sql_content(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let content = helpers::required_str(args, "content")?.to_string();
    let app_state_for_sync = state.clone();
    let db = state.db.clone();

    let _sync_guard = sync_mutex().lock().await;
    let (backup_id, warning) = tokio::task::spawn_blocking(move || {
        let backup_id = db.import_sql_string(&content).map_err(|e| e.to_string())?;
        let warning = post_sync_warning_from_result(run_post_import_sync(&app_state_for_sync));
        if let Some(msg) = warning.as_ref() {
            log::warn!("[Import] post-import sync warning: {msg}");
        }
        Ok::<_, String>((backup_id, warning))
    })
    .await
    .map_err(|e| format!("导入配置失败: {e}"))??;

    Ok(success_payload_with_warning(backup_id, warning))
}

/// v4 配置导入与 SQL 导入同源，直接复用。
pub async fn import_config_content(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    import_sql_content(state, managers, args).await
}

/// 同步当前供应商到 live 配置
pub async fn sync_current_providers_live(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let app_state = state.clone();
    tokio::task::spawn_blocking(move || {
        cc_switch_lib::services::ProviderService::sync_current_to_live(&app_state)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "success": true,
            "message": "Live configuration synchronized"
        }))
    })
    .await
    .map_err(|e| format!("同步当前供应商失败: {e}"))?
}

// ─── Database backup management ─────────────────────────────

fn local_timestamp_id() -> String {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let tm_ptr = unsafe { libc::localtime_r(&now, &mut tm) };
    let (year, mon, mday, hour, min, sec) = if tm_ptr.is_null() {
        (1970, 1, 1, 0, 0, 0)
    } else {
        (
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
        )
    };
    format!("db_backup_{year:04}{mon:02}{mday:02}_{hour:02}{min:02}{sec:02}")
}

/// Manually create a database backup（返回备份文件名）
pub async fn create_db_backup(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let filename = tokio::task::spawn_blocking(move || {
        // `Database::backup_database_file` 是 pub(crate)：Web 模式改用
        // checkpoint WAL + 文件复制得到等价的 SQLite 镜像备份（文件名与
        // `list_backups` / `restore_from_backup` 的约定一致）。
        let db_path = cc_switch_lib::config::get_app_config_dir().join("cc-switch.db");
        if !db_path.exists() {
            return Err(cc_switch_lib::AppError::Config(
                "Database file not found, backup skipped".to_string(),
            )
            .to_string());
        }
        db.checkpoint_wal().map_err(|e| e.to_string())?;

        let backup_dir = db_path
            .parent()
            .ok_or_else(|| "配置错误: 无效的数据库路径".to_string())?
            .join("backups");
        std::fs::create_dir_all(&backup_dir)
            .map_err(|e| format!("IO 错误: {}: {e}", backup_dir.display()))?;

        let base_id = local_timestamp_id();
        let mut backup_path = backup_dir.join(format!("{base_id}.db"));
        let mut next_suffix = 0;
        while backup_path.exists() {
            next_suffix += 1;
            backup_path = backup_dir.join(format!("{base_id}_{next_suffix}.db"));
        }
        std::fs::copy(&db_path, &backup_path)
            .map_err(|e| format!("IO 错误: {}: {e}", backup_path.display()))?;

        Ok(backup_path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_default())
    })
    .await
    .map_err(|e| format!("Backup failed: {e}"))?;
    Ok(Value::String(filename?))
}

/// List all database backup files
pub async fn list_db_backups(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let entries = tokio::task::spawn_blocking(cc_switch_lib::Database::list_backups)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    helpers::to_value(entries)
}

/// Restore database from a backup file（返回安全备份 ID）
pub async fn restore_db_backup(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filename = helpers::required_str(args, "filename")?.to_string();
    let app_state_for_sync = state.clone();
    let db = state.db.clone();

    let _sync_guard = sync_mutex().lock().await;
    let restored = tokio::task::spawn_blocking(move || {
        let restored = db
            .restore_from_backup(&filename)
            .map_err(|e| e.to_string())?;
        let warning = post_sync_warning_from_result(run_post_import_sync(&app_state_for_sync));
        if let Some(message) = warning {
            // 与桌面版一致：该旧命令只返回恢复的文件名，恢复成功照常返回，
            // 投影不完整仅记录日志。
            log::warn!("[Restore] post-import sync warning: {message}");
        }
        Ok::<_, String>(restored)
    })
    .await
    .map_err(|e| format!("Restore failed: {e}"))??;

    Ok(Value::String(restored))
}

/// Rename a database backup file
pub async fn rename_db_backup(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let old_filename = helpers::required_str(args, "oldFilename")?.to_string();
    let new_name = helpers::required_str(args, "newName")?.to_string();
    let renamed = tokio::task::spawn_blocking(move || {
        cc_switch_lib::Database::rename_backup(&old_filename, &new_name)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(Value::String(renamed))
}

/// Delete a database backup file
pub async fn delete_db_backup(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filename = helpers::required_str(args, "filename")?.to_string();
    tokio::task::spawn_blocking(move || cc_switch_lib::Database::delete_backup(&filename))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(Value::Null)
}

// ─── Backup storage overview ─────────────────────────────────

/// 列出本机各类备份的位置与大小
pub async fn list_backup_locations(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let locations =
        tokio::task::spawn_blocking(cc_switch_lib::services::backup_storage::list_locations)
            .await
            .map_err(|e| e.to_string())?;
    helpers::to_value(locations)
}

/// 删除一类备份（只认类别 id），返回释放的字节数
pub async fn delete_backup_location(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let freed = tokio::task::spawn_blocking(move || {
        cc_switch_lib::services::backup_storage::delete_location(&id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    Ok(json!(freed))
}

/// 在文件管理器中显示一类备份所在的目录
pub async fn reveal_backup_location(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let dir = tokio::task::spawn_blocking(move || {
        cc_switch_lib::services::backup_storage::location_dir(&id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    // 桌面版走 tauri-plugin-opener 的 reveal_path；Web 模式直接调 xdg-open。
    match tokio::process::Command::new("xdg-open").arg(&dir).spawn() {
        Ok(_) => Ok(json!(true)),
        Err(e) => Err(format!("打开文件夹失败: {e}")),
    }
}
