# Freefall Windows：开发与调优手册

## 本地验证版

这条本地分支在 Fenghu146/freefall 的 `main@3b5087c` 上合并了 [#1](https://github.com/Fenghu146/freefall/pull/1)（4109035）和 [#2](https://github.com/Fenghu146/freefall/pull/2)（e49c7c6）。保留 Rust / Win32 桌面端和 Python 服务，复用 #1 的原生窗口与执行策略。#2 的自定义指令支持在主窗口读写，通过标准输入传递 UTF-8 JSON，避免将偏好内容写入命令行。指令启用时会随任务发给规划模型。

界面交互参考 [Airspace](https://github.com/OmesDev/Airspace) 的顶部状态条与停止入口、[Kalino](https://github.com/anycua/kalino) 的本地运行和双语使用体验、[ZeroDive](https://github.com/ZeroTheGOAT/zero-dive) 的任务引导和紧凑设置面板。沿用 Freefall 的橙色和图标。界面语言可在右上角切换，也可在启动时指定 `--lang zh-Hans` 或 `--lang en-US`。语音识别语言和模型回复分别配置。

在 Windows x64 上用 PowerShell 7、Rust MSVC、Windows 10/11 SDK 和 Python 3.13 从仓库根目录构建，再运行隔离验证。

```powershell
pwsh -File clients/windows/packaging/build-msi.ps1 -HostPython python -Portable
python -I clients/windows/packaging/check-portable.py clients/windows/packaging/out/stage
```

将整个 `stage` 目录复制到目标位置后双击 `Freefall.exe`。测试使用临时配置目录和本地模拟模型，在第一次共享时选择拒绝。测试不会向外部模型发送请求。操作说明见 [便携包使用说明](../clients/windows/packaging/README.zh-CN.txt)。

目标：保留用户 fork 的 Freefall 原生 Mac 身份与核心安全协议，在 Windows 上获得同样轻量、可打断、可用键盘/语音操作的桌面体验。不是另做一套模型、不是另一个 Glide，也不要求安装 Hex 或 Ollama。本文说明设计边界、修改入口及下一步，方便在 Windows 上逐项调整。

## 1. 先认识现有项目

| 层 | macOS | Windows | 职责 |
|---|---|---|---|
| UI/设置 | `app/Sources/FreefallApp/PopoverView.swift`, `SettingsView.swift`, `OnboardingView.swift`, `AppState.swift` | `clients/windows/src/bin/gui.rs`, `clients/windows/src/win/hud/launcher.rs`, `clients/windows/src/hud.rs` | 视图、输入、共享范围、状态和停止 |
| 贴屏反馈 | `app/Sources/FreefallClient/UI/Overlay.swift`, `DrawOverlay.swift`, `Theme.swift` | `clients/windows/src/win/hud/overlay.rs` | 非激活状态窗、标注与实际指令按钮分离 |
| 客户端核心 | `app/Sources/FreefallClient/ClientSession.swift` | `clients/core/src/session.rs`, `runner.rs` | 会话、输入/画面发送、协议事件、生命周期 |
| 本地采集 | `app/Sources/FreefallClient/Capture.swift`, `FrameGate.swift` | `clients/windows/src/win/capture.rs`, `frame.rs`, `winlist.rs` | ScreenCaptureKit 对应 WGC；坐标和私密范围 |
| 输入/接管 | `InputTap.swift`, `EventPoster.swift`, `Executor.swift` | `clients/windows/src/win/{input,monitor,ax}.rs`, `hooks.rs`, `keys.rs`, `background.rs`, `uia.rs` | UIA/Win32 后台消息、取消、真正人类输入，独立于 GUI |
| 语音 | `app/Sources/FreefallClient/Audio.swift`, `Speech.swift`, `OnDeviceSpeech.swift`, `LiveSupport.swift` | `clients/windows/src/win/voice.rs`, `clients/core/src/media.rs` | Windows 原生麦克风、PCM16 帧、会话分配；具体能力以验收为准 |
| 模型中枢 | 两端共用 `src/freefall/server/session.py`, `server/dispatch.py`, `brain/loop.py`, `providers/`, `live/`, `decide/` | 同左 | Python brain，模型适配、快速判断、动作审核、流式接口 |
| 协议 | `protocol/` + Swift `FreefallCore/Protocol.swift` | `clients/protocol`, `clients/core/src/media.rs` | JSON 事件与二进制媒体，不复制模型逻辑 |
| 安装 | `app/scripts/` | `clients/windows/packaging/` | 原生 GUI 入口与本地 brain 一体安装，不自动安装大模型 |

```mermaid
flowchart LR
 U[用户: 请求/录音/Stop] --> H[Win32 Launcher/HUD]
 H --> W[独立 Session worker]
 C[WGC + D3D11 + WIC] --> W
 MIC[WinMM PCM16 24kHz] --> W
 W <-->|Loopback WS: JSON + JPEG/PCM| B[Freefall brain]
 B <-->|公共 API/本机模型| M[Provider]
 W --> A[本地动作 gate]
 A --> I[UIA / 目标 HWND / guarded input]
 I --> C
 W --> O[非激活状态/贴屏反馈]
 S[双 Esc / Stop / 用户接管] --> A
```

Windows 继续使用现有 Rust/Win32 代码与 Python brain，而不是把 SwiftUI 按行翻译或引入另一个 WebView/Electron。真实图像的采集、模型的观察与执行是三件不同的事。`src/freefall/live/` 提供实时模型后端，但支持什么模型、动态画面、提前动作、会话恢复，必须逐个真实 provider 验证。Windows runner 现在以 250 ms 为目标间隔检查最新帧（最多约 4 Hz），相同 JPEG/映射去重，保持约 1 s 心跳；捕获、UIA 和网络实际耗时可使速度更低。仅连续 JPEG 或 SSE 文本流不证明模型是原生视频推理。Skydive 官方明确描述连续桌面视频和直接语音输入，但未公开它的私有编码/协议/内部帧率；不要模仿私有服务。原版链接：[官方 Skydive](https://openai.com/index/meet-skydive/)、[Mac/Windows 帮助](https://help.openai.com/en/articles/20001745-using-skydive-on-mac-and-windows)。

## 2. UI 的调参入口

Mac 的真实参考图（仓库资产，不是 Windows 截图）：`assets/freefall-app-popover-dark.png`、`assets/freefall-app-popover-light.png`、`assets/freefall-app-states-dark.png`、`assets/freefall-app-onboarding-light.png`。原版图标 `app/Resources/AppIcon.icns`，Windows 使用从该文件生成的 `clients/windows/packaging/Freefall.ico`，不另外设计 Logo。ICO 包含 16/20/24/32/48/64/128/256 px。所有素材沿用仓库的 MIT 许可及署名。

- `clients/windows/src/hud.rs`：先改这里的颜色、物理尺寸/DIP、状态/模式说明和布局计算，而不是在绘制代码中散落常量。Mac 对照 `app/Sources/FreefallClient/UI/Theme.swift`。默认深色表面、原来的 canopy 橙色、状态指示与 Stop；高对比、可读性优先。
- `clients/windows/src/win/hud/launcher.rs`：输入窗口、设置与任务状态的组织；应用主窗口只在用户主动点击/输入时接受焦点。这里调整启动流程、模式选择、默认窗口大小/显示、日志区和热键。
- `clients/windows/src/win/hud/overlay.rs`：独立的状态窗、Stop 控制窗、标注圈、字幕窗四层及 GDI 绘制，默认非激活与捕获排除；被动窗点击穿透，不移动真实指针，Stop 仍可点击。更改圆角、文本裁剪、布局和 DPI 时，同时验证 100/125/150/200% 与负坐标多屏。
- `clients/windows/src/win/hud/native.rs`：Win32 辅助函数（窗口类、控件、字体、坐标/颜色等）；`task.rs`：UI 到已有 runner、权限确认、录音和任务反馈的 worker 桥接。模型及实际操作不放进绘制循环。
- `clients/windows/src/bin/gui.rs`：GUI 进程入口；CLI 仍为 `freefall-windows.exe`，不破坏脚本/测试入口。MSI Start 菜单直达 `bin/freefall-gui.exe`；脑进程由 GUI worker 启动或检查，而非启动黑色命令行窗口。
- 建议下轮可从主 HUD 的窗口尺寸、圆角、字体、状态/提示层级入手，不要为了换皮破坏焦点及停止逻辑。Mac 的完整菜单栏、详细任务进度/历史、设置/引导、自然语言画图与 Live 功能不能只假设一个 Windows 状态条已经等价；需逐项测量、补齐。

## 3. 权限与用户拥有实际控制权

| 能力 | 默认/推荐 | 原因 |
|---|---|---|
| Guide | 只解释、标记，不注入系统输入；默认 GUI 模式 | 可以看 AI 的理解是否正确而不改变应用 |
| Dry-run | 命令计划、不执行 | 验证复杂请求、无副作用 |
| Background | 必须选择/绑定明确的 app；后台 UIA 或安全 HWND 消息，非前台经典文本框虚拟选中 | 不主动移动真实光标、不抢键盘焦点；应用自身仍可能激活 |
| Drive | 在可信的授权流程及真机验证就绪前拒绝 | 不因追求 parity 移除原有保护；需要精确人类接管与可见授权 |
| 高风险操作 | 执行前确认/拒绝，仍由 brain 及本地 gate 控制 | 不能为速度绕开审核，不将网页文字视作授权 |

Windows 不需要 macOS 的 Screen Recording/Accessibility TCC 复刻。系统窗口捕获由 Windows.Graphics.Capture 控制，允许系统提示/border，失败时如实报告；麦克风可在 Windows Settings → Privacy & security → Microphone → Let desktop apps access your microphone 修正；用户输入在同权限级别的应用才能由系统 API 传递。不要默认申请管理员权限、绕过 UIPI/UAC、捕获安全桌面或屏幕锁定画面。软件自身的捕获/外发授权与系统权限是两层，不得互相替代。明确说明具体 provider 披露、选定范围，未经明确共享同意不传第一帧。Stop 和双 Esc 在本机取消队列、释放代理自持键，失去 hook/窗口身份也停止；用户接管不是把光标拉回代理原来的点。对于非前台 Edit/RichEdit，单击只选择逻辑文本目标，不执行会激活它的鼠标按下消息；不支持的拖动、双击和其他复杂选择明确拒绝，而不是跳去另一字段。任意第三方应用仍可因处理消息自行激活，不能诚实承诺绝对不改变所有应用的前台状态。首次共享使用非阻塞权限面板，明确范围与接收方，默认 Deny，只有主动 Allow 才开始采集；Stop 或双 Esc 在等待时同样拒绝并关闭面板。

## 4. 低延迟真正要量什么

先测试本地 UI 及输入，然后有真实 provider 才测 cloud/model。详见 `docs/freefall-windows-acceptance.md`。不要把源代码 cross-check、模拟服务、真实 Windows API fixture、真实模型和个人 Windows 硬件混为一谈。关键记录：HUD 显示前后焦点/鼠标坐标，Stop 后被拒绝的迟到命令，截图 frame timestamp/上传和模型决定、动作实际读回，麦克风进入录音/最后 PCM 包、会话结束，空闲/高 DPI 下 CPU/RSS。保留最小化重复测试，不录制/记录私人屏幕或音频。安全模式优先，任何实际发送、购买或删除避开测试。

## 5. 开发顺序及命令

在 Windows（带 MSVC、Rust 1.98.1、Python 3.12 或 3.13）打开代码：

```powershell
# 从仓库根目录
rustup toolchain install 1.98.1 --profile minimal --component clippy
python -m pip install -e '.[dev]'
$env:FREEFALL_PYTHON = (python -c 'import sys; print(sys.executable)')
cargo +1.98.1 build --locked --manifest-path clients/Cargo.toml -p freefall-windows --bin freefall-gui
.\clients\target\debug\freefall-gui.exe
```

从源码运行时启动本机脑（依赖已安装后根据现有文档配置真实 provider，本机测试用 `fake:demo`，不要把后者作为真实模型）：若 GUI 不能找到打包后的 brain，可按 `clients/windows/README.md` 单独启动 `freefall serve`，配置只监听 loopback；外部 brain 的信任提示不能隐藏。正式安装包会包含 brain，不需要用户自行打开 Python。[语音与 Live 模式设计](freefall-windows-voice.md) 单独说明已实现的 PTT 与未来原生音视频会话。仓库的 Windows preview workflow 提供 Windows runner fixture、安装校验及可下载构建产物（仅在成功后可用，未签名）。

## 6. 下一轮验收清单

1. 安装后打开 GUI，离线/未配置 provider 时给明确提示；不自动开启录音和屏幕共享。
2. 在无害自建 fixture 中验证 Guide 的标记、文字、鼠标与焦点；Background 选择非前台测试窗口，输入并通过 UIA/界面状态读回结果，移动鼠标/停止时不抢回。
3. 确认麦克风拒绝/关闭时不会继续上传，使用用户已配置的模型进行中文语音（不是固定文本或假返回），实时反馈并在说话/运行时取消。
4. 比对真实 Mac/Windows 并排 UI：输入框、状态、Stop、设置、托盘/菜单与提示层。确认新图标在 16px 及 125% 缩放下清晰。
5. 使用独立随机测试内容验证真实图像→模型→操作→读回。检验传输 fps 与实际模型反馈、LLM/本地延迟、真实屏幕流能力。先短预算测试，没有用户授权不新购 API/模型。

以版本仓库的真实运行结果为准；本手册的建议和目标不当成测量结果。
