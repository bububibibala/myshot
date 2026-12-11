use myshot_core::config::{AppConfig, HotkeySpec};
use myshot_core::image_buf::BgraImage;
use myshot_core::Result;
use std::collections::{HashMap, VecDeque};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ClientMessageData, ClientMessageEvent, ConnectionExt as _, CreateWindowAux,
    EventMask, GrabMode, ModMask, Property, PropMode, SelectionNotifyEvent, WindowClass,
    CLIENT_MESSAGE_EVENT, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as WrapperExt;
use x11rb::COPY_DEPTH_FROM_PARENT;

const INCR_THRESHOLD: usize = 200 * 1024;
const INCR_CHUNK_SIZE: usize = 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    Capture,
}

#[derive(Debug)]
enum X11Cmd {
    ReloadHotkeys(AppConfig),
    SetClipboardPng(Vec<u8>),
    GetClipboardPng(mpsc::Sender<Option<Vec<u8>>>),
    Shutdown,
}

struct RegisteredHotkey {
    keycode: u8,
    mods: u16,
    action: HotkeyAction,
}

struct OutgoingIncr {
    property: Atom,
    target: Atom,
    data: Vec<u8>,
    offset: usize,
    created: Instant,
}

struct IncomingClip {
    reply_tx: mpsc::Sender<Option<Vec<u8>>>,
    incr_mode: bool,
    buf: Vec<u8>,
    started: Instant,
}

pub struct X11DaemonHandle {
    conn: Arc<RustConnection>,
    helper_win: u32,
    wakeup_atom: Atom,
    cmd_queue: Arc<Mutex<VecDeque<X11Cmd>>>,
}

impl X11DaemonHandle {
    fn send_cmd(&self, cmd: X11Cmd) {
        if let Ok(mut q) = self.cmd_queue.lock() {
            q.push_back(cmd);
        }
        let ev = ClientMessageEvent {
            response_type: CLIENT_MESSAGE_EVENT,
            format: 32,
            sequence: 0,
            window: self.helper_win,
            type_: self.wakeup_atom,
            data: ClientMessageData::from([1u32, 0, 0, 0, 0]),
        };
        let _ = self
            .conn
            .send_event(false, self.helper_win, EventMask::NO_EVENT, ev);
        let _ = self.conn.flush();
    }

    pub fn reload_hotkeys(&self, cfg: AppConfig) {
        self.send_cmd(X11Cmd::ReloadHotkeys(cfg));
    }

    pub fn set_clipboard_png(&self, png_bytes: Vec<u8>) {
        self.send_cmd(X11Cmd::SetClipboardPng(png_bytes));
    }

    pub fn get_clipboard_png(&self, timeout: Duration) -> Option<Vec<u8>> {
        let (tx, rx) = mpsc::channel();
        self.send_cmd(X11Cmd::GetClipboardPng(tx));
        rx.recv_timeout(timeout).ok().flatten()
    }

    pub fn shutdown(&self) {
        self.send_cmd(X11Cmd::Shutdown);
    }
}

struct Atoms {
    wakeup: Atom,
    clipboard: Atom,
    targets: Atom,
    incr: Atom,
    timestamp: Atom,
    image_png: Atom,
    image_bmp: Atom,
    clip_in: Atom,
}

fn intern(conn: &RustConnection, name: &str) -> Result<Atom> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

pub fn spawn_x11_daemon<F>(initial_cfg: AppConfig, on_hotkey: F) -> Result<X11DaemonHandle>
where
    F: Fn(HotkeyAction) + Send + 'static,
{
    let (conn, screen_num) = RustConnection::connect(None)?;
    let conn = Arc::new(conn);
    let root = conn.setup().roots[screen_num].root;

    let atoms = Atoms {
        wakeup: intern(&conn, "_MYSHOT_WAKEUP")?,
        clipboard: intern(&conn, "CLIPBOARD")?,
        targets: intern(&conn, "TARGETS")?,
        incr: intern(&conn, "INCR")?,
        timestamp: intern(&conn, "TIMESTAMP")?,
        image_png: intern(&conn, "image/png")?,
        image_bmp: intern(&conn, "image/bmp")?,
        clip_in: intern(&conn, "_MYSHOT_CLIP_IN")?,
    };

    let helper_win = conn.generate_id()?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        helper_win,
        root,
        -10,
        -10,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    conn.flush()?;

    let cmd_queue = Arc::new(Mutex::new(VecDeque::<X11Cmd>::new()));

    let handle = X11DaemonHandle {
        conn: Arc::clone(&conn),
        helper_win,
        wakeup_atom: atoms.wakeup,
        cmd_queue: Arc::clone(&cmd_queue),
    };

    std::thread::Builder::new()
        .name("myshot-x11".to_string())
        .spawn(move || {
            run_x11_loop(conn, root, helper_win, atoms, cmd_queue, initial_cfg, on_hotkey);
        })?;

    Ok(handle)
}

