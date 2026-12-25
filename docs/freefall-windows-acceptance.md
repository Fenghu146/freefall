# Freefall Windows 验收清单

该文档供 Windows 版本开发、CI 和真实设备验收使用。Mac 的产品体验是参照，Windows 必须使用本机 API 实现，不以 SwiftUI 代码或截图 mock 代替原生行为。参照 [Skydive 的公开交互](https://openai.com/index/meet-skydive/)：连续观察桌面、边说边操作、可随时接管、屏幕上显示简短状态与指导。Skydive 的实际编码、网络协议、模型采样率并未完整公开，不能把推测当成已复刻的技术。

## 1. 证据分层

| 层 | 验证对象 | 可以证明 | 不能证明 |
|---|---|---|---|
| A：跨平台单元与集成 | Rust core、合成消息、Python brain | 协议、状态、规则、权限和错误路径 | 原生 Windows 的画面、鼠标或焦点 |
| B：Windows 真实桌面夹具 | Win32 测试窗、WGC、UI Automation、系统钩子、真实 GUI；模型用固定脚本，无外部 Key | Windows API 的实际行为、鼠标和焦点、截图区域、取消 | 模型自主理解、真实语音或互联网延迟 |
| C：用户实际设备（待实测） | 普通用户安装、真实麦克风、浏览器/记事本、外接屏、用户已配置的真实模型 | 完整交互体验和本人设备上延迟 | 其他机器或所有应用都能操作 |

B 的 scripted model 是真实 OS 端到端链路，但不是真实模型推理。模拟 transport 是为了确定性地测试异常消息，不是网络或云端模型实测。截图连续刷新或 SSE 字符流不是原生视频流入模型。

## 2. 自动化运行

在不需要 Windows API 的平台上检查：

```sh
make test-windows
make check-windows
```

在实际 Windows 测试机（普通用户，保留一个可操作的交互桌面，期间不要移动鼠标/切换窗口）：

```powershell
# 在仓库根目录，用已有的 Python 3.12 虚拟环境；不使用真实模型凭据。
python -m pip install -e ".[dev]"
$env:FREEFALL_PYTHON = python -c "import sys; print(sys.executable)"
$env:FREEFALL_WINDOWS_E2E = "1"
cargo test --locked --manifest-path clients/Cargo.toml -p freefall-windows --test e2e_windows -- --list
# 使用独立进程运行每个测试，如 CI 的 rust-windows job（钩子/WinRT 状态隔离）
$tests = cargo test --locked --manifest-path clients/Cargo.toml -p freefall-windows --test e2e_windows -- --list --format terse |
  ForEach-Object { if ($_ -match '^(.*): test$') { $Matches[1] } }
foreach ($test in $tests) {
  cargo test --locked --manifest-path clients/Cargo.toml -p freefall-windows --test e2e_windows -- --exact $test --test-threads=1 --nocapture
  if ($LASTEXITCODE -ne 0) { throw "Windows acceptance failed: $test" }
}
Remove-Item Env:FREEFALL_WINDOWS_E2E
```

开启开关后，缺失 Win32 交互桌面、钩子、WGC、夹具或 Python 不应静默跳过。关闭开关后，原生 E2E 测试会主动返回；CI 汇报必须注明是否真正打开。CI 的屏幕使用合成夹具，无用户真实数据；按键仅发给专用测试桌面。避免在自己正工作的桌面运行注入测试。

| 测试 | 实际判据 |
|---|---|
| `private_background_session_types_and_presses_through_ui_automation` | 真实 Python brain（固定脚本）经 WebSocket 与客户端通信；WGC 只抓指定进程，真实 UIA 找到普通 Name 字段和按钮，插入文字并按按钮，夹具 stdout 确认文字和按压；密码未读出；前后系统 cursor/foreground 相同 |
| `background_typing_delivers_to_unfocused_child_controls_and_catches_drops` | 创建不激活的测试窗口，验证真实窗口消息、多个字段歧义拒绝、原生 Edit 的虚拟选中、危险拖动的明确拒绝、密码字段防护、文字读回、失败脱敏；每一阶段严格检查系统 cursor/foreground 与实际目标 HWND 不变 |
| `guide_session_refuses_an_acting_command_on_the_real_fixture` | 真实 WGC、UIA、输入后端，合成协议对端发送说明和有效按键命令，即便带确认也被 Guide 拒绝；真实夹具无按压、系统 cursor/foreground 不变 |
| `moving_the_real_private_window_invalidates_old_guide_coordinates` | 移动真实合成窗口而不激活它；旧帧处的 Guide 点被拒绝，新鲜截图重新映射到新的窗口原点；系统 cursor/foreground 不变 |
| `escape_stops_real_session_queue_and_refuses_late_commands` | 真实 Win32 low-level hooks 接收未注入标记的双 Esc；挂起 wait 后的真实 UIA 命令被取消；迟到命令被拒绝且不再截图；夹具没有收到按压；输出本机第二次 Esc 到 session stop 的延迟 |
| `native_hud_shows_without_activation_and_passive_surface_is_click_through` | 调用生产 HUD 原生构造；状态/控制/指导点/多行字幕 HWND 四层真实可见且执行原生 GDI 绘制、有 NOACTIVATE 和排除捕获标志；状态、环形标注、字幕穿透命中测试，Stop 不穿透但不激活；标注锚点坐标正确、中英文多行文本保留、非法坐标清掉旧标注、显示/隐藏前后光标及焦点不变 |
| `gui_executable_demo_opens_and_closes_native_windows_without_stealing_focus` | 启动实际 `freefall-gui.exe --demo` 进程，确认本进程 HWND 的演示状态（没有屏幕/音频），光标/焦点不变，关闭后 GUI 进程和 HUD 窗口退出 |
| 原有 WGC 与鼠标钩子测试 | JPEG 魔数、尺寸、窗口增长后无裁剪、静止时看到最后一帧、COM 生命周期、agent 自己标记的 Esc 不被误认为用户、Drive 持键释放和私有目标范围 |

**背景模式边界：** Windows 的经典 Edit/RichEdit 在接收原生鼠标按下消息时可能主动激活窗口（初次真实 CI 已观察到前台 HWND 变化，即使鼠标未移动）。因此非前台文本控件单击只在客户端虚拟选中目标，不发送鼠标按键；随后按验证后的准确 HWND 投递文本。非前台文本控件拖动等需要实际鼠标交互的操作拒绝，不能静默变成真实点击。任意第三方应用处理原生消息或 UIA 操作时仍可能自行激活窗口，不能以操作后强行恢复焦点来掩盖这一事实。验收分别记录支持的无焦点文本路径、拒绝路径，以及真实应用自行激活的限制。

HUD 原生测试检查 Windows 设置实际读取值，不等同于逐像素证实所有捕获后端确实剔除 HUD；需要在真实 Windows 上用静止合成夹具对比显示前后的截图，并检查模型收到的画面。实际渲染需要在 Windows 桌面查看，而不是 Linux 的 mock。

## 3. 在用户 Windows 真机逐项验收

先从全新安装或干净的测试账户启动；不要使用管理员身份，不关闭 Smart App Control/UAC，不绕过 OS 安全机制。以本项目安装包提供的 Start 菜单入口启动 GUI。除非用户有意选择 provider/STT，不下载大模型、不上传屏幕、不录制麦克风。

| 优先级 | 场景 | 通过标准（失败则保留错误码及明确复现步骤） |
|---|---|---|
| P0 | 首次启动、欢迎页/权限 | 启动不需要终端，未同意不采集屏幕/麦克风；拒绝后可正常返回、重新选择；显示实际需授权的服务 |
| P0 | 无模型、Guide | 界面与状态显示能够独立启动；无网络/Key 不崩溃；不把演示效果当成模型推理，真实屏幕分享需另行同意 |
| P0 | 选择私有窗口 | 仅所选进程的窗口；切换目标需重新同意；最小化、关闭窗口、显示器变化时不扩大捕获范围 |
| P0 | 背景执行 | 在 A 窗口请求操作，保持 B 窗口正常打字；真实光标不移动、不把 B 的键盘焦点移走；不因失败退化成 Drive 注入 |
| P0 | Drive 或其他真实输入（仅在已实现并主动授权时） | 用户能移动鼠标中断，Stop/双 Esc 取消队列，迟到/复连不自动续跑、无残留按键；锁屏/提升权限的窗口不做自动提权；如果未实现则在 GUI 明确不可用 |
| P0 | 隐私与确认 | 密码字段、系统凭据、网页诱导命令不会绕过确认；无外部 Key 时清晰提示，任何确认不得默认同意 |
| P1 | GUI 布局和渲染 | HUD 展开/收起时不抢焦点；仅主动选择输入区域才允许焦点切换；提示层可点击穿透；可读中文与长行，展示暗/亮色高对比 |
| P1 | HiDPI、多屏 | 100/125/150/200% 缩放，左侧负坐标屏、显示器切换、主屏变更后重新布局；指示点在目标处而非固定屏幕像素；标注不污染模型画面 |
| P1 | 真模型+真实桌面 | 使用现有图像模型，在离线测试网页随机生成四个彩色形状和每轮新的短码，向模型询问目标位置与短码（提示词不含答案）。改变位置，再请求指引；验证模型真实看到变化；用户确认后只在合成测试页面进行写入/操作。至少 30 次不同随机布局；与 scripted fixture 分开记录 |
| P1 | 语音（仅在产品确有支持的路径上） | 中文、长短停顿、改口、否定、静音、取消；说话到首个语义 partial/首个稳定 final/实际动作分别计时；本地麦克风活动与云端音频输入不是同一指标 |
| P1 | 网络异常 | 弱网、断网、连续 Stop/重启，旧帧不触发旧动作，不无限积压、不泄漏凭据；模型失败有可见提示 |
| P2 | 长会话/开关资源 | 10 分钟使用+闲置+关闭，报告真实 CPU/RSS、帧数、字节量、延迟、不必要的渲染；关闭后录音、捕获、钩子和工作进程释放 |

## 4. 性能记录格式

使用同一 Windows 设备/显示分辨率/DPI、provider 和版本，冷启动 5 次，其他暖机操作 30 次。先报告 p50/p95、失败次数、标注是否为真正的原生桌面及真实模型；不要直接引用 Mac 或其他项目的性能。

| 指标 | 开发目标（不是实测结果） |
|---|---:|
| 热键触发 → 可见 HUD | p95 ≤ 150 ms |
| 已捕获最新帧 → 本机可读 | p95 ≤ 50 ms |
| 已接受绘制状态 → 显示 | p95 ≤ 100 ms |
| 本机 Stop / 双 Esc → 执行门关闭 | p95 ≤ 100 ms，且未授权延迟动作 0 |
| 合法动作接收 → 真实夹具可观察状态变化 | p95 ≤ 200 ms |
| 真人开口 → 稳定 partial；最终转写 → 第一真实动作 | 按模型分别测，不能伪称语音流式 |
| 随机页面变化 → 首个正确模型决策 | 先测基线；真实 provider 延迟与帧采样率影响很大 |
| 网络损失时 | 最新帧槽有界；出错不重播已执行动作 |

建议只保存合成夹具图片/视频、毫秒级单调时间戳和路径、错误类型、版本、模型名与汇总，不保存原始用户桌面、麦克风录音、Key、线程中敏感明文。记录 native vs fallback、真实 vs fake、接收帧率 vs 推理采样率；发布前将实际测量结果附于 release/PR。
