//! 系统托盘图标。
//!
//! 左键单击：显示 / 隐藏主窗口
//! 右键单击：弹出菜单（退出）
//!
//! 实现放在独立线程 + 自己的消息循环里，与 eframe 的事件循环解耦，
//! 这样不需要给 winit 增加任何依赖或钩子。

#![allow(non_snake_case)]

type Hwnd = isize;

/// 托盘自己的隐藏窗口用另一个名字，避免按标题查找主窗口时误命中托盘窗口
const TRAY_WINDOW_NAME: &str = "WebDavMountTray";

/// 托盘菜单点了「退出」：主窗口的 × 只收进托盘，真正退出要认这个标记
static QUIT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn quit_requested() -> bool {
    QUIT_REQUESTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// 托盘菜单点了「关于」：界面线程下一帧读这个标记，弹出关于窗口
static ABOUT_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn about_requested() -> bool {
    ABOUT_REQUESTED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// 请求退出程序（托盘菜单「退出」和主窗口右键共用）：
/// 先置退出标记，主窗口收到 WM_CLOSE 才会真的关闭而不是收进托盘，
/// 走的是正常流程，能卸载挂载、保存配置。
pub fn request_quit() {
    // 还有上传在跑就先问一句：退出会掐断传输，整份文件得从头传
    let running = crate::upload::active_count();
    if running > 0 && !confirm_quit_with_uploads(running) {
        return;
    }
    QUIT_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
    let main = main_window();
    if main != 0 {
        unsafe { PostMessageW(main, WM_CLOSE, 0, 0) };
    }
    // 兜底：界面线程要是正卡在网络等待里，收不到 WM_CLOSE，
    // 10 秒后先把盘符映射清掉再结束进程，保证「退出」任何时候都退得掉，
    // 也不在「此电脑」里留下打不开的本地磁盘
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(10));
        if quit_requested() {
            crate::fs::cleanup_orphan_maps();
        }
        unsafe {
            TerminateProcess(GetCurrentProcess(), 0);
        }
    });
}

const WM_APP: u32 = 0x8000;
const WM_TRAY: u32 = WM_APP + 1;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;

/// 有上传在跑时的退出确认：返回 true 表示用户确认要退。
///
/// 用系统 MessageBox 而不是 egui 弹窗：这个函数是在托盘线程里被菜单点击调起来的，
/// 走 egui 得跨线程要一帧重绘再等结果，为一个「是/否」不值得。
fn confirm_quit_with_uploads(count: usize) -> bool {
    const MB_YESNO: u32 = 0x0000_0004;
    const MB_ICONWARNING: u32 = 0x0000_0030;
    const MB_DEFBUTTON2: u32 = 0x0000_0100;
    const MB_SETFOREGROUND: u32 = 0x0001_0000;
    const IDYES: i32 = 6;
    let text = wide(&format!(
        "还有 {} 个文件正在上传，现在退出会中断这些上传，下次要整份重传。\n\n确定要退出吗？",
        count
    ));
    let title = wide("退出 WebDAV挂载盘");
    // 默认按钮放在「否」上，避免手快回车就把上传掐了
    let answer = unsafe {
        MessageBoxW(
            main_window(),
            text.as_ptr(),
            title.as_ptr(),
            MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_SETFOREGROUND,
        )
    };
    answer == IDYES
}

const NIF_MESSAGE: u32 = 0x0001;
const NIF_ICON: u32 = 0x0002;
const NIF_TIP: u32 = 0x0004;
const NIF_INFO: u32 = 0x0010;
/// 气泡图标：无 / 信息 / 警告 / 错误
const NIIF_NONE: u32 = 0;
const NIIF_ERROR: u32 = 3;
const NIM_ADD: u32 = 0x0000;
const NIM_MODIFY: u32 = 0x0001;
const NIM_DELETE: u32 = 0x0002;
const NIM_SETVERSION: u32 = 0x0004;
/// NOTIFYICON_VERSION_4，Windows 7 以后的行为
const NOTIFYICON_VERSION_4: u32 = 4;

