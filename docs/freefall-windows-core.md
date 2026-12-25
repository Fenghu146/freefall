# Windows 核心链路与后续调整入口

本次在 Freefall 原有 Rust 客户端上迁移体验，不另写桌面控制栈，不默认启用管理员权限、不修改 UAC、不下载模型。Windows 原生捕获和控制仍沿用上游 WGC/D3D11、UI Automation 和 Win32 消息；macOS 的 Swift 客户端继续使用其自身适配层。

## 核心逻辑与界面边界

| 模块 | 职责 | 明天针对性修改入口 |
|---|---|---|
| `clients/core/src/runner.rs` | 每次任务的连接、授权、录音／屏幕帧、事件循环与退出；`Feedback::Brain`、`GuidePoint`、`CaptureSent` 向 GUI 报告实时状态，不授予操作权限 | 更新采集节奏、交互任务寿命、界面反馈 |
| `clients/core/src/session.rs` | 序号、画面坐标映射、隐私 crop、帧上传与去重、输入模式门控、命令执行、Stop 和 NACK | 操作与画面一致性；新 UI 只应观察本模块输出 |
| `clients/core/src/safety.rs`、`consent.rs` | 显式 Stop、双 Esc、真实用户事件仲裁；服务接收方授权；语音额外明确麦克风数据 | 安全策略和接收方确认 |
| `clients/protocol/src/lib.rs` | 与本机 Brain WebSocket 的结构化事件；支持被动 rect/circle ink 的解析 | 新 UI 事件先保证兼容协议，不直接转为系统输入 |
| `clients/windows/src/win/capture.rs`、`frame.rs` | WGC FreeThreaded 帧池，最新帧槽、D3D11 回读、重新检查显示器／窗口区域、遮盖隐私区域、JPEG | GPU 回读、尺寸/DPI、屏幕分享与采集性能 |
| `clients/windows/src/win/input.rs`、`background.rs`、`keys.rs` | Background 绑定应用窗口消息；Drive 检查用户接管后才可 SendInput（目前界面/CLI 未开放） | Win32 输入可靠性、取消和 Windows 键盘映射 |
| `clients/windows/src/win/ax.rs`、`uia.rs` | 只读绑定进程 UIA 元素表，Invoke/Toggle/Value 等动作；Background 明确拒绝 SetFocus | 应用可访问性兼容 |
| `clients/windows/src/win/monitor.rs`、`hooks.rs` | 独立低级输入钩子线程、用户输入计数、Stop 锁存 | 真实鼠标优先、取消响应与钩子故障 |

GUI 层应只构造请求、展示上述反馈与权限提示，并将 Stop 传递给锁存；不另行调用 SendInput 或绕过会话安全门。共享会话逻辑不依赖 GUI 布局。

## 本轮核心改动与理由

