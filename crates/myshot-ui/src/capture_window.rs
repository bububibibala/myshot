use crate::annotation::{
    bake_annotations, draw_annotations_with_offset, AnnotationItem, AnnotationStack, RgbaColor,
    ToolKind, PRESET_COLORS,
};
use crate::ui_helpers::{
    apply_export_scaling, bgra_to_surface, copy_image_to_clipboard, copy_text_to_clipboard,
    effective_display_scale, save_image_with_dialog, spawn_pin_process, spawn_scroll_process,
};
use gdk::EventMask;
use gtk::prelude::*;
use myshot_core::backend::{capture_desktop_snapshot, detect_backend, SessionBackend};
use myshot_core::config::AppConfig;
use myshot_core::geometry::{Rect, ResizeHandle};
use myshot_core::image_buf::BgraImage;
use myshot_core::x11_capture::{resolve_smart_target, DesktopSnapshot, SmartTarget};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CapturePhase {
    /// 智能预选态：鼠标移动自动识别窗口或边缘全屏；左键单击锁定，按住拖动转自由选区
    SmartHover,
    /// 按下左键后的待判定态（位移 >= drag_threshold 转 DragSelect，否则松开直接锁定智能选区）
    PendingPress {
        start_x: i32,
        start_y: i32,
        smart_rect: Rect,
    },
    /// 自由拖拽选区中
    DragSelect { start_x: i32, start_y: i32 },
    /// 选区已锁定（可微调边界、使用标注工具、滚动截图、钉图、复制、保存）
    Locked,
}

struct CaptureState {
    cfg: AppConfig,
    snapshot: DesktopSnapshot,
    /// 图像像素 / GTK 逻辑像素 的精确浮点比例（X11 150% 为 2.0，Wayland 150% 为 ~1.5023）
    scale_x: f64,
    scale_y: f64,
    phase: CapturePhase,
    smart_target: SmartTarget,
    selection: Rect,
    mouse_fb: (i32, i32),
    started_at: Instant,
    /// 锁定态拖拽微调手柄
    active_handle: Option<(ResizeHandle, i32, i32, Rect)>,
    /// 标注相关状态
    tool: ToolKind,
    color: RgbaColor,
    stroke_idx: usize, // 0: 细, 1: 中, 2: 粗
    annotations: AnnotationStack,
    drawing_annotation: bool,
    pending_text_pos: Option<(f64, f64)>,
    /// 放大镜复制色号后的短暂提示
    toast_msg: Option<(String, Instant)>,
}

impl CaptureState {
    fn ui_scale(&self) -> f64 {
        ((self.scale_x + self.scale_y) * 0.5).max(0.5)
    }

    fn update_scales_from_alloc(&mut self, alloc_w: i32, alloc_h: i32) {
        if alloc_w > 16 && alloc_h > 16 {
            self.scale_x = self.snapshot.virtual_rect.w as f64 / alloc_w as f64;
            self.scale_y = self.snapshot.virtual_rect.h as f64 / alloc_h as f64;
        }
    }

    fn edge_threshold_fb(&self) -> i32 {
        ((self.cfg.behavior.edge_fullscreen_threshold_logical_px as f64) * self.ui_scale())
            .round() as i32
    }

    fn drag_threshold_fb(&self) -> f64 {
        (self.cfg.behavior.drag_threshold_logical_px as f64) * self.ui_scale()
    }

    fn stroke_width_fb(&self) -> f64 {
        let base = match self.stroke_idx {
            0 => 2.2,
            1 => 4.0,
            _ => 6.8,
        };
        base * self.ui_scale()
    }

    fn text_size_fb(&self) -> f64 {
        let base = match self.stroke_idx {
            0 => 15.0,
            1 => 20.0,
            _ => 28.0,
        };
        base * self.ui_scale()
    }

    fn current_monitor(&self) -> Option<&myshot_core::x11_capture::MonitorInfo> {
        let cx = self.selection.x + (self.selection.w as i32) / 2;
        let cy = self.selection.y + (self.selection.h as i32) / 2;
        self.snapshot
            .monitors
            .iter()
            .find(|m| m.rect.contains(cx, cy))
            .or_else(|| self.snapshot.monitors.first())
    }

    fn refresh_smart_target(&mut self) {
        self.smart_target = resolve_smart_target(
            self.mouse_fb.0,
            self.mouse_fb.1,
            &self.snapshot.monitors,
            &self.snapshot.windows,
            self.edge_threshold_fb(),
        );
    }

    /// 生成最终选中区域的合成图像（含全部矢量标注）
    fn build_final_crop(&self) -> BgraImage {
        let cropped = self.snapshot.image.crop(self.selection);
        bake_annotations(&cropped, &self.annotations)
    }

    fn build_export_image(&self) -> BgraImage {
        let baked = self.build_final_crop();
        apply_export_scaling(baked, &self.cfg, self.current_monitor())
    }
}

