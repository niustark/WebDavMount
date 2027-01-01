//! WinFsp 环境诊断与就绪检查：注册表读取、版本探测、驱动服务状态、
//! 错误码解释、系统 DLL 预加载。只依赖 Win32 API，不碰界面逻辑。

use crate::{config, tray};
use std::path::Path;

// ---------------------------------------------------------------- WinFsp 就绪检查

/// 读 HKLM 下的字符串值（REG_SZ），读不到返回 None。
#[cfg(windows)]
/// 读字符串值（REG_SZ），hive 由调用方指定，读不到返回 None。
pub(crate) fn reg_get_string(hive: usize, key_path: &str, value_name: &str) -> Option<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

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

    let subkey = wide(key_path);
    let value = wide(value_name);
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    // RRF_RT_REG_SZ = 2
    let ok = unsafe {
        reg_get_value(
            hive as isize,
            subkey.as_ptr(),
            value.as_ptr(),
            2,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    if ok != 0 || size < 2 {
        return None;
    }
    let len = ((size as usize) / 2).min(buf.len());
    let s = OsString::from_wide(&buf[..len.saturating_sub(1)])
        .to_string_lossy()
        .trim()
        .to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// 读 DWORD 值，hive 由调用方指定，读不到返回 None。
pub(crate) fn reg_get_dword(hive: usize, key_path: &str, value_name: &str) -> Option<u32> {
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

    let subkey = wide(key_path);
    let value = wide(value_name);
    let mut out = 0u32;
    let mut size = 4u32;
    // RRF_RT_REG_DWORD = 4
    let ok = unsafe {
        reg_get_value(
            hive as isize,
            subkey.as_ptr(),
            value.as_ptr(),
            4,
            std::ptr::null_mut(),
            std::ptr::from_mut(&mut out).cast::<u8>(),
            &mut size,
        )
    };
    if ok != 0 || size != 4 {
        return None;
    }
    Some(out)
}

/// 读 HKLM 下的字符串值（WinFsp 安装信息在这里）
pub(crate) fn reg_string(key_path: &str, value_name: &str) -> Option<String> {
    // HKEY_LOCAL_MACHINE = 0x80000002
    reg_get_string(0x8000_0002, key_path, value_name)
}

/// 读 exe/dll 的固定文件版本 (major, minor)。
#[cfg(windows)]
pub(crate) fn file_version(path: &Path) -> Option<(u16, u16)> {
    use std::ffi::c_void;

    #[link(name = "version")]
    extern "system" {
        #[link_name = "GetFileVersionInfoSizeW"]
        fn get_size(name: *const u16, handle: *mut u32) -> u32;
        #[link_name = "GetFileVersionInfoW"]
        fn get_info(name: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32;
        #[link_name = "VerQueryValueW"]
        fn query_value(
            data: *const c_void,
            sub: *const u16,
            out: *mut *mut c_void,
            len: *mut u32,
        ) -> i32;
    }

    let path_w: Vec<u16> = path.to_string_lossy().encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut handle = 0u32;
        let size = get_size(path_w.as_ptr(), &mut handle);
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if get_info(path_w.as_ptr(), handle, size, buf.as_mut_ptr() as *mut c_void) == 0 {
            return None;
        }
        let sub: Vec<u16> = "\\".encode_utf16().chain(Some(0)).collect();
        let mut out: *mut c_void = std::ptr::null_mut();
        let mut len = 0u32;
        if query_value(buf.as_ptr() as *const c_void, sub.as_ptr(), &mut out, &mut len) == 0
            || out.is_null()
        {
            return None;
        }
        // VS_FIXEDFILEINFO: dwSignature, dwStrucVersion, dwFileVersionMS, dwFileVersionLS …
        let ms = *(out as *const u32).add(2);
        Some(((ms >> 16) as u16, (ms & 0xFFFF) as u16))
    }
}

/// 已装 WinFsp 的版本：注册表登记的安装目录优先，其次默认安装路径。
#[cfg(windows)]
pub(crate) fn winfsp_installed_version() -> Option<(u16, u16)> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    for key in ["SOFTWARE\\WOW6432Node\\WinFsp", "SOFTWARE\\WinFsp"] {
        if let Some(d) = reg_string(key, "InstallDir") {
            dirs.push(std::path::PathBuf::from(d));
        }
    }
    for base in [r"C:\Program Files (x86)\WinFsp", r"C:\Program Files\WinFsp"] {
        dirs.push(std::path::PathBuf::from(base));
    }
    for dir in dirs {
        for dll in [
            dir.join("winfsp-x64.dll"),
            dir.join("bin").join("winfsp-x64.dll"),
        ] {
            if dll.is_file() {
                if let Some(v) = file_version(&dll) {
                    return Some(v);
                }
            }
        }
    }
    None
}

/// WinFsp 版本是否够用（2.2 及以上）。
#[cfg(windows)]
pub(crate) fn winfsp_version_ok(v: Option<(u16, u16)>) -> bool {
    matches!(v, Some((major, minor)) if major > 2 || (major == 2 && minor >= 2))
}

/// 原生消息框，返回被点按钮的 ID（MB_YESNO 下 6 = 是，7 = 否）。
#[cfg(windows)]
pub(crate) fn message_box(text: &str, caption: &str, buttons: u32) -> i32 {
    #[link(name = "user32")]
    extern "system" {
        #[link_name = "MessageBoxW"]
        fn message_box_w(hwnd: isize, text: *const u16, caption: *const u16, utype: u32) -> i32;
    }
    let t: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let c: Vec<u16> = caption.encode_utf16().chain(Some(0)).collect();
    unsafe { message_box_w(0, t.as_ptr(), c.as_ptr(), buttons) }
}

/// 启动前确认 WinFsp 驱动就绪。
///
/// 便携版只带 `winfsp-x64.dll`，不带内核驱动：机器上没装 WinFsp、或装的是 1.x
/// 老版本时，FspFileSystemCreate 会直接失败，用户只会看到一句
/// 「创建文件系统失败: 错误码 0xD0000035」。与其让人对着错误码猜，不如启动时
/// 就拦下来，并把便携包里的 msi 递到手上。
#[cfg(windows)]
pub(crate) fn ensure_winfsp_ready() {
    const MB_OK: u32 = 0x0000_0000;
    const MB_YESNO: u32 = 0x0000_0004;
    const MB_ICONWARNING: u32 = 0x0000_0030;
    const MB_ICONINFORMATION: u32 = 0x0000_0040;
    const MB_TOPMOST: u32 = 0x0004_0000;
    const IDYES: i32 = 6;

    let found = winfsp_installed_version();
    if winfsp_version_ok(found) {
        return;
    }
    let reason = match found {
        Some((major, minor)) => format!("这台电脑上装的是 WinFsp {major}.{minor}，版本太低"),
        None => "这台电脑上没有检测到 WinFsp".to_string(),
    };
    tray::log(&format!("WinFsp 检测未通过：{}", reason));
    let head = format!(
        "{}。\n\n「WebDAV挂载盘」要靠 WinFsp 才能把网盘挂成盘符，版本要求 2.2 及以上；\
         缺了或太低，挂载会直接失败并报「创建文件系统失败: 错误码 0xD0000035」。",
        reason
    );
    let msi = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("WinFsp-x64.msi")))
        .filter(|p| p.is_file());
    let Some(msi) = msi else {
        let text = format!(
            "{}\n\n请到 https://winfsp.dev 下载 WinFsp 2.2 或更高版本安装，装完再打开本程序。",
            head
        );
        message_box(
            &text,
            "需要先安装 WinFsp 驱动",
            MB_OK | MB_ICONWARNING | MB_TOPMOST,
        );
        return;
    };
    let text = format!(
        "{}\n\n点「是」现在安装本文件夹里的 WinFsp-x64.msi（约 2.1 MB，装一次就行）；\
         点「否」先跳过，自己装好后重新打开本程序。",
        head
    );
    if message_box(
        &text,
        "需要先安装 WinFsp 驱动",
        MB_YESNO | MB_ICONWARNING | MB_TOPMOST,
    ) != IDYES
    {
        return;
    }
    let started = std::process::Command::new("msiexec")
        .arg("/i")
        .arg(&msi)
        .args(["/passive", "/norestart"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    let done = started && winfsp_version_ok(winfsp_installed_version());
    if done {
        tray::log("WinFsp 安装完成");
        message_box(
            "WinFsp 已装好，继续启动。",
            "安装完成",
            MB_OK | MB_ICONINFORMATION | MB_TOPMOST,
        );
    } else {
        tray::log("WinFsp 安装未成功");
        message_box(
            "安装没完成。请手动双击文件夹里的 WinFsp-x64.msi，装好后再打开本程序。",
            "安装未完成",
            MB_OK | MB_ICONWARNING | MB_TOPMOST,
        );
    }
}

#[cfg(windows)]
fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// 把 Windows 状态码翻成人话。
///
/// windows-rs 会把自己的 NTSTATUS 与上 0x10000000 再当 HRESULT 用
/// （见 `NTSTATUS::to_hresult`），所以先去掉这一位再匹配；不去掉的话
/// 用户看到的 `0xD0000035` 其实是 `0xC0000035`（对象名已存在）。
#[cfg(windows)]
pub(crate) fn explain_winfsp_status(code: i32) -> String {
    let raw = code as u32;
    let nt = if raw & 0x1000_0000 != 0 {
        raw & !0x1000_0000
    } else {
        raw
    };
    let reason = match nt {
        0xC000_0035 => "WinFsp 里已有同名的盘：先重启电脑，还不行就卸载全部 WinFsp 后只装 2.2",
        0xC000_000F => "WinFsp 驱动没在运行：重装 WinFsp 2.2 后重启",
        0xC000_0034 => "找不到 WinFsp 设备：驱动没装好或没启动",
        0xC000_0022 => "权限不够：用管理员身份运行",
        0xC000_0001 => "WinFsp 版本不匹配：重装 2.2",
        _ => "",
    };
    if reason.is_empty() {
        format!("错误码 0x{:08X}", raw)
    } else {
        format!("错误码 0x{:08X}，{}", raw, reason)
    }
}

/// 挂载失败时记录一次 WinFsp 运行环境摘要，方便拿着日志直接判断
/// 是不是装重了、加载错了 dll。
#[cfg(windows)]
pub(crate) fn winfsp_env_summary() -> String {
    let mut parts = vec![format!("dll={}", loaded_winfsp_dll())];
    match winfsp_installed_version() {
        Some((major, minor)) => parts.push(format!("已装版本={}.{}", major, minor)),
        None => parts.push("已装版本=未检测到".to_string()),
    }
    if let Some(dir) = reg_string("SOFTWARE\\WOW6432Node\\WinFsp", "InstallDir") {
        parts.push(format!("InstallDir={}", dir.trim()));
    }
    let sxs_root = Path::new(r"C:\Program Files (x86)\WinFsp\SxS");
    let instances: Vec<String> = std::fs::read_dir(sxs_root)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect()
        })
        .unwrap_or_default();
    parts.push(format!(
        "SxS实例={}",
        if instances.is_empty() {
            "无".to_string()
        } else {
            instances.join(",")
        }
    ));
    let services = winfsp_service_names();
    parts.push(format!(
        "服务={}",
        if services.is_empty() {
            "无".to_string()
        } else {
            services.join(",")
        }
    ));
    parts.join(" | ")
}

