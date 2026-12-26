Freefall | Windows x64 本地验证版
Fenghu146/freefall · PR #1 + PR #2 · 仅本地合并

直接双击 Freefall.exe。请保留同一目录里的 bin、brain 和其他文件。
本包未签名，未安装系统服务。无需另装 Python、.NET 或 Visual C++ 运行库。

建议先验证以下流程

1. 点击“本地演示”。顶部会出现状态条和“打开”按钮，圆环会指向屏幕中间。
   此演示不启用麦克风、不截屏、不调用模型。点击“打开”返回。
2. 点击右上角切换简体中文或英文。首次启动跟随 Windows 界面语言。
   语言偏好保存在 %APPDATA%\Freefall\ui-language.txt。
3. 点击“自定义指令”，按行填写、保存，再次打开检查内容。
   例如“请用简体中文回答”。此项会修改本地 Freefall 的共享偏好。
   默认保存在 %USERPROFILE%\.freefall\instructions.json。
   启用后会随每次任务发给规划模型，请勿填写密码或密钥。
   删除所有内容后保存需要再次确认。
4. 真实任务沿用 Freefall 的模型配置。默认配置文件为
   %USERPROFILE%\.config\freefall\config.toml，也可通过环境变量设置。
   规划模型使用 FREEFALL_PROVIDER，语音识别使用 FREEFALL_STT。
   云端模型需要对应服务的 API 密钥，可能收费。本包没有内置密钥或模型。
   例如已安装带视觉能力的 Ollama 模型时，可在便携包目录打开 PowerShell 运行
   $env:FREEFALL_PROVIDER = "ollama:你的模型名"
   .\Freefall.exe

共享与停止

“引导”只指示位置。“预演”只显示计划。这两种真实任务仍需共享画面。
“后台”仅对指定应用操作，可能改变内容。建议用空白记事本测试。
限定应用框留空表示整个主屏幕。输入 notepad.exe 可缩小到记事本窗口。
首次授权前核对接收方。已有的文字共享授权可能复用，可点击“重置共享授权”清除。
语音会重新询问。请在 Windows 隐私设置中允许桌面应用访问麦克风。
点击悬浮条“停止”或连按两次 Esc。管理员窗口在前台时请使用“停止”按钮。
全局控制（Drive）和全双工 Live 仍未启用。模型回复及部分技术诊断保留原文。
