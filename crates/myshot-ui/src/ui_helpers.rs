use gtk::glib::translate::ToGlibPtr;
use gtk::prelude::*;
use myshot_core::backend::{detect_backend, wayland_primary_scale, SessionBackend};
use myshot_core::config::AppConfig;
use myshot_core::image_buf::{write_temp_png, BgraImage};
use myshot_core::ipc::{send_daemon_request, DaemonRequest};
use myshot_core::x11_capture::{set_window_input_passthrough, MonitorInfo};
use std::path::PathBuf;
use std::process::{Command, Stdio};

extern "C" {
    fn gdk_x11_window_get_xid(window: *mut gdk::ffi::GdkWindow) -> u32;
}

/// 获取当前显示器精确缩放比（Wayland 150% 下返回 Mutter 浮点 ~1.5023，X11 下返回 GDK 整数 scale_factor）
pub fn effective_display_scale(window: &gtk::Window) -> f64 {
    if let Some(s) = wayland_primary_scale() {
        if s > 0.1 {
            return s;
        }
    }
    window.scale_factor().max(1) as f64
}

/// 获取 GTK 窗口底层对应的 X11 Window XID（仅在 X11 会话下安全调用，Wayland 下直接返回 None）
pub fn get_window_xid(window: &gtk::Window) -> Option<u32> {
    if detect_backend() != SessionBackend::X11 {
        return None;
    }
    let gdk_win = window.window()?;
    let ptr: *mut gdk::ffi::GdkWindow = gdk_win.to_glib_none().0;
    if ptr.is_null() {
        return None;
    }
    let xid = unsafe { gdk_x11_window_get_xid(ptr) };
    if xid == 0 {
        None
    } else {
        Some(xid)
    }
}

/// 跨 X11 / Wayland 统一设置窗口鼠标点击穿透（X11 走 XFixes，Wayland 走原生 input_shape_combine_region）
pub fn set_gtk_window_passthrough(window: &gtk::Window, enabled: bool) {
    match detect_backend() {
        SessionBackend::X11 => {
            if let Some(xid) = get_window_xid(window) {
                let _ = set_window_input_passthrough(xid, enabled);
            }
        }
        SessionBackend::GnomeWayland => {
            if let Some(gdk_win) = window.window() {
                if enabled {
                    let empty = cairo::Region::create();
                    gdk_win.input_shape_combine_region(&empty, 0, 0);
                } else {
                    let (w, h) = window.size();
                    let full = cairo::Region::create_rectangle(&cairo::RectangleInt::new(
                        0,
                        0,
                        w.max(1) * 4,
                        h.max(1) * 4,
                    ));
                    gdk_win.input_shape_combine_region(&full, 0, 0);
                }
            }
        }
    }
}

/// 将 BgraImage 零拷贝封装为 Cairo ImageSurface（小端序 ARgb32 == BGRA）
pub fn bgra_to_surface(img: &BgraImage) -> Option<cairo::ImageSurface> {
    let stride = (img.width as i32) * 4;
    cairo::ImageSurface::create_for_data(
        img.data.clone(),
        cairo::Format::ARgb32,
        img.width as i32,
        img.height as i32,
        stride,
    )
    .ok()
}

/// 按配置决定是否将分数缩放超采样图像缩放到硬件物理分辨率（如 3408x2130 -> 2560x1600）
pub fn apply_export_scaling(
    img: BgraImage,
    cfg: &AppConfig,
    monitor: Option<&MonitorInfo>,
) -> BgraImage {
    if !cfg.behavior.export_at_physical_resolution {
        return img;
    }
    if let Some(mon) = monitor {
        let (rx, ry) = mon.physical_export_ratio();
        if (rx - 1.0).abs() > 0.01 || (ry - 1.0).abs() > 0.01 {
            let nw = ((img.width as f64) * rx).round().max(1.0) as u32;
            let nh = ((img.height as f64) * ry).round().max(1.0) as u32;
            return img.resize_bilinear(nw, nh);
        }
    }
    img
}

