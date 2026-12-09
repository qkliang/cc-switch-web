//! settings 领域路由（由 src-tauri/src/commands/settings.rs、env.rs 对应命令移植）。
//!
//! 桌面专属命令（自动更新、托盘、窗口状态等）在 Web 模式下返回明确错误或安全默认值。

use super::helpers;
use crate::Managers;
use cc_switch_lib::store::AppState;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

// ============================================================
// 基础设置读写
// ============================================================

/// 与桌面 `get_settings` 一致：返回给前端的设置对象（密钥已脱敏）。
pub async fn get_settings(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(cc_switch_lib::settings::get_settings_for_frontend())
}

/// Web 模式下的保存：直接写设备设置文件。桌面端的窗口状态、托盘、Codex live
/// 重写等附属流程在 Web 模式下不存在。
pub async fn save_settings(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let settings_value = helpers::required_value(args, "settings")?;
    let settings: cc_switch_lib::settings::AppSettings =
        helpers::parse_json(settings_value, "settings")?;
    cc_switch_lib::settings::update_settings(settings).map_err(|e| e.to_string())?;
    Ok(Value::Bool(true))
}

// ============================================================
// Codex 统一会话历史 / 子 agent / 会话压缩
// ============================================================

/// 是否存在统一会话开关的迁移备份（决定关闭弹窗里是否显示"恢复备份"勾选）。
pub async fn has_codex_unify_history_backup(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(Value::Bool(
        cc_switch_lib::codex_history_migration::has_codex_official_history_unify_backup(),
    ))
}

/// Codex 的 `config.toml` 是不是用 `[features] multi_agent_v2` 强制了新版子 agent 工具。
///
/// 桌面实现走 `codex_config::codex_config_forces_multi_agent_v2`（pub(crate)），
/// 这里按同一语义做行级扫描：`[features] multi_agent_v2 = true`，或
/// `[features.multi_agent_v2]` 下的 `enabled = true`（codex-rs FeatureToml）。
/// 解析不了时按没开，与桌面一致。
pub async fn codex_forces_multi_agent_v2(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let text = cc_switch_lib::codex_config::read_codex_config_text().map_err(|e| e.to_string())?;
    Ok(Value::Bool(codex_config_feature_enabled(
        &text,
        "multi_agent_v2",
    )))
}

/// 行级近似解析 `[features] <feature>` 是否开启（fail-closed）。
fn codex_config_feature_enabled(text: &str, feature: &str) -> bool {
    let mut in_features = false; // 位于 [features] 表内
    let mut in_feature_table = false; // 位于 [features.<feature>] 表内
    let mut decided: Option<bool> = None;

    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let header = line.trim_start_matches('[').trim_end_matches(']');
            let parts: Vec<String> = header
                .split('.')
                .map(|p| p.trim().trim_matches('"').to_string())
                .collect();
            in_features = parts.first().map(|p| p == "features").unwrap_or(false);
            in_feature_table = parts.len() == 2 && parts[0] == "features" && parts[1] == feature;
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim().trim_matches('"');
        let value = value.trim();
        if in_features && key == feature {
            decided = Some(match value {
                "true" => true,
                "false" => false,
                v if v.starts_with('{') && v.contains("enabled") && v.contains("true") => true,
                _ => false,
            });
        } else if in_feature_table && key == "enabled" {
            decided = Some(value == "true");
        }
    }
    decided.unwrap_or(false)
}

/// 去掉行尾 TOML 注释（`#` 及其后内容）；本函数只关心布尔值与内联表，不做字符串内
/// `#` 的精确处理。
fn strip_toml_comment(line: &str) -> &str {
    match line.find('#') {
        Some(idx) if idx > 0 => &line[..idx],
        Some(_) => "",
        None => line,
    }
}

/// Codex 会话压缩开关（`[features] local_thread_store_compression`）当前是否开启。
pub async fn get_codex_session_compression(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let enabled = cc_switch_lib::services::codex_session_compression::is_enabled()
        .map_err(|e| e.to_string())?;
    Ok(Value::Bool(enabled))
}

/// 开关 Codex 会话压缩，返回写入后的状态。
pub async fn set_codex_session_compression(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let enabled = helpers::bool_or_default(args, "enabled", false);
    let result =
        cc_switch_lib::services::codex_session_compression::set_enabled(&state.db, enabled)
            .map_err(|e| e.to_string())?;
    Ok(Value::Bool(result))
}

/// Codex 会话目录（sessions + archived_sessions）当前占用的字节数。
pub async fn get_codex_sessions_disk_usage(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let usage = cc_switch_lib::services::codex_session_compression::sessions_disk_usage();
    helpers::to_value(usage)
}

