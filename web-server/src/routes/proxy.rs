//! proxy 领域路由（由 src-tauri/src/commands/{proxy,failover,global_proxy}.rs 对应命令移植）。
//!
//! 本地路由的启停、直连/路由/聚合模式切换、故障转移队列和全局出站代理。
//! 桌面专属副作用（托盘菜单重建、`provider-switched` 等事件）在 Web 模式下丢弃。
//!
//! 个别底层函数（`codex_client_catalog` 的守护进程重启/确认、Antigravity 的可路由性判断）
//! 在库内是 `pub(crate)`，这里按源码语义用 std/tokio 进程 API 等价复刻。

use base64::Engine as _;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::helpers;
use crate::Managers;
use cc_switch_lib::live::engine::DeviceStore;
use cc_switch_lib::live::project::agy::{row_wire_protocol, AgyProjection};
use cc_switch_lib::mode::{controller, current, operation, state as mode_state};
use cc_switch_lib::provider::Provider;
use cc_switch_lib::proxy::{http_client, providers, CircuitBreakerConfig};
use cc_switch_lib::store::AppState;
use cc_switch_lib::{codex_config, config, settings, AppType};

type RouteResult = Result<Value, String>;

// ==================== 应用类型校验（同 commands 侧的 require_* 辅助） ====================

fn app_type_from(args: Option<&Value>, key: &str) -> Result<AppType, String> {
    let raw = helpers::required_str(args, key)?;
    AppType::from_str(raw).map_err(|error| format!("无效的应用类型: {error}"))
}

/// 有 `proxy_config` 行的应用：重试、熔断、故障转移这些设置只对它们有意义。
fn require_proxy_app_str(app_type: &str) -> Result<AppType, String> {
    let app =
        AppType::from_str(app_type).map_err(|error| format!("无效的应用类型: {error}"))?;
    if !app.spec().local_proxy {
        return Err(format!("{} 不支持本地路由", app.as_str()));
    }
    Ok(app)
}

fn require_proxy_app(args: Option<&Value>) -> Result<AppType, String> {
    let raw = helpers::required_str(args, "appType")?;
    require_proxy_app_str(raw)
}

/// 有直连 / 路由模式的应用（含 Claude Desktop）：进出路由、换路由、看模式。
fn require_mode_app(args: Option<&Value>) -> Result<AppType, String> {
    let app = app_type_from(args, "appType")?;
    if !app.spec().route_mode {
        return Err(format!("{} 不支持本地路由", app.as_str()));
    }
    Ok(app)
}

/// 有代理数据面的应用：能加入故障转移队列。
fn require_failover_app(args: Option<&Value>) -> Result<AppType, String> {
    let app = app_type_from(args, "appType")?;
    if !app.spec().local_proxy {
        return Err(format!("{} 不支持故障转移", app.as_str()));
    }
    Ok(app)
}

// ==================== 故障转移资格判断（复刻 provider_router 内部逻辑） ====================

fn agy_official(provider: &Provider) -> bool {
    provider.has_official_category()
        || provider
            .meta
            .as_ref()
            .and_then(|meta| meta.partner_promotion_key.as_deref())
            == Some("google-official")
}

/// Antigravity 的官方卡、没填 Key 或用了自定义 CA 的卡只能直连，进不了故障转移队列。
fn agy_can_route(provider: &Provider) -> bool {
    !agy_official(provider) && {
        let projection = AgyProjection::of(&provider.settings_config, false);
        !projection.is_login() && !projection.exclusive.contains_key("caCertPath")
    }
}

/// Codex Official 请求带所选账号的原生 Authorization 头，不能参与故障转移。
fn provider_supports_failover(app: &AppType, provider: &Provider) -> bool {
    match app {
        AppType::Codex => !providers::is_codex_official_provider(provider),
        AppType::Agy => agy_can_route(provider),
        _ => true,
    }
}

fn require_failover_provider(
    db: &cc_switch_lib::Database,
    app: &AppType,
    provider_id: &str,
) -> Result<Provider, String> {
    let provider = db
        .get_provider_by_id(provider_id, app)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("供应商不存在: {provider_id}"))?;
    if !provider_supports_failover(app, &provider) {
        return Err(match app {
            AppType::Agy => {
                "这张卡只能直连（官方订阅、没填 Key 或用了自定义 CA 证书），不能加入故障转移队列"
                    .to_string()
            }
            _ => "Codex Official 账号卡不支持自动故障转移".to_string(),
        });
    }
    // Antigravity 的队列只收和路由那家同协议的卡（选家时也会跳过，防止之后换了路由留下的）。
    if *app == AppType::Agy {
        let route = current::provider_for(db, app, current::Purpose::InUse)
            .map_err(|error| error.to_string())?
            .filter(|id| id != provider_id)
            .and_then(|id| db.get_provider_by_id(&id, app).ok().flatten())
            .filter(agy_can_route);
        if let Some(route) = route {
            if row_wire_protocol(&route.settings_config)
                != row_wire_protocol(&provider.settings_config)
            {
                return Err(
                    "这张卡的协议和路由那家不同：Antigravity 一个网关只能用一种协议，不能加入故障转移队列"
                        .to_string(),
                );
            }
        }
    }
    Ok(provider)
}

// ==================== 全局出站代理（commands/global_proxy.rs） ====================

/// 写库和应用代理要按同一顺序完成，避免运行态与数据库记录不一致。
static PROXY_UPDATE: Mutex<()> = Mutex::new(());

