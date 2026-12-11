use myshot_core::x11_capture::{capture_desktop_snapshot, resolve_smart_target};
use std::time::Instant;

#[test]
#[ignore = "需要真实 X11 桌面会话 (DISPLAY=:0)"]
fn live_x11_snapshot_probe() {
    let t0 = Instant::now();
    let snap = capture_desktop_snapshot().expect("capture_desktop_snapshot failed");
    let elapsed = t0.elapsed();

    println!("Full desktop snapshot elapsed: {:?}", elapsed);
    println!(
        "Virtual rect: {:?}, Image: {}x{}, Pointer: {:?}",
        snap.virtual_rect, snap.image.width, snap.image.height, snap.pointer
    );
    for m in &snap.monitors {
        println!(
            "Monitor: {} fb={}x{}+{}+{} physical={}x{} ratio={:?} primary={}",
            m.name,
            m.rect.w,
            m.rect.h,
            m.rect.x,
            m.rect.y,
            m.physical_w,
            m.physical_h,
            m.physical_export_ratio(),
            m.primary
        );
    }
    println!("Visible windows (top to bottom): {}", snap.windows.len());
    for w in snap.windows.iter().take(6) {
        println!("  win=0x{:x} {:?} class={} title={}", w.id, w.rect, w.wm_class, w.title);
    }

    let target = resolve_smart_target(
        snap.pointer.0,
        snap.pointer.1,
        &snap.monitors,
        &snap.windows,
        32,
    );
    println!("Current smart target: {:?}", target.label());

    assert_eq!(snap.image.width, snap.virtual_rect.w);
    assert_eq!(snap.image.height, snap.virtual_rect.h);
    assert!(!snap.monitors.is_empty());
}
