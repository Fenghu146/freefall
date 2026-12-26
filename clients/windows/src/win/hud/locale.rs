//! UI language only. Protocol tokens, model output and diagnostic logs stay intact.
use crate::hud::Phase;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{fs, path::PathBuf};
use windows::Win32::Globalization::GetUserDefaultUILanguage;

static CHINESE: AtomicBool = AtomicBool::new(false);

fn preference() -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("APPDATA")?)
            .join("Freefall")
            .join("ui-language.txt"),
    )
}

pub(super) fn initialize(lang: Option<&str>) -> Result<(), String> {
    let saved = preference().and_then(|p| fs::read_to_string(p).ok());
    let selected = match lang.or(saved.as_deref().map(str::trim)) {
        Some("zh-Hans" | "zh-CN" | "zh-SG") => true,
        Some("en-US" | "en") => false,
        Some(_) if lang.is_some() => return Err("--lang zh-Hans | en-US".into()),
        _ => matches!(unsafe { GetUserDefaultUILanguage() }, 0x0804 | 0x1004 | 0x0004),
    };
    CHINESE.store(selected, Ordering::Relaxed);
    Ok(())
}

pub(super) fn toggle() -> std::io::Result<()> {
    CHINESE.fetch_xor(true, Ordering::Relaxed);
    if let Some(path) = preference() {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, tr("en-US", "zh-Hans"))?;
    }
    Ok(())
}

pub(super) fn zh() -> bool {
    CHINESE.load(Ordering::Relaxed)
}

pub(super) fn tr<'a>(en: &'a str, cn: &'a str) -> &'a str {
    if zh() { cn } else { en }
}

pub(super) fn phase_label(phase: Phase) -> &'static str {
    tr(
        phase.label(),
        match phase {
            Phase::Connecting => "正在连接",
            Phase::Sharing => "已允许共享屏幕",
            Phase::Thinking => "正在思考",
            Phase::Working => "正在处理",
            Phase::Listening => "正在聆听",
            Phase::Waiting => "等待确认",
            Phase::Stopping => "正在停止…",
            Phase::Stopped => "已停止",
            Phase::Done => "已完成",
            Phase::Error => "遇到问题",
            Phase::Demo => "本地演示 · 不共享屏幕或音频",
        },
    )
}

pub(super) fn disclosure(recipients: &[String], new: &[&String], mic: bool) -> String {
    let names = if recipients.is_empty() {
        tr(
            "Local brain only (no hosted service declared)",
            "仅本机服务（未声明云端服务）",
        )
        .to_string()
    } else {
        recipients.join(" / ")
    };
    let mut lines = vec![format!("{}{}", tr("Recipients  ", "接收方　"), names)];
    if !new.is_empty() {
        lines.push(format!(
            "{}{}",
            tr("New since last approval  ", "新增接收方　"),
            new.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" / ")
        ));
    }
    lines.push(
        tr(
            "Shared during this task: screen images, your request, app text and any enabled custom instructions.",
            "任务期间将共享屏幕画面、你的请求、应用内文字和已启用的自定义指令。",
        )
        .into(),
    );
    lines.push(
        if mic {
            tr(
                "After approval, microphone audio can go to the speech service until Finish speech or Stop.",
                "允许后才开始录音，音频可能发送给语音服务。点击“结束录音”或“停止”可关闭麦克风。",
            )
        } else {
            tr("The microphone stays off.", "本次文字请求不会打开麦克风。")
        }
        .into(),
    );
    lines.push(
        tr(
            "Approval is saved for these recipients. Voice always asks again. Reset approvals in the main window.",
            "将记住对以上接收方的授权。语音请求每次都会询问。可在主窗口重置授权。",
        )
        .into(),
    );
    lines.join("\r\n\r\n")
}

pub(super) fn error(raw: &str) -> &str {
    if !zh() {
        return raw;
    }
    match raw {
        "task stopped" => "任务已停止。",
        "Close the existing Freefall brain before using this portable model." => {
            "请先关闭已运行的 Freefall 服务，再使用便携版指定的模型。"
        }
        "The portable model needs the bundled brain folder." => "请将 brain 文件夹放在 Freefall.exe 所在目录。",
        "Invalid model ID in Freefall.model.txt" => "请检查 Freefall.model.txt，只填写一行模型 ID。",
        _ if raw.starts_with("Model call failed (") && raw.contains("subscription has ended") => {
            if raw.contains("OpenCode Go") {
                "OpenCode Go 订阅已结束。请切换到可用模型，或续订后重试。"
            } else {
                "模型订阅已结束。请切换到可用模型，或续订后重试。"
            }
        }
        _ if raw.starts_with("Model call failed (") && raw.contains("HTTP 403") => {
            "模型拒绝访问（403）。请检查订阅和模型权限，或切换模型。"
        }
        _ if raw.starts_with("Model call failed (") && raw.contains("HTTP 401") => {
            "模型认证失败（401）。请检查相应服务的密钥或登录状态。"
        }
        "--text needs a non-empty request" => "请先输入任务，或点击“语音”开始说话。",
        "no screen sent: you did not accept" => "已拒绝共享，未发送屏幕画面。",
        _ if raw.starts_with("background mode acts on one app") => {
            "后台操作需要指定应用，请填写正在运行的程序名，例如 notepad.exe。"
        }
        _ if raw.starts_with("voice is not configured") => "尚未配置语音识别。请在本地服务中设置 STT，或改用文字输入。",
        _ if raw.contains("WinMM error") => "无法使用麦克风，请检查默认录音设备和 Windows 麦克风权限。",
        _ if raw.starts_with("cannot reach the brain") => "无法连接本地服务，请检查便携包中的 brain 文件夹是否完整。",
        _ if raw.starts_with("no visible window") => "找不到指定应用的可见窗口，请核对程序名并还原窗口。",
        _ => raw,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn disclosure_retains_every_recipient_and_microphone_state() {
        let recipients = vec!["测试服务".to_string(), "Example".to_string()];
        for lang in ["zh-Hans", "en-US"] {
            initialize(Some(lang)).unwrap();
            let msg = "Model call failed (openai-compatible:auto/test): HTTP 403 from 127.0.0.1: Your OpenCode Go subscription has ended.";
            assert!(error(msg).contains(tr("has ended", "订阅已结束")));
            let text = disclosure(&recipients, &[&recipients[1]], false);
            assert!(text.contains("测试服务") && text.matches("Example").count() == 2);
            assert!(text.contains(tr("stays off", "不会打开")));
            assert!(disclosure(&[], &[], true).contains(tr("Finish speech", "结束录音")));
        }
    }
}
