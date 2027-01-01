//! 凭据存储：密码 / Bearer 令牌 / 证书口令，先用 Windows DPAPI（当前用户作用域）
//! 加密，再把密文写进安装目录下的 `secrets.bin`；配置文件里只留用户名等非敏感字段。
//!
//! 为什么不用凭据管理器：凭据库物理落在 C 盘、散在系统里不好备份和迁移；
//! DPAPI 的密钥同样绑「这台机器 + 这个用户」，防外部拿到磁盘的强度和凭据库一致，
//! 但密文跟配置放在一起，整个安装目录拷走/删掉都干净利落。
//! 旧版本写在凭据管理器里的记录，会在第一次读取时自动迁移到本文件并删除原记录。

use std::collections::HashMap;
use std::path::PathBuf;

const TARGET_PREFIX: &str = "WebDavMount:mount:";
/// 2026-12-29 由 WebDavClient 更名前的键前缀：只用来读旧 secrets.bin 并就地迁移
const TARGET_PREFIX_LEGACY: &str = "WebDavClient:mount:";
const STORE_FILE: &str = "secrets.bin";

pub fn target_name(mount_id: &str) -> String {
    format!("{}{}", TARGET_PREFIX, mount_id)
}

fn legacy_target_name(mount_id: &str) -> String {
    format!("{}{}", TARGET_PREFIX_LEGACY, mount_id)
}

/// 把一组密钥序列化成 JSON（password / token / cert_password 可能只有部分存在）
#[derive(serde::Serialize, serde::Deserialize, Default, Clone)]
pub struct Secrets {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub password: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub cert_password: String,
}

impl Secrets {
    pub fn is_empty(&self) -> bool {
        self.password.is_empty() && self.token.is_empty() && self.cert_password.is_empty()
    }
}

/// 读取某个挂载的密钥；没有记录时返回空结构
pub fn load(mount_id: &str) -> Secrets {
    let text = match read_secret(&target_name(mount_id)) {
        Some(text) => Some(text),
        None => {
            // 更名前写下的记录：读到就用新键 + 新熵再存一份，旧键原样留着，
            // 这样装回旧版本仍然能解锁
            let text = read_secret(&legacy_target_name(mount_id));
            if let Some(text) = &text {
                write_secret(&target_name(mount_id), text);
            }
            text
        }
    };
    text.and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// 写入（或清除）某个挂载的密钥。全空时删除记录，避免残留
pub fn save(mount_id: &str, secrets: &Secrets) {
    if secrets.is_empty() {
        delete_secret(&target_name(mount_id));
        delete_secret(&legacy_target_name(mount_id));
        return;
    }
    if let Ok(text) = serde_json::to_string(secrets) {
        write_secret(&target_name(mount_id), &text);
    }
}

pub fn remove(mount_id: &str) {
    delete_secret(&target_name(mount_id));
    delete_secret(&legacy_target_name(mount_id));
}

fn store_path() -> PathBuf {
    crate::config::install_root().join(STORE_FILE)
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    let mut i = 0;
    while i + 1 < bytes.len() {
        let hi = (bytes[i] as char).to_digit(16)? as u8;
        let lo = (bytes[i + 1] as char).to_digit(16)? as u8;
        out.push(hi << 4 | lo);
        i += 2;
    }
    Some(out)
}

/// 读整张表：TargetName -> 密文（十六进制）
fn load_map() -> HashMap<String, String> {
    let path = store_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return HashMap::new();
    };
    serde_json::from_str::<HashMap<String, String>>(&text).unwrap_or_default()
}

/// 原子写整张表
fn save_map(map: &HashMap<String, String>) -> bool {
    let path = store_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_string_pretty(map) else {
        return false;
    };
    let tmp = path.with_extension("bin.tmp");
    if std::fs::write(&tmp, json.as_bytes()).is_err() {
        return false;
    }
    let _ = std::fs::remove_file(&path);
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    true
}

#[cfg(windows)]
fn write_secret(target: &str, secret: &str) -> bool {
    let Some(cipher) = dpapi::protect(secret.as_bytes()) else {
        return false;
    };
    let mut map = load_map();
    map.insert(target.to_string(), to_hex(&cipher));
    save_map(&map)
}

#[cfg(windows)]
fn read_secret(target: &str) -> Option<String> {
    let mut map = load_map();
    if let Some(hex) = map.get(target) {
        if let Some(cipher) = from_hex(hex) {
            if let Some(plain) = dpapi::unprotect(&cipher) {
                return String::from_utf8(plain).ok();
            }
        }
    }
    // 旧版把密钥存在凭据管理器里：读到就搬到 secrets.bin，再删掉原记录
    if let Some(text) = legacy::read(target) {
        if let Some(cipher) = dpapi::protect(text.as_bytes()) {
            map.insert(target.to_string(), to_hex(&cipher));
            save_map(&map);
            legacy::delete(target);
        }
        return Some(text);
    }
    None
}

