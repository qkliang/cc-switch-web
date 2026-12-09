# CC Switch — Ubuntu 20.04 适配版

本仓库是 [farion1231/cc-switch](https://github.com/farion1231/cc-switch)（上游）的 Ubuntu 20.04 适配分支，
同步至上游 **v4.0.51**。

**核心原则：必须在 Ubuntu 20.04 上可用。**

上游是 Tauri 2 桌面应用，依赖 Ubuntu 20.04 没有的 `libwebkit2gtk-4.1` / `glib >= 2.70` / `libsoup-3.0`；
本分支通过 feature 门控把所有 Tauri 依赖设为可选，以 **web-server（axum HTTP）+ native-shell（GTK3 +
WebKit2GTK 4.0）** 的架构运行同一套核心业务逻辑。

## 快速开始（web 模式）

```bash
pnpm install && pnpm build:renderer   # 前端 dist/
cargo build -p web-server --release   # HTTP 服务器（127.0.0.1:2891）
./target/release/web-server           # 启动后浏览器访问
```

## 架构与适配层说明

详见 [CLAUDE.md](../CLAUDE.md)（面向维护者的完整适配文档：feature 门控、rt/events 垫片、
web-server 路由移植模式、Ubuntu 20.04 Docker 编译与 .deb 打包流程）。

## 与上游的同步方式

上游同步进来后需重新套用门控点，清单见 CLAUDE.md「适配层的修改模式」一节。

## Web 模式的功能降级（有意为之）

- 系统托盘、Deep Link、自动更新、部分桌面登录流程返回明确的错误提示。
- 事件推送为 no-op；前端靠轮询/React Query 失效刷新。
- MCP 连通性检查、会话消息流式读取：后端一次性返回数组，前端兼容层逐条派发。
