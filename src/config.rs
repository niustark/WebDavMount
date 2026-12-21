use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountInstance {
    pub id: String,
    pub name: String,
    pub drive_letter: char,
    /// 为 true 时挂载时自动挑选第一个空闲盘符
    #[serde(default)]
    pub auto_drive: bool,
    pub cache_dir: String,
    pub webdav_url: String,
    pub user: String,
    /// 认证方式：basic / digest / bearer / cert
    #[serde(default = "default_auth")]
    pub auth: String,
    /// 密码只走凭据管理器，绝不写进 config.json（旧配置里的明文会在加载时迁移过去）
    #[serde(default, skip_serializing)]
    pub password: String,
    /// Bearer 令牌，同样只存凭据管理器
    #[serde(default, skip_serializing)]
    pub token: String,
    /// 客户端证书 PEM（证书 + 私钥），文件路径不是秘密，可以留在配置里
    #[serde(default)]
    pub cert_path: String,
    /// 允许自签名 / 不受信任的 HTTPS 证书（每套挂载单独控制，默认关闭）
    #[serde(default)]
    pub allow_bad_cert: bool,
    /// 证书私钥口令，只存凭据管理器
    #[serde(default, skip_serializing)]
    pub cert_password: String,
    pub auto_mount: bool,
}

pub fn default_auth() -> String {
    "basic".to_string()
}

impl MountInstance {
    /// 把内存里的敏感字段打包，交给凭据管理器
    pub fn secrets(&self) -> crate::cred::Secrets {
        crate::cred::Secrets {
            password: self.password.clone(),
            token: self.token.clone(),
            cert_password: self.cert_password.clone(),
        }
    }

    pub fn apply_secrets(&mut self, s: &crate::cred::Secrets) {
        self.password = s.password.clone();
        self.token = s.token.clone();
        self.cert_password = s.cert_password.clone();
    }
}

/// 配置与缓存的独立根目录。程序本体要放在 WinFsp 的 `SxS\sxs.<id>\bin` 下，
/// 但配置不该跟着散落在 WinFsp 安装目录里，所以这里固定用独立目录：
/// 优先取安装程序写入注册表的 InstallPath，取不到就用默认安装目录。
const DEFAULT_INSTALL_DIR: &str = r"D:\Program Files\WebDavMount";

/// 改名前的安装目录，只用于把老配置/老缓存路径迁移过来
pub const LEGACY_INSTALL_DIR: &str = r"D:\Program Files\WebDavClient";

pub fn install_root() -> PathBuf {
    // 便携版：exe 所在目录能写就用它，配置、密码、缓存全都落在程序旁边，
    // 整个文件夹拷走就是完整的迁移。安装版 exe 在安装目录里、以管理员运行，
    // 同样命中这一条（结果与注册表里记的 InstallPath 一致）。
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
    {
        if dir_writable(&dir) {
            return dir;
        }
    }
    if let Some(path) = registry_install_path() {
        if !path.trim().is_empty() {
            return PathBuf::from(path);
        }
    }
    PathBuf::from(DEFAULT_INSTALL_DIR)
}

/// 目录能不能往里建文件。
///
/// 用「打开目录句柄 + 请求 FILE_ADD_FILE」来判断，不落探针文件——
/// 探针文件一旦被安全软件拦下，就会误判成不可写，还会在用户目录里留垃圾。
#[cfg(windows)]
fn dir_writable(dir: &Path) -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            sa: *const core::ffi::c_void,
            disposition: u32,
            flags: u32,
            template: isize,
        ) -> isize;
        fn CloseHandle(h: isize) -> i32;
    }
    const FILE_ADD_FILE: u32 = 0x0002;
    const FILE_SHARE_ALL: u32 = 0x0000_0007;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const INVALID_HANDLE_VALUE: isize = -1;

    let path: Vec<u16> = dir
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_ADD_FILE,
            FILE_SHARE_ALL,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }
    unsafe {
        CloseHandle(handle);
    }
    true
}

#[cfg(not(windows))]
fn dir_writable(_dir: &Path) -> bool {
    false
}

/// 读取 `Software\WebDavMount` 下的 InstallPath（安装器写 HKCU）。
/// 新键没有时回退到改名前的 `Software\WebDavClient`，兼容老安装。
#[cfg(windows)]
fn registry_install_path() -> Option<String> {
    registry_install_path_of("WebDavMount").or_else(|| registry_install_path_of("WebDavClient"))
}

