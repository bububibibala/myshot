mod tray;
mod x11_daemon;

use clap::{Parser, Subcommand};
use myshot_core::backend::{detect_backend, sync_gnome_custom_hotkey, SessionBackend};
use myshot_core::config::AppConfig;
use myshot_core::image_buf::write_temp_png;
use myshot_core::ipc::{
    daemon_socket_path, send_daemon_request, send_pin_command, DaemonRequest, DaemonResponse,
    PinControlMsg,
};
use myshot_core::Result;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tray::{spawn_tray, TrayAction, TrayHandle, TrayState};
use x11_daemon::{spawn_x11_daemon, HotkeyAction, X11DaemonHandle};

#[derive(Parser)]
#[command(name = "myshot", about = "MyShot - Ubuntu 轻量级 Rust 截图工具 (X11 / GNOME Wayland)")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// 启动常驻后台守护进程（监听全局快捷键与系统托盘）
    Daemon,
    /// 触发一次截图
    Capture,
    /// 将当前剪贴板图片钉在桌面最上层
    PinClipboard,
    /// 打开快捷键与设置窗口
    Settings,
    /// 切换/恢复点击穿透钉图
    TogglePassthrough,
    /// 停止运行中的守护进程
    Quit,
}

#[derive(Debug, Clone)]
struct PinEntry {
    socket_path: PathBuf,
    passthrough: bool,
}

struct DaemonCtx {
    backend: SessionBackend,
    config: Mutex<AppConfig>,
    pins: Mutex<HashMap<String, PinEntry>>,
    capture_running: AtomicBool,
    settings_running: AtomicBool,
    should_quit: AtomicBool,
    x11: Option<X11DaemonHandle>,
    tray: Mutex<Option<TrayHandle>>,
}

fn wl_set_clipboard_png(bytes: &[u8]) {
    if let Ok(mut child) = Command::new("wl-copy")
        .args(["--type", "image/png"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(bytes);
        }
        // wl-copy 会自动 fork 后台接管剪贴板，等待父进程返回即可
        let _ = child.wait();
    }
}

fn wl_get_clipboard_png() -> Option<Vec<u8>> {
    let out = Command::new("wl-paste")
        .args(["--no-newline", "--type", "image/png"])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if out.status.success() && !out.stdout.is_empty() {
        Some(out.stdout)
    } else {
        None
    }
}

