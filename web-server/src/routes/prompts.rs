//! prompts 领域路由（由 src-tauri/src/commands/prompt.rs 对应命令移植）。

use super::helpers;
use crate::Managers;
use cc_switch_lib::prompt::Prompt;
use cc_switch_lib::prompt_files::{display_path, prompt_dir, prompt_file_path};
use cc_switch_lib::services::pi_prompt_files::{
    PiPromptFileKind, PiPromptFileService, PiPromptTemplateService,
};
use cc_switch_lib::services::prompt::PromptService;
use cc_switch_lib::store::AppState;
use serde_json::Value;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

pub async fn get_prompts(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let prompts = PromptService::get_prompts(state, app).map_err(|e| e.to_string())?;
    helpers::to_value(prompts)
}

pub async fn upsert_prompt(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let id = helpers::required_str(args, "id")?;
    let prompt_value = helpers::required_value(args, "prompt")?;
    let prompt: Prompt = helpers::parse_json(prompt_value, "prompt")?;
    PromptService::upsert_prompt(state, app, id, prompt).map_err(|e| e.to_string())?;
    helpers::ok()
}

pub async fn delete_prompt(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let id = helpers::required_str(args, "id")?;
    PromptService::delete_prompt(state, app, id).map_err(|e| e.to_string())?;
    helpers::ok()
}

pub async fn enable_prompt(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let id = helpers::required_str(args, "id")?;
    PromptService::enable_prompt(state, app, id).map_err(|e| e.to_string())?;
    helpers::ok()
}

/// 导入应用当前 live 提示词文件的内容，返回新提示词的 id。
pub async fn import_prompt_from_file(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let id = PromptService::import_from_file(state, app).map_err(|e| e.to_string())?;
    Ok(Value::String(id))
}

pub async fn get_current_prompt_file_content(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let content = PromptService::get_current_file_content(app).map_err(|e| e.to_string())?;
    helpers::to_value(content)
}

/// 提示词目标文件的位置：`path` 是完整路径（复制用），`displayPath` 把主目录写成 `~`（显示用）。
pub async fn get_prompt_file_location(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let path = prompt_file_path(&app).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "path": path.to_string_lossy(),
        "displayPath": display_path(&path),
    }))
}

/// 在系统文件管理器里打开应用提示词文件所在的目录（不存在就先建）。
/// Web 模式下用 xdg-open 代替桌面版的 host_open。
pub async fn open_prompt_folder(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = helpers::parse_app_type(args)?;
    let prompt_folder = prompt_dir(&app).map_err(|e| e.to_string())?;

    if !prompt_folder.is_dir() {
        std::fs::create_dir_all(&prompt_folder).map_err(|e| format!("创建目录失败: {e}"))?;
    }

    std::process::Command::new("xdg-open")
        .arg(&prompt_folder)
        .spawn()
        .map_err(|e| format!("打开文件夹失败: {e}"))?;

    Ok(Value::Bool(true))
}

fn parse_pi_prompt_file_kind(args: Option<&Value>) -> Result<PiPromptFileKind, String> {
    let value = helpers::required_value(args, "kind")?;
    helpers::parse_json(value, "kind")
}

pub async fn get_pi_prompt_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let kind = parse_pi_prompt_file_kind(args)?;
    let snapshot = PiPromptFileService::read(kind).map_err(|e| e.to_string())?;
    helpers::to_value(snapshot)
}

pub async fn replace_pi_prompt_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let kind = parse_pi_prompt_file_kind(args)?;
    let expected_revision = helpers::required_str(args, "expectedRevision")?;
    // 允许空内容（清空文件是合法操作），所以不走会过滤空串的 required_str。
    let content = helpers::required_value(args, "content")?
        .as_str()
        .ok_or("Missing required argument: content")?
        .to_string();
    let snapshot = PiPromptFileService::replace(kind, expected_revision, &content)
        .map_err(|e| e.to_string())?;
    helpers::to_value(snapshot)
}

pub async fn delete_pi_prompt_file(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let kind = parse_pi_prompt_file_kind(args)?;
    let expected_revision = helpers::required_str(args, "expectedRevision")?;
    let deleted =
        PiPromptFileService::delete(kind, expected_revision).map_err(|e| e.to_string())?;
    Ok(Value::Bool(deleted))
}

pub async fn list_pi_prompt_templates(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let templates = PiPromptTemplateService::list().map_err(|e| e.to_string())?;
    helpers::to_value(templates)
}

pub async fn upsert_pi_prompt_template(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let slug = helpers::required_str(args, "slug")?.to_string();
    let original_slug = helpers::optional_str_owned(args, "originalSlug");
    let expected_revision = helpers::required_str(args, "expectedRevision")?.to_string();
    // 允许空内容，所以不走会过滤空串的 required_str。
    let content = helpers::required_value(args, "content")?
        .as_str()
        .ok_or("Missing required argument: content")?
        .to_string();
    let template = PiPromptTemplateService::upsert(
        &slug,
        original_slug.as_deref(),
        &expected_revision,
        &content,
    )
    .map_err(|e| e.to_string())?;
    helpers::to_value(template)
}

pub async fn delete_pi_prompt_template(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let slug = helpers::required_str(args, "slug")?.to_string();
    let expected_revision = helpers::required_str(args, "expectedRevision")?.to_string();
    let deleted =
        PiPromptTemplateService::delete(&slug, &expected_revision).map_err(|e| e.to_string())?;
    Ok(Value::Bool(deleted))
}
