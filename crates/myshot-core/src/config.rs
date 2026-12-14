use crate::{MyShotError, Result};
use directories::UserDirs;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub hotkeys: HotkeysConfig,
    pub behavior: BehaviorConfig,
    pub storage: StorageConfig,
    pub autostart: bool,
    /// GNOME Wayland Portal ScreenCast 持久化 restore_token（滚动截图免重复选屏）
    pub wayland_screencast_token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeysConfig {
    pub capture: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct BehaviorConfig {
    /// 鼠标距离屏幕边缘多少逻辑像素内自动触发全屏预选
    pub edge_fullscreen_threshold_logical_px: i32,
    /// 左键按下移动超过多少逻辑像素转为自由框选
    pub drag_threshold_logical_px: i32,
    /// 是否显示放大镜取色器
    pub show_magnifier: bool,
    /// 触发截图时的脉冲闪光时长（毫秒）
    pub trigger_flash_ms: u32,
    /// 在分数缩放（如 2560x1600 @ 150% -> X11 3408x2130）下，是否按显示器物理分辨率等比导出
    pub export_at_physical_resolution: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub save_dir: PathBuf,
    pub filename_format: String,
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            capture: "Ctrl+Alt+A".to_string(),
        }
    }
}

impl Default for BehaviorConfig {
    fn default() -> Self {
        Self {
            edge_fullscreen_threshold_logical_px: 16,
            drag_threshold_logical_px: 5,
            show_magnifier: true,
            trigger_flash_ms: 220,
            export_at_physical_resolution: false,
        }
    }
}

impl Default for StorageConfig {
    fn default() -> Self {
        let base = UserDirs::new()
            .and_then(|u| u.picture_dir().map(|p| p.to_path_buf()))
            .or_else(|| UserDirs::new().map(|u| u.home_dir().join("Pictures")))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            save_dir: base.join("MyShot"),
            filename_format: "MyShot_%Y%m%d_%H%M%S.png".to_string(),
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            hotkeys: HotkeysConfig::default(),
            behavior: BehaviorConfig::default(),
            storage: StorageConfig::default(),
            autostart: false,
            wayland_screencast_token: None,
        }
    }
}

impl AppConfig {
    pub fn config_path() -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("myshot").join("config.toml");
            }
        }
        UserDirs::new()
            .map(|u| u.home_dir().join(".config").join("myshot").join("config.toml"))
            .unwrap_or_else(|| PathBuf::from("myshot.toml"))
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        match fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let content = toml::to_string_pretty(self)?;
        fs::write(&path, content)?;
        Ok(())
    }

    pub fn next_save_path(&self) -> Result<PathBuf> {
        fs::create_dir_all(&self.storage.save_dir)?;
        let now = chrono::Local::now();
        let filename = now.format(&self.storage.filename_format).to_string();
        let filename = if filename.ends_with(".png") {
            filename
        } else {
            format!("{filename}.png")
        };
        Ok(self.storage.save_dir.join(filename))
    }

    pub fn sync_autostart(&self, daemon_exe: &Path) -> Result<()> {
        let autostart_dir = if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                PathBuf::from(xdg).join("autostart")
            } else {
                UserDirs::new()
                    .map(|u| u.home_dir().join(".config/autostart"))
                    .unwrap_or_else(|| PathBuf::from(".config/autostart"))
            }
        } else {
            UserDirs::new()
                .map(|u| u.home_dir().join(".config/autostart"))
                .unwrap_or_else(|| PathBuf::from(".config/autostart"))
        };
        let desktop_file = autostart_dir.join("myshot.desktop");

        if self.autostart {
            fs::create_dir_all(&autostart_dir)?;
            let exe = daemon_exe.display();
            let content = format!(
                "[Desktop Entry]\n\
                 Type=Application\n\
                 Name=MyShot\n\
                 Comment=Lightweight Ubuntu Screenshot Tool\n\
                 Exec=\"{exe}\" daemon\n\
                 Terminal=false\n\
                 X-GNOME-Autostart-enabled=true\n"
            );
            fs::write(desktop_file, content)?;
        } else if desktop_file.exists() {
            let _ = fs::remove_file(desktop_file);
        }
        Ok(())
    }
}

