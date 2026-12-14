use crate::annotation::{
    bake_annotations, draw_annotations, AnnotationItem, AnnotationStack, RgbaColor, ToolKind,
    PRESET_COLORS,
};
use crate::ui_helpers::{
    bgra_to_surface, copy_image_to_clipboard, effective_display_scale, save_image_with_dialog,
    set_gtk_window_passthrough,
};
use gdk::EventMask;
use gtk::prelude::*;
use myshot_core::backend::{detect_backend, SessionBackend};
use myshot_core::config::AppConfig;
use myshot_core::gnome_ext;
use myshot_core::image_buf::BgraImage;
use myshot_core::ipc::{
    pin_socket_path, send_daemon_request, DaemonRequest, PinControlMsg,
};
use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

struct PinState {
    pin_id: String,
    socket_path: PathBuf,
    cfg: AppConfig,
    image: BgraImage,
    surface: cairo::ImageSurface,
    scale_factor: f64,
    zoom: f64,
    opacity: f64,
    sticky_workspaces: bool,
    passthrough: bool,
    // 拖拽窗口移动
    dragging_win: bool,
    drag_start_root: (f64, f64),
    drag_start_pos: (i32, i32),
    // 二次标注
    annotate_mode: bool,
    tool: ToolKind,
    color: RgbaColor,
    stroke_idx: usize,
    annotations: AnnotationStack,
    drawing_ann: bool,
    pending_text_pos: Option<(f64, f64)>,
    // 缩放/透明度短暂提示
    hud_msg: Option<(String, Instant)>,
}

impl PinState {
    fn logical_base_size(&self) -> (f64, f64) {
        (
            self.image.width as f64 / self.scale_factor,
            self.image.height as f64 / self.scale_factor,
        )
    }

    fn current_logical_size(&self) -> (i32, i32) {
        let (bw, bh) = self.logical_base_size();
        (
            (bw * self.zoom).round().max(48.0) as i32,
            (bh * self.zoom).round().max(48.0) as i32,
        )
    }

    fn stroke_width_img_px(&self) -> f64 {
        let base = match self.stroke_idx {
            0 => 2.2,
            1 => 4.0,
            _ => 6.8,
        };
        base * self.scale_factor
    }

    fn text_size_img_px(&self) -> f64 {
        let base = match self.stroke_idx {
            0 => 15.0,
            1 => 20.0,
            _ => 28.0,
        };
        base * self.scale_factor
    }

    fn baked_image(&self) -> BgraImage {
        bake_annotations(&self.image, &self.annotations)
    }
}