- 屏幕捕获：Windows 原来向本机 brain 每秒取一次画面；现在任务期间最多每 250ms 检查 WGC 最新帧，JPEG 像素数据及裁剪几何完全相同则跳过上传，至少每秒发送静止心跳。与 macOS `CaptureOptions.maxFPS=4`、`heartbeat=1.0` 对齐的是**目标节奏**；比较的是编码后 JPEG（不是 Mac 的 luma 网格）。D3D11 staging texture 描述一致时复用分配；目标窗口不可见、授权范围不成立或 Stop 时释放原生捕获流和旧缓存。没有有效画面时不回退到完整桌面。
- 安全：任何地址的 brain 都必须先完成 session.create/created 握手，不能在授权之前执行其提前发来的命令；已启动本机 brain 继续要求 owner proof。语音在接收方授权后才打开输入，文本授权不等于授权录音；无 STT 配置会显示拒绝原因。Stop 在录音回调前后、屏幕回读后及 OS 输入批次前检查；Stop 后未发送的画面与音频终止提交不再上传。
- 不抢鼠标：Guide 不产生任何系统动作；Background 必须绑定 PID 与进程启动时间，并用 UIA 及 PostMessageW 投递给该应用。每次投递前复核 HWND 的拥有者，坐标超出 Win32 消息的有符号 16 位区间则拒绝而非回绕。Background 明确拒绝会抢键盘焦点的 SetFocus；应用响应自身消息/Invoke 的副作用仍受该应用决定。Drive 的输入记录带标签，钩子区分 Freefall 自己的输入与用户指针移动/按键；取消时只释放已持有输入，不把用户指针移回旧坐标。Drive 仍保持未开放，需要真实桌面回归后才能放开。
- 真实 Windows CI 发现：向未激活的经典 Win32 Edit/RichEdit 发送 WM_BUTTONDOWN 时，控件会自行调用 SetFocus，即使 Freefall 没有移动鼠标也会抢前台。修复后，单次左键点击该类后台文本框仅设逻辑目标（via=virtual-text-target），不产生真实点击/焦点变化，也不模拟光标落点或文字选区；后续 WM_CHAR 路由至再次验证的同一目标，失效、前台切换、只读、密码或不确定状态一律拒绝，不猜其他字段。后台文本框的拖动、双击、右键等需要真实焦点的交互拒绝，不影响已经前台的经典编辑器正常行为。其他应用自定义控件可能响应原生消息或 UIA Invoke 后自行激活，Freefall 不能保证任意应用完全不变更前台，也不会通过强制 SetForegroundWindow 把焦点抢回来。优先使用 UIA 元素动作。
- UIA 隐私与故障：查询前复核进程及即时密码属性，不对外国进程/密码节点读值；UIA 连接和事务 timeout 设为 2 秒（系统支持时）；动作前再次检查 Stop 和绑定状态。已有 OS/COM 调用或已投递的消息不能从目标程序的队列撤销。
- 指引：只有通过留存帧和当前 capture region 映射的 `point X Y`、以及 protocol v1 的合法 rect/circle ink 中心可以得到 GUI 被动点标。当前 v1 ink 无帧序号所以使用最新有效帧，而不是声称绝对防止所有旧画面；不会把标记当成系统点击。新的界面状态 `CaptureSent` 表示实际发送画面，而非已经获得权限。
- 语音：`run_with_feedback_audio` 接受有界 PCM16 数据源，非阻塞循环显示实时 brain 事件；在已授权的 PTT 结束时才发送 `input.audio.end`。Stop、采集错误或队列错误不会发送结束事件。语音装置由 Windows 原生模块打开，依赖已有 brain/STT 配置，不自动下载巨型模型。

## 验证与仍需在真实 Windows 上测试

本地 Linux 执行 Rust 单元测试及实际 loopback WebSocket 测试，属于**真实软件协议验证、模拟硬件**。本轮的核心断言包括未完成 created/consent 时不执行命令、Stop 不上传截取帧、不打开未授权的音频源、通过真 WebSocket 发送两帧模拟 PCM、Stop 后不提交 audio.end、静止画面只做 1 秒心跳、超界坐标拒绝、Drive 等待中断并释放且不移动指针。Win32 API 调用通过 x86_64-pc-windows-msvc 的编译与 Clippy 检查，不代表 API 在真实 Windows 桌面已运行。

下列内容必须由 native Windows E2E/实际用户机器继续确认：WGC 对 GPU/远程/系统权限的真实可用性、不同 DPI 及多屏移动下的画面/标记对齐、后台 UIA/PostMessage 在 Notepad 与浏览器等目标上的实际焦点/鼠标保持、真实麦克风和真实模型产生可验证动作、硬件延迟的 p50/p95、10 分钟采集负载与内存曲线。若真实桌面权限拒绝，报告阻塞，不切换伪造截图或管理员提权。

本次 4 Hz 是客户端向本机 brain 的上限尝试，单 worker 内的 GPU 回读、UIA、网络或动作调用仍可能使帧与音频转发延迟；不是 H.264 视频轨道或原版 Skydive 云端连续音视频推理，不声称已经达到原版的延迟倍率。Freefall 的普通模型、实时模型与原始语音处理的能力仍取决于用户配置的真实 provider。
