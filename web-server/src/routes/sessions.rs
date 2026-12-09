//! sessions 领域路由（由 src-tauri/src/commands/session_manager.rs 对应命令移植）。
//!
//! 会话扫描 / 解析 / 删除 / 正文搜索 / 分块读取全部走 `cc_switch_lib::session_manager`
//! 的同源实现，阻塞工作放进 tokio 阻塞线程池。桌面专属能力在 web 模式的替代：
//! - `stream_session_messages` 的 Channel 分块 → 一次返回全部 chunk 的 JSON 数组
//!   （每个 chunk 的序列化形状与 `TranscriptChunk` 完全一致：`type` 标签 + camelCase 字段）
//! - `get_session_image` 的 tauri `Response` 原始字节 → base64 字符串
//! - `reveal_session_path` 的 revealItemInDir → xdg-open（文件打开所在目录）
//! - `launch_session_terminal` 的 launch_terminal → 直接在候选终端模拟器里
//!   `sh -c` 执行恢复命令（lib 的 launch_terminal 在非 macOS 上直接报错）

use super::helpers;
use crate::Managers;
use base64::Engine as _;
use cc_switch_lib::session_manager::DeleteSessionRequest;
use cc_switch_lib::session_manager::{self, cache, content, model::TranscriptChunk, search};
use cc_switch_lib::store::AppState;
use serde_json::Value;
use std::sync::Arc;

type RouteResult = Result<Value, String>;

/// 可能阻塞（会话目录扫描、transcript 解析、索引 SQLite）的任务放进阻塞线程池
async fn blocking<F, T>(task: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|e| format!("后台任务失败: {e}"))?
}

fn optional_u32(args: Option<&Value>, key: &str) -> Option<u32> {
    args.and_then(|a| a.get(key))
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
}

fn optional_str_vec(args: Option<&Value>, key: &str) -> Option<Vec<String>> {
    args.and_then(|a| a.get(key))
        .filter(|v| !v.is_null())
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(String::from))
                .collect()
        })
}

/// web 模式没有 uuid 依赖；`begin_search` 只用它区分并发请求，时间戳够用
fn generate_request_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("web-{}-{nanos:x}", std::process::id())
}

// ========== 会话列表 / 索引 ==========

pub async fn list_sessions(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let sessions = tokio::task::spawn_blocking(session_manager::scan_sessions)
        .await
        .map_err(|e| format!("Failed to scan sessions: {e}"))?;
    helpers::to_value(sessions)
}

/// web 模式下搜索是同步跑在 HTTP 请求里的，请求返回后不存在可取消的任务；
/// 仍转发到 lib 的取消登记（对未返回的旧请求无害），恒返回 true。
pub async fn cancel_session_content_search(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    if let Some(request_id) = helpers::optional_str_owned(args, "requestId") {
        search::cancel_search(&request_id);
    }
    Ok(Value::Bool(true))
}

/// 在消息正文里搜索，按会话聚合；`providerIds` 为空时不按应用过滤。
/// 桌面版带 requestId 的取消状态机 + 进度事件；web 模式同步跑完直接返回结果。
pub async fn search_session_content(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let query = helpers::required_str(args, "query")?.to_string();
    let provider_ids = optional_str_vec(args, "providerIds");
    let limit = helpers::usize_or_default(args, "limit").unwrap_or(search::DEFAULT_LIMIT);
    let request_id =
        helpers::optional_str_owned(args, "requestId").unwrap_or_else(generate_request_id);

    blocking(move || {
        let request = search::begin_search(request_id);
        search::search(&query, provider_ids, limit, request)
    })
    .await
    .and_then(helpers::to_value)
}

/// 删除会话正文索引文件（关闭「搜索消息正文」时调用）
pub async fn clear_session_index(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    blocking(search::clear).await?;
    Ok(Value::Bool(true))
}

// ========== 消息读取 ==========

/// 一次性返回全部消息（兼容旧前端；「复制整段」等一次性场景也用它）。走解析缓存。
pub async fn get_session_messages(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let source_path = helpers::required_str(args, "sourcePath")?.to_string();

    blocking(move || {
        let loaded = session_manager::load_transcript(&provider_id, &source_path)?;
        helpers::to_value(&loaded.transcript.messages)
    })
    .await
}

/// 分块读取会话。桌面版经 Channel 依次发 Header → Messages… → Done；web 模式把
/// 全部 chunk 收进一个 JSON 数组一次返回（chunk 形状与 `TranscriptChunk` 一致）。
pub async fn stream_session_messages(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let source_path = helpers::required_str(args, "sourcePath")?.to_string();

    blocking(move || {
        let loaded = session_manager::load_transcript(&provider_id, &source_path)?;
        let transcript = loaded.transcript;
        let mut chunks = Vec::new();
        chunks.push(helpers::to_value(TranscriptChunk::Header {
            total: transcript.messages.len(),
            turns: &transcript.turns,
            cached: loaded.cached,
            parse_ms: loaded.parse_ms,
        })?);
        for (start, end) in cache::chunk_ranges(&transcript.message_bytes) {
            chunks.push(helpers::to_value(TranscriptChunk::Messages {
                start,
                messages: &transcript.messages[start..end],
            })?);
        }
        chunks.push(helpers::to_value(TranscriptChunk::Done {
            payload_bytes: transcript.approx_bytes as u64,
        })?);
        Ok(Value::Array(chunks))
    })
    .await
}