/// Inspect the selected outbound route without persisting or changing it.
pub async fn diagnose_ip(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let url = helpers::required_str(args, "url")?;
    helpers::to_value(cc_switch_lib::services::ip_diagnostics::diagnose(url).await?)
}

/// 获取全局代理 URL：null 表示直连。
pub async fn get_global_proxy_url(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let result = state.db.get_global_proxy_url().map_err(|e| e.to_string())?;
    helpers::to_value(result)
}

/// 设置全局代理 URL：非空启用，空字符串清除（直连）。先验证 → 写 DB → 再应用。
pub async fn set_global_proxy_url(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let url = args
        .and_then(|a| a.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let url_opt = if url.trim().is_empty() {
        None
    } else {
        Some(url.as_str())
    };

    // 1. 先验证代理配置是否有效（不应用）
    http_client::validate_proxy(url_opt)?;

    let stored = url_opt.map(str::to_owned);
    let _update = PROXY_UPDATE
        .lock()
        .map_err(|_| "Failed to lock global proxy update".to_string())?;
    state
        .db
        .set_global_proxy_url(stored.as_deref())
        .map_err(|e| e.to_string())?;
    http_client::apply_proxy(stored.as_deref())?;

    Ok(json!({ "success": true }))
}

/// 代理测试结果
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ProxyTestResult {
    /// 是否连接成功
    success: bool,
    /// 延迟（毫秒）
    latency_ms: u64,
    /// 错误信息
    error: Option<String>,
}

struct ProxyEndpoint {
    socks5: bool,
    auth: Option<(String, String)>,
    host: String,
    port: u16,
}

fn parse_proxy_url(url: &str) -> Result<ProxyEndpoint, String> {
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| format!("Invalid proxy URL: {url}"))?;
    let socks5 = match scheme.to_ascii_lowercase().as_str() {
        "socks5" | "socks5h" => true,
        "http" | "https" => false,
        other => {
            return Err(format!(
                "Invalid proxy URL: unsupported scheme {other}"
            ))
        }
    };
    let authority = match rest.find('/') {
        Some(index) => &rest[..index],
        None => rest,
    };
    let (auth, hostport) = match authority.rsplit_once('@') {
        Some((auth, host)) => (Some(auth), host),
        None => (None, authority),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((host, port)) => (
            host.trim_start_matches('[').trim_end_matches(']').to_string(),
            port.parse::<u16>()
                .map_err(|_| "Invalid proxy URL: bad port".to_string())?,
        ),
        None => (
            hostport.trim_start_matches('[').trim_end_matches(']').to_string(),
            if socks5 { 1080 } else { 80 },
        ),
    };
    if host.is_empty() {
        return Err(format!("Invalid proxy URL: {url}"));
    }
    let auth = auth.map(|auth| match auth.split_once(':') {
        Some((user, pass)) => (user.to_string(), pass.to_string()),
        None => (auth.to_string(), String::new()),
    });
    Ok(ProxyEndpoint {
        socks5,
        auth,
        host,
        port,
    })
}

