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
mod ui;
use ui::theme::{apply_theme, setup_fonts};
mod util;
#[cfg(windows)]
mod winfsp_diag;
#[cfg(windows)]
use winfsp_diag::{
    advise_mixed_install_once, ensure_winfsp_ready, explain_winfsp_status, is_name_collision,
    preload_system_winfsp, winfsp_env_summary,
};

use config::{
    available_drives, load_config, load_settings, save_config, save_settings, GlobalSettings,
    MountInstance,
};
use dav::DavClient;
use fs::{start_instance, stop_instance, Mounted};
use std::collections::HashMap;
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
    } else {
        run_reg(&["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]);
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
    // 便携版不带驱动：机器上没装 WinFsp 或版本太低时先提示，别等挂载时报错误码
    #[cfg(windows)]
    ensure_winfsp_ready();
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
