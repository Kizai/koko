# 远程结束后锁屏与保持在线

[返回文档目录](./README.md)

本文记录被控端「远程结束后自动锁屏」和「锁屏后保持在线」的行为、平台机制调研结论和实机验收清单。目标参考 UU 远程：控制端关闭远程后被控端立即锁屏；只要设备显示在线，就能再次远程连接。KoKo 只走局域网和 Tailscale、ZeroTier、WireGuard 等组网，不用公网中继，所以「在线」靠被控端自身不睡眠，而不是靠云端唤醒。

## 当前行为

| 场景 | macOS 被控端 | Windows 被控端 |
| --- | --- | --- |
| 控制端主动断开 | 立即锁屏 | 立即锁屏 |
| 控制端退出、崩溃、睡眠或断网 | daemon 在该控制端最后一条连接关闭 30 秒后结束会话，随后锁屏 | 同左 |
| 在被控端本机点「断开远程会话」或「清除信任」 | 不锁屏，本机有人 | 不锁屏 |
| 人离开时 Agent 仍在操作 | 等 Agent 会话也结束后锁屏 | 同左 |
| 只有 Agent 会话，从未有人连接 | 不锁屏 | 不锁屏 |
| 锁屏之后 | daemon、QUIC 监听和局域网发现保持运行，控制端看到在线，可重新连接 | 同左 |
| 锁屏界面能否远程查看并输入密码 | 待实机验收，见下文 | 不能，需要 Windows 服务化 |

设置项：

- macOS「设置 → 常规」：「让这台 Mac 保持唤醒状态」默认改为「开启远程协助时」；新增「使用电池时也保持唤醒」（默认关）和「远程结束后自动锁屏」（默认开）。
- Windows「设置 → 常规」：「共享时保持唤醒」（默认开）、「使用电池时也保持唤醒」（默认关）；「设置 → 安全」：「远程结束后自动锁屏」（默认开）。三项都在下次开启共享时生效，与「跨系统快捷键映射」一致。

电池规则两端相同：接电源时，开启共享即阻止闲置睡眠；使用电池时，只在远程会话进行中阻止睡眠，空闲时按系统电源设置睡眠，除非打开「使用电池时也保持唤醒」。两端都不阻止屏幕关闭。

### 会话结束的判定

此前 daemon 只在控制端发送 `disconnect`、或被控端结束会话时撤销人类会话。控制端退出、崩溃、睡眠或断网时不会发送 `disconnect`，人类会话会一直保留，被控桌面一直处于可操作的解锁状态，其他人也无法连接。现在 `koko-daemon` 统计当前人类控制端在 `koko/remote/1` 上打开的连接数（`crates/koko-daemon/src/session.rs` 的 `HumanPresence`），连接数为 0 持续 `HUMAN_ABSENCE`（30 秒）后按「被控端结束远程会话」处理：输出 `Session closed`、清空待领取的文件并刷新临时验证码。

QUIC 客户端空闲超时为 20 秒、保活间隔 2 秒，所以控制端失联后约 20 至 50 秒锁屏。控制端在 30 秒内重连（例如 Wi-Fi 切换）时会话保留。Mac 和 Windows 控制端在远控窗口打开期间都持有一条 `koko-agent remote-stream` 连接，不受影响；用脚本以人类身份只发单次 `koko-agent remote` 命令时，两次命令间隔超过 30 秒会话即结束，需要改用 `remote-stream`。Agent 会话仍按 Agent 自己的 `disconnect` 和仲裁器规则结束，不受这条规则影响。

## macOS 机制

### 锁屏与睡眠

锁屏只是切到登录窗口的锁定界面，用户会话、KoKo、daemon 和网络都继续运行。睡眠会挂起 CPU 和网卡，KoKo 无法应答连接。所以「锁屏后仍在线」只需要阻止睡眠，不需要额外唤醒手段。

macOS 没有锁屏的公开 API。KoKo 的做法（`apps/koko-macos/GeneralPreferences.swift` 的 `ScreenLock`）：

1. 用 `dlopen` 加载私有框架 `/System/Library/PrivateFrameworks/login.framework`，调用 `SACLockScreenImmediate`。macOS 27.0（26A428）上该符号存在。私有接口可能在系统更新中被移除，因此运行时查找，不在链接时依赖。
2. 找不到该符号时发送系统锁屏快捷键 ⌃⌘Q。被控端已有辅助功能权限，`CGEvent` 能发出该快捷键。

没有采用的方案：`CGSession -suspend` 在 macOS 11 起已随菜单栏用户菜单移除；`pmset displaysleepnow` 和启动屏幕保护程序只有在「进入睡眠或开始屏幕保护程序后要求输入密码」设为「立即」时才会锁定，不可靠。

