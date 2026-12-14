use myshot_core::backend::{detect_backend, SessionBackend};
use myshot_core::geometry::Rect;
use myshot_core::gnome_ext;
use myshot_core::wayland_capture::{query_mutter_monitors, WaylandScrollCapturer};
use std::time::{Duration, Instant};

#[test]
#[ignore = "需要在真实 GNOME Wayland 会话中运行"]
fn live_wayland_mutter_probe() {
    let backend = detect_backend();
    println!("Detected backend: {:?}", backend);
    assert_eq!(backend, SessionBackend::GnomeWayland);

    let monitors = query_mutter_monitors().expect("query_mutter_monitors failed");
    println!("Mutter monitors ({}):", monitors.len());
    for m in &monitors {
        println!(
            "  {} logical={}x{}+{}+{} physical={}x{} scale={:.4} primary={}",
            m.name,
            m.logical_w,
            m.logical_h,
            m.logical_x,
            m.logical_y,
            m.physical_w,
            m.physical_h,
            m.scale,
            m.primary
        );
    }
    println!("GNOME Helper extension status: {:?}", gnome_ext::current_status());
    assert!(!monitors.is_empty());
}

#[test]
#[ignore = "需要在已授权 restore_token 的真实 GNOME Wayland 会话中运行"]
fn live_wayland_pipewire_scroll_probe() {
    let t0 = Instant::now();
    let cap = WaylandScrollCapturer::start(Rect::new(200, 200, 640, 480), 2560, 1600)
        .expect("WaylandScrollCapturer::start failed");
    let frame = cap
        .wait_first_frame(Duration::from_secs(6))
        .expect("wait_first_frame failed");
    println!(
        "PipeWire first frame received in {:?}: {}x{} (non-zero pixels: {})",
        t0.elapsed(),
        frame.width,
        frame.height,
        frame
            .data
            .chunks_exact(4)
            .filter(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
            .count()
    );
    assert_eq!(frame.width, 640);
    assert_eq!(frame.height, 480);
}

#[test]
#[ignore = "需要在真实 GNOME Wayland 会话中运行"]
fn live_wayland_full_snapshot_probe() {
    let t0 = Instant::now();
    let snap = myshot_core::backend::capture_desktop_snapshot()
        .expect("capture_desktop_snapshot failed on Wayland");
    println!(
        "Wayland full snapshot elapsed: {:?}, image={}x{}, monitors={}, windows={}, pointer={:?}",
        t0.elapsed(),
        snap.image.width,
        snap.image.height,
        snap.monitors.len(),
        snap.windows.len(),
        snap.pointer
    );
    for w in &snap.windows {
        println!("  win {:?} {} ({})", w.rect, w.title, w.wm_class);
    }
    assert!(snap.image.width >= 640 && snap.image.height >= 480);
}
