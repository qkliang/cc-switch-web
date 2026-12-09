//! 异步运行时垫片。
//!
//! desktop（Tauri）模式转发到 `tauri::async_runtime`；web-server 模式（无 Tauri
//! 依赖）直接使用 tokio。业务代码统一调用本模块，避免直接依赖 Tauri 的运行时。

#[cfg(feature = "desktop")]
pub use tauri::async_runtime::{block_on, handle, spawn, spawn_blocking, RuntimeHandle};

#[cfg(not(feature = "desktop"))]
pub fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(future)
}

#[cfg(not(feature = "desktop"))]
pub fn spawn_blocking<F, R>(f: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(f)
}

#[cfg(not(feature = "desktop"))]
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread {
                // current_thread 运行时上不能 block_in_place，退回独立 runtime。
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("failed to build fallback runtime for block_on")
                    .block_on(future)
            } else {
                tokio::task::block_in_place(|| handle.block_on(future))
            }
        }
        Err(_) => tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build fallback runtime for block_on")
            .block_on(future),
    }
}

/// 句柄包装：测试代码用 `crate::rt::handle().block_on(...)`。
#[cfg(not(feature = "desktop"))]
pub struct RuntimeHandle(pub tokio::runtime::Handle);

#[cfg(not(feature = "desktop"))]
impl RuntimeHandle {
    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.0.block_on(future)
    }
}

#[cfg(not(feature = "desktop"))]
pub fn handle() -> RuntimeHandle {
    RuntimeHandle(match tokio::runtime::Handle::try_current() {
        Ok(h) => h,
        Err(_) => {
            static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
            // 持有 Runtime 本体（只存 Handle 会随 Runtime drop 而失效）
            RUNTIME
                .get_or_init(|| {
                    tokio::runtime::Builder::new_multi_thread()
                        .enable_all()
                        .build()
                        .expect("failed to build fallback runtime")
                })
                .handle()
                .clone()
        }
    })
}
