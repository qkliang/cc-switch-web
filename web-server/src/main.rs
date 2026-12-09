//! CC Switch Web Server — Ubuntu 20.04 兼容的 HTTP 后端。
//!
//! 以 axum 提供 `POST /api/invoke` 统一入口，把前端（通过 tauri-mock 兼容层）
//! 发来的 Tauri 命令路由到 `cc_switch_lib` 的服务层。核心业务逻辑与桌面版
//! 完全同源；桌面专属能力（托盘、窗口、Deep Link、自动更新）在此模式下不可用。

mod routes;

use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::Json,
    routing::post,
    Router,
};
use cc_switch_lib::{
    config,
    database::Database,
    store::AppState,
};
use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, LazyLock, Mutex};
use tokio::sync::oneshot;

/// 全局 shutdown 信号发送端 —— main() 中设置，供 cmd_shutdown 使用
static SHUTDOWN_TX: LazyLock<Mutex<Option<oneshot::Sender<()>>>> =
    LazyLock::new(|| Mutex::new(None));

/// 桌面环境变量（DISPLAY、XAUTHORITY、DBUS 等），由 native-shell 传入。
/// 终端启动器用它确保子进程能连上用户的 X 会话。
static TERMINAL_ENV: LazyLock<Mutex<std::collections::HashMap<String, String>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// web 模式下替代桌面版 Tauri managed state 的管理器集合。
pub struct Managers {
    pub skill_service: Arc<cc_switch_lib::services::SkillService>,
    pub agy_account: Arc<cc_switch_lib::services::agy_account::AgyAccountManager>,
    pub workbuddy_account: Arc<cc_switch_lib::services::workbuddy_account::WorkBuddyAccountManager>,
    pub codebuddy_account: Arc<cc_switch_lib::services::codebuddy_account::CodebuddyAccountManager>,
    pub claude_account: Arc<cc_switch_lib::services::claude_account::ClaudeAccountManager>,
    pub copilot_auth:
        Arc<tokio::sync::RwLock<cc_switch_lib::proxy::providers::copilot_auth::CopilotAuthManager>>,
    pub kimi_oauth: Arc<cc_switch_lib::services::kimi_oauth::KimiOAuthManager>,
}

#[derive(Deserialize)]
struct InvokeRequest {
    command: String,
    args: Option<Value>,
}

#[derive(serde::Serialize)]
struct InvokeResponse {
    success: bool,
    data: Option<Value>,
    error: Option<String>,
}

async fn handle_invoke(
    State((state, managers)): State<(Arc<AppState>, Arc<Managers>)>,
    Json(payload): Json<InvokeRequest>,
) -> (StatusCode, Json<InvokeResponse>) {
    let result = routes::route_command(&state, &managers, &payload.command, payload.args.as_ref());
    match result.await {
        Ok(data) => (
            StatusCode::OK,
            Json(InvokeResponse {
                success: true,
                data: Some(data),
                error: None,
            }),
        ),
        Err(err) => (
            StatusCode::OK,
            Json(InvokeResponse {
                success: false,
                data: None,
                error: Some(err),
            }),
        ),
    }
}

fn terminal_env() -> std::collections::HashMap<String, String> {
    TERMINAL_ENV.lock().unwrap().clone()
}

pub(crate) fn set_terminal_env_var(key: String, value: String) {
    TERMINAL_ENV.lock().unwrap().insert(key, value);
}

