use crate::geometry::Rect;
use crate::image_buf::BgraImage;
use crate::{MyShotError, Result};
use std::ptr;
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::shm::{self, ConnectionExt as ShmExt};
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, ImageFormat, MapState};
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub name: String,
    /// X11 帧缓冲坐标系中的显示器矩形（如 3408x2130）
    pub rect: Rect,
    /// 显示器当前硬件模式物理分辨率（如 2560x1600），用于可选物理分辨率导出
    pub physical_w: u32,
    pub physical_h: u32,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn physical_export_ratio(&self) -> (f64, f64) {
        if self.rect.w == 0 || self.rect.h == 0 || self.physical_w == 0 || self.physical_h == 0 {
            return (1.0, 1.0);
        }
        (
            self.physical_w as f64 / self.rect.w as f64,
            self.physical_h as f64 / self.rect.h as f64,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u32,
    /// 扣除 _GTK_FRAME_EXTENTS 透明阴影后的真实可视窗口矩形（X11 帧缓冲坐标）
    pub rect: Rect,
    pub title: String,
    pub wm_class: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartTarget {
    FullScreen {
        monitor: MonitorInfo,
    },
    Window {
        window: WindowInfo,
        monitor: MonitorInfo,
        clipped_rect: Rect,
    },
}

impl SmartTarget {
    pub fn rect(&self) -> Rect {
        match self {
            SmartTarget::FullScreen { monitor } => monitor.rect,
            SmartTarget::Window { clipped_rect, .. } => *clipped_rect,
        }
    }

    pub fn label(&self) -> String {
        match self {
            SmartTarget::FullScreen { monitor } => {
                format!("全屏 · {}×{}", monitor.rect.w, monitor.rect.h)
            }
            SmartTarget::Window {
                window,
                clipped_rect,
                ..
            } => {
                let name = if !window.title.is_empty() {
                    window.title.as_str()
                } else if !window.wm_class.is_empty() {
                    window.wm_class.as_str()
                } else {
                    "窗口"
                };
                let short: String = name.chars().take(24).collect();
                format!("窗口: {short} · {}×{}", clipped_rect.w, clipped_rect.h)
            }
        }
    }
}

/// 根据鼠标 X11 帧缓冲坐标智能决定全屏还是窗口：
/// 1. 鼠标靠近所在屏幕四边（<= edge_threshold_fb_px） -> 全屏
/// 2. 否则按 Z-order 从顶到底命中首个可见应用窗口 -> 窗口
/// 3. 未命中窗口（桌面空白） -> 全屏
pub fn resolve_smart_target(
    mx: i32,
    my: i32,
    monitors: &[MonitorInfo],
    windows_top_to_bottom: &[WindowInfo],
    edge_threshold_fb_px: i32,
) -> SmartTarget {
    let monitor = monitors
        .iter()
        .find(|m| m.rect.contains(mx, my))
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or_else(|| monitors.first())
        .cloned()
        .unwrap_or_else(|| MonitorInfo {
            name: "Screen".into(),
            rect: Rect::new(0, 0, 1920, 1080),
            physical_w: 1920,
            physical_h: 1080,
            primary: true,
        });

    if monitor.rect.is_near_edge(mx, my, edge_threshold_fb_px) {
        return SmartTarget::FullScreen { monitor };
    }

    for win in windows_top_to_bottom {
        if win.rect.contains(mx, my) {
            if let Some(clipped) = win.rect.intersect(&monitor.rect) {
                if clipped.w >= 16 && clipped.h >= 16 {
                    return SmartTarget::Window {
                        window: win.clone(),
                        monitor,
                        clipped_rect: clipped,
                    };
                }
            }
        }
    }

    SmartTarget::FullScreen { monitor }
}

/// 查询当前所有显示器（同时获取 X11 帧缓冲矩形和 RandR 硬件模式分辨率）
pub fn query_monitors(conn: &RustConnection, screen_num: usize) -> Result<Vec<MonitorInfo>> {
    let screen = &conn.setup().roots[screen_num];
    let root = screen.root;
    let fallback = vec![MonitorInfo {
        name: "Screen".into(),
        rect: Rect::new(
            0,
            0,
            screen.width_in_pixels as u32,
            screen.height_in_pixels as u32,
        ),
        physical_w: screen.width_in_pixels as u32,
        physical_h: screen.height_in_pixels as u32,
        primary: true,
    }];

    let monitors_reply = match conn.randr_get_monitors(root, true) {
        Ok(cookie) => match cookie.reply() {
            Ok(r) => r,
            Err(_) => return Ok(fallback),
        },
        Err(_) => return Ok(fallback),
    };

    // 同时收集 RandR mode 与 CRTC 映射，以识别 2560x1600 @ 150% -> 3408x2130 的真实物理模式
    let mut mode_sizes: std::collections::HashMap<u32, (u32, u32)> =
        std::collections::HashMap::new();
    let mut output_physical: std::collections::HashMap<u32, (u32, u32)> =
        std::collections::HashMap::new();

    if let Ok(res_cookie) = conn.randr_get_screen_resources_current(root) {
        if let Ok(res) = res_cookie.reply() {
            for m in &res.modes {
                mode_sizes.insert(m.id, (m.width as u32, m.height as u32));
            }
            for &out_id in &res.outputs {
                if let Ok(oc) = conn.randr_get_output_info(out_id, res.config_timestamp) {
                    if let Ok(oi) = oc.reply() {
                        if oi.crtc != 0 {
                            if let Ok(cc) = conn.randr_get_crtc_info(oi.crtc, res.config_timestamp)
                            {
                                if let Ok(ci) = cc.reply() {
                                    if let Some(&(mw, mh)) = mode_sizes.get(&ci.mode) {
                                        // 处理 90/270 度旋转
                                        let rotated = (u16::from(ci.rotation)
                                            & (u16::from(randr::Rotation::ROTATE90)
                                                | u16::from(randr::Rotation::ROTATE270)))
                                            != 0;
                                        let phys = if rotated { (mh, mw) } else { (mw, mh) };
                                        output_physical.insert(out_id, phys);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let mut result = Vec::new();
    for m in &monitors_reply.monitors {
        let name = conn
            .get_atom_name(m.name)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.name).to_string())
            .unwrap_or_else(|| "Monitor".to_string());

        let (phys_w, phys_h) = m
            .outputs
            .first()
            .and_then(|oid| output_physical.get(oid).copied())
            .unwrap_or((m.width as u32, m.height as u32));

        result.push(MonitorInfo {
            name,
            rect: Rect::new(m.x as i32, m.y as i32, m.width as u32, m.height as u32),
            physical_w: phys_w,
            physical_h: phys_h,
            primary: m.primary,
        });
    }

    if result.is_empty() {
        Ok(fallback)
    } else {
        Ok(result)
    }
}

fn intern_atom(conn: &RustConnection, name: &str) -> Result<Atom> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

fn get_cardinal_list(conn: &RustConnection, win: u32, atom: Atom) -> Vec<u32> {
    conn.get_property(false, win, atom, AtomEnum::CARDINAL, 0, 64)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default()
}

fn get_atom_list(conn: &RustConnection, win: u32, atom: Atom) -> Vec<u32> {
    conn.get_property(false, win, atom, AtomEnum::ATOM, 0, 64)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default()
}

fn get_window_list(conn: &RustConnection, win: u32, atom: Atom) -> Vec<u32> {
    conn.get_property(false, win, atom, AtomEnum::WINDOW, 0, 1024)
        .ok()
        .and_then(|c| c.reply().ok())
        .and_then(|r| r.value32().map(|it| it.collect()))
        .unwrap_or_default()
}

fn get_string_prop(conn: &RustConnection, win: u32, atom: Atom) -> String {
    conn.get_property(false, win, atom, AtomEnum::ANY, 0, 256)
        .ok()
        .and_then(|c| c.reply().ok())
        .map(|r| String::from_utf8_lossy(&r.value).trim_matches('\0').to_string())
        .unwrap_or_default()
}

/// 按 Z-order（从最顶层到底层）枚举当前桌面的所有可见应用窗口，自动扣除 _GTK_FRAME_EXTENTS 透明阴影
pub fn query_visible_windows(conn: &RustConnection, screen_num: usize) -> Result<Vec<WindowInfo>> {
    let root = conn.setup().roots[screen_num].root;

    let a_client_stack = intern_atom(conn, "_NET_CLIENT_LIST_STACKING")?;
    let a_cur_desktop = intern_atom(conn, "_NET_CURRENT_DESKTOP")?;
    let a_wm_desktop = intern_atom(conn, "_NET_WM_DESKTOP")?;
    let a_wm_state = intern_atom(conn, "_NET_WM_STATE")?;
    let a_state_hidden = intern_atom(conn, "_NET_WM_STATE_HIDDEN")?;
    let a_wm_type = intern_atom(conn, "_NET_WM_WINDOW_TYPE")?;
    let a_type_desktop = intern_atom(conn, "_NET_WM_WINDOW_TYPE_DESKTOP")?;
    let a_type_dock = intern_atom(conn, "_NET_WM_WINDOW_TYPE_DOCK")?;
    let a_gtk_extents = intern_atom(conn, "_GTK_FRAME_EXTENTS")?;
    let a_net_wm_name = intern_atom(conn, "_NET_WM_NAME")?;

    let current_desktop = get_cardinal_list(conn, root, a_cur_desktop)
        .first()
        .copied();
    let clients = get_window_list(conn, root, a_client_stack);

    let mut windows = Vec::new();
    // _NET_CLIENT_LIST_STACKING 是自底向上的，反转得到自顶向下 Z-order
    for &win in clients.iter().rev() {
        let attrs = match conn.get_window_attributes(win).ok().and_then(|c| c.reply().ok()) {
            Some(a) => a,
            None => continue,
        };
        if attrs.map_state != MapState::VIEWABLE {
            continue;
        }

        // 检查是否在当前工作区（0xFFFFFFFF 表示所有工作区）
        if let Some(cur_d) = current_desktop {
            if let Some(&win_d) = get_cardinal_list(conn, win, a_wm_desktop).first() {
                if win_d != cur_d && win_d != 0xFFFF_FFFF {
                    continue;
                }
            }
        }

        // 跳过最小化窗口
        let states = get_atom_list(conn, win, a_wm_state);
        if states.contains(&a_state_hidden) {
            continue;
        }

        // 跳过桌面与 Dock
        let types = get_atom_list(conn, win, a_wm_type);
        if types.contains(&a_type_desktop) || types.contains(&a_type_dock) {
            continue;
        }

        // 跳过自身窗口
        let wm_class_raw = get_string_prop(conn, win, AtomEnum::WM_CLASS.into());
        let wm_class = wm_class_raw
            .split('\0')
            .filter(|s| !s.is_empty())
            .last()
            .unwrap_or("")
            .to_string();
        if wm_class.eq_ignore_ascii_case("myshot-ui") || wm_class.eq_ignore_ascii_case("myshot") {
            continue;
        }

        let geom = match conn.get_geometry(win).ok().and_then(|c| c.reply().ok()) {
            Some(g) => g,
            None => continue,
        };
        let trans = match conn
            .translate_coordinates(win, root, 0, 0)
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(t) => t,
            None => continue,
        };

        let mut rect = Rect::new(
            trans.dst_x as i32,
            trans.dst_y as i32,
            geom.width as u32,
            geom.height as u32,
        );

        // 扣除 GNOME/GTK CSD 窗口自带的透明外阴影边距（left, right, top, bottom）
        let gtk_ext = get_cardinal_list(conn, win, a_gtk_extents);
        if gtk_ext.len() >= 4 {
            if let Some(inner) = rect.inset(
                gtk_ext[0] as i32,
                gtk_ext[1] as i32,
                gtk_ext[2] as i32,
                gtk_ext[3] as i32,
            ) {
                rect = inner;
            }
        }

        if rect.w < 16 || rect.h < 16 {
            continue;
        }

        let mut title = get_string_prop(conn, win, a_net_wm_name);
        if title.is_empty() {
            title = get_string_prop(conn, win, AtomEnum::WM_NAME.into());
        }

        windows.push(WindowInfo {
            id: win,
            rect,
            title,
            wm_class,
        });
    }

    Ok(windows)
}

/// 复用 MIT-SHM 共享内存段的高速 X11 抓屏器（单次全屏约 8-18ms，滚动区域 < 2ms）
pub struct ShmCapturer {
    conn: RustConnection,
    root: u32,
    root_rect: Rect,
    shm_available: bool,
    shm_seg: Option<shm::Seg>,
    shm_ptr: *mut u8,
    shm_cap: usize,
}

impl ShmCapturer {
    pub fn new() -> Result<Self> {
        let (conn, screen_num) = RustConnection::connect(None)?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let root_rect = Rect::new(
            0,
            0,
            screen.width_in_pixels as u32,
            screen.height_in_pixels as u32,
        );
        let shm_available = conn
            .shm_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        Ok(Self {
            conn,
            root,
            root_rect,
            shm_available,
            shm_seg: None,
            shm_ptr: ptr::null_mut(),
            shm_cap: 0,
        })
    }

    pub fn root_rect(&self) -> Rect {
        self.root_rect
    }

    pub fn connection(&self) -> &RustConnection {
        &self.conn
    }

    fn release_shm(&mut self) {
        if let Some(seg) = self.shm_seg.take() {
            let _ = self.conn.shm_detach(seg);
            let _ = self.conn.flush();
        }
        if !self.shm_ptr.is_null() {
            unsafe {
                libc::shmdt(self.shm_ptr as *const libc::c_void);
            }
            self.shm_ptr = ptr::null_mut();
        }
        self.shm_cap = 0;
    }

    fn ensure_shm(&mut self, bytes_needed: usize) -> bool {
        if !self.shm_available {
            return false;
        }
        if self.shm_seg.is_some() && self.shm_cap >= bytes_needed {
            return true;
        }
        self.release_shm();

        unsafe {
            let shmid = libc::shmget(libc::IPC_PRIVATE, bytes_needed, libc::IPC_CREAT | 0o600);
            if shmid < 0 {
                return false;
            }
            let addr = libc::shmat(shmid, ptr::null(), 0);
            if addr == (-1isize) as *mut libc::c_void {
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                return false;
            }
            let seg = match self.conn.generate_id() {
                Ok(id) => id,
                Err(_) => {
                    libc::shmdt(addr);
                    libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                    return false;
                }
            };
            if self.conn.shm_attach(seg, shmid as u32, false).is_err()
                || self.conn.flush().is_err()
            {
                libc::shmdt(addr);
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
                return false;
            }
            // 立即标记 IPC_RMID，确保进程异常退出时内核也自动回收共享内存段
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());

            self.shm_seg = Some(seg);
            self.shm_ptr = addr as *mut u8;
            self.shm_cap = bytes_needed;
            true
        }
    }

    pub fn capture_rect(&mut self, rect: Rect) -> Result<BgraImage> {
        let clipped = rect
            .intersect(&self.root_rect)
            .ok_or_else(|| MyShotError::Other("抓取区域超出屏幕范围".into()))?;
        let byte_len = (clipped.w as usize) * (clipped.h as usize) * 4;

        if self.ensure_shm(byte_len) {
            if let Some(seg) = self.shm_seg {
                if let Ok(cookie) = self.conn.shm_get_image(
                    self.root,
                    clipped.x as i16,
                    clipped.y as i16,
                    clipped.w as u16,
                    clipped.h as u16,
                    !0u32,
                    ImageFormat::Z_PIXMAP.into(),
                    seg,
                    0,
                ) {
                    if let Ok(reply) = cookie.reply() {
                        if reply.size as usize >= byte_len {
                            let mut data = vec![0u8; byte_len];
                            unsafe {
                                ptr::copy_nonoverlapping(self.shm_ptr, data.as_mut_ptr(), byte_len);
                            }
                            // 强制 Alpha=255（24-bit 根窗口未使用的第 4 字节可能为 0）
                            for px in data.chunks_exact_mut(4) {
                                px[3] = 255;
                            }
                            return Ok(BgraImage::new(clipped.w, clipped.h, data));
                        }
                    }
                }
            }
        }

        // 回退到普通 X11 GetImage
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                clipped.x as i16,
                clipped.y as i16,
                clipped.w as u16,
                clipped.h as u16,
                !0u32,
            )?
            .reply()?;

        let mut data = reply.data;
        if data.len() != byte_len {
            return Err(MyShotError::Other(format!(
                "抓屏字节长度不匹配: expected {byte_len}, got {}",
                data.len()
            )));
        }
        for px in data.chunks_exact_mut(4) {
            px[3] = 255;
        }
        Ok(BgraImage::new(clipped.w, clipped.h, data))
    }

    pub fn capture_full_screen(&mut self) -> Result<BgraImage> {
        self.capture_rect(self.root_rect)
    }

    pub fn query_pointer(&self) -> Result<(i32, i32)> {
        let reply = self.conn.query_pointer(self.root)?.reply()?;
        Ok((reply.root_x as i32, reply.root_y as i32))
    }
}

impl Drop for ShmCapturer {
    fn drop(&mut self) {
        self.release_shm();
    }
}

/// 一次性抓取全屏快照、显示器信息、窗口栈与当前鼠标位置（进入截屏前原子采集）
pub struct DesktopSnapshot {
    pub image: BgraImage,
    pub virtual_rect: Rect,
    pub monitors: Vec<MonitorInfo>,
    pub windows: Vec<WindowInfo>,
    pub pointer: (i32, i32),
}

pub fn capture_desktop_snapshot() -> Result<DesktopSnapshot> {
    let mut capturer = ShmCapturer::new()?;
    let virtual_rect = capturer.root_rect();
    let monitors = query_monitors(capturer.connection(), 0)?;
    let windows = query_visible_windows(capturer.connection(), 0)?;
    let pointer = capturer.query_pointer().unwrap_or((virtual_rect.w as i32 / 2, virtual_rect.h as i32 / 2));
    let image = capturer.capture_full_screen()?;
    Ok(DesktopSnapshot {
        image,
        virtual_rect,
        monitors,
        windows,
        pointer,
    })
}

/// 通过 X11 XFixes 将指定 XID 窗口设置为完全鼠标穿透或恢复正常输入
pub fn set_window_input_passthrough(xid: u32, passthrough: bool) -> Result<()> {
    use x11rb::protocol::shape::SK;
    use x11rb::protocol::xfixes::ConnectionExt as XFixesExt;
    let (conn, _) = RustConnection::connect(None)?;
    conn.xfixes_query_version(5, 0)?.reply()?;

    if passthrough {
        let empty_region = conn.generate_id()?;
        conn.xfixes_create_region(empty_region, &[])?;
        conn.xfixes_set_window_shape_region(xid, SK::INPUT, 0, 0, empty_region)?;
        conn.xfixes_destroy_region(empty_region)?;
    } else {
        // region = 0 (None) 表示恢复窗口默认完整输入区域
        conn.xfixes_set_window_shape_region(xid, SK::INPUT, 0, 0, 0u32)?;
    }
    conn.flush()?;
    Ok(())
}

/// 激活指定帧缓冲坐标 `(x, y)` 正下方的最顶层应用窗口，并可选将鼠标指针移至该点，
/// 便于进入滚动截图后用户无需手动点击即可直接滚轮向下滚动目标应用。
pub fn focus_window_and_warp_pointer(x: i32, y: i32) -> Result<()> {
    use x11rb::protocol::xproto::{
        ClientMessageData, ClientMessageEvent, EventMask, CLIENT_MESSAGE_EVENT,
    };
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;

    // 1. 查找 (x, y) 处最顶层可见应用窗口并发送 EWMH _NET_ACTIVE_WINDOW 激活
    if let Ok(windows) = query_visible_windows(&conn, screen_num) {
        if let Some(target) = windows.iter().find(|w| w.rect.contains(x, y)) {
            let a_active = intern_atom(&conn, "_NET_ACTIVE_WINDOW")?;
            let ev = ClientMessageEvent {
                response_type: CLIENT_MESSAGE_EVENT,
                format: 32,
                sequence: 0,
                window: target.id,
                type_: a_active,
                // source=2 (pager/tool), timestamp=0, active_window=0
                data: ClientMessageData::from([2u32, 0, 0, 0, 0]),
            };
            let _ = conn.send_event(
                false,
                root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ev,
            );
        }
    }

    // 2. 将鼠标指针移动至选区中心，用户无需挪动鼠标点击即可直接滚轮滚动
    let _ = conn.warp_pointer(0u32, root, 0, 0, 0, 0, x as i16, y as i16);
    conn.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_smart_target_logic() {
        let mon1 = MonitorInfo {
            name: "DP-2".into(),
            rect: Rect::new(0, 0, 3408, 2130),
            physical_w: 2560,
            physical_h: 1600,
            primary: true,
        };
        let mon2 = MonitorInfo {
            name: "HDMI-1".into(),
            rect: Rect::new(3408, 0, 1920, 1080),
            physical_w: 1920,
            physical_h: 1080,
            primary: false,
        };
        let monitors = vec![mon1.clone(), mon2.clone()];

        let w_top = WindowInfo {
            id: 2,
            rect: Rect::new(400, 300, 1000, 800),
            title: "TopApp".into(),
            wm_class: "TopApp".into(),
        };
        let w_bottom = WindowInfo {
            id: 1,
            rect: Rect::new(200, 200, 2000, 1400),
            title: "BottomApp".into(),
            wm_class: "BottomApp".into(),
        };
        let windows = vec![w_top.clone(), w_bottom.clone()];

        // 1. 鼠标靠近屏幕左边缘（< 32px） -> 全屏
        let t_edge = resolve_smart_target(10, 500, &monitors, &windows, 32);
        assert!(matches!(t_edge, SmartTarget::FullScreen { .. }));

        // 2. 鼠标在重叠窗口区域 -> 命中顶层 TopApp
        let t_top = resolve_smart_target(500, 500, &monitors, &windows, 32);
        match t_top {
            SmartTarget::Window { window, .. } => assert_eq!(window.id, 2),
            _ => panic!("expected TopApp"),
        }

        // 3. 鼠标在底层窗口独占区域 -> 命中 BottomApp
        let t_bot = resolve_smart_target(250, 250, &monitors, &windows, 32);
        match t_bot {
            SmartTarget::Window { window, .. } => assert_eq!(window.id, 1),
            _ => panic!("expected BottomApp"),
        }

        // 4. 鼠标在桌面空白区 -> 全屏
        let t_blank = resolve_smart_target(3000, 1800, &monitors, &windows, 32);
        assert!(matches!(t_blank, SmartTarget::FullScreen { .. }));

        // 5. 物理导出比例校验（2560/3408）
        let (rx, ry) = mon1.physical_export_ratio();
        assert!((rx - 2560.0 / 3408.0).abs() < 1e-6);
        assert!((ry - 1600.0 / 2130.0).abs() < 1e-6);
    }
}