const MF_STRING: u32 = 0x0000;
/// 自绘菜单项：只有自绘才能自定义字号与行高
const MF_OWNERDRAW: u32 = 0x0100;
const WM_MEASUREITEM: u32 = 0x002C;
const WM_DRAWITEM: u32 = 0x002B;
const ODT_MENU: u32 = 1;
const TPM_RIGHTBUTTON: u32 = 0x0002;
const TPM_RETURNCMD: u32 = 0x0100;
const TPM_NONOTIFY: u32 = 0x0080;
/// 菜单底边对齐指定 y 坐标，配合工作区底边保证菜单紧贴任务栏上沿
const TPM_BOTTOMALIGN: u32 = 0x0020;

const SW_HIDE: i32 = 0;
const SW_SHOW: i32 = 5;

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: Option<extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: isize,
    h_icon: isize,
    h_cursor: isize,
    hbr_background: isize,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt_x: i32,
    pt_y: i32,
}

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    hwnd: Hwnd,
    uid: u32,
    uflags: u32,
    callback_message: u32,
    hicon: isize,
    tip: [u16; 128],
    state: u32,
    state_mask: u32,
    info: [u16; 256],
    timeout_or_version: u32,
    info_title: [u16; 64],
    info_flags: u32,
    guid_item: [u8; 16],
    balloon_icon: isize,
}

/// Win32 ICONINFO，用来把蓝云图标加个红点后合成新的 HICON
#[repr(C)]
struct IconInfo {
    f_icon: i32,
    x_hotspot: u32,
    y_hotspot: u32,
    hbm_mask: isize,
    hbm_color: isize,
}

/// Win32 BITMAPINFO（32bpp 无颜色表），用于读写图标位图像素
#[repr(C)]
struct BitmapInfo {
    size: u32,
    width: i32,
    height: i32,
    planes: u16,
    bpp: u16,
    compression: u32,
    image_size: u32,
    xppm: i32,
    yppm: i32,
    used: u32,
    important: u32,
}

/// Win32 BITMAP，用 GetObjectW 查询图标位图的实际尺寸
#[repr(C)]
struct BitmapObject {
    bm_type: i32,
    bm_width: i32,
    bm_height: i32,
    bm_width_bytes: i32,
    bm_planes: u16,
    bm_bits: u16,
    bm_bits_ptr: *mut core::ffi::c_void,
}

/// 菜单自绘数据：行高 48、字号 20（比系统默认略大，看着正常不显小）
const MENU_ITEM_H: u32 = 40;
const MENU_ITEM_W: u32 = 104;
const MENU_FONT_H: i32 = 22;

#[repr(C)]
struct MeasureItemStruct {
    ctl_type: u32,
    ctl_id: u32,
    item_id: u32,
    item_width: u32,
    item_height: u32,
    item_data: usize,
}

#[repr(C)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
struct MonitorInfo {
    cb_size: u32,
    rc_monitor: Rect,
    rc_work: Rect,
    flags: u32,
}

/// MONITOR_DEFAULTTONEAREST
const MONITOR_DEFAULTTONEAREST: u32 = 2;