#[cfg(windows)]
fn delete_secret(target: &str) -> bool {
    let mut map = load_map();
    let existed = map.remove(target).is_some();
    if existed {
        save_map(&map);
    }
    // 顺手清掉可能残留的旧凭据管理器记录
    legacy::delete(target);
    existed
}

// 非 Windows 下退化为空实现，仅为保证代码可编译（正式构建目标是 Windows）
#[cfg(not(windows))]
fn write_secret(_target: &str, _secret: &str) -> bool {
    false
}

#[cfg(not(windows))]
fn read_secret(_target: &str) -> Option<String> {
    None
}

#[cfg(not(windows))]
fn delete_secret(_target: &str) -> bool {
    false
}

/// DPAPI 加解密（crypt32 的 CryptProtectData / CryptUnprotectData，用户作用域 + 固定熵）
#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            data_in: *const DataBlob,
            descr: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        fn CryptUnprotectData(
            data_in: *const DataBlob,
            descr: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;
    /// 固定熵：即便别的程序拿到 secrets.bin 和自己用户的 DPAPI 权限，
    /// 不知道这串字节也解不开
    const ENTROPY: &[u8] = b"WebDavMount/secrets/v1";
    /// 2026-12-29 由 WebDavClient 更名前的熵：只用于解开旧密文，
    /// 新写入一律用 ENTROPY（读到时会在 cred::load 里重新加密存一份）
    const ENTROPY_LEGACY: &[u8] = b"WebDavClient/secrets/v1";

    pub fn protect(plain: &[u8]) -> Option<Vec<u8>> {
        let mut data = plain.to_vec();
        let mut ent = ENTROPY.to_vec();
        let in_blob = DataBlob {
            cb_data: data.len() as u32,
            pb_data: data.as_mut_ptr(),
        };
        let ent_blob = DataBlob {
            cb_data: ent.len() as u32,
            pb_data: ent.as_mut_ptr(),
        };
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                std::ptr::null(),
                &ent_blob,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 || out.pb_data.is_null() {
            return None;
        }
        let cipher = unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec() };
        unsafe { LocalFree(out.pb_data as *mut c_void) };
        Some(cipher)
    }

    pub fn unprotect(cipher: &[u8]) -> Option<Vec<u8>> {
        unprotect_with(cipher, ENTROPY).or_else(|| unprotect_with(cipher, ENTROPY_LEGACY))
    }

    fn unprotect_with(cipher: &[u8], entropy: &[u8]) -> Option<Vec<u8>> {
        let mut data = cipher.to_vec();
        let mut ent = entropy.to_vec();
        let in_blob = DataBlob {
            cb_data: data.len() as u32,
            pb_data: data.as_mut_ptr(),
        };
        let ent_blob = DataBlob {
            cb_data: ent.len() as u32,
            pb_data: ent.as_mut_ptr(),
        };
        let mut out = DataBlob {
            cb_data: 0,
            pb_data: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                std::ptr::null_mut(),
                &ent_blob,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        };
        if ok == 0 || out.pb_data.is_null() {
            return None;
        }
        let plain = unsafe { std::slice::from_raw_parts(out.pb_data, out.cb_data as usize).to_vec() };
        unsafe { LocalFree(out.pb_data as *mut c_void) };
        Some(plain)
    }
}

/// 旧版存放位置：Windows 凭据管理器（只读 + 删除，用于一次性迁移）
#[cfg(windows)]
mod legacy {
    use std::ffi::c_void;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct CredentialW {
        flags: u32,
        cred_type: u32,
        target_name: *mut u16,
        comment: *mut u16,
        last_written: FileTime,
        credential_blob_size: u32,
        credential_blob: *mut u8,
        persist: u32,
        attribute_count: u32,
        attributes: *mut c_void,
        target_alias: *mut u16,
        user_name: *mut u16,
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn CredReadW(
            target: *const u16,
            cred_type: u32,
            flags: u32,
            credential: *mut *mut CredentialW,
        ) -> i32;
        fn CredDeleteW(target: *const u16, cred_type: u32, flags: u32) -> i32;
        fn CredFree(buffer: *mut c_void);
    }

    const CRED_TYPE_GENERIC: u32 = 1;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    pub fn read(target: &str) -> Option<String> {
        let target_w = wide(target);
        let mut out: *mut CredentialW = std::ptr::null_mut();
        let ok = unsafe { CredReadW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0, &mut out) };
        if ok == 0 || out.is_null() {
            return None;
        }
        let text = unsafe {
            let cred = &*out;
            let bytes = if cred.credential_blob.is_null() || cred.credential_blob_size == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(cred.credential_blob, cred.credential_blob_size as usize)
                    .to_vec()
            };
            CredFree(out as *mut c_void);
            String::from_utf8(bytes).ok()
        };
        text
    }

    pub fn delete(target: &str) -> bool {
        let target_w = wide(target);
        unsafe { CredDeleteW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0) != 0 }
    }
}