fn build_keysym_to_keycode(conn: &RustConnection) -> HashMap<u32, u8> {
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let mut map = HashMap::new();
    if let Ok(cookie) = conn.get_keyboard_mapping(min_kc, count) {
        if let Ok(reply) = cookie.reply() {
            let per = reply.keysyms_per_keycode as usize;
            if per > 0 {
                for (i, chunk) in reply.keysyms.chunks_exact(per).enumerate() {
                    let kc = min_kc.wrapping_add(i as u8);
                    for &sym in chunk.iter().take(2) {
                        if sym != 0 {
                            map.entry(sym).or_insert(kc);
                            if (0x0041..=0x005a).contains(&sym) {
                                map.entry(sym + 32).or_insert(kc);
                            }
                        }
                    }
                }
            }
        }
    }
    map
}

const LOCK_COMBOS: [u16; 4] = [
    0,
    1 << 1,          // Lock (CapsLock)
    1 << 4,          // Mod2 (NumLock)
    (1 << 1) | (1 << 4),
];
const IGNORE_LOCK_MASK: u16 = !((1 << 1) | (1 << 4));

fn grab_hotkeys(
    conn: &RustConnection,
    root: u32,
    cfg: &AppConfig,
    prev: &mut Vec<RegisteredHotkey>,
) {
    // 解除旧注册
    for hk in prev.drain(..) {
        for &lm in &LOCK_COMBOS {
            let _ = conn.ungrab_key(hk.keycode, root, ModMask::from(hk.mods | lm));
        }
    }

    let keymap = build_keysym_to_keycode(conn);
    let entries = [(&cfg.hotkeys.capture, HotkeyAction::Capture)];

    for (spec_str, action) in entries {
        let Ok(spec) = HotkeySpec::parse(spec_str) else {
            eprintln!("[myshot] 无效快捷键配置: {spec_str}");
            continue;
        };
        let Some(&keycode) = keymap.get(&spec.keysym) else {
            eprintln!("[myshot] 未找到按键映射: {spec_str} (keysym 0x{:x})", spec.keysym);
            continue;
        };
        let mods = spec.x11_modifiers();
        for &lm in &LOCK_COMBOS {
            let _ = conn.grab_key(
                false,
                root,
                ModMask::from(mods | lm),
                keycode,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            );
        }
        prev.push(RegisteredHotkey {
            keycode,
            mods,
            action,
        });
    }
    let _ = conn.flush();
}