/// 按迁移备份账本把当时迁入共享桶的官方会话还原回 "openai" 桶。幂等，可安全重试。
pub async fn restore_codex_unified_history(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let outcome =
        cc_switch_lib::codex_history_migration::restore_codex_official_history_from_backups()
            .map_err(|e| e.to_string())?;

    if let Some(reason) = &outcome.skipped_reason {
        log::debug!("○ Codex official history restore skipped: {reason}");
    } else {
        log::info!(
            "✓ Codex official history restored from backups: jsonl_files={}, state_rows={}",
            outcome.restored_jsonl_files,
            outcome.restored_state_rows
        );
    }

    // 与桌面 CodexUnifyHistoryRestoreResult（camelCase，skipped_reason 缺省时省略）一致
    let mut result = json!({
        "restoredJsonlFiles": outcome.restored_jsonl_files,
        "restoredStateRows": outcome.restored_state_rows,
    });
    if let Some(reason) = &outcome.skipped_reason {
        result["skippedReason"] = Value::String(reason.clone());
    }
    Ok(result)
}

// ============================================================
// 应用更新 / 重启（Web 模式安全默认值）
// ============================================================

/// 自动更新状态。Web 模式没有 updater 插件：supported=false，
/// enabled 取设备设置里的开关值，其余为空闲默认。
pub async fn get_auto_update_status(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let enabled = cc_switch_lib::settings::get_settings().auto_update_enabled;
    Ok(json!({
        "supported": false,
        "enabled": enabled,
        "downloading": false,
        "ready": Value::Null,
        "routingInUse": false,
    }))
}

/// Web 模式没有应用自更新通道：与桌面「不支持自动安装」路径一致返回 null。
pub async fn download_app_update(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(Value::Null)
}

/// Web 模式无法检查应用更新：返回 null（等价于"没有可用更新"）。
pub async fn check_app_update_available(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(Value::Null)
}

/// Web 模式没有自更新安装器，明确报错而不是假装成功。
pub async fn install_update_and_restart(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Err("not implemented: install_update_and_restart (web mode)".to_string())
}

/// 重启应用（app_config_dir 变更后使用）。Web 模式下无法安全地从请求处理中
/// 重启服务进程：记录警告并返回成功，让前端完成页面刷新即可。
pub async fn restart_app(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    log::warn!(
        "restart_app 在 Web 模式下不自动重启进程；如 app_config_dir 已变更，请手动重启 web-server"
    );
    Ok(Value::Bool(true))
}

// ============================================================
// 开机自启（XDG autostart）
// ============================================================

const AUTOSTART_FILE_NAME: &str = "cc-switch.desktop";

/// XDG autostart 目录：$XDG_CONFIG_HOME/autostart，回退 $HOME/.config/autostart。
fn autostart_dir() -> PathBuf {
    let config_home = std::env::var("XDG_CONFIG_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })
        .unwrap_or_else(|| PathBuf::from(".config"));
    config_home.join("autostart")
}

/// 自启条目指向的可执行文件：当前进程路径，取不到时回退系统安装路径。
fn autostart_exec_path() -> String {
    std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "/usr/bin/cc-switch-web".to_string())
}

fn enable_autostart() -> Result<(), String> {
    let dir = autostart_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 autostart 目录失败: {e}"))?;
    let content = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=CC Switch\n\
         Comment=CC Switch 开机自启 (autostart)\n\
         Exec={}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        autostart_exec_path()
    );
    std::fs::write(dir.join(AUTOSTART_FILE_NAME), content)
        .map_err(|e| format!("写入自启条目失败: {e}"))
}

fn disable_autostart() -> Result<(), String> {
    let path = autostart_dir().join(AUTOSTART_FILE_NAME);
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| format!("移除自启条目失败: {e}"))?;
    }
    Ok(())
}

fn get_autostart_status() -> bool {
    autostart_dir().join(AUTOSTART_FILE_NAME).exists()
}

pub async fn set_auto_launch(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let enabled = helpers::bool_or_default(args, "enabled", false);
    if enabled {
        enable_autostart().map_err(|e| format!("启用开机自启失败: {e}"))?;
    } else {
        disable_autostart().map_err(|e| format!("禁用开机自启失败: {e}"))?;
    }
    log::debug!(
        "开机自启（XDG autostart）已{}",
        if enabled { "启用" } else { "禁用" }
    );
    Ok(Value::Bool(true))
}

// ============================================================
// 代理整流器 / 优化器 / 隐私过滤 / 日志配置（存数据库 settings 表）
//
// 注意：`cc_switch_lib::proxy::types` 是 pub(crate)，配置类型在 Web 侧不可命名。
// 读路径走 Database 的 pub 读取方法（返回类型经推断使用）；写路径与桌面 typed
// setter 的实现完全一致（serialize → db.set_setting），只是序列化在路由层完成。
// ============================================================

pub async fn get_rectifier_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let config = state.db.get_rectifier_config().map_err(|e| e.to_string())?;
    helpers::to_value(config)
}

pub async fn set_rectifier_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let config_value = helpers::required_value(args, "config")?;
    let json =
        serde_json::to_string(config_value).map_err(|e| format!("序列化整流器配置失败: {e}"))?;
    state
        .db
        .set_setting("rectifier_config", &json)
        .map_err(|e| e.to_string())?;
    Ok(Value::Bool(true))
}

