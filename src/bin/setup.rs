//! WebDAV挂载盘 原生安装 / 卸载程序（Rust + Win32 原生控件，替代原来的 NSIS）。
//!
//! 一个 exe 同时承担三种角色：
//!   1. 安装包：payload（主程序、图标、winfsp-x64.dll、WinFsp-x64.msi）拼在自己
//!      PE 尾部，末尾 32 字节是 footer（magic + 各段偏移）。
//!   2. 卸载程序：安装时把自身截断掉 payload 写成 `<安装目录>\uninstall.exe`，
//!      运行时靠 `--uninstall` 或文件名里的 uninstall 识别。
//!   3. 打包器：`--pack --dir <素材目录> --out <输出>` 生成上面的安装包。
//!
//! 静默模式沿用 NSIS 的约定：`/S` 安装、`/S --uninstall` 卸载（保留用户数据）。

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::ffi::{c_void, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};


// ---------------------------------------------------------------- 常量

const PRODUCT: &str = "WebDavMount";
const SHORTCUT: &str = "WebDAV挂载盘";
const DEFAULT_DIR: &str = r"D:\Program Files\WebDavMount";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// 随包文件（顺序即写入索引的顺序）
const PAYLOAD_FILES: [&str; 4] = [
    "WebDavMount.exe",
    "WebDavMount.ico",
    "winfsp-x64.dll",
    "WinFsp-x64.msi",
];

const MAGIC: &[u8; 8] = b"WDMSETUP";
const FOOTER_LEN: usize = 32;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;


// ---------------------------------------------------------------- Win32 绑定

#[link(name = "advapi32")]
extern "system" {
    fn RegGetValueW(
        key: isize,
        subkey: *const u16,
        value: *const u16,
        flags: u32,
        data_type: *mut u32,
        data: *mut u8,
        size: *mut u32,
    ) -> i32;
    fn RegSetKeyValueW(
        key: isize,
        subkey: *const u16,
        value: *const u16,
        data_type: u32,
        data: *const u8,
        size: u32,
    ) -> i32;
    fn RegDeleteTreeW(key: isize, subkey: *const u16) -> i32;
    fn RegDeleteKeyW(key: isize, subkey: *const u16) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

#[link(name = "version")]
extern "system" {
    fn GetFileVersionInfoSizeW(file: *const u16, handle: *mut u32) -> u32;
    fn GetFileVersionInfoW(file: *const u16, handle: u32, len: u32, data: *mut c_void) -> i32;
    fn VerQueryValueW(
        block: *const c_void,
        sub: *const u16,
        out: *mut *mut c_void,
        len: *mut u32,
    ) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, flags: u32) -> i32;
    fn CoCreateInstance(
        clsid: *const Guid,
        outer: *mut c_void,
        cls_ctx: u32,
        iid: *const Guid,
        out: *mut *mut c_void,
    ) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn SHChangeNotify(event: i32, flags: u32, item1: *const c_void, item2: *const c_void);
}

const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
const REG_SZ: u32 = 1;

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

fn wide_path(p: &Path) -> Vec<u16> {
    p.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

// system32 的 compressapi.dll 在精简版 Windows 上可能整个缺失（本机就没有），
// 所以改用 ntdll 的通用压缩接口：XPRESS Huffman，压缩率约 55%，零附加依赖。
#[link(name = "ntdll")]
extern "system" {
    fn RtlGetCompressionWorkSpaceSize(format: u16, ws: *mut u32, frag: *mut u32) -> i32;
    fn RtlCompressBuffer(
        format: u16,
        input: *const u8,
        in_size: u32,
        output: *mut u8,
        out_size: u32,
        chunk_size: u32,
        final_size: *mut u32,
        workspace: *mut c_void,
    ) -> i32;
    /// XPRESS_HUFF 只能用带 workspace 的 Ex 版本解压，
    /// 用 RtlDecompressBuffer 会返回 0xC00000E8（缓冲区数据不合法）。
    fn RtlDecompressBufferEx(
        format: u16,
        output: *mut u8,
        out_size: u32,
        input: *const u8,
        in_size: u32,
        final_size: *mut u32,
        workspace: *mut c_void,
    ) -> i32;
}

const COMPRESSION_FORMAT_XPRESS_HUFF: u16 = 0x0004;

fn lzms_compress(data: &[u8]) -> Option<Vec<u8>> {
    let mut ws_size = 0u32;
    let mut frag = 0u32;
    if unsafe {
        RtlGetCompressionWorkSpaceSize(COMPRESSION_FORMAT_XPRESS_HUFF, &mut ws_size, &mut frag)
    } != 0
    {
        return None;
    }
    let mut workspace = vec![0u8; ws_size as usize];

    let mut cap = data.len() + data.len() / 8 + 65536;
    loop {
        let mut out = vec![0u8; cap];
        let mut final_size = 0u32;
        let st = unsafe {
            RtlCompressBuffer(
                COMPRESSION_FORMAT_XPRESS_HUFF,
                data.as_ptr(),
                data.len() as u32,
                out.as_mut_ptr(),
                cap as u32,
                4096,
                &mut final_size,
                workspace.as_mut_ptr() as *mut c_void,
            )
        };
        if st == 0 {
            out.truncate(final_size as usize);
            return Some(out);
        }
        // 0xC0000023 = STATUS_BUFFER_TOO_SMALL，放大再来
        if st == 0xC000_0023u32 as i32 && cap < data.len() * 4 {
            cap = cap * 2 + 65536;
            continue;
        }
        return None;
    }
}

fn lzms_decompress(data: &[u8], orig_size: usize) -> Option<Vec<u8>> {
    let mut ws_size = 0u32;
    let mut frag = 0u32;
    if unsafe {
        RtlGetCompressionWorkSpaceSize(COMPRESSION_FORMAT_XPRESS_HUFF, &mut ws_size, &mut frag)
    } != 0
    {
        return None;
    }
    let mut workspace = vec![0u8; ws_size as usize];
    let mut out = vec![0u8; orig_size];
    let mut final_size = 0u32;
    let st = unsafe {
        RtlDecompressBufferEx(
            COMPRESSION_FORMAT_XPRESS_HUFF,
            out.as_mut_ptr(),
            orig_size as u32,
            data.as_ptr(),
            data.len() as u32,
            &mut final_size,
            workspace.as_mut_ptr() as *mut c_void,
        )
    };
    if st != 0 || final_size as usize != orig_size {
        log_line(&format!(
            "解压失败 status=0x{:08X} size={}/{}",
            st as u32, final_size, orig_size
        ));
        return None;
    }
    Some(out)
}

// ---------------------------------------------------------------- payload

struct Footer {
    base_size: usize,
    index_offset: usize,
    index_size: usize,
}

struct Item {
    name: String,
    /// 压缩块在数据区里的偏移
    offset: usize,
    /// 压缩后大小
    csize: usize,
    /// 原大小
    usize_: usize,
}

fn parse_footer(bytes: &[u8]) -> Option<Footer> {
    if bytes.len() < FOOTER_LEN {
        return None;
    }
    let tail = &bytes[bytes.len() - FOOTER_LEN..];
    if &tail[0..8] != MAGIC {
        return None;
    }
    let u64_at = |i: usize| -> usize {
        let mut b = [0u8; 8];
        b.copy_from_slice(&tail[i..i + 8]);
        u64::from_le_bytes(b) as usize
    };
    Some(Footer {
        base_size: u64_at(8),
        index_offset: u64_at(16),
        index_size: u64_at(24),
    })
}

fn read_index(bytes: &[u8], footer: &Footer) -> Option<Vec<Item>> {
    let end = footer.index_offset.checked_add(footer.index_size)?;
    if end > bytes.len() || footer.index_offset < footer.base_size {
        return None;
    }
    let text = std::str::from_utf8(&bytes[footer.index_offset..end]).ok()?;
    let mut items = Vec::new();
    for line in text.lines() {
        let mut f = line.split('\t');
        let name = f.next()?.to_string();
        let offset: usize = f.next()?.parse().ok()?;
        let csize: usize = f.next()?.parse().ok()?;
        let usize_: usize = f.next()?.parse().ok()?;
        items.push(Item {
            name,
            offset,
            csize,
            usize_,
        });
    }
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

fn payload_bytes<'a>(bytes: &'a [u8], footer: &Footer, item: &Item) -> Option<&'a [u8]> {
    let start = footer.base_size.checked_add(item.offset)?;
    let end = start.checked_add(item.csize)?;
    if end > footer.index_offset {
        return None;
    }
    Some(&bytes[start..end])
}

