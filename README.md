# Volo

<p><img src="assets/logo-1024.png" width="128" alt="Volo logo"></p>

桌面效率启动器（Tauri 2 + Rust + Vue 3）：应用/文件搜索、可扩展插件系统、内置 AI 助手。

## 平台支持

- **macOS**：macOS 26.0+，仅支持 Apple Silicon（arm64）
- **Windows / Linux**：保持现有发布目标

macOS 不再发布 Intel（x86_64）或 Universal 包。

## 功能

- **启动器**：`Alt+R` 全局呼出，应用搜索（拼音/首字母）、文件搜索、使用历史排序
- **插件系统**：三种扩展形态——UI 插件（Webview 界面）、Command（一次性 / list mode 无界面命令）、Tool（向 AI 贡献工具）；权限系统（风险分级 + 运行时审批 + 审计日志），iframe 沙箱隔离
- **AI 助手**：OpenAI 兼容协议（OpenAI/DeepSeek/Ollama 均可接入），流式输出、Markdown 渲染、多轮对话、历史回放；工具调用走权限管道
- **MCP**：stdio MCP client，`config.json` 配置即可接入 MCP 工具生态
- **自动更新**：GitHub Release 签名管线，应用内一键更新

## 下载安装

从 [Releases](https://github.com/xiaodou997/volo/releases) 下载对应平台安装包。

**macOS 注意**：支持范围为 macOS 26.0+ / Apple Silicon。官方 macOS 包必须经过 **Developer ID Application 签名 + Apple 公证**。当前正式 macOS 包由可信开发者 Mac 本地执行 release gate（codesign / notarization / stapler / Gatekeeper）后上传 GitHub Release；不再使用 `xattr -cr` 绕过系统校验。

## 工作流文件（开发版）

工作流保存在应用数据目录的 `workflows/` 下。编号取自 JSON 的 `id`，最多 128 个 UTF-8 字节；大小写和首尾空格都有意义。新版就地读写已有的 Base64url 文件，新建定义用 `w.<Base32>.json`，无需批量改名。自动化引用和已有授权不会被改写。

如果同一编号同时有新旧两份可解析的定义，Volo 会保留两份，不替你选一份运行、覆盖或删除。列表跳过冲突项、文件名不匹配的副本和非普通文件。恢复时先退出 Volo，备份整个目录，核对两份 JSON 的编号和步骤，把不采用的副本**移到目录外**，保留所选文件的原名。重启后核对工作流和自动化权限。

旧版不能按编号定位新格式的文件。回退前先另存新增或修改过的定义，不要用两个版本交替写同一个数据目录。

## 开发

```bash
pnpm install
pnpm tauri:dev        # 开发模式
pnpm build            # 前端构建
cd src-tauri && cargo test   # 后端测试
```

## 插件开发

见插件协议文档与内置示范插件 `plugins/uuid-gen/`（command / tool / list 三种形态全覆盖）。

## License

[Apache-2.0](LICENSE)