/// 复制图片到剪贴板：优先交给常驻守护进程托管；
/// 守护进程未运行时按当前会话后端自动回退到 wl-copy（Wayland）或 xclip（X11）。
pub fn copy_image_to_clipboard(img: &BgraImage) {
    let Ok(png_bytes) = img.encode_png() else {
        eprintln!("[myshot-ui] PNG 编码失败");
        return;
    };
    if let Ok(tmp_path) = write_temp_png("clip", &png_bytes) {
        if send_daemon_request(&DaemonRequest::SetClipboardPng {
            file_path: tmp_path.clone(),
        })
        .is_ok()
        {
            return;
        }
        match detect_backend() {
            SessionBackend::GnomeWayland => {
                if let Ok(mut child) = Command::new("wl-copy")
                    .args(["--type", "image/png"])
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    if let Some(mut stdin) = child.stdin.take() {
                        use std::io::Write;
                        let _ = stdin.write_all(&png_bytes);
                    }
                    let _ = child.wait();
                }
            }
            SessionBackend::X11 => {
                if let Ok(mut child) = Command::new("xclip")
                    .args(["-selection", "clipboard", "-t", "image/png", "-i"])
                    .arg(&tmp_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    let _ = child.wait();
                }
            }
        }
        let _ = std::fs::remove_file(&tmp_path);
    }
}

/// 复制纯文本（如放大镜取色 HEX 值）到剪贴板
pub fn copy_text_to_clipboard(text: &str) {
    if detect_backend() == SessionBackend::GnomeWayland {
        if let Ok(mut child) = Command::new("wl-copy")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                use std::io::Write;
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = child.wait();
            return;
        }
    }
    let display = gdk::Display::default();
    if let Some(disp) = display {
        let cb = gtk::Clipboard::for_display(&disp, &gdk::SELECTION_CLIPBOARD);
        cb.set_text(text);
        cb.store();
    }
    if let Ok(mut child) = Command::new("xclip")
        .args(["-selection", "clipboard"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

/// 弹出原生保存文件对话框，默认定位至配置的截图保存目录与时间戳文件名
pub fn save_image_with_dialog(parent: Option<&gtk::Window>, img: &BgraImage, cfg: &AppConfig) -> Option<PathBuf> {
    let default_path = cfg.next_save_path().ok()?;
    let dialog = gtk::FileChooserDialog::with_buttons(
        Some("保存截图"),
        parent,
        gtk::FileChooserAction::Save,
        &[
            ("取消", gtk::ResponseType::Cancel),
            ("保存", gtk::ResponseType::Accept),
        ],
    );
    dialog.set_do_overwrite_confirmation(true);
    if let Some(dir) = default_path.parent() {
        let _ = dialog.set_current_folder(dir);
    }
    if let Some(name) = default_path.file_name().and_then(|s| s.to_str()) {
        dialog.set_current_name(name);
    }
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("PNG 图像 (*.png)"));
    filter.add_pattern("*.png");
    dialog.add_filter(filter);

    let resp = dialog.run();
    let chosen = if resp == gtk::ResponseType::Accept {
        dialog.filename()
    } else {
        None
    };
    dialog.close();

    if let Some(mut path) = chosen {
        if path.extension().is_none() {
            path.set_extension("png");
        }
        if let Err(e) = img.save_png(&path) {
            eprintln!("[myshot-ui] 保存失败: {e}");
            return None;
        }
        return Some(path);
    }
    None
}

/// 派生独立的 myshot-ui pin 进程，将图片原地钉在桌面最上层
pub fn spawn_pin_process(img: &BgraImage, logical_x: Option<i32>, logical_y: Option<i32>) {
    let Ok(png_bytes) = img.encode_png() else {
        return;
    };
    let Ok(tmp_path) = write_temp_png("pin", &png_bytes) else {
        return;
    };
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("myshot-ui"));
    let mut cmd = Command::new(exe);
    cmd.arg("pin")
        .arg("--image")
        .arg(&tmp_path)
        .arg("--delete-source");
    if let (Some(x), Some(y)) = (logical_x, logical_y) {
        cmd.arg("--x").arg(x.to_string()).arg("--y").arg(y.to_string());
    }
    let _ = cmd.spawn();
}