pub async fn get_optimizer_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let config = state.db.get_optimizer_config().map_err(|e| e.to_string())?;
    helpers::to_value(config)
}

pub async fn set_optimizer_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let config_value = helpers::required_value(args, "config")?;
    let json =
        serde_json::to_string(config_value).map_err(|e| format!("序列化优化器配置失败: {e}"))?;
    state
        .db
        .set_setting("optimizer_config", &json)
        .map_err(|e| e.to_string())?;
    Ok(Value::Bool(true))
}

pub async fn get_privacy_filter_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let config = state
        .db
        .get_privacy_filter_config()
        .map_err(|e| e.to_string())?;
    helpers::to_value(config)
}

pub async fn set_privacy_filter_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let config_value = helpers::required_value(args, "config")?;
    let json =
        serde_json::to_string(config_value).map_err(|e| format!("序列化隐私过滤配置失败: {e}"))?;
    state
        .db
        .set_setting("privacy_filter_config", &json)
        .map_err(|e| e.to_string())?;
    let enabled = config_value
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    if enabled {
        // 规则编译有一次性耗时，开关打开时在后台预热，不压到第一个请求上
        std::thread::spawn(cc_switch_lib::proxy::privacy_filter::warm_up);
    }
    Ok(Value::Bool(true))
}

/// 与 `proxy::types::LogConfig::to_level_filter` 相同的映射（该类型 pub(crate)）。
fn log_config_level_filter(enabled: bool, level: &str) -> log::LevelFilter {
    if !enabled {
        return log::LevelFilter::Off;
    }
    match level.to_lowercase().as_str() {
        "error" => log::LevelFilter::Error,
        "warn" => log::LevelFilter::Warn,
        "info" => log::LevelFilter::Info,
        "debug" => log::LevelFilter::Debug,
        "trace" => log::LevelFilter::Trace,
        _ => log::LevelFilter::Info,
    }
}

pub async fn get_log_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let config = state.db.get_log_config().map_err(|e| e.to_string())?;
    helpers::to_value(config)
}

pub async fn set_log_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let config_value = helpers::required_value(args, "config")?;
    let json =
        serde_json::to_string(config_value).map_err(|e| format!("序列化日志配置失败: {e}"))?;
    state
        .db
        .set_setting("log_config", &json)
        .map_err(|e| e.to_string())?;
    let enabled = config_value
        .get("enabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let level = config_value
        .get("level")
        .and_then(|v| v.as_str())
        .unwrap_or("info");
    log::set_max_level(log_config_level_filter(enabled, level));
    log::info!("日志配置已更新: enabled={enabled}, level={level}");
    Ok(Value::Bool(true))
}

// ============================================================
// 环境变量冲突（src-tauri/src/commands/env.rs）
// ============================================================

/// Check environment variable conflicts for a specific app
pub async fn check_env_conflicts(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::required_str(args, "app")?;
    let conflicts = cc_switch_lib::services::env_checker::check_env_conflicts(app)?;
    helpers::to_value(conflicts)
}

/// Delete environment variables with backup
pub async fn delete_env_vars(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let conflicts_value = helpers::required_value(args, "conflicts")?;
    let conflicts: Vec<cc_switch_lib::services::env_checker::EnvConflict> =
        helpers::parse_json(conflicts_value, "env conflicts")?;
    let backup = cc_switch_lib::services::env_manager::delete_env_vars(conflicts)?;
    helpers::to_value(backup)
}

// ============================================================
// app_config_dir 覆盖（桌面走 Tauri Store；Web 落 app_paths.json）
// ============================================================

/// Web 模式下保存覆盖路径的文件：<app_config_dir>/app_paths.json。
fn app_paths_file() -> PathBuf {
    cc_switch_lib::config::get_app_config_dir().join("app_paths.json")
}

/// 获取 app_config_dir 覆盖配置（桌面从 Store 读；Web 从 app_paths.json 读）。
pub async fn get_app_config_dir_override(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let file = app_paths_file();
    if !file.exists() {
        return Ok(Value::Null);
    }
    let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let value: Value =
        serde_json::from_str(&text).map_err(|e| format!("解析 app_paths.json 失败: {e}"))?;
    Ok(value
        .get("appConfigDir")
        .cloned()
        .filter(|v| v.is_string())
        .unwrap_or(Value::Null))
}

/// 设置 app_config_dir 覆盖配置（path 为 null/缺省时清除覆盖）。
/// Web 模式下写入 app_paths.json；路径在下次进程启动读取配置时生效。
pub async fn set_app_config_dir_override(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let path = helpers::optional_str_owned(args, "path");
    let content = json!({ "appConfigDir": path });
    std::fs::write(app_paths_file(), content.to_string()).map_err(|e| e.to_string())?;
    log::warn!(
        "app_config_dir 覆盖已{}；将在 web-server 下次启动时生效",
        if path.is_some() { "更新" } else { "清除" }
    );
    Ok(Value::Bool(true))
}
