#![windows_subsystem = "windows"]

mod cache;
mod config;
mod cred;
mod dav;
mod fs;
mod metastore;
mod tray;
mod update;
mod upload;

use config::{
    available_drives, load_config, load_settings, save_config, save_settings, GlobalSettings,
    MountInstance,
};
use dav::{AuthMode, DavClient};
use fs::{clear_caches, start_instance, stop_instance, Mounted};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 主窗口标题：程序名后面直接跟版本号，单实例唤醒、托盘查找窗口都靠它定位
pub fn main_window_title() -> String {
    format!("WebDAV挂载盘--v{}", APP_VERSION)
}

#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "WebDavMount";
/// 改名前的启动项名称，启用/关闭时顺手清掉，避免两份自启互相打架
const RUN_VALUE_LEGACY: &str = "WebDavClient";

/// 调用 reg.exe 写/删开机启动项，隐藏控制台窗口
#[cfg(windows)]
fn run_reg(args: &[&str]) -> Option<String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
}

#[cfg(windows)]
fn autostart_enabled() -> bool {
    run_reg(&["query", RUN_KEY, "/v", RUN_VALUE])
        .map(|s| s.contains(RUN_VALUE))
        .unwrap_or(false)
        || run_reg(&["query", RUN_KEY, "/v", RUN_VALUE_LEGACY])
            .map(|s| s.contains(RUN_VALUE_LEGACY))
            .unwrap_or(false)
}

#[cfg(windows)]
fn set_autostart(enable: bool) {
    if enable {
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        run_reg(&[
            "add",
            RUN_KEY,
            "/v",
            RUN_VALUE,
            "/t",
            "REG_SZ",
            "/d",
            &format!("\"{}\"", exe),
            "/f",
        ]);
        // 老名字的启动项清掉
        run_reg(&["delete", RUN_KEY, "/v", RUN_VALUE_LEGACY, "/f"]);
    } else {
        run_reg(&["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]);
        run_reg(&["delete", RUN_KEY, "/v", RUN_VALUE_LEGACY, "/f"]);
    }
}

#[cfg(not(windows))]
fn autostart_enabled() -> bool {
    false
}

#[cfg(not(windows))]
fn set_autostart(_enable: bool) {}

/// 服务器地址容错：很多人习惯只填「主机:端口/路径」，漏了协议头。
/// 这里统一补上 http://，免得拖到挂载时才看到「无效的 WebDAV 地址」。
fn normalize_webdav_url(raw: &str) -> String {
    let u = raw.trim();
    if u.is_empty() {
        return String::new();
    }
    // 已经写了协议（http:// https:// …）就原样保留，只去掉首尾空白
    if u.contains("://") {
        return u.to_string();
    }
    // 协议相对写法 //host/path
    if let Some(rest) = u.strip_prefix("//") {
        return format!("http://{}", rest);
    }
    format!("http://{}", u)
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut i = 0;
    while value >= 1024.0 && i < UNITS.len() - 1 {
        value /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", value, UNITS[i])
}

/// 空闲探活线程：正常时每 45 秒打一次 Depth:0 PROPFIND；
/// 失败则每 10 秒重试，网络恢复后自动回到正常节奏。
/// 探测不带缓存、不影响界面，stop 置 true 就退出。
fn spawn_keepalive(dav: DavClient, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        loop {
            if stop.load(Ordering::SeqCst) {
                break;
            }
            let ok = dav.probe();
            let wait = if ok { 45u64 } else { 10u64 };
            // 分段睡眠，卸载时能在 1 秒内退出
            for _ in 0..wait {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    });
}

fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for path in [r"C:\Windows\Fonts\simhei.ttf", r"C:\Windows\Fonts\msyh.ttc"] {
        if let Ok(data) = std::fs::read(path) {
            let name = if path.ends_with("simhei.ttf") {
                "simhei"
            } else {
                "msyh"
            };
            fonts
                .font_data
                .insert(name.to_string(), egui::FontData::from_owned(data));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .push(name.to_string());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push(name.to_string());
        }
    }
    ctx.set_fonts(fonts);
}

fn app_icon() -> egui::IconData {
    egui::IconData {
        rgba: include_bytes!("../app.rgba").to_vec(),
        width: 64,
        height: 64,
    }
}

/// 关于窗口里显示的版本号，直接取 Cargo.toml
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 新版本下载页（蓝奏云）与提取码。提示条上直接把提取码写出来，省得用户再去翻文档
const LANZOU_PAGE: &str = "https://niustark.lanzoue.com/b00b64994f";
const LANZOU_CODE: &str = "9527";

/// 关于窗口里 GitHub 图标点开后的地址
const GITHUB_REPO: &str = "https://github.com/niustark/webdavmount";

/// GitHub 猫标位图：128×128 的裸 RGBA 数据，用 assets/github_icon_128.rgba 内嵌
/// （不引图片解码库，离线构建也不需要额外依赖）
const GITHUB_ICON_RGBA: &[u8] = include_bytes!("../assets/github_icon_128.rgba");
const GITHUB_ICON_SIZE: u32 = 128;

/// 把工作集还给系统。
/// 浏览目录 / 播放视频时会临时分配大块缓冲，Windows 默认不会主动收回，
/// 任务管理器里就会长期停在几百 MB；空闲时调一次即可明显回落，不影响后续使用。
fn trim_memory() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
        }
        #[link(name = "psapi")]
        extern "system" {
            fn EmptyWorkingSet(process: isize) -> i32;
        }
        unsafe {
            let _ = EmptyWorkingSet(GetCurrentProcess());
        }
    }
}

// ---------- 界面配色：浅灰底 + 白卡片 + 蓝色强调 ----------
/// 窗口/面板底色（浅灰），卡片浮在上面
const UI_BG: egui::Color32 = egui::Color32::from_rgb(0xF1, 0xF3, 0xF5);
/// 卡片、输入框、按钮的底色
const UI_CARD: egui::Color32 = egui::Color32::from_rgb(0xFF, 0xFF, 0xFF);
/// 分隔线与控件描边，比底色略深一点点
const UI_BORDER: egui::Color32 = egui::Color32::from_rgb(0xE3, 0xE6, 0xEB);
/// 主文字：偏冷的深灰，不用纯黑
const UI_TEXT: egui::Color32 = egui::Color32::from_rgb(0x1F, 0x23, 0x29);
/// 次要文字（地址、提示）
const UI_MUTED: egui::Color32 = egui::Color32::from_rgb(0x7A, 0x80, 0x89);
/// 强调蓝：选中项、主按钮、勾选框（与程序图标同一个蓝）
const UI_BLUE: egui::Color32 = egui::Color32::from_rgb(0x2B, 0x6C, 0xF6);
/// 主按钮悬停时稍深一档
const UI_BLUE_DARK: egui::Color32 = egui::Color32::from_rgb(0x1E, 0x5F, 0xE0);
/// 主按钮悬停时浅一档
const UI_BLUE_HOVER: egui::Color32 = egui::Color32::from_rgb(0x4A, 0x83, 0xF8);
/// 悬停描边：比常态深一点的灰（不掺蓝，保持按钮本来就是白底灰边）
const UI_BORDER_DARK: egui::Color32 = egui::Color32::from_rgb(0xD3, 0xD7, 0xDD);
/// 按钮悬停底色（浅灰）
const UI_HOVER_BG: egui::Color32 = egui::Color32::from_rgb(0xF2, 0xF3, 0xF5);
/// 按钮按下底色（再深一档）
const UI_PRESS_BG: egui::Color32 = egui::Color32::from_rgb(0xE8, 0xEA, 0xED);
/// 危险操作的红（删除这类不可逆动作），取自参考按钮 #F56C6C
const UI_DANGER: egui::Color32 = egui::Color32::from_rgb(0xF5, 0x6C, 0x6C);
/// 危险按钮悬停
const UI_DANGER_HOVER: egui::Color32 = egui::Color32::from_rgb(0xF7, 0x89, 0x89);
/// 滚动条手柄的三档灰（滚动条用 bg_fill，按钮用 weak_bg_fill，各管各的）
const UI_SCROLL: egui::Color32 = egui::Color32::from_rgb(0xC9, 0xCF, 0xD8);
const UI_SCROLL_HOVER: egui::Color32 = egui::Color32::from_rgb(0xB4, 0xBB, 0xC6);
const UI_SCROLL_ACTIVE: egui::Color32 = egui::Color32::from_rgb(0xA8, 0xB0, 0xBC);

