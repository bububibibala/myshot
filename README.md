# MyShot

面向 **Ubuntu (X11 & GNOME Wayland)** 的极简、低内存 Rust 截图工具，交互体验对标 Windows QQ 截图，完整适配 HiDPI 与分数缩放（如 `2560×1600 @ 150%`）。

![Rust](https://img.shields.io/badge/Rust-2021-orange)
![Platform](https://img.shields.io/badge/Ubuntu-X11%20%7C%20GNOME%20Wayland-E95420)
![Memory](https://img.shields.io/badge/Daemon%20RSS-~5%20MB-brightgreen)
![License](https://img.shields.io/badge/License-MIT-blue)

---

## 核心特性

- **极低常驻内存（双二进制隔离架构）**
  - 常驻守护进程 `myshot` 纯 Rust 实现（仅依赖 `libc` 与 `libdbus-1`，**零 GTK/Cairo/Pango 依赖**），实测静默总 `VmRSS` 约 **5.0 MB**（私有匿名内存仅 **512 KB**），CPU 占用 **0.0%**。
  - 图形界面由按需执行器 `myshot-ui` 在触发时拉起，窗口关闭即刻退出，100% 向系统归还图像与 GUI 内存。
  - 守护进程原生接管 X11 `CLIPBOARD`（支持大图 `INCR` 分片传输），截图窗口退出后剪贴板依然有效，其他程序覆盖剪贴板时立即释放图片缓存。
- **高辨识度智能选区 & 自由框选**
  - 按下全局快捷键（默认 `Ctrl+Alt+A`，可在设置中自定义）瞬间冻结全屏，呈现 220ms 脉冲高亮边框、全局虚线十字准星、15×15 实时放大镜与 RGB/HEX 取色器（按 `C` 一键复制色号）。
  - **智能识别**：鼠标位于窗口内自动吸附最顶层应用窗口（自动扣除 GNOME `_GTK_FRAME_EXTENTS` 透明阴影）；鼠标靠近屏幕边缘（默认 16 逻辑 px）或桌面空白处自动选中全屏（四边荧光描边 + 顶部状态条）。
  - **经典交互**：预选状态下**左键单击**锁定智能选区，**左键按住拖动**无缝进入自由框选；支持 8 方向拖拽微调与方向键 1px 微调。
- **QQ 风格一站式功能栏**
  - 选中区域正下方直接浮出全部功能键（直观图标 + 中文标签）：
    `矩形`、`椭圆`、`箭头`、`画笔`、`马赛克`、`文字（原生支持 IBus/Fcitx 中文输入）`、`撤销`、`重做`、`滚动截图`、`钉在桌面`、`保存`、`取消`、`✓ 确定`。
- **纯手动纵向滚动截图（长截图）**
  - 进入滚动截图后自动激活选区正后方的目标应用并将指针移入选区中央，无需手动点击，直接向下滚轮即可实时拼接。
  - 穿透式外框高亮 + 旁侧实时长图缩略预览与尺寸统计；内置固定顶栏/底栏（Sticky Header/Footer）自动剔除与多尺度重叠匹配，支持滚动过快提醒。
- **增强钉图（置顶悬浮图）**
  - 无边框始终置顶、原地 1:1 视觉尺寸（适配分数缩放不放大）、多图并存、左键拖拽移动、滚轮缩放、`Ctrl+滚轮` 调节透明度、顺时针旋转 90°、全工作区显示。
  - 支持 **X11 点击穿透模式**（鼠标点击穿透至下方窗口，通过顶栏托盘菜单一键恢复）以及 **钉图内二次矢量标注**。
- **HiDPI 分数缩放原生适配**
  - 完整适配 X11 超采样（如 `3408×2130`）与 GNOME Wayland 原生分数缩放（如 `2560×1600 @ 150%`），通过实时浮点映射保证选区零偏移、截屏 1:1 清晰；X11 下支持在设置中按需开启「按显示器物理分辨率等比导出」。

---

## X11 与 GNOME Wayland 兼容说明

MyShot 在启动时自动识别 `XDG_SESSION_TYPE` / `WAYLAND_DISPLAY`，无需手动配置即可在 X11 与 GNOME 46 Wayland 之间切换：

| 功能 | Ubuntu X11 | GNOME Wayland（纯原生） | GNOME Wayland + 内置可选扩展 |
| --- | --- | --- | --- |
| 自定义全局快捷键 | ✅ XGrabKey | ✅ 自动同步 `gsettings` | ✅ 自动同步 `gsettings` |
| 全屏冻结 / 自由框选 / 标注 / 中文输入 | ✅ | ✅ Portal 静默抓屏（首次授权） | ✅ |
| 持久化剪贴板（关闭不丢） | ✅ 原生 X11 INCR | ✅ `wl-copy` / `wl-paste` | ✅ `wl-copy` / `wl-paste` |
| 手动纵向滚动截图 | ✅ MIT-SHM | ✅ Portal ScreenCast + PipeWire | ✅ 自动切回后方窗口焦点 |
| 鼠标悬停智能吸附窗口 | ✅ | 降级为全屏 / 自由框选 | ✅ **完整解锁** |
| 钉图拖拽 / 缩放 / 透明度 / 穿透 / 二次标注 | ✅ | ✅ 原生支持 | ✅ **解锁自动置顶与原地弹出** |

> 在 GNOME Wayland 会话下，打开托盘菜单 → **「快捷键与设置...」** → 点击 **「安装并启用扩展」**（`myshot-helper@myshot`，仅 ~85 行 JS）并重新登录 GNOME 会话一次，即可完整解锁智能窗口吸附、钉图自动置顶与滚动自动切焦点。

---

## 安装与使用

### 方式一：下载 `.deb` 安装包（推荐，Ubuntu 24.04 x86_64）

前往本仓库的 [Releases](https://github.com/bububibibala/myshot/releases) 页面下载对应版本的 `.deb` 安装包：

```bash
sudo apt install ./myshot_0.2.0_amd64.deb
```

安装完成后可从系统应用菜单启动 **MyShot**，或在终端后台运行：

```bash
myshot daemon &
```

### 方式二：下载绿色便携压缩包（`.tar.gz`）

从 Releases 下载 `myshot-0.1.0-linux-x86_64.tar.gz`：

```bash
tar -xzf myshot-0.1.0-linux-x86_64.tar.gz
cd myshot-0.1.0-linux-x86_64
./install.sh          # 安装到 ~/.local/bin 与当前用户桌面菜单
~/.local/bin/myshot daemon &
```

### 方式三：从源码编译

确保已安装 Rust 工具链及 GTK3/D-Bus 开发头文件：

```bash
sudo apt install -y build-essential pkg-config libgtk-3-dev libcairo2-dev libpango1.0-dev libdbus-1-dev
cargo build --release --workspace
./target/release/myshot daemon &
```

自行打包 `.deb` 与 `.tar.gz`：

```bash
./packaging/build-release.sh
# 产物输出至 dist/
```

---

## 快捷键与交互速查

### 全局快捷键
仅注册**唯一一个**全局快捷键，避免占用其他应用热键：
- **启动截图**：默认 `Ctrl+Alt+A`（点击顶栏托盘图标 →「快捷键与设置...」可可视化录制任意组合键并即时生效，同时支持一键开启开机自启）。

### 截屏界面内操作

| 操作 | 说明 |
| --- | --- |
| `左键单击`（预选态） | 锁定当前智能高亮的窗口或全屏并弹出工具栏 |
| `左键按住拖动` | 自由框选截图范围（按住 `Shift` 等比正方形） |
| `右键` | 已锁定选区时撤回至预选态；预选态时直接退出 |
| `Enter` / `双击选区` / 点击 `✓ 确定` | 复制截图到剪贴板并退出 |
| `Esc` | 退出截图 |
| `方向键` / `Shift+方向键` | 选区 1px / 10px 位置微调 |
| `C`（预选态） | 复制放大镜中心像素 HEX 色号 |
| `Ctrl+Z` / `Ctrl+Shift+Z` / `Ctrl+S` | 撤销 / 重做 / 另存为 PNG |

### 钉图窗口内操作

| 操作 | 说明 |
| --- | --- |
| `左键拖动` | 移动钉图位置 |
| `滚轮` | 缩放（20% ~ 500%） |
| `Ctrl + 滚轮` | 调节不透明度（20% ~ 100%） |
| `双击` / `Esc` | 关闭当前钉图 |
| `右键菜单` | 复制、另存为、开启二次标注、开启点击穿透、重置 100%、旋转 90°、全工作区显示、关闭 |

> 开启「点击穿透」后，点击 Ubuntu 顶部状态栏的 **MyShot 托盘图标 → 恢复穿透钉图** 即可恢复交互。

---

## 项目架构

```text
myshot/
├── crates/
│   ├── myshot-core/     # 无 GUI 核心库：X11/Wayland 双后端抓屏、Mutter 缩放探测、滚动拼接、GNOME 扩展管理与 IPC
│   ├── myshot/          # 极简常驻守护进程（零 GTK 依赖）：X11/gsettings 快捷键、托盘、剪贴板托管与子进程调度
│   └── myshot-ui/       # 按需 GUI 执行器（GTK3/Cairo/Pango）：截屏遮罩、矢量标注、滚动截图、钉图与设置窗
├── assets/              # 应用 SVG 图标
└── packaging/           # 一键构建 .deb / .tar.gz 脚本与可选 GNOME 46 辅助扩展
```

配置文件路径：`~/.config/myshot/config.toml`

## 开源协议

基于 [MIT License](LICENSE) 开源。
