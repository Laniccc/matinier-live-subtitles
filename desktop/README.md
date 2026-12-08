# Matinier Windows 桌面字幕

## 安装到另一台电脑

在 Windows 11 x64 上运行 `Matinier-0.1.0-x64-Setup.exe`。安装程序为当前用户安装，添加开始菜单入口，并可从 Windows「已安装的应用」卸载。升级或卸载前请从托盘退出 Matinier。卸载保留用户字幕历史和 Windows 凭据。

安装包内置 Python Sidecar、SQLite 初始化文件和 Fun-ASR + MT Lite 所需组件。如果电脑缺少 WebView2 Runtime，安装程序会打开微软下载页。安装后，在「密钥设置」输入自己的百炼 API Key、Workspace ID 和地域，再验证连接。

## 构建安装包

准备好同一套 Windows x64 Rust 工具链、桌面 UI 的 Node.js 依赖和 `desktop/runtime/sidecar/` 后，在仓库根目录运行 `pwsh -File desktop/Build-Setup.ps1`。产物位于 `desktop/dist/`。发布构建采用空白的 Workspace 配置，安装包只收录应用运行文件。构建会解压安装包并执行 Sidecar 导入检查。

从项目根目录双击 `start_desktop.cmd`，或直接运行 `desktop/runtime/matinier-desktop.exe`。`desktop/runtime/` 同时包含 Python Sidecar 和 SQLite schema，三者按目录结构配套使用。

| 路径 | 用途 |
|---|---|
| `desktop/src-tauri/` | Tauri 窗口、WASAPI 采集和 Sidecar 管理 |
| `desktop/ui/` | 桌面界面源码 |
| `backend/app/desktop/` | Python Sidecar 入口及桌面会话逻辑 |
| `desktop/src-tauri/target/` | Cargo 构建和测试产物 |
| `desktop/runtime/` | 本机唯一的桌面运行目录 |

安装 Rust 工具链和 UI 依赖后，在项目根目录运行 `pwsh -File desktop/Update-Desktop.ps1`。更新脚本构建界面与 Rust 壳，并在同一运行目录发布新版 exe、Python 应用源码和 schema。关闭主窗口会退到托盘。更新前，在托盘中右键 Matinier，选择「退出 Matinier」，等程序结束后再运行更新脚本。首次准备 Python 运行环境时使用 `sidecar/assemble.ps1` 将输出目录设为 `desktop/runtime/`，随后运行更新脚本生成主程序。

可在本机 `desktop/ui/local-defaults.json` 设置 `workspace` 作为两个窗口的默认业务空间 ID。修改后运行更新脚本，界面里的输入框仍可临时编辑。

Windows 实机采集允许经 QPC 核验的单帧设备位置偏差。驱动报告无效时间戳时直接释放该包。遇到采集间隙或时钟跳变时，丢弃尚未提交的旧音频片段，等两包连续、有效且晚于旧时间轴的新音频确认后恢复。已经完整提交的音频帧保持原有顺序，音频年龄限制继续生效。

识别失败时，状态栏和会话记录使用固定错误类别区分百炼任务失败、空闲超时、连接中断、本机送音和字幕处理错误。百炼返回的原始错误文本不写入会话记录。

## W0 冻结记录

W0 执行依据为第二版开发任务书，SHA-256 `DC47A99C8867ABE6759A07D7049C81F74D2A35FFC91384B7BA6823A6CCA0DFDD`。历史审计基线为 `1bafe4ec3d2ec86d9056786985201f03e5379e22`。本记录供监督 Chat 独立验收。W0-K 生产凭据适配和 W1–W7 按各自门槛推进。

## 本地结构与版本

Windows x64 上使用 Tauri/Rust 采集一个默认播放端点、管理窗口和本机 Python 子进程。Python 进程通过 WSS 直连百炼 ASR 和 LiveTranslate，用现有标准化事件与 Reconciler 输出文本。本机独立 SQLite 只保存 Final 和必要会话元数据。Rust 到 WebView 只投递定向字幕和状态。桌面运行不启动 FastAPI、LiveKit Server、Node 服务、FFmpeg或远端 Matinier 中转。旧 Web/LiveKit 独立运行。W1 公共代码改完先验回归 A，W4 数据库和 Runtime 改完先验回归 B。后续捕获仍排除 Process Loopback、其他应用级输入、TTS、译声和 Agent 扩展。