/// 经 HTTP 代理对目标发 CONNECT：拿到 2xx 就算通。
fn connect_via_http_proxy(
    stream: &mut TcpStream,
    target: &str,
    auth: &Option<(String, String)>,
) -> Result<(), String> {
    use std::io::{Read, Write};

    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some((user, pass)) = auth {
        let credentials =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        request.push_str(&format!("Proxy-Authorization: Basic {credentials}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).map_err(|e| e.to_string())?;

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(0) => return Err("代理连接被关闭".to_string()),
            Ok(_) => head.push(byte[0]),
            Err(e) => return Err(e.to_string()),
        }
        if head.len() > 8192 {
            return Err("代理响应过长".to_string());
        }
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    let status = head.split_whitespace().nth(1).unwrap_or_default();
    let code: u16 = status.parse().map_err(|_| {
        format!(
            "代理响应异常: {}",
            head.lines().next().unwrap_or_default()
        )
    })?;
    if (200..300).contains(&code) {
        Ok(())
    } else {
        Err(format!("代理返回状态码 {code}"))
    }
}

/// SOCKS5 握手（可选用户名/密码认证）+ CONNECT 到目标域名。
fn connect_via_socks5(
    stream: &mut TcpStream,
    target: &str,
    auth: &Option<(String, String)>,
) -> Result<(), String> {
    use std::io::{Read, Write};

    let methods: &[u8] = if auth.is_some() { &[0x00, 0x02] } else { &[0x00] };
    stream
        .write_all(&[0x05, methods.len() as u8])
        .and_then(|_| stream.write_all(methods))
        .map_err(|e| e.to_string())?;
    let mut reply = [0u8; 2];
    stream.read_exact(&mut reply).map_err(|e| e.to_string())?;
    if reply[0] != 0x05 {
        return Err("SOCKS5 握手失败".to_string());
    }
    match reply[1] {
        0x00 => {}
        0x02 => {
            let (user, pass) = auth.as_ref().expect("auth checked above");
            let mut payload = vec![0x01u8, user.len() as u8];
            payload.extend_from_slice(user.as_bytes());
            payload.push(pass.len() as u8);
            payload.extend_from_slice(pass.as_bytes());
            stream.write_all(&payload).map_err(|e| e.to_string())?;
            let mut result = [0u8; 2];
            stream.read_exact(&mut result).map_err(|e| e.to_string())?;
            if result[1] != 0x00 {
                return Err("SOCKS5 认证失败".to_string());
            }
        }
        _ => return Err("SOCKS5 代理不接受提供的认证方式".to_string()),
    }

    let (host, port_text) = target
        .split_once(':')
        .ok_or_else(|| "invalid test target".to_string())?;
    let port: u16 = port_text
        .parse()
        .map_err(|_| "invalid test target".to_string())?;
    let mut request = vec![0x05u8, 0x01, 0x00, 0x03, host.len() as u8];
    request.extend_from_slice(host.as_bytes());
    request.push((port >> 8) as u8);
    request.push((port & 0xff) as u8);
    stream.write_all(&request).map_err(|e| e.to_string())?;

    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).map_err(|e| e.to_string())?;
    if reply[1] != 0x00 {
        return Err(format!("SOCKS5 连接失败（代码 {}）", reply[1]));
    }
    let trailing = match reply[3] {
        0x01 => 4 + 2,
        0x03 => {
            let mut len_byte = [0u8; 1];
            stream
                .read_exact(&mut len_byte)
                .map_err(|e| e.to_string())?;
            len_byte[0] as usize + 2
        }
        0x04 => 16 + 2,
        _ => return Err("SOCKS5 响应异常".to_string()),
    };
    let mut rest = vec![0u8; trailing];
    stream.read_exact(&mut rest).map_err(|e| e.to_string())?;
    Ok(())
}

/// 测试代理连接：通过指定的代理 URL 对多个测试目标建 CONNECT 隧道，任一成功即可用。
pub async fn test_proxy_url(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let url = args
        .and_then(|a| a.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if url.trim().is_empty() {
        return Err("Proxy URL is empty".to_string());
    }
    let endpoint = parse_proxy_url(&url)?;

    let result = tokio::task::spawn_blocking(move || -> ProxyTestResult {
        let start = Instant::now();
        let mut last_error = None;

        for target in ["api.anthropic.com:443", "www.google.com:443", "httpbin.org:443"] {
            let outcome = (|| -> Result<(), String> {
                let addr = std::net::ToSocketAddrs::to_socket_addrs(&(
                    endpoint.host.as_str(),
                    endpoint.port,
                ))
                .map_err(|e| e.to_string())?
                .next()
                .ok_or_else(|| "无法解析代理地址".to_string())?;
                let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(10))
                    .map_err(|e| e.to_string())?;
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .map_err(|e| e.to_string())?;
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .map_err(|e| e.to_string())?;
                if endpoint.socks5 {
                    connect_via_socks5(&mut stream, target, &endpoint.auth)
                } else {
                    connect_via_http_proxy(&mut stream, target, &endpoint.auth)
                }
            })();
            match outcome {
                Ok(()) => {
                    return ProxyTestResult {
                        success: true,
                        latency_ms: start.elapsed().as_millis() as u64,
                        error: None,
                    };
                }
                Err(error) => last_error = Some(error),
            }
        }

        ProxyTestResult {
            success: false,
            latency_ms: start.elapsed().as_millis() as u64,
            error: Some(
                last_error.unwrap_or_else(|| "All test targets failed".to_string()),
            ),
        }
    })
    .await
    .map_err(|e| format!("后台线程异常退出: {e}"))?;

    helpers::to_value(result)
}

/// 检测到的代理信息
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DetectedProxy {
    /// 代理 URL
    url: String,
    /// 代理类型 (http/socks5)
    proxy_type: String,
    /// 端口
    port: u16,
}

/// 常见代理端口配置：(端口, 主要类型, 是否同时支持 http 和 socks5)
const PROXY_PORTS: &[(u16, &str, bool)] = &[
    (7890, "http", true),     // Clash (mixed mode)
    (7891, "socks5", false),  // Clash SOCKS only
    (1080, "socks5", false),  // 通用 SOCKS5
    (8080, "http", false),    // 通用 HTTP
    (8888, "http", false),    // Charles/Fiddler
    (3128, "http", false),    // Squid
    (10808, "socks5", false), // V2Ray SOCKS
    (10809, "http", false),   // V2Ray HTTP
];

/// 扫描本地代理：检测常见端口是否有代理服务在运行。
pub async fn scan_local_proxies(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let found = tokio::task::spawn_blocking(|| {
        let mut found = Vec::new();
        for &(port, primary_type, is_mixed) in PROXY_PORTS {
            let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into();
            if TcpStream::connect_timeout(&addr, Duration::from_millis(100)).is_ok() {
                found.push(DetectedProxy {
                    url: format!("{primary_type}://127.0.0.1:{port}"),
                    proxy_type: primary_type.to_string(),
                    port,
                });
                // 对于 mixed 端口，同时添加另一种协议
                if is_mixed {
                    let alt_type = if primary_type == "http" {
                        "socks5"
                    } else {
                        "http"
                    };
                    found.push(DetectedProxy {
                        url: format!("{alt_type}://127.0.0.1:{port}"),
                        proxy_type: alt_type.to_string(),
                        port,
                    });
                }
            }
        }
        found
    })
    .await
    .unwrap_or_default();
    helpers::to_value(found)
}

// ==================== 代理服务器启停与模式控制（commands/proxy.rs） ====================

/// 启动代理服务器（仅启动服务，不接管 Live 配置）
pub async fn start_proxy_server(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(state.proxy_service.start().await?)
}

/// 停止代理服务器（仅停止服务，不恢复/清理 Live 接管状态）
pub async fn stop_proxy_server(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let takeover = state.proxy_service.get_takeover_status().await?;
    if takeover.claude
        || takeover.codex
        || takeover.gemini
        || takeover.grokbuild
        || takeover.claude_desktop
    {
        return Err(
            "仍有应用处于代理接管状态，请先在设置中关闭对应应用接管后再停止本地路由。".to_string(),
        );
    }
    state.proxy_service.stop().await?;
    helpers::ok()
}

/// 关闭本地路由：所有应用退回直连，再停止代理服务器
pub async fn stop_proxy_with_restore(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    controller::exit_all(state).await?;
    helpers::ok()
}

pub async fn get_proxy_takeover_status(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(state.proxy_service.get_takeover_status().await?)
}

/// 为指定应用进入 / 退出代理模式。`stack` 为真时进入的是 Stack 模式（和路由模式二选一），
/// `route` 是确认框里选的路由目标；退出时两者都不看。
pub async fn set_proxy_takeover_for_app(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_mode_app(args)?;
    let enabled = helpers::optional_bool(args, "enabled").unwrap_or(false);
    let stack = helpers::optional_bool(args, "stack");
    let route = helpers::optional_str_owned(args, "route");
    if enabled {
        controller::enter_with_route(state, &app, stack.unwrap_or(false), route.as_deref())
            .await?;
    } else {
        controller::exit(state, &app).await?;
    }
    helpers::ok()
}

/// 应用页模式行用：生效的模式、路由目标（直连时是上次路由的那家）、直连那家。
pub async fn get_app_mode(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_mode_app(args)?;
    let state = state.clone();
    let view = tokio::task::spawn_blocking(move || controller::app_mode_view(&state, &app))
        .await
        .map_err(|e| format!("读取应用模式任务失败: {e}"))??;
    helpers::to_value(view)
}

/// 指定路由目标（聚合模式下是默认那家）。直连模式下只记下来，下次进入路由 / 聚合模式时用
/// 它；已经在路由 / 聚合模式时当场生效。
pub async fn set_proxy_route(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_mode_app(args)?;
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let result = controller::set_route(state, &app, &provider_id).await?;
    helpers::to_value(result)
}

/// 启动时没能接上代理、已退回直连的应用（取一次就清空）。
pub async fn take_startup_attach_failures(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(controller::take_startup_attach_failures())
}

/// 设置里在路由和 Stack 之间换的时候：处于另一种模式（`stack` 为真是 Stack 模式）的
/// Claude Code、Codex 先退回直连。返回退回直连的应用。
pub async fn exit_proxy_apps_in_mode(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let stack = helpers::bool_or_default(args, "stack", false);
    helpers::to_value(controller::exit_apps_in_mode(state, stack).await?)
}

/// Stack 模型：名单里的每一家和它发布的模型 id，以及还在用旧模型列表的 Codex 客户端
pub async fn get_proxy_stack(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_mode_app(args)?;
    helpers::to_value(controller::stack_view_with_clients(state, &app).await?)
}

// ==================== Codex 守护进程 / 模型目录（复刻 codex_client_catalog） ====================

const CODEX_NO_CATALOG: &str = "none";
const CODEX_ACK_FILENAME: &str = "codex-client-ack.json";
const CODEX_DEFAULT_SHUTDOWN_GRACE_SECS: u64 = 60;
const CODEX_MAX_SHUTDOWN_GRACE_SECS: u64 = 300;
const CODEX_RESTART_MARGIN: Duration = Duration::from_secs(75);

/// `ps` 的 etime：`[[dd-]hh:]mm:ss`，换成秒。
fn parse_etime(value: &str) -> Option<u64> {
    let (days, clock) = match value.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, value),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut secs = 0u64;
    for part in parts {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(days * 86_400 + secs)
}

/// `pid etime command` 一行。
fn split_ps_row(line: &str) -> Option<(u32, u64, &str)> {
    let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
    let (etime, command) = rest.trim_start().split_once(char::is_whitespace)?;
    Some((
        pid.parse().ok()?,
        parse_etime(etime)?,
        command.trim_start(),
    ))
}

/// 命令行里可执行文件 `codex`（`codex` 或 `…/codex`）之后的部分。
fn after_codex_executable(command: &str) -> Option<&str> {
    const NAME: &str = "codex";
    let mut from = 0;
    while let Some(found) = command[from..].find(NAME) {
        let start = from + found;
        let end = start + NAME.len();
        let rest = &command[end..];
        if (start == 0 || command[..start].ends_with('/'))
            && (rest.is_empty() || rest.starts_with(' '))
        {
            return Some(rest);
        }
        from = end;
    }
    None
}

/// `…/codex [-c 键=值 …] app-server …` 且带着 `--managed-daemon`（托管守护进程本体，
/// 不是 `app-server daemon …` 这类管理子命令）。
fn is_managed_daemon_command(command: &str) -> bool {
    let Some(rest) = after_codex_executable(command) else {
        return false;
    };
    let mut words = rest.split_whitespace();
    let subcommand = loop {
        match words.next() {
            Some("-c") | Some("--config") => {
                if words.next().is_none() {
                    return false;
                }
            }
            Some(flag) if flag.starts_with('-') => {}
            Some(word) => break word,
            None => return false,
        }
    };
    if subcommand != "app-server" {
        return false;
    }
    let rest: Vec<&str> = words.collect();
    if matches!(rest.first(), Some(&"daemon") | Some(&"proxy")) {
        return false;
    }
    rest.contains(&"--managed-daemon")
}

/// 守护进程自己记的 pid（`<Codex 目录>/app-server-daemon/daemon.pid`）。
fn read_codex_daemon_pid(codex_dir: &Path) -> Option<u32> {
    let bytes = std::fs::read(codex_dir.join("app-server-daemon").join("daemon.pid")).ok()?;
    let record: Value = serde_json::from_slice(&bytes).ok()?;
    let pid = record.get("pid")?.as_u64()?;
    u32::try_from(pid).ok()
}

/// 托管守护进程现在是否在跑（`ps` 进程表 + `daemon.pid` 对 pid）。
fn managed_daemon_running(codex_dir: &Path) -> bool {
    let Some(daemon_pid) = read_codex_daemon_pid(codex_dir) else {
        return false;
    };
    let output = std::process::Command::new("ps")
        .args(["-ww", "-Ao", "pid=,etime=,command="])
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let table = String::from_utf8_lossy(&output.stdout);
    for line in table.lines() {
        let Some((pid, _elapsed, command)) = split_ps_row(line) else {
            continue;
        };
        if pid == daemon_pid && is_managed_daemon_command(command) {
            return true;
        }
    }
    false
}

/// 守护进程的停机宽限期（`app-server-daemon/settings.json` 的 `shutdownGraceSeconds`）
/// 加上起新进程的余量。
fn codex_restart_timeout(codex_dir: &Path) -> Duration {
    let grace = std::fs::read(codex_dir.join("app-server-daemon").join("settings.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|settings| settings.get("shutdownGraceSeconds")?.as_u64())
        .unwrap_or(CODEX_DEFAULT_SHUTDOWN_GRACE_SECS)
        .min(CODEX_MAX_SHUTDOWN_GRACE_SECS);
    Duration::from_secs(grace) + CODEX_RESTART_MARGIN
}

/// 执行 `codex app-server daemon restart`，超时强杀。
fn run_codex_restart(
    codex_dir: &Path,
    timeout: Duration,
) -> Result<(bool, String, String), String> {
    use std::io::Read;
    use std::process::Stdio;

    let mut child = std::process::Command::new("codex")
        .args(["app-server", "daemon", "restart"])
        .env("CODEX_HOME", codex_dir)
        .current_dir(codex_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("启动 codex 失败: {e}"))?;

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(
                        "重启 Codex 守护进程超时 (Timed out restarting the Codex daemon)"
                            .to_string(),
                    );
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e.to_string()),
        }
    };

    let mut stdout = String::new();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    Ok((status.success(), stdout, stderr))
}