fn run_x11_loop<F>(
    conn: Arc<RustConnection>,
    root: u32,
    helper_win: u32,
    atoms: Atoms,
    cmd_queue: Arc<Mutex<VecDeque<X11Cmd>>>,
    initial_cfg: AppConfig,
    on_hotkey: F,
) where
    F: Fn(HotkeyAction),
{
    let mut registered = Vec::new();
    grab_hotkeys(&conn, root, &initial_cfg, &mut registered);

    let mut clipboard_png: Option<Vec<u8>> = None;
    let mut outgoing_incrs: HashMap<(u32, Atom), OutgoingIncr> = HashMap::new();
    let mut incoming_clip: Option<IncomingClip> = None;
    let mut last_trigger = Instant::now() - Duration::from_secs(10);

    loop {
        let ev = match conn.wait_for_event() {
            Ok(e) => e,
            Err(err) => {
                eprintln!("[myshot] X11 连接中断: {err}");
                break;
            }
        };

        // 清理过期 INCR 状态（防止异常客户端残留内存）
        outgoing_incrs.retain(|_, v| v.created.elapsed() < Duration::from_secs(30));
        if let Some(inc) = &incoming_clip {
            if inc.started.elapsed() > Duration::from_secs(5) {
                if let Some(inc) = incoming_clip.take() {
                    let _ = inc.reply_tx.send(None);
                }
            }
        }

        match ev {
            Event::ClientMessage(cm) if cm.type_ == atoms.wakeup => {
                let mut should_exit = false;
                loop {
                    let next = cmd_queue.lock().ok().and_then(|mut q| q.pop_front());
                    let Some(cmd) = next else { break };
                    match cmd {
                        X11Cmd::ReloadHotkeys(cfg) => {
                            grab_hotkeys(&conn, root, &cfg, &mut registered);
                        }
                        X11Cmd::SetClipboardPng(bytes) => {
                            clipboard_png = Some(bytes);
                            let _ = conn.set_selection_owner(helper_win, atoms.clipboard, x11rb::CURRENT_TIME);
                            let _ = conn.flush();
                        }
                        X11Cmd::GetClipboardPng(tx) => {
                            if let Some(ref own) = clipboard_png {
                                let _ = tx.send(Some(own.clone()));
                            } else {
                                let owner = conn
                                    .get_selection_owner(atoms.clipboard)
                                    .ok()
                                    .and_then(|c| c.reply().ok())
                                    .map(|r| r.owner)
                                    .unwrap_or(0);
                                if owner == 0 {
                                    let _ = tx.send(None);
                                } else {
                                    let _ = conn.delete_property(helper_win, atoms.clip_in);
                                    let _ = conn.convert_selection(
                                        helper_win,
                                        atoms.clipboard,
                                        atoms.image_png,
                                        atoms.clip_in,
                                        x11rb::CURRENT_TIME,
                                    );
                                    let _ = conn.flush();
                                    incoming_clip = Some(IncomingClip {
                                        reply_tx: tx,
                                        incr_mode: false,
                                        buf: Vec::new(),
                                        started: Instant::now(),
                                    });
                                }
                            }
                        }
                        X11Cmd::Shutdown => {
                            should_exit = true;
                        }
                    }
                }
                if should_exit {
                    break;
                }
            }

            Event::KeyPress(kp) => {
                let clean_mods = u16::from(kp.state) & IGNORE_LOCK_MASK;
                if let Some(hk) = registered
                    .iter()
                    .find(|h| h.keycode == kp.detail && h.mods == clean_mods)
                {
                    if last_trigger.elapsed() >= Duration::from_millis(180) {
                        last_trigger = Instant::now();
                        on_hotkey(hk.action);
                    }
                }
            }

            Event::SelectionClear(sc) if sc.selection == atoms.clipboard => {
                // 其他应用接管了剪贴板，立刻释放本地图片缓存，确保常驻内存瞬间回落
                clipboard_png = None;
                outgoing_incrs.clear();
            }

            Event::SelectionRequest(req) if req.selection == atoms.clipboard => {
                let prop = if req.property == 0 {
                    req.target
                } else {
                    req.property
                };
                let mut replied_prop = 0u32;

                if let Some(ref png_bytes) = clipboard_png {
                    if req.target == atoms.targets {
                        let targets = [
                            atoms.targets,
                            atoms.image_png,
                            atoms.image_bmp,
                            atoms.timestamp,
                        ];
                        if conn
                            .change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                prop,
                                AtomEnum::ATOM,
                                &targets,
                            )
                            .is_ok()
                        {
                            replied_prop = prop;
                        }
                    } else if req.target == atoms.timestamp {
                        if conn
                            .change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                prop,
                                AtomEnum::INTEGER,
                                &[0u32],
                            )
                            .is_ok()
                        {
                            replied_prop = prop;
                        }
                    } else if req.target == atoms.image_png || req.target == atoms.image_bmp {
                        let payload: Option<Vec<u8>> = if req.target == atoms.image_png {
                            Some(png_bytes.clone())
                        } else {
                            BgraImage::decode_png(png_bytes)
                                .ok()
                                .map(|img| img.encode_bmp())
                        };

                        if let Some(data) = payload {
                            if data.len() <= INCR_THRESHOLD {
                                if conn
                                    .change_property8(
                                        PropMode::REPLACE,
                                        req.requestor,
                                        prop,
                                        req.target,
                                        &data,
                                    )
                                    .is_ok()
                                {
                                    replied_prop = prop;
                                }
                            } else {
                                // 大图走标准 X11 INCR 分片协议
                                let _ = conn.change_window_attributes(
                                    req.requestor,
                                    &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                                        .event_mask(EventMask::PROPERTY_CHANGE),
                                );
                                if conn
                                    .change_property32(
                                        PropMode::REPLACE,
                                        req.requestor,
                                        prop,
                                        atoms.incr,
                                        &[data.len() as u32],
                                    )
                                    .is_ok()
                                {
                                    outgoing_incrs.insert(
                                        (req.requestor, prop),
                                        OutgoingIncr {
                                            property: prop,
                                            target: req.target,
                                            data,
                                            offset: 0,
                                            created: Instant::now(),
                                        },
                                    );
                                    replied_prop = prop;
                                }
                            }
                        }
                    }
                }

                let notify = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: req.time,
                    requestor: req.requestor,
                    selection: req.selection,
                    target: req.target,
                    property: replied_prop,
                };
                let _ = conn.send_event(false, req.requestor, EventMask::NO_EVENT, notify);
                let _ = conn.flush();
            }

            Event::SelectionNotify(sn) if sn.requestor == helper_win => {
                if let Some(mut inc) = incoming_clip.take() {
                    if sn.property == 0 {
                        let _ = inc.reply_tx.send(None);
                    } else if let Some(reply) = conn
                        .get_property(true, helper_win, sn.property, AtomEnum::ANY, 0, u32::MAX / 4)
                        .ok()
                        .and_then(|c| c.reply().ok())
                    {
                        if reply.type_ == atoms.incr {
                            inc.incr_mode = true;
                            incoming_clip = Some(inc);
                        } else if !reply.value.is_empty() {
                            let _ = inc.reply_tx.send(Some(reply.value));
                        } else {
                            let _ = inc.reply_tx.send(None);
                        }
                    } else {
                        let _ = inc.reply_tx.send(None);
                    }
                }
            }

            Event::PropertyNotify(pn) => {
                // 处理大图的 INCR 发送（接收方删除属性后继续发送下一块）
                if pn.state == Property::DELETE {
                    if let Some(mut st) = outgoing_incrs.remove(&(pn.window, pn.atom)) {
                        if st.offset >= st.data.len() {
                            let _ = conn.change_property8(
                                PropMode::REPLACE,
                                pn.window,
                                st.property,
                                st.target,
                                &[],
                            );
                            let _ = conn.flush();
                        } else {
                            let end = (st.offset + INCR_CHUNK_SIZE).min(st.data.len());
                            let _ = conn.change_property8(
                                PropMode::REPLACE,
                                pn.window,
                                st.property,
                                st.target,
                                &st.data[st.offset..end],
                            );
                            let _ = conn.flush();
                            st.offset = end;
                            outgoing_incrs.insert((pn.window, pn.atom), st);
                        }
                    }
                }

                // 处理读取外部剪贴板大图的 INCR 接收
                if pn.window == helper_win
                    && pn.atom == atoms.clip_in
                    && pn.state == Property::NEW_VALUE
                {
                    if let Some(mut inc) = incoming_clip.take() {
                        if inc.incr_mode {
                            if let Some(reply) = conn
                                .get_property(
                                    true,
                                    helper_win,
                                    atoms.clip_in,
                                    AtomEnum::ANY,
                                    0,
                                    u32::MAX / 4,
                                )
                                .ok()
                                .and_then(|c| c.reply().ok())
                            {
                                if reply.value.is_empty() {
                                    let data = if inc.buf.is_empty() {
                                        None
                                    } else {
                                        Some(inc.buf)
                                    };
                                    let _ = inc.reply_tx.send(data);
                                } else {
                                    inc.buf.extend_from_slice(&reply.value);
                                    incoming_clip = Some(inc);
                                }
                            } else {
                                let _ = inc.reply_tx.send(None);
                            }
                        } else {
                            incoming_clip = Some(inc);
                        }
                    }
                }
            }

            _ => {}
        }
    }

    // 清理所有快捷键抓捕
    for hk in registered {
        for &lm in &LOCK_COMBOS {
            let _ = conn.ungrab_key(hk.keycode, root, ModMask::from(hk.mods | lm));
        }
    }
    let _ = conn.destroy_window(helper_win);
    let _ = conn.flush();
}
