use gtk::prelude::*;
use myshot_core::backend::{detect_backend, sync_gnome_custom_hotkey, SessionBackend};
use myshot_core::config::{keysym_to_key_name, AppConfig, HotkeySpec};
use myshot_core::gnome_ext::{self, ExtensionStatus};
use myshot_core::ipc::{send_daemon_request, DaemonRequest};
use std::cell::RefCell;
use std::rc::Rc;

pub fn run_settings() -> bool {
    let backend = detect_backend();
    let cfg = Rc::new(RefCell::new(AppConfig::load()));
    let recording = Rc::new(RefCell::new(false));

    let win = gtk::Window::new(gtk::WindowType::Toplevel);
    win.set_title("MyShot 设置与快捷键");
    win.set_default_size(
        500,
        if backend == SessionBackend::GnomeWayland {
            500
        } else {
            390
        },
    );
    win.set_position(gtk::WindowPosition::Center);
    win.set_resizable(false);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
    root.set_margin_top(14);
    root.set_margin_bottom(14);
    root.set_margin_start(18);
    root.set_margin_end(18);

    // 顶部运行后端提示
    let env_lbl = gtk::Label::new(Some(&format!(
        "当前运行会话: {}",
        backend.display_name()
    )));
    env_lbl.set_xalign(0.0);
    root.pack_start(&env_lbl, false, false, 0);

    // === 1. 全局截图快捷键录制区 ===
    let hk_title = if backend == SessionBackend::GnomeWayland {
        "启动截图快捷键（自动同步至 GNOME 系统自定义快捷键）"
    } else {
        "启动截图快捷键（点击按钮后直接按下新组合键）"
    };
    let hk_frame = gtk::Frame::new(Some(hk_title));
    let hk_row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
    hk_row.set_margin_top(10);
    hk_row.set_margin_bottom(10);
    hk_row.set_margin_start(12);
    hk_row.set_margin_end(12);

    let btn_hk_capture = gtk::Button::with_label(&cfg.borrow().hotkeys.capture);
    btn_hk_capture.set_hexpand(true);
    hk_row.pack_start(&gtk::Label::new(Some("启动截图:")), false, false, 0);
    hk_row.pack_start(&btn_hk_capture, true, true, 0);
    hk_frame.add(&hk_row);

    let refresh_hk_label = {
        let cfg_c = Rc::clone(&cfg);
        let rec_c = Rc::clone(&recording);
        let btn_c = btn_hk_capture.clone();
        move || {
            if *rec_c.borrow() {
                btn_c.set_label("请按下组合快捷键... (Esc 取消)");
            } else {
                btn_c.set_label(&cfg_c.borrow().hotkeys.capture);
            }
        }
    };

    {
        let rec_c = Rc::clone(&recording);
        let rf = refresh_hk_label.clone();
        btn_hk_capture.connect_clicked(move |_| {
            *rec_c.borrow_mut() = true;
            rf();
        });
    }

    {
        let cfg_c = Rc::clone(&cfg);
        let rec_c = Rc::clone(&recording);
        let rf = refresh_hk_label.clone();
        win.connect_key_press_event(move |_, ev| {
            if !*rec_c.borrow() {
                return glib::Propagation::Proceed;
            }
            let key = ev.keyval();
            if key == gdk::keys::constants::Escape {
                *rec_c.borrow_mut() = false;
                rf();
                return glib::Propagation::Stop;
            }
            let is_mod_only = matches!(
                key,
                gdk::keys::constants::Control_L
                    | gdk::keys::constants::Control_R
                    | gdk::keys::constants::Alt_L
                    | gdk::keys::constants::Alt_R
                    | gdk::keys::constants::Shift_L
                    | gdk::keys::constants::Shift_R
                    | gdk::keys::constants::Super_L
                    | gdk::keys::constants::Super_R
                    | gdk::keys::constants::Meta_L
                    | gdk::keys::constants::Meta_R
            );
            if is_mod_only {
                return glib::Propagation::Stop;
            }

            let raw_sym = glib::translate::IntoGlib::into_glib(key);
            let norm_sym = if (0x0041..=0x005a).contains(&raw_sym) {
                raw_sym + 32
            } else {
                raw_sym
            };
            let mods = ev.state();
            let spec = HotkeySpec {
                ctrl: mods.contains(gdk::ModifierType::CONTROL_MASK),
                alt: mods.contains(gdk::ModifierType::MOD1_MASK),
                shift: mods.contains(gdk::ModifierType::SHIFT_MASK),
                super_key: mods.contains(gdk::ModifierType::SUPER_MASK)
                    || mods.contains(gdk::ModifierType::MOD4_MASK),
                keysym: norm_sym,
            };
            let key_name = keysym_to_key_name(norm_sym);
            if !key_name.starts_with("0x") {
                let formatted = spec.format_canonical();
                if HotkeySpec::parse(&formatted).is_ok() {
                    cfg_c.borrow_mut().hotkeys.capture = formatted;
                    *rec_c.borrow_mut() = false;
                    rf();
                }
            }
            glib::Propagation::Stop
        });
    }

    // === 2. 智能选区与 HiDPI 导出选项 ===
    let beh_frame = gtk::Frame::new(Some("智能选区与 HiDPI 分数缩放设置"));
    let beh_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    beh_box.set_margin_top(10);
    beh_box.set_margin_bottom(10);
    beh_box.set_margin_start(12);
    beh_box.set_margin_end(12);

    let edge_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    edge_row.pack_start(
        &gtk::Label::new(Some("屏幕边缘触发全屏阈值 (逻辑 px):")),
        false,
        false,
        0,
    );
    let edge_spin = gtk::SpinButton::with_range(4.0, 60.0, 2.0);
    edge_spin.set_value(cfg.borrow().behavior.edge_fullscreen_threshold_logical_px as f64);
    edge_row.pack_end(&edge_spin, false, false, 0);

    let chk_mag = gtk::CheckButton::with_label("截屏预选时显示放大镜与 RGB/HEX 取色器");
    chk_mag.set_active(cfg.borrow().behavior.show_magnifier);

    let chk_phys = gtk::CheckButton::with_label(
        "X11 超采样环境下按物理屏幕分辨率等比导出（Wayland 已原生按物理分辨率截屏）",
    );
    chk_phys.set_active(cfg.borrow().behavior.export_at_physical_resolution);

    beh_box.pack_start(&edge_row, false, false, 0);
    beh_box.pack_start(&chk_mag, false, false, 0);
    beh_box.pack_start(&chk_phys, false, false, 0);
    beh_frame.add(&beh_box);

    // === 3. 存储与开机自启 ===
    let sys_frame = gtk::Frame::new(Some("保存目录与系统集成"));
    let sys_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
    sys_box.set_margin_top(10);
    sys_box.set_margin_bottom(10);
    sys_box.set_margin_start(12);
    sys_box.set_margin_end(12);

    let dir_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    dir_row.pack_start(&gtk::Label::new(Some("默认保存目录:")), false, false, 0);
    let dir_chooser =
        gtk::FileChooserButton::new("选择截图保存目录", gtk::FileChooserAction::SelectFolder);
    let _ = std::fs::create_dir_all(&cfg.borrow().storage.save_dir);
    let _ = dir_chooser.set_current_folder(&cfg.borrow().storage.save_dir);
    dir_row.pack_start(&dir_chooser, true, true, 0);

    let chk_autostart = gtk::CheckButton::with_label("登录 Ubuntu 桌面时开机自动启动 MyShot");
    chk_autostart.set_active(cfg.borrow().autostart);

    sys_box.pack_start(&dir_row, false, false, 0);
    sys_box.pack_start(&chk_autostart, false, false, 0);
    sys_frame.add(&sys_box);

    root.pack_start(&hk_frame, false, false, 0);
    root.pack_start(&beh_frame, false, false, 0);
    root.pack_start(&sys_frame, false, false, 0);

    // === 4. GNOME Wayland 可选增强扩展与 ScreenCast 授权管理 ===
    if backend == SessionBackend::GnomeWayland {
        let wl_frame = gtk::Frame::new(Some("GNOME Wayland 可选辅助扩展（解锁窗口吸附与钉图置顶）"));
        let wl_box = gtk::Box::new(gtk::Orientation::Vertical, 8);
        wl_box.set_margin_top(10);
        wl_box.set_margin_bottom(10);
        wl_box.set_margin_start(12);
        wl_box.set_margin_end(12);

        let status_text = |st: ExtensionStatus| match st {
            ExtensionStatus::Active => {
                "扩展状态: 已启用（智能窗口吸附、钉图自动置顶、滚动切焦点已就绪）"
            }
            ExtensionStatus::InstalledNeedsRelogin => {
                "扩展状态: 已安装（请注销并重新登录 GNOME 会话一次以激活）"
            }
            ExtensionStatus::NotInstalled => {
                "扩展状态: 未安装（当前为纯原生模式，可正常自由/全屏截屏、滚动与钉图）"
            }
        };

        let ext_lbl = gtk::Label::new(Some(status_text(gnome_ext::current_status())));
        ext_lbl.set_xalign(0.0);
        ext_lbl.set_line_wrap(true);

        let wl_btns = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let btn_install_ext = gtk::Button::with_label("安装并启用扩展");
        let btn_uninstall_ext = gtk::Button::with_label("卸载扩展");
        let btn_reset_token = gtk::Button::with_label("重置滚动屏幕共享授权");

        {
            let lbl_c = ext_lbl.clone();
            btn_install_ext.connect_clicked(move |_| match gnome_ext::install_and_enable() {
                Ok(st) => lbl_c.set_text(status_text(st)),
                Err(e) => lbl_c.set_text(&format!("安装扩展失败: {e}")),
            });
        }
        {
            let lbl_c = ext_lbl.clone();
            btn_uninstall_ext.connect_clicked(move |_| match gnome_ext::uninstall() {
                Ok(()) => lbl_c.set_text(status_text(gnome_ext::current_status())),
                Err(e) => lbl_c.set_text(&format!("卸载扩展失败: {e}")),
            });
        }
        {
            let cfg_c = Rc::clone(&cfg);
            let lbl_c = ext_lbl.clone();
            btn_reset_token.connect_clicked(move |_| {
                cfg_c.borrow_mut().wayland_screencast_token = None;
                let _ = cfg_c.borrow().save();
                lbl_c.set_text("已重置滚动截图授权令牌，下次滚动截图将重新弹出系统选屏确认。");
            });
        }

        wl_btns.pack_start(&btn_install_ext, false, false, 0);
        wl_btns.pack_start(&btn_uninstall_ext, false, false, 0);
        wl_btns.pack_end(&btn_reset_token, false, false, 0);

        wl_box.pack_start(&ext_lbl, false, false, 0);
        wl_box.pack_start(&wl_btns, false, false, 0);
        wl_frame.add(&wl_box);
        root.pack_start(&wl_frame, false, false, 0);
    }

    // === 底部按钮栏 ===
    let status_lbl = gtk::Label::new(None);
    status_lbl.set_xalign(0.0);

    let bottom = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let btn_reset = gtk::Button::with_label("恢复默认 (Ctrl+Alt+A)");
    let btn_cancel = gtk::Button::with_label("取消");
    let btn_save = gtk::Button::with_label("保存并立即生效");
    btn_save.style_context().add_class("myshot-btn-primary");

    {
        let cfg_c = Rc::clone(&cfg);
        let rec_c = Rc::clone(&recording);
        let rf = refresh_hk_label.clone();
        btn_reset.connect_clicked(move |_| {
            cfg_c.borrow_mut().hotkeys = Default::default();
            *rec_c.borrow_mut() = false;
            rf();
        });
    }
    {
        let win_c = win.clone();
        btn_cancel.connect_clicked(move |_| {
            win_c.close();
            gtk::main_quit();
        });
    }
    {
        let cfg_c = Rc::clone(&cfg);
        let win_c = win.clone();
        let status_c = status_lbl.clone();
        btn_save.connect_clicked(move |_| {
            let mut c = cfg_c.borrow_mut();
            c.behavior.edge_fullscreen_threshold_logical_px = edge_spin.value() as i32;
            c.behavior.show_magnifier = chk_mag.is_active();
            c.behavior.export_at_physical_resolution = chk_phys.is_active();
            c.autostart = chk_autostart.is_active();
            if let Some(folder) = dir_chooser.filename() {
                c.storage.save_dir = folder;
            }
            if let Err(e) = c.save() {
                status_c.set_text(&format!("保存失败: {e}"));
                return;
            }
            if let Ok(ui_exe) = std::env::current_exe() {
                let daemon_exe = ui_exe
                    .parent()
                    .map(|p| p.join("myshot"))
                    .unwrap_or(ui_exe);
                let _ = c.sync_autostart(&daemon_exe);
                if backend == SessionBackend::GnomeWayland {
                    let _ = sync_gnome_custom_hotkey(&c.hotkeys.capture, &daemon_exe);
                }
            }
            drop(c);
            let _ = send_daemon_request(&DaemonRequest::ReloadConfig);
            win_c.close();
            gtk::main_quit();
        });
    }

    bottom.pack_start(&btn_reset, false, false, 0);
    bottom.pack_end(&btn_save, false, false, 0);
    bottom.pack_end(&btn_cancel, false, false, 0);

    root.pack_start(&status_lbl, false, false, 0);
    root.pack_end(&bottom, false, false, 0);
    win.add(&root);

    win.connect_delete_event(|_, _| {
        gtk::main_quit();
        glib::Propagation::Proceed
    });
    win.show_all();
    true
}