pub(crate) fn shutdown_signal() {
    if let Some(tx) = SHUTDOWN_TX.lock().unwrap().take() {
        let _ = tx.send(());
    }
}

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();

    log::info!("CC Switch Web Server starting...");
    cc_switch_lib::panic_hook::setup_panic_hook();

    let app_config_dir = config::get_app_config_dir();
    log::info!("App config directory: {}", app_config_dir.display());
    std::fs::create_dir_all(&app_config_dir).expect("Failed to create config directory");

    let db_path = app_config_dir.join("cc-switch.db");
    match Database::stored_user_version_exceeds_supported(&db_path) {
        Ok(Some(version)) => {
            log::error!(
                "数据库版本过新（v{version}），当前应用仅支持 {}，请升级应用后再尝试。",
                cc_switch_lib::database::SCHEMA_VERSION
            );
            std::process::exit(1);
        }
        Ok(None) => {}
        Err(e) => log::warn!("预检数据库版本失败，继续正常初始化流程: {e}"),
    }

    let db = Arc::new(Database::init().expect("Failed to initialize database"));
    log::info!("Database initialized successfully");

    // 数据库可用后立即应用持久化日志级别
    match db.get_log_config() {
        Ok(log_config) => {
            log::set_max_level(log_config.to_level_filter());
            log::info!(
                "已加载日志配置: enabled={}, level={}",
                log_config.enabled,
                log_config.level
            );
        }
        Err(e) => {
            log::set_max_level(log::LevelFilter::Info);
            log::warn!("读取日志配置失败，已回退到 info: {e}");
        }
    }

    let state = Arc::new(AppState::new(db.clone()));

    // 补完上次崩溃时写到一半的客户端文件
    cc_switch_lib::mode::operation::recover_on_startup(&state.db);
    // 上次退出或崩溃前没来得及删的 Claude 空值墓碑接着删
    cc_switch_lib::services::provider::claude_direct::resume_tombstone_sweep();

    // ── Skills 初始化（与桌面版同源）──
    match state.db.init_default_skill_repos() {
        Ok(count) if count > 0 => log::info!("✓ Initialized {count} default skill repositories"),
        Ok(_) => {}
        Err(e) => log::warn!("✗ Failed to initialize default skill repos: {e}"),
    }
    match state.db.get_setting("skills_ssot_migration_pending") {
        Ok(Some(flag)) if flag == "true" || flag == "1" => {
            let has_existing = state
                .db
                .get_all_installed_skills()
                .map(|skills| !skills.is_empty())
                .unwrap_or(false);
            if has_existing {
                log::info!("Detected skills_ssot_migration_pending but skills table not empty; skipping auto import.");
                let _ = state.db.set_setting("skills_ssot_migration_pending", "false");
            } else {
                match cc_switch_lib::services::skill::migrate_skills_to_ssot(&state.db) {
                    Ok(count) => {
                        log::info!("✓ Auto imported {count} skill(s) into SSOT");
                        let _ = state.db.set_setting("skills_ssot_migration_pending", "false");
                    }
                    Err(e) => log::warn!("✗ Failed to auto import legacy skills to SSOT: {e}"),
                }
            }
        }
        Ok(_) => {}
        Err(e) => log::warn!("✗ Failed to read skills migration flag: {e}"),
    }
    // 直接扫描导入各应用目录下未纳管的 Skills
    if let Ok(unmanaged) = cc_switch_lib::services::SkillService::scan_unmanaged(&state.db) {
        if !unmanaged.is_empty() {
            let imports: Vec<cc_switch_lib::services::skill::ImportSkillSelection> = unmanaged
                .iter()
                .map(|s| {
                    let mut apps = cc_switch_lib::app_config::SkillApps::default();
                    for app_label in &s.found_in {
                        match app_label.as_str() {
                            "claude" => apps.claude = true,
                            "codex" => apps.codex = true,
                            "gemini" => apps.gemini = true,
                            "opencode" => apps.opencode = true,
                            "hermes" => apps.hermes = true,
                            _ => {}
                        }
                    }
                    cc_switch_lib::services::skill::ImportSkillSelection {
                        directory: s.directory.clone(),
                        apps,
                    }
                })
                .collect();
            match cc_switch_lib::services::SkillService::import_from_apps(&state.db, imports) {
                Ok(imported) => {
                    log::info!("✓ Directly imported {} skill(s) from app directories", imported.len());
                }
                Err(e) => log::warn!("✗ Direct import of skills failed: {e}"),
            }
        } else {
            log::info!("○ No unmanaged skills found in app directories");
        }
    }

    // ── 默认供应商初始化（与桌面版同源）──
    for app_type in cc_switch_lib::AppType::all()
        .filter(cc_switch_lib::services::provider::imports_default_config)
    {
        if !cc_switch_lib::services::provider::should_import_default_config_on_startup(
            &state,
            &app_type,
        )
        .unwrap_or(false)
        {
            log::debug!("○ {} already has providers; live import skipped", app_type.as_str());
            continue;
        }
        match cc_switch_lib::services::provider::import_default_config(&state, app_type.clone()) {
            Ok(true) => log::info!("✓ Imported live config for {} as default provider", app_type.as_str()),
            Ok(false) => log::debug!("○ {} already has providers; live import skipped", app_type.as_str()),
            Err(e) => log::debug!("○ No live config to import for {}: {e}", app_type.as_str()),
        }
    }
    if let Err(error) = cc_switch_lib::services::provider::initialize_dsh_profiles(&state) {
        log::warn!("Initializing DeepSeek Harness profiles failed: {error}");
    }
    match state.db.init_default_official_providers() {
        Ok(count) if count > 0 => log::info!("✓ Seeded {count} official provider(s)"),
        Ok(_) => {}
        Err(e) => log::warn!("✗ Failed to seed official providers: {e}"),
    }

    // Codex 历史迁移（后台）
    {
        let db_for_migration = state.db.clone();
        tokio::task::spawn_blocking(move || {
            for result in [
                cc_switch_lib::codex_history_migration::maybe_migrate_codex_third_party_history_provider_bucket(&db_for_migration).map(|o| o.skipped_reason),
                cc_switch_lib::codex_history_migration::maybe_migrate_codex_provider_template_bucket(&db_for_migration).map(|o| o.skipped_reason),
            ] {
                match result {
                    Ok(outcome) => {
                        if let Some(reason) = outcome {
                            log::debug!("○ Codex history migration skipped: {reason}");
                        } else {
                            log::info!("✓ Codex history migration completed");
                        }
                    }
                    Err(e) => log::warn!("✗ Codex history migration failed: {e}"),
                }
            }
            if let Err(e) = cc_switch_lib::codex_history_migration::maybe_migrate_codex_legacy_official_history_to_openai_bucket() {
                log::warn!("✗ Codex legacy official history migration failed: {e}");
            }
        });
    }

    // MCP：表为空时从各应用 live 配置导入
    if state.db.is_mcp_table_empty().unwrap_or(false) {
        log::info!("MCP table empty, importing from live configurations...");
        for (app, label) in [
            (cc_switch_lib::AppType::Claude, "Claude"),
            (cc_switch_lib::AppType::Codex, "Codex"),
            (cc_switch_lib::AppType::Gemini, "Gemini"),
            (cc_switch_lib::AppType::GrokBuild, "Grok Build"),
            (cc_switch_lib::AppType::OpenCode, "OpenCode"),
            (cc_switch_lib::AppType::Hermes, "Hermes"),
        ] {
            match cc_switch_lib::services::mcp::McpService::import_from_app(&state, &app) {
                Ok(count) if count > 0 => log::info!("✓ Imported {count} MCP server(s) from {label}"),
                Ok(_) => log::debug!("○ No {label} MCP servers found to import"),
                Err(e) => log::warn!("✗ Failed to import {label} MCP: {e}"),
            }
        }
    }

    // Prompts：表为空时从各应用 live 配置导入
    if state.db.is_prompts_table_empty().unwrap_or(false) {
        log::info!("Prompts table empty, importing from live configurations...");
        for app in [
            cc_switch_lib::AppType::Claude,
            cc_switch_lib::AppType::Codex,
            cc_switch_lib::AppType::Gemini,
            cc_switch_lib::AppType::GrokBuild,
            cc_switch_lib::AppType::OpenCode,
            cc_switch_lib::AppType::OpenClaw,
            cc_switch_lib::AppType::Hermes,
            cc_switch_lib::AppType::Pi,
            cc_switch_lib::AppType::Mcode,
            cc_switch_lib::AppType::WorkBuddy,
            cc_switch_lib::AppType::Codebuddy,
        ] {
            match cc_switch_lib::services::prompt::PromptService::import_from_file_on_first_launch(
                &state,
                app.clone(),
            ) {
                Ok(count) if count > 0 => log::info!("✓ Imported {count} prompt(s) for {}", app.as_str()),
                Ok(_) => log::debug!("○ No prompt file found for {}", app.as_str()),
                Err(e) => log::warn!("✗ Failed to import prompt for {}: {e}", app.as_str()),
            }
        }
    }

    // WebDAV / S3 自动同步 worker（Web 模式 sink 为 ()，事件 no-op）
    cc_switch_lib::services::auto_sync::start_worker::<
        cc_switch_lib::services::webdav_auto_sync::WebDavAutoSync,
        _,
    >(state.db.clone(), ());
    cc_switch_lib::services::auto_sync::start_worker::<
        cc_switch_lib::services::s3_auto_sync::S3AutoSync,
        _,
    >(state.db.clone(), ());

    // 全局代理初始化
    {
        let proxy_url = state.db.get_global_proxy_url().ok().flatten();
        if let Err(e) = cc_switch_lib::proxy::http_client::init(proxy_url.as_deref()) {
            log::error!("[GlobalProxy] Failed to initialize with saved config: {e}");
            if proxy_url.is_some() {
                if let Err(e) = cc_switch_lib::proxy::http_client::init(None) {
                    log::error!("[GlobalProxy] Failed to initialize without proxy: {e}");
                }
            }
        } else {
            log::info!("[GlobalProxy] initialized");
        }
    }

    // 通用配置片段
    cc_switch_lib::initialize_common_config_snippets(&state);

    // Direct / Routing 模式控制器启动
    cc_switch_lib::mode::controller::startup(&state).await;

    if let Err(e) = cc_switch_lib::services::provider::agy_direct::migrate_legacy_launcher(&state.db) {
        log::warn!("清理旧版 agy 启动器失败: {e}");
    }
    cc_switch_lib::services::provider::codex_official_models::start_background_checks((*state).clone());

    // 定期维护（每日备份）
    {
        let db_for_timer = state.db.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                interval.tick().await;
                let db = db_for_timer.clone();
                match tokio::task::spawn_blocking(move || db.periodic_backup_if_needed()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => log::warn!("Periodic maintenance failed: {e}"),
                    Err(e) => log::warn!("Periodic maintenance task failed: {e}"),
                }
            }
        });
    }

    // 会话用量同步
    {
        let db_for_session_sync = state.db.clone();
        tokio::spawn(async move {
            async fn run_session_sync(db: Arc<Database>, backfill: bool) {
                if !backfill && !cc_switch_lib::settings::get_settings().session_auto_sync_enabled {
                    return;
                }
                let _guard = cc_switch_lib::services::session_usage::session_sync_mutex()
                    .lock()
                    .await;
                let task = tokio::task::spawn_blocking(move || {
                    if backfill {
                        if let Err(error) = db.backfill_missing_usage_costs() {
                            log::warn!("Usage cost startup backfill failed: {error}");
                        }
                    }
                    if !cc_switch_lib::settings::get_settings().session_auto_sync_enabled {
                        return cc_switch_lib::services::session_usage::SessionSyncResult::default();
                    }
                    cc_switch_lib::services::session_usage::sync_all_unlocked(&db)
                });
                match task.await {
                    Ok(result) if !result.errors.is_empty() => {
                        log::warn!("Session usage sync completed with {} error(s)", result.errors.len());
                    }
                    Ok(_) => {}
                    Err(error) => log::warn!("Session usage blocking task failed: {error}"),
                }
            }
            run_session_sync(db_for_session_sync.clone(), true).await;
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(10 * 60));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            interval.tick().await;
            loop {
                interval.tick().await;
                run_session_sync(db_for_session_sync.clone(), false).await;
            }
        });
    }

    let managers = Arc::new(Managers {
        skill_service: Arc::new(cc_switch_lib::services::SkillService::new()),
        agy_account: Arc::new(cc_switch_lib::services::agy_account::AgyAccountManager::new(
            app_config_dir.clone(),
        )),
        workbuddy_account: Arc::new(
            cc_switch_lib::services::workbuddy_account::WorkBuddyAccountManager::new(
                app_config_dir.clone(),
            ),
        ),
        codebuddy_account: Arc::new(
            cc_switch_lib::services::codebuddy_account::CodebuddyAccountManager::new(
                app_config_dir.clone(),
            ),
        ),
        claude_account: Arc::new(
            cc_switch_lib::services::claude_account::ClaudeAccountManager::new(
                app_config_dir.clone(),
            ),
        ),
        // 与 AppState 共享同一实例（proxy forwarder 从 AppState 取）
        copilot_auth: state.copilot_auth_manager.clone(),
        kimi_oauth: Arc::new(cc_switch_lib::services::kimi_oauth::KimiOAuthManager::default()),
    });

    // 前端 dist 目录
    let dist_dir = std::env::var("CC_SWITCH_DIST_DIR").unwrap_or_else(|_| {
        let installed = "/usr/share/cc-switch-web/dist";
        if std::path::Path::new(installed).is_dir() {
            installed.to_string()
        } else {
            "dist".to_string()
        }
    });
    log::info!("Serving static files from: {}", dist_dir);

    let app = Router::new()
        .route("/api/invoke", post(handle_invoke))
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024))
        .with_state((state.clone(), managers.clone()))
        .fallback_service(tower_http::services::ServeDir::new(&dist_dir));

    let addr = "127.0.0.1:2891";
    log::info!("HTTP server listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("Failed to bind address");

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    {
        let mut guard = SHUTDOWN_TX.lock().unwrap();
        *guard = Some(shutdown_tx);
    }

    log::info!("CC Switch Web Server ready.");
    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            shutdown_rx.await.ok();
            log::info!("Shutdown signal received, stopping server...");
        })
        .await
        .expect("Server error");

    log::info!("Server stopped.");
}