/// 开关配色，取强调蓝
const SWITCH_BLUE: egui::Color32 = UI_BLUE;

/// 下拉弹层里的「选中项」用不透明主题蓝 + 白字，跟实心按钮是同一个蓝。
/// 全局的 selection.bg_fill 是半透明的（勾选框要透出底色才好看），只在弹层里覆盖。
fn combo_selection_style(ui: &mut egui::Ui) {
    let v = ui.visuals_mut();
    v.selection.bg_fill = UI_BLUE;
    v.selection.stroke = egui::Stroke::new(1.0_f32, egui::Color32::WHITE);
}

/// 这套配色对应的 Visuals
fn theme_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::light();

    v.panel_fill = UI_BG;
    v.window_fill = UI_CARD;
    v.extreme_bg_color = UI_CARD; // 输入框、下拉的内部底色
    v.faint_bg_color = egui::Color32::from_rgb(0xFA, 0xFB, 0xFC);
    v.window_stroke = egui::Stroke::new(1.0_f32, UI_BORDER);
    v.window_rounding = egui::Rounding::same(10.0);
    v.menu_rounding = egui::Rounding::same(8.0);
    // 选中文本用半透明蓝；勾选框也用它填色，所以饱和度给足一点
    v.selection.bg_fill = egui::Color32::from_rgba_unmultiplied(0x2B, 0x6C, 0xF6, 0xB4);
    v.selection.stroke = egui::Stroke::new(1.0_f32, UI_BLUE);
    v.hyperlink_color = UI_BLUE;

    // 普通按钮：不填底色，只有一圈 1px 描边，悬停才转浅灰，按下再深一档。
    // bg_fill 和 weak_bg_fill 要分开设：egui 的按钮取 weak_bg_fill，
    // 而滚动条手柄取 bg_fill，所以后者留一支中性灰，不能跟着透明。
    let wv = |bg: egui::Color32,
              weak: egui::Color32,
              border: egui::Color32,
              fg: egui::Color32|
     egui::style::WidgetVisuals {
        bg_fill: bg,
        weak_bg_fill: weak,
        bg_stroke: egui::Stroke::new(1.0_f32, border),
        rounding: egui::Rounding::same(6.0),
        fg_stroke: egui::Stroke::new(1.0_f32, fg),
        // 默认 1.0 会让按钮悬停时撑大一圈，看着抖，这里关掉
        expansion: 0.0,
    };
    v.widgets.noninteractive = wv(UI_BG, UI_BG, UI_BORDER, UI_TEXT);
    v.widgets.inactive = wv(UI_SCROLL, egui::Color32::TRANSPARENT, UI_BORDER, UI_TEXT);
    v.widgets.hovered = wv(UI_SCROLL_HOVER, UI_HOVER_BG, UI_BORDER_DARK, UI_TEXT);
    v.widgets.active = wv(UI_SCROLL_ACTIVE, UI_PRESS_BG, UI_BORDER_DARK, UI_TEXT);
    v.widgets.open = wv(UI_HOVER_BG, UI_HOVER_BG, UI_BORDER_DARK, UI_TEXT);
    v
}

/// 把主题套到并存的全部样式上。
/// 只用 ctx.set_style 会落在「默认样式」上，已经被建好的根 viewport 不认，
/// 所以主窗口第一帧还要再跑一次 all_styles_mut 才能真正生效。
fn apply_theme(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.visuals = theme_visuals();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.window_margin = egui::Margin::same(14.0);
    });
}

/// 实心底色按钮（蓝底板「新增挂载」「提交」、红底板「删除」）。
/// 自己画是为了让悬停/按下能换挡，egui 的 Button::fill 一旦写死就不会随交互变。
struct SolidButton {
    text: String,
    size: egui::Vec2,
    base: egui::Color32,
    hover: egui::Color32,
    pressed: egui::Color32,
}

impl SolidButton {
    fn primary(text: &str, size: egui::Vec2) -> Self {
        Self {
            text: text.to_string(),
            size,
            base: UI_BLUE,
            hover: UI_BLUE_HOVER,
            pressed: UI_BLUE_DARK,
        }
    }
    fn danger(text: &str, size: egui::Vec2) -> Self {
        Self {
            text: text.to_string(),
            size,
            base: UI_DANGER,
            hover: UI_DANGER_HOVER,
            pressed: UI_DANGER,
        }
    }
}

impl egui::Widget for SolidButton {
    fn ui(self, ui: &mut egui::Ui) -> egui::Response {
        let (rect, resp) = ui.allocate_exact_size(self.size, egui::Sense::click());
        if ui.is_rect_visible(rect) {
            let fill = if resp.is_pointer_button_down_on() {
                self.pressed
            } else if resp.hovered() {
                self.hover
            } else {
                self.base
            };
            let p = ui.painter();
            p.rect_filled(rect, 6.0, fill);
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                &self.text,
                egui::FontId::proportional(15.0),
                egui::Color32::WHITE,
            );
        }
        if resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        resp
    }
}

/// 白色卡片：主窗口里每个挂载条目一张
fn card_frame() -> egui::Frame {
    egui::Frame::none()
        .fill(UI_CARD)
        .stroke(egui::Stroke::new(1.0_f32, UI_BORDER))
        .rounding(egui::Rounding::same(8.0))
        .inner_margin(egui::Margin::symmetric(12.0, 10.0))
        // 一层很淡的投影，让白卡片从浅灰底上浮起来
        .shadow(egui::epaint::Shadow {
            offset: egui::vec2(0.0, 1.0),
            blur: 6.0,
            spread: 0.0,
            color: egui::Color32::from_black_alpha(10),
        })
}

/// 仿 iOS 的滑动开关：整块可点，带滑动动画
fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let size = egui::vec2(38.0, 20.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let bg = if *on {
        SWITCH_BLUE
    } else {
        egui::Color32::from_rgb(0xD3, 0xD7, 0xDD)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, size.y * 0.5, bg);
    let r = size.y * 0.5 - 2.5;
    let x = egui::lerp((rect.left() + size.y * 0.5)..=(rect.right() - size.y * 0.5), t);
    painter.circle_filled(egui::pos2(x, rect.center().y), r, egui::Color32::WHITE);
    resp
}

/// 一行「文字 …… 开关 开/关」，开关统一贴右
fn toggle_row(ui: &mut egui::Ui, text: &str, on: &mut bool) -> bool {
    // 菜单弹层默认是纵向布局，这里自己开一行，保证「文字 开关 开/关」在一行
    // 文字列固定宽度，短的那行补空格，两行开关才能对齐
    const LABEL_W: f32 = 104.0;
    const GAP: f32 = 6.0;
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let left = ui.cursor().min.x;
        ui.label(text);
        let switch_x = (left + LABEL_W).max(ui.cursor().min.x + GAP);
        if switch_x > ui.cursor().min.x {
            ui.add_space(switch_x - ui.cursor().min.x);
        }
        changed = toggle(ui, on).changed();
        ui.add_space(8.0);
        ui.label(if *on { "开" } else { "关" });
    });
    changed
}