impl DaemonCtx {
    fn ui_binary_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let candidate = dir.join("myshot-ui");
                if candidate.exists() {
                    return candidate;
                }
            }
        }
        PathBuf::from("myshot-ui")
    }

    fn spawn_and_reap(mut child: Child, flag_to_clear: Option<Arc<DaemonCtx>>, is_capture: bool) {
        std::thread::spawn(move || {
            let _ = child.wait();
            if let Some(ctx) = flag_to_clear {
                if is_capture {
                    ctx.capture_running.store(false, Ordering::SeqCst);
                } else {
                    ctx.settings_running.store(false, Ordering::SeqCst);
                }
            }
        });
    }

    fn trigger_capture(self: &Arc<Self>) {
        if self
            .capture_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let ui_bin = Self::ui_binary_path();
        match Command::new(&ui_bin).arg("capture").spawn() {
            Ok(child) => Self::spawn_and_reap(child, Some(Arc::clone(self)), true),
            Err(e) => {
                eprintln!("[myshot] 启动 myshot-ui capture 失败 ({}): {e}", ui_bin.display());
                self.capture_running.store(false, Ordering::SeqCst);
            }
        }
    }

    fn open_settings(self: &Arc<Self>) {
        if self
            .settings_running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        let ui_bin = Self::ui_binary_path();
        match Command::new(&ui_bin).arg("settings").spawn() {
            Ok(child) => Self::spawn_and_reap(child, Some(Arc::clone(self)), false),
            Err(e) => {
                eprintln!("[myshot] 启动 myshot-ui settings 失败: {e}");
                self.settings_running.store(false, Ordering::SeqCst);
            }
        }
    }

    fn set_clipboard_png(&self, bytes: Vec<u8>) {
        if let Some(ref x11) = self.x11 {
            x11.set_clipboard_png(bytes);
        } else {
            wl_set_clipboard_png(&bytes);
        }
    }

    fn get_clipboard_png(&self) -> Option<Vec<u8>> {
        if let Some(ref x11) = self.x11 {
            x11.get_clipboard_png(Duration::from_secs(2))
        } else {
            wl_get_clipboard_png()
        }
    }

    fn trigger_pin_clipboard(self: &Arc<Self>) {
        let Some(png_bytes) = self.get_clipboard_png() else {
            eprintln!("[myshot] 剪贴板中没有可用的 PNG 图片");
            return;
        };
        let Ok(tmp_path) = write_temp_png("clip_pin", &png_bytes) else {
            return;
        };
        let ui_bin = Self::ui_binary_path();
        if let Ok(child) = Command::new(&ui_bin)
            .arg("pin")
            .arg("--image")
            .arg(&tmp_path)
            .arg("--delete-source")
            .spawn()
        {
            Self::spawn_and_reap(child, None, false);
        }
    }

    fn open_save_dir(&self) {
        let dir = self
            .config
            .lock()
            .map(|c| c.storage.save_dir.clone())
            .unwrap_or_else(|_| PathBuf::from("."));
        let _ = fs::create_dir_all(&dir);
        if let Ok(child) = Command::new("xdg-open").arg(&dir).spawn() {
            Self::spawn_and_reap(child, None, false);
        }
    }

    fn sync_tray(&self) {
        let (pt_count, total) = self
            .pins
            .lock()
            .map(|p| {
                let pt = p.values().filter(|e| e.passthrough).count();
                (pt, p.len())
            })
            .unwrap_or((0, 0));
        let cfg = self.config.lock().map(|c| c.clone()).unwrap_or_default();
        if let Ok(guard) = self.tray.lock() {
            if let Some(ref tray) = *guard {
                tray.update(|st| {
                    st.capture_hotkey = cfg.hotkeys.capture.clone();
                    st.passthrough_count = pt_count;
                    st.total_pins = total;
                });
            }
        }
    }

    fn set_all_pins_passthrough(&self, target_enable: Option<bool>) {
        let entries: Vec<(String, PinEntry)> = self
            .pins
            .lock()
            .map(|p| p.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        if entries.is_empty() {
            return;
        }
        let next_state = match target_enable {
            Some(v) => v,
            None => !entries.iter().any(|(_, e)| e.passthrough),
        };
        let mut dead_ids = Vec::new();
        for (id, entry) in entries {
            if send_pin_command(&entry.socket_path, &PinControlMsg::SetPassThrough(next_state))
                .is_err()
            {
                dead_ids.push(id);
            }
        }
        if let Ok(mut pins) = self.pins.lock() {
            for id in dead_ids {
                pins.remove(&id);
            }
            for entry in pins.values_mut() {
                entry.passthrough = next_state;
            }
        }
        self.sync_tray();
    }

    fn reload_config(&self) {
        let cfg = AppConfig::load();
        if let Ok(exe) = std::env::current_exe() {
            let _ = cfg.sync_autostart(&exe);
            if self.backend == SessionBackend::GnomeWayland {
                if let Err(e) = sync_gnome_custom_hotkey(&cfg.hotkeys.capture, &exe) {
                    eprintln!("[myshot] 同步 GNOME Wayland 快捷键失败: {e}");
                }
            }
        }
        if let Some(ref x11) = self.x11 {
            x11.reload_hotkeys(cfg.clone());
        }
        if let Ok(mut g) = self.config.lock() {
            *g = cfg;
        }
        self.sync_tray();
    }

    fn request_quit(&self) {
        self.should_quit.store(true, Ordering::SeqCst);
        if let Some(ref x11) = self.x11 {
            x11.shutdown();
        }
        if let Ok(guard) = self.tray.lock() {
            if let Some(ref tray) = *guard {
                tray.shutdown();
            }
        }
        if let Ok(sock) = daemon_socket_path() {
            let _ = UnixStream::connect(sock);
        }
    }
}