pub fn run_capture() -> bool {
    let cfg = AppConfig::load();
    let snapshot = match capture_desktop_snapshot() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[myshot-ui] 抓屏失败: {e}");
            return false;
        }
    };

    let bg_surface = match bgra_to_surface(&snapshot.image) {
        Some(s) => Rc::new(s),
        None => {
            eprintln!("[myshot-ui] 创建 Cairo 底图失败");
            return false;
        }
    };

    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title("MyShot Capture");
    window.set_decorated(false);
    window.set_keep_above(true);
    window.set_skip_taskbar_hint(true);
    window.set_skip_pager_hint(true);
    window.set_app_paintable(true);
    window.set_accept_focus(true);

    if let Some(screen) = gtk::prelude::GtkWindowExt::screen(&window) {
        if let Some(visual) = screen.rgba_visual() {
            window.set_visual(Some(&visual));
        }
    }

    let init_scale = effective_display_scale(&window);

    let logical_w = ((snapshot.virtual_rect.w as f64) / init_scale).round() as i32;
    let logical_h = ((snapshot.virtual_rect.h as f64) / init_scale).round() as i32;
    window.set_default_size(logical_w, logical_h);
    window.move_(0, 0);
    window.fullscreen();

    let edge_fb = ((cfg.behavior.edge_fullscreen_threshold_logical_px as f64) * init_scale)
        .round() as i32;
    let init_ptr = snapshot.pointer;
    let init_smart = resolve_smart_target(
        init_ptr.0,
        init_ptr.1,
        &snapshot.monitors,
        &snapshot.windows,
        edge_fb,
    );
    let init_rect = init_smart.rect();

    let state = Rc::new(RefCell::new(CaptureState {
        cfg,
        snapshot,
        scale_x: init_scale,
        scale_y: init_scale,
        phase: CapturePhase::SmartHover,
        smart_target: init_smart,
        selection: init_rect,
        mouse_fb: init_ptr,
        started_at: Instant::now(),
        active_handle: None,
        tool: ToolKind::None,
        color: PRESET_COLORS[0],
        stroke_idx: 1,
        annotations: AnnotationStack::default(),
        drawing_annotation: false,
        pending_text_pos: None,
        toast_msg: None,
    }));

    let overlay = gtk::Overlay::new();
    let drawing_area = gtk::DrawingArea::new();
    drawing_area.set_size_request(logical_w, logical_h);
    drawing_area.add_events(
        EventMask::POINTER_MOTION_MASK
            | EventMask::BUTTON_PRESS_MASK
            | EventMask::BUTTON_RELEASE_MASK
            | EventMask::KEY_PRESS_MASK,
    );
    drawing_area.set_can_focus(true);

    // 创建 QQ 风格浮动主工具栏 + 二级样式条 + 内联中文文本输入框
    // 直接作为 Overlay 子元素并通过 get-child-position 精确定位，确保 100% 可见且可正常点击
    let toolbar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    toolbar.style_context().add_class("myshot-toolbar");
    toolbar.set_halign(gtk::Align::Start);
    toolbar.set_valign(gtk::Align::Start);

    let subbar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    subbar.style_context().add_class("myshot-subbar");
    subbar.set_halign(gtk::Align::Start);
    subbar.set_valign(gtk::Align::Start);

    let text_entry = gtk::Entry::new();
    text_entry.style_context().add_class("myshot-text-entry");
    text_entry.set_width_chars(14);
    text_entry.set_halign(gtk::Align::Start);
    text_entry.set_valign(gtk::Align::Start);

    #[derive(Default)]
    struct OverlayPos {
        tb: (i32, i32),
        sb: (i32, i32),
        te: (i32, i32),
    }
    let overlay_pos = Rc::new(RefCell::new(OverlayPos::default()));

    overlay.add(&drawing_area);
    overlay.add_overlay(&toolbar);
    overlay.add_overlay(&subbar);
    overlay.add_overlay(&text_entry);
    {
        let pos_c = Rc::clone(&overlay_pos);
        let tb_c = toolbar.clone();
        let sb_c = subbar.clone();
        let te_c = text_entry.clone();
        overlay.connect_get_child_position(move |_, widget| {
            let pos = pos_c.borrow();
            let (_, nat) = widget.preferred_size();
            if widget == tb_c.upcast_ref::<gtk::Widget>() {
                Some(gdk::Rectangle::new(
                    pos.tb.0,
                    pos.tb.1,
                    nat.width.max(10),
                    nat.height.max(10),
                ))
            } else if widget == sb_c.upcast_ref::<gtk::Widget>() {
                Some(gdk::Rectangle::new(
                    pos.sb.0,
                    pos.sb.1,
                    nat.width.max(10),
                    nat.height.max(10),
                ))
            } else if widget == te_c.upcast_ref::<gtk::Widget>() {
                Some(gdk::Rectangle::new(
                    pos.te.0,
                    pos.te.1,
                    nat.width.max(160),
                    nat.height.max(30),
                ))
            } else {
                None
            }
        });
    }
    window.add(&overlay);

    // === 辅助闭包：更新工具栏位置与显隐 ===
    let reposition_toolbars = {
        let state = Rc::clone(&state);
        let overlay_c = overlay.clone();
        let overlay_pos_c = Rc::clone(&overlay_pos);
        let toolbar = toolbar.clone();
        let subbar = subbar.clone();
        move || {
            let st = state.borrow();
            if st.phase != CapturePhase::Locked {
                toolbar.hide();
                subbar.hide();
                return;
            }
            let sx = st.scale_x;
            let sy = st.scale_y;
            let sel_r = (st.selection.right() as f64 / sx).round() as i32;
            let sel_t = (st.selection.y as f64 / sy).round() as i32;
            let sel_b = (st.selection.bottom() as f64 / sy).round() as i32;
            let scr_w = (st.snapshot.virtual_rect.w as f64 / sx).round() as i32;
            let scr_h = (st.snapshot.virtual_rect.h as f64 / sy).round() as i32;

            toolbar.show_all();
            let (_, tb_nat) = toolbar.preferred_size();
            let tb_w = tb_nat.width.max(580);
            let tb_h = tb_nat.height.max(38);

            let tx = (sel_r - tb_w).clamp(12, (scr_w - tb_w - 12).max(12));
            let ty = if sel_b + tb_h + 14 <= scr_h {
                sel_b + 8
            } else if sel_t - tb_h - 14 >= 0 {
                sel_t - tb_h - 8
            } else {
                // 全屏或超大选区：浮在选区底部内侧偏上 20px，确保清晰可见
                (sel_b - tb_h - 20).clamp(12, (scr_h - tb_h - 16).max(12))
            };
            overlay_pos_c.borrow_mut().tb = (tx, ty);

            if st.tool != ToolKind::None {
                subbar.show_all();
                let (_, sb_nat) = subbar.preferred_size();
                let sb_w = sb_nat.width.max(260);
                let sb_h = sb_nat.height.max(32);
                let sx = tx.clamp(12, (scr_w - sb_w - 12).max(12));
                let sy = if ty + tb_h + sb_h + 12 <= scr_h {
                    ty + tb_h + 6
                } else {
                    (ty - sb_h - 6).max(12)
                };
                overlay_pos_c.borrow_mut().sb = (sx, sy);
            } else {
                subbar.hide();
            }
            overlay_c.queue_resize();
        }
    };

    // === 提交内联文本输入 ===
    let commit_text_entry = {
        let state = Rc::clone(&state);
        let text_entry = text_entry.clone();
        let drawing_area = drawing_area.clone();
        move || {
            let mut st = state.borrow_mut();
            if let Some((tx, ty)) = st.pending_text_pos.take() {
                let text = text_entry.text().to_string();
                if !text.trim().is_empty() {
                    let color = st.color;
                    let size = st.text_size_fb();
                    st.annotations.push(AnnotationItem::Text {
                        x: tx,
                        y: ty,
                        text,
                        color,
                        font_size_px: size,
                    });
                }
            }
            text_entry.set_text("");
            text_entry.hide();
            drawing_area.grab_focus();
            drawing_area.queue_draw();
        }
    };

    // === 构建主工具栏按钮 ===
    let tool_buttons: Rc<RefCell<Vec<(ToolKind, gtk::Button)>>> = Rc::new(RefCell::new(Vec::new()));
    let refresh_tool_btn_styles = {
        let state = Rc::clone(&state);
        let tool_buttons = Rc::clone(&tool_buttons);
        move || {
            let cur = state.borrow().tool;
            for (kind, btn) in tool_buttons.borrow().iter() {
                let ctx = btn.style_context();
                if *kind == cur {
                    ctx.add_class("myshot-btn-active");
                } else {
                    ctx.remove_class("myshot-btn-active");
                }
            }
        }
    };

    let tool_defs = [
        (ToolKind::Rect, "▭ 矩形", "矩形标注"),
        (ToolKind::Ellipse, "◯ 椭圆", "椭圆标注"),
        (ToolKind::Arrow, "↗ 箭头", "箭头标注"),
        (ToolKind::Brush, "✎ 画笔", "自由画笔"),
        (ToolKind::Mosaic, "▦ 马赛克", "马赛克"),
        (ToolKind::Text, "T 文字", "文字标注（支持中文）"),
    ];
    for (kind, icon, tip) in tool_defs {
        let btn = gtk::Button::with_label(icon);
        btn.style_context().add_class("myshot-btn");
        btn.set_tooltip_text(Some(tip));
        btn.set_focus_on_click(false);

        let st_c = Rc::clone(&state);
        let refresh_c = refresh_tool_btn_styles.clone();
        let repos_c = reposition_toolbars.clone();
        let commit_txt = commit_text_entry.clone();
        let da_c = drawing_area.clone();
        btn.connect_clicked(move |_| {
            commit_txt();
            {
                let mut st = st_c.borrow_mut();
                st.tool = if st.tool == kind { ToolKind::None } else { kind };
            }
            refresh_c();
            repos_c();
            da_c.queue_draw();
        });
        toolbar.pack_start(&btn, false, false, 0);
        tool_buttons.borrow_mut().push((kind, btn));
    }

    // 撤销 / 重做
    let add_sep = |bar: &gtk::Box| {
        let sep = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sep.style_context().add_class("myshot-sep");
        bar.pack_start(&sep, false, false, 2);
    };
    add_sep(&toolbar);

    let btn_undo = gtk::Button::with_label("↶ 撤销");
    btn_undo.style_context().add_class("myshot-btn");
    btn_undo.set_tooltip_text(Some("撤销 (Ctrl+Z)"));
    btn_undo.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let da_c = drawing_area.clone();
        btn_undo.connect_clicked(move |_| {
            st_c.borrow_mut().annotations.undo();
            da_c.queue_draw();
        });
    }
    toolbar.pack_start(&btn_undo, false, false, 0);

    let btn_redo = gtk::Button::with_label("↷ 重做");
    btn_redo.style_context().add_class("myshot-btn");
    btn_redo.set_tooltip_text(Some("重做 (Ctrl+Shift+Z)"));
    btn_redo.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let da_c = drawing_area.clone();
        btn_redo.connect_clicked(move |_| {
            st_c.borrow_mut().annotations.redo();
            da_c.queue_draw();
        });
    }
    toolbar.pack_start(&btn_redo, false, false, 0);

    add_sep(&toolbar);

    // 滚动截图
    let btn_scroll = gtk::Button::with_label("⇩ 滚动截图");
    btn_scroll.style_context().add_class("myshot-btn");
    btn_scroll.set_tooltip_text(Some("进入手动纵向滚动截图"));
    btn_scroll.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        btn_scroll.connect_clicked(move |_| {
            let (sel, vr) = {
                let st = st_c.borrow();
                (st.selection, st.snapshot.virtual_rect)
            };
            win_c.hide();
            // 立刻处理完隐藏与撤窗事件，避免遮罩蓝框残留到滚动截图首帧
            while gtk::events_pending() {
                gtk::main_iteration();
            }
            spawn_scroll_process(sel, vr.w, vr.h);
            gtk::main_quit();
        });
    }
    toolbar.pack_start(&btn_scroll, false, false, 0);

    // 钉在桌面最上层
    let btn_pin = gtk::Button::with_label("📌 钉在桌面");
    btn_pin.style_context().add_class("myshot-btn");
    btn_pin.set_tooltip_text(Some("将截图原地钉在桌面最上层"));
    btn_pin.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let commit_txt = commit_text_entry.clone();
        btn_pin.connect_clicked(move |_| {
            commit_txt();
            let (img, lx, ly) = {
                let st = st_c.borrow();
                (
                    st.build_final_crop(),
                    (st.selection.x as f64 / st.scale_x).round() as i32,
                    (st.selection.y as f64 / st.scale_y).round() as i32,
                )
            };
            win_c.hide();
            spawn_pin_process(&img, Some(lx), Some(ly));
            gtk::main_quit();
        });
    }
    toolbar.pack_start(&btn_pin, false, false, 0);

    // 另存为
    let btn_save = gtk::Button::with_label("💾 保存");
    btn_save.style_context().add_class("myshot-btn");
    btn_save.set_tooltip_text(Some("保存为 PNG 文件 (Ctrl+S)"));
    btn_save.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let commit_txt = commit_text_entry.clone();
        btn_save.connect_clicked(move |_| {
            commit_txt();
            let (img, cfg) = {
                let st = st_c.borrow();
                (st.build_export_image(), st.cfg.clone())
            };
            if save_image_with_dialog(Some(&win_c), &img, &cfg).is_some() {
                copy_image_to_clipboard(&img);
                win_c.close();
                gtk::main_quit();
            }
        });
    }
    toolbar.pack_start(&btn_save, false, false, 0);

    // 取消
    let btn_cancel = gtk::Button::with_label("✕ 取消");
    btn_cancel.style_context().add_class("myshot-btn");
    btn_cancel.style_context().add_class("myshot-btn-danger");
    btn_cancel.set_tooltip_text(Some("退出截图 (Esc)"));
    btn_cancel.set_focus_on_click(false);
    {
        let win_c = window.clone();
        btn_cancel.connect_clicked(move |_| {
            win_c.close();
            gtk::main_quit();
        });
    }
    toolbar.pack_start(&btn_cancel, false, false, 0);

    // 完成并复制
    let btn_ok = gtk::Button::with_label("✓ 确定");
    btn_ok.style_context().add_class("myshot-btn-primary");
    btn_ok.set_tooltip_text(Some("确定并复制到剪贴板 (Enter / 双击)"));
    btn_ok.set_focus_on_click(false);
    {
        let st_c = Rc::clone(&state);
        let win_c = window.clone();
        let commit_txt = commit_text_entry.clone();
        btn_ok.connect_clicked(move |_| {
            commit_txt();
            let img = st_c.borrow().build_export_image();
            copy_image_to_clipboard(&img);
            win_c.close();
            gtk::main_quit();
        });
    }
    toolbar.pack_start(&btn_ok, false, false, 0);

    // === 二级样式子栏（粗细 + 8 预设色） ===
    let stroke_buttons: Rc<RefCell<Vec<(usize, gtk::Button)>>> = Rc::new(RefCell::new(Vec::new()));
    let refresh_stroke_styles = {
        let st_c = Rc::clone(&state);
        let sbs = Rc::clone(&stroke_buttons);
        move || {
            let cur = st_c.borrow().stroke_idx;
            for (i, b) in sbs.borrow().iter() {
                if *i == cur {
                    b.style_context().add_class("myshot-btn-active");
                } else {
                    b.style_context().remove_class("myshot-btn-active");
                }
            }
        }
    };
    for (idx, lbl) in [(0usize, "细"), (1, "中"), (2, "粗")] {
        let b = gtk::Button::with_label(lbl);
        b.style_context().add_class("myshot-btn");
        b.set_focus_on_click(false);
        let st_c = Rc::clone(&state);
        let rf = refresh_stroke_styles.clone();
        b.connect_clicked(move |_| {
            st_c.borrow_mut().stroke_idx = idx;
            rf();
        });
        subbar.pack_start(&b, false, false, 0);
        stroke_buttons.borrow_mut().push((idx, b));
    }
    refresh_stroke_styles();
    add_sep(&subbar);

    for color in PRESET_COLORS {
        let btn = gtk::Button::with_label("●");
        btn.style_context().add_class("myshot-btn");
        btn.set_focus_on_click(false);
        let hex = color.to_css_hex();
        let css = gtk::CssProvider::new();
        let _ = css.load_from_data(format!("button {{ color: {hex}; font-size: 16px; padding: 1px 4px; }}").as_bytes());
        btn.style_context().add_provider(&css, gtk::STYLE_PROVIDER_PRIORITY_USER);
        let st_c = Rc::clone(&state);
        let te_c = text_entry.clone();
        btn.connect_clicked(move |_| {
            st_c.borrow_mut().color = color;
            let p = gtk::CssProvider::new();
            let _ = p.load_from_data(format!("entry {{ color: {}; }}", color.to_css_hex()).as_bytes());
            te_c.style_context().add_provider(&p, gtk::STYLE_PROVIDER_PRIORITY_USER);
        });
        subbar.pack_start(&btn, false, false, 0);
    }

    // 文字框按回车立即提交
    {
        let commit_txt = commit_text_entry.clone();
        text_entry.connect_activate(move |_| {
            commit_txt();
        });
    }

    // === 预渲染 1:1 窗口物理后备缓冲对齐底图缓存（彻底消除每帧鼠标移动时的 CPU 缩放卷积卡顿） ===
    struct CachedBg {
        alloc_w: i32,
        alloc_h: i32,
        gdk_scale: i32,
        surface: cairo::ImageSurface,
    }
    let cached_bg: Rc<RefCell<Option<CachedBg>>> = Rc::new(RefCell::new(None));

    // === 绘制核心（1:1 预缓存底图零开销直贴 + 零拷贝矢量标注，满帧流畅） ===
    {
        let state = Rc::clone(&state);
        let bg_surface = Rc::clone(&bg_surface);
        let cached_bg = Rc::clone(&cached_bg);
        drawing_area.connect_draw(move |da, cr| {
            let alloc = da.allocation();
            let aw = alloc.width().max(1);
            let ah = alloc.height().max(1);
            let gdk_scale = da.scale_factor().max(1);
            {
                let mut st_mut = state.borrow_mut();
                st_mut.update_scales_from_alloc(aw, ah);
            }
            let st = state.borrow();
            let sx = st.scale_x;
            let sy = st.scale_y;
            let sf = st.ui_scale();
            let vw = st.snapshot.virtual_rect.w as f64;
            let vh = st.snapshot.virtual_rect.h as f64;

            // 1. 懒生成并复用与窗口物理缓冲 1:1 像素对齐的预缩放底图（仅首帧或窗口尺寸变化时生成一次）
            {
                let mut cache_guard = cached_bg.borrow_mut();
                let need_rebuild = cache_guard.as_ref().map_or(true, |c| {
                    c.alloc_w != aw || c.alloc_h != ah || c.gdk_scale != gdk_scale
                });
                if need_rebuild {
                    let target_w = aw * gdk_scale;
                    let target_h = ah * gdk_scale;
                    if let Ok(surf) =
                        cairo::ImageSurface::create(cairo::Format::ARgb32, target_w, target_h)
                    {
                        if let Ok(tmp_cr) = cairo::Context::new(&surf) {
                            tmp_cr.scale(target_w as f64 / vw, target_h as f64 / vh);
                            let _ = tmp_cr.set_source_surface(&*bg_surface, 0.0, 0.0);
                            tmp_cr.source().set_filter(cairo::Filter::Bilinear);
                            let _ = tmp_cr.paint();
                        }
                        surf.set_device_scale(gdk_scale as f64, gdk_scale as f64);
                        *cache_guard = Some(CachedBg {
                            alloc_w: aw,
                            alloc_h: ah,
                            gdk_scale,
                            surface: surf,
                        });
                    }
                }
                if let Some(ref c) = *cache_guard {
                    // 纯 1:1 memcpy 级直贴，零 CPU 重采样开销
                    let _ = cr.set_source_surface(&c.surface, 0.0, 0.0);
                    cr.source().set_filter(cairo::Filter::Fast);
                    let _ = cr.paint();
                } else {
                    let _ = cr.save();
                    cr.scale(1.0 / sx, 1.0 / sy);
                    let _ = cr.set_source_surface(&*bg_surface, 0.0, 0.0);
                    cr.source().set_filter(cairo::Filter::Fast);
                    let _ = cr.paint();
                    let _ = cr.restore();
                }
            }

            // 2. 切换到截图像素坐标空间绘制所有轻量矢量覆盖层
            let _ = cr.save();
            cr.scale(1.0 / sx, 1.0 / sy);

            let active_rect = match st.phase {
                CapturePhase::SmartHover => st.smart_target.rect(),
                CapturePhase::PendingPress { smart_rect, .. } => smart_rect,
                CapturePhase::DragSelect { .. } | CapturePhase::Locked => st.selection,
            };

            let is_fullscreen_smart = matches!(st.phase, CapturePhase::SmartHover)
                && matches!(st.smart_target, SmartTarget::FullScreen { .. });

            // 全屏暗色遮罩，挖空当前选区（100% 原亮度透出）
            let _ = cr.save();
            cr.set_fill_rule(cairo::FillRule::EvenOdd);
            cr.rectangle(0.0, 0.0, vw, vh);
            cr.rectangle(
                active_rect.x as f64,
                active_rect.y as f64,
                active_rect.w as f64,
                active_rect.h as f64,
            );
            cr.set_source_rgba(0.04, 0.06, 0.10, 0.48);
            let _ = cr.fill();
            let _ = cr.restore();

            // 3. 在锁定选区内零拷贝绘制矢量标注
            if st.phase == CapturePhase::Locked && !st.annotations.is_empty() {
                let _ = cr.save();
                cr.rectangle(
                    active_rect.x as f64,
                    active_rect.y as f64,
                    active_rect.w as f64,
                    active_rect.h as f64,
                );
                cr.clip();
                cr.translate(active_rect.x as f64, active_rect.y as f64);
                draw_annotations_with_offset(
                    cr,
                    &st.snapshot.image,
                    active_rect.x,
                    active_rect.y,
                    &st.annotations,
                );
                let _ = cr.restore();
            }

            // 4. 触发脉冲动画系数（前 trigger_flash_ms 毫秒内醒目脉冲，强化“已触发”特征）
            let flash_ms = st.cfg.behavior.trigger_flash_ms.max(1) as f64;
            let elapsed_ms = st.started_at.elapsed().as_secs_f64() * 1000.0;
            let flash_t = (1.0 - (elapsed_ms / flash_ms)).clamp(0.0, 1.0);

            // 5. 高对比度高亮边框（全屏态四边荧光描边 + 窗口/自由态青蓝高亮框）
            let rx = active_rect.x as f64;
            let ry = active_rect.y as f64;
            let rw = active_rect.w as f64;
            let rh = active_rect.h as f64;

            if is_fullscreen_smart {
                // 全屏态：屏幕四周醒目双层荧光内边框，即使全屏提亮也一眼可知处于截图态
                let outer_w = (5.0 + 4.0 * flash_t) * sf;
                cr.set_source_rgba(0.0, 0.80, 1.0, 0.35 + 0.45 * flash_t);
                cr.set_line_width(outer_w * 2.0);
                cr.rectangle(rx + outer_w, ry + outer_w, rw - outer_w * 2.0, rh - outer_w * 2.0);
                let _ = cr.stroke();

                cr.set_source_rgba(0.0, 0.88, 1.0, 0.98);
                cr.set_line_width(3.0 * sf);
                cr.rectangle(rx + 2.0 * sf, ry + 2.0 * sf, rw - 4.0 * sf, rh - 4.0 * sf);
                let _ = cr.stroke();

                // 顶部居中醒目横幅标识
                let banner_text = if detect_backend() == SessionBackend::GnomeWayland
                    && st.snapshot.windows.is_empty()
                {
                    format!(
                        "● 全屏截屏 · {}×{}  |  单击全屏 · 拖动自由框选（托盘设置安装 GNOME 扩展可解锁自动识窗）",
                        active_rect.w, active_rect.h
                    )
                } else {
                    format!(
                        "● 全屏截屏模式 · {}×{}  |  单击锁定 · 拖动自由框选 · Esc取消",
                        active_rect.w, active_rect.h
                    )
                };
                draw_pill_badge(
                    cr,
                    rx + rw * 0.5,
                    ry + 28.0 * sf,
                    &banner_text,
                    sf,
                    (0.0, 0.52, 0.86, 0.92),
                    true,
                );
            } else {
                // 窗口 / 自由选区高亮外发光 + 实线青蓝边框
                if flash_t > 0.01 || st.phase == CapturePhase::SmartHover {
                    cr.set_source_rgba(0.0, 0.75, 1.0, 0.25 + 0.45 * flash_t);
                    cr.set_line_width((6.0 + 6.0 * flash_t) * sf);
                    cr.rectangle(rx, ry, rw, rh);
                    let _ = cr.stroke();
                }

                cr.set_source_rgba(0.0, 0.72, 1.0, 1.0);
                cr.set_line_width(2.2 * sf);
                cr.rectangle(rx, ry, rw, rh);
                let _ = cr.stroke();

                // 智能窗口态绘制四角 L 型加粗角标
                if st.phase == CapturePhase::SmartHover {
                    let cl = (16.0 * sf).min(rw * 0.25).min(rh * 0.25);
                    cr.set_source_rgba(0.25, 0.92, 1.0, 1.0);
                    cr.set_line_width(4.0 * sf);
                    let corners = [
                        ((rx, ry + cl), (rx, ry), (rx + cl, ry)),
                        ((rx + rw - cl, ry), (rx + rw, ry), (rx + rw, ry + cl)),
                        ((rx, ry + rh - cl), (rx, ry + rh), (rx + cl, ry + rh)),
                        (
                            (rx + rw - cl, ry + rh),
                            (rx + rw, ry + rh),
                            (rx + rw, ry + rh - cl),
                        ),
                    ];
                    for (p0, p1, p2) in corners {
                        cr.move_to(p0.0, p0.1);
                        cr.line_to(p1.0, p1.1);
                        cr.line_to(p2.0, p2.1);
                        let _ = cr.stroke();
                    }
                }
            }

            // 6. 锁定态绘制 8 个白色微调手柄
            if st.phase == CapturePhase::Locked && st.tool == ToolKind::None {
                let hs = 4.5 * sf;
                let pts = [
                    (rx, ry),
                    (rx + rw * 0.5, ry),
                    (rx + rw, ry),
                    (rx + rw, ry + rh * 0.5),
                    (rx + rw, ry + rh),
                    (rx + rw * 0.5, ry + rh),
                    (rx, ry + rh),
                    (rx, ry + rh * 0.5),
                ];
                for (hx, hy) in pts {
                    cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
                    cr.rectangle(hx - hs, hy - hs, hs * 2.0, hs * 2.0);
                    let _ = cr.fill_preserve();
                    cr.set_source_rgba(0.0, 0.65, 1.0, 1.0);
                    cr.set_line_width(1.5 * sf);
                    let _ = cr.stroke();
                }
            }

            // 7. 选区左上角尺寸/模式胶囊标签
            if !is_fullscreen_smart {
                let badge = match st.phase {
                    CapturePhase::SmartHover => st.smart_target.label(),
                    _ => format!("{} × {}", active_rect.w, active_rect.h),
                };
                let by = if ry - 26.0 * sf > 6.0 * sf {
                    ry - 16.0 * sf
                } else {
                    ry + 18.0 * sf
                };
                draw_pill_badge(
                    cr,
                    (rx + 6.0 * sf).min(vw - 260.0 * sf),
                    by,
                    &badge,
                    sf,
                    (0.09, 0.11, 0.15, 0.88),
                    false,
                );
            }

            // 8. 预选态 / 自由拖拽态：绘制全局细十字参考线 + QQ 风格放大镜与取色器 HUD
            if matches!(
                st.phase,
                CapturePhase::SmartHover
                    | CapturePhase::PendingPress { .. }
                    | CapturePhase::DragSelect { .. }
            ) {
                let mx = st.mouse_fb.0 as f64;
                let my = st.mouse_fb.1 as f64;

                // 细虚线全局十字线
                let _ = cr.save();
                cr.set_source_rgba(0.35, 0.90, 1.0, 0.65);
                cr.set_line_width(1.0 * sf);
                cr.set_dash(&[4.0 * sf, 4.0 * sf], 0.0);
                cr.move_to(0.0, my);
                cr.line_to(vw, my);
                cr.move_to(mx, 0.0);
                cr.line_to(mx, vh);
                let _ = cr.stroke();
                let _ = cr.restore();

                if st.cfg.behavior.show_magnifier {
                    draw_magnifier_hud(cr, &st, sf, vw, vh);
                }
            }

            // 9. 短暂 Toast 提示（例如复制色号成功）
            if let Some((ref msg, when)) = st.toast_msg {
                if when.elapsed().as_millis() < 1200 {
                    draw_pill_badge(
                        cr,
                        vw * 0.5,
                        vh - 56.0 * sf,
                        msg,
                        sf,
                        (0.10, 0.55, 0.25, 0.92),
                        true,
                    );
                }
            }

            let _ = cr.restore();
            glib::Propagation::Proceed
        });
    }

    // 触发脉冲动画定时器（仅在前 300ms 刷新，结束后自动销毁，零持续 CPU 占用）
    {
        let da_c = drawing_area.clone();
        let st_c = Rc::clone(&state);
        glib::timeout_add_local(std::time::Duration::from_millis(16), move || {
            let elapsed = st_c.borrow().started_at.elapsed().as_millis();
            da_c.queue_draw();
            if elapsed < 320 {
                glib::ControlFlow::Continue
            } else {
                glib::ControlFlow::Break
            }
        });
    }

    // === 鼠标移动事件 ===
    {
        let state = Rc::clone(&state);
        let da_c = drawing_area.clone();
        let repos = reposition_toolbars.clone();
        drawing_area.connect_motion_notify_event(move |da, ev| {
            let alloc = da.allocation();
            let (lx, ly) = ev.position();

            let mut need_repos = false;
            {
                let mut st = state.borrow_mut();
                st.update_scales_from_alloc(alloc.width(), alloc.height());
                let sx = st.scale_x;
                let sy = st.scale_y;
                let sf = st.ui_scale();
                let fx = (lx * sx).round() as i32;
                let fy = (ly * sy).round() as i32;
                st.mouse_fb = (fx, fy);

                match st.phase {
                    CapturePhase::SmartHover => {
                        st.refresh_smart_target();
                    }
                    CapturePhase::PendingPress { start_x, start_y, .. } => {
                        let dist = ((fx - start_x) as f64).hypot((fy - start_y) as f64);
                        if dist >= st.drag_threshold_fb() {
                            st.phase = CapturePhase::DragSelect { start_x, start_y };
                            st.selection = Rect::from_points(start_x, start_y, fx, fy);
                        }
                    }
                    CapturePhase::DragSelect { start_x, start_y } => {
                        let shift = ev.state().contains(gdk::ModifierType::SHIFT_MASK);
                        let (tx, ty) = if shift {
                            let dx = fx - start_x;
                            let dy = fy - start_y;
                            let side = dx.abs().max(dy.abs());
                            (start_x + side * dx.signum(), start_y + side * dy.signum())
                        } else {
                            (fx, fy)
                        };
                        st.selection = Rect::from_points(start_x, start_y, tx, ty)
                            .intersect(&st.snapshot.virtual_rect)
                            .unwrap_or(st.selection);
                    }
                    CapturePhase::Locked => {
                        if let Some((handle, ox, oy, orig_rect)) = st.active_handle {
                            let bounds = st.snapshot.virtual_rect;
                            st.selection = orig_rect.apply_handle_drag(
                                handle,
                                fx - ox,
                                fy - oy,
                                &bounds,
                                (16.0 * sf) as i32,
                            );
                            need_repos = true;
                        } else if st.drawing_annotation {
                            let rx = (fx - st.selection.x) as f64;
                            let ry = (fy - st.selection.y) as f64;
                            let shift = ev.state().contains(gdk::ModifierType::SHIFT_MASK);
                            if let Some(ref mut item) = st.annotations.active {
                                match item {
                                    AnnotationItem::Rect { x1, y1, x2, y2, .. }
                                    | AnnotationItem::Ellipse { x1, y1, x2, y2, .. } => {
                                        if shift {
                                            let dx = rx - *x1;
                                            let dy = ry - *y1;
                                            let s = dx.abs().max(dy.abs());
                                            *x2 = *x1 + s * dx.signum();
                                            *y2 = *y1 + s * dy.signum();
                                        } else {
                                            *x2 = rx;
                                            *y2 = ry;
                                        }
                                    }
                                    AnnotationItem::Arrow { x2, y2, .. } => {
                                        *x2 = rx;
                                        *y2 = ry;
                                    }
                                    AnnotationItem::Brush { points, .. }
                                    | AnnotationItem::Mosaic { points, .. } => {
                                        points.push((rx, ry));
                                    }
                                    AnnotationItem::Text { .. } => {}
                                }
                            }
                        }
                    }
                }
            }

            if need_repos {
                repos();
            }
            da_c.queue_draw();
            glib::Propagation::Proceed
        });
    }

    // === 鼠标按下事件 ===
    {
        let state = Rc::clone(&state);
        let da_c = drawing_area.clone();
        let win_c = window.clone();
        let overlay_c = overlay.clone();
        let overlay_pos_c = Rc::clone(&overlay_pos);
        let text_entry_c = text_entry.clone();
        let repos = reposition_toolbars.clone();
        let refresh_tools = refresh_tool_btn_styles.clone();
        let commit_txt = commit_text_entry.clone();

        drawing_area.connect_button_press_event(move |da, ev| {
            let alloc = da.allocation();
            let (lx, ly) = ev.position();
            let (fx, fy, sf) = {
                let mut st = state.borrow_mut();
                st.update_scales_from_alloc(alloc.width(), alloc.height());
                let fx = (lx * st.scale_x).round() as i32;
                let fy = (ly * st.scale_y).round() as i32;
                (fx, fy, st.ui_scale())
            };
            let btn = ev.button();

            // 右键：锁定态回退至智能预选态；预选态直接退出截图（经典 QQ 体验）
            if btn == 3 {
                commit_txt();
                let mut exit_now = false;
                {
                    let mut st = state.borrow_mut();
                    match st.phase {
                        CapturePhase::Locked => {
                            st.phase = CapturePhase::SmartHover;
                            st.tool = ToolKind::None;
                            st.annotations = AnnotationStack::default();
                            st.active_handle = None;
                            st.drawing_annotation = false;
                            st.refresh_smart_target();
                        }
                        _ => exit_now = true,
                    }
                }
                if exit_now {
                    win_c.close();
                    gtk::main_quit();
                } else {
                    refresh_tools();
                    repos();
                    da_c.queue_draw();
                }
                return glib::Propagation::Stop;
            }

            if btn != 1 {
                return glib::Propagation::Proceed;
            }

            // 双击选区内部（非标注模式）直接复制完成退出
            if ev.event_type() == gdk::EventType::DoubleButtonPress {
                let should_copy = {
                    let st = state.borrow();
                    st.phase == CapturePhase::Locked
                        && st.tool == ToolKind::None
                        && st.selection.contains(fx, fy)
                };
                if should_copy {
                    commit_txt();
                    let img = state.borrow().build_export_image();
                    copy_image_to_clipboard(&img);
                    win_c.close();
                    gtk::main_quit();
                    return glib::Propagation::Stop;
                }
            }

            // 若有正在输入的文字框，点击外部先提交文字
            if gtk::prelude::WidgetExt::is_visible(&text_entry_c) {
                commit_txt();
            }

            let mut show_text_at: Option<(i32, i32)> = None;
            {
                let mut st = state.borrow_mut();
                st.mouse_fb = (fx, fy);

                match st.phase {
                    CapturePhase::SmartHover => {
                        let smart_rect = st.smart_target.rect();
                        st.phase = CapturePhase::PendingPress {
                            start_x: fx,
                            start_y: fy,
                            smart_rect,
                        };
                    }
                    CapturePhase::Locked => {
                        if st.tool == ToolKind::None {
                            let hit_r = (8.0 * sf).round() as i32;
                            if let Some(handle) = st.selection.hit_test_handle(fx, fy, hit_r) {
                                let orig = st.selection;
                                st.active_handle = Some((handle, fx, fy, orig));
                            }
                        } else if st.selection.contains(fx, fy) {
                            let rx = (fx - st.selection.x) as f64;
                            let ry = (fy - st.selection.y) as f64;
                            let color = st.color;
                            let sw = st.stroke_width_fb();

                            match st.tool {
                                ToolKind::Rect => {
                                    st.annotations.active = Some(AnnotationItem::Rect {
                                        x1: rx,
                                        y1: ry,
                                        x2: rx,
                                        y2: ry,
                                        color,
                                        stroke_width: sw,
                                    });
                                    st.drawing_annotation = true;
                                }
                                ToolKind::Ellipse => {
                                    st.annotations.active = Some(AnnotationItem::Ellipse {
                                        x1: rx,
                                        y1: ry,
                                        x2: rx,
                                        y2: ry,
                                        color,
                                        stroke_width: sw,
                                    });
                                    st.drawing_annotation = true;
                                }
                                ToolKind::Arrow => {
                                    st.annotations.active = Some(AnnotationItem::Arrow {
                                        x1: rx,
                                        y1: ry,
                                        x2: rx,
                                        y2: ry,
                                        color,
                                        stroke_width: sw,
                                    });
                                    st.drawing_annotation = true;
                                }
                                ToolKind::Brush => {
                                    st.annotations.active = Some(AnnotationItem::Brush {
                                        points: vec![(rx, ry)],
                                        color,
                                        stroke_width: sw,
                                    });
                                    st.drawing_annotation = true;
                                }
                                ToolKind::Mosaic => {
                                    st.annotations.active = Some(AnnotationItem::Mosaic {
                                        points: vec![(rx, ry)],
                                        brush_radius: sw * 3.0,
                                        block_size: (8.0 * sf).round() as i32,
                                    });
                                    st.drawing_annotation = true;
                                }
                                ToolKind::Text => {
                                    st.pending_text_pos = Some((rx, ry));
                                    show_text_at = Some((lx.round() as i32, ly.round() as i32));
                                }
                                ToolKind::None => {}
                            }
                        }
                    }
                    _ => {}
                }
            }

            if let Some((tx, ty)) = show_text_at {
                overlay_pos_c.borrow_mut().te = (tx, ty);
                text_entry_c.show();
                overlay_c.queue_resize();
                text_entry_c.grab_focus();
            }

            da_c.queue_draw();
            glib::Propagation::Proceed
        });
    }

    // === 鼠标松开事件 ===
    {
        let state = Rc::clone(&state);
        let da_c = drawing_area.clone();
        let repos = reposition_toolbars.clone();
        drawing_area.connect_button_release_event(move |_, ev| {
            if ev.button() != 1 {
                return glib::Propagation::Proceed;
            }
            let mut need_repos = false;
            {
                let mut st = state.borrow_mut();
                match st.phase {
                    CapturePhase::PendingPress { smart_rect, .. } => {
                        // 左键单击（未拖动）：锁定当前智能识别的窗口或全屏并弹出工具栏
                        st.selection = smart_rect;
                        st.phase = CapturePhase::Locked;
                        need_repos = true;
                    }
                    CapturePhase::DragSelect { .. } => {
                        if st.selection.w >= 4 && st.selection.h >= 4 {
                            st.phase = CapturePhase::Locked;
                        } else {
                            st.phase = CapturePhase::SmartHover;
                        }
                        need_repos = true;
                    }
                    CapturePhase::Locked => {
                        st.active_handle = None;
                        if st.drawing_annotation {
                            st.annotations.commit_active();
                            st.drawing_annotation = false;
                        }
                    }
                    _ => {}
                }
            }
            if need_repos {
                repos();
            }
            da_c.queue_draw();
            glib::Propagation::Proceed
        });
    }

    // === 键盘快捷键（Esc / Enter / 方向键1px微调 / C键复制取色 / Ctrl+Z / Ctrl+S） ===
    {
        let state = Rc::clone(&state);
        let da_c = drawing_area.clone();
        let win_c = window.clone();
        let text_entry_c = text_entry.clone();
        let repos = reposition_toolbars.clone();
        let commit_txt = commit_text_entry.clone();

        window.connect_key_press_event(move |_, ev| {
            let key = ev.keyval();
            let mods = ev.state();
            let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);

            // 若正在输入中文文字标注，放行给 GtkEntry（仅 Esc 取消输入）
            if gtk::prelude::WidgetExt::is_visible(&text_entry_c) {
                if key == gdk::keys::constants::Escape {
                    state.borrow_mut().pending_text_pos = None;
                    text_entry_c.set_text("");
                    text_entry_c.hide();
                    da_c.grab_focus();
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }

            if key == gdk::keys::constants::Escape {
                win_c.close();
                gtk::main_quit();
                return glib::Propagation::Stop;
            }

            if key == gdk::keys::constants::Return || key == gdk::keys::constants::KP_Enter {
                commit_txt();
                let mut st = state.borrow_mut();
                if st.phase == CapturePhase::SmartHover {
                    st.selection = st.smart_target.rect();
                    st.phase = CapturePhase::Locked;
                    drop(st);
                    repos();
                    da_c.queue_draw();
                } else {
                    let img = st.build_export_image();
                    drop(st);
                    copy_image_to_clipboard(&img);
                    win_c.close();
                    gtk::main_quit();
                }
                return glib::Propagation::Stop;
            }

            // Ctrl+Z 撤销 / Ctrl+Shift+Z 或 Ctrl+Y 重做
            if ctrl && (key == gdk::keys::constants::z || key == gdk::keys::constants::Z) {
                if shift {
                    state.borrow_mut().annotations.redo();
                } else {
                    state.borrow_mut().annotations.undo();
                }
                da_c.queue_draw();
                return glib::Propagation::Stop;
            }
            if ctrl && (key == gdk::keys::constants::y || key == gdk::keys::constants::Y) {
                state.borrow_mut().annotations.redo();
                da_c.queue_draw();
                return glib::Propagation::Stop;
            }

            // Ctrl+S 另存为
            if ctrl && (key == gdk::keys::constants::s || key == gdk::keys::constants::S) {
                let (img, cfg) = {
                    let st = state.borrow();
                    (st.build_export_image(), st.cfg.clone())
                };
                if save_image_with_dialog(Some(&win_c), &img, &cfg).is_some() {
                    copy_image_to_clipboard(&img);
                    win_c.close();
                    gtk::main_quit();
                }
                return glib::Propagation::Stop;
            }

            // Ctrl+C 复制
            if ctrl && (key == gdk::keys::constants::c || key == gdk::keys::constants::C) {
                let img = state.borrow().build_export_image();
                copy_image_to_clipboard(&img);
                win_c.close();
                gtk::main_quit();
                return glib::Propagation::Stop;
            }

            // 预选态按 C 复制当前放大镜光标像素的 HEX 色号
            if !ctrl && (key == gdk::keys::constants::c || key == gdk::keys::constants::C) {
                let mut st = state.borrow_mut();
                if st.phase == CapturePhase::SmartHover {
                    if let Some((r, g, b)) = st.snapshot.image.pixel_rgb(st.mouse_fb.0, st.mouse_fb.1)
                    {
                        let hex = format!("#{r:02X}{g:02X}{b:02X}");
                        copy_text_to_clipboard(&hex);
                        st.toast_msg = Some((format!("已复制色号 {hex}"), Instant::now()));
                        drop(st);
                        da_c.queue_draw();
                        return glib::Propagation::Stop;
                    }
                }
            }

            // 锁定态方向键 1px 微调选区位置（Shift+方向键 10px 步进）
            let step = if shift { 10 } else { 1 };
            let delta = match key {
                k if k == gdk::keys::constants::Left => Some((-step, 0)),
                k if k == gdk::keys::constants::Right => Some((step, 0)),
                k if k == gdk::keys::constants::Up => Some((0, -step)),
                k if k == gdk::keys::constants::Down => Some((0, step)),
                _ => None,
            };
            if let Some((dx, dy)) = delta {
                let mut moved = false;
                {
                    let mut st = state.borrow_mut();
                    if st.phase == CapturePhase::Locked {
                        let bounds = st.snapshot.virtual_rect;
                        st.selection = st
                            .selection
                            .apply_handle_drag(ResizeHandle::Move, dx, dy, &bounds, 16);
                        moved = true;
                    }
                }
                if moved {
                    repos();
                    da_c.queue_draw();
                    return glib::Propagation::Stop;
                }
            }

            glib::Propagation::Proceed
        });
    }

    window.connect_delete_event(|_, _| {
        gtk::main_quit();
        glib::Propagation::Proceed
    });

    window.show_all();
    toolbar.hide();
    subbar.hide();
    text_entry.hide();
    window.present();
    drawing_area.grab_focus();
    true
}

