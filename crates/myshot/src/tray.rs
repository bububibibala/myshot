use ksni::menu::{MenuItem, StandardItem};
use ksni::{Icon, Tray, TrayService};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct TrayState {
    pub capture_hotkey: String,
    pub passthrough_count: usize,
    pub total_pins: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum TrayAction {
    Capture,
    PinClipboard,
    RestorePassThrough,
    OpenSettings,
    OpenSaveDir,
    Quit,
}

struct MyShotTray {
    state: Arc<Mutex<TrayState>>,
    on_action: Arc<dyn Fn(TrayAction) + Send + Sync>,
    icon_data: Vec<u8>,
}

/// 生成 32x32 ARGB32（网络字节序大端 A,R,G,B）现代青蓝取景框托盘图标，零外部资源依赖
fn build_tray_icon_argb32() -> Vec<u8> {
    let w = 32usize;
    let h = 32usize;
    let mut data = vec![0u8; w * h * 4];

    let mut set_px = |x: usize, y: usize, a: u8, r: u8, g: u8, b: u8| {
        if x < w && y < h {
            let i = (y * w + x) * 4;
            data[i] = a;
            data[i + 1] = r;
            data[i + 2] = g;
            data[i + 3] = b;
        }
    };

    // 绘制深青蓝圆角背景卡片
    for y in 2..30 {
        for x in 2..30 {
            let dx = if x < 7 {
                7 - x
            } else if x > 24 {
                x - 24
            } else {
                0
            };
            let dy = if y < 7 {
                7 - y
            } else if y > 24 {
                y - 24
            } else {
                0
            };
            if dx * dx + dy * dy <= 25 {
                set_px(x, y, 255, 16, 138, 224);
            }
        }
    }

    // 绘制白色取景框四角 L 型标识
    let corners = [
        (7..=13, 7..=9),
        (7..=9, 7..=13),
        (18..=24, 7..=9),
        (22..=24, 7..=13),
        (7..=13, 22..=24),
        (7..=9, 18..=24),
        (18..=24, 22..=24),
        (22..=24, 18..=24),
    ];
    for (xr, yr) in corners {
        for y in yr {
            for x in xr.clone() {
                set_px(x, y, 255, 255, 255, 255);
            }
        }
    }

    // 中心亮青焦点方块
    for y in 14..=17 {
        for x in 14..=17 {
            set_px(x, y, 255, 120, 235, 255);
        }
    }

    data
}

impl Tray for MyShotTray {
    fn id(&self) -> String {
        "myshot".to_string()
    }

    fn title(&self) -> String {
        "MyShot 截图工具".to_string()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        vec![Icon {
            width: 32,
            height: 32,
            data: self.icon_data.clone(),
        }]
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.on_action)(TrayAction::Capture);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let st = self
            .state
            .lock()
            .map(|g| g.clone())
            .unwrap_or(TrayState {
                capture_hotkey: "Ctrl+Alt+A".into(),
                passthrough_count: 0,
                total_pins: 0,
            });

        let restore_label = if st.passthrough_count > 0 {
            format!("恢复穿透钉图 ({} 个)", st.passthrough_count)
        } else {
            "恢复穿透钉图 (无穿透)".to_string()
        };

        vec![
            StandardItem {
                label: format!("立即截图 ({})", st.capture_hotkey),
                activate: Box::new(|this: &mut Self| (this.on_action)(TrayAction::Capture)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "从剪贴板钉图".to_string(),
                activate: Box::new(|this: &mut Self| (this.on_action)(TrayAction::PinClipboard)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: restore_label,
                enabled: st.passthrough_count > 0,
                activate: Box::new(|this: &mut Self| {
                    (this.on_action)(TrayAction::RestorePassThrough)
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "快捷键与设置...".to_string(),
                activate: Box::new(|this: &mut Self| (this.on_action)(TrayAction::OpenSettings)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "打开截图保存目录".to_string(),
                activate: Box::new(|this: &mut Self| (this.on_action)(TrayAction::OpenSaveDir)),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "退出 MyShot".to_string(),
                activate: Box::new(|this: &mut Self| (this.on_action)(TrayAction::Quit)),
                ..Default::default()
            }
            .into(),
        ]
    }
}

pub struct TrayHandle {
    state: Arc<Mutex<TrayState>>,
    handle: ksni::Handle<MyShotTray>,
}

impl TrayHandle {
    pub fn update(&self, f: impl FnOnce(&mut TrayState)) {
        if let Ok(mut st) = self.state.lock() {
            f(&mut st);
        }
        self.handle.update(|_| {});
    }

    pub fn shutdown(&self) {
        self.handle.shutdown();
    }
}

pub fn spawn_tray<F>(initial: TrayState, on_action: F) -> TrayHandle
where
    F: Fn(TrayAction) + Send + Sync + 'static,
{
    let state = Arc::new(Mutex::new(initial));
    let tray = MyShotTray {
        state: Arc::clone(&state),
        on_action: Arc::new(on_action),
        icon_data: build_tray_icon_argb32(),
    };
    let service = TrayService::new(tray);
    let handle = service.handle();
    service.spawn();
    TrayHandle { state, handle }
}