#[cfg(windows)]
fn registry_install_path_of(key_name: &str) -> Option<String> {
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

    let subkey = wide(&format!("Software\\{}", key_name));
    let value = wide("InstallPath");
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    // HKEY_CURRENT_USER = 0x80000001, RRF_RT_REG_SZ = 2
    let ok = unsafe {
        reg_get_value(
            0x80000001isize,
            subkey.as_ptr(),
            value.as_ptr(),
            2,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut size,
        )
    };
    if ok != 0 {
        return None;
    }
    let len = (size as usize) / 2;
    if len == 0 || len > buf.len() {
        return None;
    }
    let value = OsString::from_wide(&buf[..len - 1]);
    Some(value.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
fn registry_install_path() -> Option<String> {
    None
}

/// 旧版安装目录推导：exe 位于 `<安装目录>\SxS\sxs.<id>\bin\`，向上回溯三级。
/// 仅用于把老配置迁移过来。
fn legacy_install_root() -> PathBuf {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));

    let mut dir = exe_dir.as_path();
    if dir
        .file_name()
        .map(|n| n.eq_ignore_ascii_case("bin"))
        .unwrap_or(false)
    {
        if let Some(up1) = dir.parent() {
            let is_sxs_ver = up1
                .file_name()
                .and_then(|n| n.to_str())
                .map(|n| n.to_ascii_lowercase().starts_with("sxs."))
                .unwrap_or(false);
            if is_sxs_ver {
                if let Some(up2) = up1.parent() {
                    if up2
                        .file_name()
                        .map(|n| n.eq_ignore_ascii_case("SxS"))
                        .unwrap_or(false)
                    {
                        if let Some(up3) = up2.parent() {
                            dir = up3;
                        }
                    }
                }
            }
        }
    }
    dir.to_path_buf()
}

/// 默认缓存目录 = 安装目录\Cache
pub fn default_cache_dir() -> String {
    install_root().join("Cache").to_string_lossy().into_owned()
}

impl Default for MountInstance {
    fn default() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            name: "新建挂载".to_string(),
            drive_letter: 'Z',
            auto_drive: true,
            cache_dir: default_cache_dir(),
            webdav_url: String::new(),
            user: String::new(),
            password: String::new(),
            auth: default_auth(),
            token: String::new(),
            cert_path: String::new(),
            allow_bad_cert: false,
            cert_password: String::new(),
            auto_mount: false,
        }
    }
}

impl MountInstance {
    /// 缓存目录由全局设置统一提供；为空时回退到安装目录\Cache
    pub fn normalize(&mut self) {
        if self.cache_dir.trim().is_empty() {
            self.cache_dir = default_cache_dir();
        }
        if self.name.trim().is_empty() {
            self.name = "未命名挂载".to_string();
        }
    }
}

/// 配置存放在独立安装目录下，卸载或换盘符时仍可单独备份
fn config_path() -> Option<PathBuf> {
    let path = install_root().join("config.json");
    migrate_legacy(&path, "config.json");
    Some(path)
}

/// 老版本的配置散落在 %APPDATA%\WebDavClient 或 exe 所在目录（WinFsp 的 SxS 目录）下。
/// 新的独立目录里还没有配置时，按顺序把第一份找到的搬过来，避免已有挂载配置丢失。
fn migrate_legacy(target: &Path, file_name: &str) {
    if target.exists() {
        return;
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = dirs::data_dir() {
        candidates.push(dir.join("WebDavClient").join(file_name));
    }
    candidates.push(PathBuf::from(LEGACY_INSTALL_DIR).join(file_name));
    candidates.push(legacy_install_root().join(file_name));
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(file_name));
        }
    }
    for old in candidates {
        if old.is_file() && old != target {
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::copy(&old, target).is_ok() {
                return;
            }
        }
    }
}