/// 菜单按钮用的三横杆图标，运行时画进一张 28×28 的纹理
fn hamburger_texture(ctx: &egui::Context) -> egui::TextureHandle {
    let w = 28usize;
    let h = 28usize;
    let mut pixels = vec![egui::Color32::TRANSPARENT; w * h];
    // 三条横杆跟按钮文字同一个灰，不再用彩色
    let gray = egui::Color32::from_rgb(120, 120, 125);
    let bars = [gray; 3];
    let bar_w = 22usize;
    let bar_h = 5usize;
    let gap = 3usize;
    let total_h = bar_h * 3 + gap * 2;
    let x0 = (w - bar_w) / 2;
    let y0 = (h - total_h) / 2;
    for (i, color) in bars.iter().enumerate() {
        let top = y0 + i * (bar_h + gap);
        for y in top..top + bar_h {
            for x in x0..x0 + bar_w {
                pixels[y * w + x] = *color;
            }
        }
    }
    let image = egui::ColorImage {
        size: [w, h],
        pixels,
    };
    ctx.load_texture("hamburger", image, egui::TextureOptions::LINEAR)
}

/// 失败提示统一用这个红色
const RED: egui::Color32 = egui::Color32::from_rgb(220, 38, 38);

/// 更新检查的状态，检查在工作线程里跑，结果回写到这里。
/// 刻意没有「失败」态：查不到就当没这回事，界面上一律不提示。
#[derive(Clone, Debug)]
enum UpdateState {
    Idle,
    Checking,
    UpToDate,
    Available(update::UpdateInfo),
}

struct App {
    instances: Vec<MountInstance>,
    running: HashMap<String, Mounted>,
    /// 设置窗里的校验提示，几秒后自动消失
    editor_error: Option<(String, Instant)>,
    /// 每个挂载条目自己的失败提示，显示在卡片里，几秒后自动消失
    card_errors: HashMap<String, (String, Instant)>,
    editing: Option<MountInstance>,
    show_editor: bool,
    new_item: bool,

    settings: GlobalSettings,
    /// 开机启动（对应注册表 Run 项）
    autostart: bool,
    /// 启动后是否已经居中过窗口（前几帧可能还拿不到显示器尺寸）
    centered: bool,
    /// 上次回收工作集的时间
    last_trim: Instant,
    /// 菜单按钮的三横杆图标纹理
    hamburger: Option<egui::TextureHandle>,
    /// 工具栏菜单弹层是否展开
    menu_open: bool,
    /// 启动帧计数：用来在窗口真正建好后再按设置决定是否隐藏
    startup_frames: u32,
    /// 主题是否已经在主窗口套过一遍
    themed: bool,
    /// 设置窗从打开起经过的帧数。第 1 帧 egui 还没量到真实尺寸，
    /// 不能拿这一帧的位置去钉窗口，否则整窗会歪着显示。
    editor_frames: u32,
    /// 设置窗钉住的位置（量到真实尺寸后算一次，之后不动）
    editor_pos: Option<egui::Pos2>,
    /// 钉位置时主窗口的逻辑尺寸，用来发现 DPI 变化导致的尺寸变化
    editor_screen: Option<egui::Vec2>,
    /// 进程启动时刻：更新检查按「启动 10 秒后」触发，跟帧率无关
    started_at: Instant,
    /// 更新检查状态（工作线程写入，界面读取）
    update_shared: Arc<Mutex<UpdateState>>,
    /// 是否已经做过启动时的那次自动检查
    auto_checked: bool,
    /// 关于窗口是否打开（托盘右键「关于」唤出）
    show_about: bool,
    /// GitHub 猫标纹理，首次打开关于窗口时创建
    github_icon: Option<egui::TextureHandle>,
    /// 每个挂载的空闲探活开关，卸载时置 true 让线程退出
    keepalive: HashMap<String, Arc<AtomicBool>>,
}

impl App {
    fn new() -> Self {
        let instances = load_config();
        let mut app = Self {
            instances,
            running: HashMap::new(),
            editor_error: None,
            card_errors: HashMap::new(),
            editing: None,
            show_editor: false,
            new_item: false,

            settings: load_settings(),
            autostart: autostart_enabled(),
            centered: false,
            last_trim: Instant::now(),
            hamburger: None,
            menu_open: false,
            startup_frames: 0,
            themed: false,
            editor_frames: 0,
            editor_pos: None,
            editor_screen: None,
            started_at: Instant::now(),
            update_shared: Arc::new(Mutex::new(UpdateState::Idle)),
            auto_checked: false,
            show_about: false,
            github_icon: None,
            keepalive: HashMap::new(),
        };
        let cache_dir = app.settings.cache_dir.clone();
        for inst in &mut app.instances {
            inst.cache_dir = cache_dir.clone();
        }
        // 要恢复的挂载 = 勾了「启动时自动挂载」的 + 上次退出时还挂着的（需开着恢复开关）
        let restore_ids = if app.settings.restore_mounts {
            app.settings.last_mounted.clone()
        } else {
            Vec::new()
        };
        let todo: Vec<MountInstance> = app
            .instances
            .iter()
            .filter(|i| i.auto_mount || restore_ids.iter().any(|x| x == &i.id))
            .cloned()
            .collect();
        for inst in todo {
            app.mount(&inst);
        }
        app.sync_last_mounted();
        app
    }

    /// 记录当前挂载集合，退出/重启后据此恢复
    fn sync_last_mounted(&mut self) {
        let mut ids: Vec<String> = self.running.keys().cloned().collect();
        ids.sort();
        let mut old = self.settings.last_mounted.clone();
        old.sort();
        if ids != old {
            self.settings.last_mounted = ids;
            save_settings(&self.settings);
        }
    }

    fn mount(&mut self, inst: &MountInstance) {
        if self.running.contains_key(&inst.id) {
            return;
        }
        // 挂载前统一套用全局缓存设置，保证改完立刻生效
        let mut inst = inst.clone();
        inst.cache_dir = self.settings.cache_dir.clone();
        match start_instance(&inst) {
            Ok(mounted) => {
                tray::log(&format!("挂载 {} 成功 -> {}:", inst.name, mounted.drive));
                self.card_errors.remove(&inst.id);
                // 空闲探活：45 秒一次 Depth:0 PROPFIND，断网后短间隔重试，
                // 网络恢复即自动续上，不需要用户手动重挂
                let stop = Arc::new(AtomicBool::new(false));
                spawn_keepalive(mounted.dav.clone(), stop.clone());
                self.keepalive.insert(inst.id.clone(), stop);
                self.running.insert(inst.id.clone(), mounted);
            }
            Err(e) => {
                tray::log(&format!("挂载 {} 失败: {}", inst.name, e));
                self.card_errors
                    .insert(inst.id.clone(), (format!("挂载失败: {}", e), Instant::now()));
            }
        }
    }

    fn unmount(&mut self, id: &str) {
        if let Some(flag) = self.keepalive.remove(id) {
            flag.store(true, Ordering::SeqCst);
        }
        if let Some(mut mounted) = self.running.remove(id) {
            stop_instance(&mut mounted);
        }
    }

    /// 退出程序前把所有挂载停掉。
    /// 不这么做的话 subst 盘符会留在会话里，「此电脑」里就挂着打不开的本地磁盘。
    fn unmount_all(&mut self) {
        let ids: Vec<String> = self.running.keys().cloned().collect();
        for id in ids {
            self.unmount(&id);
        }
    }

    fn instance(&self, id: &str) -> Option<&MountInstance> {
        self.instances.iter().find(|x| x.id == id)
    }

    /// 自动选择盘符时预览会用哪个盘符，方便确认
    fn auto_drive_preview(&self) -> Option<char> {
        available_drives().first().copied()
    }


    /// 清掉过期的临时提示，并请求重绘让它们按时消失
    fn tick_messages(&mut self, ctx: &egui::Context) {
        const TTL: Duration = Duration::from_secs(4);
        let mut alive = false;
        if let Some((_, at)) = &self.editor_error {
            if at.elapsed() > TTL {
                self.editor_error = None;
            } else {
                alive = true;
            }
        }
        self.card_errors
            .retain(|_, (_, at)| at.elapsed() <= TTL);
        if !self.card_errors.is_empty() {
            alive = true;
        }
        if alive {
            ctx.request_repaint_after(Duration::from_millis(300));
        }
    }