/// X11 修饰键位掩码与 KeySym 描述
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub keysym: u32,
}

impl HotkeySpec {
    /// X11 ModMask: Shift=1, Control=4, Mod1(Alt)=8, Mod4(Super)=64
    pub fn x11_modifiers(&self) -> u16 {
        let mut mask = 0u16;
        if self.shift {
            mask |= 1 << 0;
        }
        if self.ctrl {
            mask |= 1 << 2;
        }
        if self.alt {
            mask |= 1 << 3;
        }
        if self.super_key {
            mask |= 1 << 6;
        }
        mask
    }

    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            return Err(MyShotError::Other("快捷键不能为空".to_string()));
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut super_key = false;
        let mut key_token: Option<String> = None;

        for raw_part in trimmed.split('+') {
            let part = raw_part.trim();
            if part.is_empty() {
                continue;
            }
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "mod1" => alt = true,
                "shift" => shift = true,
                "super" | "meta" | "win" | "mod4" => super_key = true,
                _ => {
                    if key_token.is_some() {
                        return Err(MyShotError::Other(format!("快捷键包含多个主键: {spec}")));
                    }
                    key_token = Some(part.to_string());
                }
            }
        }

        let key_name = key_token.ok_or_else(|| MyShotError::Other(format!("快捷键缺少主键: {spec}")))?;
        let keysym = parse_key_name_to_keysym(&key_name)
            .ok_or_else(|| MyShotError::Other(format!("不支持的按键名: {key_name}")))?;

        Ok(Self {
            ctrl,
            alt,
            shift,
            super_key,
            keysym,
        })
    }

    pub fn format_canonical(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_string());
        }
        if self.alt {
            parts.push("Alt".to_string());
        }
        if self.shift {
            parts.push("Shift".to_string());
        }
        if self.super_key {
            parts.push("Super".to_string());
        }
        parts.push(keysym_to_key_name(self.keysym));
        parts.join("+")
    }

    /// 转换为 GNOME gsettings 自定义快捷键格式（例如 Ctrl+Alt+A -> <Control><Alt>a）
    pub fn to_gnome_accel(&self) -> String {
        let mut out = String::new();
        if self.ctrl {
            out.push_str("<Control>");
        }
        if self.alt {
            out.push_str("<Alt>");
        }
        if self.shift {
            out.push_str("<Shift>");
        }
        if self.super_key {
            out.push_str("<Super>");
        }
        let key = match self.keysym {
            0x0061..=0x007a => ((self.keysym as u8) as char).to_string(),
            0x0041..=0x005a => ((self.keysym as u8).to_ascii_lowercase() as char).to_string(),
            0x0030..=0x0039 => ((self.keysym as u8) as char).to_string(),
            0x002d => "minus".into(),
            0x003d => "equal".into(),
            0x0060 => "grave".into(),
            0x0020 => "space".into(),
            other => keysym_to_key_name(other),
        };
        out.push_str(&key);
        out
    }
}

