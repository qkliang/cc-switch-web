//! skills 领域路由（由 src-tauri/src/commands/skill.rs 对应命令移植）。
//!
//! v3.10.0+ 统一管理架构：SSOT 存储在 `~/.cc-switch/skills/`，按应用开关投影。
//! SkillService 里会做文件系统扫描 / 哈希 / 下载的关联函数都放到阻塞线程池执行；
//! `discover_available_for_db` / `discover_repo_for_db` 是 lib 的 pub(crate) 接口，
//! web 侧改用公开的 `discover_available_report` / `discover_repo`（仅少一项
//! 「HEAD 哨兵分支解析结果回写数据库」的副作用，不影响返回值）。

use super::helpers;
use crate::Managers;
use base64::Engine as _;
use cc_switch_lib::services::skill::{
    DiscoverableSkill, ImportSkillSelection, SkillDiscoveryResult, SkillRepo, SkillStorageLocation,
};
use cc_switch_lib::store::AppState;
use serde_json::Value;
use std::str::FromStr;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

/// `tauri::async_runtime::spawn_blocking` + `run_db_task` 的 web 版：把可能阻塞
/// （数据库连接锁、目录扫描、哈希）的任务放进 tokio 阻塞线程池。
async fn blocking_task<T, E, F>(task: F) -> Result<T, String>
where
    T: Send + 'static,
    E: std::fmt::Display + Send + 'static,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|e| format!("数据库任务失败: {e}"))?
        .map_err(|e| e.to_string())
}

/// 解析 app 参数字符串为 AppType
fn parse_app_type(app: &str) -> Result<cc_switch_lib::AppType, String> {
    cc_switch_lib::AppType::from_str(app).map_err(|_| format!("Invalid app type: {app}"))
}

/// CC Switch 目录下放 Skill 主副本的位置（改过配置目录就是改后的）
fn cc_switch_skills_dir() -> std::path::PathBuf {
    cc_switch_lib::config::get_app_config_dir().join("skills")
}

/// web 模式下用 xdg-open 代替桌面版 Tauri 的 revealItemInDir / opener
fn open_in_file_manager(path: &std::path::Path) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开文件夹失败: {e}"))
}

// ========== 仓库坐标校验（lib 内 validate_repo 是 pub(crate)，这里按同规则复刻） ==========

const GITHUB_HOST: &str = cc_switch_lib::services::skill::GITHUB_HOST;