/// 按 [`ContentRef`] 取工具输出 / 参数 / 思考 / diff 全文，按字符分页（默认且最多 512K 字符一页）。
pub async fn get_session_block_content(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let source_path = helpers::required_str(args, "sourcePath")?.to_string();
    let content_ref =
        helpers::parse_json(helpers::required_value(args, "contentRef")?, "contentRef")?;
    let offset = optional_u32(args, "offset");
    let limit = optional_u32(args, "limit");

    blocking(move || {
        let source = content::validate_source(&provider_id, &source_path)?;
        let full = content::resolve_content_ref(&source, &content_ref)?;
        helpers::to_value(content::paginate(&full, offset, limit))
    })
    .await
}

/// 读取会话图片的原始字节。桌面版返回 tauri `Response`（原始字节）；web 模式的
/// invoke 只能回 JSON，这里返回 base64 编码的字符串，前端按 `mediaType` 解码成 Blob。
pub async fn get_session_image(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let source_path = helpers::required_str(args, "sourcePath")?.to_string();
    let image = helpers::parse_json(helpers::required_value(args, "image")?, "image")?;

    blocking(move || {
        let source = content::validate_source(&provider_id, &source_path)?;
        let bytes = content::load_image(&source, &image)?;
        Ok(Value::String(
            base64::engine::general_purpose::STANDARD.encode(bytes),
        ))
    })
    .await
}

// ========== 终端 / 文件管理器 ==========