pub fn parse_key_name_to_keysym(name: &str) -> Option<u32> {
    let lower = name.to_ascii_lowercase();
    if lower.len() == 1 {
        let b = lower.as_bytes()[0];
        if b.is_ascii_lowercase() || b.is_ascii_digit() {
            return Some(b as u32);
        }
        return match b {
            b'-' => Some(0x002d),
            b'=' => Some(0x003d),
            b'[' => Some(0x005b),
            b']' => Some(0x005d),
            b';' => Some(0x003b),
            b'\'' => Some(0x0027),
            b',' => Some(0x002c),
            b'.' => Some(0x002e),
            b'/' => Some(0x002f),
            b'`' => Some(0x0060),
            b'\\' => Some(0x005c),
            _ => None,
        };
    }

    match lower.as_str() {
        "f1" => Some(0xffbe),
        "f2" => Some(0xffbf),
        "f3" => Some(0xffc0),
        "f4" => Some(0xffc1),
        "f5" => Some(0xffc2),
        "f6" => Some(0xffc3),
        "f7" => Some(0xffc4),
        "f8" => Some(0xffc5),
        "f9" => Some(0xffc6),
        "f10" => Some(0xffc7),
        "f11" => Some(0xffc8),
        "f12" => Some(0xffc9),
        "print" | "prtsc" | "printscreen" | "sys_req" => Some(0xff61),
        "space" => Some(0x0020),
        "tab" => Some(0xff09),
        "return" | "enter" => Some(0xff0d),
        "escape" | "esc" => Some(0xff1b),
        "backspace" => Some(0xff08),
        "insert" => Some(0xff63),
        "delete" => Some(0xffff),
        "home" => Some(0xff50),
        "end" => Some(0xff57),
        "pageup" | "page_up" | "prior" => Some(0xff55),
        "pagedown" | "page_down" | "next" => Some(0xff56),
        "left" => Some(0xff51),
        "up" => Some(0xff52),
        "right" => Some(0xff53),
        "down" => Some(0xff54),
        "pause" => Some(0xff13),
        "minus" => Some(0x002d),
        "equal" => Some(0x003d),
        "grave" => Some(0x0060),
        _ => None,
    }
}

pub fn keysym_to_key_name(keysym: u32) -> String {
    match keysym {
        0x0061..=0x007a => ((keysym as u8).to_ascii_uppercase() as char).to_string(),
        0x0041..=0x005a => ((keysym as u8) as char).to_string(),
        0x0030..=0x0039 => ((keysym as u8) as char).to_string(),
        0xffbe => "F1".into(),
        0xffbf => "F2".into(),
        0xffc0 => "F3".into(),
        0xffc1 => "F4".into(),
        0xffc2 => "F5".into(),
        0xffc3 => "F6".into(),
        0xffc4 => "F7".into(),
        0xffc5 => "F8".into(),
        0xffc6 => "F9".into(),
        0xffc7 => "F10".into(),
        0xffc8 => "F11".into(),
        0xffc9 => "F12".into(),
        0xff61 => "Print".into(),
        0x0020 => "Space".into(),
        0xff09 => "Tab".into(),
        0xff0d => "Return".into(),
        0xff1b => "Escape".into(),
        0xff08 => "BackSpace".into(),
        0xff63 => "Insert".into(),
        0xffff => "Delete".into(),
        0xff50 => "Home".into(),
        0xff57 => "End".into(),
        0xff55 => "PageUp".into(),
        0xff56 => "PageDown".into(),
        0xff51 => "Left".into(),
        0xff52 => "Up".into(),
        0xff53 => "Right".into(),
        0xff54 => "Down".into(),
        0x002d => "-".into(),
        0x003d => "=".into(),
        0x0060 => "`".into(),
        other => format!("0x{other:x}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hotkey_parse_and_canonical() {
        let hk = HotkeySpec::parse("ctrl + alt + a").unwrap();
        assert!(hk.ctrl && hk.alt && !hk.shift && !hk.super_key);
        assert_eq!(hk.keysym, b'a' as u32);
        assert_eq!(hk.format_canonical(), "Ctrl+Alt+A");
        assert_eq!(hk.x11_modifiers(), (1 << 2) | (1 << 3));

        let prt = HotkeySpec::parse("Shift+Print").unwrap();
        assert_eq!(prt.keysym, 0xff61);
        assert_eq!(prt.format_canonical(), "Shift+Print");
        assert_eq!(hk.to_gnome_accel(), "<Control><Alt>a");
        assert_eq!(prt.to_gnome_accel(), "<Shift>Print");
        let sup = HotkeySpec::parse("Super+Shift+S").unwrap();
        assert_eq!(sup.to_gnome_accel(), "<Shift><Super>s");
    }

    #[test]
    fn test_config_roundtrip() {
        let cfg = AppConfig::default();
        let s = toml::to_string_pretty(&cfg).unwrap();
        let parsed: AppConfig = toml::from_str(&s).unwrap();
        assert_eq!(parsed.hotkeys.capture, "Ctrl+Alt+A");
        assert_eq!(parsed.behavior.edge_fullscreen_threshold_logical_px, 16);
    }
}
