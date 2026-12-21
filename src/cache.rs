use std::fs;
use std::path::PathBuf;
use std::time::UNIX_EPOCH;

/// 磁盘缓存上限（GB）。界面上不再暴露这个设置：
/// 它只对 ≤8MB 的小文件生效，大文件全走流式直读，调大调小都影响不到播放。
/// 留一个足够宽松的固定值，够用又不会把缓存盘塞满。
pub const CACHE_LIMIT_GB: u64 = 1;

/// 磁盘块缓存：按 1 MiB 切块存「视频头部/尾部」这些被反复读的字节。
///
/// 资源管理器的「时长」列要靠属性处理器去读文件头和文件尾，
/// 每次列目录都现场联网几十上百次，这就是打开电影目录卡半天的原因。
/// 把头部/尾部块落到本地，属性读取就变成读磁盘，列目录立刻出「时长」。
pub const BLOCK: u64 = 1024 * 1024;
/// 最多保留多少块（约 5 GB）
const MAX_BLOCKS: usize = 5120;

#[derive(Clone)]
pub struct BlockCache {
    root: PathBuf,
}

impl BlockCache {
    pub fn new(root: &std::path::Path) -> Self {
        let _ = fs::create_dir_all(root);
        Self {
            root: root.to_path_buf(),
        }
    }

    fn key_of(label: &str) -> u64 {
        let mut hash: u64 = 0xcbf29ce484222325;
        for b in label.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        hash
    }

    fn file_for(&self, label: &str, idx: u64) -> PathBuf {
        self.root
            .join(format!("{:016x}_{:06}.blk", Self::key_of(label), idx))
    }

    pub fn get(&self, label: &str, idx: u64) -> Option<Vec<u8>> {
        let path = self.file_for(label, idx);
        let data = fs::read(&path).ok()?;
        // 读到就刷新访问时间，LRU 淘汰时不会先删热门块
        if let Ok(f) = fs::File::open(&path) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
        Some(data)
    }

    pub fn put(&self, label: &str, idx: u64, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let path = self.file_for(label, idx);
        if path.exists() {
            return;
        }
        if fs::write(&path, data).is_err() {
            return;
        }
        // 偶尔做一次容量检查，避免每块都扫目录
        if idx.is_multiple_of(64) {
            self.enforce();
        }
    }

    fn enforce(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_file() {
                files.push((entry.path(), meta.modified().unwrap_or(UNIX_EPOCH)));
            }
        }
        if files.len() <= MAX_BLOCKS {
            return;
        }
        files.sort_by_key(|x| x.1);
        let excess = files.len() - MAX_BLOCKS;
        for (path, _) in files.into_iter().take(excess) {
            let _ = fs::remove_file(path);
        }
    }

    /// 清掉全部磁盘块。块是按「挂载名 + 路径」的哈希存的，没法只删某一次挂载，
    /// 所以换账号 / 强制刷新时整批清掉；最坏后果是下次要重新缓存一遍头尾块。
    pub fn clear_all(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.metadata().map(|m| m.is_file()).unwrap_or(false) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

pub struct CacheMgr {
    root: PathBuf,
    max_bytes: u64,
}

impl CacheMgr {
    pub fn new(root: &str) -> Self {
        let root = if root.trim().is_empty() {
            dirs::cache_dir()
                .unwrap_or_else(|| PathBuf::from("C:\\Temp"))
                .join("WebDavMount")
        } else {
            PathBuf::from(root)
        };
        let _ = fs::create_dir_all(&root);
        Self {
            root,
            max_bytes: CACHE_LIMIT_GB * 1024 * 1024 * 1024,
        }
    }

    pub fn path_for(&self, key: &str) -> PathBuf {
        let mut hash: u64 = 0xcbf29ce484222325;
        for b in key.as_bytes() {
            hash ^= *b as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let safe: String = key
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .take(48)
            .collect();
        self.root.join(format!("{:016x}_{}", hash, safe))
    }

    pub fn get(&self, key: &str) -> Option<PathBuf> {
        let path = self.path_for(key);
        if path.exists() {
            if let Ok(file) = fs::File::open(&path) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
            Some(path)
        } else {
            None
        }
    }

    pub fn store(&self, key: &str, data: &[u8]) -> Result<PathBuf, String> {        let path = self.path_for(key);
        fs::write(&path, data).map_err(|e| format!("写入缓存失败: {}", e))?;
        self.enforce_limit();
        Ok(path)
    }

    /// 重命名后把缓存文件挪到新 key 上：否则刚改完名再打开会重新下载一遍，
    /// 而且未落盘的修改会因为读不到缓存而丢掉
    pub fn rename_key(&self, from: &str, to: &str) {
        let src = self.path_for(from);
        if src.exists() {
            let _ = fs::rename(&src, self.path_for(to));
        }
    }

    pub fn enforce_limit(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        let mut files: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
        let mut total = 0u64;
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() {
                continue;
            }
            let size = meta.len();
            total += size;
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            files.push((entry.path(), size, modified));
        }
        if total <= self.max_bytes {
            return;
        }
        files.sort_by_key(|x| x.2);
        let mut excess = total - self.max_bytes;
        for (path, size, _) in files {
            if excess == 0 {
                break;
            }
            if fs::remove_file(&path).is_ok() {
                excess = excess.saturating_sub(size);
            }
        }
    }

    /// 清掉全部整文件缓存（≤8MB 的小文件内容）。
    /// 换账号之后旧缓存装的是别的账号的文件，必须整批作废，只删挂载子目录不够。
    pub fn clear_all(&self) {
        let Ok(entries) = fs::read_dir(&self.root) else {
            return;
        };
        for entry in entries.flatten() {
            if entry.metadata().map(|m| m.is_file()).unwrap_or(false) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}
