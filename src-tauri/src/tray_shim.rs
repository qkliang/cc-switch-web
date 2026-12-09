//! 托盘门控垫片。
//!
//! desktop（Tauri）模式下直接转发 `crate::tray` 的真实实现；web-server 模式
//! （无 Tauri 依赖）退化为 no-op / 默认值——web 前端没有系统托盘，托盘语言
//! 相关的文案兜底用英文。上游同步时新增托盘公共入口应在此登记。

#[cfg(feature = "desktop")]
pub(crate) use crate::tray::{
    detect_system_tray_language, provider_needs_routing, refresh_tray_menu,
    schedule_tray_status_check, tray_language,
};

#[cfg(not(feature = "desktop"))]
pub(crate) fn refresh_tray_menu(_app: &crate::events::AppEventHandle) {}

#[cfg(not(feature = "desktop"))]
pub(crate) fn schedule_tray_status_check(_app: &crate::events::AppEventHandle) {}

#[cfg(not(feature = "desktop"))]
pub(crate) fn tray_language() -> String {
    "en".to_string()
}

#[cfg(not(feature = "desktop"))]
pub(crate) fn detect_system_tray_language() -> &'static str {
    "en"
}

#[cfg(not(feature = "desktop"))]
pub(crate) fn provider_needs_routing(_app: &crate::app_config::AppType, _provider: &crate::provider::Provider) -> bool {
    false
}
