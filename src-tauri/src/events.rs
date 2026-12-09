//! 事件发射垫片。
//!
//! desktop（Tauri）模式下 `AppEventHandle` 就是 `tauri::AppHandle`，事件发给前端
//! WebView；web-server 模式（无 Tauri 依赖）退化为 no-op——前端通过 HTTP 轮询和
//! React Query 失效策略刷新界面，不依赖后端推送。

use serde_json::Value;

/// 可向后端前端发事件的"应用句柄"类型别名。
#[cfg(feature = "desktop")]
pub type AppEventHandle = tauri::AppHandle;

/// web 模式下的空实现：emit 直接丢弃。
#[cfg(not(feature = "desktop"))]
#[derive(Clone, Debug, Default)]
pub struct NoopEventHandle;

#[cfg(not(feature = "desktop"))]
impl NoopEventHandle {
    pub fn emit(&self, event: &str, _payload: Value) {
        log::debug!("web 模式丢弃事件 {event}");
    }
}

#[cfg(not(feature = "desktop"))]
pub type AppEventHandle = NoopEventHandle;

/// 向可选句柄发事件；句柄缺失或失败都不影响调用方（仅记日志）。
pub fn emit_opt(handle: Option<&AppEventHandle>, event: &str, payload: Value) {
    if let Some(handle) = handle {
        emit_to(handle, event, payload);
    }
}

/// 向句柄发事件；失败仅记日志，不上抛。
#[cfg(feature = "desktop")]
pub fn emit_to(handle: &AppEventHandle, event: &str, payload: Value) {
    use tauri::Emitter;
    if let Err(error) = tauri::Emitter::emit(handle, event, payload) {
        log::warn!("发送事件 {event} 失败: {error}");
    }
}

#[cfg(not(feature = "desktop"))]
pub fn emit_to(handle: &AppEventHandle, event: &str, payload: Value) {
    handle.emit(event, payload);
}