fn is_valid_github_owner(owner: &str) -> bool {
    !owner.is_empty()
        && owner.len() <= 39
        && owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn is_valid_github_repo_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 100
        && name != "."
        && name != ".."
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn is_valid_git_branch(branch: &str) -> bool {
    // 空串和 "HEAD" 都是「用仓库默认分支」的哨兵值
    if branch.is_empty() || branch.eq_ignore_ascii_case("HEAD") {
        return true;
    }
    if branch.len() > 255 {
        return false;
    }
    if branch.starts_with('/') || branch.ends_with('/') || branch.contains("//") {
        return false;
    }
    if branch.contains("@{") {
        return false;
    }
    if branch
        .chars()
        .any(|c| c.is_ascii_control() || " ~^:?*[\\#%".contains(c))
    {
        return false;
    }
    branch.split('/').all(|segment| {
        !segment.is_empty()
            && !segment.starts_with('.')
            && !segment.ends_with('.')
            && !segment.ends_with(".lock")
    })
}

fn is_valid_gitlab_host(host: &str) -> bool {
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    if let Some(port) = port {
        if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    !name.is_empty()
        && name.len() <= 253
        && name != GITHUB_HOST
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

fn is_valid_gitlab_namespace(namespace: &str) -> bool {
    namespace.len() <= 512
        && namespace.split('/').count() <= 20
        && namespace.split('/').all(|segment| {
            !segment.is_empty()
                && segment.len() <= 255
                && segment != "."
                && segment != ".."
                && !segment.starts_with('-')
                && segment
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        })
}

/// 按主机分派的仓库坐标校验（与 SkillService::validate_repo 同规则）
fn validate_repo(repo: &SkillRepo) -> Result<(), String> {
    if repo.host == GITHUB_HOST {
        if !is_valid_github_owner(&repo.owner) || !is_valid_github_repo_name(&repo.name) {
            return Err(cc_switch_lib::error::format_skill_error(
                "INVALID_REPO_REF",
                &[("owner", &repo.owner), ("name", &repo.name)],
                Some("checkRepoUrl"),
            ));
        }
        if !is_valid_git_branch(&repo.branch) {
            return Err(cc_switch_lib::error::format_skill_error(
                "INVALID_REPO_REF",
                &[
                    ("owner", &repo.owner),
                    ("name", &repo.name),
                    ("branch", &repo.branch),
                ],
                Some("checkRepoUrl"),
            ));
        }
        return Ok(());
    }
    if !is_valid_gitlab_host(&repo.host)
        || !is_valid_gitlab_namespace(&repo.owner)
        || !is_valid_github_repo_name(&repo.name)
    {
        return Err(cc_switch_lib::error::format_skill_error(
            "INVALID_REPO_REF",
            &[("owner", &repo.owner), ("name", &repo.name)],
            Some("checkRepoUrl"),
        ));
    }
    if !is_valid_git_branch(&repo.branch) {
        return Err(cc_switch_lib::error::format_skill_error(
            "INVALID_REPO_REF",
            &[
                ("owner", &repo.owner),
                ("name", &repo.name),
                ("branch", &repo.branch),
            ],
            Some("checkRepoUrl"),
        ));
    }
    Ok(())
}

// ========== 统一管理命令 ==========

/// 获取所有已安装的 Skills（只读数据库，不扫描 SSOT 目录）
pub async fn get_installed_skills(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let skills = blocking_task(move || {
        cc_switch_lib::services::SkillService::get_all_installed(&db)
    })
    .await?;
    helpers::to_value(skills)
}

/// 刷新本地 Skill 的过期元数据（手动编辑 SKILL.md 后同步名称/描述/哈希）
pub async fn refresh_local_skill_metadata(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let count = blocking_task(move || {
        cc_switch_lib::services::SkillService::refresh_local_skill_metadata(&db)
    })
    .await?;
    helpers::to_value(count)
}

pub async fn get_skill_backups(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let entries =
        blocking_task(cc_switch_lib::services::SkillService::list_backups).await?;
    helpers::to_value(entries)
}

pub async fn delete_skill_backup(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let backup_id = helpers::required_str(args, "backupId")?.to_string();
    blocking_task(move || cc_switch_lib::services::SkillService::delete_backup(&backup_id)).await?;
    helpers::to_value(true)
}

/// 安装 Skill（新版统一安装）：`skill` 来自发现列表，安装后默认启用 `currentApp`
pub async fn install_skill_unified(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let skill: DiscoverableSkill = helpers::parse_json(helpers::required_value(args, "skill")?, "skill")?;
    let current_app = helpers::required_str(args, "currentApp")?.to_string();
    let app_type = parse_app_type(&current_app)?;
    let installed = managers
        .skill_service
        .install(&state.db, &skill, &app_type)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(installed)
}

/// 卸载 Skill（新版统一卸载）
pub async fn uninstall_skill_unified(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let db = state.db.clone();
    let result = blocking_task(move || {
        cc_switch_lib::services::SkillService::uninstall(&db, &id)
    })
    .await?;
    helpers::to_value(result)
}

pub async fn restore_skill_backup(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let backup_id = helpers::required_str(args, "backupId")?.to_string();
    let current_app = helpers::required_str(args, "currentApp")?.to_string();
    let app_type = parse_app_type(&current_app)?;
    let db = state.db.clone();
    let skill = blocking_task(move || {
        cc_switch_lib::services::SkillService::restore_from_backup(&db, &backup_id, &app_type)
    })
    .await?;
    helpers::to_value(skill)
}

pub async fn toggle_skill_app(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let app = helpers::required_str(args, "app")?.to_string();
    let enabled = helpers::optional_bool(args, "enabled").unwrap_or(false);
    let app_type = parse_app_type(&app)?;
    let db = state.db.clone();
    blocking_task(move || {
        cc_switch_lib::services::SkillService::toggle_app(&db, &id, &app_type, enabled)
    })
    .await?;
    helpers::to_value(true)
}

pub async fn scan_unmanaged_skills(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let unmanaged = blocking_task(move || {
        cc_switch_lib::services::SkillService::scan_unmanaged(&db)
    })
    .await?;
    helpers::to_value(unmanaged)
}

/// 从应用目录导入 Skills
pub async fn import_skills_from_apps(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let imports: Vec<ImportSkillSelection> =
        helpers::parse_json(helpers::required_value(args, "imports")?, "imports")?;
    let db = state.db.clone();
    let imported = blocking_task(move || {
        cc_switch_lib::services::SkillService::import_from_apps(&db, imports)
    })
    .await?;
    helpers::to_value(imported)
}

// ========== 发现功能命令 ==========

/// 发现可安装的 Skills（从仓库获取），并逐仓库报告没读到的仓库。
/// `forceRefresh` 为 true（手动刷新）时绕过按仓库的发现缓存。
pub async fn discover_available_skills(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let force_refresh = helpers::optional_bool(args, "forceRefresh").unwrap_or(false);
    let repos = state
        .db
        .get_skill_repos()
        .map_err(|e| e.to_string())?;
    let result = managers
        .skill_service
        .discover_available_report(repos, force_refresh)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(result)
}

/// 只发现一个已保存的仓库（添加、重新启用仓库后用，不重拉其它仓库）。
/// 仓库不存在或已停用时返回空结果。
pub async fn discover_repo_skills(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let owner = helpers::required_str(args, "owner")?.to_string();
    let name = helpers::required_str(args, "name")?.to_string();
    let repos = state
        .db
        .get_skill_repos()
        .map_err(|e| e.to_string())?;
    let Some(repo) = repos
        .into_iter()
        .find(|repo| repo.owner == owner && repo.name == name)
    else {
        return helpers::to_value(SkillDiscoveryResult::default());
    };
    let result = managers.skill_service.discover_repo(&repo).await;
    helpers::to_value(result)
}

/// 检查 Skills 更新，并逐仓库报告没读到的仓库
pub async fn check_skill_updates(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let result = managers
        .skill_service
        .check_updates_report(&state.db)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(result)
}

/// 立即重新同步：按数据库里的开关把 Skill 重新投影到各应用目录，逐应用返回结果
pub async fn resync_skills_to_apps(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let outcomes = tokio::task::spawn_blocking(move || {
        cc_switch_lib::services::SkillService::resync_all_apps(&db)
    })
    .await
    .map_err(|e| format!("重新同步 Skill 失败: {e}"))?;
    helpers::to_value(outcomes)
}

pub async fn update_skill(
    state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let id = helpers::required_str(args, "id")?.to_string();
    let skill = managers
        .skill_service
        .update_skill(&state.db, &id)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(skill)
}

/// 迁移 Skill 存储位置
pub async fn migrate_skill_storage(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let target: SkillStorageLocation =
        helpers::parse_json(helpers::required_value(args, "target")?, "target")?;
    let db = state.db.clone();
    let result =
        blocking_task(move || cc_switch_lib::services::SkillService::migrate_storage(&db, target))
            .await?;
    helpers::to_value(result)
}

/// 「存储与同步」里显示的 CC Switch 目录路径
pub async fn get_cc_switch_skills_dir(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(Value::String(
        cc_switch_skills_dir().to_string_lossy().to_string(),
    ))
}

/// 在系统文件管理器里打开 CC Switch 目录下的 Skills 目录（不存在就先建）
pub async fn open_cc_switch_skills_dir(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let dir = cc_switch_skills_dir();
    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {e}"))?;
    }
    open_in_file_manager(&dir)?;
    helpers::to_value(true)
}

/// 在系统文件管理器里打开某个已安装 Skill 的主副本目录
pub async fn open_skill_dir(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let directory = helpers::required_str(args, "directory")?.to_string();
    let dir = cc_switch_lib::services::SkillService::get_installed_skill_dir(&directory)
        .map_err(|e| e.to_string())?;
    if !dir.is_dir() {
        return Err(format!("目录不存在: {}", dir.display()));
    }
    open_in_file_manager(&dir)?;
    helpers::to_value(true)
}

/// 搜索 skills.sh 公共目录（lib 内实现走共享 HTTP 客户端调用 skills.sh API）
pub async fn search_skills_sh(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let query = helpers::optional_str(args, "query").unwrap_or("").to_string();
    let limit = helpers::usize_or_default(args, "limit").unwrap_or(0);
    let offset = helpers::usize_or_default(args, "offset").unwrap_or(0);
    let result = cc_switch_lib::services::SkillService::search_skills_sh(&query, limit, offset)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(result)
}

// ========== 仓库管理命令 ==========

pub async fn get_skill_repos(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let db = state.db.clone();
    let repos = blocking_task(move || db.get_skill_repos()).await?;
    helpers::to_value(repos)
}

pub async fn add_skill_repo(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let mut repo: SkillRepo = helpers::parse_json(helpers::required_value(args, "repo")?, "repo")?;
    // 主机名不分大小写，统一存小写；校验只认规范形式。
    repo.host = repo.host.trim().to_ascii_lowercase();
    // host/owner/name/branch 会被拼进归档下载 URL，非法值当场报错而不是沉淀进表。
    validate_repo(&repo)?;
    let db = state.db.clone();
    blocking_task(move || db.save_skill_repo(&repo)).await?;
    helpers::to_value(true)
}

pub async fn remove_skill_repo(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let owner = helpers::required_str(args, "owner")?.to_string();
    let name = helpers::required_str(args, "name")?.to_string();
    let db = state.db.clone();
    blocking_task(move || db.delete_skill_repo(&owner, &name)).await?;
    helpers::to_value(true)
}

// ========== 仓库访问令牌（#9666） ==========
//
// 令牌按主机存在本机（钥匙串或 0600 文件），不进数据库、不随同步。
// 读钥匙串会起子进程，都放到阻塞线程里做。

/// 设置了访问令牌的主机（不含令牌本身）
pub async fn get_skill_repo_tokens(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let service = managers.skill_service.clone();
    let list = tokio::task::spawn_blocking(move || service.repo_token_list())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    helpers::to_value(list)
}

/// 保存（覆盖）一台主机的访问令牌，返回规范化后的主机名
pub async fn set_skill_repo_token(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let host = helpers::required_str(args, "host")?.to_string();
    let token = helpers::required_str(args, "token")?.to_string();
    let service = managers.skill_service.clone();
    let normalized = tokio::task::spawn_blocking(move || service.set_repo_token(&host, &token))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(Value::String(normalized))
}

/// 删除一台主机的访问令牌，返回规范化后的主机名
pub async fn delete_skill_repo_token(
    _state: &Arc<AppState>,
    managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let host = helpers::required_str(args, "host")?.to_string();
    let service = managers.skill_service.clone();
    let normalized = tokio::task::spawn_blocking(move || service.delete_repo_token(&host))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    Ok(Value::String(normalized))
}

/// 从 ZIP 文件安装 Skills；目录名已被占用的如实列在 `skipped` 里（#3749）。
///
/// 桌面版收文件选择器给出的路径；web 前端还可以把 ZIP 内容以 `zipBase64` 传入，
/// 先落到临时文件再走同一条安装路径。
pub async fn install_skills_from_zip(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    // 前端经 Tauri 兼容层传 camelCase；path 参数容忍 filePath / file_path 两种键
    let file_path = helpers::optional_str_owned(args, "filePath")
        .or_else(|| helpers::optional_str_owned(args, "file_path"));

    // zipBase64 提供时优先：base64 解码后写进临时文件
    let temp_path = match helpers::optional_str(args, "zipBase64") {
        Some(b64) => {
            let cleaned: String = b64.chars().filter(|c| !c.is_whitespace()).collect();
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(cleaned.as_bytes())
                .map_err(|e| format!("Invalid zipBase64: {e}"))?;
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "cc-switch-web-skill-{}-{nanos}.zip",
                std::process::id()
            ));
            std::fs::write(&path, &bytes).map_err(|e| format!("写入临时 ZIP 文件失败: {e}"))?;
            Some(path)
        }
        None => None,
    };

    let file_path = match temp_path.clone() {
        Some(path) => path.to_string_lossy().to_string(),
        None => file_path.ok_or_else(|| "Missing required argument: filePath".to_string())?,
    };
    let current_app = helpers::required_str(args, "currentApp")?.to_string();
    let app_type = parse_app_type(&current_app)?;
    let db = state.db.clone();

    let result = blocking_task(move || {
        let path = std::path::Path::new(&file_path);
        cc_switch_lib::services::SkillService::install_from_zip(&db, path, &app_type)
    })
    .await;

    // 用完即删临时文件（成功失败都清）
    if let Some(path) = temp_path {
        let _ = std::fs::remove_file(path);
    }

    let result = result?;
    helpers::to_value(result)
}