    fn editor_ui(&mut self, ctx: &egui::Context) {
        if !self.show_editor {
            return;
        }
        let Some(edit) = self.editing.as_mut() else {
            return;
        };
        let mut save = false;
        let mut cancel = false;
        let mut drives = available_drives();
        if !drives.contains(&edit.drive_letter) {
            drives.push(edit.drive_letter);
            drives.sort_unstable();
        }

        // 位置分两步定：先 anchor 估，量到真实尺寸后再用 fixed_pos 钉死。
        // 直接在第一帧把位置钉死会歪——那一帧 egui 还没量过这个窗口的大小，
        // anchor 是按默认尺寸算的，估出来的左上角根本不是真正的居中点；
        // 而第二次打开时 egui 已经记住了尺寸，所以看起来「再点一下就居中了」。
        let screen = ctx.screen_rect();
        let screen_ok = screen.width() > 200.0 && screen.height() > 150.0;
        // DPI 变化（把窗口拖到另一块缩放不同的显示器）会改主窗口的逻辑尺寸，
        // 这时之前钉的位置就偏了，需要按新尺寸重新居中
        let screen_moved = self.editor_screen.is_some_and(|s| s != screen.size());
        if screen_moved && screen_ok {
            self.editor_pos = None;
        }
        let mut win = egui::Window::new("挂载盘设置")
            .collapsible(false)
            .resizable(false);
        win = match self.editor_pos {
            Some(p) => win.fixed_pos(p),
            // 尺寸还没量到之前先交给 anchor 每帧重算：尺寸一变位置跟着修正，
            // 不会像 fixed_pos 那样把第一次估歪的坐标固定住
            None if screen_ok => win.anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO),
            None => win,
        };
        let shown = win.show(ctx, |ui| {
                // 内容列宽：URL 框、账号密码行、盘符下拉框统一用它，保证左右对齐
                let field_w = 360.0;
                // 统一控件高度：下拉框按 interact_size.y 撑高
                ui.spacing_mut().interact_size.y = 26.0;
                // 宽度定死：只设 min_width 时窗口会按每帧内容宽度重新裁一次，
                // 配合 anchor 居中就表现为整窗左右来回晃，set_width 同时压住上限
                ui.set_width(field_w + 40.0);
                let spacing = ui.spacing().item_spacing.x;
                // 量出「账号」「密码」标签的宽度，后面几行都按这套尺寸排版，
                // 使盘符下拉、URL 输入框与账号/密码输入框左右两端完全对齐
                let label_w = |ui: &egui::Ui, text: &str| {
                    let font = egui::TextStyle::Body.resolve(ui.style());
                    ui.painter()
                        .layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE)
                        .size()
                        .x
                };
                let l1 = label_w(ui, "账号");
                let l2 = label_w(ui, "密码");
                let input_w = ((field_w - l1 - l2 - spacing * 3.0) / 2.0).max(70.0);
                // 账号输入框的左缩进 = 账号标签宽 + 一个间距
                let indent = l1 + spacing;
                // 单列输入框宽度：从账号输入框左端一直铺到密码输入框右端。
                // 公式里算上「密码」标签前后的两个间距，URL 框右边缘才能和密码框右边缘
                // 落在同一条竖线上（之前少算一个间距，右边缘差 8px）
                let col_w = input_w * 2.0 + spacing * 2.0 + l2;
                let row_h = 26.0;
                // 名称框和盘符下拉统一用这个外宽：输入框靠 add_sized 精确占位，
                // 下拉靠 ComboBox::width（它算出来的外宽正好等于给它的数），两边才能真对齐
                const FIELD_W: f32 = 196.0;
                const FIELD_H: f32 = 30.0;
                // 名称输入框的实际矩形，盘符下拉要跟它等宽、左端对齐
                let mut name_rect = egui::Rect::NOTHING;
                ui.horizontal(|ui| {
                    ui.label("名称");
                    let name_edit = ui.add_sized(
                        [FIELD_W, FIELD_H],
                        egui::TextEdit::singleline(&mut edit.name)
                            .margin(egui::Margin::symmetric(6.0, 6.0)),
                    );
                    name_rect = name_edit.rect;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.checkbox(&mut edit.auto_mount, "程序启动时自动挂载");
                    });
                });
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("盘符");
                    // 下拉框跟上一行的「名称」输入框等宽、左端对齐。
                    // add_space 之前布局已经自动推进了一个 item_spacing.x，
                    // 所以这里要把这 8 扣掉，否则下拉整体比名称框右移 8，右边缘对不上
                    let spacing_x = ui.spacing().item_spacing.x;
                    let has_name = name_rect.width() > 1.0;
                    let gap = if has_name {
                        (name_rect.min.x - ui.cursor().min.x - spacing_x).max(0.0)
                    } else {
                        (indent - label_w(ui, "盘符") - spacing_x).max(0.0)
                    };
                    // 宽度直接跟着名称框的实际外框走（ComboBox 的 width 就是外框宽），
                    // 这样不管 TextEdit 实际算出多少，两边一定等宽
                    let combo_w = if has_name { name_rect.width() } else { col_w };
                    ui.add_space(gap);
                    let combo_out = egui::ComboBox::from_id_salt("drive")
                        .selected_text(if edit.auto_drive {
                            "自动选择".to_string()
                        } else {
                            format!("{}:", edit.drive_letter)
                        })
                        .width(combo_w)
                        .show_ui(ui, |ui| {
                            combo_selection_style(ui);
                            if ui.selectable_label(edit.auto_drive, "自动选择").clicked() {
                                edit.auto_drive = true;
                            }
                            for c in drives {
                                if ui
                                    .selectable_label(
                                        !edit.auto_drive && edit.drive_letter == c,
                                        format!("{}:", c),
                                    )
                                    .clicked()
                                {
                                    edit.auto_drive = false;
                                    edit.drive_letter = c;
                                }
                            }
                        });
                    // 一次性量一下两个框的实际矩形，写进 tray.log，方便核对是否真对齐
                    {
                        static ONCE: std::sync::Once = std::sync::Once::new();
                        let r = combo_out.response.rect;
                        ONCE.call_once(|| {
                            tray::log(&format!(
                                "[layout] name {:.1}..{:.1} (w {:.1}) | combo {:.1}..{:.1} (w {:.1})",
                                name_rect.min.x,
                                name_rect.max.x,
                                name_rect.width(),
                                r.min.x,
                                r.max.x,
                                r.width()
                            ));
                        });
                    }
                });
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(6.0);

                ui.horizontal(|ui| {
                    ui.label("WebDAV 服务器地址");
                    // 证书开关收进这一行的右侧（原来独占一行，太占高度）。
                    // 提示要挂在每个控件自己身上：挂在整行上会被子控件挡住，
                    // egui 只把 hover 给最上层那个 widget
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        const TIP: &str = "给自签名 / 不受信任证书的服务器放行，例如群晖 5006 的自签 HTTPS。\n\
                                            只对这一个挂载生效，提交后需要重新挂载才会用上。\n\
                                            打开后不再校验证书，公网盘不要开。";
                        ui.label(if edit.allow_bad_cert { "开" } else { "关" })
                            .on_hover_text(TIP);
                        toggle(ui, &mut edit.allow_bad_cert).on_hover_text(TIP);
                        ui.label("允许不受信任的证书").on_hover_text(TIP);
                    });
                });
                ui.horizontal(|ui| {
                    ui.add_space(indent);
                    ui.add_sized(
                        [col_w, row_h],
                        egui::TextEdit::singleline(&mut edit.webdav_url)
                            .hint_text("例：https://主机:端口/路径")
                            .margin(egui::Margin::symmetric(6.0, 4.0)),
                    );
                });
                // 认证方式：界面上直接选，不用再手改 config.json。
                // 右侧边缘跟上面 URL 框同一条竖线（标签宽了就把下拉框相应收窄）
                ui.horizontal(|ui| {
                    ui.label("认证方式");
                    let lw = label_w(ui, "认证方式");
                    let combo_w = (col_w - (lw - l1)).max(120.0);
                    let current = AuthMode::parse(&edit.auth);
                    egui::ComboBox::from_id_salt("auth_mode")
                        .selected_text(current.label())
                        .width(combo_w)
                        .show_ui(ui, |ui| {
                            combo_selection_style(ui);
                            for mode in AuthMode::ALL.iter() {
                                let tip = match mode {
                                    AuthMode::Basic => "最常见的 WebDAV 认证，123 网盘、坚果云、群晖都用它",
                                    AuthMode::Digest => "先收 401 再按质询算摘要，支持 MD5 / MD5-sess；老式 NAS 常见",
                                    AuthMode::Bearer => "直接带 Authorization: Bearer <token>，少数云服务用",
                                    AuthMode::Cert => "双向 TLS：指定 PEM 证书与私钥，可再加一个私钥口令",
                                };
                                if ui
                                    .selectable_label(current == *mode, mode.label())
                                    .on_hover_text(tip)
                                    .clicked()
                                {
                                    edit.auth = mode.key().to_string();
                                }
                            }
                        });
                });
                ui.add_space(4.0);

                // 账号密码 / 令牌 / 客户端证书，按选中的认证方式切换
                match AuthMode::parse(&edit.auth) {
                    AuthMode::Bearer => {
                        ui.horizontal(|ui| {
                            ui.label("令牌");
                            let lw = label_w(ui, "令牌");
                            let w = (col_w - (lw - l1)).max(120.0);
                            ui.add_sized(
                                [w, row_h],
                                egui::TextEdit::singleline(&mut edit.token)
                                    .password(true)
                                    .hint_text("Bearer token")
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            )
                            .on_hover_text("只存在本机 secrets.bin（DPAPI 加密），不会写进 config.json");
                        });
                    }
                    AuthMode::Cert => {
                        ui.horizontal(|ui| {
                            ui.label("证书文件");
                            let lw = label_w(ui, "证书文件");
                            let w = (col_w - (lw - l1) - 62.0).max(80.0);
                            ui.add_sized(
                                [w, row_h],
                                egui::TextEdit::singleline(&mut edit.cert_path)
                                    .hint_text("PEM（证书 + 私钥）路径")
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                            if ui.add_sized([54.0, row_h], egui::Button::new("浏览")).clicked() {
                                if let Some(p) = rfd::FileDialog::new()
                                    .add_filter("证书 / 私钥", &["pem", "crt", "key", "p12", "pfx"])
                                    .pick_file()
                                {
                                    edit.cert_path = p.to_string_lossy().to_string();
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label("证书口令");
                            let lw = label_w(ui, "证书口令");
                            let w = (col_w - (lw - l1)).max(120.0);
                            ui.add_sized(
                                [w, row_h],
                                egui::TextEdit::singleline(&mut edit.cert_password)
                                    .password(true)
                                    .hint_text("私钥口令，没有就留空")
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                        });
                    }
                    _ => {
                        ui.horizontal(|ui| {
                            // 这一行的总宽度与上面两行一致：账号输入框左端、密码输入框右端各为边界
                            ui.label("账号");
                            ui.add_sized(
                                [input_w, row_h],
                                egui::TextEdit::singleline(&mut edit.user)
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                            ui.label("密码");
                            ui.add_sized(
                                [input_w, row_h],
                                egui::TextEdit::singleline(&mut edit.password)
                                    .password(true)
                                    .margin(egui::Margin::symmetric(6.0, 4.0)),
                            );
                        });
                    }
                }
                ui.add_space(10.0);

                // 校验提示放在本窗口里，几秒后自动消失
                if let Some((msg, _)) = &self.editor_error {
                    ui.label(egui::RichText::new(msg).color(RED));
                    ui.add_space(6.0);
                }

                // 两个按钮加大并靠右并排，间距收紧
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::vec2(94.0, 32.0);
                        if ui.add(SolidButton::primary("提交", btn)).clicked() {
                            save = true;
                        }
                        if ui.add_sized(btn, egui::Button::new("取消")).clicked() {
                            cancel = true;
                        }
                    });
                });
            });

        if let Some(r) = shown {
            let rect = r.response.rect;
            self.editor_frames = self.editor_frames.saturating_add(1);
            // 第 1 帧的 rect 是按默认尺寸估的、不可信；从第 2 帧起才是真实尺寸，
            // 这时才用「屏幕中心 - 半个窗口」算出精确居中点并钉住。
            if self.editor_pos.is_none() && self.editor_frames >= 2 && screen_ok {
                self.editor_pos = Some(screen.center() - rect.size() / 2.0);
                self.editor_screen = Some(screen.size());
                // 钉住的位置要立刻生效，补一帧重绘
                ctx.request_repaint();
            }
        }

        if cancel {
            self.show_editor = false;
            self.editing = None;
        }
        if save {
            let mut item = self.editing.take().unwrap();
            item.normalize();
            item.webdav_url = normalize_webdav_url(&item.webdav_url);
            item.cache_dir = self.settings.cache_dir.clone();
            if item.webdav_url.trim().is_empty() {
                self.editor_error = Some(("服务器地址不能为空".to_string(), Instant::now()));
                self.editing = Some(item);
            } else if AuthMode::parse(&item.auth) == AuthMode::Cert
                && item.cert_path.trim().is_empty()
            {
                self.editor_error =
                    Some(("选「客户端证书」时得指定 PEM 证书文件".to_string(), Instant::now()));
                self.editing = Some(item);
            } else if AuthMode::parse(&item.auth) == AuthMode::Bearer && item.token.trim().is_empty() {
                self.editor_error = Some(("选「Bearer」时得填令牌".to_string(), Instant::now()));
                self.editing = Some(item);
            } else if self.instances.iter().any(|x| {
                x.id != item.id
                    && !x.auto_drive
                    && !item.auto_drive
                    && x.drive_letter == item.drive_letter
            }) {
                self.editor_error = Some(("该盘符已被其他挂载占用".to_string(), Instant::now()));
                self.editing = Some(item);
            } else {
                // 服务器地址 / 账号 / 认证方式变了，就等于换了个账号：
                // 旧缓存里装的是别人的目录和文件，留着只会让人看到错的内容
                let account_changed = self
                    .instances
                    .iter()
                    .find(|x| x.id == item.id)
                    .map(|old| {
                        old.webdav_url != item.webdav_url
                            || old.user != item.user
                            || old.auth != item.auth
                    })
                    .unwrap_or(false);
                // 列表里可能整条被替换，缓存路径这几个值先留一份
                let cache_dir = item.cache_dir.clone();
                let item_id = item.id.clone();
                let item_name = item.name.clone();
                if self.new_item {
                    self.instances.insert(0, item);
                } else if let Some(pos) = self.instances.iter().position(|x| x.id == item_id) {
                    self.instances[pos] = item;
                }
                save_config(&self.instances);
                if account_changed {
                    clear_caches(&cache_dir, &item_id, &item_name);
                }
                self.editor_error = None;
                self.show_editor = false;
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 主题必须在主窗口第一帧再套一遍：启动时在 creator 里设的样式只落到默认样式上，
        // 已被建好的根 viewport 不认，会出现「按钮还是系统默认灰」的现象。
        if !self.themed {
            self.themed = true;
            apply_theme(ctx);
        }

        // 首次显示时把窗口摆到桌面正中；刚启动那一两帧还拿不到显示器尺寸。
        // 注意：窗口按设置「启动后隐藏」时 egui 永远拿不到显示器尺寸，
        // 所以试到第 20 帧就放弃，不能一直 request_repaint（否则界面线程空转 100% CPU）。
        if !self.centered {
            if let Some(cmd) = egui::ViewportCommand::center_on_screen(ctx) {
                ctx.send_viewport_cmd(cmd);
                self.centered = true;
            } else if self.startup_frames > 20 {
                self.centered = true;
            } else {
                ctx.request_repaint();
            }
        }

        // 按设置决定启动后是否只留在托盘里。等窗口真正建好再隐藏，避免首帧指令被丢掉
        self.startup_frames = self.startup_frames.saturating_add(1);
        if self.startup_frames == 3 && self.settings.start_hidden && tray::icon_ok() {
            tray::log("按设置启动后隐藏窗口");
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // 点窗口的 × 只是收进托盘，程序继续在后台挂载；
        // 只有托盘菜单里的「退出」才真正结束进程。
        if tray::quit_requested() {
            tray::log("收到退出请求，先卸载所有挂载再退出");
            // 托盘那边 5 秒后会强杀进程兜底，所以清理必须抢在前面做完
            self.unmount_all();
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        } else if ctx.input(|i| i.viewport().close_requested()) {
            if tray::icon_ok() {
                tray::log("点 × 收进托盘");
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                // egui 的隐藏命令偶尔不生效（窗口还在原地），再用 Win32 兜一层
                tray::hide_main_window();
            } else {
                // 托盘图标没建起来时不让窗口消失，否则就再也点不回来了
                tray::log("点 × 但托盘图标不可用，直接退出");
            }
        }

        // 主窗口里点右键 = 直接退出程序（关表单、开着关于窗口时不触发）
        if !self.show_editor && !self.show_about {
            let right_clicked = ctx.input(|i| i.pointer.secondary_clicked());
            if right_clicked {
                let inside = ctx
                    .input(|i| i.pointer.interact_pos())
                    .is_some_and(|p| ctx.screen_rect().contains(p));
                if inside {
                    tray::log("主窗口点右键，直接退出");
                    tray::request_quit();
                }
            }
        }

        // 启动约 10 秒后查一次新版本：只查一次，失败静默，不写任何文件
        if !self.auto_checked && self.started_at.elapsed() >= Duration::from_secs(10) {
            self.auto_checked = true;
            if self.settings.auto_check_update && !self.settings.update_manifest_url.trim().is_empty() {
                let manifest = self.settings.update_manifest_url.clone();
                let page = if self.settings.update_page_url.trim().is_empty() {
                    LANZOU_PAGE.to_string()
                } else {
                    self.settings.update_page_url.clone()
                };
                let shared = self.update_shared.clone();
                let repaint_ctx = ctx.clone();
                std::thread::spawn(move || {
                    if let Ok(mut state) = shared.lock() {
                        *state = UpdateState::Checking;
                    }
                    // 主源连不上时自动换镜像，避免国内网络下永远查不到新版本
                    let candidates = [manifest.as_str(), update::MANIFEST_MIRROR];
                    let result = update::check_any(&candidates, &page);
                    // 失败只写日志，界面上不弹任何提示：没网/镜像抽风都很正常，
                    // 挂在那里一条黄条只会让人以为程序坏了
                    if let Err(e) = &result {
                        tray::log(&format!("检查更新失败（已忽略）: {e}"));
                    }
                    if let Ok(mut state) = shared.lock() {
                        *state = match result {
                            Ok(Some(info)) => UpdateState::Available(info),
                            Ok(None) => UpdateState::UpToDate,
                            Err(_) => UpdateState::Idle,
                        };
                    }
                    repaint_ctx.request_repaint();
                });
            }
        }

        let mut actions: Vec<(String, &'static str)> = Vec::new();

        egui::CentralPanel::default().show(ctx, |ui| {
            // 竖向挨紧：默认每两个控件之间塞 8，这里收到 4，
            // 分隔线上下一共能省掉二十来个像素
            ui.spacing_mut().item_spacing.y = 4.0;
            // 第一行：整行从右往左排——最右菜单按钮，「更改」紧贴在它左边（间距走
            // item_spacing.x = 8，跟卡片里按钮之间的距离完全一致），缓存路径框吃满
            // 剩下的宽度，最左才是「新增挂载」
            ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.hamburger.is_none() {
                        self.hamburger = Some(hamburger_texture(ui.ctx()));
                    }
                    let icon = self.hamburger.as_ref().unwrap().clone();
                    let button = egui::Button::image(
                        egui::Image::new((icon.id(), egui::vec2(20.0, 20.0))),
                    )
                    .frame(true)
                    .rounding(5.0)
                    // 图标 20 + 上下 padding 6+6 = 32，跟「新增挂载」「更改」齐平
                    .min_size(egui::vec2(34.0, 32.0));
                    let resp = ui.add(button);
                    if resp.clicked() {
                        self.menu_open = !self.menu_open;
                    }
                    if self.menu_open {
                        // 自己摆位置：弹层右边缘跟按钮右边缘对齐
                        const MENU_W: f32 = 172.0;
                        let pos = egui::pos2(
                            resp.rect.right() - MENU_W,
                            resp.rect.bottom() + 4.0,
                        );
                        let area = egui::Area::new(egui::Id::new("toolbar_menu"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(pos)
                            .show(ui.ctx(), |ui| {
                                egui::Frame::popup(ui.style()).show(ui, |ui| {
                                    ui.set_width(MENU_W);
                                    if toggle_row(ui, "开机启动", &mut self.autostart) {
                                        set_autostart(self.autostart);
                                        self.autostart = autostart_enabled();
                                    }
                                    ui.add_space(4.0);
                                    if toggle_row(
                                        ui,
                                        "启动后隐藏窗口",
                                        &mut self.settings.start_hidden,
                                    ) {
                                        save_settings(&self.settings);
                                    }
                                });
                            });
                        // 点别处或按 Esc 收起
                        let menu_rect = area.response.rect;
                        let ctx = ui.ctx().clone();
                        let clicked_out = ctx.input(|i| i.pointer.any_click())
                            && ctx.input(|i| i.pointer.interact_pos()).is_some_and(|p| {
                                !menu_rect.contains(p) && !resp.rect.contains(p)
                            });
                        if clicked_out || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                            self.menu_open = false;
                        }
                    }

                // 「更改」：紧挨菜单按钮，中间只有 8 的 item_spacing
                if ui
                    .add_sized(
                        [56.0, 32.0],
                        egui::Button::new(egui::RichText::new("更改").size(16.0)),
                    )
                    .clicked()
                {
                    let mut dialog = rfd::FileDialog::new();
                    if Path::new(&self.settings.cache_dir).is_dir() {
                        dialog = dialog.set_directory(&self.settings.cache_dir);
                    }
                    if let Some(dir) = dialog.pick_folder() {
                        self.settings.cache_dir = dir.to_string_lossy().into_owned();
                    }
                }

                // 缓存路径框：把中间剩下的宽度全吃掉，别留一大片空白
                // （预留标签 ~60、新增挂载 96，再留两条 8 的间距）
                let edit_w = (ui.available_width() - 60.0 - 96.0 - 16.0).max(140.0);
                ui.add_sized(
                    [edit_w, 26.0],
                    egui::TextEdit::singleline(&mut self.settings.cache_dir)
                        .margin(egui::Margin::symmetric(5.0, 4.0)),
                );
                ui.label(egui::RichText::new("缓存路径").color(UI_MUTED));

                if ui
                    .add(SolidButton::primary("新增挂载", egui::vec2(96.0, 32.0)))
                    .clicked()
                {
                    actions.push((String::new(), "new"));
                }
            });
            });

            // 有新版本时在最上面挂一条提示：点它直接打开下载页，提取码直接写在提示里
            let available = match self.update_shared.lock() {
                Ok(state) => match &*state {
                    UpdateState::Available(info) => Some(info.clone()),
                    _ => None,
                },
                Err(_) => None,
            };
            if let Some(info) = available {
                let text = format!(
                    "发现新版本 v{} · 点击下载（蓝奏云提取码 {}）",
                    info.version, LANZOU_CODE
                );
                egui::Frame::none()
                    .fill(egui::Color32::from_rgb(0xFF, 0xF4, 0xF4))
                    .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(0xF3, 0xC9, 0xC9)))
                    .rounding(6.0)
                    .inner_margin(egui::Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        let resp = ui.add(
                            egui::Label::new(
                                egui::RichText::new(text)
                                    .size(15.0)
                                    .color(egui::Color32::from_rgb(178, 34, 34)),
                            )
                            .sense(egui::Sense::click()),
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let resp = if info.notes.trim().is_empty() {
                            resp
                        } else {
                            resp.on_hover_text(&info.notes)
                        };
                        if resp.clicked() {
                            let _ = update::open_url(&info.url);
                        }
                    });
                ui.add_space(6.0);
            }


            // 上传任务区：有上传才出现，显示进度条 / 速度 / 剩余时间
            let uploads = crate::upload::global().snapshot();
            if !uploads.is_empty() {
                ui.add_space(2.0);
                for task in &uploads {
                    let frac = if task.total == 0 {
                        0.0
                    } else {
                        (task.sent as f64 / task.total as f64) as f32
                    };
                    let (title_color, status_text) = match task.status {
                        crate::upload::Status::Running => (
                            egui::Color32::from_rgb(0x25, 0x63, 0xEB),
                            format!(
                                "{} / {}  ·  {}/s  ·  剩余 {}",
                                human(task.sent),
                                human(task.total),
                                human(task.speed as u64),
                                match task.eta_secs {
                                    Some(s) if s < 3600 => format!("{}秒", s),
                                    Some(s) => format!("{}分{}秒", s / 60, s % 60),
                                    None => "计算中".to_string(),
                                }
                            ),
                        ),
                        crate::upload::Status::Done => (
                            egui::Color32::from_rgb(0x12, 0xA1, 0x50),
                            format!("已完成 · {}", human(task.total)),
                        ),
                        crate::upload::Status::Failed => (
                            RED,
                            format!("上传失败：{}", task.error),
                        ),
                    };
                    egui::Frame::none()
                        .fill(egui::Color32::from_rgb(0xF8, 0xFA, 0xFC))
                        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgb(0xE2, 0xE8, 0xF0)))
                        .rounding(6.0)
                        .inner_margin(egui::Margin::symmetric(10.0, 6.0))
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(&task.name)
                                        .size(14.0)
                                        .strong()
                                        .color(title_color),
                                );
                                ui.label(
                                    egui::RichText::new(format!("→ {}", task.mount))
                                        .size(12.0)
                                        .color(UI_MUTED),
                                );
                            });
                            let bar = egui::ProgressBar::new(frac)
                                .show_percentage()
                                .desired_height(10.0);
                            ui.add(bar);
                            ui.label(egui::RichText::new(&status_text).size(12.0).color(UI_MUTED));
                        });
                    ui.add_space(3.0);
                }
            }

            ui.separator();

            // 全局状态行已去掉，失败提示只在对应卡片 / 设置窗里短暂出现
            self.tick_messages(ctx);

            // 挂载条目多了以后用滚动条，避免撑出窗口
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
            // 卡片之间挨紧一点，不然一屏看不到几张
            ui.spacing_mut().item_spacing.y = 5.0;
            if self.instances.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(60.0);
                    ui.label("还没有挂载配置，点击下方「新增挂载」开始");
                });
            }

            for inst in self.instances.clone() {
                let running = self.running.get(&inst.id);
                card_frame().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.strong(&inst.name);
                        if running.is_some() {
                            ui.label(egui::RichText::new("已挂载").color(egui::Color32::from_rgb(0x12, 0xA1, 0x50)));
                        } else {
                            ui.label(egui::RichText::new("未挂载").color(UI_MUTED));
                        }
                        ui.add_space(10.0);
                        // 盘符跟在挂载状态后面，一眼看到挂的是哪个盘
                        if let Some(mounted) = running {
                            ui.label(egui::RichText::new(format!("本地盘符: {}:", mounted.drive)).color(UI_MUTED));
                        } else {
                            // 自动选择时直接显示会拿到哪个盘符，避免只写「自动选择」看不出结果
                            let preview = self.auto_drive_preview();
                            ui.label(
                                egui::RichText::new(format!(
                                    "本地盘符: {}",
                                    if inst.auto_drive {
                                        match preview {
                                            Some(c) => format!("自动选择（{}:）", c),
                                            None => "自动选择（无可用盘符）".to_string(),
                                        }
                                    } else {
                                        format!("{}:", inst.drive_letter)
                                    }
                                ))
                                .color(UI_MUTED),
                            );
                        }
                    });

                    // 服务器地址
                    ui.label(egui::RichText::new(&inst.webdav_url).color(UI_MUTED));

                    // 这个条目自己的失败提示，几秒后自动消失
                    if let Some((msg, _)) = self.card_errors.get(&inst.id) {
                        ui.label(egui::RichText::new(msg).color(RED));
                    }

                    ui.horizontal(|ui| {
                        let sz = egui::vec2(64.0, 30.0);
                        if running.is_some() {
                            if ui.add_sized(sz, egui::Button::new("打开")).clicked() {
                                actions.push((inst.id.clone(), "open"));
                            }
                            if ui.add_sized(sz, egui::Button::new("卸载")).clicked() {
                                actions.push((inst.id.clone(), "unmount"));
                            }
                        } else if ui.add_sized(sz, egui::Button::new("挂载")).clicked() {
                            actions.push((inst.id.clone(), "mount"));
                        }
                        // 编辑放前面，清缓存压到删除旁边：编辑是高频操作，
                        // 清缓存属于偶尔修一次目录显示
                        if ui.add_sized(sz, egui::Button::new("编辑")).clicked() {
                            actions.push((inst.id.clone(), "edit"));
                        }
                        if ui
                            .add_sized(sz, egui::Button::new("清缓存"))
                            .on_hover_text("清空这个挂载的目录列表与文件缓存，重新进入目录时会重新拉取")
                            .clicked()
                        {
                            actions.push((inst.id.clone(), "clear_cache"));
                        }
                        if ui.add(SolidButton::danger("删除", sz)).clicked() {
                            actions.push((inst.id.clone(), "delete"));
                        }
                    });
                });
                ui.add_space(6.0);
            }
                });
        });

        for (id, op) in actions {
            match op {
                "mount" => {
                    if let Some(inst) = self.instance(&id).cloned() {
                        self.mount(&inst);
                    }
                }
                "unmount" => self.unmount(&id),
                "clear_cache" => {
                    if let Some(inst) = self.instance(&id).cloned() {
                        clear_caches(&inst.cache_dir, &id, &inst.name);
                        tray::notify(
                            "缓存已清空",
                            &format!("「{}」的目录列表与文件缓存已清空", inst.name),
                            false,
                        );
                    }
                }
                "open" => {
                    if let Some(mounted) = self.running.get(&id) {
                        let _ = std::process::Command::new("explorer.exe")
                            .arg(format!("{}:\\", mounted.drive))
                            .spawn();
                    }
                }
                "edit" => {
                    self.editing = self.instance(&id).cloned();
                    self.new_item = false;
                    self.show_editor = true;
                    self.editor_frames = 0;
                    self.editor_pos = None;
                    self.editor_error = None;
                }
                "delete" => {
                    self.unmount(&id);
                    self.instances.retain(|x| x.id != id);
                    // 配置删掉了，DPAPI 里的密码也要跟着删，别留下解密得出来的残渣
                    cred::remove(&id);
                    save_config(&self.instances);
                }
                "new" => {
                    self.editing = Some(MountInstance::default());
                    self.new_item = true;
                    self.show_editor = true;
                    self.editor_frames = 0;
                    self.editor_pos = None;
                    self.editor_error = None;
                }
                _ => {}
            }
        }

        // 每两分钟把闲置的内存还给系统，避免任务管理器里长期显示几百 MB
        if self.last_trim.elapsed() > Duration::from_secs(120) {
            trim_memory();
            self.last_trim = Instant::now();
        }

        self.editor_ui(ctx);

        // 托盘右键「关于」：托盘线程只置标记，这里开窗
        if tray::about_requested() {
            self.show_about = true;
        }
        self.about_ui(ctx);

        // 有上传在跑时按 250ms 刷新，进度条和速度才跟得上；否则回到 500ms 省电
        let repaint_ms = if crate::upload::global().has_running() { 250 } else { 500 };
        ctx.request_repaint_after(Duration::from_millis(repaint_ms));
    }
}