/// POSIX 单引号转义（与 lib `session_manager::terminal::shell_escape` 同规则；
/// 那边是 pub(crate)，web 侧复刻）。
fn shell_escape(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// 全局代理是否带用户名 / 密码（lib 用 url::Url 判断；web 侧轻量解析等价替代）
fn proxy_url_has_credentials(url: &str) -> bool {
    let Some((_scheme, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    authority
        .split_once('@')
        .is_some_and(|(userinfo, _)| !userinfo.is_empty())
}

/// lib `services::claude_account::login::global_proxy_env` 的复刻（那边是
/// pub(crate)）：`socks` 为 true 时也传 SOCKS5（给 Go 写的 agy），否则只传 http(s)。
fn proxy_env_vars(url: &str, socks: bool) -> Vec<(&'static str, String)> {
    let url = url.trim();
    let scheme = url.split("://").next().unwrap_or("").to_ascii_lowercase();
    let url = match scheme.as_str() {
        "http" | "https" => url.to_string(),
        "socks5" if socks => url.to_string(),
        "socks5h" if socks => format!("socks5{}", &url["socks5h".len()..]),
        _ => return Vec::new(),
    };
    let mut vars: Vec<(&'static str, String)> =
        ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"]
            .into_iter()
            .map(|key| (key, url.clone()))
            .collect();
    // 用户自己设了 NO_PROXY 就沿用，没设才补上本机地址（与桌面版 `|_| go_client` 一致：
    // Go 客户端不补 NO_PROXY）
    if !socks {
        for key in ["NO_PROXY", "no_proxy"] {
            vars.push((key, "localhost,127.0.0.1,::1".to_string()));
        }
    }
    vars
}

/// 把设置里的全局代理加在恢复命令前面（`NAME=值 命令`）。桌面版 `with_resume_proxy`
/// 的复刻：带凭据的代理不加，免得凭据露在屏幕和历史里；agy（Go）也传 SOCKS5。
fn with_resume_proxy(command: &str) -> String {
    let Some(url) = cc_switch_lib::proxy::http_client::get_current_proxy_url() else {
        return command.to_string();
    };
    if proxy_url_has_credentials(url.trim()) {
        log::info!("全局代理带凭据，恢复会话的命令里不加代理");
        return command.to_string();
    }
    let go_client = command.trim_start().starts_with("agy ");
    let vars = proxy_env_vars(&url, go_client);
    if vars.is_empty() {
        return command.to_string();
    }
    let assignments: Vec<String> = vars
        .iter()
        .map(|(name, value)| format!("{name}={}", shell_escape(value)))
        .collect();
    format!("{} {command}", assignments.join(" "))
}

/// 候选终端与其「其余参数整段当 argv 执行」的标志（复刻桌面版
/// `linux_terminal_candidates` 的候选列表）。
fn terminal_candidates(preferred: Option<&str>) -> Vec<(String, Vec<&'static str>)> {
    let default_terminals: [(&str, Vec<&'static str>); 15] = [
        ("gnome-terminal", vec!["--"]),
        ("konsole", vec!["-e"]),
        ("xfce4-terminal", vec!["-x"]),
        ("mate-terminal", vec!["--"]),
        ("lxterminal", vec!["-e"]),
        ("alacritty", vec!["-e"]),
        ("kitty", vec!["-e"]),
        ("ghostty", vec!["-e"]),
        ("ptyxis", vec!["--"]),
        ("kgx", vec!["--"]),
        ("terminator", vec!["-x"]),
        ("wezterm", vec!["start", "--"]),
        ("foot", vec![]),
        ("x-terminal-emulator", vec!["-e"]),
        ("xdg-terminal-exec", vec!["--"]),
    ];

    let mut list = Vec::new();
    if let Some(preferred) = preferred {
        let pref_args = default_terminals
            .iter()
            .find(|(name, _)| *name == preferred)
            .map(|(_, args)| args.clone())
            .unwrap_or_else(|| vec!["-e"]);
        list.push((preferred.to_string(), pref_args));
    }
    for (name, args) in default_terminals {
        if Some(name) != preferred {
            list.push((name.to_string(), args));
        }
    }
    list
}

fn command_exists(cmd: &str) -> bool {
    for dir in ["/usr/bin", "/bin", "/usr/local/bin"] {
        if std::path::Path::new(dir).join(cmd).exists() {
            return true;
        }
    }
    std::process::Command::new("which")
        .arg(cmd)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 在候选终端模拟器里 `sh -c` 执行恢复命令；桌面版把启动环境写进 0700 脚本，
/// web 模式直接把 native-shell 传入的桌面环境变量（DISPLAY、XAUTHORITY…）
/// 注入子进程。spawn 成功即返回，不等终端退出。
fn spawn_terminal(command: &str, cwd: Option<&str>) -> Result<(), String> {
    if command.trim().is_empty() {
        return Err("Resume command is empty".to_string());
    }
    let shell_cmd = match cwd {
        Some(dir) if !dir.trim().is_empty() => {
            format!("cd {} && {}", shell_escape(dir), command)
        }
        _ => command.to_string(),
    };
    let envs = crate::terminal_env();

    let preferred = cc_switch_lib::settings::get_preferred_terminal();
    let mut last_error = String::from("未找到可用的终端");
    for (terminal, args) in terminal_candidates(preferred.as_deref()) {
        if !command_exists(&terminal) {
            continue;
        }
        let result = std::process::Command::new(&terminal)
            .args(&args)
            .arg("sh")
            .arg("-c")
            .arg(&shell_cmd)
            .envs(&envs)
            .spawn();
        match result {
            Ok(_) => return Ok(()),
            Err(e) => last_error = format!("执行 {terminal} 失败: {e}"),
        }
    }
    Err(last_error)
}

/// 在用户选定的终端里恢复一个会话。
///
/// 与桌面版的差异：
/// - Antigravity 第三方 Key 会话的「补 Key 再恢复」路径（`agy_direct::key_resume_target`
///   与 `open_agy_resume_terminal`）依赖 lib 的 pub(crate) 启动装配，web 模式拿不到，
///   这里按原命令直接在终端里执行；官方登录会话不受影响
/// - lib 的 `launch_terminal` 在非 macOS 上直接报错，web 模式按桌面版 Linux 的
///   候选终端列表自行 spawn
pub async fn launch_session_terminal(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let command = helpers::required_str(args, "command")?.to_string();
    let cwd = helpers::optional_str_owned(args, "cwd");
    let _custom_config = helpers::optional_str_owned(args, "customConfig");

    let command = with_resume_proxy(&command);

    tokio::task::spawn_blocking(move || spawn_terminal(&command, cwd.as_deref()))
        .await
        .map_err(|e| format!("Failed to launch terminal: {e}"))??;

    Ok(Value::Bool(true))
}

/// 在文件管理器中显示某个已存在的文件或目录。桌面版用 revealItemInDir 定位条目；
/// web 模式用 xdg-open：目录直接打开，文件打开所在目录。
pub async fn reveal_session_path(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let path = helpers::required_str(args, "path")?.to_string();

    tokio::task::spawn_blocking(move || {
        let resolved = content::resolve_reveal_path(&path)?;
        let target = if resolved.is_dir() {
            resolved
        } else {
            resolved
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or(resolved)
        };
        std::process::Command::new("xdg-open")
            .arg(&target)
            .envs(crate::terminal_env())
            .spawn()
            .map(|_| ())
            .map_err(|_| "无法在文件管理器中显示该路径".to_string())
    })
    .await
    .map_err(|e| format!("Failed to reveal path: {e}"))??;

    Ok(Value::Bool(true))
}

// ========== 删除 ==========

pub async fn delete_session(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let session_id = helpers::required_str(args, "sessionId")?.to_string();
    let source_path = helpers::required_str(args, "sourcePath")?.to_string();

    let deleted =
        blocking(move || session_manager::delete_session(&provider_id, &session_id, &source_path))
            .await?;
    Ok(Value::Bool(deleted))
}

pub async fn delete_sessions(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let items: Vec<DeleteSessionRequest> =
        helpers::parse_json(helpers::required_value(args, "items")?, "items")?;

    let outcomes = tokio::task::spawn_blocking(move || session_manager::delete_sessions(&items))
        .await
        .map_err(|e| format!("Failed to delete sessions: {e}"))?;
    helpers::to_value(outcomes)
}
