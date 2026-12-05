# Windows 兼容开发方案

[返回文档目录](./README.md)

本文评估 KoKo 移植到 Windows 的工作量与风险，给出分阶段实施计划。阶段 0 和 0B 的代码与文档交付可通过 CI 验证，Windows 实机验收在阶段 1 执行。执行者（人或 Codex）在动手前先读 [开发规则](./development.md)、[架构设计](./architecture.md#当前实现macos-内测版) 和 [Agent 与 MCP 设计规范](./agent.md)。本文按任务列出交付范围与通过条件，PR 拆分见第 7 节。

## 1. 现状评估

### 1.1 Rust 核心基本可移植

依赖的 iroh、mdns-sd、tokio、rmcp、blake3、if-addrs 都支持 Windows。协议（`koko-proto`）、配对、授权、仲裁器、审计、outbox、剪贴板流式传输都是平台无关的逻辑。阻碍 Windows 运行的只有以下几处：

| 位置 | 问题 | 影响 |
| --- | --- | --- |
| `crates/koko-daemon/src/desktop.rs` `serve_video` | 视频通道是 `#[cfg(unix)]` 的 Unix socket，非 Unix 直接返回 `desktop_unavailable` | Windows 被控端无法推流 |
| `crates/koko-agent/src/main.rs` `koko_directory()` | 只读 `HOME` 环境变量 | Windows 上 `pair`、`mcp` 默认身份路径直接报错 |
| `crates/koko-p2p/src/clipboard.rs` 接收文件 | 路径校验 `koko_proto::safe_relative_path` 只按 `/` 切分，并检查 `.`、`..`、空段和 NUL | **安全问题**：在 Windows 上，`..\..\x` 或 `C:\x` 这样的单个分段能通过校验，`Path::join` 后会逃出接收目录或变成绝对路径 |
| `crates/koko-p2p/src/clipboard.rs` 测试 | 使用 `std::os::unix::fs::symlink` / `PermissionsExt`，未加 `cfg(unix)` | Windows 上 `cargo test` 编译失败 |
| `crates/koko-daemon/src/desktop.rs` `execute` / `native` | CLI 独立模式依赖 macOS 的 `koko-desktop` | Windows 上独立 daemon 只能返回 `desktop_unavailable`，可接受 |
| `crates/koko-capture`、`crates/koko-input` | 前者只有 macOS 权限探测，后者是空 crate | 正是 Windows 平台层的落点 |

协议本身已为跨平台留了口子：`PointerEvent` 的 `source_os`（`KeyboardPlatform::Windows`）、mDNS TXT 的 `os` 字段（取 `std::env::consts::OS`），以及 macOS 端已有的 Windows 键位映射（`apps/koko-macos/DesktopInput.swift` 的 `windowsShortcut`）。

### 1.2 主要工作量在原生层

macOS 的原生层是约 8000 行 Swift（`apps/koko-macos/`），承担了以下职责，Windows 需要逐项重做：

- **被控端执行器**：按行读取 daemon 输出的 `Desktop request`，执行显示器枚举、截图、H.264 推流、音频、键鼠、剪贴板、UI 树、壁纸、音量、Agent 高危规则检查，再写回 `desktop-reply`。
- **控制端编排**：为不同用途启动多个 `koko-agent` 子进程，解码显示视频，合并键鼠事件队列，按 RTT 自适应画质，以及剪贴板和 outbox 的流程（集中在 `LocalConnection.swift`）。
- **应用外壳**：配对和审批界面、设置、Agent 指示条、托盘或后台运行、开机自启、保持唤醒、自动更新。

### 1.3 已按 Swift 源码核对的协议格式

以下格式已写入 [架构设计](./architecture.md)，供 Windows 实现及后续实机比对使用。

- 视频记录类型 5、6、7（`audioFormat`、`audioFrame`、`syncFrame`）的载荷格式。当前音频优先 AAC-ELD、回退 AAC-LC，格式记录带 magic cookie，音频包带序号；类型 7 为历史带时间戳视频帧，仅保留接收兼容。源码依据及准确布局已补入 `architecture.md`。
- 每种 `Desktop request` 对应的回复 JSON，例如 `displays` 的应用回复包含 `host_name`、`video`、`clipboard`、`clipboard_stream` 和 `outbox`，daemon 对外返回时丢弃 `outbox` 并加入 `control`。
- `pointer` 中的 `scroll` 单位（macOS 用像素单位滚动，`wheel1 = dy`，`wheel2 = dx`），以及修饰键位（Core Graphics 修饰位右移 16 位，掩码 `0xbf`）。
- `UiNode.role` 使用去掉 `AX` 前缀的角色（如 `Button`），安全输入框和搜索框使用 `SecureTextField`、`SearchField`，并跳过 `AXMenuBar` 子树。

Windows 端按文档中的协议格式实现。实机样例与采集方法见 [协议样例采集](./protocol-capture.md)。

## 2. 三种方案

| 方案 | 做法 | 成本与收益 | 适用条件 |
| --- | --- | --- | --- |
| **A. Rust 平台层 + Tauri v2 外壳（推荐）** | 采集、编码、键鼠、剪贴板、UIA 用 Rust 的 `windows` crate 写进 `koko-capture` / `koko-input`。被控端执行器沿用现有的 daemon 行协议。界面用 Tauri v2（WebView2），控制端视频用 WebCodecs 硬解。 | 单一工具链，`cargo test` 和 clippy 可直接在 `windows-latest` CI 上跑，Codex 最擅长在这种环境下工作。平台层以后可以复用到 Linux。这也符合架构文档原定的 `koko-input` 和 Tauri 规划。代价是 Windows API 的 COM 调用在 Rust 里比较繁琐，WebView 渲染视频需要实测延迟。 | 希望长期维护一套代码，后续还要做 Linux |
| B. C# / .NET 8 + WinUI 3 原生外壳 | 结构完全对标 Swift 应用：原生外壳通过子进程行协议驱动 `koko-daemon` / `koko-agent`，平台 API 用 CsWinRT 和 Vortice（D3D11、Media Foundation）。 | Windows 界面体验最好，D3D 渲染和 Media Foundation 的资料丰富。代价是仓库变成三种语言、三套工具链，平台层无法复用到 Linux，Codex 需要同时维护 Swift、C# 和 Rust 三份对等逻辑。 | 首要目标是 Windows 控制端的原生体验 |
| C. 只做 Windows 被控端（无界面框架） | 只完成下文的阶段 0 和阶段 1：一个 Rust 写的 Windows 被控端程序（控制台或托盘），由 Mac 或 MCP Agent 控制 Windows。 | 最快拿到可用结果，大约是 A 的三分之一工作量。Windows 电脑不能反过来控制别人，审批界面也很简陋。 | 近期目标只是「Agent / Mac 操作 Windows 电脑」 |

原方案采用 A，先完成 Rust 平台层与独立被控端。图形版阶段选择与 B 相同的原生窗口路线，使用 Windows 自带的 WPF 承载界面，继续沿用 Rust 平台层与进程协议。

下列证据出现时，方案需要调整：

- 阶段 2 原型中，WebView2 + WebCodecs 在 1080p60 下端到端延迟比 macOS 控制端高出 30 ms 以上，或者持续掉帧：改为 Rust 侧用 D3D11 交换链渲染到原生子窗口，Tauri 只负责非视频界面。
- 若决定 Windows 控制端界面体验优先于代码复用：改用方案 B 的外壳，平台层仍保留 Rust 实现，以 DLL 或子进程的形式供 C# 调用。

## 3. 需要用户先确认的决定

以下几项会改变范围或接口，默认值按推荐填写。若用户没有另作说明，按默认执行。

| 决定 | 默认 | 说明 |
| --- | --- | --- |
| 最低系统版本 | Windows 10 21H2（19044）及以上，Windows 11 为主测平台 | Windows.Graphics.Capture 要求 1903 及以上；`WDA_EXCLUDEFROMCAPTURE`（把指示条排除在画面外）要求 2004 及以上；去掉采集黄框要求 Windows 11 |
| 数据目录 | `%USERPROFILE%\.koko\` | 与 macOS 的 `~/.koko/` 同构，文档和 MCP 配置可以通用。备选是 `%APPDATA%\Koko\` |
| 锁屏、UAC 安全桌面、登录界面 | 本轮不支持 | 支持这些需要 Windows 服务运行在 session 0，并在 winlogon 桌面拉起辅助进程，工作量与阶段 1 相当，放到后续阶段。远程结束后锁屏与共享时保持唤醒已实现，锁屏后在线可重连但看不到锁屏界面，见[远程结束锁屏与保持在线](./remote-lock.md) |
| 管理员权限窗口 | 本轮不支持注入，但要明确报错 | 受 UIPI 限制，普通权限进程注入不了高权限窗口；要支持需 `uiAccess=true`，前提是代码签名并安装到 Program Files |
| 代码签名 | 先不签，记录 SmartScreen 和 Defender 的表现 | 屏幕采集加输入注入的未签名程序容易被安全软件误报 |
| 设备工具（SSH、终端、端口转发） | 本轮不做 | Windows 作为被控端需要 OpenSSH Server；作为控制端可直接用系统自带的 OpenSSH 客户端 |

## 4. 开发环境与执行顺序

按「是否需要 Windows 实机」安排顺序，先做不需要实机的部分。

| 阶段 | 开发环境 | 验证方式 |
| --- | --- | --- |
| 0、0B | 任意电脑（Mac 或云端 Codex 均可） | GitHub Actions 的 `windows-latest` 跑 fmt、clippy、test；0.6 的协议样例需要用 Mac 实机采集 |
| 1、2、3 | 真实的 x64 Windows 电脑，建议直接在上面运行 Codex CLI | 实机验收 |

Windows 实机的要求：x64 处理器，带独立显卡或 Intel 核显，接两块缩放比例不同的显示器（例如 100% 和 150%）。不要用 Apple Silicon Mac 上的 ARM 版 Windows 虚拟机，也不要通过远程桌面（RDP）测试采集和编码：这两种环境没有真实的硬件编码器，显示驱动也不同，结果不可信。阶段 1 完成后，可以从 Mac 用 KoKo 本身控制这台电脑来调试。

### 阶段 1 Windows 实机准备

- 使用 x64 实机和本地交互桌面。优先选已更新的 Windows 11，KoKo 的最低目标仍为 Windows 10 21H2（19044）。接两块物理显示器，将缩放分别设为 100% 和 150%，并能把副屏放到主屏左侧或上方。Apple Silicon 上的 ARM Windows 虚拟机和 RDP 会改变采集与显示环境，实机验收使用直接登录的桌面。
- 使用带 H.264 硬件编码能力的 GPU（例如支持该功能的 Intel 核显或独立显卡），安装设备厂商当前适用的正式驱动。验收时用 Media Foundation 枚举并确认实际启用硬件 H.264 编码器。建议至少 16 GB 内存、SSD 预留约 40 GB 给工具链和构建产物。[Microsoft Media Foundation 编码器枚举](https://learn.microsoft.com/en-us/windows/win32/api/mfapi/nf-mfapi-mftenumex)
- Windows 实机与 Mac 接入同一可互通的局域网。将可信的 Windows 网络设为「专用」，在该配置文件放行入站 UDP 27688（KoKo）和 UDP 5353（mDNS）。准备两个不同的本地标准用户。主账号运行 KoKo，第二个账号验证同机另一 SID 无法连接私有视频命名管道。

#### 安装 Windows 原生工具链和 Codex CLI

1. 安装 Git for Windows x64。安装独立的 Visual Studio Build Tools，选择「使用 C++ 的桌面开发」，确认包含 MSVC C++ x64/x86 工具及一个 Windows 10 或 11 SDK。完整 Visual Studio IDE 可选。[Git for Windows](https://git-scm.com/install/windows) · [Microsoft C++ Build Tools](https://learn.microsoft.com/en-us/cpp/build/building-on-the-command-line)
2. 下载并运行 x64 版 `rustup-init.exe`，然后在新 PowerShell 窗口安装并检查工具链。预期 `rustc -vV` 报告 `host: x86_64-pc-windows-msvc`。[Rust 安装](https://rust-lang.org/tools/install/) · [Rust MSVC 先决条件](https://rust-lang.github.io/rustup/installation/windows-msvc.html)

   ```powershell
   rustup default stable-x86_64-pc-windows-msvc
   rustup component add rustfmt clippy --toolchain stable-x86_64-pc-windows-msvc
   rustc -vV
   git --version
   ```

3. 在 Windows 原生 PowerShell 中使用 OpenAI 独立安装器。安装或更新使用同一条命令。这条命令为安装脚本启动单独的 PowerShell 进程，无需 Node.js。安装后重开 PowerShell，用 ChatGPT 账号在浏览器登录。[OpenAI CLI 安装](https://learn.chatgpt.com/docs/codex/cli#getting-started) · [CLI 登录](https://learn.chatgpt.com/docs/developer-commands#codex-login)

   ```powershell
   powershell -ExecutionPolicy ByPass -c "irm https://chatgpt.com/codex/install.ps1 | iex"
   ```

   ```powershell
   codex --version
   codex login
   codex login status
   ```

4. 用 Git 将仓库克隆到标准用户可写的本地目录，例如 `C:\src\koko`。在仓库根目录运行 `codex`，并读取仓库 `AGENTS.md`、`docs/development.md`、`docs/windows-plan.md`。若要由本机 CLI 创建 PR，可另装 GitHub CLI，运行 `gh auth login --git-protocol https --web` 和 `gh auth setup-git`。[GitHub CLI 认证](https://cli.github.com/manual/gh_auth_login)

5. 在用户配置 `%USERPROFILE%\.codex\config.toml`（自定义时用 `%CODEX_HOME%\config.toml`）合并以下项目。原生 `elevated` 沙箱首次设置需要管理员批准，之后从普通用户终端运行 Codex。用 `/status`、`/debug-config` 和 `/permissions` 检查生效配置及工作区权限。受管设备遵循 IT 策略；MXC 是兼容设备可选的沙箱，不是 KoKo 的实机验收环境。[OpenAI Windows 沙箱设置](https://learn.chatgpt.com/docs/windows/windows-sandbox#configure-a-legacy-fallback) · [Codex 配置参考](https://learn.chatgpt.com/docs/config-file/config-reference#configtoml)

   ```toml
   [windows]
   sandbox = "elevated"
   ```

6. 在仓库根目录运行开发检查。若诊断提示缺少 MSVC 链接器或 SDK 环境，先确认组件已安装，再从开始菜单打开 `x64 Native Tools Command Prompt`，输入 `powershell` 启动继承工具链环境的 PowerShell 后重试。若沙箱阻止首次依赖下载，可在普通用户终端运行 `cargo fetch --locked`。启动 `codex` 后也可在同一仓库运行这些检查，确认它能调用本机工具链。[Microsoft 开发者命令提示符](https://learn.microsoft.com/en-us/cpp/build/building-on-the-command-line#developer-command-prompt-shortcuts) · [OpenAI 沙箱网络排查](https://learn.chatgpt.com/docs/windows/windows-sandbox#sandboxed-commands-cannot-reach-the-network)

   ```powershell
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --locked
   codex
   ```

采集、硬件编码、UI Automation、SendInput、命名管道 ACL 和 Mac 配对测试在真实 Windows 用户会话中执行。用普通用户终端启动 KoKo，保留 Codex 沙箱用于代码和构建任务。实机准备完成后，记录 Windows build、显卡与驱动版本、两块屏幕的缩放以及工作区检查结果。

## 5. 分阶段实施

### 阶段 0：工作区跨平台化（纯 Rust，CI 可验证）

| 任务 | 内容 | 通过条件 |
| --- | --- | --- |
| 0.1 CI | 新增 `.github/workflows/ci.yml`，矩阵为 `macos-latest` 和 `windows-latest`，执行 `development.md` 中的 fmt、clippy、test 三条命令 | 两个平台都通过 |
| 0.2 测试可编译 | `clipboard.rs` 里依赖 Unix 的测试加 `#[cfg(unix)]`。符号链接跳过和不可读文件这两条用例，在 Windows 上用等价方式各补一条（符号链接创建需要开发者模式，不满足时跳过并注明原因） | Windows 上 `cargo test --workspace --locked` 通过 |
| 0.3 数据目录 | 在 `koko-p2p` 增加一个函数，返回 `~/.koko`（Unix 用 `HOME`，Windows 用 `USERPROFILE`），`koko-agent` 的 `koko_directory()` 改为调用它 | Windows 上 `koko-agent pair`、`koko-agent mcp` 无需显式传入密钥路径 |
| 0.4 **剪贴板路径安全（P0）** | 接收端在 Windows 上额外拒绝：含 `\`、`:`、`<>"|?*` 和控制字符的分段；保留设备名（`CON`、`PRN`、`AUX`、`NUL`、`COM1`–`COM9`、`LPT1`–`LPT9`，不区分大小写，含扩展名形式）；以点或空格结尾的分段。拼接后再确认路径仍位于接收目录内。不合法时整批作废，返回 `clipboard_invalid`。错误码分两层：协议层（`koko_proto::safe_relative_path`，含 NUL、`.`、`..`、空段、绝对路径）在请求入口校验，所有平台都返回 `invalid_command`，保持不变；只有通过协议校验、但 Windows 文件系统不接受的名称才返回 `clipboard_invalid`。是否把 `\` 和 `:` 也加进跨平台的 `safe_relative_path`，在 PR 里给出影响评估，由用户决定 | 新增单元测试覆盖上述每一类输入，在 Windows CI 上运行 |
| 0.5 视频通道 | 把 `serve_video` 的 Unix socket 抽成「本机私有视频通道」，Unix 用现有实现，Windows 用 `tokio::net::windows::named_pipe`：管道名随机生成（`\\.\pipe\koko-video-<随机>`），设置 `first_pipe_instance(true)` 和 `reject_remote_clients(true)`，并**显式指定只允许当前用户 SID 访问的安全描述符**（Windows 管道的默认 DACL 会给 Everyone 读权限）。`Desktop request` 的 `video_socket` 字段在 Windows 上承载管道名，字段名不变。实现 Windows 视频通道时移除 relay_feedback 上的 allow(dead_code)。 | 集成测试：一个模拟应用写入视频记录，经 QUIC 原样到达订阅端；另一用户身份无法连接管道（若 CI 不便测试，写进实机验收清单） |
| 0.6 补全协议文档 | 本轮先将 1.3 节的格式、Desktop 实际回复与当前源码差异写进 `docs/architecture.md`；按 [协议样例采集](./protocol-capture.md) 由用户在一台 Mac 上运行脚本采集。拿到真实输出后再增加 `koko-proto` 的 displays、ui_tree、音视频样例测试，不手工编造样例 | 本轮验收文档；实机采集与样例测试后续补齐 |
| 0.7 子进程生命周期 | 记录 Windows 上的约定，供阶段 1 使用：外壳启动 daemon 和 agent 时使用 `CREATE_NO_WINDOW`，并放进设置了 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job Object，保证外壳退出时子进程一并退出 | 文档说明 |

阶段 0 的跨平台能力在阶段 1 一并进行 Windows 实机验收：在 Windows 上运行 `koko-daemon serve-pair %USERPROFILE%\.koko\host.key 0.0.0.0:27688`，Mac 的 Koko.app 能通过局域网发现它并用连接码配对，截图请求返回 `desktop_unavailable`。这一步证明网络、mDNS 和防火墙路径都是通的，需要在 Windows 防火墙放行 UDP 27688 和 5353，并且网络配置文件为「专用网络」。

#### 0.7 Windows 子进程生命周期约定

阶段 0.7 确定阶段 1 被控端和阶段 2 应用外壳的实现约定。

外壳启动 `koko-daemon.exe`、`koko-agent.exe` 时使用 `CREATE_NO_WINDOW`，标准输入、输出和错误仍通过各自的重定向管道连接。该标志用于控制台程序，不能与 `CREATE_NEW_CONSOLE` 或 `DETACHED_PROCESS` 混用；隐藏控制台不负责进程回收。[Microsoft：进程创建标志](https://learn.microsoft.com/en-us/windows/win32/procthread/process-creation-flags)

外壳创建并持有一个不继承的 Job Object 句柄，通过 `SetInformationJobObject(JobObjectExtendedLimitInformation)` 设置 `BasicLimitInformation.LimitFlags` 中的 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`。最后一个 Job 句柄关闭时，系统终止关联进程；因此不能把该句柄继承或复制给子进程，也不启用 breakaway。普通创建的后代进程默认属于同一 Job。[Microsoft：Job Object](https://learn.microsoft.com/en-us/windows/win32/procthread/job-objects)、[终止标志](https://learn.microsoft.com/en-us/windows/win32/api/winnt/ns-winnt-jobobject_basic_limit_information)

外壳先建立 Job 并设置限制，再将 Job 句柄加入 `STARTUPINFOEXW` 的 `PROC_THREAD_ATTRIBUTE_JOB_LIST`，调用 `CreateProcessW` 时同时指定 `EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW`。Windows 10/11 支持在创建进程时关联 Job，外壳在启动期间被终止也不会留下已创建但尚未归属的子进程。创建成功后，关闭不再使用的线程句柄和父进程中留给子进程的管道副本，保留进程句柄以等待退出并读取退出码。设置 Job、准备启动属性或创建进程失败时，报告原始 Win32 错误并释放本次启动占用的资源。[Microsoft 进程创建属性](https://learn.microsoft.com/en-us/windows/win32/api/processthreadsapi/nf-processthreadsapi-updateprocthreadattribute)

正常退出时先结束会话并关闭对应输入管道，在宽限期内等待子进程退出。无论子进程是否在宽限期内退出，外壳都关闭最后一个 Job 句柄，随后等待仍未退出的直接子进程终止，再释放进程句柄。宽限期时长在实现阶段确定。外壳崩溃或被终止时，系统通过关闭最后一个 Job 句柄回收子进程。关闭窗口并选择后台运行时，外壳继续持有 Job。外壳本身可能已在启动器或 CI 的 Job 中。Windows 10/11 支持嵌套 Job，启动仍须检查 `CreateProcessW` 的结果，并遵守上层 Job 的限制。

阶段 1/2 实机验收覆盖正常退出、子进程在宽限期内未退出、外壳崩溃，以及在启动期间和已启动后强制结束外壳。每种退出场景都应确认无 daemon、agent 或其后代残留。后台运行时会话保持，重启外壳可重新绑定端口与本机通道，启动失败无挂起子进程，从已有 Job 的启动器启动时正常归属或给出明确错误。覆盖正常用户桌面和含空格的安装路径，确认不弹控制台且行协议仍双向工作。

### 阶段 0B：可脱离 Windows 实机的平台逻辑

阶段 1 中有一部分是纯计算或纯协议逻辑，不调用 Windows API，可以先写成平台无关的函数，用单元测试锁定行为，在任何电脑上开发、在两个平台的 CI 上验证。到了阶段 1 只需要把它们接到 Windows API 上。这些代码放在阶段 1 将要使用的 crate 中（`koko-host-windows`、`koko-capture`、`koko-input`），不加 `cfg(windows)`，以便在所有平台上测试。

| 任务 | 内容 | 通过条件 |
| --- | --- | --- |
| 0B.1 行协议驱动 | 新建 `crates/koko-host-windows`：启动 `koko-daemon serve-pair ... --app-desktop`，解析 daemon 的输出行（`Desktop request`、`Pair request`、`Agent control` 等），把请求交给「桌面后端」，再写回 `desktop-reply` 等命令。桌面后端定义为 trait，实现只有两个：阶段 1 的 Windows 实现，以及测试用的假实现（对所有请求返回固定结果）。这里引入 trait 的依据是真实存在两个实现，且能让整条行协议在 CI 上用真实 daemon 进程测试 | 集成测试：真实的 `koko-daemon` 加假后端，由 `koko-agent` 发起配对和 `displays`、`capture` 请求，得到假后端返回的结果；在 macOS 和 Windows CI 上都通过 |
| 0B.2 坐标换算 | 0–9999 协议坐标与显示器物理像素矩形（含负坐标、多显示器、不同缩放）之间的双向换算；`SendInput` 虚拟桌面绝对坐标（0–65535）的换算；UI 树元素边框按所在显示器归一化 | 单元测试覆盖主副屏、副屏在左侧或上方（负坐标）、150% 缩放等组合 |
| 0B.3 键位映射 | Mac 虚拟键码到 Windows 扫描码（含扩展键标志）的对照表；Windows 虚拟键码到 Mac 键码的反向表（供阶段 2 控制端使用）；修饰位（Core Graphics 修饰位右移 16 位）与 Windows 修饰键的互转，以及 `source_os` 两种取值下的映射规则（见 1.2） | 单元测试：两张表互为逆映射（不可逆的键单独列出）；常见快捷键（复制、粘贴、切换应用、截图）的映射结果符合预期 |
| 0B.4 滚动换算 | 协议中的像素滚动量与 `WHEEL_DELTA` 的换算，方向约定写进文档 | 单元测试；方向在阶段 1 实机复核 |
| 0B.5 H.264 封装 | Annex B 到 AVCC 的转换，从码流中提取 SPS/PPS 并生成 `format` 记录；视频记录的读写（长度、类型、载荷） | 单元测试使用 0.6 采集的 macOS 实机样例，生成的 `format` 记录与 macOS 字节一致 |
| 0B.6 音频封装 | AAC 的 AudioSpecificConfig（magic cookie）生成，5、6 号记录的载荷编码，以及 7 号历史视频记录的接收兼容 | 单元测试使用 0.6 采集的样例，编码结果能被 macOS 的解码逻辑接受（字节级比对） |
| 0B.7 UI 树映射 | UI Automation 的 ControlType 到 协议角色名（省略 AX 前缀，见 3.1）的映射表；遍历结果展平为 `UiNode` 列表的逻辑（父节点索引、截断、密码框去值），输入用简单的树结构表示 | 单元测试 |
| 0B.8 高危规则匹配 | Windows 侧的规则判定：进程名或 AUMID 匹配、快捷键规则、关键词规则，读取同一份 `agent-policy.json`，含 Windows 默认值 | 单元测试覆盖 `agent.md` 中列出的每类规则 |

0B.1 的假桌面后端允许使用合成回复，只用于检查行协议驱动。实现时须在测试源码中标注这项例外及数据来源。0B.5、0B.6 的字节级比对仍使用 0.6 的实机样例。

阶段 0B 的总验收：上述测试在 macOS 和 Windows CI 上全部通过；阶段 1 的各任务只剩下调用 Windows API 和实机验收。

#### 0B.3 键位映射的来源与边界

`koko-input::keyboard` 以 macOS SDK 26.5 的 Carbon/HIToolbox `Events.h` 中的 `kVK_*` 为 Mac 键位来源。表中逐行标注 Apple 常量和 Keyboard/Keypad 页的 HID usage。Windows 扫描码取自 [Microsoft Scan 1 Make](https://learn.microsoft.com/en-us/windows/win32/inputdev/about-keyboard-input#scan-codes)，分开保存 make 字节与 E0 标志。VK 取自 [Microsoft Virtual-Key Codes](https://learn.microsoft.com/en-us/windows/win32/inputdev/virtual-key-codes)，键盘等号补充参考 [Microsoft Keyboard Filter](https://learn.microsoft.com/en-us/windows/configuration/keyboard-filter/keyboardfilter-key-names)。ISO、JIS、Help/Insert 和菜单键的物理对应关系依据 [Apple IOHIDFamily 的 HID 映射](https://github.com/apple-oss-distributions/IOHIDFamily/blob/main/IOHIDFamily/Cosmo_USB2ADB.c)。键位表示物理位置，实际字符由目标布局决定。

Windows 控制端按 Set 1 make 和 E0 区分主回车与小键盘回车、独立方向/编辑键与关闭 Num Lock 的小键盘、通用 VK 下的左右修饰键，以及布局相关的 OEM 键。缺少扫描码时，歧义 VK 丢弃，字母与数字的 VK 按美式 ANSI 位置处理。小键盘 Clear 对应 Num Lock 的物理位置，接受 `VK_NUMLOCK` 的原始 45 和旧式 E045；`VK_CLEAR` 加小键盘 5 的扫描码对应小键盘 5。只对含完整物理扫描信息的表项保证往返。

| 键 | 映射与原因 |
| --- | --- |
| ISO Section、JIS ¥、JIS _、JIS 小键盘逗号 | 对应 HID 64、89、87、85（十六进制）的物理键位。OEM VK 与布局有关，小键盘逗号没有统一的 VK。 |
| JIS 英数、かな | 丢弃。对应 HID LANG2/LANG1，Microsoft 记录其扫描码只发送释放事件。Windows 106 键盘的无转换、转换、假名模式另有各自的物理键，IME 模式切换留待实机确定。 |
| PrintScreen、Scroll Lock、Pause/Break | 丢弃。Mac 虚拟键表没有独立位置。历史 HID 桥接会把它们与 F13–F15 合并，这里保留 F13–F15 自身的物理身份。Pause 的 E1 序列不进入 E0/单字节扫描码接口。 |
| Windows 菜单键 | `VK_APPS` / E05D 对应 `kVK_ContextualMenu`。 |
| Mac Fn 与音量键 | Fn 没有通用 Set 1 对应键。音量键属于 HID Consumer 页的媒体控制，本任务仅覆盖 Keyboard/Keypad 页。 |

修饰位依据 Core Graphics 的 `CGEventFlags` 和 macOS SDK `IOKit/hidsystem/IOLLEvent.h` 的设备无关掩码，按右移 16 位后的字节转换。Shift、Ctrl、Option/Alt、Command/Win 与 Caps Lock 状态双向可表示，NumericPad、Help 与 Fn 没有对应的 Windows 聚合修饰状态。左右手来自单独的修饰键扫描码。Windows 控制端先把 Win 编为 Command、Alt 编为 Option。Windows 被控端在 `source_os=macos` 且启用跨系统键位映射时，按 Swift 的 `windowsShortcut` 对调左右 Ctrl/Command 键位和对应标志。Windows 来源、未知来源和关闭设置时按物理意义转换。组合键保留主键，例如 Mac 的 Command+Shift+3 在启用设置时转为 Ctrl+Shift+3。

阶段 1 实机验证扫描码注入、目标键盘布局、Caps/Num Lock 切换和快捷键行为，阶段 2 实机验证 Windows 控制端采集到的 VK、扫描码和 E0 元数据。

### 阶段 1：Windows 被控端执行器（Mac 作为控制端验收）

需要 Windows 实机。在阶段 0B 建好的 `crates/koko-host-windows` 上增加 Windows 桌面后端和可执行入口 `koko-host`。它启动 `koko-daemon serve-pair ... --app-desktop <设备名>`，按[应用与辅助进程的接口](./architecture.md#应用与辅助进程的接口)读写行协议，逻辑对应 `LocalConnection.swift` 的被控端部分。控制台打印连接码，并以 `approve <编号>` 或 `decline <编号>` 回应指定请求，避免过期输入影响后续请求。平台实现放进 `koko-capture` 和 `koko-input` 的 `#[cfg(windows)]` 模块，macOS 的现有代码不动。

进程需要声明 Per-Monitor DPI Aware V2，所有坐标按物理像素和显示器矩形换算。

1.1 与 1.2 的执行器由 [Windows x64 图形版](./windows-portable.md) 启动。截图线程在多次截图之间保持 WinRT 初始化，避免释放最后一个 apartment 后继续调用绑定缓存的激活工厂。实机仍按下面的验收清单验证画面与键鼠。

交付顺序为 1.1 → 1.2 → 1.3 → 1.4 → 1.6 → 1.7 → 1.5。1.1 与 1.2 的代码及自动测试已交付，安装、启动及逐项验收见[显示器、截图、键鼠与生命周期实机验收](./windows-1.2-acceptance.md)。0B.5 与 0B.6 仍需 macOS 实机样例核对。

1.5 已接入：`koko-capture` 的 `SystemAudio` 以 WASAPI 共享模式环回采集默认播放设备，请求 48 kHz 双声道 16 位 PCM，由音频引擎自动转换混音格式，并在同一设备播放静音，保证无声时仍连续出包；`AacEncoder` 使用系统 AAC 编码器（`AACMFTEncoder`）输出原始 AAC-LC，每包 1024 采样。`koko-host` 的 `audio.rs` 按 macOS 被控端的记录顺序发送 `audioFeedback`、`audioFormat`、`audioPTSUs` 与带序号的 `audioFrame`，Magic Cookie 为与 Apple 编码器同构的 MPEG-4 ES 描述符，已在 macOS 上用 CoreAudio 解码实测。码率固定 128 kbps：系统编码器只有 96–192 kbps 四档，换档需重建编码器并产生爆音，因此只保留按确认判断链路中断后每 120 ms 试探一包的节流（`koko_host_windows::audio::AudioPacing`）。每秒检查一次默认播放设备，变化后重开采集，编码器不中断。`audio_volume` 在独立短线程上通过 `IAudioEndpointVolume` 读写系统音量，不占用截图线程。实机仍需按 1.5 的通过条件验证声画同步、弱网表现和音量调节。

1.3 已接入 Windows 持续采集、D3D11 缩放及 NV12 转换、Media Foundation H.264 / H.265 和现有 QUIC 视频通道。Windows 使用控制端声明的 HEVC 解码能力选择 H.265 硬编，兼容路径采用 H.264。帧率按固定节拍调度：画面变化期间每个帧间隔编码一次最新画面，没有变化时重复上一帧，静止 200 ms 后停发。请求 `feedback` 的控制端由与 macOS 被控端相同的 `VideoFlow` 按确认限制在途帧，并在拥塞时动态下调码率（最低 500 kbps），恢复后回升，见[视频反馈与流控](./architecture.md#视频反馈与流控)。硬件链路支持验证 1080p120 与 1080p165。下列实测数据取自改为固定节拍之前、按采集时间戳调度的版本，需按同样方法复测。

性能测试应从当前交互桌面启动，并确认动画窗口出现在采集画面里。Windows 自动化可能在独立桌面启动测试窗口，此时窗口自身的重绘次数与实际被采集的画面无关。通过视频格式记录核对分辨率，按完整秒窗口统计接收帧率及收帧间隔。Mac 与 Windows 双机性能、显示模式切换和锁屏恢复按下表继续验收。

Windows 11 24H2、RTX 3060 上，使用便携 ZIP 中的可执行文件在本机网卡地址进行 QUIC 直连回环。60 秒运动画面实收 1920×1080 H.264 硬编视频，平均 60.0 fps，完整秒窗口收到 60–61 帧，帧序号连续，平均 25.53 Mbps，收帧间隔 P95 为 18.8 ms。该数据覆盖 Windows 采集、编码和传输，双机验收另测局域网传输与 Mac 解码显示。

在同一台机器、同一 165 Hz 运动图案及 1920×1080 H.265 硬编配置下，各采集路径分别跑 18 秒。120 帧档 WGC / DXGI 分别收到 120.0 / 119.9 fps，最长帧间隔 16.1 / 18.7 ms。165 帧档分别收到 165.0 / 154.9 fps，帧间隔 P95 为 8.2 / 12.0 ms，因此高刷继续默认 WGC。可在启动测试进程前设置 `KOKO_WINDOWS_VIDEO_CAPTURE=dxgi` 复测横屏桌面复制路径。

最终便携 ZIP 的默认 WGC 路径通过两档各 60 秒的持续运动测试，均为 1920×1080 H.265 硬编，帧序号连续。120 帧档平均 120.0 fps，完整秒窗口 119–121 帧，实收 36.48 Mbps，帧间隔 P95 为 13.0 ms。165 帧档平均 165.0 fps，完整秒窗口 164–166 帧，实收 50.14 Mbps，帧间隔 P95 为 8.2 ms。禁用 HEVC 协商的兼容性测试收到 1920×1080 H.264 硬编视频，10 秒平均 60.1 fps。以上使用本机网卡地址做 QUIC 直连回环。

Windows 视频长边已扩展到 2560 像素。`100 FPS` 由新版 Mac 控制端和共享协议支持，Windows 同时接受 144 和 240 帧请求。实际档位受当前显示模式和硬编码器约束。测试机器的 Windows 驱动在 1920×1080 和 2560×1440 下均只列出最高 165 Hz 档位，当前桌面为 2560×1440、165 Hz。

在同一 RTX 3060 上，用预先生成的 D3D11 NV12 运动纹理单测硬编码器。1080p H.265、约 73 Mbps 的编码设置以 240 帧每秒输入时连续 16 秒输出 240 帧每秒，合计 3840 帧。相同配置取消输入节奏限制后，中间 14 个完整秒平均输出 379.1 帧每秒。复测命令为 `cargo test --release -p koko-capture --locked hevc_1080p240_hardware_throughput -- --ignored --nocapture`。

同一机器的交互桌面持续运动，WGC → H.265 硬编码 → 本机网卡 QUIC 直连回环，画质选择「清晰」。1080p 的 100 / 144 / 240 帧请求各跑 20 秒，依次实收 100.0 / 144.0 / 165.0 fps。原尺寸 2560×1440 的 60 / 120 / 144 帧档各跑 20 秒，依次实收 60.0 / 120.0 / 143.1 fps。2K165 跑 25 秒，实收 164.5 fps、49.05 Mbps。分辨率来自接收端解析的 H.265 参数集，各档帧序连续。240 Hz 桌面的端到端采集和 Mac 实机仍需验证。

从 `KoKo-Windows-x64-2K-HEVC.zip` 解压复测 2K165，持续运动 35 秒，实际接收 164.4 fps、49.15 Mbps，完整秒窗口收到 163–166 帧，帧间隔 P95 为 7.1 ms，帧序连续。

1.2 的控制台开启跨系统键位映射，可追加 `--no-cross-system-shortcuts` 关闭。人类键鼠请求与采集任务分别处理。仅在确认前台进程完整性高于主机时提前返回 `input_failed`。前台窗口为空时允许点击恢复焦点；无法完成完整性比较时由 Windows UIPI 及 SendInput 结果判定，实际注入失败仍返回 `input_failed`。释放事件不受此前台预检限制。Agent 与已审批 Agent 的注入留到阶段 3 实时策略接入。 [Microsoft SendInput](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-sendinput) · [键盘输入记录](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-keybdinput) · [鼠标输入记录](https://learn.microsoft.com/en-us/windows/win32/api/winuser/ns-winuser-mouseinput)

| 任务 | 内容 | 通过条件 |
| --- | --- | --- |
| 1.1 显示器与截图 | `displays`：`EnumDisplayMonitors` 结合 DisplayConfig 取友好名称，`id` 用稳定值（例如设备路径哈希后截成 u32），不要用枚举序号。`capture` / `screenshot`：Windows.Graphics.Capture 单帧采集，经 WIC 编码为 PNG 或 JPEG，`cursor` 参数对应 `IsCursorCaptureEnabled`。`wallpaper`：通过 `IDesktopWallpaper` 读取主显示器壁纸并转成 JPEG | Mac 控制端能看到 Windows 的设备卡片和封面；在 100% 与 150% 缩放的双屏组合下截图比例正确 |
| 1.2 键鼠 | `pointer`：`SendInput` 搭配 `MOUSEEVENTF_ABSOLUTE \| MOUSEEVENTF_VIRTUALDESK`，0–9999 坐标映射到对应显示器的矩形。`scroll` 把像素换算成 `WHEEL_DELTA` 倍数（可用高精度滚轮的任意值），方向要实测对齐。键盘：建立「Mac 虚拟键码 → Windows 扫描码」对照表，用 `KEYEVENTF_SCANCODE` 发送，注意扩展键标志，确保与键盘布局无关。修饰键：`source_os=windows` 时 Command→Win、Option→Alt 原样还原；`source_os=macos` 时默认把 ⌘ 映射为 Ctrl，做成可关闭的设置项，与 macOS 的「跨系统键位映射」对称。`text` 用 `KEYEVENTF_UNICODE`，正确处理代理对。收到 `Pointer closed` 或 `release` 时释放所有按住的键和按钮。前台是高权限窗口时（比较前台进程的完整性级别），返回 `input_failed` 并在被控端提示原因；若要新增错误码，先在 PR 中说明 | Mac 控制 Windows：拖动窗口、右键菜单、双击、滚动、Ctrl+C / Ctrl+V / Alt+Tab、中文与 emoji 文本输入都正确；对高权限窗口操作时有明确提示 |
| 1.3 视频 | Windows.Graphics.Capture 输出 D3D11 纹理，送入 Media Foundation H.264 编码器（优先硬件 MFT，通过 DXGI Device Manager 零拷贝；不可用时回退到软件 MFT）。设置 `CODECAPI_AVLowLatencyMode`、关闭 B 帧、最长 2 秒一个关键帧。把 MF 输出的 Annex B 转成 AVCC，提取 SPS/PPS 写成 `format` 记录，格式变化时重发。按所选 `edge` 缩放，`fps` 档位对应采集的最小帧间隔。用 `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)` 把 KoKo 自己的窗口排除在画面外 | Mac 端稳定显示 1080p60；切换显示器、改变分辨率、锁定再解锁后都能恢复；记录被控端 CPU、内存、编码器类型和接收帧率；另一用户无法连接管道：同机另一普通用户以 In、Out、InOut 连接均须明确拒绝访问（超时或找不到管道不算通过），当前用户仍能正常传输 |
| 1.4 剪贴板 | `clipboard_read`：模拟 Ctrl+C，读取 `CF_UNICODETEXT` 或 `CF_HDROP`。`clipboard_target`：在 `%LOCALAPPDATA%\Koko\Received\<transfer>` 新建目录。`clipboard_publish`：写入 `CF_HDROP`（附带 `Preferred DropEffect = copy`）或文本，再模拟 Ctrl+V。文件字节仍由 daemon 读写 | Mac 与 Windows 之间双向传输文字、单个大文件（大于 4 GB）、含中文名和空文件夹的目录；含非法字符的 Mac 文件名得到明确的错误提示 |
| 1.5 音频与音量 | WASAPI loopback 采集，经 MF AAC-LC 编码，按 0.6 核对的格式经独立音频流发送 5、6 号记录。`audio_volume` 通过 `IAudioEndpointVolume` 读取和设置系统音量 | Mac 端声画同步，误差在 macOS 互控的水平以内；双向调节音量有效 |
| 1.6 本机输入检测 | 用 `WH_MOUSE_LL` / `WH_KEYBOARD_LL` 钩子监听本机实体输入，按 `LLMHF_INJECTED` / `LLKHF_INJECTED` 过滤掉自己注入的事件，检测到真实输入时向 daemon 写 `local-input` | Agent 操作期间动一下本机鼠标，Agent 即被暂停 |
| 1.7 outbox | 暂只提供命令行入口 `koko-host send <路径...>`，写 `outbox {"paths":[…]}`。拖拽发送浮窗放到阶段 2 | Mac 控制端能收到 Windows 发出的文件 |

阶段 1 的总验收：按 [macOS 双机测试](./macos.md) 的人工远控清单，用 Mac 控制 Windows 全部通过；`koko-agent mcp` 能对 Windows 被控端执行 `koko_screenshot`（UI 树和高危审批在阶段 3 完成，此前 Agent 的输入按现有规则会被拒绝，因为没有策略检查）。

Windows 图形版已接入 1.4 的剪贴板文件流。Win32 键鼠执行器触发复制和粘贴，WPF 在桌面线程读取或写入 `CF_HDROP`，文件数据仍由 `koko-agent` 和 daemon 流式传输。Windows 回环验证了 Ctrl+C、Ctrl+V、中文文件名、空目录和文件内容。Mac 到 Windows 的双机界面实测仍待完成。

### 阶段 2：Windows 应用与控制端

当前 `apps/koko-windows/` 使用原生 WPF 窗口，兼顾 Windows 10 和 11，无需额外部署 WebView2 或 Windows App SDK。界面通过私有标准输入输出管道驱动现有 `koko-host` 和 `koko-agent`，QUIC、截屏和输入仍由 Rust 执行。现有 macOS 界面作为设备、共享、配对、设置和远控窗口的交互基准。

图形版已接入托盘、本机共享、临时验证码、直连邀请、配对审批、清除信任、设备列表、伙伴连接和观看模式。控制端通过独立的 QUIC 视频订阅接收 H.264 或 HEVC，用 Media Foundation 解码。切换屏幕、尺寸、画质或目标帧率会重新订阅，输入和显示器枚举继续使用各自的命令通道。切屏时会保留上一帧，并通过现有命令通道获取新屏预览。Windows 控制端独立订阅远端系统音频，以 FDK AAC 解码并通过 WASAPI 播放。两端支持采集时钟时，用视频呈现时刻调整音频队列。可在 x64 VS 开发环境中运行 `python tests/windows/audio_session.py target/koko-windows`，使用生成的音视频样本验证成品包的切屏、帧率、静音和恢复。在命令末尾加 `--weak` 可用单路径测试主机对加密的 UDP 数据包限速、引入抖动和丢包，核对实际播放中断和估算声画偏差。Mac 与 Windows 双机仍需实测。

| 任务 | 内容 | 通过条件 |
| --- | --- | --- |
| 2.1 外壳 | 主窗口（本机共享开关、连接码、直连邀请、设备列表、配对审批弹窗）、设置（常规、安全、清除信任、跨系统键位映射）、托盘图标、关闭窗口后后台运行、单实例、开机自启（`HKCU\...\Run`）、保持唤醒（`SetThreadExecutionState`）。界面文案沿用 macOS 版 | 被控端的全部操作都能在界面上完成，不再依赖控制台 |
| 2.2 控制端连接 | 按 macOS 的方式为各用途启动 `koko-agent` 子进程（`discover`、`pair`、`remote-stream`、`remote-video`、`clipboard-pull` / `clipboard-push`、`outbox-pull`、`remote`），逻辑对应 `LocalConnection.swift` 的控制端部分。先保持子进程模型以对齐行为，合并成单进程留作后续优化 | 局域网发现、连接码、直连邀请三种方式都能连上 Mac |
| 2.3 视频显示 | Windows 控制端优先验证使用 Media Foundation 和 D3D11 接收 `remote-video`，沿用现有帧反馈和独立音频流。验证硬解、渲染与同步后接入窗口 | Windows 控制 Mac 达到 1080p60，延迟与 Mac 互控相近 |
| 2.4 控制端输入 | 远控窗口获得焦点时安装低级键盘钩子，截获 Win 键、Alt+Tab 等系统组合键。Windows 虚拟键码映射为 Mac 键码，`source_os=windows`。鼠标坐标归一化到 0–9999。移植 Swift 的键鼠事件队列合并逻辑。远控时关闭本机 IME，让按键原样发给被控端，由被控端的输入法处理 | Windows 控制 Mac：快捷键映射、中文输入、拖拽都正确 |
| 2.5 剪贴板与发送 | 控制端的 ⌘C / ⌘V 流程改用 Ctrl+C / Ctrl+V；被控时拖拽文件弹出发送浮窗 | 与 macOS 功能对齐 |
| 2.6 安装与更新 | `scripts/build-windows.ps1` 已可生成单文件便携版、便携 ZIP 和 `SHA256SUMS.txt`。「设置 → 关于」已支持从 GitHub 发布页检查更新，按 SHA-256 校验后替换便携版或解压目录并重启（[关于与更新](./windows-portable.md#关于与更新)）。后续提供安装包、专用网络防火墙规则和 CI 构建来源证明 | 全新的 Windows 机器上安装后无需手动放行防火墙；能从旧版本应用内升级 |

阶段 2 的总验收：Windows↔Mac 双向控制、Windows↔Windows 互控都通过人工远控清单。

### 阶段 3：Agent 能力对齐

| 任务 | 内容 | 通过条件 |
| --- | --- | --- |
| 3.1 UI 树 | 用 UI Automation 遍历前台窗口的 Control View，把 ControlType 映射到协议角色名（Button→`Button`、Edit→`TextField`，密码框→`SecureTextField` 等），保证 `koko-agent` 的格式化逻辑和 Agent 看到的词汇与 macOS 一致。密码框（`IsPassword`）不输出值；边框按所在显示器归一化 | `koko_get_ui_tree` 在记事本、资源管理器、Edge 中能返回可点击的元素 |
| 3.2 高危规则 | 沿用 `~/.koko/agent-policy.json` 的同一格式。`command_apps` 和 `protected_apps` 在 Windows 上按进程名或 AUMID 匹配，默认值换成 Windows 对应程序（`WindowsTerminal.exe`、`cmd.exe`、`powershell.exe`、`pwsh.exe`、`regedit.exe`、`mmc.exe`、`Taskmgr.exe`、`SystemSettings.exe` 等）。快捷键规则增加 Win+R、Alt+F4、Ctrl+Shift+Esc、Shift+Delete、Win+X。关键词规则按点击位置的 UIA 元素名称判断 | [Agent 设计规范](./agent.md#高危操作审批)中的审批场景在 Windows 上全部通过 |
| 3.3 指示条与停止 | 置顶的分层窗口作为指示条，用 `WDA_EXCLUDEFROMCAPTURE` 排除在采集画面外。提供停止、让 Agent 继续、求助卡片、审批按钮。停止快捷键用 `RegisterHotKey` 注册 Ctrl+Alt+Win+.，先确认与系统快捷键不冲突 | 指示条不出现在 Agent 的截图里；快捷键在任意应用中都能停止 Agent |

阶段 3 的总验收：用 Claude Desktop 通过 MCP 操作 Windows 被控端，跑通 `agent.md` 中 M2 至 M5 的验收项。

### 后续阶段（不在本轮）

锁屏、UAC 安全桌面和登录界面（需要 Windows 服务）；`uiAccess` 与代码签名；Windows 作为被控端的设备工具（OpenSSH Server）；控制端合并为单进程、单条 QUIC 连接；跨公网直连与中继。

## 6. 风险与已知限制

| 风险 | 应对 |
| --- | --- |
| Windows 10 上 Windows.Graphics.Capture 有黄色边框 | 写进说明；Windows 11 上设置 `IsBorderRequired = false`。若必须去掉，评估 DXGI Desktop Duplication 作为 Windows 10 的备选路径 |
| 双显卡笔记本上硬件编码器与采集所在的 GPU 不一致 | 用采集纹理所在的 D3D 设备创建编码器；失败时回退到软件 MFT，并在设置里显示当前使用的编码器 |
| 软件 MFT 在高分辨率下达不到 60 FPS | 回退时自动降到 30 FPS 和较低分辨率 |
| 安全软件误报（未签名、截屏、注入输入） | 阶段 1 起记录 Defender 的行为；正式发布前申请代码签名证书 |
| 网络配置文件为「公用网络」时 mDNS 被拦截 | 界面上提示切换为「专用网络」，并引导使用直连邀请 |
| Windows 默认 Ctrl+Alt+Del 无法通过 `SendInput` 发送 | 本轮不支持，界面上不提供该按钮 |
| 跨平台文件名不兼容（Mac 文件名可以含 `:` 等字符） | 按 0.4 节作为整批错误返回；是否改为自动重命名，待用户决定 |

## 7. 给执行者（Codex）的约定

1. 动手前读 `AGENTS.md` 和 `docs/development.md`，严格遵守其中的验证与文档规则。
2. **不修改 Swift 代码**。改动共享 Rust 代码（`koko-proto`、`koko-p2p`、`koko-daemon`、`koko-agent`）时，必须保证 macOS 行为不变，并在 macOS 和 Windows 两个平台的 CI 上都通过。
3. 提交信息与 PR 标题遵循[开发规则](./development.md#提交信息与-pr-约定)，方案编号放在正文末行。0.7 生命周期文档随 0.5 一并交付（#7），原独立 PR #8 已关闭。PR 描述写明目标、改动、自动化验收结果，以及**仍需实机验证的场景**。
4. 协议格式以 `docs/architecture.md` 为准。发现 Swift 实现与文档不一致时，先在 PR 里指出，不要自行选择其中一方。
5. 任何新增错误码、新增命令字段或数据目录的变化，都属于接口变更，需要先说明影响、经用户同意后再实现，并同步更新文档。
6. 每个阶段结束时更新本文的状态，并在 `docs/README.md` 的索引中保持本文可以找到。
7. 同时开放的 PR 最多两个。前序 PR 合并后才能创建下一任务分支。临时验证分支仅在本地使用。

## 8. 进度

| 阶段 | 状态 |
| --- | --- |
| 0 工作区跨平台化 | 本轮代码与文档交付已完成，仅 0.6 的 Mac 实机样例及相应测试待补。Windows 实机验收纳入阶段 1。 |
| 0B 可脱离实机的平台逻辑 | 0.6 采集脚本 #10 已合入。0B.1 已合入，0B.2 已交付。0B.3 已交付可移植键位映射。0B.4 已交付双向滚动量换算，方向待阶段 1 实机复核。0B.7 已交付可移植 UI 树映射，UI Automation 接入留到阶段 3。0B.8 已交付可移植高危规则判定，实机审批留到阶段 3。0B.5、0B.6 等待 Mac 实机样例 |
| 1 Windows 被控端 | 1.1 与 1.2 的显示器、截图及键鼠代码已交付，见[联合验收清单](./windows-1.2-acceptance.md)。1.3 已接入 H.264 和 H.265 推流，双机性能与恢复场景仍待验证。 |
| 2 Windows 应用与控制端 | 未开始 |
| 3 Agent 能力对齐 | 未开始 |

| 阶段 0 任务 | 交付与剩余验证 |
| --- | --- |
| 前置编译修复、0.2、0.1、方案文档 | #4、#1、#2、#5 已合入；0.1/0.2 均经完整 macOS / Windows CI；阶段名及任务编号已改为 0B、0B.1–0B.8 |
| 0.3 数据目录 | #6 已合入，两平台完整 CI 通过；真实 Windows↔Mac 配对纳入阶段 1 实机验收 |
| 0.4 剪贴板路径安全 | #3 已合入，rebase 后完整两平台 CI 通过；真实应用双向文件传输待阶段 1 |
| 0.5 视频通道 | 已在 #7 实现并覆盖真实 QUIC 和实际管道 DACL 测试；另一用户身份拒绝访问及真实应用接入纳入阶段 1 实机验收，见 #7 清单 |
| 0.7 生命周期 | 文档约定并入 #7；创建、退出与崩溃清理的代码和实机验收属于阶段 1/2 |
| 0.6 协议 | 协议文档 #9 已合入。macOS 已修复 `audio_volume` 缺字段，脚本同时采集只读音量回复。采集入口与验收见[单机自动采集步骤](./protocol-capture.md)。待用户提供实机原始样例后补入样例和对应测试 |

| 阶段 0B 任务 | 交付与剩余验证 |
| --- | --- |
| 0B.1 行协议驱动 | `koko-host-windows` 提供 daemon 进程、事件及桌面后端接口。真实 daemon 和 agent 配合仅用于测试的合成后端验证配对、显示器列表和截图往返。Windows 桌面后端留到阶段 1。 |
| 0B.2 坐标换算 | `koko-input` 提供协议坐标与显示器物理像素的双向换算、虚拟桌面绝对坐标换算，以及 UI 树边框归一化。数学测试覆盖负坐标、混合缩放、跨屏边框和舍入边界。Windows 输入事件的落点留到阶段 1 实机验收。 |
| 0B.7 UI 树映射 | `koko-capture::ui_tree` 将树快照转换为协议 `UiNode`。按深度优先顺序保留最近的输出父节点，按元素中心选择显示器并保留显示器 ID。测试覆盖节点数、深度和访问数上限，以及 `IsPassword` 为真时移除值（包括静态文本的标签回退）。前台窗口和属性采集、超时及真实应用验收留到阶段 3。 |