impl App {
    /// 「关于」窗口：软件名 / 版本号 / 点击打开的 GitHub 图标
    fn about_ui(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }
        let mut open = true;
        egui::Window::new("关于")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(196.0);
                ui.vertical_centered(|ui| {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new("WebDAV 挂载盘").size(20.0).strong());
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(format!("版本 {}", APP_VERSION))
                            .size(14.0)
                            .color(egui::Color32::from_gray(110)),
                    );
                    ui.add_space(14.0);

                    // GitHub 图标：用官方猫标位图（128px RGBA 内嵌），悬停显示仓库地址，点一下打开
                    if self.github_icon.is_none() {
                        let image = egui::ColorImage::from_rgba_unmultiplied(
                            [GITHUB_ICON_SIZE as usize, GITHUB_ICON_SIZE as usize],
                            GITHUB_ICON_RGBA,
                        );
                        self.github_icon = Some(ctx.load_texture(
                            "github-mark",
                            image,
                            egui::TextureOptions::LINEAR,
                        ));
                    }
                    let icon = self.github_icon.clone();
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(52.0, 52.0), egui::Sense::click());
                    let response = response.on_hover_text(format!("打开 GitHub 仓库\n{}", GITHUB_REPO));
                    if response.hovered() {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    if let Some(texture) = icon {
                        // 悬停时淡淡垫一层圆角底色，看着像可以点的按钮
                        if response.hovered() {
                            ui.painter().rect_filled(
                                rect.expand(5.0),
                                10.0,
                                egui::Color32::from_gray(238),
                            );
                        }
                        ui.painter().image(
                            texture.id(),
                            rect,
                            egui::Rect::from_min_max(
                                egui::pos2(0.0, 0.0),
                                egui::pos2(1.0, 1.0),
                            ),
                            egui::Color32::WHITE,
                        );
                    }
                    if response.clicked() {
                        let _ = update::open_url(GITHUB_REPO);
                    }

                    ui.add_space(12.0);
                });
            });
        if !open {
            self.show_about = false;
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        for inst in &mut self.instances {
            inst.cache_dir = self.settings.cache_dir.clone();
        }
        save_config(&self.instances);
        save_settings(&self.settings);
        let ids: Vec<String> = self.running.keys().cloned().collect();
        for id in ids {
            self.unmount(&id);
        }
    }
}