| 层 | W0 选型及来源 |
|---|---|
| Rust / Cargo | `1.100.1-x86_64-pc-windows-msvc`，官方工具链，最小 profile。发布构建用 Visual Studio 2022 MSVC v143 和 SDK 10.0.26100.0。Windows/WebView2 安装是平台先决条件。最低目标 Windows 11 24H2 x64，支持范围待 G2 证实。 |
| 原生壳和绑定 | crates.io 的 Tauri 2.13.0、tauri-build 2.8.0、windows 0.62.2。Cargo.lock 锁定全部解析版本及校验值。仅冻结可选壳与绑定依赖，本包不接窗口 API 或 Sidecar 引导。 |
| 静态 UI | Node 24.16.0、pnpm 11.9.0、React / React DOM 19.2.7、esbuild 0.27.3。只构建随包 HTML/JS。pnpm 锁独立，旧 Next 配置和依赖不参与。W5 再接纯 TS 业务代码和受限命令。 |
| Sidecar | CPython 3.12.16 Windows x64，使用 [PSF 3.12.16 源码](https://www.python.org/downloads/release/python-31216/)，源码包 SHA-256 `710c3e75dac8b2f258d9cd0f76e5c4c2e9175fac9e249c98901552f7cf33b7dd`。3.12.16 是源码发布。后续用 PCbuild x64 Release 构建，随安装包放固定资源目录。采用独立目录布局，不使用运行时自解压或下载。 |
| Python 轮包 | [桌面专用锁](sidecar/requirements-windows-x64.txt)，钉住 windows x64/CPython 3.12 的轮包哈希，含 websockets 16.1.1、SQLAlchemy 2.0.51 与 Pydantic 2.13.4。构建时用 `--require-hashes --only-binary=:all:` 安装到私有资源目录。后续验证完整 import graph，桌面入口不得把 LiveKit 或旧启动器带进来。 |
| 重采样 | 项目内固定长度 polyphase FIR，合同见下文。用于覆盖相位、群延迟和固定工作区，无第三方重采样依赖。 |

Sidecar 以绝对资源路径启动，由 CPython `python312._pth` 限定标准库和应用/轮包目录，仅继承指定句柄与必要非秘密环境。随包审查 `python312.dll`、Python 标准库、`_ssl.pyd` / OpenSSL DLL、`_sqlite3.pyd` / SQLite DLL、`_ctypes.pyd` / libffi、以及所锁轮包的 Win64 native 模块。已校验 CPython 源码的默认 PCbuild 依赖标识为 `openssl-bin-3.0.16.2`、`sqlite-3.49.1.0`、`libffi-3.4.4`。这是发布候选配方，W0 未下载相应二进制或运行 Sidecar。打包时要逐项核实实际 DLL、哈希和发行安全状态，发现需更换的版本时单独记录并审查。系统已有的 WebView2 Evergreen 由运行环境维护，G2 记录实际版本。包签名和原生链接由后续打包验收覆盖。默认百炼模型沿用 `fun-asr-realtime`、`qwen3.5-livetranslate-flash-realtime`，实际模型权限和留存交 G3。

## 端点、状态与时间

- **只开 `GetDefaultAudioEndpoint(eRender, eConsole)`**，shared-mode WASAPI Loopback。Console 是交互、游戏与系统通知角色。Multimedia 是媒体播放，Communications 是通话。各角色可指向不同设备。UI 显示当前 Console 端点友好名，并说明只捕获该端点混音。没有端点、端点外声音、受保护输出等均不能假装捕获成功。设备路径只在内存用于绑定。W0 按有关系统播放的产品范围冻结 Console，G2 在角色分离设备上验实际结果。参见 [Windows 设备角色](https://learn.microsoft.com/en-us/windows/win32/coreaudio/device-roles) 和 [WASAPI Loopback](https://learn.microsoft.com/en-us/windows/win32/coreaudio/loopback-recording)。
- 启动为 stopped。用户主动 Start 后准备 Key 和 Provider，新建 Session/epoch，源 Provider ready 才启动采集。所有窗口和托盘可停止，关闭主窗或字幕窗也触发停止。默认端点变化或当前设备失效时在同一取消临界区封闭旧入口并作废 epoch，停止旧流，清除各层音频及凭据租约，终结旧 Session 为 cancelled，记录 device_changed 和独立清理状态，显示新端点。待用户手动 Start 后才创建新 Session。休眠恢复、崩溃重启和替换/删除 Key 同样不得自动恢复。其他角色变化无需改变有效的当前端点。
- 接纳 44.1/48/96 kHz、1/2/6/8 声道、PCM16 或 Float32、合法 channel mask，最大 block-align 32B。6/8 声道用扬声器位置而非猜测顺序。下混用 FL/FR/FC 权重 1，环绕、后置及侧置权重 0.5，LFE 权重 0，除以实际非零权重和。单声道直通，双声道取平均。非有限值归零，饱和后量化为 PCM16LE（四舍五入到最近整数，等距离零方向）。WASAPI 每次最多接受 100ms 包，先整包预留 20ms 池槽。SILENT 用匹配时钟的零值。借用指针不跨线程或等待。全帧计数配对 ReleaseBuffer 后把受管槽交给转换，池满和不支持输入均放弃该包并停止。
- GetBuffer 返回首帧位置 `p` 与 `qpc_100ns` 时间。Rust 和 Python 用同机原始 QPC 和 QueryPerformanceFrequency 做 `floor(ticks * 10_000_000 / frequency)`，中间运算用宽整数。启动握手同时测频率与往返包络，频率不同或子进程观测不落在父进程括住的时间区间则拒绝 Ready。握手单次括号目标 ≤20ms，可重测 3 次，不拿墙钟或不同 runtime 的 monotonic 数值直接相减。依据 [GetBuffer 的时间单位](https://learn.microsoft.com/en-us/windows/win32/api/audioclient/nf-audioclient-iaudiocaptureclient-getbuffer)。
- 输入索引为相对 epoch 首包的设备帧序号。一个包中的样本时间为首帧 QPC 加精确 `k × 10_000_000 / Fin`。输出样本 j 的信号中心在输入有理位置 `j × Fin / 16000`。根据涵盖该输入位置的包首锚计算信号时刻，跨包使用绝对索引和余数，避免累积舍入。校验设备位置连续，QPC 单调且包首不晚于当前 QPC 加 2ms。相邻锚的残差须 ≤2ms，累积至少 1 秒后另按最近 1 秒检测漂移，容忍 ±500 ppm 加 2ms 的测量误差。阈值是假设，G2 若失败提交实测后审查。TIMESTAMP_ERROR、非起始的 DISCONTINUITY、截断、格式变化、无法解释的位置/QPC 回退或过大漂移令 epoch 终止。首个 DISCONTINUITY 只有在有效首锚与后续连续性成立时作为起点提示接受，不伪造历史。
- 固定 512 tap，Blackman 窗，截止 7.2 kHz，33 张系数表对应相位 0/32–32/32，分数相位在相邻两表内线性插值。固定支持窗为中心整数帧的 −255 到 +256，用索引 0…511 的对称 Blackman 窗乘以中心移到相位处的 sinc。相位表逐相位归一化为 DC 增益 1，双精度生成、单精度存储、双精度累加。输出须等到所需未来样本到达，这是最多 256 个输入帧的滤波等待。群延迟在输出索引已经通过“信号中心”表示，只记录等待。首端无历史按零补齐。只有正常 Stop 可以对已采区间内、仍未过龄的输出中心补零完成末尾。Cancel/错误/设备变化不 flush。
- 每包携带首个输出信号中心时刻、首输出样本索引，以及参与此包的**最早真实输入样本**时间。年龄期限取真实输入支持窗最早值。若时间换算需取整，最早输入向下取整。填零不算真实输入。字幕的相对毫秒从输出索引派生。W2 以 impulse、频响和长期累计检查群延迟与相位，预期 DC 归一、0–6.4 kHz 幅度误差 ≤0.25 dB、8–Nyquist 抑制 ≥48 dB，至少覆盖三个输入速率和 33 个表相位及中点。

## IPC 与凭据

普通业务管道用 MAT2 小端协议。44B 头是 magic 4B、version 1B、kind 1B、reserved 2B、epoch 16B、sequence 8B、oldest_input_qpc_100ns 8B、payload_len 4B。控制消息限定 start/stop/cancel/snapshot/text_chunk，共 8 个槽，UTF-8 body ≤4096B，音频时间字段为 0。PCM body 包含首信号时间 8B、首输出索引 8B、samples 2B、已定义 flags 2B、PCM ≤640B。W0 定义 audio flags bit0=短尾；全长 320 样本时该位为 0，1–319 样本只出现在正常停止末包。其余位拒绝。总音频包 ≤704B。解析先验证长度、版本、epoch 和 sequence 后读到固定缓冲。每路连接绑定单一 epoch，音频 sequence 严格增加，控制 sequence 用独立序列，控制与 PCM 通过一个 writer 不交错。

W3 选择 Win32 匿名管道，二进制无缓冲读写。父进程以 STARTUPINFOEX 的句柄 allowlist 启动子进程，先分配 kill-on-close Job Object 再放行子进程。音频及凭据通道有独立同步 I/O 工作线程。停止先封入口和作废 epoch，再尝试唤醒专用线程并取消同步 I/O。关同一条管道对端和终止受控 Job 是后备路径，不能假定取消 API 总能即时返回。stdout 行 ≤16384B 含换行，保留 ready/credit/caption_event/snapshot_page/text_chunk/stopped/error。事件每路最多 64 条/512KiB，Draft 可合并，Final 不静默丢弃，必要时通过文本快照恢复。credit=1，ACK 绑定 epoch/sequence。它只表示入口做完同步 route、释放 view 和固定输入槽，Provider 副本单独记账。握手或初始化异常不得将报文回显。参见 [Windows 取消同步 I/O](https://learn.microsoft.com/en-us/windows/win32/api/ioapiset/nf-ioapiset-cancelsynchronousio)。

**凭据后端唯一选用 Windows Credential Manager。** 用当前用户的 `CRED_TYPE_GENERIC` 和 `CRED_PERSIST_LOCAL_MACHINE`，固定条目 `Matinier/Bailian/default`。比较过用户作用域 DPAPI，因需自行管理密文文件、ACL 和迁移，首版不采用。原生输入冻结为 Rust/Win32 拥有的模态窗口，`ES_PASSWORD` Edit、输入上限和无复制/剪切/撤销历史。可粘贴用户自己已放入剪贴板的值，应用不写入剪贴板。指明输入“百炼 API Key”，不使用系统账户密码提示。WebView 只能命令打开窗口并读固定状态。UTF-8 Key 范围 1–1024B，拒绝 NUL、控制字符和空值。原生输入、Windows 返回块和自有暂存结束即尝试清理，释放不代表系统控件副本已清零。选用 [Windows Generic Credential](https://learn.microsoft.com/en-us/windows/win32/api/wincred/ns-wincred-credentialw)。

- 保存与连通验证是两次操作。替换/删除先停止和释放旧连接。失败保留准确状态，删除不存在视为幂等成功。启动和状态查询均不 CredRead。唯有用户授权的本次 start 或 verify 下对应 Provider 握手才读取。验证不构造音频、不调用 WASAPI，源和译权限分别返回固定结果，G3 单独授权。
- 另建请求和响应两条匿名管道，只让指定子进程继承子端。以引导层非敏感句柄递交，不传 Key 环境变量、命令行、JSON、业务消息或普通 Tauri 事件。子实例绑定在父进程句柄对象上。
- 凭据协议固定 `MKEY` / version 1。所有数值小端。44B 头依次为 magic 4B、version/kind/purpose/status 各 1B、epoch 16B、request_id 16B、body_length 2B、reserved 2B。kind 1=Request、2=Response、3=Done；purpose 1=asr_connect、2=translation_connect、3=verify_asr、4=verify_translation；status 0=ok、1=missing、2=denied、3=unavailable（Request/Done 固定 0）。只有成功 Response 带 1–1024B UTF-8 Key，其他 body=0。响应缓冲上限 2KiB，不把未用空间当动态分配额度。
- 一次仅一笔在途。每个连接尝试使用新 request_id；每个 run 的源最多两次握手（只可在采音前重试），译最多一次。verify 每路最多一次、总预算 30s；无后台续租。父端核对当前 epoch、子进程、明确请求用途和次数，拒绝重复和迟到。响应后 5s 内需有匹配 Done；Python 握手进入且不再需保留原始 Key 缓冲时释放并回 Done。握手失败也清理，超时销毁租约并清通道，不重发响应。握手期限独立约束随后构造的 Authorization。持有期间仅固定白名单 WSS 目的地、校验证书，拒绝非预期重定向或未经审查代理。
- AuthSupplier 不在长期 Provider Config 持有明文。已读本地 websockets 16.1.1，`connect` 保存 `additional_headers`，连接的 `request.headers` 再拷贝，可删除具体 header。W1 用一次性 connector 和显式拒绝所有跳转的 `process_redirect` 适配，连接返回或失败后立即解除可控应用引用并清理 retained Authorization。既有连接库还能持有协议序列化、异常帧等副本，需用合成值验证并分别记录。默认直连，禁止隐式接受代理和 TLS keylog 配置。Python 不可变 str/bytes、握手内部副本和 TLS 缓冲不承诺即时覆写。管理员及能访问用户进程者仍可能获得运行中凭据。应用日志与所有出口禁止 PCM、base64、音频 JSON、帧载荷、Authorization、Key 和错误正文。不得主动生成任何相应转储。Windows 分页、休眠、系统或第三方转储及百炼留存由各边界决定。

## 活动年龄与内存储位

下面是设计上限，分别计算同时存在的副本。硬布局与年龄分开。Rust 的编译期断言锁住原任务书的合计和包长。所有 Rust 块使用预留槽和明确 lease，最后消费者释放并尽力覆写自有可变内存。纯 Python 固定槽只对应用管理的引用、必要编码和视图负责。

| 位置 | 上限 | 清理 |
|---|---:|---|
| WASAPI Raw Pool | 10 × 61,440B = 614,400B | 运行时预留，20ms 等价槽含采集和重采样线程占用。归还时清理有效区。 |
| 下混和 FIR | 131,072B | 相位表 67,584B、单声道 2,048 样本环 ≤8,192B、时钟锚点和工作区合计剩余 ≤55,296B。表只含常量。环的固定 allocation 不允许保存超滤波窗的陈旧样本。保留 ≤40ms 真实历史，按最后引用清理，停后清 ring 与临时段。 |
| Rust normalized pool | 10 × 640B = 6,400B | 包含正在装配槽，交付后归还。超载停源，单个 writer 另计。 |
| Rust writer | 704B | 发送/credit 完结或进入清理即归还。 |
| 内核匿名管道逻辑量 | 704B | credit/epoch 约束未确认包。内核真实容量与残留仍未知。 |
| Python 入口 | 704B | 读入一包。同步 route 后先释放视图再清槽，再发 ACK。 |
| ASR 与翻译 Chunker | 各 3,200B | 每包 ≤640B，按剩余槽切段，不拼出超大中间块。只有正常 Stop 可 flush。 |
| ASR 与翻译 Provider 队列 | 各 5 × 3,200B = 16,000B | 各自独立，drain 后归还。 |
| ASR 与翻译 send 在途 PCM | 各 3,200B | 每路最多一块。完成/取消/失败的 finally 清除引用，阻塞即限时关闭。 |
| 翻译编码内容储位 | 20,480B | 4,268B base64 bytes、4,268B ASCII str 内容、5,120B JSON 内容、5,120B UTF-8 内容上限，余量 1,704B。单次 send 窗口，不重复序列化同块。 |
| Windows/SDK/WebSocket/TLS | 未知 | 关闭桌面音频 WebSocket deflate，设置 8KiB write-limit 高水位、64KiB 入站消息上限及 8 帧入站高水位。对实际 TLS 与内核内存单列取证，高水位不是整个库的硬内存上限。 |

储位总计 **819,264B**，包括 704B 协议逻辑量，不代表内核物理占用。自有分配目标 **1,048,576B**，余 **229,312B**。执行时按分项归因：固定槽/lease 描述符与时序表之外的 Rust 队列占用 ≤32KiB，Python Chunker/队列/协程中的自有音频对象与视图开销 ≤128KiB，其余 65,472B 用于已登记的运行时对齐和暂态开销。若已证明可消除的额外编码副本仍出现或任一受控层无法解释，W6 报失败并给实测。凭据工作缓冲 16KiB、每路文本队列 64 条/512KiB，独立计算。

活动年龄从每个包最早真实输入引用算起，目标 **750ms**。入队、聚合、发出前均检查时间，send 最多 250ms 且不超剩余年龄，管道写/credit 的故障阈值 100ms。源超载/超期终结 epoch，译路超载/超期独立降级。过期块或尝试发送过的块不重放。有效且未消费的块在短背压解除后可按序继续，补发节拍不超过每秒 100 包。正常 Stop 仅在期限内完成已有音频，随后只等待文字，源 15s、译 20s。异常、EOF 和设备变化立即丢弃旧音频，释放引用目标 ≤1s、子进程退出目标 ≤2s。SDK 可能仍持有副本，引用超时测量不等同于安全擦除。

## 独立数据库与 Snapshot

桌面库冻结为当前 Windows 用户 LocalAppData 下的 `Matinier/captions.sqlite3`。由 Rust 获取 Known Folder，路径不是可从 UI、云响应或命令行调节的任意数据库路径。一个用户单实例，子进程独占写入。新库只允许 [schema-v1.sql](sidecar/schema-v1.sql) 的会话、Final 源文、Final 译文及源译关联表。可以复用 Runtime/Reconciler 的事务和事件语义，以桌面仓储适配器接这些表，禁止导入旧全套 metadata 来建表。SQLite 使用 CPython 随包版本，`STRICT` 至少要求 3.37。

初始化先判定目录和目标身份，以本机可控目录中的绝对专用路径、当前用户访问权限打开。新库只接受由本应用独占新建的空文件，首次事务通过 `BEGIN IMMEDIATE` 在同一事务创建全部表并写 application_id `0x4D415443`、user_version `1`。脚本执行需保持显式事务，不能让 Python 的 executescript 自动提交外层事务。已存在库先只读探测标记，只有已知身份与版本才转读写。初始化事务失败回滚，外部、未知或失败留下的空文件不当作旧库自动重置。每连接开 foreign_keys、busy_timeout=5000 与 temp_store=MEMORY，合法本机文件库选择 WAL，synchronous=FULL，内存测试不开 WAL。旧库不打开、不升级、不复制。固定错误码通过 app 枚举，不透传异常内容或任意字符串写入。参见 [SQLite STRICT](https://sqlite.org/stricttables.html)。

Final 按会话、段、语言的既有标识适配，较旧/重复 revision 不更新也不重发。源/译提交成功后再发布文本事件。译文可先于源文入库，关联先为空，源段提交时在事务中补齐基于时间区间的关联。实际新增或修订 Final、关联更新在同事务增加 `final_generation`。UI 恢复发起快照时取 generation，跨页使用有序键 `(start_ms,lane,segment_id,target_language)` 与同一 generation，不持有跨页事务。generation 变化返回固定 snapshot_stale，前端合并实时文本后有限重试（最多两次），再由用户刷新历史。历史内容可恢复，原始音频无历史重放。

分页先按完整 JSON UTF-8 **12,288B**（含键、游标和转义），同时 ≤64 条逻辑 Final。单行含换行 ≤16,384B。序列化用至多两个 12,288B 自有暂存，不先载入整条未知长度的文本。超长 Final 仅返回引用和长度，`text_chunk` 以同一 generation、revision 和字符偏移安全分段，每个完整响应也 ≤12,288B。实时 Final 若超数据事件字节上限，保留数据库原文并用现有 error 控制消息中的固定 `final_snapshot_required` 通知快照补齐，不能把历史清理或投递失败升级为音频重放。

## 可测门槛、阶段与改动说明

本机参考环境为 Windows 11 x64 26H2、26300.9974、Intel Core i5-12500H、16 个逻辑线程、16,874,201,088 B 可见物理内存。G1 和 G2 以该机器的接电、发布构建、无调试器运行作为记录条件，另在最低目标 24H2 验兼容性。用 QPC 计 Rust 包提交到匹配 credit 返回。正常合成节拍 20ms 一包、50包/s、10分钟 30,000 包。首 5 秒单列预热，全程仍计超时、丢弃和高水位。credit 用 0.25ms 固定直方图桶到 100ms，使用 nearest-rank 所在桶上边界报告 p50 ≤2ms、p95 ≤5ms、p99 ≤10ms，同时报告实际最大、溢出桶和未回 credit 数。未回 credit 令无故障基线验收失败，不能在计算分位值时隐去。测 80ms I/O 暂停与 150ms Provider 延迟，各注入至少 10 次，间隔至少 30s，无故障基线无丢弃。可恢复故障后每队列回到原稳态水位目标 ≤1s。另测 100ms 边界、阻塞 >250ms、过期发送 0、设备/epoch 变化、虚拟 2 小时与百万帧。G2 真机用获准的合成播放与 Fake Provider，目标 30 分钟。W6 另统计文字延迟和应用/库/OS 高水位，将本机 credit 与端到端字幕指标分别记录。

与 v2 对照，704B、819,264B、1MiB、750ms、各队列容量、50包/s、组延迟映射与分页预算均沿用。W0 新近冻结为具体选择的是 FIR 参数、凭据二进制协议、SQLite 身份标记与快照 generation、时钟阈值及部署工具版本。没有放宽 v2 设计起点。频响、时钟阈值和快照异常策略为新增可验条件。G1 要验证所有 W0–W7 行为和 W1/W4 回归。G2 的真实设备、临时合成凭据条目、原生 UI、受控进程、发布包与文件 I/O 需单独授权。G3 的真实 Key 验证、上云、模型和留存条款需另行授权。

实际命令、局限、哈希和工作区保护对照见 [W0 验证记录](W0-validation.md)。
