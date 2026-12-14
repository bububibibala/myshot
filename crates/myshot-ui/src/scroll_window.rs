use crate::ui_helpers::{
    apply_export_scaling, bgra_to_surface, copy_image_to_clipboard, effective_display_scale,
    save_image_with_dialog, set_gtk_window_passthrough, spawn_pin_process,
};
use gtk::prelude::*;
use myshot_core::backend::{detect_backend, focus_target_for_scroll, SessionBackend};
use myshot_core::config::AppConfig;
use myshot_core::geometry::Rect;
use myshot_core::gnome_ext;
use myshot_core::image_buf::BgraImage;
use myshot_core::stitch::{StitchStatus, VerticalStitcher};
use myshot_core::wayland_capture::{query_mutter_monitors, WaylandScrollCapturer};
use myshot_core::x11_capture::{query_monitors, MonitorInfo, ShmCapturer};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

enum ScrollFrameSource {
    X11 {
        capturer: ShmCapturer,
        rect: Rect,
    },
    Wayland {
        capturer: WaylandScrollCapturer,
    },
}

impl ScrollFrameSource {
    fn next_frame(&mut self) -> Option<BgraImage> {
        match self {
            ScrollFrameSource::X11 { capturer, rect } => capturer.capture_rect(*rect).ok(),
            ScrollFrameSource::Wayland { capturer } => capturer.latest_frame(),
        }
    }
}

struct ScrollSession {
    source: Option<ScrollFrameSource>,
    stitcher: VerticalStitcher,
    preview_surface: Option<cairo::ImageSurface>,
    last_warn: bool,
    stopped: bool,
}

