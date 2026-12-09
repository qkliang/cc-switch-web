//! usage 领域路由（由 src-tauri/src/commands/usage.rs、subscription.rs、
//! balance.rs、coding_plan.rs 对应命令移植）。

use super::helpers;
use crate::Managers;
use cc_switch_lib::database::Database;
use cc_switch_lib::error::AppError;
use cc_switch_lib::services::model_pricing::ModelPricingInfo;
use cc_switch_lib::services::usage_stats::LogFilters;
use cc_switch_lib::store::AppState;
use serde_json::Value;
use std::str::FromStr;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

/// 数据库操作放到阻塞线程池里跑：聚合扫描会阻塞 HTTP runtime（对齐桌面版
/// commands/usage.rs 的 run_db_query）。
async fn run_db_query<T, F>(state: &Arc<AppState>, query: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&Database) -> Result<T, AppError> + Send + 'static,
{
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || query(&db))
        .await
        .map_err(|error| format!("用量查询任务失败: {error}"))?
        .map_err(|error| error.to_string())
}

pub async fn get_coding_plan_quota(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let base_url = helpers::required_str(args, "baseUrl")?.to_string();
    let api_key = helpers::required_str(args, "apiKey")?.to_string();
    // 火山方舟用控制面 AK/SK 签名查询用量；其他供应商不传，沿用 api_key。
    let access_key_id = helpers::optional_str_owned(args, "accessKeyId");
    let secret_access_key = helpers::optional_str_owned(args, "secretAccessKey");
    // 智谱团队版（zhipu_team）靠显式标识路由（base_url 与个人版相同无法区分）。
    let coding_plan_provider = helpers::optional_str_owned(args, "codingPlanProvider");
    let team_organization_id = helpers::optional_str_owned(args, "teamOrganizationId");
    let team_project_id = helpers::optional_str_owned(args, "teamProjectId");

    let quota = cc_switch_lib::services::coding_plan::get_coding_plan_quota(
        &base_url,
        &api_key,
        access_key_id.as_deref(),
        secret_access_key.as_deref(),
        coding_plan_provider.as_deref(),
        team_organization_id.as_deref(),
        team_project_id.as_deref(),
    )
    .await?;
    helpers::to_value(quota)
}

pub async fn get_balance(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let base_url = helpers::required_str(args, "baseUrl")?.to_string();
    let api_key = helpers::required_str(args, "apiKey")?.to_string();
    let result = cc_switch_lib::services::balance::get_balance(&base_url, &api_key).await?;
    helpers::to_value(result)
}

pub async fn get_usage_summary(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let start_date = helpers::i64_or_default(args, "startDate");
    let end_date = helpers::i64_or_default(args, "endDate");
    let app_type = helpers::optional_str_owned(args, "appType");
    let provider_name = helpers::optional_str_owned(args, "providerName");
    let model = helpers::optional_str_owned(args, "model");

    let summary = run_db_query(state, move |db| {
        db.get_usage_summary(
            start_date,
            end_date,
            app_type.as_deref(),
            provider_name.as_deref(),
            model.as_deref(),
        )
    })
    .await?;
    helpers::to_value(summary)
}

/// 获取单个会话的使用量汇总（会话阅读页头部）
pub async fn get_session_usage_summary(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::required_str(args, "appType")?.to_string();
    let session_id = helpers::required_str(args, "sessionId")?.to_string();

    let summary = run_db_query(state, move |db| {
        db.get_session_usage_summary(&app_type, &session_id)
    })
    .await?;
    helpers::to_value(summary)
}

/// 获取按 app_type 拆分的使用量汇总
pub async fn get_usage_summary_by_app(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let start_date = helpers::i64_or_default(args, "startDate");
    let end_date = helpers::i64_or_default(args, "endDate");
    let provider_name = helpers::optional_str_owned(args, "providerName");
    let model = helpers::optional_str_owned(args, "model");

    let summaries = run_db_query(state, move |db| {
        db.get_usage_summary_by_app(
            start_date,
            end_date,
            provider_name.as_deref(),
            model.as_deref(),
        )
    })
    .await?;
    helpers::to_value(summaries)
}

pub async fn get_usage_trends(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let start_date = helpers::i64_or_default(args, "startDate");
    let end_date = helpers::i64_or_default(args, "endDate");
    let app_type = helpers::optional_str_owned(args, "appType");
    let provider_name = helpers::optional_str_owned(args, "providerName");
    let model = helpers::optional_str_owned(args, "model");

    let trends = run_db_query(state, move |db| {
        db.get_daily_trends(
            start_date,
            end_date,
            app_type.as_deref(),
            provider_name.as_deref(),
            model.as_deref(),
        )
    })
    .await?;
    helpers::to_value(trends)
}