/// 用户确认之后重启托管守护进程：Codex 自己的 `codex app-server daemon restart`。守护进程
/// 没在跑就什么都不做。返回 serde 序列化 `RestartOutcome` 的形式（`"Restarted"` /
/// `"NotRunning"`）。
fn restart_codex_daemon_blocking() -> Result<&'static str, String> {
    let codex_dir = codex_config::get_codex_config_dir();
    if !managed_daemon_running(&codex_dir) {
        return Ok("NotRunning");
    }
    let (success, stdout, stderr) =
        run_codex_restart(&codex_dir, codex_restart_timeout(&codex_dir))?;
    if !success {
        let detail = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        return Err(if detail.is_empty() {
            "重启 Codex 守护进程失败 (Failed to restart the Codex daemon)".to_string()
        } else {
            format!("重启 Codex 守护进程失败 (Failed to restart the Codex daemon): {detail}")
        });
    }
    // `codex app-server daemon` 的子命令在 stdout 最后一行打一个 JSON（codex-rs LifecycleOutput）。
    let status = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .and_then(|value| {
            value
                .get("status")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    Ok(match status.as_deref() {
        Some("notRunning") => "NotRunning",
        _ => "Restarted",
    })
}

/// 重启 Codex 的托管守护进程（`codex` TUI 连的那个），让它重读模型目录。会中断守护进程里
/// 正在运行的任务，只在用户确认之后调。
pub async fn restart_codex_app_server_daemon(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let outcome = tokio::task::spawn_blocking(restart_codex_daemon_blocking)
        .await
        .map_err(|error| format!("后台线程异常退出: {error}"))??;
    Ok(Value::String(outcome.to_string()))
}

fn codex_config_text() -> String {
    std::fs::read(codex_config::get_codex_config_path())
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// `cli_auth_credentials_store` 是否仍是 `file`（或没配）：只有 file 存储有可跟踪的文件登录。
fn codex_auth_store_is_file(config_text: &str) -> bool {
    if !config_text.contains("cli_auth_credentials_store") {
        return true;
    }
    for line in config_text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("cli_auth_credentials_store") {
            let Some(value) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"');
            return matches!(value, "" | "file");
        }
    }
    false
}

/// 从原生 auth.json 的 id_token 提取跨刷新稳定的用户身份（`sub:<subject>`）。
fn codex_id_token_subject(id_token: &str) -> Option<String> {
    let mut segments = id_token.split('.');
    let header = segments.next()?;
    let payload = segments.next()?;
    segments.next()?;
    if segments.next().is_some() {
        return None;
    }
    let header: Value = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(header)
        .ok()
        .and_then(|decoded| serde_json::from_slice(&decoded).ok())?;
    header
        .get("alg")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())?;
    let claims: Value = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .ok()
        .and_then(|decoded| serde_json::from_slice(&decoded).ok())?;
    claims
        .get("sub")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|subject| format!("sub:{subject}"))
}