/// 绘制圆角胶囊文字标签（帧缓冲坐标系）
fn draw_pill_badge(
    cr: &cairo::Context,
    anchor_x: f64,
    center_y: f64,
    text: &str,
    sf: f64,
    bg: (f64, f64, f64, f64),
    centered: bool,
) {
    let layout = pangocairo::functions::create_layout(cr);
    let mut desc = pango::FontDescription::from_string("Sans Bold");
    desc.set_absolute_size(12.5 * sf * pango::SCALE as f64);
    layout.set_font_description(Some(&desc));
    layout.set_text(text);
    let (tw, th) = layout.pixel_size();
    let pad_x = 10.0 * sf;
    let pad_y = 4.5 * sf;
    let bw = tw as f64 + pad_x * 2.0;
    let bh = th as f64 + pad_y * 2.0;
    let bx = if centered { anchor_x - bw * 0.5 } else { anchor_x };
    let by = center_y - bh * 0.5;
    let r = 6.0 * sf;

    let _ = cr.save();
    rounded_rect(cr, bx, by, bw, bh, r);
    cr.set_source_rgba(bg.0, bg.1, bg.2, bg.3);
    let _ = cr.fill();

    cr.set_source_rgba(1.0, 1.0, 1.0, 0.98);
    cr.move_to(bx + pad_x, by + pad_y);
    pangocairo::functions::show_layout(cr, &layout);
    let _ = cr.restore();
}

