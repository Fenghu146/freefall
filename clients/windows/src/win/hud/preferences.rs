//! The same store and limits as the CLI. No preference text in process arguments.
use super::locale::tr;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};

pub(super) struct Preferences {
    pub text: String,
    pub enabled: bool,
}

pub(super) fn instructions(value: Option<String>) -> Result<Preferences, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let python = crate::brain::bundled_python(&exe).ok_or_else(|| {
        tr(
            "Keep the brain folder beside bin.",
            "请将 brain 文件夹保留在 bin 同级目录。",
        )
        .to_string()
    })?;
    let mut cmd = Command::new(python);
    cmd.creation_flags(0x08000000)
        .args(["-I", "-B", "-m", "freefall.cli", "instructions", "--json"])
        .arg(if value.is_some() { "set-stdin" } else { "list" })
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    if let Some(value) = value {
        let mut stdin = child.stdin.take().unwrap();
        if serde_json::to_writer(&mut stdin, &value).is_err() || stdin.flush().is_err() {
            drop(stdin);
            let _ = child.wait();
            return Err(tr("Failed to send preferences.", "无法写入自定义指令。").into());
        }
    }
    let result = child.wait_with_output().map_err(|e| e.to_string())?;
    let invalid = || {
        tr(
            "Cannot read the local settings. Check your configuration.",
            "无法读取本地设置，请检查配置文件。",
        )
        .to_owned()
    };
    let data: serde_json::Value = serde_json::from_slice(&result.stdout).map_err(|_| invalid())?;
    if !result.status.success() || data["ok"] != true {
        return Err(format!(
            "{} {}",
            tr(
                "Check the instructions and configuration.",
                "请检查指令内容和配置文件。"
            ),
            data["error"].as_str().unwrap_or_default()
        ));
    }
    let lines = data["lines"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|v| v.as_str())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    Ok(Preferences {
        text: lines.join("\r\n"),
        enabled: data["enabled"].as_bool().ok_or_else(invalid)?,
    })
}
