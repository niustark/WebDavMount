//! 目录列表的本地持久化缓存。
//!
//! 以前目录列表只存在内存里（180 秒过期），程序一重启就得整棵目录重新 PROPFIND，
//! 打开「好莱坞」这种两百多部的目录要等半秒到两秒，资源管理器的「日期 / 大小」
//! 列也要等网络回来才有值。
//!
//! 现在把每个目录的列表落盘：启动后直接拿本地的名字、大小、修改时间先显示，
//! 同时在后台做一次 PROPFIND 做增量更新（新增/删除/改了大小的条目才变），
//! 网络慢或者断网时也不影响浏览。

use crate::dav::DavEntry;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize, Deserialize)]
struct EntryRec {
    name: String,
    size: u64,
    is_dir: bool,
    #[serde(default)]
    modified: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct DirRec {
    path: String,
    /// 写入时间（Unix 秒）
    saved: u64,
    entries: Vec<EntryRec>,
}

pub struct MetaStore {
    root: PathBuf,
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl MetaStore {
    pub fn new(root: &Path) -> Self {
        let _ = std::fs::create_dir_all(root);
        Self {
            root: root.to_path_buf(),
        }
    }

    fn file_for(&self, mount: &str, path: &str) -> PathBuf {
        let dir = self.root.join(format!("{:016x}", fnv(mount)));
        let _ = std::fs::create_dir_all(&dir);
        dir.join(format!("{:016x}.json", fnv(path)))
    }

    /// 读出某个目录上次存下的列表（附带保存时间）
    pub fn load(&self, mount: &str, path: &str) -> Option<(Vec<DavEntry>, u64)> {
        let file = self.file_for(mount, path);
        let text = std::fs::read_to_string(&file).ok()?;
        let rec: DirRec = serde_json::from_str(&text).ok()?;
        if rec.path != path {
            return None;
        }
        let parent = path.trim_end_matches('/');
        let entries = rec
            .entries
            .into_iter()
            .map(|e| DavEntry {
                // 根目录下不能拼成 "/名字"，否则后续 PROPFIND 会多一个前导斜杠
                path: if parent.is_empty() {
                    e.name.clone()
                } else {
                    format!("{}/{}", parent, e.name)
                },
                name: e.name,
                is_dir: e.is_dir,
                size: e.size,
                modified: e.modified,
            })
            .collect();
        Some((entries, rec.saved))
    }

    /// 丢掉某个目录的落盘缓存：新建 / 改名 / 删除之后必须调，
    /// 否则内存缓存清了还会再读回这份旧列表，资源管理器里就像「文件没写进去」。
    pub fn forget(&self, mount: &str, path: &str) {
        let file = self.file_for(mount, path);
        let _ = std::fs::remove_file(file);
    }

    /// 丢掉某次挂载的全部目录列表缓存：换账号、强制刷新时必须调。
    /// 不清的话，新账号会看到旧账号留下的目录内容，比没有缓存还糟。
    pub fn clear_mount(&self, mount: &str) {
        let dir = self.root.join(format!("{:016x}", fnv(mount)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 存一份列表。注意：内容没变也要写——
    /// `saved` 表示「这份列表是什么时候拿到的」，不刷新它的话，
    /// 一条空记录会永远算过期，list_dir 每 10 秒又去重拉一次，白耗流量。
    pub fn save(&self, mount: &str, path: &str, entries: &[DavEntry]) {
        let file = self.file_for(mount, path);
        let rec = DirRec {
            path: path.to_string(),
            saved: now_secs(),
            entries: entries
                .iter()
                .map(|e| EntryRec {
                    name: e.name.clone(),
                    size: e.size,
                    is_dir: e.is_dir,
                    modified: e.modified,
                })
                .collect(),
        };
        let Ok(json) = serde_json::to_string(&rec) else {
            return;
        };
        // 先写临时文件再改名，避免断电/崩溃留下半截 JSON
        let tmp = file.with_extension("tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &file);
        }
    }
}