/// 打包：把素材目录里的随包文件拼到自身尾部，写出安装包。
fn pack(dir: &Path, out: &Path) -> Result<(), String> {
    let self_path = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut base = std::fs::read(&self_path).map_err(|e| format!("读取自身失败: {e}"))?;
    if let Some(f) = parse_footer(&base) {
        base.truncate(f.base_size);
    }

    let mut data: Vec<u8> = Vec::new();
    let mut index = String::new();
    for name in PAYLOAD_FILES {
        let bytes = std::fs::read(dir.join(name))
            .map_err(|e| format!("缺少随包文件 {name}: {e}"))?;
        let packed = lzms_compress(&bytes)
            .ok_or_else(|| format!("压缩 {name} 失败（系统 compressapi 不可用）"))?;
        index.push_str(&format!(
            "{}\t{}\t{}\t{}\n",
            name,
            data.len(),
            packed.len(),
            bytes.len()
        ));
        data.extend_from_slice(&packed);
    }

    let base_size = base.len();
    let index_offset = base_size + data.len();
    let index_bytes = index.into_bytes();
    base.extend_from_slice(&data);
    base.extend_from_slice(&index_bytes);
    base.extend_from_slice(MAGIC);
    base.extend_from_slice(&(base_size as u64).to_le_bytes());
    base.extend_from_slice(&(index_offset as u64).to_le_bytes());
    base.extend_from_slice(&(index_bytes.len() as u64).to_le_bytes());

    std::fs::write(out, &base).map_err(|e| format!("写输出失败: {e}"))?;
    Ok(())
}

// ---------------------------------------------------------------- 注册表

fn reg_get_string(key: isize, subkey: &str, value: &str) -> Option<String> {
    let sk = wide(subkey);
    let v = wide(value);
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    // RRF_RT_REG_SZ = 2
    let ok = unsafe {
        RegGetValueW(
            key,
            sk.as_ptr(),
            v.as_ptr(),
            2,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    if ok != 0 || size < 2 {
        return None;
    }
    let len = (size as usize) / 2;
    Some(String::from_utf16_lossy(&buf[..len - 1]))
}

fn reg_set_string(key: isize, subkey: &str, value: &str, data: &str) -> bool {
    let sk = wide(subkey);
    let v = wide(value);
    let d = wide(data);
    let bytes = (d.len() * 2) as u32;
    let ok = unsafe {
        RegSetKeyValueW(
            key,
            sk.as_ptr(),
            v.as_ptr(),
            REG_SZ,
            d.as_ptr() as *const u8,
            bytes,
        )
    };
    ok == 0
}

fn reg_delete_tree(key: isize, subkey: &str) {
    let sk = wide(subkey);
    unsafe {
        RegDeleteTreeW(key, sk.as_ptr());
        RegDeleteKeyW(key, sk.as_ptr());
    }
}

// ---------------------------------------------------------------- 快捷方式

#[repr(C)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const CLSID_SHELLLINK: Guid = Guid {
    d1: 0x0002_1401,
    d2: 0x0000,
    d3: 0x0000,
    d4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_ISHELLLINKW: Guid = Guid {
    d1: 0x0002_14F9,
    d2: 0x0000,
    d3: 0x0000,
    d4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};
const IID_IPERSISTFILE: Guid = Guid {
    d1: 0x0000_010b,
    d2: 0x0000,
    d3: 0x0000,
    d4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

unsafe fn vtable_fn<T>(obj: *mut c_void, index: usize) -> T {
    let vt = *(obj as *mut *const *const c_void);
    std::mem::transmute_copy(&*vt.add(index))
}

fn log_line(msg: &str) {
    use std::io::Write;
    let path = std::env::temp_dir().join("wdm-setup.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{}", msg);
    }
}

/// 用 IShellLinkW + IPersistFile 写一个 .lnk。
fn create_shortcut(lnk: &Path, target: &Path, workdir: &Path, icon: &Path) -> bool {
    unsafe {
        // COINIT_APARTMENTTHREADED = 2
        let _ = CoInitializeEx(std::ptr::null_mut(), 2);
        let mut link: *mut c_void = std::ptr::null_mut();
        let hr = CoCreateInstance(
            &CLSID_SHELLLINK,
            std::ptr::null_mut(),
            1, // CLSCTX_INPROC_SERVER
            &IID_ISHELLLINKW,
            &mut link,
        );
        if hr < 0 || link.is_null() {
            log_line(&format!("CoCreateInstance 失败 hr=0x{:08X}", hr as u32));
            return false;
        }

        type SetStr = unsafe extern "system" fn(*mut c_void, *const u16) -> i32;
        let set_path: SetStr = vtable_fn(link, 20);
        set_path(link, wide_path(target).as_ptr());
        let set_workdir: SetStr = vtable_fn(link, 9);
        set_workdir(link, wide_path(workdir).as_ptr());
        // SetIconLocation(path, index) —— 两个参数，单独取函数指针
        type SetIcon = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32;
        let set_icon: SetIcon = vtable_fn(link, 17);
        set_icon(link, wide_path(icon).as_ptr(), 0);

        let mut persist: *mut c_void = std::ptr::null_mut();
        type QueryInterface =
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
        let qi: QueryInterface = vtable_fn(link, 0);
        let hr = qi(link, &IID_IPERSISTFILE, &mut persist);
        let mut ok = false;
        if hr >= 0 && !persist.is_null() {
            type Save = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32;
            let save: Save = vtable_fn(persist, 6);
            ok = save(persist, wide_path(lnk).as_ptr(), 1) >= 0;
            if !ok {
                log_line(&format!("IPersistFile::Save 失败: {}", lnk.display()));
            }
            type Release = unsafe extern "system" fn(*mut c_void) -> u32;
            let release: Release = vtable_fn(persist, 2);
            release(persist);
        }
        type Release = unsafe extern "system" fn(*mut c_void) -> u32;
        let release: Release = vtable_fn(link, 2);
        release(link);
        ok
    }
}

fn shell_refresh() {
    const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
    unsafe { SHChangeNotify(SHCNE_ASSOCCHANGED, 0, std::ptr::null(), std::ptr::null()) };
}

// ---------------------------------------------------------------- WinFsp 检测

/// 返回已装 WinFsp 的 dll 路径与版本号（major, minor）。
fn detect_winfsp() -> Option<(PathBuf, u16, u16)> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for key in ["SOFTWARE\\WOW6432Node\\WinFsp", "SOFTWARE\\WinFsp"] {
        if let Some(d) = reg_get_string(HKEY_LOCAL_MACHINE, key, "InstallDir") {
            if !d.trim().is_empty() {
                dirs.push(PathBuf::from(d));
            }
        }
    }
    for base in [r"C:\Program Files (x86)\WinFsp", r"C:\Program Files\WinFsp"] {
        dirs.push(PathBuf::from(base));
    }

    for dir in dirs {
        for dll in [dir.join("winfsp-x64.dll"), dir.join("bin").join("winfsp-x64.dll")] {
            if dll.is_file() {
                if let Some((major, minor)) = file_version(&dll) {
                    return Some((dll, major, minor));
                }
            }
        }
    }
    None
}

/// 读 exe/dll 的固定文件版本 (major, minor)。
fn file_version(path: &Path) -> Option<(u16, u16)> {
    let p = wide_path(path);
    unsafe {
        let mut handle = 0u32;
        let size = GetFileVersionInfoSizeW(p.as_ptr(), &mut handle);
        if size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        if GetFileVersionInfoW(p.as_ptr(), handle, size, buf.as_mut_ptr() as *mut c_void) == 0 {
            return None;
        }
        let sub = wide("\\");
        let mut out: *mut c_void = std::ptr::null_mut();
        let mut len = 0u32;
        if VerQueryValueW(
            buf.as_ptr() as *const c_void,
            sub.as_ptr(),
            &mut out,
            &mut len,
        ) == 0
            || out.is_null()
        {
            return None;
        }
        // VS_FIXEDFILEINFO: dwSignature, dwStrucVersion, dwFileVersionMS, dwFileVersionLS ...
        let info = out as *const u32;
        let ms = *info.add(2);
        Some(((ms >> 16) as u16, (ms & 0xFFFF) as u16))
    }
}

fn winfsp_recent(v: &Option<(PathBuf, u16, u16)>) -> bool {
    match v {
        Some((_, major, minor)) => *major > 2 || (*major == 2 && *minor >= 2),
        None => false,
    }
}

// ---------------------------------------------------------------- 安装

type Progress = Arc<dyn Fn(&str, f32) + Send + Sync>;

fn run_hidden(cmd: &str, args: &[&str]) -> Option<i32> {
    std::process::Command::new(cmd)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .ok()
        .and_then(|s| s.code())
}

fn kill_running_app() {
    let _ = run_hidden("taskkill", &["/IM", "WebDavMount.exe", "/F"]);
    std::thread::sleep(std::time::Duration::from_millis(600));
}

fn parent_of(dir: &Path) -> PathBuf {
    dir.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| dir.to_path_buf())
}

fn data_backup_dir(dir: &Path) -> PathBuf {
    parent_of(dir).join("WebDavMount-用户数据")
}