#[repr(C)]
struct DrawItemStruct {
    ctl_type: u32,
    ctl_id: u32,
    item_id: u32,
    item_action: u32,
    item_state: u32,
    hwnd_item: Hwnd,
    hdc: isize,
    rc_item: Rect,
    item_data: usize,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        window_name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: Hwnd,
        menu: isize,
        instance: isize,
        param: *mut core::ffi::c_void,
    ) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostQuitMessage(code: i32);
    fn PostMessageW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> i32;
    fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, flags: u32) -> i32;
    fn LoadIconW(instance: isize, name: *const u16) -> isize;
    fn LoadImageW(instance: isize, name: *const u16, kind: u32, cx: i32, cy: i32, load: u32)
        -> isize;
    fn GetSystemMetrics(index: i32) -> i32;
    fn GetIconInfo(icon: isize, info: *mut IconInfo) -> i32;
    fn CreateIconIndirect(info: *const IconInfo) -> isize;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
    fn ShowWindow(hwnd: Hwnd, cmd: i32) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> Hwnd;
    fn EnumWindows(
        callback: Option<extern "system" fn(Hwnd, isize) -> i32>,
        param: isize,
    ) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    fn GetWindowTextLengthW(hwnd: Hwnd) -> i32;
    fn GetWindowTextW(hwnd: Hwnd, buf: *mut u16, max: i32) -> i32;
    fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
    fn MonitorFromPoint(pt: Point, flags: u32) -> isize;
    fn GetMonitorInfoW(monitor: isize, info: *mut MonitorInfo) -> i32;
    fn CreatePopupMenu() -> isize;
    fn AppendMenuW(menu: isize, flags: u32, id: usize, text: *const u16) -> i32;
    fn TrackPopupMenu(
        menu: isize,
        flags: u32,
        x: i32,
        y: i32,
        reserved: i32,
        hwnd: Hwnd,
        rect: *const core::ffi::c_void,
    ) -> i32;
    fn DestroyMenu(menu: isize) -> i32;
    fn GetCursorPos(pt: *mut Point) -> i32;
    fn RegisterWindowMessageW(name: *const u16) -> u32;
    fn SetBkMode(hdc: isize, mode: i32) -> i32;
    fn FillRect(hdc: isize, rect: *const Rect, brush: isize) -> i32;
    fn DrawTextW(hdc: isize, text: *const u16, len: i32, rect: *mut Rect, format: u32) -> i32;
    fn SelectObject(hdc: isize, obj: isize) -> isize;
    fn SetTextColor(hdc: isize, color: u32) -> u32;
    fn GetSysColorBrush(index: i32) -> isize;
    /// 自绘菜单高亮用的纯色刷子（颜色值，不是系统色号）
    fn CreateSolidBrush(color: u32) -> isize;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateFontW(
        height: i32,
        width: i32,
        escapement: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike_out: u32,
        char_set: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch_and_family: u32,
        face: *const u16,
    ) -> isize;
    fn DeleteObject(obj: isize) -> i32;
    fn CreateCompatibleDC(hdc: isize) -> isize;
    fn DeleteDC(hdc: isize) -> i32;
    fn GetObjectW(handle: isize, size: i32, out: *mut core::ffi::c_void) -> i32;
    fn GetDIBits(
        hdc: isize,
        bitmap: isize,
        start: u32,
        count: u32,
        bits: *mut core::ffi::c_void,
        info: *mut BitmapInfo,
        usage: u32,
    ) -> i32;
    fn SetDIBits(
        hdc: isize,
        bitmap: isize,
        start: u32,
        count: u32,
        bits: *const core::ffi::c_void,
        info: *const BitmapInfo,
        usage: u32,
    ) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(op: u32, data: *const NotifyIconDataW) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn GetCurrentProcess() -> isize;
    fn GetCurrentProcessId() -> u32;
    fn TerminateProcess(process: isize, code: u32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// 托盘出了问题时留个痕迹，方便排查（写到安装目录下的 tray.log）
pub fn log(msg: &str) {
    use std::io::Write;
    let dir = crate::config::install_root();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("tray.log"))
    {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{}] {}", stamp, msg);
    }
}

/// 上传失败后的持续标记。气泡会被系统按时收走，图标和悬停提示能一直留着。
/// Some(简述) 表示有失败还没被用户确认。
static FAILURE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn failure_brief() -> Option<String> {
    FAILURE.lock().ok().and_then(|g| g.clone())
}

/// 缓存带红点的图标：只在第一次失败时合成，之后复用同一个 HICON
static DOT_ICON: std::sync::OnceLock<isize> = std::sync::OnceLock::new();