fn rounded_rect(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w * 0.5).min(h * 0.5);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, std::f64::consts::FRAC_PI_2);
    cr.arc(x + r, y + h - r, r, std::f64::consts::FRAC_PI_2, std::f64::consts::PI);
    cr.arc(x + r, y + r, r, std::f64::consts::PI, 1.5 * std::f64::consts::PI);
    cr.close_path();
}

/// 绘制 QQ 风格实时放大镜 + RGB/HEX 取色器与当前操作提示 HUD
fn draw_magnifier_hud(cr: &cairo::Context, st: &CaptureState, sf: f64, vw: f64, vh: f64) {
    let grid_n = 15i32; // 15x15 采样像素
    let cell = 9.0 * sf;
    let mag_w = grid_n as f64 * cell;
    let mag_h = grid_n as f64 * cell;
    let info_h = 62.0 * sf;
    let box_w = mag_w;
    let box_h = mag_h + info_h;

    let mx = st.mouse_fb.0 as f64;
    let my = st.mouse_fb.1 as f64;
    let offset = 22.0 * sf;

    let bx = if mx + offset + box_w <= vw - 8.0 * sf {
        mx + offset
    } else {
        (mx - offset - box_w).max(8.0 * sf)
    };
    let by = if my + offset + box_h <= vh - 8.0 * sf {
        my + offset
    } else {
        (my - offset - box_h).max(8.0 * sf)
    };

    let _ = cr.save();
    // 卡片底色与外框
    rounded_rect(cr, bx - 2.0 * sf, by - 2.0 * sf, box_w + 4.0 * sf, box_h + 4.0 * sf, 6.0 * sf);
    cr.set_source_rgba(0.08, 0.10, 0.14, 0.94);
    let _ = cr.fill();

    // 绘制 15x15 放大像素格
    let half = grid_n / 2;
    for dy in -half..=half {
        for dx in -half..=half {
            let (r, g, b) = st
                .snapshot
                .image
                .pixel_rgb(st.mouse_fb.0 + dx, st.mouse_fb.1 + dy)
                .unwrap_or((18, 20, 26));
            cr.set_source_rgb(r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
            cr.rectangle(
                bx + (dx + half) as f64 * cell,
                by + (dy + half) as f64 * cell,
                cell,
                cell,
            );
            let _ = cr.fill();
        }
    }

    // 中心十字标尺
    let cx = bx + half as f64 * cell;
    let cy = by + half as f64 * cell;
    cr.set_source_rgba(0.0, 0.85, 1.0, 0.9);
    cr.set_line_width(1.5 * sf);
    cr.rectangle(cx, cy, cell, cell);
    let _ = cr.stroke();

    // 底部信息区：坐标 + RGB/HEX + 快捷提示
    let (pr, pg, pb) = st
        .snapshot
        .image
        .pixel_rgb(st.mouse_fb.0, st.mouse_fb.1)
        .unwrap_or((0, 0, 0));
    let info_text = format!(
        "POS: ({}, {})\nRGB: {},{},{}  #{:02X}{:02X}{:02X}\n按 C 复制色号 · 拖动自由框选",
        st.mouse_fb.0, st.mouse_fb.1, pr, pg, pb, pr, pg, pb
    );
    let layout = pangocairo::functions::create_layout(cr);
    let mut desc = pango::FontDescription::from_string("Monospace");
    desc.set_absolute_size(10.0 * sf * pango::SCALE as f64);
    layout.set_font_description(Some(&desc));
    layout.set_text(&info_text);

    cr.set_source_rgba(0.92, 0.95, 1.0, 0.96);
    cr.move_to(bx + 6.0 * sf, by + mag_h + 6.0 * sf);
    pangocairo::functions::show_layout(cr, &layout);

    // 边框线
    rounded_rect(cr, bx - 2.0 * sf, by - 2.0 * sf, box_w + 4.0 * sf, box_h + 4.0 * sf, 6.0 * sf);
    cr.set_source_rgba(0.0, 0.72, 1.0, 0.85);
    cr.set_line_width(1.5 * sf);
    let _ = cr.stroke();
    let _ = cr.restore();
}