/// 从注册表读取 WinFsp 安装目录，优先加载系统安装的 DLL。
///
/// 关键：WinFsp 的 DLL 会按**自己所在的最终路径**判断要不要带 SxS 后缀
/// （路径里有 `\SxS\sxs.<标识>\` 就用 `\Device\WinFsp.Disk+<标识>`，否则用
/// `\Device\WinFsp.Disk`）。系统里的驱动若是以普通服务方式加载的，设备名不带后缀，
/// 此时加载解析到 SxS 目录的 `bin\winfsp-x64.dll` 会去打开不存在的设备，表现为
/// FspFileSystemCreate 失败。所以优先从**不含 SxS 字样**的路径加载一份副本：
/// 普通驱动能用；SxS 驱动会额外建 `\Device\WinFsp.Disk` 符号链接，同样能用。
#[cfg(windows)]
fn preload_system_winfsp() {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "LoadLibraryW"]
        fn load_library(name: *const u16) -> isize;
    }
    #[link(name = "advapi32")]
    extern "system" {
        #[link_name = "RegGetValueW"]
        fn reg_get_value(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            data_type: *mut u32,
            data: *mut u8,
            size: *mut u32,
        ) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    let subkey = wide("SOFTWARE\\WOW6432Node\\WinFsp");
    let value = wide("InstallDir");
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    // HKEY_LOCAL_MACHINE = 0x80000002, RRF_RT_REG_SZ = 2
    let ok = unsafe {
        reg_get_value(
            0x80000002isize,
            subkey.as_ptr(),
            value.as_ptr(),
            2,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    if ok != 0 {
        return;
    }
    let len = (size as usize) / 2;
    if len == 0 || len >= buf.len() {
        return;
    }
    let dir = OsString::from_wide(&buf[..len - 1]);
    let base = std::path::PathBuf::from(dir);
    let candidates = [
        base.join("winfsp-x64.dll"),                        // WinFsp 根目录下的普通副本
        config::install_root().join("winfsp-x64.dll"),      // 我们安装目录里的普通副本
        base.join("bin").join("winfsp-x64.dll"),            // 兜底：原来的路径（可能解析到 SxS 目录）
    ];
    for path in candidates.iter().filter(|p| p.is_file()) {
        let mut dll: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let module = unsafe { load_library(dll.as_mut_ptr()) };
        if module != 0 {
            return;
        }
    }
}

/// 单实例运行：用命名互斥体判断，已有实例时把它的窗口提到前台并退出本进程
#[cfg(windows)]
fn ensure_single_instance() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "CreateMutexW"]
        fn create_mutex(
            attrs: *const core::ffi::c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> isize;
        #[link_name = "GetLastError"]
        fn get_last_error() -> u32;
    }
    #[link(name = "user32")]
    extern "system" {
        #[link_name = "FindWindowW"]
        fn find_window(class_name: *const u16, window_name: *const u16) -> isize;
        #[link_name = "ShowWindow"]
        fn show_window(hwnd: isize, cmd: i32) -> i32;
        #[link_name = "SetForegroundWindow"]
        fn set_foreground_window(hwnd: isize) -> i32;
    }
    const ERROR_ALREADY_EXISTS: u32 = 183;
    const SW_SHOW: i32 = 5;

    let name: Vec<u16> = "Global\\WebDavMountSingleInstance"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let handle = unsafe { create_mutex(std::ptr::null(), 0, name.as_ptr()) };
    if handle == 0 {
        return true; // 创建失败时不阻止启动
    }
    if unsafe { get_last_error() } == ERROR_ALREADY_EXISTS {
        // 唤醒已经运行的实例
        let title: Vec<u16> = main_window_title().encode_utf16().chain(Some(0)).collect();
        let hwnd = unsafe { find_window(std::ptr::null(), title.as_ptr()) };
        if hwnd != 0 {
            unsafe {
                show_window(hwnd, SW_SHOW);
                set_foreground_window(hwnd);
            }
        }
        return false;
    }
    // handle 故意不关闭：随进程退出由系统回收，保证互斥体在运行期间一直有效
    true
}

fn main() -> eframe::Result<()> {
    #[cfg(windows)]
    if !ensure_single_instance() {
        return Ok(());
    }
    #[cfg(windows)]
    preload_system_winfsp();
    // 先把上个进程（被强杀、崩溃）留下的盘符映射清干净，
    // 否则「此电脑 → 其他」里一直挂着几个打不开的本地磁盘
    #[cfg(windows)]
    fs::cleanup_orphan_maps();
    // 托盘图标：左键切换主窗口，右键菜单退出
    #[cfg(windows)]
    tray::spawn();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([600.0, 400.0])
            .with_resizable(false)
            .with_icon(app_icon()),
        ..Default::default()
    };
    let result = eframe::run_native(
        &main_window_title(),
        options,
        Box::new(|cc| {
            setup_fonts(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    );
    // 主循环结束（含点 × 且托盘不可用时直接退出）后再兜一遍底
    #[cfg(windows)]
    fs::cleanup_orphan_maps();
    result
}