/// 获取最早有用量记录的日期（本地 `YYYY-MM-DD`），没有记录时为 null
pub async fn get_usage_first_date(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app_type = helpers::optional_str_owned(args, "appType");
    let provider_name = helpers::optional_str_owned(args, "providerName");
    let model = helpers::optional_str_owned(args, "model");

    let first_date = run_db_query(state, move |db| {
        db.get_first_usage_date(
            app_type.as_deref(),
            provider_name.as_deref(),
            model.as_deref(),
        )
    })
    .await?;
    helpers::to_value(first_date)
}

pub async fn get_provider_stats(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let start_date = helpers::i64_or_default(args, "startDate");
    let end_date = helpers::i64_or_default(args, "endDate");
    let app_type = helpers::optional_str_owned(args, "appType");
    let provider_name = helpers::optional_str_owned(args, "providerName");
    let model = helpers::optional_str_owned(args, "model");

    let stats = run_db_query(state, move |db| {
        db.get_provider_stats(
            start_date,
            end_date,
            app_type.as_deref(),
            provider_name.as_deref(),
            model.as_deref(),
        )
    })
    .await?;
    helpers::to_value(stats)
}

pub async fn get_model_stats(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let start_date = helpers::i64_or_default(args, "startDate");
    let end_date = helpers::i64_or_default(args, "endDate");
    let app_type = helpers::optional_str_owned(args, "appType");
    let provider_name = helpers::optional_str_owned(args, "providerName");
    let model = helpers::optional_str_owned(args, "model");

    let stats = run_db_query(state, move |db| {
        db.get_model_stats(
            start_date,
            end_date,
            app_type.as_deref(),
            provider_name.as_deref(),
            model.as_deref(),
        )
    })
    .await?;
    helpers::to_value(stats)
}

pub async fn get_request_logs(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let filters_value = helpers::required_value(args, "filters")?;
    let filters: LogFilters = helpers::parse_json(filters_value, "filters")?;
    let page = helpers::u64_or_default(args, "page").unwrap_or(1) as u32;
    let page_size = helpers::u64_or_default(args, "pageSize").unwrap_or(20) as u32;

    let logs = run_db_query(state, move |db| {
        db.get_request_logs(&filters, page, page_size)
    })
    .await?;
    helpers::to_value(logs)
}

pub async fn get_request_detail(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let request_id = helpers::required_str(args, "requestId")?.to_string();

    let detail = run_db_query(state, move |db| db.get_request_detail(&request_id)).await?;
    helpers::to_value(detail)
}

pub async fn get_model_pricing(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let pricing = run_db_query(state, move |db| {
        log::info!("获取模型定价列表");
        // 先应用本地 model-pricing.json 覆盖（对齐桌面版 get_model_pricing_blocking）
        cc_switch_lib::services::model_pricing::sync_local_model_pricing(db)?;
        cc_switch_lib::services::model_pricing::get_model_pricing_records(db)
    })
    .await?;
    log::info!("成功获取 {} 条模型定价数据", pricing.len());
    helpers::to_value(pricing)
}

pub async fn update_model_pricing(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let model_id = helpers::required_str(args, "modelId")?.to_string();
    let display_name = helpers::required_str(args, "displayName")?.to_string();
    let input_cost = helpers::required_str(args, "inputCost")?.to_string();
    let output_cost = helpers::required_str(args, "outputCost")?.to_string();
    let cache_read_cost = helpers::required_str(args, "cacheReadCost")?.to_string();
    let cache_creation_cost = helpers::required_str(args, "cacheCreationCost")?.to_string();

    run_db_query(state, move |db| {
        cc_switch_lib::services::model_pricing::update_model_pricing(
            db,
            ModelPricingInfo {
                model_id,
                display_name,
                input_cost_per_million: input_cost,
                output_cost_per_million: output_cost,
                cache_read_cost_per_million: cache_read_cost,
                cache_creation_cost_per_million: cache_creation_cost,
            },
        )?;
        Ok(())
    })
    .await?;
    helpers::ok()
}

/// 批量更新模型定价（models.dev 自动同步仅触发一次历史成本回填）
pub async fn update_model_pricing_batch(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let entries_value = helpers::required_value(args, "entries")?;
    let entries: Vec<ModelPricingInfo> = helpers::parse_json(entries_value, "entries")?;

    let changed = run_db_query(state, move |db| {
        cc_switch_lib::services::model_pricing::update_model_pricing_batch(db, entries)
    })
    .await?;
    helpers::to_value(changed)
}