pub fn load_config() -> Vec<MountInstance> {
    let Some(path) = config_path() else {
        return Vec::new();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut items: Vec<MountInstance> = serde_json::from_str(&text).unwrap_or_default();
    let mut migrated = false;
    for item in &mut items {
        item.normalize();
        // 旧配置把密码明文写在 config.json 里：读出来后立刻搬进凭据管理器，
        // 随后整份配置会被重写一遍，明文就不在磁盘上了
        if !item.password.is_empty() || !item.token.is_empty() || !item.cert_password.is_empty() {
            if item.id.is_empty() {
                item.id = Uuid::new_v4().to_string();
            }
            crate::cred::save(&item.id, &item.secrets());
            migrated = true;
        }
        item.apply_secrets(&crate::cred::load(&item.id));
    }
    if migrated {
        save_config(&items);
    }
    items
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalSettings {
    /// 全局缓存目录，可在主界面直接修改与选择
    #[serde(default = "default_cache_dir")]
    pub cache_dir: String,
    /// 启动后只在托盘运行，不弹出主窗口
    #[serde(default)]
    pub start_hidden: bool,
    /// 启动时自动检查更新（可在菜单里关掉）
    #[serde(default = "default_true")]
    pub auto_check_update: bool,
    /// 版本清单地址，返回 {"version":"0.2.0","url":"...","notes":"..."}
    #[serde(default = "default_manifest_url")]
    pub update_manifest_url: String,
    /// 下载页（蓝奏云最新版链接），检查到新版本或手动打开时跳这里
    #[serde(default = "default_page_url")]
    pub update_page_url: String,
    /// 启动时恢复上次退出时仍在挂载的盘
    #[serde(default = "default_true")]
    pub restore_mounts: bool,
    /// 上次运行结束时处于挂载状态的挂载 id
    #[serde(default)]
    pub last_mounted: Vec<String>,
}

pub fn default_true() -> bool {
    true
}

/// 公开的版本清单：gh-proxy 转发 GitHub raw，国内直连就能打开、且实时回源。
/// jsdelivr 虽然更稳但对分支有最长 12 小时缓存，发版后要等半天才看得到，
/// 所以只作备用（见 update::MANIFEST_MIRROR）。
/// raw.githubusercontent.com 在国内基本连不上，别再改回去。
pub fn default_manifest_url() -> String {
    "https://gh-proxy.com/https://raw.githubusercontent.com/niustark/webdavmount/main/version.json"
        .to_string()
}

/// 蓝奏云下载文件夹（提取码在提示条里给出，不写在 URL 里）
pub fn default_page_url() -> String {
    "https://niustark.lanzoue.com/b00b64994f".to_string()
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            cache_dir: default_cache_dir(),
            start_hidden: false,
            auto_check_update: true,
            update_manifest_url: default_manifest_url(),
            update_page_url: default_page_url(),
            restore_mounts: true,
            last_mounted: Vec::new(),
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    let path = install_root().join("settings.json");
    migrate_legacy(&path, "settings.json");
    Some(path)
}

pub fn load_settings() -> GlobalSettings {
    let Some(path) = settings_path() else {
        return GlobalSettings::default();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return GlobalSettings::default();
    };
    let mut settings: GlobalSettings = serde_json::from_str(&text).unwrap_or_default();
    // 老配置文件里这两项是空串（当时还没有内置更新源），补成默认值，
    // 否则装完永远不检查新版本
    if settings.update_manifest_url.trim().is_empty() {
        settings.update_manifest_url = default_manifest_url();
    }
    // 这两个是我们以前内置过的地址：GitHub raw 国内连不上，jsdelivr 有半天缓存。
    // 用户没自己改过的话就地换成当前默认源，换完写回，下次启动不用再判断。
    // 注意要精确比较——新默认值的转发地址里也含 raw.githubusercontent.com。
    const LEGACY_MANIFESTS: [&str; 2] = [
        "https://raw.githubusercontent.com/niustark/webdavmount/main/version.json",
        "https://testingcf.jsdelivr.net/gh/niustark/webdavmount@main/version.json",
    ];
    if LEGACY_MANIFESTS.contains(&settings.update_manifest_url.trim()) {
        settings.update_manifest_url = default_manifest_url();
        save_settings(&settings);
    }
    if settings.update_page_url.trim().is_empty() {
        settings.update_page_url = default_page_url();
    }
    settings
}

pub fn save_settings(settings: &GlobalSettings) {
    let Some(path) = settings_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        let _ = fs::write(path, json);
    }
}

pub fn save_config(instances: &[MountInstance]) {
    // 先落凭据，再写配置：敏感字段不进 JSON
    for item in instances {
        crate::cred::save(&item.id, &item.secrets());
    }
    let Some(path) = config_path() else { return };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(instances) {
        let _ = fs::write(path, json);
    }
}

/// 空闲盘符列表。
///
/// 这里必须用 GetLogicalDrives 的位图，不能用 `Path::exists()`：
/// 后者会对每个盘符发一次目录元数据查询，而本程序自己的挂载盘也在
/// 被查之列——界面线程一旦去问自己的 WinFsp 卷，正好碰上它在做大块
/// 网络读（4K 播放），就会互相等，表现就是「按钮点不动、窗口未响应」。
/// 位图由挂载管理器直接给出，完全不碰文件系统。
pub fn available_drives() -> Vec<char> {
    #[cfg(windows)]
    let mask = unsafe { get_logical_drives() };
    #[cfg(not(windows))]
    let mask = 0u32;

    // A:、B: 是软驱保留盘符，C: 是系统盘，均不参与选择与自动分配
    ('D'..='Z')
        .filter(|c| {
            let bit = 1u32 << ((*c as u8 - b'A') as u32);
            mask & bit == 0
        })
        .collect()
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn GetLogicalDrives() -> u32;
}

#[cfg(windows)]
unsafe fn get_logical_drives() -> u32 {
    GetLogicalDrives()
}