pub fn run_scroll(capture_rect: Rect, screen_w: u32, screen_h: u32) -> bool {
    let backend = detect_backend();
    // 1. 等待原全屏截屏遮罩窗在 GNOME 合成器中的淡出动画彻底结束，防止首帧拍入蓝框与重影
    std::thread::sleep(Duration::from_millis(280));

    let (source, first_frame, active_monitor, root_w, root_h, auto_focused) = match backend {
        SessionBackend::X11 => {
            let cx = capture_rect.x + (capture_rect.w as i32) / 2;
            let cy = capture_rect.y + (capture_rect.h as i32) / 2;
            let focused = focus_target_for_scroll(cx, cy, 1.0, 1.0);
            std::thread::sleep(Duration::from_millis(90));

            let mut capturer = match ShmCapturer::new() {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[myshot-ui] 初始化滚动截屏抓屏器失败: {e}");
                    return false;
                }
            };
            let monitors = query_monitors(capturer.connection(), 0).unwrap_or_default();
            let active_mon = monitors
                .into_iter()
                .find(|m| m.rect.contains(capture_rect.x, capture_rect.y));
            let first = match capturer.capture_rect(capture_rect) {
                Ok(img) => img,
                Err(e) => {
                    eprintln!("[myshot-ui] 抓取滚动首帧失败: {e}");
                    return false;
                }
            };
            let rr = capturer.root_rect();
            (
                ScrollFrameSource::X11 {
                    capturer,
                    rect: capture_rect,
                },
                first,
                active_mon,
                rr.w,
                rr.h,
                focused,
            )
        }
        SessionBackend::GnomeWayland => {
            let capturer = match WaylandScrollCapturer::start(capture_rect, screen_w, screen_h) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[myshot-ui] 启动 Wayland 滚动截屏失败: {e}");
                    return false;
                }
            };
            let first = match capturer.wait_first_frame(Duration::from_secs(6)) {
                Ok(img) => img,
                Err(e) => {
                    eprintln!("[myshot-ui] 等待 PipeWire 首帧失败: {e}");
                    return false;
                }
            };
            let mons = query_mutter_monitors().unwrap_or_default();
            let primary = mons.iter().find(|m| m.primary).or_else(|| mons.first());
            let scale = primary.map(|m| m.scale).unwrap_or(1.0);
            let rw = primary.map(|m| m.physical_w).unwrap_or(capture_rect.right().max(1920) as u32);
            let rh = primary.map(|m| m.physical_h).unwrap_or(capture_rect.bottom().max(1080) as u32);
            let active_mon = primary.map(|m| MonitorInfo {
                name: m.name.clone(),
                rect: Rect::new(0, 0, m.physical_w, m.physical_h),
                physical_w: m.physical_w,
                physical_h: m.physical_h,
                primary: m.primary,
            });
            let cx = capture_rect.x + (capture_rect.w as i32) / 2;
            let cy = capture_rect.y + (capture_rect.h as i32) / 2;
            let focused = focus_target_for_scroll(cx, cy, scale, scale);
            (
                ScrollFrameSource::Wayland { capturer },
                first,
                active_mon,
                rw,
                rh,
                focused,
            )
        }
    };

    let actual_w = first_frame.width;
    let actual_h = first_frame.height;
    let preview_surface = bgra_to_surface(&first_frame);
    let stitcher = VerticalStitcher::new(first_frame);

    let session = Rc::new(RefCell::new(ScrollSession {
        source: Some(source),
        stitcher,
        preview_surface,
        last_warn: false,
        stopped: false,
    }));

    // === 1. 穿透式外框指示窗（X11 原生精确定位；GNOME Wayland 在扩展激活时通过 SetPinHint 精确定位并置顶） ===
    let wayland_helper_ready =
        backend == SessionBackend::GnomeWayland && gnome_ext::is_helper_alive();
    let show_overlay_frame = backend == SessionBackend::X11 || wayland_helper_ready;

    let tmp_probe_win = gtk::Window::new(gtk::WindowType::Toplevel);
    let sf = effective_display_scale(&tmp_probe_win);
    drop(tmp_probe_win);

    let pad = 6i32; // 逻辑像素安全外边距，确保绿框严格画在采样区外围，绝不入画
    let fx = (capture_rect.x as f64 / sf).round() as i32 - pad;
    let fy = (capture_rect.y as f64 / sf).round() as i32 - pad;
    let fw = (capture_rect.w as f64 / sf).round() as i32 + pad * 2;
    let fh = (capture_rect.h as f64 / sf).round() as i32 + pad * 2;

    let scr_logical_w = (root_w as f64 / sf).round() as i32;
    let scr_logical_h = (root_h as f64 / sf).round() as i32;

    // 宽大清晰的实时预览面板尺寸（自适应屏幕高度，预览面积较原版扩大 ~4 倍）
    let panel_w = (scr_logical_w / 4).clamp(320, 420);
    let panel_h = ((scr_logical_h as f64 * 0.72).round() as i32).clamp(480, (scr_logical_h - 60).max(480));
    let px = if fx + fw + panel_w + 14 <= scr_logical_w {
        fx + fw + 10
    } else if fx - panel_w - 14 >= 0 {
        fx - panel_w - 10
    } else {
        (scr_logical_w - panel_w - 14).max(10)
    };
    let py = fy.clamp(38, (scr_logical_h - panel_h - 16).max(38));

    let frame_win: Option<gtk::Window>;
    let frame_da: Option<gtk::DrawingArea>;
    let pid_tag = std::process::id();

    if show_overlay_frame {
        let win_type = if backend == SessionBackend::X11 {
            gtk::WindowType::Popup
        } else {
            gtk::WindowType::Toplevel
        };
        let fw_win = gtk::Window::new(win_type);
        let frame_title = format!("MyShot ScrollFrame #{pid_tag}");
        fw_win.set_title(&frame_title);
        fw_win.set_decorated(false);
        fw_win.set_keep_above(true);
        fw_win.set_skip_taskbar_hint(true);
        fw_win.set_skip_pager_hint(true);
        fw_win.set_app_paintable(true);
        fw_win.set_accept_focus(false);
        fw_win.set_focus_on_map(false);
        fw_win.set_resizable(false);
        if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&fw_win) {
            if let Some(visual) = screen.rgba_visual() {
                fw_win.set_visual(Some(&visual));
            }
        }

        fw_win.set_default_size(fw, fh);
        if backend == SessionBackend::X11 {
            fw_win.move_(fx, fy);
        } else {
            gnome_ext::set_pin_hint(&frame_title, fx.max(0), fy.max(0));
        }

        let da = gtk::DrawingArea::new();
        da.set_size_request(fw, fh);
        {
            let session = Rc::clone(&session);
            da.connect_draw(move |da, cr| {
                let warn = session.borrow().last_warn;
                let alloc = da.allocation();
                let w = alloc.width() as f64;
                let h = alloc.height() as f64;

                cr.set_operator(cairo::Operator::Clear);
                let _ = cr.paint();
                cr.set_operator(cairo::Operator::Over);

                // 外侧高对比度亮绿（滚过快变琥珀黄）虚线框，清晰指示实时滚动采集区域
                if warn {
                    cr.set_source_rgba(0.98, 0.68, 0.08, 0.96);
                } else {
                    cr.set_source_rgba(0.14, 0.88, 0.48, 0.96);
                }
                cr.set_line_width(3.0);
                cr.set_dash(&[10.0, 5.0], 0.0);
                cr.rectangle(1.5, 1.5, w - 3.0, h - 3.0);
                let _ = cr.stroke();
                glib::Propagation::Proceed
            });
        }
        fw_win.add(&da);
        fw_win.connect_map_event(|w, _| {
            set_gtk_window_passthrough(w, true);
            glib::Propagation::Proceed
        });
        fw_win.connect_size_allocate(|w, _| {
            set_gtk_window_passthrough(w, true);
        });
        frame_win = Some(fw_win);
        frame_da = Some(da);
    } else {
        frame_win = None;
        frame_da = None;
    }

    // === 2. 旁侧实时控制与大尺寸缩略图预览浮窗 ===
    let panel_win = gtk::Window::new(gtk::WindowType::Toplevel);
    let panel_title = format!("MyShot 滚动截图 #{pid_tag}");
    panel_win.set_title(&panel_title);
    panel_win.set_decorated(backend == SessionBackend::GnomeWayland && !wayland_helper_ready);
    panel_win.set_keep_above(true);
    panel_win.set_skip_taskbar_hint(backend == SessionBackend::X11 || wayland_helper_ready);
    panel_win.set_resizable(true);
    panel_win.set_accept_focus(false);
    panel_win.set_focus_on_map(false);
    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&panel_win) {
        if let Some(visual) = screen.rgba_visual() {
            panel_win.set_visual(Some(&visual));
        }
    }

    panel_win.set_default_size(panel_w, panel_h);
    if backend == SessionBackend::X11 {
        panel_win.move_(px, py);
    } else if wayland_helper_ready {
        gnome_ext::set_pin_hint(&panel_title, px.max(0), py.max(0));
    }

    let root_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root_box.style_context().add_class("myshot-panel");
    root_box.set_margin_top(10);
    root_box.set_margin_bottom(10);
    root_box.set_margin_start(10);
    root_box.set_margin_end(10);

    let title_lbl = gtk::Label::new(Some("滚动截图（手动模式 · 实时大预览）"));
    title_lbl.set_xalign(0.0);
    let size_lbl = gtk::Label::new(Some(&format!("当前尺寸: {} × {} px", actual_w, actual_h)));
    size_lbl.set_xalign(0.0);
    let init_tip = if auto_focused {
        "请直接向下滚轮滚动绿框内窗口..."
    } else {
        "请向下滚轮滚动目标窗口（未响应可先轻点窗口）"
    };
    let status_lbl = gtk::Label::new(Some(init_tip));
    status_lbl.set_xalign(0.0);
    status_lbl.set_line_wrap(true);
    status_lbl.style_context().add_class("myshot-status-ok");

    let preview_da = gtk::DrawingArea::new();
    preview_da.set_size_request((panel_w - 24).max(280), (panel_h - 140).max(360));
    {
        let session = Rc::clone(&session);
        preview_da.connect_draw(move |da, cr| {
            let alloc = da.allocation();
            let aw = alloc.width() as f64;
            let ah = alloc.height() as f64;
            cr.set_source_rgb(0.09, 0.11, 0.14);
            cr.rectangle(0.0, 0.0, aw, ah);
            let _ = cr.fill();

            if let Some(ref surf) = session.borrow().preview_surface {
                let sw = surf.width() as f64;
                let sh = surf.height() as f64;
                if sw > 0.0 && sh > 0.0 {
                    let scale = (aw / sw).min(1.0);
                    let draw_h = sh * scale;
                    // 自动紧贴展示最新拼接的长图底部
                    let offset_y = if draw_h > ah { ah - draw_h } else { 0.0 };
                    let _ = cr.save();
                    cr.rectangle(0.0, 0.0, aw, ah);
                    cr.clip();
                    cr.translate((aw - sw * scale) * 0.5, offset_y);
                    cr.scale(scale, scale);
                    let _ = cr.set_source_surface(surf, 0.0, 0.0);
                    cr.source().set_filter(cairo::Filter::Bilinear);
                    let _ = cr.paint();
                    let _ = cr.restore();

                    // 底部亮绿进度指示边，便于一眼核对当前最新拼接边缘
                    let line_y = draw_h.min(ah) - 1.5;
                    cr.set_source_rgba(0.14, 0.88, 0.48, 0.85);
                    cr.set_line_width(2.0);
                    cr.move_to(0.0, line_y);
                    cr.line_to(aw, line_y);
                    let _ = cr.stroke();
                }
            }

            cr.set_source_rgba(1.0, 1.0, 1.0, 0.16);
            cr.set_line_width(1.0);
            cr.rectangle(0.5, 0.5, aw - 1.0, ah - 1.0);
            let _ = cr.stroke();
            glib::Propagation::Proceed
        });
    }

    let btn_row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let btn_finish = gtk::Button::with_label("✓ 完成");
    btn_finish.style_context().add_class("myshot-btn-primary");
    let btn_reset = gtk::Button::with_label("重来");
    btn_reset.style_context().add_class("myshot-btn");
    let btn_cancel = gtk::Button::with_label("取消");
    btn_cancel.style_context().add_class("myshot-btn");
    btn_cancel.style_context().add_class("myshot-btn-danger");

    btn_row.pack_start(&btn_finish, true, true, 0);
    btn_row.pack_start(&btn_reset, false, false, 0);
    btn_row.pack_start(&btn_cancel, false, false, 0);

    root_box.pack_start(&title_lbl, false, false, 0);
    root_box.pack_start(&size_lbl, false, false, 0);
    root_box.pack_start(&status_lbl, false, false, 0);
    root_box.pack_start(&preview_da, true, true, 0);
    root_box.pack_start(&btn_row, false, false, 0);
    panel_win.add(&root_box);

    // === 定时高频采样与实时拼接 ===
    {
        let session = Rc::clone(&session);
        let size_lbl = size_lbl.clone();
        let status_lbl = status_lbl.clone();
        let preview_da = preview_da.clone();
        let frame_da_c = frame_da.clone();

        glib::timeout_add_local(Duration::from_millis(65), move || {
            let mut st = session.borrow_mut();
            if st.stopped {
                return glib::ControlFlow::Break;
            }
            let Some(frame) = st.source.as_mut().and_then(|s| s.next_frame()) else {
                return glib::ControlFlow::Continue;
            };
            match st.stitcher.push_frame(frame) {
                StitchStatus::Appended {
                    added_px,
                    total_height,
                } => {
                    st.last_warn = false;
                    let snap = st.stitcher.snapshot();
                    st.preview_surface = bgra_to_surface(&snap);
                    size_lbl.set_text(&format!(
                        "当前尺寸: {} × {} px",
                        st.stitcher.width(),
                        total_height
                    ));
                    status_lbl.set_text(&format!("已无缝拼接 +{added_px} px"));
                    status_lbl.style_context().remove_class("myshot-status-warn");
                    status_lbl.style_context().add_class("myshot-status-ok");
                    preview_da.queue_draw();
                    if let Some(ref fda) = frame_da_c {
                        fda.queue_draw();
                    }
                }
                StitchStatus::ScrolledTooFast => {
                    st.last_warn = true;
                    status_lbl.set_text("滚动过快无重叠，请稍微向上回滚");
                    status_lbl.style_context().remove_class("myshot-status-ok");
                    status_lbl.style_context().add_class("myshot-status-warn");
                    if let Some(ref fda) = frame_da_c {
                        fda.queue_draw();
                    }
                }
                StitchStatus::IgnoredUpward => {
                    status_lbl.set_text("检测到向上回滚（已忽略）");
                }
                StitchStatus::NoChange | StitchStatus::Initialized { .. } => {}
            }
            glib::ControlFlow::Continue
        });
    }

    // 重来按钮
    {
        let session = Rc::clone(&session);
        let size_lbl = size_lbl.clone();
        let status_lbl = status_lbl.clone();
        let preview_da = preview_da.clone();
        let frame_da_c = frame_da.clone();
        btn_reset.connect_clicked(move |_| {
            let mut st = session.borrow_mut();
            if let Some(first) = st.source.as_mut().and_then(|s| s.next_frame()) {
                let (w, h) = (first.width, first.height);
                st.preview_surface = bgra_to_surface(&first);
                st.stitcher = VerticalStitcher::new(first);
                st.last_warn = false;
                size_lbl.set_text(&format!("当前尺寸: {} × {} px", w, h));
                status_lbl.set_text("已重置，请手动向下滚动...");
                preview_da.queue_draw();
                if let Some(ref fda) = frame_da_c {
                    fda.queue_draw();
                }
            }
        });
    }

    // 取消按钮
    {
        let session = Rc::clone(&session);
        let fw = frame_win.clone();
        let pw = panel_win.clone();
        btn_cancel.connect_clicked(move |_| {
            {
                let mut st = session.borrow_mut();
                st.stopped = true;
                st.source = None;
            }
            if let Some(ref w) = fw {
                w.close();
            }
            pw.hide();
            gtk::main_quit();
        });
    }

    // 完成按钮
    {
        let session = Rc::clone(&session);
        let fw = frame_win.clone();
        let pw = panel_win.clone();
        btn_finish.connect_clicked(move |_| {
            let final_img = {
                let mut st = session.borrow_mut();
                st.stopped = true;
                // 立即释放 PipeWire / GStreamer 抓帧资源，再切换至结果预览窗
                st.source = None;
                let dummy = BgraImage::filled(1, 1, 0, 0, 0, 255);
                let taken = std::mem::replace(&mut st.stitcher, VerticalStitcher::new(dummy));
                taken.finalize()
            };
            if let Some(ref w) = fw {
                w.hide();
            }
            // 使用 hide() 而非 close()，防止触发 delete-event 提前终止 gtk::main()
            pw.hide();
            open_scroll_result_window(final_img, active_monitor.clone());
        });
    }

    {
        let session = Rc::clone(&session);
        let fw = frame_win.clone();
        panel_win.connect_delete_event(move |_, _| {
            let already_stopped = {
                let mut st = session.borrow_mut();
                let prev = st.stopped;
                st.stopped = true;
                st.source = None;
                prev
            };
            if let Some(ref w) = fw {
                w.close();
            }
            if !already_stopped {
                gtk::main_quit();
            }
            glib::Propagation::Proceed
        });
    }

    if let Some(ref fw) = frame_win {
        fw.show_all();
    }
    panel_win.show_all();
    true
}