/// 注册表里登记的所有 WinFsp* 服务名。
#[cfg(windows)]
pub(crate) fn winfsp_service_names() -> Vec<String> {
    const ERROR_SUCCESS: i32 = 0;
    const ERROR_NO_MORE_ITEMS: i32 = 259;

    #[link(name = "advapi32")]
    extern "system" {
        #[link_name = "RegOpenKeyExW"]
        fn reg_open(
            hkey: isize,
            subkey: *const u16,
            opts: u32,
            rights: u32,
            out: *mut isize,
        ) -> i32;
        #[link_name = "RegEnumKeyExW"]
        fn reg_enum(
            hkey: isize,
            index: u32,
            name: *mut u16,
            name_len: *mut u32,
            reserved: *mut u32,
            class: *mut u16,
            class_len: *mut u32,
            last_write: *mut u64,
        ) -> i32;
        #[link_name = "RegCloseKey"]
        fn reg_close(hkey: isize) -> i32;
    }

    let mut names = Vec::new();
    let sub = wide_str(r"SYSTEM\CurrentControlSet\Services");
    let mut key: isize = 0;
    // HKEY_LOCAL_MACHINE = 0x80000002, KEY_READ = 0x20019
    let ok = unsafe { reg_open(0x8000_0002isize, sub.as_ptr(), 0, 0x0002_0019, &mut key) };
    if ok != ERROR_SUCCESS {
        return names;
    }
    let mut index = 0u32;
    loop {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let r = unsafe {
            reg_enum(
                key,
                index,
                buf.as_mut_ptr(),
                &mut len,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if r == ERROR_NO_MORE_ITEMS {
            break;
        }
        if r != ERROR_SUCCESS {
            break;
        }
        let name = String::from_utf16_lossy(&buf[..len as usize]);
        if name.to_lowercase().contains("winfsp") {
            names.push(name);
        }
        index += 1;
    }
    unsafe { reg_close(key) };
    names
}

/// 当前进程实际加载的 winfsp dll 路径（没有就是 <未加载>）。
#[cfg(windows)]
pub(crate) fn loaded_winfsp_dll() -> String {
    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "GetModuleHandleW"]
        fn get_module(name: *const u16) -> isize;
        #[link_name = "GetModuleFileNameW"]
        fn get_module_file(module: isize, buf: *mut u16, size: u32) -> u32;
    }
    let name = wide_str("winfsp-x64.dll");
    let module = unsafe { get_module(name.as_ptr()) };
    if module == 0 {
        return "<未加载>".to_string();
    }
    let mut buf = [0u16; 512];
    let len = unsafe { get_module_file(module, buf.as_mut_ptr(), buf.len() as u32) };
    String::from_utf16_lossy(&buf[..len as usize])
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
pub(crate) fn preload_system_winfsp() {
    #[link(name = "kernel32")]
    extern "system" {
        #[link_name = "LoadLibraryW"]
        fn load_library(name: *const u16) -> isize;
    }

    // 读 WinFsp 安装目录（HKLM），复用文件里已有的 reg_string
    let Some(dir) = reg_string("SOFTWARE\\WOW6432Node\\WinFsp", "InstallDir") else {
        return;
    };
    let base = std::path::PathBuf::from(&dir);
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
