use crate::{MyShotError, Result};
use dbus::blocking::Connection;
use directories::UserDirs;
use serde::Deserialize;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

pub const EXTENSION_UUID: &str = "myshot-helper@myshot";
const DBUS_DEST: &str = "org.myshot.GnomeHelper";
const DBUS_PATH: &str = "/org/myshot/GnomeHelper";
const DBUS_IFACE: &str = "org.myshot.GnomeHelper";

const METADATA_JSON: &str = include_str!("../../../packaging/gnome-extension/metadata.json");
const EXTENSION_JS: &str = include_str!("../../../packaging/gnome-extension/extension.js");

#[derive(Debug, Clone, Deserialize)]
pub struct GnomeWindowRaw {
    pub id: u64,
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub title: String,
    pub wm_class: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionStatus {
    /// 扩展已加载且 D-Bus 服务在线（全部增强功能已就绪）
    Active,
    /// 扩展文件已安装，但尚未被当前 GNOME Shell 会话加载（需注销重登一次）
    InstalledNeedsRelogin,
    /// 扩展未安装（当前为纯原生 Wayland 降级模式）
    NotInstalled,
}

pub fn extension_dir() -> PathBuf {
    UserDirs::new()
        .map(|u| {
            u.home_dir()
                .join(".local/share/gnome-shell/extensions")
                .join(EXTENSION_UUID)
        })
        .unwrap_or_else(|| PathBuf::from(EXTENSION_UUID))
}

pub fn is_installed() -> bool {
    let dir = extension_dir();
    dir.join("metadata.json").exists() && dir.join("extension.js").exists()
}

pub fn is_helper_alive() -> bool {
    let Ok(conn) = Connection::new_session() else {
        return false;
    };
    let proxy = conn.with_proxy(DBUS_DEST, DBUS_PATH, Duration::from_millis(250));
    proxy
        .method_call::<(bool,), _, _, _>(DBUS_IFACE, "Ping", ())
        .map(|(ok,)| ok)
        .unwrap_or(false)
}

pub fn current_status() -> ExtensionStatus {
    if is_helper_alive() {
        ExtensionStatus::Active
    } else if is_installed() {
        ExtensionStatus::InstalledNeedsRelogin
    } else {
        ExtensionStatus::NotInstalled
    }
}

/// 安装并尝试启用 GNOME 46 辅助扩展；若当前 GNOME Shell 会话尚未扫描新目录，返回 InstalledNeedsRelogin
pub fn install_and_enable() -> Result<ExtensionStatus> {
    let dir = extension_dir();
    fs::create_dir_all(&dir)?;
    fs::write(dir.join("metadata.json"), METADATA_JSON)?;
    fs::write(dir.join("extension.js"), EXTENSION_JS)?;

    // 尝试立刻启用（如 GNOME Shell 已识别该目录则会瞬间上线）
    let _ = Command::new("gnome-extensions")
        .args(["enable", EXTENSION_UUID])
        .output();

    std::thread::sleep(Duration::from_millis(120));
    Ok(current_status())
}

pub fn uninstall() -> Result<()> {
    let _ = Command::new("gnome-extensions")
        .args(["disable", EXTENSION_UUID])
        .output();
    let dir = extension_dir();
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    Ok(())
}

pub fn query_windows() -> Result<Vec<GnomeWindowRaw>> {
    let conn = Connection::new_session()
        .map_err(|e| MyShotError::Other(format!("D-Bus 会话连接失败: {e}")))?;
    let proxy = conn.with_proxy(DBUS_DEST, DBUS_PATH, Duration::from_millis(500));
    let (json_str,): (String,) = proxy
        .method_call(DBUS_IFACE, "GetWindows", ())
        .map_err(|e| MyShotError::Other(format!("调用扩展 GetWindows 失败: {e}")))?;
    let list: Vec<GnomeWindowRaw> = serde_json::from_str(&json_str)?;
    Ok(list)
}

pub fn query_pointer() -> Result<(i32, i32)> {
    let conn = Connection::new_session()
        .map_err(|e| MyShotError::Other(format!("D-Bus 会话连接失败: {e}")))?;
    let proxy = conn.with_proxy(DBUS_DEST, DBUS_PATH, Duration::from_millis(400));
    let (x, y): (i32, i32) = proxy
        .method_call(DBUS_IFACE, "GetPointer", ())
        .map_err(|e| MyShotError::Other(format!("调用扩展 GetPointer 失败: {e}")))?;
    Ok((x, y))
}

pub fn activate_window_at(logical_x: i32, logical_y: i32) -> bool {
    let Ok(conn) = Connection::new_session() else {
        return false;
    };
    let proxy = conn.with_proxy(DBUS_DEST, DBUS_PATH, Duration::from_millis(400));
    proxy
        .method_call::<(bool,), _, _, _>(DBUS_IFACE, "ActivateWindowAt", (logical_x, logical_y))
        .map(|(ok,)| ok)
        .unwrap_or(false)
}

pub fn set_pin_hint(title: &str, logical_x: i32, logical_y: i32) -> bool {
    let Ok(conn) = Connection::new_session() else {
        return false;
    };
    let proxy = conn.with_proxy(DBUS_DEST, DBUS_PATH, Duration::from_millis(400));
    proxy
        .method_call::<(bool,), _, _, _>(
            DBUS_IFACE,
            "SetPinHint",
            (title.to_string(), logical_x, logical_y),
        )
        .map(|(ok,)| ok)
        .unwrap_or(false)
}