/// 在蓝云右下角叠一个小红点，作为低调的失败标记。
/// 直接改 32bpp 位图的 BGRA 像素（GDI 画刷会丢掉 alpha，所以不能用 Ellipse）：
/// 白色描边 + 红色圆心，画在图标原本就不透明的区域内，AND mask 不用动。
unsafe fn make_dot_icon(base: isize) -> isize {
    let mut src: IconInfo = std::mem::zeroed();
    if GetIconInfo(base, &mut src) == 0 || src.hbm_color == 0 {
        return 0;
    }
    let mut bitmap_obj: BitmapObject = std::mem::zeroed();
    if GetObjectW(
        src.hbm_color,
        std::mem::size_of::<BitmapObject>() as i32,
        &mut bitmap_obj as *mut _ as *mut core::ffi::c_void,
    ) == 0
    {
        DeleteObject(src.hbm_color);
        DeleteObject(src.hbm_mask);
        return 0;
    }
    let width = bitmap_obj.bm_width.max(1) as usize;
    let height = bitmap_obj.bm_height.max(1) as usize;

    let dc = CreateCompatibleDC(0);
    if dc == 0 {
        DeleteObject(src.hbm_color);
        DeleteObject(src.hbm_mask);
        return 0;
    }
    let mut info = BitmapInfo {
        size: std::mem::size_of::<BitmapInfo>() as u32,
        width: width as i32,
        height: height as i32,
        planes: 1,
        bpp: 32,
        compression: 0,
        image_size: (width * height * 4) as u32,
        xppm: 0,
        yppm: 0,
        used: 0,
        important: 0,
    };
    let mut pixels = vec![0u8; width * height * 4];
    let ok = GetDIBits(
        dc,
        src.hbm_color,
        0,
        height as u32,
        pixels.as_mut_ptr() as *mut core::ffi::c_void,
        &mut info,
        0,
    );
    if ok == 0 {
        DeleteDC(dc);
        DeleteObject(src.hbm_color);
        DeleteObject(src.hbm_mask);
        return 0;
    }

    // GetDIBits 返回自下而上的 BGRA；右下角对应低行号、大列号
    let center_x = width as i32 * 3 / 4;
    let center_y = height as i32 / 4; // 自下而上，所以底部在小的 y 上
    let white_r2 = ((width as i32 * 3) / 16).pow(2).max(9);
    let red_r2 = ((width as i32 * 2) / 16).pow(2).max(4);
    for row in 0..height {
        for col in 0..width {
            let dx = col as i32 - center_x;
            let dy = row as i32 - center_y;
            let dist2 = dx * dx + dy * dy;
            if dist2 > white_r2 {
                continue;
            }
            let idx = (row * width + col) * 4;
            let (b, g, r, a): (u8, u8, u8, u8) = if dist2 <= red_r2 {
                (0, 0, 255, 255) // BGRA 纯红
            } else {
                (255, 255, 255, 255) // BGRA 白色描边
            };
            pixels[idx] = b;
            pixels[idx + 1] = g;
            pixels[idx + 2] = r;
            pixels[idx + 3] = a;
        }
    }
    SetDIBits(
        dc,
        src.hbm_color,
        0,
        height as u32,
        pixels.as_ptr() as *const core::ffi::c_void,
        &info,
        0,
    );
    DeleteDC(dc);

    let icon_info = IconInfo {
        f_icon: 1,
        x_hotspot: (width / 2) as u32,
        y_hotspot: (height / 2) as u32,
        hbm_mask: src.hbm_mask,
        hbm_color: src.hbm_color,
    };
    let icon = CreateIconIndirect(&icon_info);
    // CreateIconIndirect 会复制两张位图，这里的原图可以释放
    DeleteObject(src.hbm_color);
    DeleteObject(src.hbm_mask);
    icon
}