/// 把上次卸载时保留的数据搬回安装目录。
fn restore_kept_data(dir: &Path) {
    let bak = data_backup_dir(dir);
    if !bak.exists() {
        return;
    }
    for name in ["config.json", "secrets.bin", "settings.json"] {
        let from = bak.join(name);
        if from.is_file() {
            let to = dir.join(name);
            let _ = std::fs::remove_file(&to);
            let _ = std::fs::rename(&from, &to);
        }
    }
    let cache_from = bak.join("Cache");
    if cache_from.is_dir() {
        let cache_to = dir.join("Cache");
        let _ = std::fs::remove_dir_all(&cache_to);
        let _ = std::fs::rename(&cache_from, &cache_to);
    }
    let _ = std::fs::remove_dir(&bak);
}

fn install(dir: &Path, progress: Progress) -> Result<(), String> {
    progress("准备安装目录", 0.03);
    std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败: {e}"))?;

    // 结束正在运行的主程序，否则覆盖 exe 会失败
    progress("结束正在运行的程序", 0.06);
    kill_running_app();

    // 解包自身 payload
    let self_path = std::env::current_exe().map_err(|e| e.to_string())?;
    let bytes = std::fs::read(&self_path).map_err(|e| format!("读取安装包失败: {e}"))?;
    let footer = parse_footer(&bytes).ok_or_else(|| {
        "安装包缺少数据段（这是开发版安装器，请先运行 --pack 打包）".to_string()
    })?;
    let items = read_index(&bytes, &footer).ok_or_else(|| "安装包索引损坏".to_string())?;

    let total: usize = items.iter().map(|i| i.usize_).sum();
    let mut written = 0usize;
    for item in &items {
        let packed = payload_bytes(&bytes, &footer, item)
            .ok_or_else(|| format!("安装包内文件 {} 数据不完整", item.name))?;
        let data = lzms_decompress(packed, item.usize_)
            .ok_or_else(|| format!("解压 {} 失败（安装包可能已损坏）", item.name))?;
        let target = dir.join(&item.name);
        std::fs::write(&target, &data).map_err(|e| format!("写入 {} 失败: {e}", item.name))?;
        written += data.len();
        progress(
            &format!("释放 {}", item.name),
            0.08 + 0.32 * (written as f32 / total.max(1) as f32),
        );
    }

    // 清理老版本遗留
    progress("清理旧版本残留", 0.42);
    for name in ["WebDavClient.exe", "winfsp-x64.sys"] {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let _ = std::fs::remove_dir_all(dir.join("SxS"));
    let _ = std::fs::create_dir_all(dir.join("Cache"));

    progress("恢复上次保留的用户数据", 0.46);
    restore_kept_data(dir);

    // WinFsp
    progress("检查 WinFsp 运行时", 0.5);
    let detected = detect_winfsp();
    if winfsp_recent(&detected) {
        progress("已检测到可用的 WinFsp，跳过驱动安装", 0.78);
    } else {
        let state = if detected.is_some() { "升级" } else { "安装" };
        progress(&format!("正在{state} WinFsp 运行时…"), 0.55);
        let msi = dir.join("WinFsp-x64.msi");
        if !msi.is_file() {
            progress("安装包未附带 WinFsp，请手动安装后重试", 0.78);
        } else {
            let code = run_hidden(
                "msiexec",
                &["/i", &msi.to_string_lossy(), "/passive", "/norestart"],
            );
            match code {
                Some(0) => progress("WinFsp 运行时安装完成", 0.78),
                Some(3010) => progress("WinFsp 已安装，建议重启后再挂载", 0.78),
                Some(c) => {
                    return Err(format!(
                        "WinFsp 驱动安装失败（返回码 {c}）。\n\
                         常见原因：旧版 WinFsp 仍在运行或存在安装残留。\n\
                         请先在「应用和功能」里卸载旧版 WinFsp、重启后再试，\n\
                         也可以手动安装安装目录下的 WinFsp-x64.msi。"
                    ))
                }
                None => return Err("无法启动 msiexec，请手动安装 WinFsp-x64.msi".to_string()),
            }
        }
    }

    // 卸载程序：自身截断掉 payload 后的副本。必须在建快捷方式之前写好，
    // 开始菜单里的「卸载 …」要指向它。
    progress("写入卸载程序", 0.84);
    let uninst = dir.join("uninstall.exe");
    std::fs::write(&uninst, &bytes[..footer.base_size])
        .map_err(|e| format!("写入卸载程序失败: {e}"))?;

    // 快捷方式：开始菜单里做成「一个文件夹 + 主程序 + 卸载」两层，
    // 和系统里其它软件一样展开成一组，而不是平铺两个条目。
    progress("创建快捷方式", 0.88);
    let exe = dir.join("WebDavMount.exe");
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let desk = PathBuf::from(profile)
            .join("Desktop")
            .join(format!("{SHORTCUT}.lnk"));
        create_shortcut(&desk, &exe, dir, &exe);
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let programs = PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs");
        // 顺手清掉老版 NSIS 用英文名建的那一层，避免开始菜单出现两组
        let _ = std::fs::remove_dir_all(programs.join(PRODUCT));
        let menu_dir = programs.join(SHORTCUT);
        let _ = std::fs::remove_dir_all(&menu_dir);
        let _ = std::fs::create_dir_all(&menu_dir);
        create_shortcut(
            &menu_dir.join(format!("{SHORTCUT}.lnk")),
            &exe,
            dir,
            &exe,
        );
        create_shortcut(
            &menu_dir.join(format!("卸载 {SHORTCUT}.lnk")),
            &uninst,
            dir,
            &uninst,
        );
    }
    shell_refresh();

    // 注册表
    progress("写入注册表", 0.95);
    let inst = dir.to_string_lossy().to_string();
    reg_set_string(HKEY_CURRENT_USER, "Software\\WebDavMount", "InstallPath", &inst);
    let uninst_key = "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\WebDavMount";
    reg_set_string(HKEY_LOCAL_MACHINE, uninst_key, "DisplayName", PRODUCT);
    reg_set_string(HKEY_LOCAL_MACHINE, uninst_key, "DisplayVersion", VERSION);
    reg_set_string(HKEY_LOCAL_MACHINE, uninst_key, "InstallLocation", &inst);
    reg_set_string(
        HKEY_LOCAL_MACHINE,
        uninst_key,
        "UninstallString",
        &uninst.to_string_lossy(),
    );

    progress("安装完成", 1.0);
    Ok(())
}

// ---------------------------------------------------------------- 卸载

fn uninstall(dir: &Path, keep_data: bool, progress: Progress) -> Result<(), String> {
    progress("结束正在运行的程序", 0.08);
    kill_running_app();

    let bak = data_backup_dir(dir);
    if keep_data {
        progress(&format!("保留用户数据到 {}", bak.display()), 0.25);
        let _ = std::fs::create_dir_all(&bak);
        for name in ["config.json", "secrets.bin", "settings.json"] {
            let from = dir.join(name);
            if from.is_file() {
                let to = bak.join(name);
                let _ = std::fs::remove_file(&to);
                let _ = std::fs::rename(&from, &to);
            }
        }
        let cache = dir.join("Cache");
        if cache.is_dir() {
            let to = bak.join("Cache");
            let _ = std::fs::remove_dir_all(&to);
            let _ = std::fs::rename(&cache, &to);
        }
        // 没有任何数据可留时不要留下空目录
        let _ = std::fs::remove_dir(&bak);
    } else {
        progress("删除配置、密码与缓存", 0.25);
        let _ = std::fs::remove_dir_all(&bak);
    }

    progress("删除快捷方式", 0.4);
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let desk = PathBuf::from(profile).join("Desktop");
        let _ = std::fs::remove_file(desk.join(format!("{SHORTCUT}.lnk")));
        let _ = std::fs::remove_file(desk.join(format!("{PRODUCT}.lnk")));
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let programs = PathBuf::from(appdata).join("Microsoft\\Windows\\Start Menu\\Programs");
        let _ = std::fs::remove_dir_all(programs.join(SHORTCUT));
        let _ = std::fs::remove_dir_all(programs.join(PRODUCT));
    }
    shell_refresh();

    progress("清理注册表", 0.55);
    reg_delete_tree(
        HKEY_LOCAL_MACHINE,
        "Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\WebDavMount",
    );
    reg_delete_tree(HKEY_CURRENT_USER, "Software\\WebDavMount");

    // 自身在安装目录里删不掉自己：复制到临时目录，由副本等本进程退出后收尾
    progress("删除程序文件", 0.7);
    let self_path = std::env::current_exe().map_err(|e| e.to_string())?;
    let temp = std::env::temp_dir().join(format!(
        "wdm-uninstall-{}.exe",
        std::process::id()
    ));
    let spawned = std::fs::copy(&self_path, &temp).is_ok()
        && std::process::Command::new(&temp)
            .arg("--cleanup")
            .arg(dir)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok();

    if !spawned {
        // 兜底：标记自身重启后删除，其余文件先删
        let dirs: Vec<PathBuf> = std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p != &self_path)
                    .collect()
            })
            .unwrap_or_default();
        for p in dirs {
            if p.is_dir() {
                let _ = std::fs::remove_dir_all(&p);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
        unsafe {
            MoveFileExW(wide_path(&self_path).as_ptr(), std::ptr::null(), 4);
        }
    }

    progress("卸载完成", 1.0);
    Ok(())
}

