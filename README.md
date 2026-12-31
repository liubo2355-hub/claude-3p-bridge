# Claude 3P Bridge

基于 **Rust + Tauri v2** 构建的轻量级 **Claude Desktop 3P 第三方模型网关与供应商切换工具**（CC-Switch 风格卡片交互）。

## 直接下载安装（Windows）

前往 [GitHub Releases](https://github.com/liubo2355-hub/claude-3p-bridge/releases/latest) 下载 **`Claude-3P-Bridge_0.1.0_x64-setup.exe`**（仅约 5 MB），双击安装即可使用（自动创建桌面快捷方式与开始菜单入口，支持开机静默自启）。

## 核心特性

- **Rust 高性能异步流式网关**（`tokio` + `axum` + `reqwest`）：零缓冲 SSE 流式透传，内存占用约 25–30 MB。
- **CC-Switch 风格多供应商管理**：支持 Moonshot Kimi（国内/国际）、DeepSeek、OpenRouter 及任意 Anthropic 兼容中转；支持一键独享切换或**多厂商同时混挂**进同一个 Claude Desktop 下拉框。
- **解锁完整 5 档思考强度（Effort）**：自动将模型映射到新版 Claude 路由槽位（`claude-sonnet-5-6` 等），在 Claude Desktop 中可选 `Low / Medium / High / Extra / Max`，并自动覆写真实模型身份提示词。
- **PDF 附件图文双送解析**：拦截 Claude Desktop 的 `application/pdf` 块，使用纯 Rust (`pdf-extract`) 提取全文，并可选配合 PyMuPDF 渲染页面高清 PNG 图像，解决第三方 Anthropic 接口 400 拒收 PDF 问题。
- **自定义本地端口 & 全站出站放行**：支持自定义监听端口或一键检测空闲端口，自动同步写入 Claude Desktop 3P 配置（含 `allowedEgressHosts: ["*"]`）并重启生效。
- **原生系统托盘 & 开机静默自启**：关闭窗口自动最小化到托盘保持网关运行，支持 Windows 注册表免 UAC 开机自启。

## 本地构建（Windows）

需要 Rust (`x86_64-pc-windows-gnu` 或 `x86_64-pc-windows-msvc`) 与 WebView2：

```powershell
cd src-tauri
cargo build --release
```

编译产物位于 `src-tauri/target/release/claude-3p-bridge.exe`（GNU 工具链构建时需将 `WebView2Loader.dll` 置于同目录）。

## 配置位置

运行时配置保存在 `%LOCALAPPDATA%\Claude-3p\bridge_app_config.json`，不会随仓库提交。