fn handle_ipc_client(ctx: &Arc<DaemonCtx>, mut stream: UnixStream) {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
        return;
    }

    let req: DaemonRequest = match serde_json::from_str(line.trim()) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_resp(&mut stream, &DaemonResponse::Error(e.to_string()));
            return;
        }
    };

    let resp = match req {
        DaemonRequest::Ping => DaemonResponse::Ok,
        DaemonRequest::TriggerCapture => {
            ctx.trigger_capture();
            DaemonResponse::Ok
        }
        DaemonRequest::TriggerPinClipboard => {
            let c = Arc::clone(ctx);
            std::thread::spawn(move || c.trigger_pin_clipboard());
            DaemonResponse::Ok
        }
        DaemonRequest::OpenSettings => {
            ctx.open_settings();
            DaemonResponse::Ok
        }
        DaemonRequest::SetClipboardPng { file_path } => match fs::read(&file_path) {
            Ok(bytes) => {
                let _ = fs::remove_file(&file_path);
                ctx.set_clipboard_png(bytes);
                DaemonResponse::Ok
            }
            Err(e) => DaemonResponse::Error(format!("读取临时截图失败: {e}")),
        },
        DaemonRequest::GetClipboardPng => {
            if let Some(bytes) = ctx.get_clipboard_png() {
                match write_temp_png("clip_out", &bytes) {
                    Ok(p) => DaemonResponse::ClipboardPng { file_path: Some(p) },
                    Err(e) => DaemonResponse::Error(e.to_string()),
                }
            } else {
                DaemonResponse::ClipboardPng { file_path: None }
            }
        }
        DaemonRequest::RegisterPin {
            pin_id,
            pid: _,
            socket_path,
        } => {
            if let Ok(mut pins) = ctx.pins.lock() {
                pins.insert(
                    pin_id,
                    PinEntry {
                        socket_path,
                        passthrough: false,
                    },
                );
            }
            ctx.sync_tray();
            DaemonResponse::Ok
        }
        DaemonRequest::UnregisterPin { pin_id } => {
            if let Ok(mut pins) = ctx.pins.lock() {
                pins.remove(&pin_id);
            }
            ctx.sync_tray();
            DaemonResponse::Ok
        }
        DaemonRequest::UpdatePinPassThrough { pin_id, enabled } => {
            if let Ok(mut pins) = ctx.pins.lock() {
                if let Some(e) = pins.get_mut(&pin_id) {
                    e.passthrough = enabled;
                }
            }
            ctx.sync_tray();
            DaemonResponse::Ok
        }
        DaemonRequest::ToggleAllPassThrough => {
            ctx.set_all_pins_passthrough(None);
            DaemonResponse::Ok
        }
        DaemonRequest::RestoreAllPassThrough => {
            ctx.set_all_pins_passthrough(Some(false));
            DaemonResponse::Ok
        }
        DaemonRequest::ReloadConfig => {
            ctx.reload_config();
            DaemonResponse::Ok
        }
        DaemonRequest::Shutdown => {
            ctx.request_quit();
            DaemonResponse::Ok
        }
    };

    let _ = write_resp(&mut stream, &resp);
}

fn write_resp(stream: &mut UnixStream, resp: &DaemonResponse) -> Result<()> {
    let mut s = serde_json::to_string(resp)?;
    s.push('\n');
    stream.write_all(s.as_bytes())?;
    stream.flush()?;
    Ok(())
}

