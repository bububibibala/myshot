use crate::config::AppConfig;
use crate::geometry::Rect;
use crate::gnome_ext;
use crate::image_buf::BgraImage;
use crate::x11_capture::{DesktopSnapshot, MonitorInfo, WindowInfo};
use crate::{MyShotError, Result};
use dbus::arg::{OwnedFd, PropMap, RefArg, Variant};
use dbus::blocking::Connection;
use dbus::message::MatchRule;
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";

#[derive(Debug, Clone)]
pub struct WaylandMonitor {
    pub name: String,
    pub logical_x: i32,
    pub logical_y: i32,
    pub logical_w: u32,
    pub logical_h: u32,
    pub physical_w: u32,
    pub physical_h: u32,
    pub scale: f64,
    pub primary: bool,
}

type MonitorSpec = (String, String, String, String);
type ModeEntry = (String, i32, i32, f64, f64, Vec<f64>, PropMap);
type RawMonitor = (MonitorSpec, Vec<ModeEntry>, PropMap);
type RawLogicalMonitor = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, PropMap);

/// 通过 org.gnome.Mutter.DisplayConfig 查询 GNOME Wayland 显示器物理模式、逻辑位置与精确浮点缩放比
pub fn query_mutter_monitors() -> Result<Vec<WaylandMonitor>> {
    let conn = Connection::new_session()
        .map_err(|e| MyShotError::Other(format!("D-Bus 会话连接失败: {e}")))?;
    let proxy = conn.with_proxy(
        "org.gnome.Mutter.DisplayConfig",
        "/org/gnome/Mutter/DisplayConfig",
        Duration::from_secs(2),
    );

    let (_serial, monitors, logical_monitors, _props): (
        u32,
        Vec<RawMonitor>,
        Vec<RawLogicalMonitor>,
        PropMap,
    ) = proxy
        .method_call("org.gnome.Mutter.DisplayConfig", "GetCurrentState", ())
        .map_err(|e| MyShotError::Other(format!("查询 Mutter DisplayConfig 失败: {e}")))?;

    let mut current_modes: HashMap<String, (u32, u32)> = HashMap::new();
    for (spec, modes, _) in &monitors {
        let connector = &spec.0;
        let cur = modes
            .iter()
            .find(|m| {
                m.6.get("is-current")
                    .and_then(|v| v.0.as_u64().map(|n| n != 0))
                    .unwrap_or(false)
            })
            .or_else(|| modes.first());
        if let Some(m) = cur {
            current_modes.insert(connector.clone(), (m.1.max(1) as u32, m.2.max(1) as u32));
        }
    }

    let mut out = Vec::new();
    for (lx, ly, scale, transform, primary, specs, _) in logical_monitors {
        let scale = if scale > 0.1 { scale } else { 1.0 };
        let connector = specs
            .first()
            .map(|s| s.0.clone())
            .unwrap_or_else(|| "Wayland-0".to_string());
        let (raw_pw, raw_ph) = current_modes
            .get(&connector)
            .copied()
            .unwrap_or((1920, 1080));
        // transform 1/3/5/7 表示 90° 或 270° 旋转
        let rotated = matches!(transform, 1 | 3 | 5 | 7);
        let (pw, ph) = if rotated {
            (raw_ph, raw_pw)
        } else {
            (raw_pw, raw_ph)
        };
        let lw = (pw as f64 / scale).round().max(1.0) as u32;
        let lh = (ph as f64 / scale).round().max(1.0) as u32;
        out.push(WaylandMonitor {
            name: connector,
            logical_x: lx,
            logical_y: ly,
            logical_w: lw,
            logical_h: lh,
            physical_w: pw,
            physical_h: ph,
            scale,
            primary,
        });
    }

    Ok(out)
}

fn next_token(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}_{}_{}", std::process::id(), nanos)
}