/// 新启动的 Codex 现在会读到的目录：`config.toml` 顶层指向 CC Switch 的目录时是文件内容的
/// hash，否则是 `none`。
fn codex_current_fingerprint(config_text: &str) -> String {
    if !cc_switch_lib::live::project::codex::live_catalog_is_ours(config_text) {
        return CODEX_NO_CATALOG.to_string();
    }
    std::fs::read(codex_config::get_codex_model_catalog_path())
        .map(|bytes| cc_switch_lib::live::engine::sha256_hex(&bytes))
        .unwrap_or_else(|_| CODEX_NO_CATALOG.to_string())
}

/// 只跟踪 file 存储里的稳定身份，不持久化 token。
fn codex_current_login_fingerprint(config_text: &str) -> Option<String> {
    if !codex_auth_store_is_file(config_text) {
        return None;
    }
    let bytes = std::fs::read(codex_config::get_codex_auth_path()).ok()?;
    let auth: Value = serde_json::from_slice(&bytes).ok()?;
    let account = auth.pointer("/tokens/account_id")?.as_str()?;
    if account.trim().is_empty() {
        return None;
    }
    let user = auth
        .pointer("/tokens/id_token")
        .and_then(Value::as_str)
        .and_then(codex_id_token_subject);
    let bytes = serde_json::to_vec(&(account, user)).ok()?;
    Some(cc_switch_lib::live::engine::sha256_hex(&bytes))
}

