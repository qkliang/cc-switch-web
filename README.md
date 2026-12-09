# CC Switch — Ubuntu 20.04 原生适配版

> **版权声明**：本仓库基于 [CC Switch](https://github.com/farion1231/cc-switch)（MIT 许可证）进行适配和修改。原始项目由 [farion1231](https://github.com/farion1231/cc-switch) 开发，所有权利归原作者所有。
>
> **分支来源**：本仓库 fork 自 [greluoqixi/cc-switch-web](https://github.com/greluoqixi/cc-switch-web) —— 同样面向 Ubuntu 20.04 的早期适配版本（v1.0.0），本分支在其基础上同步上游 v4.0.51 并重构了构建体系。

> 原始 Tauri 2 桌面版文档（英文/多语言）：[docs/upstream/](docs/upstream/)
> 本分支的适配说明另见 [docs/UBUNTU20.md](docs/UBUNTU20.md)

**CC Switch** 是一款用于管理 AI CLI 工具配置的全方位管理工具。本仓库是它的 **Ubuntu 20.04 适配分支**：在**保留全部核心业务逻辑**的前提下，把上游 Tauri 2 桌面应用重构为 **web-server（axum HTTP）+ native-shell（GTK3 + WebKit2GTK 4.0）** 架构，在 Tauri 2 无法运行的系统上提供同一套体验。

当前已同步上游 **v4.0.51** 全部功能。

---

## Releases

| 版本 | 下载 | 说明 |
|------|------|------|
| v4.0.51 | [cc-switch-web_4.0.51_amd64.deb](https://github.com/qkliang/cc-switch-web/releases/download/v4.0.51/cc-switch-web_4.0.51_amd64.deb) | 同步上游 v4.0.51，适配 Ubuntu 20.04+ |

安装方式：

```bash
curl -sL https://github.com/qkliang/cc-switch-web/releases/download/v4.0.51/cc-switch-web_4.0.51_amd64.deb -o cc-switch-web_4.0.51_amd64.deb
sudo dpkg -i cc-switch-web_4.0.51_amd64.deb
# 若提示缺依赖（如 libwebkit2gtk-4.0-37）：
sudo apt-get install -f
```

---

## 适用环境

| 环境 | 说明 |
|------|------|
| **Ubuntu 20.04 (Focal)** | ✅ 本分支的主要目标平台（.deb 在 20.04 容器内构建并实测通过） |
| Ubuntu 22.04+ / Debian | ✅ 安装 `libwebkit2gtk-4.0` 后均可运行 |
| Ubuntu 24.04 等开发机 | ✅ 可编译 web-server 模式；native-shell 与 .deb 需在 20.04 容器内编译 |

### 为什么不直接使用 Tauri 2？

Ubuntu 20.04 缺少 Tauri 2 必需的依赖：

- `libwebkit2gtk-4.1-dev`（20.04 仅提供 4.0 版本）
- `glib-2.0 >= 2.70`（20.04 提供 2.64）
- `libsoup-3.0-dev`

本分支通过条件编译（`desktop` feature）将所有 Tauri 依赖设为可选，核心业务逻辑作为独立 library（`cc_switch_lib`）编译。前端通过嵌入式 WebKit 视图（WebKit2GTK 4.0）呈现，无需浏览器。

---

## 支持的工具

v4.0.51 共支持 **19 个应用**的配置管理：

Claude Code · Claude Desktop · Codex · Gemini CLI · GrokBuild · OpenCode · OpenClaw · Hermes · Pi · mcode · Kimi · DSH · AGY (Antigravity) · OMP · Copilot · WorkBuddy · CodeBuddy · ZCode · Qoder

---

## 保留的功能

本分支保留了上游的**全部核心业务逻辑**（web-server 提供 359 个 API 命令），涵盖：

| 类别 | 功能 |
|------|------|
| **Provider 管理** | CRUD、一键切换、各应用官方预设、Live 配置同步、统一供应商 |
| **MCP 服务器管理** | 跨全部应用的统一 MCP 管理、连通性检查（Channel 兼容层流式回传） |
| **Prompts/Skills** | Markdown 编辑器、GitHub 仓库安装、跨应用同步、启动时自动导入已有 Skills |
| **代理服务** | 本地 HTTP 代理、自动故障转移、断路器、Live 接管/恢复、热切换 |
| **账号管理** | Claude / Codex / xAI 等 OAuth 账号（无头模式运行，不依赖桌面浏览器） |
| **Session 管理器** | 浏览/搜索/恢复各应用对话历史（消息流经兼容层一次性下发） |
| **用量/费用追踪** | 请求日志、Token 统计、费用汇总、Provider/Model 对比图表 |
| **云同步** | WebDAV 与 S3 数据库/Skills 同步 |
| **通用配置片段** | 跨 Provider 共享配置模板 |
| **自定义端点/图标** | 为每个 Provider 添加 API 端点、自定义图标库 |
| **终端启动** | 在 Provider 卡片中一键打开终端，自动注入环境变量 |
| **SQL 备份** | 导出走浏览器下载、导入走浏览器文件选择器 |

---

## 未实现的功能

以下功能依赖 Tauri 桌面平台 API，在本分支中明确降级（调用会返回"Web 模式暂不支持"的中文提示）：

| 功能 | 原因 | 替代方案 |
|------|------|----------|
| **系统托盘** | 依赖 `tauri::tray` | 关闭窗口即退出应用 |
| **Deep Link** | 依赖 `tauri-plugin-deep-link` | 手动配置导入 |
| **自动更新** | 依赖 `tauri-plugin-updater` | 通过 apt/dpkg 管理更新 |
| **Qoder 登录流程状态机** | 依赖桌面 API | 暂不支持 |
| **Copilot VS Code 同步** | 依赖桌面 API | 暂不支持 |
| **事件推送** | Tauri emit 无对应通道 | 前端靠轮询/失效刷新，功能不受影响 |

> 注：文件选择对话框（SQL 备份导入/导出、ZIP 安装）通过浏览器兼容层（tauri-mock）已支持，使用浏览器/WebView 原生文件选择器。

---

## 编译依赖

### 系统依赖

```bash
# Ubuntu 20.04 — 基础编译依赖
sudo apt install build-essential pkg-config libssl-dev

# 原生桌面窗口（编译 native-shell 必需）
sudo apt install libgtk-3-dev libwebkit2gtk-4.0-dev
```

**不需要**安装 `libwebkit2gtk-4.1-dev`（Tauri 2 依赖，20.04 没有）。

### Rust 工具链

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
# 版本由 rust-toolchain.toml 锁定为 1.95.0
```

### Node.js 和 pnpm

```bash
# Node.js 20.x + pnpm 10
npm install -g pnpm
```

---

## 构建和运行

### 开发模式（web-server + 浏览器）

```bash
# 1. 构建前端
pnpm install
pnpm build:renderer

# 2. 编译并启动后端（127.0.0.1:2891）
cargo build -p web-server
./target/debug/web-server
```

### 前后端分离开发（热重载）

```bash
# 终端 1：启动后端 API 服务器
cargo run -p web-server

# 终端 2：启动 Vite 开发服务器（热重载）
pnpm dev:renderer
# 浏览器访问开发服务器地址，API 通过 Vite proxy 转发
```

### 原生窗口

```bash
cd native-shell && cargo build --release && cd ..
./native-shell/target/release/native-shell
```

### 桌面版（Tauri，Ubuntu 22.04+ 编译）

```bash
cargo build -p cc-switch   # 默认 desktop feature，依赖 libwebkit2gtk-4.1
```

---

## 打包为 .deb 安装包

> ⚠️ **必须在 ubuntu:20.04 Docker 容器内构建**：避免 glibc 2.35+ 依赖混入，这是"20.04 可用"原则的保证。另外 20.04 默认 gcc-9 有 memcmp bug 会破坏 aws-lc-sys，必须使用 gcc-10（构建镜像已内置）。

### 构建

```bash
# 1. 构建依赖镜像（gcc-10、fakeroot、Node 20 + pnpm 10，一次性）
docker build -f build/Dockerfile.build-20.04 -t ccswitch-build:20.04 build/

# 2. 容器内运行完整打包流水线
docker run --rm \
  -v rustup-home:/rustup \
  -v "$PWD/.cargo-home:/work/.cargo-home" \
  -v "$PWD:/work" -w /work \
  -e CARGO_HOME=/work/.cargo-home \
  -e CARGO_TARGET_DIR=/work/.cargo-home/target-2004 \
  ccswitch-build:20.04 bash -c '
    export PATH="$(ls -d /rustup/toolchains/*/bin | head -1):$PATH"
    ./build-deb.sh'
```

输出：`cc-switch-web_4.0.51_amd64.deb`（约 16MB）。

包内容：

- `/usr/bin/cc-switch-web` — 原生 GTK+WebKit 桌面窗口（双击直接使用）
- `/usr/bin/cc-switch-web-server` — 嵌入式 HTTP 服务器（由原生窗口自动管理）
- `/usr/share/cc-switch-web/dist/` — 前端静态资源
- 应用菜单图标（.desktop + hicolor icon）

### 安装与卸载

```bash
sudo dpkg -i cc-switch-web_4.0.51_amd64.deb   # 安装
sudo dpkg -r cc-switch-web                     # 卸载（保留配置）
sudo dpkg --purge cc-switch-web                # 完全清除
```

安装后从应用菜单启动 **CC Switch**，或直接运行 `cc-switch-web`。

---

## 架构

```
cc-switch/
├── src-tauri/               # 核心业务逻辑（上游代码 + feature 门控）
│   ├── Cargo.toml           # desktop feature 控制全部 Tauri 依赖
│   └── src/
│       ├── lib.rs           # 共享初始化逻辑 + 条件编译
│       ├── rt.rs            # 异步运行时垫片（desktop→tauri / web→tokio）
│       ├── events.rs        # 事件垫片（desktop→AppHandle / web→no-op）
│       ├── services/        # 全部业务逻辑（无 Tauri 依赖）
│       ├── proxy/           # 代理服务器 + 故障转移
│       ├── database/        # SQLite DAO 层
│       └── tool_*.rs        # 工具进程/版本/生命周期（从 commands/ 移出）
├── web-server/              # HTTP 服务器入口
│   ├── Cargo.toml           # 依赖：cc_switch_lib + axum + tokio
│   └── src/routes/          # 按领域拆分（providers/mcp/skills/proxy/usage/...），
│                            #   POST /api/invoke 路由 359 个命令
├── native-shell/            # 原生桌面窗口（独立 crate）
│   └── src/main.rs          # GTK3 + WebKit2GTK 4.0 窗口包装
├── src/                     # 前端（React + TypeScript + Vite）
│   ├── lib/api/tauri-mock/  # Tauri API 的浏览器兼容层（invoke→HTTP、Channel→数组派发）
│   └── ...
├── build/                   # 20.04 构建镜像 Dockerfile
├── build-deb.sh             # .deb 打包脚本（须在 20.04 容器内运行）
└── vite.config.ts           # Vite 配置（Tauri mock 别名 + API proxy）
```

### 数据流

```
                    双击桌面图标
                         │
                    ┌────▼────┐
                    │ native  │  ← 启动子进程 cc-switch-web-server
                    │ -shell  │     打开 GTK+WebKit 窗口
                    └────┬────┘
                         │ HTTP (回环)
                   Axum REST API (端口 2891)  ← cc-switch-web-server
                         │
                    ┌────▼────┐
                    │ Services│  → ProviderService / McpService / ProxyService ...
                    └────┬────┘
                         │
                   ┌─────▼──────┐
                   │  SQLite DB │  ~/.cc-switch/cc-switch.db
                   └────────────┘
```

前端通过 Vite 别名将 `@tauri-apps/*` 导入重定向到浏览器兼容层（tauri-mock），API 调用通过 `POST /api/invoke` 统一入口路由。

### 生命周期

- **打开窗口** → `native-shell` 启动 `cc-switch-web-server` 子进程 → 等待服务器就绪 → 打开 WebView 加载前端
- **使用** → 前端通过 HTTP API 与后端交互，所有业务逻辑在 `cc-switch-web-server` 进程中执行
- **关闭窗口** → `native-shell` 停止子进程 → 完全退出（无残留进程）

---

## 常见问题

### Q: 能否在 Ubuntu 22.04+ 上运行？

可以。原生窗口在任何安装有 `libwebkit2gtk-4.0` 的 Linux 发行版上都能运行。

### Q: 能否同时保留 Tauri 桌面版构建？

可以。`cargo build -p cc-switch`（需 `libwebkit2gtk-4.1`，22.04+）构建上游桌面版，与 web-server / native-shell 互不干扰。

### Q: 为什么 .deb 必须在容器里构建？

宿主机（如 Ubuntu 24.04）编译产物会链接新版 glibc（2.35+），拿到 20.04 上无法运行。容器内构建产物的 glibc 符号要求最高为 2.30，低于 20.04 的 2.31。构建脚本同时用 gcc-10 规避 20.04 gcc-9 的 memcmp bug（影响 aws-lc-sys）。

### Q: 数据文件在哪？

同上游：`~/.cc-switch/cc-switch.db`（SQLite 数据库）、`~/.cc-switch/settings.json`（设备设置）、`~/.cc-switch/backups/`（自动备份）。

### Q: 数据是否与上游桌面版兼容？

完全兼容。本分支使用与上游完全相同的数据库 Schema（v31）和数据格式，可与桌面版共用数据。

### Q: Skills 页面空白或显示"未安装任何 Skill"？

1. 确认每个 Skill 目录下包含 `SKILL.md` 文件：
   ```bash
   ls ~/.claude/skills/*/SKILL.md
   ```
2. 在 Skills 页面点击 **Import** 手动导入未管理的 Skill。
3. 启动日志中应有 `Auto imported N skill(s)` 输出，如缺失可重启应用重建索引。

### Q: SQL 导入/导出的文件保存在哪？

- **导出**：后端生成 SQL 后通过浏览器/WebView 下载，保存在默认下载目录（通常是 `~/Downloads/`），文件名格式 `cc-switch-export-YYYYMMDD_HHMMSS.sql`
- **导入**：点击"选择SQL文件"会弹出文件选择器，从本地任意目录选择 `.sql` 文件

---

> 原始 Tauri 2 桌面版由 [farion1231](https://github.com/farion1231/cc-switch) 开发，基于 MIT 许可证发布。