fn sender_token(conn: &Connection) -> String {
    conn.unique_name()
        .trim_start_matches(':')
        .replace('.', "_")
}

/// 通用 xdg-desktop-portal 异步请求等待封装（先注册 Signal Match 再发起调用，零竞态丢失）
fn portal_wait_response<F>(
    conn: &Connection,
    handle_token: &str,
    timeout: Duration,
    invoke: F,
) -> Result<(u32, PropMap)>
where
    F: FnOnce() -> Result<dbus::Path<'static>>,
{
    let expected_path = format!(
        "/org/freedesktop/portal/desktop/request/{}/{}",
        sender_token(conn),
        handle_token
    );

    let result_slot: Arc<Mutex<Option<(u32, PropMap)>>> = Arc::new(Mutex::new(None));
    let slot_c = Arc::clone(&result_slot);

    let mut rule = MatchRule::new_signal("org.freedesktop.portal.Request", "Response");
    rule.path = Some(dbus::Path::from(expected_path.clone()));

    let match_token = conn
        .add_match(rule, move |(code, results): (u32, PropMap), _c, _m| {
            if let Ok(mut g) = slot_c.lock() {
                *g = Some((code, results));
            }
            true
        })
        .map_err(|e| MyShotError::Other(format!("注册 Portal 响应监听失败: {e}")))?;

    let call_res = invoke();
    if let Err(e) = call_res {
        let _ = conn.remove_match(match_token);
        return Err(e);
    }

    let deadline = Instant::now() + timeout;
    loop {
        if let Some(res) = result_slot.lock().ok().and_then(|mut g| g.take()) {
            let _ = conn.remove_match(match_token);
            return Ok(res);
        }
        if Instant::now() >= deadline {
            let _ = conn.remove_match(match_token);
            return Err(MyShotError::Other("等待 GNOME Portal 响应超时".into()));
        }
        let _ = conn.process(Duration::from_millis(120));
    }
}

/// 将 file:///... URI（含 %XX 编码中文路径）解码为本地文件系统路径
pub fn decode_file_uri(uri: &str) -> Result<PathBuf> {
    let stripped = uri
        .strip_prefix("file://")
        .ok_or_else(|| MyShotError::Other(format!("非 file:// URI: {uri}")))?;
    let bytes = stripped.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let path_str = String::from_utf8(out)
        .map_err(|e| MyShotError::Other(format!("解码 URI UTF-8 失败: {e}")))?;
    Ok(PathBuf::from(path_str))
}

/// 复用已授权的 Portal ScreenCast restore_token 通过 PipeWire 静默抓取单帧全屏画面
/// （80ms 级延迟、无白屏闪烁、且完全不受 GNOME 46 "Only the focused app" AccessDialog 焦点限制）
fn capture_full_via_pipewire_token(screen_w: u32, screen_h: u32) -> Result<BgraImage> {
    let rect = Rect::new(0, 0, screen_w.max(1), screen_h.max(1));
    let cap = WaylandScrollCapturer::start(rect, screen_w, screen_h)?;
    cap.wait_first_frame(Duration::from_secs(4))
}

