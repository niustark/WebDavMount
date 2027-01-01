//! 跨模块的小工具函数。
//!
//! 之前 FNV-1a 哈希在 cache.rs（两处）、metastore.rs、fs.rs 各抄了一份，
//! 「当前 Unix 秒」也写了两份，这里统一收口。

/// FNV-1a 64 位哈希：给「挂载名 + 路径」这类字符串算稳定的短键。
/// 只用来派生缓存文件名 / 卷序列号这类内部标识，不用于安全场景。
pub(crate) fn fnv1a(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

/// 当前 Unix 时间（秒）。系统时钟被拨到纪元前时按 0 处理。
pub(crate) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// 字节数的人类可读形式：1 KB 以下用整数（`512 B`），以上保留 1 位小数
/// （`3.4 MB`）。之前 main.rs 和 fs.rs 各写了一份且风格不一致，这里统一。
pub(crate) fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut i = 0;
    while value >= 1024.0 && i < UNITS.len() - 1 {
        value /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", value, UNITS[i])
    }
}

/// 列出目录下的普通文件，返回（路径，大小，修改时间）。
/// 目录不存在或读不出时返回空表。
pub(crate) fn list_dir_files(root: &std::path::Path) -> Vec<(std::path::PathBuf, u64, std::time::SystemTime)> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((
                entry.path(),
                meta.len(),
                meta.modified().unwrap_or(std::time::UNIX_EPOCH),
            ))
        })
        .collect()
}

/// 删除目录下的所有普通文件（不动子目录）。
pub(crate) fn clear_dir_files(root: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.metadata().map(|m| m.is_file()).unwrap_or(false) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}
