//! GUI policy and design tokens independent of Win32. The native windows
//! render this state; only the session worker owns capture or computer input.
use freefall_client_core::protocol::Mode;
use freefall_client_core::runner::{Args, parse_args};

/// Swift Theme.Palette / Theme.Radius, in RGB and device-independent pixels.
pub const CANOPY: u32 = 0xFF7246;
pub const SURFACE: u32 = 0x1D1F26;
pub const INK: u32 = 0xF3F4F7;
pub const INK2: u32 = 0xA4A9B5;
pub const CUTAWAY: u32 = 0xFF5577;
pub const LANDED: u32 = 0x38C98B;
pub const HOLD: u32 = 0xFFBB2E;
pub const RADIUS: i32 = 14;
pub const HEIGHT: i32 = 52;
pub const STATUS_WIDTH: i32 = 332;
pub const CONTROL_WIDTH: i32 = 88;
pub const VOICE_CONTROL_WIDTH: i32 = 188;
pub const GUTTER: i32 = 6;
pub const MARGIN: i32 = 12;
pub const CAPTION_WIDTH: i32 = 320;
pub const CAPTION_HEIGHT: i32 = 104;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Sharing,
    Thinking,
    Working,
    Listening,
    Waiting,
    Stopping,
    Stopped,
    Done,
    Error,
    Demo,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Sharing => "Screen permitted",
            Self::Thinking => "Thinking",
            Self::Working => "Working",
            Self::Listening => "Listening",
            Self::Waiting => "Waiting",
            Self::Stopping => "Stopping…",
            Self::Stopped => "Stopped",
            Self::Done => "Done",
            Self::Error => "Error",
            Self::Demo => "Demo · no screen or audio",
        }
    }
    pub fn color(self) -> u32 {
        match self {
            Self::Stopping | Self::Waiting => HOLD,
            Self::Error => CUTAWAY,
            Self::Done | Self::Stopped => LANDED,
            _ => CANOPY,
        }
    }
}

/// GUI modes intentionally omit Drive pending its native consent and
/// desktop acceptance. Guide is first/default: it never posts OS input.
pub const MODES: [(&str, Mode); 3] = [
    ("Guide — point and explain", Mode::Guide),
    ("Dry-run — show the planned actions", Mode::DryRun),
    ("Background — only the chosen app", Mode::Background),
];

/// Build through the shared CLI parser, preserving the exact same validation.
pub fn task_args(text: &str, mode: Mode, private: &str, brain: Option<&str>) -> Result<Args, String> {
    let mut args = vec![
        "--text".into(),
        text.trim().into(),
        "--mode".into(),
        mode.as_str().into(),
        "--seconds".into(),
        "180".into(),
    ];
    if !private.trim().is_empty() {
        args.extend(["--private".into(), private.trim().into()]);
    }
    if let Some(brain) = brain {
        args.extend(["--brain".into(), brain.into()]);
    }
    parse_args(&args)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxPx {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Layout in one monitor's physical pixels, with support for negative origins
/// and 100/125/150/200% scales. Shrink the status, never remove Stop.
pub fn layout(work: BoxPx, dpi: u32, voice: bool) -> (BoxPx, BoxPx) {
    let px = |d: i32| scale(d, dpi);
    let gap = px(GUTTER).min(work.width.max(3) / 3);
    let margin = px(MARGIN).min(work.width.max(3) / 6);
    let usable = (work.width - 2 * margin - gap).max(2);
    let control = px(if voice { VOICE_CONTROL_WIDTH } else { CONTROL_WIDTH }).min((usable / 2).max(1));
    let status = px(STATUS_WIDTH).min(usable - control).max(1);
    let width = status + gap + control;
    let x = work.x + ((work.width - width) / 2).max(0);
    let y = work.y + px(MARGIN).min((work.height - 1).max(0));
    let height = px(HEIGHT).min((work.y + work.height - y).max(1));
    (
        BoxPx {
            x,
            y,
            width: status,
            height,
        },
        BoxPx {
            x: x + status + gap,
            y,
            width: control,
            height,
        },
    )
}

/// Caption near a validated point, flipped at an edge. Without one, use the
/// area below the HUD, with no pointer chasing. The entire bubble stays on
/// the selected work area and never becomes an input surface.
pub fn caption_layout(work: BoxPx, dpi: u32, anchor: Option<(i32, i32)>) -> BoxPx {
    let margin = scale(MARGIN, dpi)
        .min(work.width.max(1) / 8)
        .min(work.height.max(1) / 8);
    let width = scale(CAPTION_WIDTH, dpi).min((work.width - 2 * margin).max(1));
    let height = scale(CAPTION_HEIGHT, dpi).min((work.height - 2 * margin).max(1));
    let min_x = work.x + margin;
    let min_y = work.y + margin;
    let max_x = work.x + work.width - margin - width;
    let max_y = work.y + work.height - margin - height;
    let (x, y) = if let Some((ax, ay)) = anchor {
        let gap = scale(30, dpi);
        let x = if ax.saturating_add(gap + width) <= work.x + work.width - margin {
            ax.saturating_add(gap)
        } else {
            ax.saturating_sub(gap + width)
        };
        let y = ay.saturating_sub(height / 2);
        (x, y)
    } else {
        (work.x + (work.width - width) / 2, min_y + scale(HEIGHT + GUTTER, dpi))
    };
    BoxPx {
        x: x.clamp(min_x, max_x.max(min_x)),
        y: y.clamp(min_y, max_y.max(min_y)),
        width,
        height,
    }
}

pub fn scale(dip: i32, dpi: u32) -> i32 {
    ((dip as i64 * dpi.clamp(48, 960) as i64 + 48) / 96) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guide_defaults_and_background_requires_a_target() {
        assert_eq!(MODES[0].1, Mode::Guide);
        assert!(task_args("", Mode::Guide, "", None).is_err());
        assert!(task_args("go", Mode::Background, "", None).is_err());
        assert!(task_args("go", Mode::Drive, "notepad", None).is_err());
        let a = task_args("  找到设置  ", Mode::Background, "  notepad ", None).unwrap();
        assert_eq!(a.text.as_deref(), Some("找到设置"));
        assert_eq!(a.private.as_deref(), Some("notepad"));
        assert!(!a.yes && !a.show_password_managers);
    }

    #[test]
    fn caption_flips_and_stays_in_work_area() {
        let work = BoxPx {
            x: -1920,
            y: -120,
            width: 1800,
            height: 900,
        };
        let left = caption_layout(work, 144, Some((-1900, -100)));
        let right = caption_layout(work, 144, Some((-140, 740)));
        assert!(left.x > -1900);
        assert!(right.x + right.width < -140);
        for b in [left, right, caption_layout(work, 144, None)] {
            assert!(b.x >= work.x && b.x + b.width <= work.x + work.width);
            assert!(b.y >= work.y && b.y + b.height <= work.y + work.height);
        }
    }

    #[test]
    fn layout_fits_scaled_negative_monitor_and_narrow_screen() {
        for dpi in [96, 120, 144, 192] {
            for width in [360, 1920] {
                for voice in [false, true] {
                    let work = BoxPx {
                        x: -1920,
                        y: -200,
                        width,
                        height: 800,
                    };
                    let (s, c) = layout(work, dpi, voice);
                    assert!(s.x >= work.x);
                    assert!(s.x + s.width <= c.x);
                    assert!(c.x + c.width <= work.x + width);
                    assert!(c.y >= work.y && c.y + c.height <= work.y + work.height);
                    assert!(c.width > 0 && c.height > 0);
                }
            }
        }
    }
}