/// 用户关掉「Codex 可能还在用旧的」提示：记下现在的模型目录和文件登录，同一份不再提示。
fn acknowledge_codex_clients_blocking() -> Result<(), String> {
    let store = DeviceStore::for_device();
    let config_text = codex_config_text();
    let ack = json!({
        "catalog": codex_current_fingerprint(&config_text),
        "login": codex_current_login_fingerprint(&config_text),
    });
    if let Err(error) = config::write_json_file(&store.file(CODEX_ACK_FILENAME), &ack) {
        log::warn!("记录 Codex 客户端提示的确认失败: {error}");
    }
    Ok(())
}

pub async fn acknowledge_codex_stale_clients(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    tokio::task::spawn_blocking(acknowledge_codex_clients_blocking)
        .await
        .map_err(|error| format!("后台线程异常退出: {error}"))??;
    helpers::ok()
}

/// Codex 聚合的模型被别的模型目录挡住时，改用 CC Switch 生成的目录。返回之后还剩的提示。
pub async fn adopt_codex_stack_catalog(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let notice = controller::adopt_codex_stack_catalog(state).await?;
    helpers::to_value(notice)
}

/// Stack 模型：把一家加入或移出名单（`enabled` 是目标值）。成功时返回客户端看不到或看不全
/// Stack 模型的提示；失败时错误体是 `{partial, message}` 的 JSON 文本，`partial` 为真表示
/// 已部分写入，下次操作或重启 CC Switch 时补完。
pub async fn set_proxy_stack_member(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = match require_mode_app(args) {
        Ok(app) => app,
        Err(message) => {
            let error = json!({ "partial": false, "message": message });
            return Err(error.to_string());
        }
    };
    let provider_id = helpers::required_str(args, "providerId")?.to_string();
    let enabled = helpers::optional_bool(args, "enabled").unwrap_or(false);
    match controller::set_stack_member(state, &app, &provider_id, enabled).await {
        Ok(notice) => helpers::to_value(notice),
        Err(error) => Err(serde_json::to_string(&error)
            .unwrap_or_else(|_| error.message.clone())),
    }
}

// ==================== 状态与配置 ====================

pub async fn get_proxy_status(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    helpers::to_value(state.proxy_service.get_status().await?)
}

/// 获取全局代理配置（代理开关、监听地址、端口、日志开关）
pub async fn get_global_proxy_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    let config = state
        .db
        .get_global_proxy_config()
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(config)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GlobalProxyConfigInput {
    #[serde(default)]
    proxy_enabled: bool,
    #[serde(default)]
    listen_address: String,
    #[serde(default)]
    listen_port: u16,
    #[serde(default)]
    enable_logging: bool,
}

/// 更新全局代理配置（四行镜像写，各应用自己的重试和超时不碰）。服务在跑时地址或端口变了
/// 就重启，再按新地址重写接上路由的客户端。
pub async fn update_global_proxy_config(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let input: GlobalProxyConfigInput = helpers::parse_json(
        helpers::required_value(args, "config")?,
        "global proxy config",
    )?;

    let mut config = state
        .db
        .get_global_proxy_config()
        .await
        .map_err(|e| e.to_string())?;
    config.proxy_enabled = input.proxy_enabled;
    config.listen_address = input.listen_address;
    config.listen_port = input.listen_port;
    config.enable_logging = input.enable_logging;

    let restarted = state.proxy_service.update_global_config(&config).await?;
    if restarted {
        controller::resync_routes(state).await?;
    }
    helpers::ok()
}

/// 获取客户端地址：写进客户端配置的代理主机，空表示按监听地址推。
pub async fn get_proxy_client_host(
    _state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    _args: Option<&Value>,
) -> RouteResult {
    Ok(Value::String(
        settings::get_proxy_client_host().unwrap_or_default(),
    ))
}

