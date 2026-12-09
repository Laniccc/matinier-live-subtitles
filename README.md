# Matinier

**给 Windows 正在播放的声音加上实时双语字幕。**

[Windows x64 安装包与发布记录](https://github.com/Laniccc/Matinier/releases)

Matinier 把正在播放或采集的音频变成实时字幕，并可同时显示原文和译文。Windows 桌面版适合边看视频、直播或会议边读字幕。Web 工作台还支持回看、校对和导出台本，把会议与课程内容整理成带出处的文档。

| 使用场景 | 入口 | 主要功能 |
| --- | --- | --- |
| 给电脑正在播放的声音加字幕 | [Windows 桌面字幕](#windows-桌面字幕) | 系统音频、实时双语字幕、置顶浮窗、本机字幕历史 |
| 采集、回看和整理字幕 | [Web 字幕工作台](#web-字幕工作台) | 多种音频输入、双轨字幕、时间轴、导出、校对和内容整理 |
| 从会议或课程中提取重点 | [会议与课程助手](#会议与课程助手) | 私人问答、待办候选、课程笔记和最终整理 |

## Windows 桌面字幕

> **已知不兼容：Nahimic。** 当默认播放设备启用 Nahimic 音效时，Matinier Windows 桌面版的系统音频采集可能失败。遇到此问题，请关闭该设备的 Nahimic 音效，或改用未启用 Nahimic 的播放设备，再重新开始监听。

- **边播边看。** 从 Windows 的默认播放设备采集系统音频，支持中文、英语和日语，可选择仅显示源文或同时显示译文。译文服务中断时，原文识别可以继续。
- **字幕浮窗。** 在常驻顶层的小窗滚动显示字幕，字号可调，底色可设为半透明或透明。
- **本机回看。** 已确认的字幕保存在本机，可通过会话 ID 加载历史字幕。

**开始使用**

1. 在 Windows 11 x64 上运行 `Matinier-0.1.0-x64-Setup.exe`。已有桌面运行环境的源码工作区也可双击 [`start_desktop.cmd`](start_desktop.cmd)。
2. 打开「密钥设置」，配置自己的阿里云百炼 API Key、业务空间 ID（Workspace ID）和对应地域，然后点击「验证连接」。
3. 选择源语言和翻译语言，播放音频，再点击「开始监听」和「打开字幕窗」。

桌面版在本机采集系统音频、管理凭据并保存字幕历史。监听期间，音频会直接发送到阿里云百炼进行实时识别和翻译，因此需要网络连接。安装、迁移和构建步骤见 [Windows 桌面版文档](desktop/README.md)。

## Web 字幕工作台

- **采集与翻译。** 可选择浏览器麦克风、浏览器共享的标签页或系统音频、本地媒体文件，也可输入公开 M3U8 直播流。实时显示原文和译文，并持续更新草稿字幕。
- **悬浮字幕。** 桌面 Chrome 或 Edge 可从工作台打开画中画字幕窗，切换原文、译文或双语显示。
- **回看与导出。** 沿时间轴查看已确认的字幕，分别下载原文或译文，支持 SRT、WebVTT、Markdown 和 JSON。
- **校对与整理。** 修改字幕文字或时间，合并或拆分片段，保存和批准校对版本。可进一步生成清稿、精译、摘要、章节提纲和基于原字幕的事实复核，按证据定位到原文及对应时间段。

浏览器共享音频取决于浏览器与操作系统支持。M3U8 入口接受可直接访问的公开 HTTP(S) 音频流。

### 本地启动

准备 Python 3.12、uv、Node.js（至少 20.9）、pnpm 11、Docker Desktop 和 FFmpeg。在仓库根目录首次配置：

```powershell
Copy-Item .env.example .env
Copy-Item frontend/.env.local.example frontend/.env.local

Push-Location backend
uv sync
Pop-Location

Push-Location frontend
pnpm install --frozen-lockfile
Pop-Location
```

在根目录的 `.env` 填写百炼 API Key、Workspace ID 和地域。使用内容整理或会议问答时，再配置 DeepSeek。Windows 下双击 [`start_demo.cmd`](start_demo.cmd)，启动后访问 [http://127.0.0.1:3000](http://127.0.0.1:3000)。已有 LiveKit 实例的 POSIX 环境可使用 [`scripts/start_dev.sh`](scripts/start_dev.sh)。

## 会议与课程助手

助手从 Web 工作台侧栏打开，可在字幕运行期间使用。先在 `/plugins` 安装并启用所需插件，再从侧栏选择助手。配置方法见 [插件运营手册](docs/plugin-operations.md)。

- **私人会议助手。** 开启本次会议分析后，可向助手询问已讨论的内容、标记重点，并查看带字幕证据的待办候选。回答显示在个人侧栏。在配置 Linear 后，可选择待办、核对目标团队和执行预览并明确授权，再创建任务。
- **课程整理助手。** 播放时随字幕记录知识点并关联媒体时间。可手动生成阶段性整理，正常结束后生成完整整理。可下载 Markdown 或 JSON，回看不同版本。
- **扩展插件。** 可开发自己的媒体助手，通过受控权限订阅字幕事件、发布侧栏视图或生成文档。开发入口见 [插件开发文档](docs/plugin-authoring.md)。

想先体验会议助手流程，可运行 [`meeting_agent_demo.cmd`](meeting_agent_demo.cmd)。离线演示使用模拟服务。真实服务配置与操作见 [会议助手操作手册](docs/private-meeting-agent-operations.md)。

## 开发文档

- Windows 桌面版使用 Tauri、WASAPI、Python Sidecar 和 SQLite。参见 [桌面版构建与运行](desktop/README.md)、[桌面源码](desktop/src-tauri/)和 [Sidecar 源码](backend/app/desktop/)。
- Web 工作台使用 Next.js、FastAPI、LiveKit 和 SQLite。参见 [系统架构](docs/architecture.md)、[API 与事件协议](docs/api-events.md)和 [阶段记录](docs/stage-records.md)。
- 会议助手的实现和验收资料见 [案例分析](docs/meeting-agent-case-study.md)和 [发布清单](docs/agent-product-release-checklist.md)。

## 致谢

[OpenAI Codex](https://openai.com/codex/) 协助开发 Windows 桌面版的音频兼容性回退、测试和发布准备。
