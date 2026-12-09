//! 路由层通用参数解析辅助函数。

use serde_json::Value;
use std::str::FromStr;

pub fn required_str<'a>(args: Option<&'a Value>, key: &str) -> Result<&'a str, String> {
    args.and_then(|a| a.get(key))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Missing required argument: {key}"))
}

pub fn optional_str<'a>(args: Option<&'a Value>, key: &str) -> Option<&'a str> {
    args.and_then(|a| a.get(key))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
}

pub fn optional_str_owned(args: Option<&Value>, key: &str) -> Option<String> {
    optional_str(args, key).map(String::from)
}

pub fn parse_app_type(args: Option<&Value>) -> Result<cc_switch_lib::AppType, String> {
    let s = required_str(args, "app")?;
    cc_switch_lib::AppType::from_str(s).map_err(|_| format!("Invalid app type: {s}"))
}

pub fn app_type_opt(args: Option<&Value>, key: &str) -> Result<Option<cc_switch_lib::AppType>, String> {
    match optional_str(args, key) {
        Some(s) => cc_switch_lib::AppType::from_str(s)
            .map(Some)
            .map_err(|_| format!("Invalid app type: {s}")),
        None => Ok(None),
    }
}

pub fn required_value<'a>(args: Option<&'a Value>, key: &str) -> Result<&'a Value, String> {
    args.and_then(|a| a.get(key))
        .ok_or_else(|| format!("Missing required argument: {key}"))
}

pub fn optional_value<'a>(args: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    args.and_then(|a| a.get(key))
}

pub fn parse_json<T: serde::de::DeserializeOwned>(v: &Value, what: &str) -> Result<T, String> {
    serde_json::from_value(v.clone()).map_err(|e| format!("Invalid {what}: {e}"))
}

pub fn parse_provider(args: Option<&Value>) -> Result<cc_switch_lib::provider::Provider, String> {
    let v = required_value(args, "provider")?;
    parse_json(v, "provider")
}

pub fn parse_mcp_server(args: Option<&Value>) -> Result<cc_switch_lib::app_config::McpServer, String> {
    let v = required_value(args, "server")?;
    parse_json(v, "MCP server")
}

pub fn bool_or_default(args: Option<&Value>, key: &str, default: bool) -> bool {
    args.and_then(|a| a.get(key))
        .and_then(|v| v.as_bool())
        .unwrap_or(default)
}

pub fn optional_bool(args: Option<&Value>, key: &str) -> Option<bool> {
    args.and_then(|a| a.get(key)).and_then(|v| v.as_bool())
}

pub fn i64_or_default(args: Option<&Value>, key: &str) -> Option<i64> {
    args.and_then(|a| a.get(key)).and_then(|v| v.as_i64())
}

pub fn u64_or_default(args: Option<&Value>, key: &str) -> Option<u64> {
    args.and_then(|a| a.get(key)).and_then(|v| v.as_u64())
}

pub fn usize_or_default(args: Option<&Value>, key: &str) -> Option<usize> {
    args.and_then(|a| a.get(key)).and_then(|v| v.as_u64()).map(|v| v as usize)
}

pub fn f64_or_default(args: Option<&Value>, key: &str) -> Option<f64> {
    args.and_then(|a| a.get(key)).and_then(|v| v.as_f64())
}

pub fn to_value<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| e.to_string())
}

pub fn ok() -> Result<Value, String> {
    Ok(serde_json::json!({ "success": true }))
}