/// 保存客户端地址，再按新地址重写接上路由的客户端，不用重启服务。
pub async fn set_proxy_client_host(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let host = args
        .and_then(|a| a.get("host"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    settings::set_proxy_client_host(host)
        .map_err(|e| e.to_string())?;
    controller::resync_routes(state).await?;
    helpers::ok()
}

/// 获取指定应用的代理配置（enabled、auto_failover、超时、熔断器等）
pub async fn get_proxy_config_for_app(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_proxy_app(args)?;
    let config = state
        .db
        .get_proxy_config_for_app(&app)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(config)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppProxyConfigInput {
    app_type: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    auto_failover_enabled: bool,
    #[serde(default)]
    max_retries: u32,
    #[serde(default)]
    streaming_first_byte_timeout: u32,
    #[serde(default)]
    streaming_idle_timeout: u32,
    #[serde(default)]
    non_streaming_timeout: u32,
    #[serde(default)]
    circuit_failure_threshold: u32,
    #[serde(default)]
    circuit_success_threshold: u32,
    #[serde(default)]
    circuit_timeout_seconds: u32,
    #[serde(default)]
    circuit_error_rate_threshold: f64,
    #[serde(default)]
    circuit_min_requests: u32,
}

/// 更新指定应用的代理配置。`enabled` 是模式的镜像，只由进入 / 退出代理改写；运行中的
/// 熔断器配置热更新。
pub async fn update_proxy_config_for_app(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let input: AppProxyConfigInput = helpers::parse_json(
        helpers::required_value(args, "config")?,
        "app proxy config",
    )?;
    let app = require_proxy_app_str(&input.app_type)?;

    let guard = state.proxy_service.lock_switch_for_app(app.as_str()).await;
    operation::settle(&state.db, app.as_str()).map_err(|e| e.to_string())?;

    let mut config = state
        .db
        .get_proxy_config_for_app(&app)
        .await
        .map_err(|e| e.to_string())?;
    config.auto_failover_enabled = input.auto_failover_enabled;
    config.max_retries = input.max_retries;
    config.streaming_first_byte_timeout = input.streaming_first_byte_timeout;
    config.streaming_idle_timeout = input.streaming_idle_timeout;
    config.non_streaming_timeout = input.non_streaming_timeout;
    config.circuit_failure_threshold = input.circuit_failure_threshold;
    config.circuit_success_threshold = input.circuit_success_threshold;
    config.circuit_timeout_seconds = input.circuit_timeout_seconds;
    config.circuit_error_rate_threshold = input.circuit_error_rate_threshold;
    config.circuit_min_requests = input.circuit_min_requests;
    // `enabled` 是模式的镜像，只由进入 / 退出代理改写。
    config.enabled = current::is_proxy(&app);

    let circuit_config = CircuitBreakerConfig::from(&config);
    state
        .db
        .update_proxy_config_for_app(config)
        .await
        .map_err(|e| e.to_string())?;
    drop(guard);

    state
        .proxy_service
        .update_circuit_breaker_config_for_app(&app, circuit_config)
        .await?;
    helpers::ok()
}

/// 获取指定应用的计费模式来源（`response` / `request`）。
pub async fn get_pricing_model_source(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = app_type_from(args, "appType")?;
    let source = state
        .db
        .get_pricing_model_source(&app)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Value::String(source))
}

/// 设置指定应用的计费模式来源。
pub async fn set_pricing_model_source(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = app_type_from(args, "appType")?;
    let value = helpers::required_str(args, "value")?;
    state
        .db
        .set_pricing_model_source(&app, value)
        .await
        .map_err(|e| e.to_string())?;
    helpers::ok()
}

/// 获取供应商健康状态（卡片上的健康/熔断展示）。
pub async fn get_provider_health(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_mode_app(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    let health = state
        .db
        .get_provider_health(provider_id, &app)
        .await
        .map_err(|e| e.to_string())?;
    helpers::to_value(health)
}

// ==================== 故障转移队列（commands/failover.rs） ====================

/// 获取故障转移队列。Codex / Antigravity 的队列还要滤掉不支持故障转移的卡。
pub async fn get_failover_queue(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_failover_app(args)?;
    let queue = state.db.get_failover_queue(&app).map_err(|e| e.to_string())?;
    if !matches!(app, AppType::Codex | AppType::Agy) {
        return helpers::to_value(queue);
    }
    let rows = state
        .db
        .get_provider_rows(&app)
        .map_err(|e| e.to_string())?
        .into_readable("故障转移队列");
    let filtered: Vec<_> = queue
        .into_iter()
        .filter(|item| {
            rows.get(&item.provider_id)
                .is_some_and(|provider| provider_supports_failover(&app, provider))
        })
        .collect();
    helpers::to_value(filtered)
}

/// 添加供应商到故障转移队列。
pub async fn add_to_failover_queue(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_failover_app(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    require_failover_provider(&state.db, &app, provider_id)?;
    state
        .db
        .add_to_failover_queue(&app, provider_id)
        .map_err(|e| e.to_string())?;
    helpers::ok()
}

/// 从故障转移队列移除供应商（DB 清健康状态，运行中路由丢掉它的熔断器）。
pub async fn remove_from_failover_queue(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_failover_app(args)?;
    let provider_id = helpers::required_str(args, "providerId")?;
    state
        .proxy_service
        .remove_from_failover_queue(&app, provider_id)
        .await
        .map_err(|e| e.to_string())?;
    helpers::ok()
}

/// 获取指定应用的自动故障转移开关状态（从 proxy_config 表读取）
pub async fn get_auto_failover_enabled(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_failover_app(args)?;
    let enabled = state
        .db
        .get_proxy_config_for_app(&app)
        .await
        .map_err(|e| e.to_string())?
        .auto_failover_enabled;
    Ok(json!(enabled))
}

/// 开启故障转移时切到队列 P1。调用方持有切换锁。聚合模式不做故障转移，切换在锁内拒绝。
async fn switch_route_for_failover_locked(
    state: &Arc<AppState>,
    app: &AppType,
    provider_id: &str,
) -> Result<(), String> {
    if !app.spec().route_mode {
        return Err(format!("{} 不支持本地路由", app.as_str()));
    }
    let target = state
        .db
        .get_provider_by_id(provider_id, app)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("供应商不存在: {provider_id}"))?;
    controller::reject_unsupported_official(app, &target)?;
    if current::is_proxy(app) {
        let stack =
            mode_state::stack(&DeviceStore::for_device(), app.as_str())
                .map_err(|e| e.to_string())?;
        if stack.enabled {
            return Err(
                "聚合模式不做故障转移，请先换回路由模式 (The Aggregation mode has no failover; switch back to the routing mode first)"
                    .to_string(),
            );
        }
    }
    controller::switch_route_locked(state, app, &target)
        .await
        .map(|_| ())
}

/// 设置指定应用的自动故障转移开关状态（写入 proxy_config 表）。开启时队列为空会把当前
/// 供应商自动加入作为 P1 并先切过去，成功后才写开关，避免脏状态。
///
/// 注意：关闭故障转移时不会清除队列，队列内容会保留供下次开启时使用。
pub async fn set_auto_failover_enabled(
    state: &Arc<AppState>,
    _managers: &Arc<Managers>,
    args: Option<&Value>,
) -> RouteResult {
    let app = require_failover_app(args)?;
    let enabled = helpers::bool_or_default(args, "enabled", false);
    log::info!(
        "[Failover] Setting auto_failover_enabled: app_type='{}', enabled={enabled}",
        app.as_str()
    );
    let guard = state.proxy_service.lock_switch_for_app(app.as_str()).await;
    operation::settle(&state.db, app.as_str()).map_err(|e| e.to_string())?;

    // 读取当前配置
    let mut config = state
        .db
        .get_proxy_config_for_app(&app)
        .await
        .map_err(|e| e.to_string())?;

    if enabled && !current::is_proxy(&app) {
        return Err("需要先让该应用进入路由模式，再开启故障转移".to_string());
    }

    // 队列为空时把当前供应商自动加入作为 P1，避免用户陷入"必须先加队列才能开启"的死锁
    let mut auto_added_provider_id: Option<String> = None;
    let p1_provider_id = if enabled {
        let rows = state
            .db
            .get_provider_rows(&app)
            .map_err(|e| e.to_string())?
            .into_readable("开启故障转移");
        let filter_queue = |queue: Vec<cc_switch_lib::database::FailoverQueueItem>| {
            queue
                .into_iter()
                .filter(|item| {
                    rows.get(&item.provider_id)
                        .is_some_and(|provider| provider_supports_failover(&app, provider))
                })
                .collect::<Vec<_>>()
        };

        let mut queue = filter_queue(
            state
                .db
                .get_failover_queue(&app)
                .map_err(|e| e.to_string())?,
        );

        if queue.is_empty() {
            let current_id = current::provider_for(
                &state.db,
                &app,
                current::Purpose::InUse,
            )
            .map_err(|e| e.to_string())?;

            let Some(current_id) = current_id else {
                return Err(
                    "故障转移队列为空，且未设置当前供应商，无法开启故障转移".to_string(),
                );
            };

            require_failover_provider(&state.db, &app, &current_id)?;

            state
                .db
                .add_to_failover_queue(&app, &current_id)
                .map_err(|e| e.to_string())?;
            auto_added_provider_id = Some(current_id);

            queue = filter_queue(
                state
                    .db
                    .get_failover_queue(&app)
                    .map_err(|e| e.to_string())?,
            );
        }

        queue
            .first()
            .map(|item| item.provider_id.clone())
            .ok_or_else(|| "故障转移队列为空，无法开启故障转移".to_string())?
    } else {
        String::new()
    };

    // 开启前先切到 P1。只有切换成功后才写入 auto_failover_enabled=true，
    // 避免 P1 不可切换（例如 official provider）时留下“开关已开但目标未切”的脏状态。
    // Stack 模式不做故障转移，切换在锁内拒绝。
    if enabled {
        if let Err(e) =
            switch_route_for_failover_locked(state, &app, &p1_provider_id).await
        {
            if let Some(provider_id) = auto_added_provider_id {
                let _ = state
                    .proxy_service
                    .remove_from_failover_queue(&app, &provider_id)
                    .await;
            }
            return Err(e);
        }
    }

    // 更新 auto_failover_enabled 字段（enabled 是模式的镜像，保持和模式一致）
    config.auto_failover_enabled = enabled;
    config.enabled = current::is_proxy(&app);

    // 写回数据库
    state
        .db
        .update_proxy_config_for_app(config)
        .await
        .map_err(|e| e.to_string())?;
    drop(guard);

    Ok(json!({ "success": true }))
}