### 阻止睡眠

KoKo 使用 `IOPMAssertionCreateWithName(kIOPMAssertPreventUserIdleSystemSleep)` 阻止闲置系统睡眠，用 `IOPSNotificationCreateRunLoopSource` 监听电源变化并按电池规则释放或重新持有。不使用 `PreventUserIdleDisplaySleep`：锁屏后屏幕常亮既耗电，也把锁屏界面一直显示在本机。控制端重新连接、请求显示器列表时，被控端已有的 `IOPMAssertionDeclareUserActivity(kIOPMUserActiveRemote)` 会点亮屏幕。

系统限制：

- **合盖**：Mac 笔记本合盖后会睡眠，阻止闲置睡眠的断言对此无效。只有接着电源、外接显示器（以及外接键鼠）的「合盖模式」不睡眠。
- **电池**：断言在电池供电时同样有效，因此 KoKo 自己按上面的电池规则决定是否持有。系统在电量极低时仍会强制睡眠。
- **手动睡眠**：从苹果菜单选择睡眠或按电源键，断言不会阻止。

### 唤醒已睡眠的 Mac

- **`pmset womp`（「唤醒以供网络访问」）**：允许 Mac 在睡眠中收到 Wake-on-LAN 魔术包时唤醒，以太网最可靠，Wi-Fi 视机型而定。魔术包是二层广播，只能从同一局域网发出，Tailscale、ZeroTier 等三层组网无法直接转发。
- **Bonjour 睡眠代理**：局域网内有 Apple TV 或 AirPort 等睡眠代理时，可代答部分服务并在有连接时唤醒 Mac，只覆盖系统登记的服务，不覆盖 KoKo 的 QUIC 端口。
- **Power Nap**：睡眠期间周期性短暂唤醒，处理 iCloud、邮件、时间机器等系统任务，不保证第三方应用的监听在此期间可达。

结论：KoKo 不依赖这些机制，而是在需要远程时阻止睡眠。后续如需远程唤醒已睡眠的 Mac，可由同一局域网内另一台在线的 KoKo 设备代发 WoL 魔术包，这仍符合零公网暴露的定位，不在本轮范围。

### 锁屏界面的采集与输入（待实机验收）

- **采集**：Apple 没有承诺用户会话内的 ScreenCaptureKit 在锁屏时能采集到锁屏界面。仓库已有证据是锁屏时被控端返回 `capture_failed`，因此控制端此前提示「锁屏时可从控制中心打开 macOS 屏幕共享」。Apple DTS 对第三方远程软件给出的路径是：在 GUI 会话之外用 `LimitLoadToSessionType` 为 `LoginWindow` 的预登录 LaunchAgent（以 root 运行，不要用 LaunchDaemon 连接窗口服务器），并申请 `com.apple.developer.persistent-content-capture` 授权；有开发者反映 macOS 15 上即使如此仍有问题。
- **输入**：锁屏密码框启用了安全输入，安全输入阻止的是事件监听（event tap 读取按键），`CGEventPost` 在 HID 层发出的按键是否进入密码框，各版本 macOS 表现不一，需要在 macOS 26 和 27 上实测。
- **锁屏状态检测**：Apple DTS 明确表示 `com.apple.screenIsLocked` 等通知和 `CGSessionCopyCurrentDictionary` 中的锁屏键都是实现细节而非 API；`NSApplicationProtectedDataDidBecomeAvailable` 也不保证与锁屏同步。因此本轮不新增锁屏状态字段，控制端仍按 `capture_failed` 提示。

本轮实现只保证「锁屏、在线、可重连」。若实机验收确认锁屏时采集失败，可行路径按成本排列：

1. 继续引导使用 Apple「屏幕共享」完成解锁（已有入口，零开发量）。
2. 在 2027-01-01 切换 Developer ID 签名后，增加预登录 LaunchAgent 采集和注入锁屏、登录窗口，并申请 `persistent-content-capture` 授权。需要安装器写入 `/Library/LaunchAgents`、root 权限的辅助程序和与 `Koko.app` 之间的本地通道，工作量与一个完整阶段相当。
3. 若实测 `CGEventPost` 能输入锁屏密码而采集失败，可在控制端提供「盲输密码解锁」入口，用现有的键盘事件通道发送密码和回车。

## Windows 机制

### 锁屏与阻止睡眠