/// `--cleanup <dir>`：等原进程退出后删掉整个安装目录，再把自己标成重启后删除。
fn cleanup(dir: &Path) {
    std::thread::sleep(std::time::Duration::from_millis(900));
    kill_running_app();
    for _ in 0..5 {
        if std::fs::remove_dir_all(dir).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
    }

    // 顺手清掉以前卸载没删干净的临时副本
    if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name.starts_with("wdm-uninstall-") && name.ends_with(".exe") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    if let Ok(self_path) = std::env::current_exe() {
        // 自己还被本进程占用：交给一个短命 cmd 在退出后删掉
        let path_str = self_path.to_string_lossy().to_string();
        let spawned = std::process::Command::new("cmd")
            .args([
                "/c", "ping", "-n", "2", "127.0.0.1", ">", "nul", "&", "del", "/f", "/q",
                &path_str,
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok();
        if !spawned {
            unsafe {
                MoveFileExW(wide_path(&self_path).as_ptr(), std::ptr::null(), 4);
            }
        }
    }
}

// ---------------------------------------------------------------- UI（Win32 原生控件）
//
// 不用 egui：安装器外壳从 4.1 MB 降到几百 KB。所有控件自绘（进度条、按钮、复选框），
// 只有路径输入框用原生 EDIT（要输入法、光标、选择，自绘不值当）。

use std::mem::zeroed;

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Install,
    Uninstall,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Options,
    Working,
    Done,
    Failed,
}

struct Shared {
    phase: Phase,
    text: String,
    progress: f32,
    result: Option<Result<String, String>>,
}

// ---------- 几何

#[derive(Clone, Copy, Default)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    fn right(&self) -> i32 {
        self.x + self.w
    }
    fn bottom(&self) -> i32 {
        self.y + self.h
    }
    fn contains(&self, px: i32, py: i32) -> bool {
        px >= self.x && px < self.right() && py >= self.y && py < self.bottom()
    }
    fn as_rect_i(&self) -> RectI {
        RectI {
            left: self.x,
            top: self.y,
            right: self.right(),
            bottom: self.bottom(),
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RectI {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

fn rgb(r: u8, g: u8, b: u8) -> u32 {
    ((b as u32) << 16) | ((g as u32) << 8) | (r as u32)
}

const C_DARK: u32 = 0x0029_231F; // #1F2329
const C_GRAY: u32 = 0x0099_8F8A; // #8A8F99
const C_ACCENT: u32 = 0x00FF_9E40; // #409EFF
const C_ACCENT_DARK: u32 = 0x00C8_6816; // #1668C8
const C_BORDER: u32 = 0x00E6_E0DC; // #DCE0E6
const C_TRACK: u32 = 0x00F5_F2F0; // #F0F2F5
const C_GREEN: u32 = 0x006A_A53A; // #3AA56A
const C_RED: u32 = 0x006C_6CF5; // #F56C6C
const C_RED_DARK: u32 = 0x004A_4AD9; // #D94A4A
const C_KEEP_BG: u32 = 0x00FF_F5EC; // #ECF5FF
const C_KEEP_BG_PRESS: u32 = 0x00FF_E0C9; // #C9E0FF

// 控件 id
const ID_BROWSE: u32 = 1;
const ID_PRIMARY: u32 = 2;
const ID_KEEP: u32 = 3;
const ID_WIPE: u32 = 4;
const ID_CHECK: u32 = 5;

// ---------- Win32 类型与函数

type WndProc = unsafe extern "system" fn(isize, u32, usize, isize) -> isize;

#[repr(C)]
struct WndClassW {
    style: u32,
    wnd_proc: Option<WndProc>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: isize,
    icon: isize,
    cursor: isize,
    background: isize,
    menu_name: *const u16,
    class_name: *const u16,
}

#[repr(C)]
struct Msg {
    hwnd: isize,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    pt_x: i32,
    pt_y: i32,
    private: u32,
}

#[repr(C)]
struct PaintStruct {
    hdc: isize,
    f_erase: i32,
    rc_paint: RectI,
    f_restore: i32,
    f_inc_update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
struct BrowseInfoW {
    hwnd_owner: isize,
    pidl_root: *const c_void,
    display_name: *mut u16,
    title: *const u16,
    flags: u32,
    callback: *const c_void,
    lparam: isize,
    image: i32,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(cls: *const WndClassW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        name: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: isize,
        menu: isize,
        instance: isize,
        param: *mut c_void,
    ) -> isize;
    fn DefWindowProcW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    fn ShowWindow(hwnd: isize, cmd: i32) -> i32;
    fn UpdateWindow(hwnd: isize) -> i32;
    fn GetMessageW(msg: *mut Msg, hwnd: isize, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn PostQuitMessage(code: i32);
    fn PostMessageW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> i32;
    fn SendMessageW(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize;
    fn InvalidateRect(hwnd: isize, rect: *const RectI, erase: i32) -> i32;
    fn GetClientRect(hwnd: isize, rect: *mut RectI) -> i32;
    fn BeginPaint(hwnd: isize, ps: *mut PaintStruct) -> isize;
    fn EndPaint(hwnd: isize, ps: *const PaintStruct) -> i32;
    fn GetWindowTextW(hwnd: isize, buf: *mut u16, len: i32) -> i32;
    fn SetWindowTextW(hwnd: isize, text: *const u16) -> i32;
    fn SetWindowPos(
        hwnd: isize,
        after: isize,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn EnableWindow(hwnd: isize, enable: i32) -> i32;
    fn LoadCursorW(instance: isize, name: *const u16) -> isize;
    fn SetCursor(cursor: isize) -> isize;
    fn GetSystemMetrics(index: i32) -> i32;
    fn AdjustWindowRectEx(rect: *mut RectI, style: u32, menu: i32, ex_style: u32) -> i32;
    fn SetProcessDPIAware() -> i32;
    fn SetProcessDpiAwarenessContext(ctx: isize) -> i32;
    fn GetDpiForWindow(hwnd: isize) -> u32;
    fn DestroyWindow(hwnd: isize) -> i32;
    fn SetCapture(hwnd: isize) -> isize;
    fn ReleaseCapture() -> i32;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, value: isize) -> isize;
    fn GetModuleHandleW(name: *const u16) -> isize;
    fn LoadIconW(instance: isize, name: *const u16) -> isize;
    fn LoadImageW(instance: isize, name: *const u16, kind: u32, cx: i32, cy: i32, load: u32)
        -> isize;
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
        strike: u32,
        charset: u32,
        out_precision: u32,
        clip_precision: u32,
        quality: u32,
        pitch: u32,
        face: *const u16,
    ) -> isize;
    fn SelectObject(hdc: isize, obj: isize) -> isize;
    fn DeleteObject(obj: isize) -> i32;
    fn SetTextColor(hdc: isize, color: u32) -> u32;
    fn SetBkColor(hdc: isize, color: u32) -> u32;
    fn SetBkMode(hdc: isize, mode: i32) -> i32;
    fn DrawTextW(hdc: isize, text: *const u16, len: i32, rect: *mut RectI, fmt: u32) -> i32;
    fn CreateSolidBrush(color: u32) -> isize;
    fn FillRect(hdc: isize, rect: *const RectI, brush: isize) -> i32;
    fn RoundRect(hdc: isize, l: i32, t: i32, r: i32, b: i32, ew: i32, eh: i32) -> i32;
    fn CreatePen(style: i32, width: i32, color: u32) -> isize;
    fn GetStockObject(index: i32) -> isize;
}

#[link(name = "shell32")]
extern "system" {
    fn SHBrowseForFolderW(bi: *mut BrowseInfoW) -> *const c_void;
    fn SHGetPathFromIDListW(pidl: *const c_void, path: *mut u16) -> i32;
}

#[link(name = "ole32")]
extern "system" {
    fn CoTaskMemFree(p: *mut c_void);
}

const WS_OVERLAPPEDWINDOW_NORESIZE: u32 = 0x00CF_0000; // WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX
const WS_CHILD: u32 = 0x4000_0000;
const WS_VISIBLE: u32 = 0x1000_0000;
const WS_TABSTOP: u32 = 0x0001_0000;
const WS_CLIPCHILDREN: u32 = 0x0200_0000;
const ES_LEFT: u32 = 0x0000;
const ES_AUTOHSCROLL: u32 = 0x0080;
const SW_SHOWNORMAL: i32 = 1;
const GWLP_USERDATA: i32 = -21;

const WM_PAINT: u32 = 0x000F;
const WM_CLOSE: u32 = 0x0010;
const WM_DESTROY: u32 = 0x0002;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_CTLCOLOREDIT: u32 = 0x0133;
const WM_APP_PROGRESS: u32 = 0x8000 + 1;
const WM_SETFONT: u32 = 0x0030;

const DT_LEFT: u32 = 0x0000;
const DT_CENTER: u32 = 0x0001;
const DT_TOP: u32 = 0x0000;
const DT_VCENTER: u32 = 0x0004;
const DT_SINGLELINE: u32 = 0x0020;
const DT_NOPREFIX: u32 = 0x0800;

const IDC_ARROW: isize = 32512;
const IDC_HAND: isize = 32649;

const BIF_RETURNONLYFSDIRS: u32 = 0x0000_0001;
const BIF_NEWDIALOGSTYLE: u32 = 0x0000_0040;

/// 逻辑像素 → 物理像素
fn sx(v: f32, scale: f32) -> i32 {
    (v * scale).round() as i32
}

struct Fonts {
    title: isize,
    body: isize,
    small: isize,
    strong: isize,
}

impl Fonts {
    fn new(scale: f32) -> Fonts {
        let face = wide("Microsoft YaHei UI");
        let mk = |px: f32, weight: i32| -> isize {
            unsafe {
                CreateFontW(
                    -sx(px, scale),
                    0,
                    0,
                    0,
                    weight,
                    0,
                    0,
                    0,
                    1, // DEFAULT_CHARSET
                    0,
                    0,
                    5, // CLEARTYPE_QUALITY
                    0,
                    face.as_ptr(),
                )
            }
        };
        Fonts {
            title: mk(21.0, 600),
            body: mk(14.0, 400),
            small: mk(12.5, 400),
            strong: mk(14.5, 600),
        }
    }

    fn destroy(&self) {
        for f in [self.title, self.body, self.small, self.strong] {
            if f != 0 {
                unsafe {
                    DeleteObject(f);
                }
            }
        }
    }
}

// ---------- App

struct App {
    mode: Mode,
    dir: String,
    winfsp_hint: String,
    run_after: bool,
    keep_choice: bool,
    shared: Arc<Mutex<Shared>>,
    scale: f32,
    hwnd: isize,
    h_edit: isize,
    fonts: Fonts,
    hover: u32,
    pressed: u32,
    // 布局
    r_edit: Rect,
    r_browse: Rect,
    r_primary: Rect,
    r_keep: Rect,
    r_wipe: Rect,
    r_check: Rect,
    r_progress: Rect,
}

const WIN_W: f32 = 560.0;
const WIN_H: f32 = 340.0;

impl App {
    fn invalidate(&self) {
        unsafe {
            InvalidateRect(self.hwnd, std::ptr::null(), 0);
        }
    }

    fn phase(&self) -> Phase {
        self.shared.lock().unwrap().phase
    }

    fn layout(&mut self) {
        let s = self.scale;
        let pad = 28.0;
        let content_w = WIN_W - pad * 2.0;

        if self.mode == Mode::Install {
            self.r_edit = Rect::new(sx(pad, s), sx(128.0, s), sx(content_w - 110.0, s), sx(32.0, s));
            self.r_browse = Rect::new(sx(pad + content_w - 100.0, s), sx(128.0, s), sx(100.0, s), sx(32.0, s));
            self.r_progress = Rect::new(sx(pad, s), sx(200.0, s), sx(content_w, s), sx(22.0, s));
            self.r_primary = Rect::new(sx(pad + content_w - 140.0, s), sx(274.0, s), sx(140.0, s), sx(38.0, s));
            self.r_check = Rect::new(sx(pad, s), sx(236.0, s), sx(18.0, s), sx(18.0, s));
        } else {
            let gap = 16.0;
            let half = ((content_w - gap) / 2.0).floor();
            self.r_progress = Rect::new(sx(pad, s), sx(165.0, s), sx(content_w, s), sx(22.0, s));
            self.r_keep = Rect::new(sx(pad, s), sx(170.0, s), sx(half, s), sx(52.0, s));
            self.r_wipe = Rect::new(sx(pad + half + gap, s), sx(170.0, s), sx(half, s), sx(52.0, s));
            self.r_primary = Rect::new(sx(pad + content_w - 110.0, s), sx(274.0, s), sx(110.0, s), sx(38.0, s));
        }
        // EDIT 位置跟着走（native 子窗口）
        if self.h_edit != 0 {
            unsafe {
                SetWindowPos(
                    self.h_edit,
                    0,
                    self.r_edit.x,
                    self.r_edit.y,
                    self.r_edit.w,
                    self.r_edit.h,
                    0x0004 | 0x0010, // SWP_NOZORDER | SWP_NOACTIVATE
                );
            }
        }
    }

    fn sync_controls(&self) {
        let phase = self.phase();
        if self.h_edit != 0 {
            unsafe {
                EnableWindow(self.h_edit, if phase == Phase::Options { 1 } else { 0 });
            }
        }
    }

    fn set_dir_from_edit(&mut self) {
        if self.h_edit == 0 {
            return;
        }
        let mut buf = [0u16; 520];
        let n = unsafe { GetWindowTextW(self.h_edit, buf.as_mut_ptr(), buf.len() as i32) };
        if n > 0 {
            let text = String::from_utf16_lossy(&buf[..n as usize]);
            if !text.trim().is_empty() {
                self.dir = text.trim().to_string();
            }
        }
    }

    fn set_edit_text(&self, text: &str) {
        if self.h_edit != 0 {
            let w = wide(text);
            unsafe {
                SetWindowTextW(self.h_edit, w.as_ptr());
            }
        }
    }

    fn browse(&mut self) {
        let mut display = [0u16; 260];
        let title = wide("选择安装位置");
        let mut bi = BrowseInfoW {
            hwnd_owner: self.hwnd,
            pidl_root: std::ptr::null(),
            display_name: display.as_mut_ptr(),
            title: title.as_ptr(),
            flags: BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE,
            callback: std::ptr::null(),
            lparam: 0,
            image: 0,
        };
        let pidl = unsafe { SHBrowseForFolderW(&mut bi) };
        if pidl.is_null() {
            return;
        }
        let mut path = [0u16; 520];
        let ok = unsafe { SHGetPathFromIDListW(pidl, path.as_mut_ptr()) };
        unsafe { CoTaskMemFree(pidl as *mut c_void) };
        if ok != 0 {
            let s = String::from_utf16_lossy(
                &path[..path.iter().position(|&c| c == 0).unwrap_or(0)],
            );
            if !s.is_empty() {
                self.dir = s;
                self.set_edit_text(&self.dir);
                self.invalidate();
            }
        }
    }

    fn start(&mut self) {
        {
            let mut st = self.shared.lock().unwrap();
            if st.phase == Phase::Working {
                return;
            }
            st.phase = Phase::Working;
            st.text = "开始处理…".to_string();
            st.progress = 0.0;
            st.result = None;
        }
        self.sync_controls();
        self.invalidate();

        let shared = self.shared.clone();
        let hwnd = self.hwnd;
        let dir = PathBuf::from(self.dir.clone());
        let mode = self.mode;
        let keep = self.keep_choice;
        let run_after = self.run_after;

        std::thread::spawn(move || {
            let progress: Progress = {
                let shared = shared.clone();
                Arc::new(move |text: &str, p: f32| {
                    if let Ok(mut st) = shared.lock() {
                        st.text = text.to_string();
                        st.progress = p;
                    }
                    unsafe {
                        PostMessageW(hwnd, WM_APP_PROGRESS, 0, 0);
                    }
                })
            };

            let result = match mode {
                Mode::Install => install(&dir, progress).map(|_| "安装完成".to_string()),
                Mode::Uninstall => uninstall(&dir, keep, progress).map(|_| "卸载完成".to_string()),
            };

            if result.is_ok() && mode == Mode::Install && run_after {
                // 立即运行交给 UI 按钮处理，这里不动
            }

            if let Ok(mut st) = shared.lock() {
                st.phase = if result.is_ok() {
                    Phase::Done
                } else {
                    Phase::Failed
                };
                st.result = Some(result);
            }
            unsafe {
                PostMessageW(hwnd, WM_APP_PROGRESS, 0, 0);
            }
        });
    }

    // ---------- 绘制

    fn fill(&self, hdc: isize, r: Rect, color: u32) {
        unsafe {
            let br = CreateSolidBrush(color);
            let ri = r.as_rect_i();
            FillRect(hdc, &ri, br);
            DeleteObject(br);
        }
    }

    fn round_fill(&self, hdc: isize, r: Rect, color: u32, radius: i32) {
        unsafe {
            let br = CreateSolidBrush(color);
            let pen = CreatePen(5, 0, 0); // PS_NULL
            let old_br = SelectObject(hdc, br);
            let old_pen = SelectObject(hdc, pen);
            RoundRect(hdc, r.x, r.y, r.right(), r.bottom(), radius, radius);
            SelectObject(hdc, old_br);
            SelectObject(hdc, old_pen);
            DeleteObject(br);
            DeleteObject(pen);
        }
    }

    fn round_stroke(&self, hdc: isize, r: Rect, color: u32, radius: i32, width: i32) {
        unsafe {
            let br = GetStockObject(5); // NULL_BRUSH
            let pen = CreatePen(0, width, color);
            let old_br = SelectObject(hdc, br);
            let old_pen = SelectObject(hdc, pen);
            RoundRect(hdc, r.x, r.y, r.right(), r.bottom(), radius, radius);
            SelectObject(hdc, old_br);
            SelectObject(hdc, old_pen);
            DeleteObject(pen);
        }
    }

    fn text(&self, hdc: isize, r: Rect, s: &str, font: isize, color: u32, fmt: u32) {
        unsafe {
            let old_font = SelectObject(hdc, font);
            SetTextColor(hdc, color);
            SetBkMode(hdc, 1); // TRANSPARENT
            let w = wide(s);
            let mut ri = r.as_rect_i();
            DrawTextW(
                hdc,
                w.as_ptr(),
                -1,
                &mut ri,
                fmt | DT_NOPREFIX | DT_SINGLELINE,
            );
            SelectObject(hdc, old_font);
        }
    }

    fn text_wrap(&self, hdc: isize, r: Rect, s: &str, font: isize, color: u32) {
        unsafe {
            let old_font = SelectObject(hdc, font);
            SetTextColor(hdc, color);
            SetBkMode(hdc, 1);
            let w = wide(s);
            let mut ri = r.as_rect_i();
            DrawTextW(
                hdc,
                w.as_ptr(),
                -1,
                &mut ri,
                DT_LEFT | DT_TOP | DT_NOPREFIX | 0x0010, // DT_WORDBREAK
            );
            SelectObject(hdc, old_font);
        }
    }

    /// 按钮 = 底色 + 文字色 + 可选描边 + 字体；参数虽多，但比拼装一个只用一次的
    /// 结构体更直观
    #[allow(clippy::too_many_arguments)]
    fn draw_button(
        &self,
        hdc: isize,
        r: Rect,
        label: &str,
        bg: u32,
        fg: u32,
        border: Option<u32>,
        font: isize,
    ) {
        let radius = sx(6.0, self.scale);
        self.round_fill(hdc, r, bg, radius);
        if let Some(c) = border {
            self.round_stroke(hdc, r, c, radius, sx(1.0, self.scale).max(1));
        }
        self.text(hdc, r, label, font, fg, DT_CENTER | DT_VCENTER);
    }

    fn paint(&mut self) {
        let mut ps: PaintStruct = unsafe { zeroed() };
        let hdc = unsafe { BeginPaint(self.hwnd, &mut ps) };
        if hdc == 0 {
            return;
        }
        let s = self.scale;
        let pad = 28.0;

        // 背景
        let mut cr: RectI = unsafe { zeroed() };
        unsafe { GetClientRect(self.hwnd, &mut cr) };
        let full = Rect::new(0, 0, cr.right, cr.bottom);
        self.fill(hdc, full, rgb(0xFF, 0xFF, 0xFF));

        let (phase, text, progress, result) = {
            let st = self.shared.lock().unwrap();
            (st.phase, st.text.clone(), st.progress, st.result.clone())
        };

        // 标题
        let title = match self.mode {
            Mode::Install => format!("{SHORTCUT}  安装"),
            Mode::Uninstall => format!("{SHORTCUT}  卸载"),
        };
        self.text(
            hdc,
            Rect::new(sx(pad, s), sx(22.0, s), sx(400.0, s), sx(30.0, s)),
            &title,
            self.fonts.title,
            C_DARK,
            DT_LEFT | DT_VCENTER,
        );
        self.text(
            hdc,
            Rect::new(sx(pad, s), sx(56.0, s), sx(300.0, s), sx(18.0, s)),
            &format!("版本 {VERSION}"),
            self.fonts.small,
            C_GRAY,
            DT_LEFT | DT_VCENTER,
        );

        match self.mode {
            Mode::Install => {
                self.text(
                    hdc,
                    Rect::new(sx(pad, s), sx(102.0, s), sx(200.0, s), sx(22.0, s)),
                    "安装到：",
                    self.fonts.body,
                    C_DARK,
                    DT_LEFT | DT_VCENTER,
                );
                // 浏览按钮
                let hot = self.hover == ID_BROWSE;
                let down = self.pressed == ID_BROWSE;
                let (bg, fg, bd) = if down {
                    (rgb(0xEC, 0xF5, 0xFF), C_ACCENT_DARK, Some(C_ACCENT))
                } else if hot {
                    (rgb(0xF5, 0xFA, 0xFF), C_ACCENT_DARK, Some(C_ACCENT))
                } else {
                    (rgb(0xFF, 0xFF, 0xFF), rgb(0x4E, 0x59, 0x66), Some(C_BORDER))
                };
                self.draw_button(hdc, self.r_browse, "浏览…", bg, fg, bd, self.fonts.body);

                // WinFsp 提示
                self.text(
                    hdc,
                    Rect::new(sx(pad, s), sx(168.0, s), sx(504.0, s), sx(18.0, s)),
                    &self.winfsp_hint,
                    self.fonts.small,
                    C_GRAY,
                    DT_LEFT | DT_VCENTER,
                );
            }
            Mode::Uninstall => {
                self.text_wrap(
                    hdc,
                    Rect::new(sx(pad, s), sx(96.0, s), sx(504.0, s), sx(52.0, s)),
                    "程序本体会被删除。挂载配置、已保存的密码和缓存可以选择保留，保留的数据会在下次安装时自动恢复。",
                    self.fonts.body,
                    rgb(0x4E, 0x59, 0x66),
                );
            }
        }

        match phase {
            Phase::Options => {
                if self.mode == Mode::Uninstall {
                    let hot = self.hover == ID_KEEP;
                    let down = self.pressed == ID_KEEP;
                    let bg = if down {
                        C_KEEP_BG_PRESS
                    } else if hot {
                        rgb(0xE3, 0xF1, 0xFF)
                    } else {
                        C_KEEP_BG
                    };
                    let fg = if down { C_ACCENT_DARK } else { C_ACCENT };
                    self.draw_button(
                        hdc,
                        self.r_keep,
                        "是（保留用户数据）",
                        bg,
                        fg,
                        Some(C_ACCENT),
                        self.fonts.strong,
                    );

                    let hot = self.hover == ID_WIPE;
                    let down = self.pressed == ID_WIPE;
                    let bg = if down {
                        C_RED_DARK
                    } else if hot {
                        rgb(0xF7, 0x84, 0x84)
                    } else {
                        C_RED
                    };
                    self.draw_button(
                        hdc,
                        self.r_wipe,
                        "否（完全清空）",
                        bg,
                        rgb(0xFF, 0xFF, 0xFF),
                        None,
                        self.fonts.strong,
                    );
                } else {
                    let hot = self.hover == ID_PRIMARY;
                    let down = self.pressed == ID_PRIMARY;
                    let bg = if down {
                        C_ACCENT_DARK
                    } else if hot {
                        rgb(0x60, 0xAF, 0xFF)
                    } else {
                        C_ACCENT
                    };
                    self.draw_button(
                        hdc,
                        self.r_primary,
                        "开始安装",
                        bg,
                        rgb(0xFF, 0xFF, 0xFF),
                        None,
                        self.fonts.strong,
                    );
                }
            }
            Phase::Working => {
                self.paint_progress(hdc, &text, progress, s);
            }
            Phase::Done | Phase::Failed => {
                let ok = phase == Phase::Done;
                let msg = match &result {
                    Some(Ok(m)) => m.clone(),
                    Some(Err(e)) => e.clone(),
                    None => String::new(),
                };
                let color = if ok { C_GREEN } else { C_RED };
                let top = if self.mode == Mode::Install { 196.0 } else { 163.0 };
                self.text(
                    hdc,
                    Rect::new(sx(pad, s), sx(top, s), sx(504.0, s), sx(24.0, s)),
                    &msg,
                    self.fonts.strong,
                    color,
                    DT_LEFT | DT_VCENTER,
                );
                if !ok {
                    // 错误详情换行显示在下面
                    self.text_wrap(
                        hdc,
                        Rect::new(
                            sx(pad, s),
                            sx(top + 28.0, s),
                            sx(504.0, s),
                            sx(64.0, s),
                        ),
                        "",
                        self.fonts.small,
                        C_GRAY,
                    );
                }

                // 立即运行（仅安装成功）
                if ok && self.mode == Mode::Install {
                    let box_r = Rect::new(sx(pad, s), sx(232.0, s), sx(17.0, s), sx(17.0, s));
                    let radius = sx(3.0, self.scale);
                    if self.run_after {
                        self.round_fill(hdc, box_r, C_ACCENT, radius);
                        // 勾
                        let pen_w = sx(2.0, self.scale).max(1);
                        unsafe {
                            let pen = CreatePen(0, pen_w, rgb(0xFF, 0xFF, 0xFF));
                            let old = SelectObject(hdc, pen);
                            // 用两条短线画勾
                            let l = box_r.x + sx(4.0, self.scale);
                            let m_x = box_r.x + sx(7.5, self.scale);
                            let m_y = box_r.y + sx(11.0, self.scale);
                            let r_x = box_r.x + sx(13.0, self.scale);
                            let r_y = box_r.y + sx(5.0, self.scale);
                            let t_y = box_r.y + sx(6.0, self.scale);
                            gdi_line(hdc, l, t_y, m_x, m_y);
                            gdi_line(hdc, m_x, m_y, r_x, r_y);
                            SelectObject(hdc, old);
                            DeleteObject(pen);
                        }
                    } else {
                        self.round_fill(hdc, box_r, rgb(0xFF, 0xFF, 0xFF), radius);
                        self.round_stroke(
                            hdc,
                            box_r,
                            rgb(0xC8, 0xCE, 0xD6),
                            radius,
                            sx(1.0, self.scale).max(1),
                        );
                    }
                    self.text(
                        hdc,
                        Rect::new(
                            sx(pad + 26.0, s),
                            sx(244.0, s),
                            sx(360.0, s),
                            sx(21.0, s),
                        ),
                        &format!("立即运行 {SHORTCUT}"),
                        self.fonts.body,
                        rgb(0x4E, 0x59, 0x66),
                        DT_LEFT | DT_VCENTER,
                    );
                }

                let hot = self.hover == ID_PRIMARY;
                let down = self.pressed == ID_PRIMARY;
                let bg = if down {
                    rgb(0xE6, 0xE9, 0xEE)
                } else if hot {
                    rgb(0xEF, 0xF2, 0xF6)
                } else {
                    rgb(0xF2, 0xF4, 0xF7)
                };
                self.draw_button(
                    hdc,
                    self.r_primary,
                    "关闭",
                    bg,
                    rgb(0x2C, 0x2C, 0x33),
                    Some(C_BORDER),
                    self.fonts.body,
                );
            }
        }

        unsafe { EndPaint(self.hwnd, &ps) };
    }

    fn paint_progress(&self, hdc: isize, text: &str, p: f32, s: f32) {
        let r = self.r_progress;
        let radius = sx(4.0, self.scale);
        self.round_fill(hdc, r, C_TRACK, radius);

        let p = p.clamp(0.0, 1.0);
        if p > 0.0 {
            let fill_w = ((r.w as f32) * p).round() as i32;
            if fill_w > sx(2.0, self.scale) {
                let fr = Rect::new(r.x, r.y, fill_w, r.h);
                self.round_fill(hdc, fr, C_ACCENT, radius);
            }
        }

        // 左侧状态文字、右侧百分比
        let text_y = r.bottom() + sx(10.0, self.scale);
        self.text(
            hdc,
            Rect::new(r.x, text_y, r.w - sx(60.0, self.scale), sx(20.0, self.scale)),
            text,
            self.fonts.small,
            rgb(0x4E, 0x59, 0x66),
            DT_LEFT | DT_VCENTER,
        );
        self.text(
            hdc,
            Rect::new(
                r.right() - sx(56.0, self.scale),
                text_y,
                sx(56.0, self.scale),
                sx(20.0, self.scale),
            ),
            &format!("{:.0}%", p * 100.0),
            self.fonts.small,
            C_GRAY,
            DT_CENTER | DT_VCENTER,
        );
        let _ = s;
    }

    // ---------- 交互

    fn hit(&self, x: i32, y: i32) -> u32 {
        let phase = self.phase();
        match phase {
            Phase::Options => {
                if self.mode == Mode::Install {
                    if self.r_browse.contains(x, y) {
                        return ID_BROWSE;
                    }
                    if self.r_primary.contains(x, y) {
                        return ID_PRIMARY;
                    }
                } else {
                    if self.r_keep.contains(x, y) {
                        return ID_KEEP;
                    }
                    if self.r_wipe.contains(x, y) {
                        return ID_WIPE;
                    }
                }
                0
            }
            Phase::Done => {
                if self.mode == Mode::Install && self.r_check.contains(x, y) {
                    return ID_CHECK;
                }
                if self.r_primary.contains(x, y) {
                    return ID_PRIMARY;
                }
                0
            }
            Phase::Failed => {
                if self.r_primary.contains(x, y) {
                    return ID_PRIMARY;
                }
                0
            }
            Phase::Working => 0,
        }
    }

    fn on_click(&mut self, id: u32) {
        match id {
            ID_BROWSE => self.browse(),
            ID_PRIMARY => {
                match self.phase() {
                    Phase::Options => {
                        self.set_dir_from_edit();
                        self.start();
                    }
                    Phase::Done => {
                        if self.mode == Mode::Install {
                            self.set_dir_from_edit();
                            if self.run_after {
                                let exe = PathBuf::from(&self.dir).join("WebDavMount.exe");
                                let _ = std::process::Command::new(exe).spawn();
                            }
                        }
                        unsafe { DestroyWindow(self.hwnd) };
                    }
                    Phase::Failed => {
                        unsafe {
                            DestroyWindow(self.hwnd);
                        }
                    }
                    Phase::Working => {}
                }
            }
            ID_KEEP => {
                self.keep_choice = true;
                self.start();
            }
            ID_WIPE => {
                self.keep_choice = false;
                self.start();
            }
            ID_CHECK => {
                self.run_after = !self.run_after;
                self.invalidate();
            }
            _ => {}
        }
    }

    unsafe fn handle(&mut self, hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize {
        match msg {
            WM_PAINT => {
                self.paint();
                0
            }
            WM_ERASEBKGND => 1,
            WM_CTLCOLOREDIT => {
                let hdc = wp as isize;
                SetTextColor(hdc, C_DARK);
                SetBkColor(hdc, rgb(0xFF, 0xFF, 0xFF));
                GetStockObject(0) // WHITE_BRUSH
            }
            WM_MOUSEMOVE => {
                let x = (lp as u32 & 0xFFFF) as i16 as i32;
                let y = ((lp as u32 >> 16) & 0xFFFF) as i16 as i32;
                let id = self.hit(x, y);
                if id != self.hover {
                    self.hover = id;
                    self.invalidate();
                }
                let cur = if id != 0 { IDC_HAND } else { IDC_ARROW };
                SetCursor(LoadCursorW(0, cur as *const u16));
                0
            }
            WM_LBUTTONDOWN => {
                let x = (lp as u32 & 0xFFFF) as i16 as i32;
                let y = ((lp as u32 >> 16) & 0xFFFF) as i16 as i32;
                let id = self.hit(x, y);
                if id != 0 {
                    self.pressed = id;
                    SetCapture(hwnd);
                    self.invalidate();
                }
                0
            }
            WM_LBUTTONUP => {
                if self.pressed != 0 {
                    let x = (lp as u32 & 0xFFFF) as i16 as i32;
                    let y = ((lp as u32 >> 16) & 0xFFFF) as i16 as i32;
                    let id = self.pressed;
                    self.pressed = 0;
                    ReleaseCapture();
                    self.invalidate();
                    if self.hit(x, y) == id {
                        self.on_click(id);
                    }
                }
                0
            }
            WM_APP_PROGRESS => {
                self.sync_controls();
                self.invalidate();
                0
            }
            WM_CLOSE => {
                if self.phase() == Phase::Working {
                    return 0; // 处理中不允许关窗
                }
                DestroyWindow(hwnd);
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

/// 画一条直线（用于复选框的勾）
unsafe fn gdi_line(hdc: isize, x1: i32, y1: i32, x2: i32, y2: i32) {
    #[link(name = "gdi32")]
    extern "system" {
        fn MoveToEx(hdc: isize, x: i32, y: i32, prev: *mut c_void) -> i32;
        fn LineTo(hdc: isize, x: i32, y: i32) -> i32;
    }
    MoveToEx(hdc, x1, y1, std::ptr::null_mut());
    LineTo(hdc, x2, y2);
}

unsafe extern "system" fn wnd_proc(hwnd: isize, msg: u32, wp: usize, lp: isize) -> isize {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if !ptr.is_null() {
        return (*ptr).handle(hwnd, msg, wp, lp);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn detect_hint() -> String {
    match detect_winfsp() {
        Some((_, major, minor)) if major > 2 || (major == 2 && minor >= 2) => {
            format!("已检测到 WinFsp {major}.{minor}，无需再装驱动")
        }
        Some((_, major, minor)) => {
            format!("检测到旧版 WinFsp {major}.{minor}，将用随包驱动升级")
        }
        None => "未检测到 WinFsp，安装时会自动装随包驱动".to_string(),
    }
}

fn run_gui(mode: Mode, inst_dir: String) -> i32 {
    unsafe {
        // 优先 per-monitor v2，失败退回系统 DPI 感知
        if SetProcessDpiAwarenessContext(-4) == 0 {
            SetProcessDPIAware();
        }

        let instance = GetModuleHandleW(std::ptr::null());
        let class_name = wide("WebDavMountSetupWnd");

        let mut wc: WndClassW = zeroed();
        wc.style = 0x0002 | 0x0020; // CS_HREDRAW | CS_VREDRAW
        wc.wnd_proc = Some(wnd_proc);
        wc.instance = instance;
        // MAKEINTRESOURCEW(1)：app.rc 里 `1 ICON "app.ico"`。
        // 别用 ptr::dangling::<u16>()，那个值是 2（u16 对齐），会去找不存在的资源 ID 2。
        #[allow(clippy::manual_dangling_ptr)] // MAKEINTRESOURCEW(1)：Win32 拿整数当指针用
        let app_icon = 1usize as *const u16;
        // 窗口图标按大图标尺寸取，任务栏 / Alt+Tab 才清楚
        wc.icon = LoadImageW(
            instance,
            app_icon,
            1, // IMAGE_ICON
            GetSystemMetrics(11), // SM_CXICON
            GetSystemMetrics(11),
            0,
        );
        if wc.icon == 0 {
            wc.icon = LoadIconW(instance, app_icon);
        }
        wc.cursor = LoadCursorW(0, IDC_ARROW as *const u16);
        wc.background = 0;
        wc.menu_name = std::ptr::null();
        wc.class_name = class_name.as_ptr();
        RegisterClassW(&wc);

        // 先按系统 DPI 建窗口
        let mut scale = {
            let sys_dpi = {
                #[link(name = "user32")]
                extern "system" {
                    fn GetDpiForSystem() -> u32;
                }
                GetDpiForSystem() as f32
            };
            sys_dpi / 96.0
        };
        if scale <= 0.0 {
            scale = 1.0;
        }

        let style = WS_OVERLAPPEDWINDOW_NORESIZE | WS_CLIPCHILDREN;
        let mut frame = RectI {
            left: 0,
            top: 0,
            right: sx(WIN_W, scale),
            bottom: sx(WIN_H, scale),
        };
        AdjustWindowRectEx(&mut frame, style, 0, 0);
        let win_w = frame.right - frame.left;
        let win_h = frame.bottom - frame.top;
        let screen_w = GetSystemMetrics(0);
        let screen_h = GetSystemMetrics(1);
        let win_x = (screen_w - win_w) / 2;
        let win_y = (screen_h - win_h) / 2;

        let title = if mode == Mode::Install {
            format!("{SHORTCUT} 安装程序")
        } else {
            format!("卸载 {SHORTCUT}")
        };
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            wide(&title).as_ptr(),
            style,
            win_x,
            win_y,
            win_w,
            win_h,
            0,
            0,
            instance,
            std::ptr::null_mut(),
        );
        if hwnd == 0 {
            return 2;
        }

        // 实际窗口 DPI 可能和系统不同
        let dpi = GetDpiForWindow(hwnd);
        if dpi > 0 {
            scale = dpi as f32 / 96.0;
        }

        let fonts = Fonts::new(scale);
        let mut app = Box::new(App {
            mode,
            dir: inst_dir.clone(),
            winfsp_hint: detect_hint(),
            run_after: true,
            keep_choice: true,
            shared: Arc::new(Mutex::new(Shared {
                phase: Phase::Options,
                text: String::new(),
                progress: 0.0,
                result: None,
            })),
            scale,
            hwnd,
            h_edit: 0,
            fonts,
            hover: 0,
            pressed: 0,
            r_edit: Rect::default(),
            r_browse: Rect::default(),
            r_primary: Rect::default(),
            r_keep: Rect::default(),
            r_wipe: Rect::default(),
            r_check: Rect::default(),
            r_progress: Rect::default(),
        });
        app.layout();

        // 路径输入框（唯一原生控件）
        if mode == Mode::Install {
            let edit = CreateWindowExW(
                0,
                wide("Edit").as_ptr(),
                wide(&inst_dir).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | ES_LEFT | ES_AUTOHSCROLL | 0x0080_0000, // WS_BORDER
                app.r_edit.x,
                app.r_edit.y,
                app.r_edit.w,
                app.r_edit.h,
                hwnd,
                0,
                instance,
                std::ptr::null_mut(),
            );
            app.h_edit = edit;
            SendMessageW(edit, WM_SETFONT, app.fonts.body as usize, 1);
        }

        let app_ptr = Box::into_raw(app);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);

        ShowWindow(hwnd, SW_SHOWNORMAL);
        UpdateWindow(hwnd);

        let mut msg: Msg = zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        // 收尾
        let app = Box::from_raw(app_ptr);
        app.fonts.destroy();
        0
    }
}

// ---------------------------------------------------------------- 入口

fn main() {
    let raw: Vec<String> = std::env::args().collect();
    // 路径里有空格、调用方又忘了加引号时，命令行会把它切成几段：
    //   --dir D:\Program Files\WebDavMount  →  ["--dir", "D:\Program", "Files\WebDavMount"]
    // 结果就会装进 D:\Program。这里把带值参数后面的非选项片段重新拼回去，
    // 遇到下一个以 `-` / `/` 开头的选项就停。`--dir=值` 形式同样处理。
    let looks_like_flag = |s: &str| s.starts_with('-') || s.starts_with('/');
    const VALUE_FLAGS: [&str; 3] = ["--dir", "--out", "--cleanup"];
    let mut args: Vec<String> = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        let cur = raw[i].clone();
        let lower = cur.to_ascii_lowercase();
        // `--flag=值`：值那一段可能已经被空格切开
        if let Some(flag) = VALUE_FLAGS
            .iter()
            .find(|f| lower.starts_with(&format!("{f}=")))
        {
            let mut val = cur[flag.len() + 1..].to_string();
            i += 1;
            while i < raw.len() && !looks_like_flag(&raw[i]) {
                val.push(' ');
                val.push_str(&raw[i]);
                i += 1;
            }
            args.push(format!("{flag}={}", val.trim_matches('"')));
            continue;
        }
        // `--flag 值`
        if VALUE_FLAGS.iter().any(|f| lower == *f) {
            args.push(cur);
            i += 1;
            if i < raw.len() && !looks_like_flag(&raw[i]) {
                let mut val = raw[i].trim_matches('"').to_string();
                i += 1;
                while i < raw.len() && !looks_like_flag(&raw[i]) {
                    val.push(' ');
                    val.push_str(&raw[i]);
                    i += 1;
                }
                args.push(val);
            }
            continue;
        }
        args.push(cur);
        i += 1;
    }

    let has = |flag: &str| args.iter().any(|a| a.eq_ignore_ascii_case(flag));
    // 取值支持 `--dir <路径>` 与 `--dir=<路径>` 两种写法，引号一并剥掉
    let arg_value = |flag: &str| -> Option<String> {
        let eq = format!("{}=", flag.to_ascii_lowercase());
        let inline = args.iter().find_map(|a| {
            let lower = a.to_ascii_lowercase();
            if lower.starts_with(&eq) {
                Some(a[eq.len()..].trim().trim_matches('"').to_string())
            } else {
                None
            }
        });
        let found = inline.or_else(|| {
            args.iter()
                .position(|a| a.eq_ignore_ascii_case(flag))
                .and_then(|i| args.get(i + 1))
                .map(|s| s.trim().trim_matches('"').to_string())
        });
        found.filter(|s| !s.is_empty())
    };

    // 打包模式
    if has("--pack") {
        let dir = arg_value("--dir").unwrap_or_else(|| ".".to_string());
        let out = match arg_value("--out") {
            Some(o) => o,
            None => std::process::exit(2),
        };
        match pack(Path::new(&dir), Path::new(&out)) {
            Ok(_) => std::process::exit(0),
            Err(e) => {
                let log = PathBuf::from(format!("{out}.pack.log"));
                let _ = std::fs::write(&log, e);
                std::process::exit(3);
            }
        }
    }

    // 收尾进程
    if has("--cleanup") {
        if let Some(dir) = arg_value("--cleanup") {
            cleanup(Path::new(&dir));
        }
        std::process::exit(0);
    }

    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let mode = if has("--uninstall") || exe_name.contains("uninstall") {
        Mode::Uninstall
    } else {
        Mode::Install
    };
    let silent = has("/S") || has("--silent") || has("-s");

    // 安装目录：命令行指定 > 注册表里记的（升级时装到同一处）> 默认目录
    let inst_dir = if mode == Mode::Install {
        arg_value("--dir")
            .or_else(|| reg_get_string(HKEY_CURRENT_USER, "Software\\WebDavMount", "InstallPath"))
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_DIR.to_string())
    } else {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_string_lossy().to_string()))
            .unwrap_or_else(|| DEFAULT_DIR.to_string())
    };

    // 静默：直接跑流程，不开窗口
    if silent {
        let progress: Progress = Arc::new(|_, _| {});
        let dir = PathBuf::from(&inst_dir);
        let code = match mode {
            Mode::Install => match install(&dir, progress) {
                Ok(_) => 0,
                Err(e) => {
                    log_line(&format!("静默安装失败: {e}"));
                    1
                }
            },
            Mode::Uninstall => match uninstall(&dir, !has("--wipe"), progress) {
                Ok(_) => 0,
                Err(e) => {
                    log_line(&format!("静默卸载失败: {e}"));
                    1
                }
            },
        };
        std::process::exit(code);
    }

    let code = run_gui(mode, inst_dir);
    std::process::exit(code);
}