fn capture_full_via_portal_screenshot() -> Result<BgraImage> {
    let conn = Connection::new_session()
        .map_err(|e| MyShotError::Other(format!("D-Bus 会话连接失败: {e}")))?;
    let handle_token = next_token("myshot_cap");

    let (code, results) = portal_wait_response(&conn, &handle_token, Duration::from_secs(60), || {
        let proxy = conn.with_proxy(PORTAL_DEST, PORTAL_PATH, Duration::from_secs(10));
        let mut opts: PropMap = HashMap::new();
        opts.insert(
            "handle_token".to_string(),
            Variant(Box::new(handle_token.clone())),
        );
        opts.insert("interactive".to_string(), Variant(Box::new(false)));
        opts.insert("modal".to_string(), Variant(Box::new(false)));

        let (req_path,): (dbus::Path<'static>,) = proxy
            .method_call(
                "org.freedesktop.portal.Screenshot",
                "Screenshot",
                ("", opts),
            )
            .map_err(|e| MyShotError::Other(format!("调用 Portal Screenshot 失败: {e}")))?;
        Ok(req_path)
    })?;

    if code != 0 {
        return Err(MyShotError::Other(format!(
            "Portal 截图被取消或拒绝 (code={code})"
        )));
    }

    let uri = results
        .get("uri")
        .and_then(|v| v.0.as_str())
        .ok_or_else(|| MyShotError::Other("Portal Screenshot 未返回图像 URI".into()))?;
    let png_path = decode_file_uri(uri)?;
    let image = BgraImage::load_png(&png_path)?;
    let _ = std::fs::remove_file(&png_path);
    Ok(image)
}

/// 抓取 GNOME Wayland 全屏快照，并结合 Mutter DisplayConfig 与可选扩展 myshot-helper@myshot 构建统一 DesktopSnapshot：
/// - 若已持有持久化 ScreenCast restore_token，优先走 80ms PipeWire 单帧静默抓取（免受焦点弹窗限制）
/// - 否则走 org.freedesktop.portal.Screenshot，失败时自动尝试 ScreenCast 授权抓帧
pub fn capture_wayland_snapshot() -> Result<DesktopSnapshot> {
    let mutter_monitors = query_mutter_monitors().unwrap_or_default();

    // 在抓图同时从可选扩展采集窗口栈与指针坐标（若未装扩展则自动为空，安全降级）
    let ext_windows = gnome_ext::query_windows().unwrap_or_default();
    let ext_pointer = gnome_ext::query_pointer().ok();

    let primary_mon = mutter_monitors
        .iter()
        .find(|m| m.primary)
        .or_else(|| mutter_monitors.first());
    let (hint_w, hint_h) = primary_mon
        .map(|m| (m.physical_w, m.physical_h))
        .unwrap_or((0, 0));

    let cfg = AppConfig::load();
    let has_token = cfg
        .wayland_screencast_token
        .as_deref()
        .map(|s| !s.is_empty())
        .unwrap_or(false);

    let image = if has_token && hint_w > 0 && hint_h > 0 {
        match capture_full_via_pipewire_token(hint_w, hint_h) {
            Ok(img) => img,
            Err(pw_err) => {
                eprintln!("[myshot] PipeWire 快速抓帧回退 Portal Screenshot: {pw_err}");
                capture_full_via_portal_screenshot()?
            }
        }
    } else {
        match capture_full_via_portal_screenshot() {
            Ok(img) => img,
            Err(portal_err) => {
                if hint_w > 0 && hint_h > 0 {
                    eprintln!("[myshot] Portal Screenshot 失败({portal_err})，尝试 ScreenCast 持久授权抓帧...");
                    capture_full_via_pipewire_token(hint_w, hint_h)?
                } else {
                    return Err(portal_err);
                }
            }
        }
    };

    let virtual_rect = Rect::new(0, 0, image.width, image.height);

    // 计算逻辑坐标系到截图图像像素坐标系的精确映射比
    let (logical_origin_x, logical_origin_y, logical_total_w, logical_total_h) =
        if !mutter_monitors.is_empty() {
            let min_x = mutter_monitors.iter().map(|m| m.logical_x).min().unwrap_or(0);
            let min_y = mutter_monitors.iter().map(|m| m.logical_y).min().unwrap_or(0);
            let max_r = mutter_monitors
                .iter()
                .map(|m| m.logical_x + m.logical_w as i32)
                .max()
                .unwrap_or(image.width as i32);
            let max_b = mutter_monitors
                .iter()
                .map(|m| m.logical_y + m.logical_h as i32)
                .max()
                .unwrap_or(image.height as i32);
            (
                min_x,
                min_y,
                (max_r - min_x).max(1) as f64,
                (max_b - min_y).max(1) as f64,
            )
        } else {
            (0, 0, image.width as f64, image.height as f64)
        };

    let sx = image.width as f64 / logical_total_w;
    let sy = image.height as f64 / logical_total_h;

    let monitors: Vec<MonitorInfo> = if mutter_monitors.is_empty() {
        vec![MonitorInfo {
            name: "Wayland".into(),
            rect: virtual_rect,
            physical_w: image.width,
            physical_h: image.height,
            primary: true,
        }]
    } else {
        mutter_monitors
            .iter()
            .map(|m| {
                let rx = ((m.logical_x - logical_origin_x) as f64 * sx).round() as i32;
                let ry = ((m.logical_y - logical_origin_y) as f64 * sy).round() as i32;
                let rw = ((m.logical_w as f64) * sx).round().max(1.0) as u32;
                let rh = ((m.logical_h as f64) * sy).round().max(1.0) as u32;
                let rect = Rect::new(rx, ry, rw, rh)
                    .intersect(&virtual_rect)
                    .unwrap_or(virtual_rect);
                MonitorInfo {
                    name: m.name.clone(),
                    rect,
                    physical_w: m.physical_w,
                    physical_h: m.physical_h,
                    primary: m.primary,
                }
            })
            .collect()
    };

    let windows: Vec<WindowInfo> = ext_windows
        .into_iter()
        .filter_map(|w| {
            let rx = ((w.x - logical_origin_x) as f64 * sx).round() as i32;
            let ry = ((w.y - logical_origin_y) as f64 * sy).round() as i32;
            let rw = ((w.w as f64) * sx).round().max(1.0) as u32;
            let rh = ((w.h as f64) * sy).round().max(1.0) as u32;
            let clipped = Rect::new(rx, ry, rw, rh).intersect(&virtual_rect)?;
            if clipped.w < 16 || clipped.h < 16 {
                return None;
            }
            Some(WindowInfo {
                id: w.id as u32,
                rect: clipped,
                title: w.title,
                wm_class: w.wm_class,
            })
        })
        .collect();

    let pointer = ext_pointer
        .map(|(px, py)| {
            (
                (((px - logical_origin_x) as f64 * sx).round() as i32)
                    .clamp(0, (image.width as i32) - 1),
                (((py - logical_origin_y) as f64 * sy).round() as i32)
                    .clamp(0, (image.height as i32) - 1),
            )
        })
        .unwrap_or((image.width as i32 / 2, image.height as i32 / 2));

    Ok(DesktopSnapshot {
        image,
        virtual_rect,
        monitors,
        windows,
        pointer,
    })
}

/// 基于 org.freedesktop.portal.ScreenCast + PipeWire (gstreamer1.0-pipewire) 的 Wayland 滚动截图抓帧器
pub struct WaylandScrollCapturer {
    /// 必须全程保持创建 ScreenCast Session 的 D-Bus 连接存活，否则 Portal 会立刻关闭会话切断 PipeWire 流！
    dbus_conn: Connection,
    session_path: String,
    _pw_fd: OwnedFd,
    child: Option<Child>,
    stop_flag: Arc<AtomicBool>,
    latest: Arc<Mutex<Option<BgraImage>>>,
    reader_thread: Option<std::thread::JoinHandle<()>>,
    capture_rect: Rect,
}

impl WaylandScrollCapturer {
    pub fn start(capture_rect: Rect, screen_w: u32, screen_h: u32) -> Result<Self> {
        let mut cfg = AppConfig::load();
        let conn = Connection::new_session()
            .map_err(|e| MyShotError::Other(format!("D-Bus 会话连接失败: {e}")))?;

        // 1. CreateSession
        let h_create = next_token("myshot_sc_create");
        let s_token = next_token("myshot_sc_sess");
        let (code, res) =
            portal_wait_response(&conn, &h_create, Duration::from_secs(15), || {
                let proxy = conn.with_proxy(PORTAL_DEST, PORTAL_PATH, Duration::from_secs(10));
                let mut opts: PropMap = HashMap::new();
                opts.insert("handle_token".into(), Variant(Box::new(h_create.clone())));
                opts.insert(
                    "session_handle_token".into(),
                    Variant(Box::new(s_token.clone())),
                );
                let (req_path,): (dbus::Path<'static>,) = proxy
                    .method_call("org.freedesktop.portal.ScreenCast", "CreateSession", (opts,))
                    .map_err(|e| MyShotError::Other(format!("ScreenCast CreateSession 失败: {e}")))?;
                Ok(req_path)
            })?;
        if code != 0 {
            return Err(MyShotError::Other(format!(
                "ScreenCast CreateSession 被拒绝 (code={code})"
            )));
        }
        let session_handle = res
            .get("session_handle")
            .and_then(|v| v.0.as_str())
            .ok_or_else(|| MyShotError::Other("ScreenCast 未返回 session_handle".into()))?
            .to_string();

        // 2. SelectSources (types=1 MONITOR, cursor_mode=1 HIDDEN, persist_mode=2 持久授权)
        let h_sel = next_token("myshot_sc_sel");
        let (code, _) = portal_wait_response(&conn, &h_sel, Duration::from_secs(15), || {
            let proxy = conn.with_proxy(PORTAL_DEST, PORTAL_PATH, Duration::from_secs(10));
            let mut opts: PropMap = HashMap::new();
            opts.insert("handle_token".into(), Variant(Box::new(h_sel.clone())));
            opts.insert("types".into(), Variant(Box::new(1u32)));
            opts.insert("multiple".into(), Variant(Box::new(false)));
            opts.insert("cursor_mode".into(), Variant(Box::new(1u32)));
            opts.insert("persist_mode".into(), Variant(Box::new(2u32)));
            if let Some(ref token) = cfg.wayland_screencast_token {
                if !token.is_empty() {
                    opts.insert("restore_token".into(), Variant(Box::new(token.clone())));
                }
            }
            let (req_path,): (dbus::Path<'static>,) = proxy
                .method_call(
                    "org.freedesktop.portal.ScreenCast",
                    "SelectSources",
                    (dbus::Path::from(session_handle.clone()), opts),
                )
                .map_err(|e| MyShotError::Other(format!("ScreenCast SelectSources 失败: {e}")))?;
            Ok(req_path)
        })?;
        if code != 0 {
            return Err(MyShotError::Other(format!(
                "ScreenCast SelectSources 失败 (code={code})"
            )));
        }

        // 3. Start (首次会弹出一次 GNOME 屏幕共享确认，允许后保存 restore_token 后续免确认)
        let h_start = next_token("myshot_sc_start");
        let (code, start_res) =
            portal_wait_response(&conn, &h_start, Duration::from_secs(90), || {
                let proxy = conn.with_proxy(PORTAL_DEST, PORTAL_PATH, Duration::from_secs(10));
                let mut opts: PropMap = HashMap::new();
                opts.insert("handle_token".into(), Variant(Box::new(h_start.clone())));
                let (req_path,): (dbus::Path<'static>,) = proxy
                    .method_call(
                        "org.freedesktop.portal.ScreenCast",
                        "Start",
                        (dbus::Path::from(session_handle.clone()), "", opts),
                    )
                    .map_err(|e| MyShotError::Other(format!("ScreenCast Start 失败: {e}")))?;
                Ok(req_path)
            })?;
        if code != 0 {
            return Err(MyShotError::Other(format!(
                "ScreenCast 屏幕共享已取消 (code={code})"
            )));
        }

        // 保存最新 restore_token 供下次免确认复用
        if let Some(tok) = start_res
            .get("restore_token")
            .and_then(|v| v.0.as_str())
            .map(|s| s.to_string())
        {
            if !tok.is_empty() {
                cfg.wayland_screencast_token = Some(tok);
                let _ = cfg.save();
            }
        }

        // 提取 PipeWire node_id；目标流尺寸优先使用截屏选区对应的全屏基准分辨率（保证 videocrop 零坐标错位）
        let (node_id, stream_size) = parse_screencast_stream(&start_res)?;
        let (stream_w, stream_h) = if screen_w > 0 && screen_h > 0 {
            (screen_w, screen_h)
        } else {
            match stream_size {
                Some((w, h)) if w > 0 && h > 0 => (w, h),
                _ => {
                    let mons = query_mutter_monitors().unwrap_or_default();
                    let m = mons.iter().find(|m| m.primary).or_else(|| mons.first());
                    m.map(|m| (m.physical_w, m.physical_h))
                        .unwrap_or((
                            capture_rect.right().max(1920) as u32,
                            capture_rect.bottom().max(1080) as u32,
                        ))
                }
            }
        };

        // 4. OpenPipeWireRemote 获取 PipeWire 连接 FD
        let proxy = conn.with_proxy(PORTAL_DEST, PORTAL_PATH, Duration::from_secs(10));
        let empty_opts: PropMap = HashMap::new();
        let (pw_fd,): (OwnedFd,) = proxy
            .method_call(
                "org.freedesktop.portal.ScreenCast",
                "OpenPipeWireRemote",
                (dbus::Path::from(session_handle.clone()), empty_opts),
            )
            .map_err(|e| MyShotError::Other(format!("OpenPipeWireRemote 失败: {e}")))?;

        // 清除 FD_CLOEXEC 允许 gst-launch-1.0 子进程直接继承 PipeWire FD
        let raw_fd = pw_fd.as_raw_fd();
        unsafe {
            let flags = libc::fcntl(raw_fd, libc::F_GETFD);
            if flags >= 0 {
                libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
            }
        }

        // 计算在流坐标系中的安全裁剪矩形
        let stream_bounds = Rect::new(0, 0, stream_w, stream_h);
        let crop_rect = capture_rect
            .intersect(&stream_bounds)
            .unwrap_or(stream_bounds);
        let crop_left = crop_rect.x.max(0) as u32;
        let crop_top = crop_rect.y.max(0) as u32;
        let crop_right = stream_w.saturating_sub(crop_left + crop_rect.w);
        let crop_bottom = stream_h.saturating_sub(crop_top + crop_rect.h);

        let mut child = Command::new("gst-launch-1.0")
            .args([
                "-q",
                "pipewiresrc",
                &format!("fd={raw_fd}"),
                &format!("path={node_id}"),
                "do-timestamp=true",
                "always-copy=true",
                "keepalive-time=100",
                "!",
                "videoconvert",
                "!",
                "videoscale",
                "!",
                &format!("video/x-raw,format=BGRA,width={stream_w},height={stream_h}"),
                "!",
                "videocrop",
                &format!("left={crop_left}"),
                &format!("right={crop_right}"),
                &format!("top={crop_top}"),
                &format!("bottom={crop_bottom}"),
                "!",
                "fdsink",
                "fd=1",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|e| {
                MyShotError::Other(format!(
                    "启动 gst-launch-1.0 采集 PipeWire 帧失败（请确认已安装 gstreamer1.0-tools 与 gstreamer1.0-pipewire）: {e}"
                ))
            })?;

        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| MyShotError::Other("无法获取 GStreamer stdout 管道".into()))?;

        let stop_flag = Arc::new(AtomicBool::new(false));
        let latest: Arc<Mutex<Option<BgraImage>>> = Arc::new(Mutex::new(None));
        let stop_c = Arc::clone(&stop_flag);
        let latest_c = Arc::clone(&latest);
        let cw = crop_rect.w;
        let ch = crop_rect.h;
        let frame_bytes = (cw as usize) * (ch as usize) * 4;

        let reader_thread = std::thread::Builder::new()
            .name("myshot-pw-reader".into())
            .spawn(move || {
                let mut buf = vec![0u8; frame_bytes];
                while !stop_c.load(Ordering::Relaxed) {
                    if stdout.read_exact(&mut buf).is_err() {
                        break;
                    }
                    let mut frame = buf.clone();
                    for px in frame.chunks_exact_mut(4) {
                        px[3] = 255;
                    }
                    if let Ok(mut g) = latest_c.lock() {
                        *g = Some(BgraImage::new(cw, ch, frame));
                    }
                }
            })?;

        Ok(Self {
            dbus_conn: conn,
            session_path: session_handle,
            _pw_fd: pw_fd,
            child: Some(child),
            stop_flag,
            latest,
            reader_thread: Some(reader_thread),
            capture_rect: crop_rect,
        })
    }

    pub fn capture_rect(&self) -> Rect {
        self.capture_rect
    }

    /// 阻塞等待首帧到达（最多 timeout）
    pub fn wait_first_frame(&self, timeout: Duration) -> Result<BgraImage> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(img) = self.latest_frame() {
                return Ok(img);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Err(MyShotError::Other("等待 PipeWire 首帧超时".into()))
    }

    pub fn latest_frame(&self) -> Option<BgraImage> {
        self.latest.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for WaylandScrollCapturer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(th) = self.reader_thread.take() {
            let _ = th.join();
        }
        let proxy = self.dbus_conn.with_proxy(
            PORTAL_DEST,
            dbus::Path::from(self.session_path.clone()),
            Duration::from_millis(500),
        );
        let _: std::result::Result<(), _> =
            proxy.method_call("org.freedesktop.portal.Session", "Close", ());
    }
}

/// 解析 Portal ScreenCast Start 返回的 streams: a(ua{sv})，获取首条流的 node_id 与可选 (width, height)
fn parse_screencast_stream(results: &PropMap) -> Result<(u32, Option<(u32, u32)>)> {
    let streams_var = results
        .get("streams")
        .ok_or_else(|| MyShotError::Other("ScreenCast 未返回 streams 字段".into()))?;

    let mut outer = streams_var
        .0
        .as_iter()
        .ok_or_else(|| MyShotError::Other("无法遍历 ScreenCast streams".into()))?;
    let first_stream = outer
        .next()
        .ok_or_else(|| MyShotError::Other("ScreenCast streams 为空".into()))?;
    let mut tuple_it = first_stream
        .as_iter()
        .ok_or_else(|| MyShotError::Other("无法解析 ScreenCast stream 元组".into()))?;

    let node_id = tuple_it
        .next()
        .and_then(|v| v.as_u64())
        .ok_or_else(|| MyShotError::Other("无法读取 PipeWire node_id".into()))?
        as u32;

    let mut size: Option<(u32, u32)> = None;
    if let Some(props_arg) = tuple_it.next() {
        if let Some(mut dict_it) = props_arg.as_iter() {
            while let Some(k) = dict_it.next() {
                let Some(v) = dict_it.next() else { break };
                if k.as_str() == Some("size") {
                    if let Some(mut sz_it) = v.as_iter() {
                        if let (Some(w), Some(h)) = (
                            sz_it.next().and_then(|x| x.as_i64()),
                            sz_it.next().and_then(|x| x.as_i64()),
                        ) {
                            if w > 0 && h > 0 {
                                size = Some((w as u32, h as u32));
                            }
                        }
                    }
                }
            }
        }
    }

    Ok((node_id, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_file_uri_with_cjk() {
        let uri = "file:///home/bibibaba/%E5%9B%BE%E7%89%87/shot%201.png";
        let path = decode_file_uri(uri).unwrap();
        assert_eq!(path, PathBuf::from("/home/bibibaba/图片/shot 1.png"));
    }
}