pub fn run_pin(
    image_path: PathBuf,
    init_x: Option<i32>,
    init_y: Option<i32>,
    delete_source: bool,
) -> bool {
    let image = match BgraImage::load_png(&image_path) {
        Ok(img) => img,
        Err(e) => {
            eprintln!("[myshot-ui] 加载钉图图像失败 ({}): {e}", image_path.display());
            return false;
        }
    };
    if delete_source {
        let _ = fs::remove_file(&image_path);
    }

    let surface = match bgra_to_surface(&image) {
        Some(s) => s,
        None => {
            return false;
        }
    };

    let pin_id = format!(
        "{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let socket_path = match pin_socket_path(&pin_id) {
        Ok(p) => p,
        Err(_) => PathBuf::from(format!("/tmp/myshot_pin_{pin_id}.sock")),
    };

    let backend = detect_backend();
    let unique_title = format!("MyShot Pin #{pin_id}");
    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(&unique_title);
    window.set_decorated(false);
    window.set_keep_above(true);
    window.set_skip_taskbar_hint(true);
    window.set_skip_pager_hint(true);
    window.set_app_paintable(true);
    window.set_resizable(true);
    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&window) {
        if let Some(visual) = screen.rgba_visual() {
            window.set_visual(Some(&visual));
        }
    }

    let sf = effective_display_scale(&window);
    let init_w = ((image.width as f64) / sf).round().max(48.0) as i32;
    let init_h = ((image.height as f64) / sf).round().max(48.0) as i32;
    window.set_default_size(init_w, init_h);
    if backend == SessionBackend::GnomeWayland {
        // 若安装了 GNOME 辅助扩展，提前注册置顶与原地坐标提示，窗口创建瞬间即自动 make_above + 定位
        let hx = init_x.unwrap_or(-1);
        let hy = init_y.unwrap_or(-1);
        gnome_ext::set_pin_hint(&unique_title, hx, hy);
    } else if let (Some(x), Some(y)) = (init_x, init_y) {
        window.move_(x, y);
    } else {
        window.set_position(gtk::WindowPosition::Center);
    }

    let state = Rc::new(RefCell::new(PinState {
        pin_id: pin_id.clone(),
        socket_path: socket_path.clone(),
        cfg: AppConfig::load(),
        image,
        surface,
        scale_factor: sf,
        zoom: 1.0,
        opacity: 1.0,
        sticky_workspaces: false,
        passthrough: false,
        dragging_win: false,
        drag_start_root: (0.0, 0.0),
        drag_start_pos: (0, 0),
        annotate_mode: false,
        tool: ToolKind::Arrow,
        color: PRESET_COLORS[0],
        stroke_idx: 1,
        annotations: AnnotationStack::default(),
        drawing_ann: false,
        pending_text_pos: None,
        hud_msg: None,
    }));

    let overlay = gtk::Overlay::new();
    let da = gtk::DrawingArea::new();
    da.add_events(
        EventMask::POINTER_MOTION_MASK
            | EventMask::BUTTON_PRESS_MASK
            | EventMask::BUTTON_RELEASE_MASK
            | EventMask::SCROLL_MASK
            | EventMask::KEY_PRESS_MASK,
    );
    da.set_can_focus(true);

    let text_entry = gtk::Entry::new();
    text_entry.style_context().add_class("myshot-text-entry");
    text_entry.set_width_chars(12);
    text_entry.set_halign(gtk::Align::Start);
    text_entry.set_valign(gtk::Align::Start);
    let text_pos = Rc::new(RefCell::new((0i32, 0i32)));

    overlay.add(&da);
    overlay.add_overlay(&text_entry);
    {
        let pos_c = Rc::clone(&text_pos);
        let te_c = text_entry.clone();
        overlay.connect_get_child_position(move |_, widget| {
            if widget == te_c.upcast_ref::<gtk::Widget>() {
                let (x, y) = *pos_c.borrow();
                let (_, nat) = widget.preferred_size();
                Some(gdk::Rectangle::new(x, y, nat.width.max(140), nat.height.max(30)))
            } else {
                None
            }
        });
    }
    window.add(&overlay);

    // === 独立二次标注浮动工具条窗口（仅开启二次标注模式时显示） ===
    let ann_bar_win = gtk::Window::new(gtk::WindowType::Toplevel);
    ann_bar_win.set_title("MyShot Pin Annotate");
    ann_bar_win.set_decorated(false);
    ann_bar_win.set_keep_above(true);
    ann_bar_win.set_skip_taskbar_hint(true);
    ann_bar_win.set_skip_pager_hint(true);
    ann_bar_win.set_accept_focus(false);
    ann_bar_win.set_transient_for(Some(&window));

    let ann_bar = gtk::Box::new(gtk::Orientation::Horizontal, 3);
    ann_bar.style_context().add_class("myshot-toolbar");
    ann_bar_win.add(&ann_bar);

    let sync_ann_bar_pos = {
        let win_c = window.clone();
        let bar_c = ann_bar_win.clone();
        let st_c = Rc::clone(&state);
        move || {
            if !st_c.borrow().annotate_mode {
                bar_c.hide();
                return;
            }
            let (wx, wy) = win_c.position();
            let (_, wh) = win_c.size();
            bar_c.move_(wx, wy + wh + 6);
            bar_c.show_all();
        }
    };

    let commit_pin_text = {
        let st_c = Rc::clone(&state);
        let te_c = text_entry.clone();
        let da_c = da.clone();
        move || {
            let mut st = st_c.borrow_mut();
            if let Some((tx, ty)) = st.pending_text_pos.take() {
                let text = te_c.text().to_string();
                if !text.trim().is_empty() {
                    let color = st.color;
                    let sz = st.text_size_img_px();
                    st.annotations.push(AnnotationItem::Text {
                        x: tx,
                        y: ty,
                        text,
                        color,
                        font_size_px: sz,
                    });
                }
            }
            te_c.set_text("");
            te_c.hide();
            da_c.grab_focus();
            da_c.queue_draw();
        }
    };

    // 填充二次标注浮动工具条
    let ann_btns: Rc<RefCell<Vec<(ToolKind, gtk::Button)>>> = Rc::new(RefCell::new(Vec::new()));
    let refresh_ann_btns = {
        let st_c = Rc::clone(&state);
        let btns = Rc::clone(&ann_btns);
        move || {
            let cur = st_c.borrow().tool;
            for (k, b) in btns.borrow().iter() {
                if *k == cur {
                    b.style_context().add_class("myshot-btn-active");
                } else {
                    b.style_context().remove_class("myshot-btn-active");
                }
            }
        }
    };

    for (kind, icon, tip) in [
        (ToolKind::Rect, "▭", "矩形"),
        (ToolKind::Ellipse, "◯", "椭圆"),
        (ToolKind::Arrow, "↗", "箭头"),
        (ToolKind::Brush, "✎", "画笔"),
        (ToolKind::Mosaic, "▦", "马赛克"),
        (ToolKind::Text, "T", "文字（支持中文）"),
    ] {
        let b = gtk::Button::with_label(icon);
        b.style_context().add_class("myshot-btn");
        b.set_tooltip_text(Some(tip));
        b.set_focus_on_click(false);
        let st_c = Rc::clone(&state);
        let rf = refresh_ann_btns.clone();
        let commit_c = commit_pin_text.clone();
        b.connect_clicked(move |_| {
            commit_c();
            st_c.borrow_mut().tool = kind;
            rf();
        });
        ann_bar.pack_start(&b, false, false, 0);
        ann_btns.borrow_mut().push((kind, b));
    }
    refresh_ann_btns();

    for c in [PRESET_COLORS[0], PRESET_COLORS[1], PRESET_COLORS[3], PRESET_COLORS[4], PRESET_COLORS[6]] {
        let b = gtk::Button::with_label("●");
        b.style_context().add_class("myshot-btn");
        b.set_focus_on_click(false);
        let css = gtk::CssProvider::new();
        let _ = css.load_from_data(
            format!("button {{ color: {}; font-size: 15px; padding: 1px 3px; }}", c.to_css_hex())
                .as_bytes(),
        );
        b.style_context().add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_USER);
        let st_c = Rc::clone(&state);
        b.connect_clicked(move |_| {
            st_c.borrow_mut().color = c;
        });
        ann_bar.pack_start(&b, false, false, 0);
    }

    let b_undo = gtk::Button::with_label("↶");
    b_undo.style_context().add_class("myshot-btn");
    b_undo.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let da_c = da.clone();
        b_undo.connect_clicked(move |_| {
            st_c.borrow_mut().annotations.undo();
            da_c.queue_draw();
        });
    }
    ann_bar.pack_start(&b_undo, false, false, 0);

    let b_done = gtk::Button::with_label("完成标注");
    b_done.style_context().add_class("myshot-btn-primary");
    b_done.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let sync_c = sync_ann_bar_pos.clone();
        let commit_c = commit_pin_text.clone();
        let da_c = da.clone();
        b_done.connect_clicked(move |_| {
            commit_c();
            st_c.borrow_mut().annotate_mode = false;
            sync_c();
            da_c.queue_draw();
        });
    }
    ann_bar.pack_start(&b_done, false, false, 0);

    {
        let commit_c = commit_pin_text.clone();
        text_entry.connect_activate(move |_| commit_c());
    }

    // === 辅助闭包：切换 X11 点击穿透模式并同步至守护进程托盘 ===
    let apply_passthrough = {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let da_c = da.clone();
        let sync_bar = sync_ann_bar_pos.clone();
        move |enabled: bool| {
            let pid_str;
            {
                let mut st = st_c.borrow_mut();
                st.passthrough = enabled;
                if enabled {
                    st.annotate_mode = false;
                    st.hud_msg = Some(("穿透模式已开启（点顶栏托盘恢复）".into(), Instant::now()));
                } else {
                    st.hud_msg = Some(("已恢复正常交互".into(), Instant::now()));
                }
                pid_str = st.pin_id.clone();
            }
            set_gtk_window_passthrough(&win_c, enabled);
            let _ = send_daemon_request(&DaemonRequest::UpdatePinPassThrough {
                pin_id: pid_str,
                enabled,
            });
            sync_bar();
            da_c.queue_draw();
        }
    };

    // === 启动控制 Socket 监听线程，接收守护进程恢复点击穿透/关闭指令 ===
    let cleanup_and_quit = {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let bar_c = ann_bar_win.clone();
        move || {
            let (pid_str, sp) = {
                let st = st_c.borrow();
                (st.pin_id.clone(), st.socket_path.clone())
            };
            let _ = send_daemon_request(&DaemonRequest::UnregisterPin { pin_id: pid_str });
            let _ = fs::remove_file(&sp);
            bar_c.close();
            win_c.close();
            gtk::main_quit();
        }
    };

    if socket_path.exists() {
        let _ = fs::remove_file(&socket_path);
    }
    if let Ok(listener) = UnixListener::bind(&socket_path) {
        let _ = send_daemon_request(&DaemonRequest::RegisterPin {
            pin_id: pin_id.clone(),
            pid: std::process::id(),
            socket_path: socket_path.clone(),
        });

        #[allow(deprecated)]
        let (tx, rx) = glib::MainContext::channel::<PinControlMsg>(glib::Priority::DEFAULT);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() {
                    if let Ok(msg) = serde_json::from_str::<PinControlMsg>(line.trim()) {
                        let _ = tx.send(msg);
                    }
                }
            }
        });

        let apply_pt = apply_passthrough.clone();
        let quit_c = cleanup_and_quit.clone();
        rx.attach(None, move |msg| {
            match msg {
                PinControlMsg::SetPassThrough(v) => apply_pt(v),
                PinControlMsg::Close => quit_c(),
            }
            glib::ControlFlow::Continue
        });
    }

    // === 绘制钉图 + 矢量标注 + 细微边框 + 状态短显徽标 ===
    {
        let st_c = Rc::clone(&state);
        da.connect_draw(move |da, cr| {
            let st = st_c.borrow();
            let alloc = da.allocation();
            let aw = alloc.width() as f64;
            let ah = alloc.height() as f64;

            cr.set_operator(cairo::Operator::Clear);
            let _ = cr.paint();
            cr.set_operator(cairo::Operator::Over);

            // 绘制底图 + 矢量标注（缩放至窗口逻辑尺寸）
            let sx = aw / st.image.width as f64;
            let sy = ah / st.image.height as f64;
            let _ = cr.save();
            cr.scale(sx, sy);
            let _ = cr.set_source_surface(&st.surface, 0.0, 0.0);
            cr.source().set_filter(cairo::Filter::Bilinear);
            let _ = cr.paint();
            draw_annotations(cr, &st.image, &st.annotations);
            let _ = cr.restore();

            // 边框：穿透态为青色虚线、二次标注态为琥珀亮边、普通态为柔和青蓝细框
            if st.passthrough {
                cr.set_source_rgba(0.0, 0.88, 1.0, 0.92);
                cr.set_line_width(2.5);
                cr.set_dash(&[6.0, 4.0], 0.0);
            } else if st.annotate_mode {
                cr.set_source_rgba(1.0, 0.65, 0.0, 0.95);
                cr.set_line_width(2.5);
            } else {
                cr.set_source_rgba(0.0, 0.72, 1.0, 0.78);
                cr.set_line_width(1.6);
            }
            cr.rectangle(0.8, 0.8, aw - 1.6, ah - 1.6);
            let _ = cr.stroke();

            // 缩放/透明度短暂 HUD 徽标
            if let Some((ref msg, when)) = st.hud_msg {
                if when.elapsed().as_millis() < 1300 {
                    let layout = pangocairo::functions::create_layout(cr);
                    let desc = pango::FontDescription::from_string("Sans Bold 10");
                    layout.set_font_description(Some(&desc));
                    layout.set_text(msg);
                    let (tw, th) = layout.pixel_size();
                    cr.set_source_rgba(0.08, 0.10, 0.14, 0.85);
                    cr.rectangle(8.0, 8.0, tw as f64 + 14.0, th as f64 + 8.0);
                    let _ = cr.fill();
                    cr.set_source_rgba(1.0, 1.0, 1.0, 0.98);
                    cr.move_to(15.0, 12.0);
                    pangocairo::functions::show_layout(cr, &layout);
                }
            }

            glib::Propagation::Proceed
        });
    }

    // === 滚轮缩放 & Ctrl+滚轮调节透明度 ===
    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let da_c = da.clone();
        let sync_bar = sync_ann_bar_pos.clone();
        da.connect_scroll_event(move |_, ev| {
            let ctrl = ev.state().contains(gdk::ModifierType::CONTROL_MASK);
            let dir = match ev.direction() {
                gdk::ScrollDirection::Up => 1.0,
                gdk::ScrollDirection::Down => -1.0,
                gdk::ScrollDirection::Smooth => {
                    let (_, dy) = ev.delta();
                    if dy < 0.0 {
                        1.0
                    } else if dy > 0.0 {
                        -1.0
                    } else {
                        0.0
                    }
                }
                _ => 0.0,
            };
            if dir == 0.0 {
                return glib::Propagation::Proceed;
            }

            if ctrl {
                let opacity = {
                    let mut st = st_c.borrow_mut();
                    st.opacity = (st.opacity + dir * 0.08).clamp(0.20, 1.0);
                    st.hud_msg = Some((
                        format!("不透明度 {}%", (st.opacity * 100.0).round() as i32),
                        Instant::now(),
                    ));
                    st.opacity
                };
                win_c.set_opacity(opacity);
            } else {
                let (nw, nh) = {
                    let mut st = st_c.borrow_mut();
                    let factor = if dir > 0.0 { 1.1 } else { 1.0 / 1.1 };
                    st.zoom = (st.zoom * factor).clamp(0.20, 5.0);
                    st.hud_msg = Some((
                        format!("{}%", (st.zoom * 100.0).round() as i32),
                        Instant::now(),
                    ));
                    st.current_logical_size()
                };
                win_c.resize(nw, nh);
                sync_bar();
            }
            da_c.queue_draw();
            glib::Propagation::Stop
        });
    }

    // === 右键菜单构建 ===
    let show_context_menu = {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let da_c = da.clone();
        let apply_pt = apply_passthrough.clone();
        let sync_bar = sync_ann_bar_pos.clone();
        let quit_c = cleanup_and_quit.clone();
        move |ev: &gdk::EventButton| {
            let menu = gtk::Menu::new();
            let (is_ann, is_sticky) = {
                let st = st_c.borrow();
                (st.annotate_mode, st.sticky_workspaces)
            };

            let m_copy = gtk::MenuItem::with_label("复制图像 (含标注)");
            {
                let st_c = Rc::clone(&st_c);
                m_copy.connect_activate(move |_| {
                    let img = st_c.borrow().baked_image();
                    copy_image_to_clipboard(&img);
                });
            }
            menu.append(&m_copy);

            let m_save = gtk::MenuItem::with_label("另存为 PNG...");
            {
                let st_c = Rc::clone(&st_c);
                let win_c = win_c.clone();
                m_save.connect_activate(move |_| {
                    let (img, cfg) = {
                        let st = st_c.borrow();
                        (st.baked_image(), st.cfg.clone())
                    };
                    let _ = save_image_with_dialog(Some(&win_c), &img, &cfg);
                });
            }
            menu.append(&m_save);

            menu.append(&gtk::SeparatorMenuItem::new());

            let m_ann = gtk::MenuItem::with_label(if is_ann {
                "退出二次标注模式"
            } else {
                "开启二次标注模式"
            });
            {
                let st_c = Rc::clone(&st_c);
                let sync_c = sync_bar.clone();
                let da_c = da_c.clone();
                m_ann.connect_activate(move |_| {
                    {
                        let mut st = st_c.borrow_mut();
                        st.annotate_mode = !st.annotate_mode;
                    }
                    sync_c();
                    da_c.queue_draw();
                });
            }
            menu.append(&m_ann);

            let m_pt = gtk::MenuItem::with_label("开启点击穿透（点顶栏托盘恢复）");
            {
                let apply_c = apply_pt.clone();
                m_pt.connect_activate(move |_| apply_c(true));
            }
            menu.append(&m_pt);

            menu.append(&gtk::SeparatorMenuItem::new());

            let m_reset = gtk::MenuItem::with_label("重置 100% 大小与透明度");
            {
                let st_c = Rc::clone(&st_c);
                let win_c = win_c.clone();
                let da_c = da_c.clone();
                let sync_c = sync_bar.clone();
                m_reset.connect_activate(move |_| {
                    let (nw, nh) = {
                        let mut st = st_c.borrow_mut();
                        st.zoom = 1.0;
                        st.opacity = 1.0;
                        st.hud_msg = Some(("100%".into(), Instant::now()));
                        st.current_logical_size()
                    };
                    win_c.set_opacity(1.0);
                    win_c.resize(nw, nh);
                    sync_c();
                    da_c.queue_draw();
                });
            }
            menu.append(&m_reset);

            let m_rot = gtk::MenuItem::with_label("顺时针旋转 90°");
            {
                let st_c = Rc::clone(&st_c);
                let win_c = win_c.clone();
                let da_c = da_c.clone();
                let sync_c = sync_bar.clone();
                m_rot.connect_activate(move |_| {
                    let (nw, nh) = {
                        let mut st = st_c.borrow_mut();
                        let baked = st.baked_image();
                        let rotated = baked.rotate_90_cw();
                        if let Some(surf) = bgra_to_surface(&rotated) {
                            st.image = rotated;
                            st.surface = surf;
                            st.annotations = AnnotationStack::default();
                        }
                        st.current_logical_size()
                    };
                    win_c.resize(nw, nh);
                    sync_c();
                    da_c.queue_draw();
                });
            }
            menu.append(&m_rot);

            let m_stick = gtk::CheckMenuItem::with_label("在所有工作区显示");
            m_stick.set_active(is_sticky);
            {
                let st_c = Rc::clone(&st_c);
                let win_c = win_c.clone();
                m_stick.connect_toggled(move |item| {
                    let active = item.is_active();
                    st_c.borrow_mut().sticky_workspaces = active;
                    if active {
                        win_c.stick();
                    } else {
                        win_c.unstick();
                    }
                });
            }
            menu.append(&m_stick);

            menu.append(&gtk::SeparatorMenuItem::new());

            let m_close = gtk::MenuItem::with_label("关闭钉图 (Esc / 双击)");
            {
                let quit_c = quit_c.clone();
                m_close.connect_activate(move |_| quit_c());
            }
            menu.append(&m_close);

            menu.show_all();
            menu.popup_at_pointer(Some(ev));
        }
    };

    // === 鼠标按下/拖拽/松开（普通模式拖拽移动/双击关闭；标注模式在钉图上直接绘制） ===
    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let da_c = da.clone();
        let overlay_c = overlay.clone();
        let text_pos_c = Rc::clone(&text_pos);
        let te_c = text_entry.clone();
        let commit_c = commit_pin_text.clone();
        let show_menu = show_context_menu.clone();
        let quit_c = cleanup_and_quit.clone();

        da.connect_button_press_event(move |da, ev| {
            let btn = ev.button();
            if btn == 3 {
                show_menu(ev);
                return glib::Propagation::Stop;
            }
            if btn != 1 {
                return glib::Propagation::Proceed;
            }

            if gtk::prelude::WidgetExt::is_visible(&te_c) {
                commit_c();
            }

            let is_ann = st_c.borrow().annotate_mode;
            if !is_ann {
                if ev.event_type() == gdk::EventType::DoubleButtonPress {
                    quit_c();
                    return glib::Propagation::Stop;
                }
                if detect_backend() == SessionBackend::GnomeWayland {
                    // Wayland 原生由合成器驱动窗口拖拽，丝滑跟手且无需绝对坐标权限
                    let (rx, ry) = ev.root();
                    win_c.begin_move_drag(1, rx.round() as i32, ry.round() as i32, ev.time());
                    return glib::Propagation::Stop;
                }
                let (wx, wy) = win_c.position();
                let mut st = st_c.borrow_mut();
                st.dragging_win = true;
                st.drag_start_root = ev.root();
                st.drag_start_pos = (wx, wy);
                return glib::Propagation::Stop;
            }

            // 二次标注模式：将逻辑坐标换算到底图像素坐标
            let alloc = da.allocation();
            let (lx, ly) = ev.position();
            let mut show_text_at = None;
            {
                let mut st = st_c.borrow_mut();
                let ix = lx * (st.image.width as f64 / alloc.width().max(1) as f64);
                let iy = ly * (st.image.height as f64 / alloc.height().max(1) as f64);
                let color = st.color;
                let sw = st.stroke_width_img_px();
                match st.tool {
                    ToolKind::Rect => {
                        st.annotations.active = Some(AnnotationItem::Rect {
                            x1: ix,
                            y1: iy,
                            x2: ix,
                            y2: iy,
                            color,
                            stroke_width: sw,
                        });
                        st.drawing_ann = true;
                    }
                    ToolKind::Ellipse => {
                        st.annotations.active = Some(AnnotationItem::Ellipse {
                            x1: ix,
                            y1: iy,
                            x2: ix,
                            y2: iy,
                            color,
                            stroke_width: sw,
                        });
                        st.drawing_ann = true;
                    }
                    ToolKind::Arrow => {
                        st.annotations.active = Some(AnnotationItem::Arrow {
                            x1: ix,
                            y1: iy,
                            x2: ix,
                            y2: iy,
                            color,
                            stroke_width: sw,
                        });
                        st.drawing_ann = true;
                    }
                    ToolKind::Brush => {
                        st.annotations.active = Some(AnnotationItem::Brush {
                            points: vec![(ix, iy)],
                            color,
                            stroke_width: sw,
                        });
                        st.drawing_ann = true;
                    }
                    ToolKind::Mosaic => {
                        st.annotations.active = Some(AnnotationItem::Mosaic {
                            points: vec![(ix, iy)],
                            brush_radius: sw * 3.0,
                            block_size: (8.0 * st.scale_factor).round() as i32,
                        });
                        st.drawing_ann = true;
                    }
                    ToolKind::Text => {
                        st.pending_text_pos = Some((ix, iy));
                        show_text_at = Some((lx.round() as i32, ly.round() as i32));
                    }
                    ToolKind::None => {}
                }
            }
            if let Some((tx, ty)) = show_text_at {
                *text_pos_c.borrow_mut() = (tx, ty);
                te_c.show();
                overlay_c.queue_resize();
                te_c.grab_focus();
            }
            da_c.queue_draw();
            glib::Propagation::Stop
        });
    }

    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let da_c = da.clone();
        let sync_bar = sync_ann_bar_pos.clone();
        da.connect_motion_notify_event(move |da, ev| {
            let mut moved_win = None;
            {
                let mut st = st_c.borrow_mut();
                if st.dragging_win {
                    let (rx, ry) = ev.root();
                    let nx = st.drag_start_pos.0 + (rx - st.drag_start_root.0).round() as i32;
                    let ny = st.drag_start_pos.1 + (ry - st.drag_start_root.1).round() as i32;
                    moved_win = Some((nx, ny));
                } else if st.drawing_ann {
                    let alloc = da.allocation();
                    let (lx, ly) = ev.position();
                    let ix = lx * (st.image.width as f64 / alloc.width().max(1) as f64);
                    let iy = ly * (st.image.height as f64 / alloc.height().max(1) as f64);
                    if let Some(ref mut item) = st.annotations.active {
                        match item {
                            AnnotationItem::Rect { x2, y2, .. }
                            | AnnotationItem::Ellipse { x2, y2, .. }
                            | AnnotationItem::Arrow { x2, y2, .. } => {
                                *x2 = ix;
                                *y2 = iy;
                            }
                            AnnotationItem::Brush { points, .. }
                            | AnnotationItem::Mosaic { points, .. } => {
                                points.push((ix, iy));
                            }
                            AnnotationItem::Text { .. } => {}
                        }
                    }
                }
            }
            if let Some((nx, ny)) = moved_win {
                win_c.move_(nx, ny);
                sync_bar();
            } else {
                da_c.queue_draw();
            }
            glib::Propagation::Proceed
        });
    }

    {
        let st_c = Rc::clone(&state);
        let da_c = da.clone();
        da.connect_button_release_event(move |_, ev| {
            if ev.button() == 1 {
                let mut st = st_c.borrow_mut();
                st.dragging_win = false;
                if st.drawing_ann {
                    st.annotations.commit_active();
                    st.drawing_ann = false;
                    drop(st);
                    da_c.queue_draw();
                }
            }
            glib::Propagation::Proceed
        });
    }

    // 键盘事件：Esc / Ctrl+C / Ctrl+Z / Ctrl+S
    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let da_c = da.clone();
        let te_c = text_entry.clone();
        let sync_bar = sync_ann_bar_pos.clone();
        let quit_c = cleanup_and_quit.clone();
        window.connect_key_press_event(move |_, ev| {
            let key = ev.keyval();
            let ctrl = ev.state().contains(gdk::ModifierType::CONTROL_MASK);
            let shift = ev.state().contains(gdk::ModifierType::SHIFT_MASK);

            if gtk::prelude::WidgetExt::is_visible(&te_c) {
                if key == gdk::keys::constants::Escape {
                    st_c.borrow_mut().pending_text_pos = None;
                    te_c.set_text("");
                    te_c.hide();
                    da_c.grab_focus();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }

            if key == gdk::keys::constants::Escape {
                let is_ann = st_c.borrow().annotate_mode;
                if is_ann {
                    st_c.borrow_mut().annotate_mode = false;
                    sync_bar();
                    da_c.queue_draw();
                } else {
                    quit_c();
                }
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::keys::constants::c || key == gdk::keys::constants::C) {
                let img = st_c.borrow().baked_image();
                copy_image_to_clipboard(&img);
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::keys::constants::s || key == gdk::keys::constants::S) {
                let (img, cfg) = {
                    let st = st_c.borrow();
                    (st.baked_image(), st.cfg.clone())
                };
                let _ = save_image_with_dialog(Some(&win_c), &img, &cfg);
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::keys::constants::z || key == gdk::keys::constants::Z) {
                if shift {
                    st_c.borrow_mut().annotations.redo();
                } else {
                    st_c.borrow_mut().annotations.undo();
                }
                da_c.queue_draw();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }

    {
        let quit_c = cleanup_and_quit.clone();
        window.connect_delete_event(move |_, _| {
            quit_c();
            glib::Propagation::Proceed
        });
    }

    window.show_all();
    text_entry.hide();
    true
}
