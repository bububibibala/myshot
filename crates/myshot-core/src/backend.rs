use crate::config::HotkeySpec;
use crate::gnome_ext;
use crate::wayland_capture::{capture_wayland_snapshot, query_mutter_monitors};
use crate::x11_capture::{
    capture_desktop_snapshot as capture_x11_snapshot, focus_window_and_warp_pointer,
    DesktopSnapshot,
};
use crate::{MyShotError, Result};
use std::path::Path;
use std::process::Command;

pub const GNOME_CUSTOM_KB_PATH: &str =
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/myshot-capture/";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionBackend {
    X11,
    GnomeWayland,
}

impl SessionBackend {
    pub fn display_name(&self) -> &'static str {
        match self {
            SessionBackend::X11 => "X11",
            SessionBackend::GnomeWayland => "GNOME Wayland",
        }
    }
}

/// 运行时自动识别当前会话为 X11 或 GNOME Wayland
pub fn detect_backend() -> SessionBackend {
    if let Ok(st) = std::env::var("XDG_SESSION_TYPE") {
        if st.eq_ignore_ascii_case("wayland") {
            return SessionBackend::GnomeWayland;
        }
        if st.eq_ignore_ascii_case("x11") {
            return SessionBackend::X11;
        }
    }
    if std::env::var("WAYLAND_DISPLAY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        SessionBackend::GnomeWayland
    } else {
        SessionBackend::X11
    }
}

/// 统一全屏快照与窗口栈采集入口
pub fn capture_desktop_snapshot() -> Result<DesktopSnapshot> {
    match detect_backend() {
        SessionBackend::X11 => capture_x11_snapshot(),
        SessionBackend::GnomeWayland => capture_wayland_snapshot(),
    }
}

/// 查询当前主显示器的精确浮点缩放比（Wayland 150% 下返回 ~1.5023，X11 下返回 None 由 GTK 处理）
pub fn wayland_primary_scale() -> Option<f64> {
    if detect_backend() != SessionBackend::GnomeWayland {
        return None;
    }
    let mons = query_mutter_monitors().ok()?;
    mons.iter()
        .find(|m| m.primary)
        .or_else(|| mons.first())
        .map(|m| m.scale)
}

/// 进入滚动截图时激活选区正后方的目标应用窗口
pub fn focus_target_for_scroll(img_cx: i32, img_cy: i32, scale_x: f64, scale_y: f64) -> bool {
    match detect_backend() {
        SessionBackend::X11 => focus_window_and_warp_pointer(img_cx, img_cy).is_ok(),
        SessionBackend::GnomeWayland => {
            let lx = (img_cx as f64 / scale_x.max(0.1)).round() as i32;
            let ly = (img_cy as f64 / scale_y.max(0.1)).round() as i32;
            gnome_ext::activate_window_at(lx, ly)
        }
    }
}

/// 将解析出的 gsettings 字符串列表（如 `['a', 'b']` 或 `@as []`）安全补入 myshot-capture 条目，绝不覆盖用户已有条目
pub fn patch_gsettings_keybinding_list(raw: &str, entry: &str) -> String {
    let mut items: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for ch in raw.chars() {
        match ch {
            '\'' => {
                if in_quote {
                    if !cur.is_empty() && !items.contains(&cur) {
                        items.push(cur.clone());
                    }
                    cur.clear();
                    in_quote = false;
                } else {
                    in_quote = true;
                }
            }
            c if in_quote => cur.push(c),
            _ => {}
        }
    }
    if !items.iter().any(|s| s == entry) {
        items.push(entry.to_string());
    }
    let inner = items
        .into_iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("[{inner}]")
}

/// 将普通 Rust 字符串编码为合法的 GVariant 字符串字面量（单引号包裹，内部反斜杠与单引号转义）
pub fn encode_gvariant_string(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

/// 在 GNOME 46 Wayland 下自动将自定义快捷键同步到 GNOME 系统自定义快捷键表
pub fn sync_gnome_custom_hotkey(hotkey_str: &str, daemon_exe: &Path) -> Result<()> {
    let spec = HotkeySpec::parse(hotkey_str)?;
    let accel = encode_gvariant_string(&spec.to_gnome_accel());
    let name_val = encode_gvariant_string("MyShot 截图");
    let cmd_raw = format!("\"{}\" capture", daemon_exe.display());
    let cmd_val = encode_gvariant_string(&cmd_raw);

    let get_out = Command::new("gsettings")
        .args([
            "get",
            "org.gnome.settings-daemon.plugins.media-keys",
            "custom-keybindings",
        ])
        .output()
        .map_err(|e| MyShotError::Other(format!("执行 gsettings 失败: {e}")))?;
    let current_list = String::from_utf8_lossy(&get_out.stdout);
    let updated_list = patch_gsettings_keybinding_list(&current_list, GNOME_CUSTOM_KB_PATH);

    let schema_with_path = format!(
        "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding:{GNOME_CUSTOM_KB_PATH}"
    );

    for args in [
        vec!["set", schema_with_path.as_str(), "name", name_val.as_str()],
        vec![
            "set",
            schema_with_path.as_str(),
            "command",
            cmd_val.as_str(),
        ],
        vec!["set", schema_with_path.as_str(), "binding", accel.as_str()],
        vec![
            "set",
            "org.gnome.settings-daemon.plugins.media-keys",
            "custom-keybindings",
            updated_list.as_str(),
        ],
    ] {
        let status = Command::new("gsettings")
            .args(&args)
            .status()
            .map_err(|e| MyShotError::Other(format!("gsettings set 失败: {e}")))?;
        if !status.success() {
            return Err(MyShotError::Other(format!(
                "gsettings 设置快捷键失败: {args:?}"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_custom_keybinding_list_patch() {
        let empty = "@as []";
        assert_eq!(
            patch_gsettings_keybinding_list(empty, GNOME_CUSTOM_KB_PATH),
            format!("['{GNOME_CUSTOM_KB_PATH}']")
        );

        let existing = "['/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/win11-clipboard-history/']";
        let patched = patch_gsettings_keybinding_list(existing, GNOME_CUSTOM_KB_PATH);
        assert!(patched.contains("win11-clipboard-history"));
        assert!(patched.contains("myshot-capture"));

        // 幂等校验：重复调用不产生重复项
        let patched2 = patch_gsettings_keybinding_list(&patched, GNOME_CUSTOM_KB_PATH);
        assert_eq!(patched, patched2);

        // GVariant 字符串编码测试（含空格与引号）
        assert_eq!(
            encode_gvariant_string("\"/home/a b/myshot\" capture"),
            "'\"/home/a b/myshot\" capture'"
        );
    }
}