/// 加载嵌入的托盘图标（app.rc 里 `1 ICON "app.ico"`）。
///
/// 这里必须传 MAKEINTRESOURCEW(1)，也就是指针值 1。用 `ptr::dangling::<u16>()`
/// 会得到 2（u16 的对齐值），程序会去找资源 ID 2，取不到就返回 0，托盘图标直接空白。
/// 优先用 LoadImageW 按小图标实际尺寸取，4K / 高 DPI 下不会糊。
unsafe fn load_app_icon(instance: isize) -> isize {
    const SM_CXSMICON: i32 = 49;
    const IMAGE_ICON: u32 = 1;
    #[allow(clippy::manual_dangling_ptr)] // MAKEINTRESOURCEW(1)：Win32 拿整数当指针用，这里的"悬垂"是有意的
    let res = 1usize as *const u16;
    let cx = GetSystemMetrics(SM_CXSMICON);
    if cx > 0 {
        let h = LoadImageW(instance, res, IMAGE_ICON, cx, cx, 0);
        if h != 0 {
            return h;
        }
    }
    // LoadImageW 失败（少见）就退回传统 LoadIconW，它给的是系统大图标尺寸
    LoadIconW(instance, res)
}

/// 当前状态对应的托盘图标：正常蓝云；失败时蓝云角上带红点
unsafe fn icon_for_state(instance: isize) -> isize {
    let base = load_app_icon(instance);
    if base == 0 {
        return 0;
    }
    if failure_brief().is_none() {
        return base;
    }
    let dotted = *DOT_ICON.get_or_init(|| make_dot_icon(base));
    // 合成失败时退回原蓝云，至少不能让托盘图标消失
    if dotted == 0 { base } else { dotted }
}

/// 按当前状态切换托盘图标和悬停提示：正常蓝云 / 失败蓝云带红点
unsafe fn apply_icon() {
    let hwnd = TRAY_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if hwnd == 0 {
        return;
    }
    TRAY_HICON = icon_for_state(GetModuleHandleW(std::ptr::null()));
    let mut nid = build_nid(hwnd);
    nid.uflags = NIF_ICON | NIF_TIP;
    Shell_NotifyIconW(NIM_MODIFY, &nid);
}

/// 标记一次上传失败：托盘图标变红、悬停提示带上失败原因，一直保留到确认
pub fn mark_failure(message: &str) {
    let brief: String = message.chars().take(48).collect();
    if let Ok(mut g) = FAILURE.lock() {
        *g = Some(brief);
    }
    unsafe { apply_icon() };
}

/// 确认失败：用户点了托盘图标，或后续上传成功，恢复蓝色图标
pub fn acknowledge_failure() {
    let changed = FAILURE
        .lock()
        .ok()
        .map(|mut g| g.take().is_some())
        .unwrap_or(false);
    if changed {
        unsafe { apply_icon() };
        log("已确认上传失败，托盘图标恢复正常");
    }
}

/// 弹一条托盘气泡通知（窗口隐藏时也能让用户看到上传结果）。
/// 失败时同时挂上持续标记；成功时清掉旧的失败标记。
/// 依赖托盘已初始化；未初始化时只记日志，不打扰。
pub fn notify(title: &str, message: &str, is_error: bool) {
    if is_error {
        mark_failure(message);
    } else {
        acknowledge_failure();
    }
    let hwnd = TRAY_HWND.load(std::sync::atomic::Ordering::SeqCst);
    if hwnd == 0 {
        log(&format!("[通知跳过-托盘未就绪] {}：{}", title, message));
        return;
    }
    let mut nid = build_nid(hwnd);
    nid.uflags = NIF_INFO;
    for (i, c) in title.encode_utf16().take(63).enumerate() {
        nid.info_title[i] = c;
    }
    for (i, c) in message.encode_utf16().take(255).enumerate() {
        nid.info[i] = c;
    }
    nid.info_flags = if is_error { NIIF_ERROR } else { NIIF_NONE };
    nid.timeout_or_version = 5000; // NIF_INFO 时这个字段是显示毫秒数
    unsafe {
        if Shell_NotifyIconW(NIM_MODIFY, &nid) == 0 {
            log(&format!("[通知发送失败] {}：{}", title, message));
        }
    }
    log(&format!("[通知] {}：{}", title, message));
}

