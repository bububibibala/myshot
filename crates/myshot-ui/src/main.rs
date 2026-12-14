mod annotation;
mod capture_window;
mod pin_window;
mod scroll_window;
mod settings_window;
mod ui_helpers;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "myshot-ui", about = "MyShot 按需 GUI 执行器")]
struct UiCli {
    #[command(subcommand)]
    command: UiCommand,
}

#[derive(Subcommand)]
enum UiCommand {
    /// 启动智能/自由截屏遮罩窗口
    Capture,
    /// 启动增强钉图悬浮窗口
    Pin {
        #[arg(long)]
        image: PathBuf,
        #[arg(long)]
        x: Option<i32>,
        #[arg(long)]
        y: Option<i32>,
        /// 是否在加载完成后删除临时图像文件
        #[arg(long, default_value_t = false)]
        delete_source: bool,
    },
    /// 启动纯手动纵向滚动截图模式
    Scroll {
        #[arg(long)]
        x: i32,
        #[arg(long)]
        y: i32,
        #[arg(long)]
        w: u32,
        #[arg(long)]
        h: u32,
        #[arg(long, default_value_t = 0)]
        screen_w: u32,
        #[arg(long, default_value_t = 0)]
        screen_h: u32,
    },
    /// 打开快捷键与设置窗口
    Settings,
}

fn main() {
    let cli = UiCli::parse();
    if gtk::init().is_err() {
        eprintln!("[myshot-ui] GTK 初始化失败，请确认在有效 X11 显示会话中运行。");
        std::process::exit(1);
    }

    ui_helpers::install_global_css();

    let should_run_loop = match cli.command {
        UiCommand::Capture => capture_window::run_capture(),
        UiCommand::Pin {
            image,
            x,
            y,
            delete_source,
        } => pin_window::run_pin(image, x, y, delete_source),
        UiCommand::Scroll {
            x,
            y,
            w,
            h,
            screen_w,
            screen_h,
        } => scroll_window::run_scroll(
            myshot_core::geometry::Rect::new(x, y, w, h),
            screen_w,
            screen_h,
        ),
        UiCommand::Settings => settings_window::run_settings(),
    };

    if should_run_loop {
        gtk::main();
    } else {
        std::process::exit(1);
    }
}