fn run_daemon() -> Result<()> {
    if send_daemon_request(&DaemonRequest::Ping).is_ok() {
        eprintln!("[myshot] 守护进程已在运行中。");
        return Ok(());
    }

    let backend = detect_backend();
    let sock_path = daemon_socket_path()?;
    if sock_path.exists() {
        let _ = fs::remove_file(&sock_path);
    }
    let listener = UnixListener::bind(&sock_path)?;

    let cfg = AppConfig::load();
    let _ = cfg.save();

    let ctx_slot: Arc<Mutex<Option<Arc<DaemonCtx>>>> = Arc::new(Mutex::new(None));

    let x11_handle = match backend {
        SessionBackend::X11 => {
            let ctx_for_hk = Arc::clone(&ctx_slot);
            Some(spawn_x11_daemon(cfg.clone(), move |action| {
                let maybe_ctx = ctx_for_hk.lock().ok().and_then(|g| g.clone());
                if let Some(ctx) = maybe_ctx {
                    match action {
                        HotkeyAction::Capture => ctx.trigger_capture(),
                    }
                }
            })?)
        }
        SessionBackend::GnomeWayland => {
            if let Ok(exe) = std::env::current_exe() {
                if let Err(e) = sync_gnome_custom_hotkey(&cfg.hotkeys.capture, &exe) {
                    eprintln!("[myshot] 同步 GNOME Wayland 快捷键失败: {e}");
                }
            }
            // 若用户已安装辅助扩展但重登录后尚未处于启用状态，自动静默启用一次
            if myshot_core::gnome_ext::is_installed() && !myshot_core::gnome_ext::is_helper_alive()
            {
                let _ = Command::new("gnome-extensions")
                    .args(["enable", myshot_core::gnome_ext::EXTENSION_UUID])
                    .output();
            }
            None
        }
    };

    let ctx = Arc::new(DaemonCtx {
        backend,
        config: Mutex::new(cfg.clone()),
        pins: Mutex::new(HashMap::new()),
        capture_running: AtomicBool::new(false),
        settings_running: AtomicBool::new(false),
        should_quit: AtomicBool::new(false),
        x11: x11_handle,
        tray: Mutex::new(None),
    });

    if let Ok(mut slot) = ctx_slot.lock() {
        *slot = Some(Arc::clone(&ctx));
    }

    let ctx_for_tray = Arc::clone(&ctx);
    let tray_handle = spawn_tray(
        TrayState {
            capture_hotkey: cfg.hotkeys.capture.clone(),
            passthrough_count: 0,
            total_pins: 0,
        },
        move |act| match act {
            TrayAction::Capture => ctx_for_tray.trigger_capture(),
            TrayAction::PinClipboard => {
                let c = Arc::clone(&ctx_for_tray);
                std::thread::spawn(move || c.trigger_pin_clipboard());
            }
            TrayAction::RestorePassThrough => ctx_for_tray.set_all_pins_passthrough(Some(false)),
            TrayAction::OpenSettings => ctx_for_tray.open_settings(),
            TrayAction::OpenSaveDir => ctx_for_tray.open_save_dir(),
            TrayAction::Quit => ctx_for_tray.request_quit(),
        },
    );
    if let Ok(mut g) = ctx.tray.lock() {
        *g = Some(tray_handle);
    }

    eprintln!(
        "[myshot] 守护进程已启动 | 后端: {} | 截图快捷键: {}",
        backend.display_name(),
        cfg.hotkeys.capture
    );

    for incoming in listener.incoming() {
        if ctx.should_quit.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(stream) = incoming {
            let c = Arc::clone(&ctx);
            std::thread::spawn(move || handle_ipc_client(&c, stream));
        }
    }

    let _ = fs::remove_file(&sock_path);
    Ok(())
}

fn main() {
    let cli = Cli::parse();
    let res = match cli.command.unwrap_or(Commands::Daemon) {
        Commands::Daemon => run_daemon(),
        Commands::Capture => {
            if send_daemon_request(&DaemonRequest::TriggerCapture).is_err() {
                let ui_bin = DaemonCtx::ui_binary_path();
                let _ = Command::new(ui_bin).arg("capture").status();
            }
            Ok(())
        }
        Commands::PinClipboard => {
            if let Err(e) = send_daemon_request(&DaemonRequest::TriggerPinClipboard) {
                eprintln!("[myshot] 请先启动 myshot 守护进程: {e}");
            }
            Ok(())
        }
        Commands::Settings => {
            if send_daemon_request(&DaemonRequest::OpenSettings).is_err() {
                let ui_bin = DaemonCtx::ui_binary_path();
                let _ = Command::new(ui_bin).arg("settings").status();
            }
            Ok(())
        }
        Commands::TogglePassthrough => {
            if let Err(e) = send_daemon_request(&DaemonRequest::ToggleAllPassThrough) {
                eprintln!("[myshot] 请先启动 myshot 守护进程: {e}");
            }
            Ok(())
        }
        Commands::Quit => {
            let _ = send_daemon_request(&DaemonRequest::Shutdown);
            Ok(())
        }
    };

    if let Err(e) = res {
        eprintln!("[myshot] 错误: {e}");
        std::process::exit(1);
    }
}