pub async fn get_models_dev_sync_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let sync_state = run_db_query(
        state,
        cc_switch_lib::services::model_pricing::get_models_dev_sync_state,
    )
    .await?;
    helpers::to_value(sync_state)
}

pub async fn save_models_dev_sync_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let config_value = helpers::required_value(args, "config")?;
    let config: cc_switch_lib::services::model_pricing::ModelsDevSyncConfig =
        helpers::parse_json(config_value, "config")?;

    run_db_query(state, move |db| {
        cc_switch_lib::services::model_pricing::save_models_dev_sync_config(db, config)
    })
    .await?;
    helpers::ok()
}

pub async fn record_models_dev_sync_result(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let synced_at = helpers::i64_or_default(args, "syncedAt");
    let error = helpers::optional_str_owned(args, "error");

    run_db_query(state, move |db| {
        cc_switch_lib::services::model_pricing::record_models_dev_sync_result(db, synced_at, error)
    })
    .await?;
    helpers::ok()
}

/// 拉取 models.dev 数据，走后端代理感知 HTTP 客户端，避免 WebView 直连在代理环境下超时
pub async fn fetch_models_dev(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let body = cc_switch_lib::services::model_pricing::fetch_models_dev().await?;
    Ok(Value::String(body))
}

pub async fn delete_model_pricing(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let model_id = helpers::required_str(args, "modelId")?.to_string();

    run_db_query(state, move |db| {
        cc_switch_lib::services::model_pricing::delete_model_pricing(db, &model_id)?;
        log::info!("已删除模型定价: {model_id}");
        Ok(())
    })
    .await?;
    helpers::ok()
}

/// 手动触发会话日志同步
pub async fn sync_session_usage(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let _guard = cc_switch_lib::services::session_usage::session_sync_mutex()
        .lock()
        .await;
    let result = tokio::task::spawn_blocking(move || {
        cc_switch_lib::services::session_usage::sync_all_unlocked(&db)
    })
    .await
    .map_err(|error| format!("会话用量同步任务失败: {error}"))?;
    helpers::to_value(result)
}

/// 会话日志扫描（后台定时或手动同步）最近一次完成的时间，毫秒时间戳；
/// 本次启动后还没扫过时为 `null`。
pub async fn get_session_usage_last_sync(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(cc_switch_lib::services::session_usage::last_sync_completed_at())
}

/// 备份数据库后，仅重建 Codex session 用量。锁覆盖 backup → reset → import
/// 整个序列，避免后台同步在清理和重导之间插入数据。
///
/// 与桌面版的差异：重建完成后不再 `usage_events::notify_log_recorded()`
/// （web 模式无 AppHandle emit，前端靠轮询/手动刷新）。
pub async fn rebuild_codex_usage(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let _guard = cc_switch_lib::services::session_usage::session_sync_mutex()
        .lock()
        .await;
    let result = tokio::task::spawn_blocking(move || {
        db.backup_database_file()?;
        db.reset_codex_usage()?;
        cc_switch_lib::services::session_usage_codex::sync_codex_usage(&db)
    })
    .await
    .map_err(|error| format!("Codex 用量重建任务失败: {error}"))?
    .map_err(|error| error.to_string())?;
    helpers::to_value(result)
}

/// 取 USD 对各显示币种的汇率：主源 open.er-api.com，失败退 floatrates.com。
/// 只用于金额换算显示；失败时前端保留上次缓存或手填的汇率。
pub async fn fetch_exchange_rates(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let rates = cc_switch_lib::services::exchange_rates::fetch_usd_rates()
        .await
        .map_err(|error| error.to_string())?;
    helpers::to_value(rates)
}

/// 查询官方订阅额度（web 模式移植）。
///
/// 桌面版对 `agy` / `grokbuild` 走 Tauri managed OAuth state 的带复用查询；
/// web 模式无 AppHandle，统一落到 `services::subscription::get_subscription_quota`，
/// 其内部同样分发到 `subscription_agy` / `subscription_grok`。成功快照写入
/// `UsageCache` 供托盘语义的消费者共享；emit 与托盘刷新在 web 模式跳过。
pub async fn get_subscription_quota(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let tool = helpers::required_str(args, "tool")?.to_string();

    let inner = cc_switch_lib::services::subscription::get_subscription_quota(&tool).await;
    if let Ok(snapshot) = &inner {
        if let Ok(app_type) = cc_switch_lib::AppType::from_str(&tool) {
            state
                .usage_cache
                .put_subscription(app_type, snapshot.clone());
        }
    }
    helpers::to_value(inner?)
}
