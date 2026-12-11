use crate::ui_helpers::{
    apply_export_scaling, bgra_to_surface, copy_image_to_clipboard, get_window_xid,
    save_image_with_dialog, spawn_pin_process,
};
use gtk::prelude::*;
use myshot_core::config::AppConfig;
use myshot_core::geometry::Rect;
use myshot_core::image_buf::BgraImage;
use myshot_core::stitch::{StitchStatus, VerticalStitcher};
use myshot_core::x11_capture::{
    focus_window_and_warp_pointer, query_monitors, set_window_input_passthrough, ShmCapturer,
};
use std::cell::RefCell;
use std::rc::Rc;

struct ScrollSession {
    capturer: ShmCapturer,
    stitcher: VerticalStitcher,
    capture_rect: Rect,
    preview_surface: Option<cairo::ImageSurface>,
    last_warn: bool,
    stopped: bool,
}

pub fn run_scroll(capture_rect: Rect) {
    // 1. 等待原全屏截屏遮罩窗在 GNOME 合成器中的淡出动画彻底结束，防止首帧拍入蓝框与重影
    std::thread::sleep(std::time::Duration::from_millis(280));

    // 2. 自动激活选区正下方的目标应用窗口并将指针移入选区中央，无需手动点击即可直接滚轮滚动
    let cx = capture_rect.x + (capture_rect.w as i32) / 2;
    let cy = capture_rect.y + (capture_rect.h as i32) / 2;
    let _ = focus_window_and_warp_pointer(cx, cy);
    // 等待目标窗口激活重绘完成（聚焦态边框/滚动条稳定）再采集干净首帧
    std::thread::sleep(std::time::Duration::from_millis(90));

    let mut capturer = match ShmCapturer::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[myshot-ui] 初始化滚动截屏抓屏器失败: {e}");
            gtk::main_quit();
            return;
        }
    };

    let monitors = query_monitors(capturer.connection(), 0).unwrap_or_default();
    let active_monitor = monitors
        .into_iter()
        .find(|m| m.rect.contains(capture_rect.x, capture_rect.y));

    let first_frame = match capturer.capture_rect(capture_rect) {
        Ok(img) => img,
        Err(e) => {
            eprintln!("[myshot-ui] 抓取滚动首帧失败: {e}");
            gtk::main_quit();
            return;
        }
    };

    let preview_surface = bgra_to_surface(&first_frame);
    let stitcher = VerticalStitcher::new(first_frame);

    let session = Rc::new(RefCell::new(ScrollSession {
        capturer,
        stitcher,
        capture_rect,
        preview_surface,
        last_warn: false,
        stopped: false,
    }));

    // === 1. 穿透式外框指示窗（画在 capture_rect 外侧 4px，绝不遮挡内容也不会被截进画面） ===
    let frame_win = gtk::Window::new(gtk::WindowType::Popup);
    frame_win.set_decorated(false);
    frame_win.set_keep_above(true);
    frame_win.set_skip_taskbar_hint(true);
    frame_win.set_skip_pager_hint(true);
    frame_win.set_app_paintable(true);
    frame_win.set_accept_focus(false);
    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&frame_win) {
        if let Some(visual) = screen.rgba_visual() {
            frame_win.set_visual(Some(&visual));
        }
    }

    let sf = frame_win.scale_factor().max(1) as f64;
    let pad = 6i32; // 逻辑像素外边距，确保绿色指示边框严格位于采样区外侧，绝不入画
    let fx = (capture_rect.x as f64 / sf).round() as i32 - pad;
    let fy = (capture_rect.y as f64 / sf).round() as i32 - pad;
    let fw = (capture_rect.w as f64 / sf).round() as i32 + pad * 2;
    let fh = (capture_rect.h as f64 / sf).round() as i32 + pad * 2;
    frame_win.set_default_size(fw, fh);
    frame_win.move_(fx, fy);

    let frame_da = gtk::DrawingArea::new();
    frame_da.set_size_request(fw, fh);
    {
        let session = Rc::clone(&session);
        frame_da.connect_draw(move |da, cr| {
            let warn = session.borrow().last_warn;
            let alloc = da.allocation();
            let w = alloc.width() as f64;
            let h = alloc.height() as f64;

            cr.set_operator(cairo::Operator::Clear);
            let _ = cr.paint();
            cr.set_operator(cairo::Operator::Over);

            if warn {
                cr.set_source_rgba(0.98, 0.68, 0.08, 0.95);
            } else {
                cr.set_source_rgba(0.18, 0.84, 0.45, 0.95);
            }
            cr.set_line_width(3.0);
            cr.set_dash(&[8.0, 4.0], 0.0);
            cr.rectangle(1.5, 1.5, w - 3.0, h - 3.0);
            let _ = cr.stroke();
            glib::Propagation::Proceed
        });
    }
    frame_win.add(&frame_da);
    frame_win.connect_map_event(|w, _| {
        if let Some(xid) = get_window_xid(w) {
            let _ = set_window_input_passthrough(xid, true);
        }
        glib::Propagation::Proceed
    });

    // === 2. 旁侧实时控制与缩略图预览浮窗（严格置于选区外部，避免挡住滚动内容） ===
    let panel_win = gtk::Window::new(gtk::WindowType::Toplevel);
    panel_win.set_title("MyShot 滚动截图");
    panel_win.set_decorated(false);
    panel_win.set_keep_above(true);
    panel_win.set_skip_taskbar_hint(true);
    panel_win.set_resizable(false);
    // 禁止控制浮窗抢占焦点，确保底层目标应用始终保持激活状态响应滚轮
    panel_win.set_accept_focus(false);
    panel_win.set_focus_on_map(false);
    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&panel_win) {
        if let Some(visual) = screen.rgba_visual() {
            panel_win.set_visual(Some(&visual));
        }
    }

    let panel_w = 240i32;
    let panel_h = 390i32;
    let scr_logical_w = (session.borrow().capturer.root_rect().w as f64 / sf).round() as i32;
    let scr_logical_h = (session.borrow().capturer.root_rect().h as f64 / sf).round() as i32;
    let px = if fx + fw + panel_w + 12 <= scr_logical_w {
        fx + fw + 10
    } else if fx - panel_w - 12 >= 0 {
        fx - panel_w - 10
    } else {
        (scr_logical_w - panel_w - 12).max(8)
    };
    let py = fy.clamp(12, (scr_logical_h - panel_h - 12).max(12));
    panel_win.set_default_size(panel_w, panel_h);
    panel_win.move_(px, py);

    let root_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    root_box.style_context().add_class("myshot-panel");
    root_box.set_margin_top(10);
    root_box.set_margin_bottom(10);
    root_box.set_margin_start(10);
    root_box.set_margin_end(10);

    let title_lbl = gtk::Label::new(Some("滚动截图（手动模式）"));
    title_lbl.set_xalign(0.0);
    let size_lbl = gtk::Label::new(Some(&format!(
        "当前尺寸: {} × {} px",
        capture_rect.w, capture_rect.h
    )));
    size_lbl.set_xalign(0.0);
    let status_lbl = gtk::Label::new(Some("请手动向下滚动目标窗口..."));
    status_lbl.set_xalign(0.0);
    status_lbl.set_line_wrap(true);
    status_lbl.style_context().add_class("myshot-status-ok");

    let preview_da = gtk::DrawingArea::new();
    preview_da.set_size_request(216, 240);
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
                    // 自动展示长图最底部最新拼接区域
                    let offset_y = if draw_h > ah { ah - draw_h } else { 0.0 };
                    let _ = cr.save();
                    cr.rectangle(0.0, 0.0, aw, ah);
                    cr.clip();
                    cr.translate((aw - sw * scale) * 0.5, offset_y);
                    cr.scale(scale, scale);
                    let _ = cr.set_source_surface(surf, 0.0, 0.0);
                    let _ = cr.paint();
                    let _ = cr.restore();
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

    // === 定时高频采样与实时拼接（每 65ms 采样一次，纯 SHM 耗时 < 2ms） ===
    {
        let session = Rc::clone(&session);
        let size_lbl = size_lbl.clone();
        let status_lbl = status_lbl.clone();
        let preview_da = preview_da.clone();
        let frame_da = frame_da.clone();

        glib::timeout_add_local(std::time::Duration::from_millis(65), move || {
            let mut st = session.borrow_mut();
            if st.stopped {
                return glib::ControlFlow::Break;
            }
            let rect = st.capture_rect;
            let Ok(frame) = st.capturer.capture_rect(rect) else {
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
                    size_lbl.set_text(&format!("当前尺寸: {} × {} px", st.stitcher.width(), total_height));
                    status_lbl.set_text(&format!("已无缝拼接 +{added_px} px"));
                    status_lbl.style_context().remove_class("myshot-status-warn");
                    status_lbl.style_context().add_class("myshot-status-ok");
                    preview_da.queue_draw();
                    frame_da.queue_draw();
                }
                StitchStatus::ScrolledTooFast => {
                    st.last_warn = true;
                    status_lbl.set_text("滚动过快无重叠，请稍微向上回滚");
                    status_lbl.style_context().remove_class("myshot-status-ok");
                    status_lbl.style_context().add_class("myshot-status-warn");
                    frame_da.queue_draw();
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
        let frame_da = frame_da.clone();
        btn_reset.connect_clicked(move |_| {
            let mut st = session.borrow_mut();
            let rect = st.capture_rect;
            if let Ok(first) = st.capturer.capture_rect(rect) {
                st.preview_surface = bgra_to_surface(&first);
                st.stitcher = VerticalStitcher::new(first);
                st.last_warn = false;
                size_lbl.set_text(&format!("当前尺寸: {} × {} px", rect.w, rect.h));
                status_lbl.set_text("已重置，请手动向下滚动...");
                preview_da.queue_draw();
                frame_da.queue_draw();
            }
        });
    }

    // 取消按钮
    {
        let session = Rc::clone(&session);
        let fw = frame_win.clone();
        let pw = panel_win.clone();
        btn_cancel.connect_clicked(move |_| {
            session.borrow_mut().stopped = true;
            fw.close();
            pw.close();
            gtk::main_quit();
        });
    }

    // 完成按钮：输出完整长图并弹出长图结果操作窗
    {
        let session = Rc::clone(&session);
        let fw = frame_win.clone();
        let pw = panel_win.clone();
        btn_finish.connect_clicked(move |_| {
            let final_img = {
                let mut st = session.borrow_mut();
                st.stopped = true;
                let dummy = BgraImage::filled(1, 1, 0, 0, 0, 255);
                let taken = std::mem::replace(&mut st.stitcher, VerticalStitcher::new(dummy));
                taken.finalize()
            };
            fw.close();
            pw.close();
            open_scroll_result_window(final_img, active_monitor.clone());
        });
    }

    // 键盘快捷：Esc 取消
    {
        let session = Rc::clone(&session);
        let fw = frame_win.clone();
        let pw = panel_win.clone();
        panel_win.connect_key_press_event(move |_, ev| {
            if ev.keyval() == gdk::keys::constants::Escape {
                session.borrow_mut().stopped = true;
                fw.close();
                pw.close();
                gtk::main_quit();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    frame_win.show_all();
    panel_win.show_all();
}

/// 滚动截图完成后的长图预览与导出窗口（可浏览、复制、保存 PNG、钉在桌面）
fn open_scroll_result_window(
    raw_image: BgraImage,
    monitor: Option<myshot_core::x11_capture::MonitorInfo>,
) {
    let cfg = AppConfig::load();
    let img = Rc::new(apply_export_scaling(raw_image, &cfg, monitor.as_ref()));
    let surf = match bgra_to_surface(&img) {
        Some(s) => Rc::new(s),
        None => {
            gtk::main_quit();
            return;
        }
    };

    let win = gtk::Window::new(gtk::WindowType::Toplevel);
    win.set_title(&format!("MyShot 长截图结果 ({} × {})", img.width, img.height));
    win.set_default_size(640, 760);
    win.set_position(gtk::WindowPosition::Center);

    let sf = win.scale_factor().max(1) as f64;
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