/// 派生独立的 myshot-ui scroll 进程执行纯手动纵向滚动截图
pub fn spawn_scroll_process(rect: myshot_core::geometry::Rect, screen_w: u32, screen_h: u32) {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("myshot-ui"));
    let _ = Command::new(exe)
        .arg("scroll")
        .arg("--x")
        .arg(rect.x.to_string())
        .arg("--y")
        .arg(rect.y.to_string())
        .arg("--w")
        .arg(rect.w.to_string())
        .arg("--h")
        .arg(rect.h.to_string())
        .arg("--screen-w")
        .arg(screen_w.to_string())
        .arg("--screen-h")
        .arg(screen_h.to_string())
        .spawn();
}

pub fn install_global_css() {
    let provider = gtk::CssProvider::new();
    let css = r#"
        .myshot-toolbar {
            background-color: rgba(24, 28, 36, 0.94);
            border: 1px solid rgba(255, 255, 255, 0.16);
            border-radius: 8px;
            padding: 4px 6px;
            box-shadow: 0 6px 20px rgba(0, 0, 0, 0.45);
        }
        .myshot-subbar {
            background-color: rgba(30, 35, 45, 0.94);
            border: 1px solid rgba(255, 255, 255, 0.14);
            border-radius: 7px;
            padding: 4px 8px;
        }
        button.myshot-btn {
            background-image: none;
            background-color: transparent;
            color: #E8EEF7;
            border: 1px solid transparent;
            border-radius: 5px;
            padding: 3px 8px;
            min-height: 24px;
            min-width: 24px;
            font-size: 13px;
            font-weight: 500;
            box-shadow: none;
            text-shadow: none;
        }
        button.myshot-btn:hover {
            background-image: none;
            background-color: rgba(255, 255, 255, 0.16);
        }
        button.myshot-btn-active {
            background-image: none;
            background-color: rgba(0, 180, 255, 0.30);
            border-color: #00B4FF;
            color: #FFFFFF;
        }
        button.myshot-btn-primary {
            background-image: none;
            background-color: #0088E8;
            color: #FFFFFF;
            border: 1px solid #1CA3FF;
            border-radius: 5px;
            padding: 3px 12px;
            min-height: 24px;
            font-size: 13px;
            font-weight: 700;
            box-shadow: none;
            text-shadow: none;
        }
        button.myshot-btn-primary:hover {
            background-image: none;
            background-color: #169EFF;
            color: #FFFFFF;
        }
        button.myshot-btn-primary:active {
            background-image: none;
            background-color: #0070C2;
            color: #FFFFFF;
        }
        button.myshot-btn-danger {
            color: #FF7875;
        }
        button.myshot-btn-danger:hover {
            background-image: none;
            background-color: rgba(255, 80, 80, 0.24);
        }
        .myshot-sep {
            background-color: rgba(255, 255, 255, 0.18);
            min-width: 1px;
            margin: 4px 3px;
        }
        .myshot-text-entry {
            background-color: rgba(16, 20, 28, 0.72);
            color: #FF4D4F;
            border: 1.5px dashed #00B4FF;
            border-radius: 4px;
            padding: 2px 6px;
            font-size: 16px;
            font-weight: 600;
        }
        .myshot-panel {
            background-color: rgba(24, 28, 36, 0.96);
            color: #EEF3FA;
            border: 1px solid rgba(0, 180, 255, 0.45);
            border-radius: 8px;
        }
        .myshot-status-ok {
            color: #52C41A;
            font-weight: 600;
        }
        .myshot-status-warn {
            color: #FAAD14;
            font-weight: 600;
        }
    "#;
    let _ = provider.load_from_data(css.as_bytes());
    if let Some(screen) = gdk::Screen::default() {
        gtk::StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}