/// 滚动截图完成后的长图预览与导出窗口
fn open_scroll_result_window(raw_image: BgraImage, monitor: Option<MonitorInfo>) {
    let cfg = AppConfig::load();
    let img = Rc::new(apply_export_scaling(raw_image, &cfg, monitor.as_ref()));
    // 点击「完成」后立即自动将长图复制到剪贴板，用户可直接粘贴，也可在此预览窗继续保存或钉图
    copy_image_to_clipboard(&img);
    let surf = match bgra_to_surface(&img) {
        Some(s) => Rc::new(s),
        None => {
            gtk::main_quit();
            return;
        }
    };

    let win = gtk::Window::new(gtk::WindowType::Toplevel);
    win.set_title(&format!(
        "MyShot 长截图结果 ({} × {} · 已复制到剪贴板)",
        img.width, img.height
    ));
    win.set_default_size(640, 760);
    win.set_position(gtk::WindowPosition::Center);

    let sf = effective_display_scale(&win);
    surf.set_device_scale(sf, sf);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 8);
    vbox.set_margin_top(10);
    vbox.set_margin_bottom(10);
    vbox.set_margin_start(10);
    vbox.set_margin_end(10);

    let scroller = gtk::ScrolledWindow::new(gtk::Adjustment::NONE, gtk::Adjustment::NONE);
    let da = gtk::DrawingArea::new();
    let lw = ((img.width as f64) / sf).round() as i32;
    let lh = ((img.height as f64) / sf).round() as i32;
    da.set_size_request(lw, lh);
    {
        let surf_c = Rc::clone(&surf);
        da.connect_draw(move |_, cr| {
            let _ = cr.set_source_surface(&*surf_c, 0.0, 0.0);
            let _ = cr.paint();
            glib::Propagation::Proceed
        });
    }
    scroller.add(&da);

    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let info = gtk::Label::new(Some(&format!("尺寸: {} × {} px", img.width, img.height)));
    let btn_copy = gtk::Button::with_label("复制并关闭");
    btn_copy.style_context().add_class("myshot-btn-primary");
    let btn_save = gtk::Button::with_label("另存为 PNG");
    let btn_pin = gtk::Button::with_label("钉在桌面");
    let btn_close = gtk::Button::with_label("关闭");

    {
        let img_c = Rc::clone(&img);
        let win_c = win.clone();
        btn_copy.connect_clicked(move |_| {
            copy_image_to_clipboard(&img_c);
            win_c.close();
            gtk::main_quit();
        });
    }
    {
        let img_c = Rc::clone(&img);
        let cfg_c = cfg.clone();
        let win_c = win.clone();
        btn_save.connect_clicked(move |_| {
            if save_image_with_dialog(Some(&win_c), &img_c, &cfg_c).is_some() {
                copy_image_to_clipboard(&img_c);
            }
        });
    }
    {
        let img_c = Rc::clone(&img);
        let win_c = win.clone();
        btn_pin.connect_clicked(move |_| {
            spawn_pin_process(&img_c, None, None);
            win_c.close();
            gtk::main_quit();
        });
    }
    {
        let win_c = win.clone();
        btn_close.connect_clicked(move |_| {
            win_c.close();
            gtk::main_quit();
        });
    }

    bar.pack_start(&info, false, false, 0);
    bar.pack_end(&btn_copy, false, false, 0);
    bar.pack_end(&btn_save, false, false, 0);
    bar.pack_end(&btn_pin, false, false, 0);
    bar.pack_end(&btn_close, false, false, 0);

    vbox.pack_start(&scroller, true, true, 0);
    vbox.pack_start(&bar, false, false, 0);
    win.add(&vbox);

    win.connect_delete_event(|_, _| {
        gtk::main_quit();
        glib::Propagation::Proceed
    });
    win.show_all();
}