- `LockWorkStation`（`user32.dll`）请求 Winlogon 切换到安全桌面并立即返回，用户保持登录，`koko-host` 和 `koko-daemon` 进程不受影响。实现见 `crates/koko-host-windows/src/bin/koko_host/power.rs`。
- `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)` 只对调用线程生效，进程退出即失效，因此 `koko-host` 用一个专用线程持有，每 5 秒按 `GetSystemPowerStatus` 的交流电状态和是否有会话重新判断。不设置 `ES_DISPLAY_REQUIRED`，屏幕仍按电源设置关闭。
- 合盖、按电源键的行为由「电源选项」决定，执行状态不会阻止。支持现代待机（Modern Standby，S0 低功耗空闲）的设备在屏幕关闭后进入待机时，网络可能受限，`ES_SYSTEM_REQUIRED` 能否保持 KoKo 可达需要实机验证。

### 锁屏后的采集与输入

锁屏后输入桌面从 `winsta0\Default` 切换到 `winsta0\Winlogon` 安全桌面。普通用户进程无法打开安全桌面：DXGI 桌面复制会返回 `DXGI_ERROR_ACCESS_LOST` 后无法重建，`SendInput` 也无法进入该桌面。因此当前 Windows 被控端锁屏后：控制端能看到在线并重新连接，但看不到画面、无法输入密码，需要在本机解锁。

UU、向日葵等软件的做法：以 LocalSystem 身份安装 Windows 服务，服务运行在 session 0，不直接采集；它监听会话变化（`SERVICE_CONTROL_SESSIONCHANGE`，含 `WTS_SESSION_LOCK`、`WTS_SESSION_UNLOCK`、登录与注销），用 `WTSGetActiveConsoleSessionId` 找到控制台会话，复制自身的 SYSTEM 令牌并以 `SetTokenInformation(TokenSessionId)` 改到该会话，再用 `CreateProcessAsUser` 在 `winsta0\Winlogon` 桌面启动采集代理（`WTSQueryUserToken` 取得的是用户令牌，只能进入用户的 Default 桌面）。代理用 `OpenInputDesktop` 跟随当前输入桌面，并在桌面切换后重建 DXGI 复制；Ctrl+Alt+Del 需要服务调用 `SendSAS` 并开启「软件 SAS 生成」策略。

KoKo 需要的改动：

1. 新增 `koko-service`：服务的安装、卸载、升级，需要管理员权限，便携 zip 无法安装服务，需要安装包和代码签名。
2. 把 `koko-host` 拆成「网络与会话」和「桌面代理」两部分。现有 `desktop_worker` 与 `gui_bridge` 的分工可复用，但代理要能在 Default 与 Winlogon 桌面间重启，并通过命名管道（需要设置允许 SYSTEM 与用户进程的 ACL）回到网络进程。
3. 锁屏、UAC 安全桌面和登录界面一并获得支持。这与 [Windows 兼容开发方案](./windows-plan.md) 中「锁屏、UAC 安全桌面、登录界面：本轮不支持」的评估一致，工作量与阶段 1 相当，留到后续阶段。

## 实机验收

macOS（两台 Mac，被控端开启「远程结束后自动锁屏」）：

1. 控制端在远控窗口点结束会话：被控端立即锁屏；控制端主窗口中被控端仍显示在线，再次「进入桌面」能连上。
2. 控制端直接退出 KoKo、合上控制端笔记本或断开其网络：被控端在约 20–50 秒内锁屏。30 秒内恢复网络时会话保留、不锁屏。
3. 被控端本机点「断开远程会话」：不锁屏。
4. Agent 与人同时连接时人先断开：等 Agent 断开后才锁屏。
5. 被控端接电源、闲置超过系统睡眠时间：`pmset -g assertions` 中能看到「KoKo 保持唤醒以便远程访问」，锁屏后仍可重连。拔掉电源后断言在会话结束时释放（打开「使用电池时也保持唤醒」时保留）。
6. 锁屏后重新连接：记录 macOS 版本、画面是否显示锁屏界面或返回 `capture_failed`，以及用实体键盘转发输入密码和回车能否解锁。结果决定上一节的后续路径。
7. 关闭「远程结束后自动锁屏」后重复第 1 项，被控端不锁屏。

Windows（在 Windows 上用 `scripts/build-windows.ps1` 构建，本机 Mac 无法编译 Windows 代码，`power.rs` 和 `koko-host.rs` 的 Windows 分支、`App.cs`、`MainWindow.xaml` 只在 Windows 上编译）：

1. 编译：`cargo clippy -p koko-host-windows --all-targets --locked -- -D warnings` 与 `scripts/build-windows.ps1` 通过。
2. 第 1–4、7 项同 macOS，锁屏表现为 `LockWorkStation` 切换到锁屏界面。
3. 接电源闲置超过睡眠时间：`powercfg /requests` 的 SYSTEM 一栏列出 `koko-host.exe`，锁屏后仍可重连；使用电池时只在会话中列出。现代待机设备屏幕关闭后能否重连单独记录。
4. 锁屏后重连：确认控制端能连接并给出画面不可用的提示，而不是卡住或判定离线。