/// 找到本进程的主窗口。
/// FindWindowW 对中文标题经常返回 0（编码/标题对不上），
/// 所以再按「属于本进程 + 标题与主窗口完全一致」枚举一遍兜底。
/// 注意不能要求窗口可见：窗口收在托盘里时也要能找回来。
fn main_window() -> Hwnd {
    let title = wide(&crate::main_window_title());
    let found = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
    if found != 0 {
        return found;
    }
    unsafe { find_own_window() }
}

extern "system" fn enum_own_window(hwnd: Hwnd, param: isize) -> i32 {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != GetCurrentProcessId() {
            return 1;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return 1;
        }
        let mut buf = [0u16; 160];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if n <= 0 {
            return 1;
        }
        // 只认标题与主窗口完全一致的那个，排除输入法、托盘之类的杂窗口
        if String::from_utf16_lossy(&buf[..n as usize]) != crate::main_window_title() {
            return 1;
        }
        *(param as *mut Hwnd) = hwnd;
        0// 找到就停
    }
}

unsafe fn find_own_window() -> Hwnd {
    let mut out: Hwnd = 0;
    EnumWindows(Some(enum_own_window), &mut out as *mut Hwnd as isize);
    out
}

/// 隐藏主窗口。egui 的 Visible(false) 在部分情况下不生效，
/// 这里直接用 Win32 兜一层，保证点 × 一定收得进托盘。
pub fn hide_main_window() {
    let hwnd = main_window();
    if hwnd != 0 {
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

fn toggle_main_window() {
    let hwnd = main_window();
    if hwnd == 0 {
        return;
    }
    unsafe {
        if IsWindowVisible(hwnd) != 0 {
            ShowWindow(hwnd, SW_HIDE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
            // 窗口藏起来期间界面不重绘，唤回时强制刷一帧，避免白屏/花屏
            InvalidateRect(hwnd, std::ptr::null(), 1);
            SetForegroundWindow(hwnd);
        }
    }
}

fn show_menu(tray_hwnd: Hwnd) {
    unsafe {
        let menu = CreatePopupMenu();
        if menu == 0 {
            return;
        }
        let exit_text = wide("退出");
        let about_text = wide("关于");
        // 自绘：系统默认菜单字号/行高太小，这里放大一倍
        AppendMenuW(menu, MF_STRING | MF_OWNERDRAW, 2, about_text.as_ptr());
        AppendMenuW(menu, MF_STRING | MF_OWNERDRAW, 1, exit_text.as_ptr());

        let mut pt = Point { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        // 必须先置前台，否则点击菜单外部时菜单不会消失
        SetForegroundWindow(tray_hwnd);

        // 菜单底边直接贴住任务栏上沿：用 BOTTOMALIGN + 工作区底边作为基准，
        // 菜单有多高都不用猜（自绘菜单带边框，高度不等于行高）。
        // 之前是「鼠标位置 - 行高 - 8」，鼠标在任务栏里，结果整块菜单悬在半空。
        let mut anchor_y = pt.y;
        let monitor = MonitorFromPoint(Point { x: pt.x, y: pt.y }, MONITOR_DEFAULTTONEAREST);
        let mut info = MonitorInfo {
            cb_size: std::mem::size_of::<MonitorInfo>() as u32,
            rc_monitor: Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rc_work: Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            flags: 0,
        };
        if GetMonitorInfoW(monitor, &mut info) != 0 {
            anchor_y = info.rc_work.bottom - 1;
        }

        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY | TPM_BOTTOMALIGN,
            pt.x,
            anchor_y,
            0,
            tray_hwnd,
            std::ptr::null(),
        );
        DestroyMenu(menu);

        if cmd == 1 {
            request_quit();
            PostMessageW(tray_hwnd, WM_CLOSE, 0, 0);
        } else if cmd == 2 {
            // 先亮出主窗口，关于窗口挂它上面；界面线程下一次重绘时读标记
            ABOUT_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
            let main = main_window();
            if main != 0 {
                ShowWindow(main, SW_SHOW);
                SetForegroundWindow(main);
                InvalidateRect(main, std::ptr::null(), 1);
            }
        }
    }
}

/// 自绘菜单项：行高/宽度是系统默认的两倍
fn on_measure_item(lparam: isize) -> isize {
    unsafe {
        let mi = &mut *(lparam as *mut MeasureItemStruct);
        if mi.ctl_type == ODT_MENU {
            mi.item_width = MENU_ITEM_W;
            mi.item_height = MENU_ITEM_H;
        }
    }
    1
}

/// 自绘菜单项：正常字号 + 水平居中
fn on_draw_item(lparam: isize) -> isize {
    unsafe {
        let di = &*(lparam as *const DrawItemStruct);
        if di.ctl_type != ODT_MENU {
            return 0;
        }
        const ODS_SELECTED: u32 = 0x0001;
        // 选中项用程序主题蓝 #2B6CF6（COLORREF 是 0x00BBGGRR），
        // 不再用系统的 COLOR_MENUHILIGHT，那样跟界面其它蓝色对不上
        let selected = di.item_state & ODS_SELECTED != 0;
        let brush = if selected {
            CreateSolidBrush(0x00F6_6C2B)
        } else {
            // COLOR_MENU=4
            GetSysColorBrush(4)
        };
        FillRect(di.hdc, &di.rc_item as *const Rect as *mut Rect, brush);
        if selected {
            DeleteObject(brush);
        }
        // 白色/黑色文字（COLOR_MENUTEXT=7）
        SetTextColor(di.hdc, if selected { 0x00FF_FFFF } else { 0x0000_0000 });
        SetBkMode(di.hdc, 1); // TRANSPARENT
        let face = wide("Microsoft YaHei UI");
        let font = CreateFontW(
            MENU_FONT_H, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, face.as_ptr(),
        );
        let old = if font != 0 { SelectObject(di.hdc, font) } else { 0 };
        let text = wide(if di.item_id == 2 { "关于" } else { "退出" });
        // 整行都给文字，配合 DT_CENTER 水平居中
        let mut rc = Rect {
            left: di.rc_item.left,
            top: di.rc_item.top,
            right: di.rc_item.right,
            bottom: di.rc_item.bottom,
        };
        // DT_CENTER | DT_SINGLELINE | DT_VCENTER
        DrawTextW(di.hdc, text.as_ptr(), -1, &mut rc, 0x0001 | 0x0020 | 0x0004);
        if font != 0 {
            SelectObject(di.hdc, old);
            DeleteObject(font);
        }
    }
    1
}

extern "system" fn wnd_proc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    match msg {
        WM_MEASUREITEM => on_measure_item(lparam),
        WM_DRAWITEM => on_draw_item(lparam),
        WM_TRAY => {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_LBUTTONUP {
                // 点托盘图标就算用户已经注意到失败，立即恢复正常图标
                acknowledge_failure();
                toggle_main_window();
            } else if event == WM_RBUTTONUP {
                show_menu(hwnd);
            }
            0
        }
        WM_CLOSE => {
            unsafe { PostQuitMessage(0) };
            0
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            0
        }
        msg if msg != 0 && msg == unsafe { TASKBAR_CREATED } => {
            // 资源管理器重启（explorer 崩溃或被结束）后图标会消失，这里自动补回来
            log("收到 TaskbarCreated，重建托盘图标");
            add_icon(hwnd);
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 启动托盘线程。失败时静默返回，不影响主程序运行。
pub fn spawn() {
    std::thread::spawn(|| unsafe {
        run();
    });
}

unsafe fn run() {
    let instance = GetModuleHandleW(std::ptr::null());
    let class_name = wide("WebDavMountTrayWnd");

    let class = WndClassW {
        style: 0,
        lpfn_wnd_proc: Some(wnd_proc),
        cb_cls_extra: 0,
        cb_wnd_extra: 0,
        h_instance: instance,
        h_icon: 0,
        h_cursor: 0,
        hbr_background: 0,
        menu_name: std::ptr::null(),
        class_name: class_name.as_ptr(),
    };
    if RegisterClassW(&class) == 0 {
        log("RegisterClassW 失败");
        return;
    }

    let window_name = wide(TRAY_WINDOW_NAME);
    let hwnd = CreateWindowExW(
        0,
        class_name.as_ptr(),
        window_name.as_ptr(),
        0,
        0,
        0,
        0,
        0,
        0,
        0,
        instance,
        std::ptr::null_mut(),
    );
    if hwnd == 0 {
        log("CreateWindowExW 失败");
        return;
    }

    let icon = icon_for_state(instance);
    if icon == 0 {
        log("LoadIconW 取不到图标资源");
    }
    TRAY_HICON = icon;
    TASKBAR_CREATED = RegisterWindowMessageW(wide("TaskbarCreated").as_ptr());

    // 开机自启时资源管理器可能还没准备好，加不上就等一会儿重试
    let mut ok = false;
    for _ in 0..20 {
        if add_icon(hwnd) {
            ok = true;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if !ok {
        log("Shell_NotifyIconW(NIM_ADD) 连续失败，托盘图标未创建");
        return;
    }
    log("托盘图标已创建");

    // 消息循环
    let mut msg: Msg = std::mem::zeroed();
    while GetMessageW(&mut msg, 0, 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    let nid = build_nid(hwnd);
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// 托盘图标是否真的加上了：加不上的话点 × 就不能只收进托盘，否则窗口一去不回
static ICON_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn icon_ok() -> bool {
    ICON_OK.load(std::sync::atomic::Ordering::SeqCst)
}

/// 保存图标句柄和 TaskbarCreated 消息号：资源管理器重启后要能自动补图标
static mut TRAY_HICON: isize = 0;
static mut TASKBAR_CREATED: u32 = 0;
/// 托盘消息窗口句柄，供气泡通知使用（0 表示托盘尚未初始化）
static TRAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn build_nid(hwnd: Hwnd) -> NotifyIconDataW {
    // 悬停提示跟着失败标记走：即使气泡已经消失，鼠标移上去还能看到原因
    let tip_text = match failure_brief() {
        Some(s) => format!("WebDAV 挂载客户端 · 上传失败：{}", s),
        None => "WebDAV 挂载客户端".to_string(),
    };
    let mut tip = [0u16; 128];
    for (i, c) in tip_text.encode_utf16().take(127).enumerate() {
        tip[i] = c;
    }
    NotifyIconDataW {
        cb_size: std::mem::size_of::<NotifyIconDataW>() as u32,
        hwnd,
        uid: 1,
        uflags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        callback_message: WM_TRAY,
        hicon: unsafe { TRAY_HICON },
        tip,
        state: 0,
        state_mask: 0,
        info: [0u16; 256],
        timeout_or_version: NOTIFYICON_VERSION_4,
        info_title: [0u16; 64],
        info_flags: 0,
        guid_item: [0u8; 16],
        balloon_icon: 0,
    }
}

/// 添加托盘图标（先删一次，避免上次没清干净的残留 ID 冲突）
fn add_icon(hwnd: Hwnd) -> bool {
    TRAY_HWND.store(hwnd, std::sync::atomic::Ordering::SeqCst);
    let nid = build_nid(hwnd);
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &nid);
        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            return false;
        }
        let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
    }
    ICON_OK.store(true, std::sync::atomic::Ordering::SeqCst);
    true
}
