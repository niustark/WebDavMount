//! 上传进度共享状态。
//!
//! WinFsp 的 cleanup 回调在线程池里跑上传，GUI 在主线程读进度，
//! 两边靠这个全局管理器传递；用 OnceLock 免得把句柄一路透传进 WebDavFs。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Failed,
}

#[derive(Clone, Debug)]
pub struct TaskView {
    /// 任务自增编号：同一个文件重复上传时用来区分是第几次，界面上暂时没展示
    #[allow(dead_code)]
    pub id: u64,
    pub name: String,
    pub mount: String,
    pub total: u64,
    pub sent: u64,
    pub speed: f64,
    pub eta_secs: Option<u64>,
    pub status: Status,
    pub error: String,
    /// 任务已运行时长：可以拿来做「已用时 3 分」或清理长时间没进展的僵尸任务
    #[allow(dead_code)]
    pub age: Duration,
}

struct Task {
    id: u64,
    name: String,
    mount: String,
    total: u64,
    sent: u64,
    speed: f64,
    last_sent: u64,
    last_at: Instant,
    eta_secs: Option<u64>,
    status: Status,
    error: String,
    updated: Instant,
    finished: Option<Instant>,
}

pub struct UploadManager {
    tasks: Mutex<Vec<Task>>,
    next_id: AtomicU64,
}

impl UploadManager {
    fn new() -> Self {
        Self {
            tasks: Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn begin(&self, name: &str, mount: &str, total: u64) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let now = Instant::now();
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.push(Task {
                id,
                name: name.to_string(),
                mount: mount.to_string(),
                total,
                sent: 0,
                speed: 0.0,
                last_sent: 0,
                last_at: now,
                eta_secs: None,
                status: Status::Running,
                error: String::new(),
                updated: now,
                finished: None,
            });
        }
        id
    }

    /// 从断点续传时起点不是 0，先对齐计数，否则速度会瞬间爆表
    pub fn seek(&self, id: u64, sent: u64) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                let now = Instant::now();
                t.sent = sent;
                t.last_sent = sent;
                t.last_at = now;
                t.updated = now;
            }
        }
    }

    /// 流式 reader 每读一块调一次。速度按 200ms 窗口取增量并做平滑，
    /// 太频繁更新会让 ETA 抖动得没法看。
    pub fn progress(&self, id: u64, sent: u64) {
        let now = Instant::now();
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                t.sent = sent;
                let dt = now.duration_since(t.last_at).as_secs_f64();
                if dt >= 0.2 {
                    let ds = sent.saturating_sub(t.last_sent);
                    let inst = ds as f64 / dt;
                    t.speed = if t.speed <= 0.0 {
                        inst
                    } else {
                        t.speed * 0.6 + inst * 0.4
                    };
                    t.last_sent = sent;
                    t.last_at = now;
                    t.eta_secs = if t.speed > 1.0 && sent < t.total {
                        Some(((t.total - sent) as f64 / t.speed) as u64)
                    } else {
                        None
                    };
                }
                t.updated = now;
            }
        }
    }

    pub fn finish(&self, id: u64, result: Result<(), String>) {
        if let Ok(mut tasks) = self.tasks.lock() {
            if let Some(t) = tasks.iter_mut().find(|t| t.id == id) {
                match result {
                    Ok(()) => {
                        t.status = Status::Done;
                        t.sent = t.total;
                        t.eta_secs = Some(0);
                    }
                    Err(e) => {
                        t.status = Status::Failed;
                        t.error = e;
                        t.eta_secs = None;
                    }
                }
                t.finished = Some(Instant::now());
                t.updated = Instant::now();
            }
        }
    }

    /// GUI 取快照：进行中的全给，已结束的保留 12 秒让人看清结果。
    /// 顺手把更老的清掉，避免长期运行后列表无限涨。
    pub fn snapshot(&self) -> Vec<TaskView> {
        const KEEP: Duration = Duration::from_secs(12);
        let now = Instant::now();
        if let Ok(mut tasks) = self.tasks.lock() {
            tasks.retain(|t| match t.finished {
                Some(at) => now.duration_since(at) <= KEEP,
                None => true,
            });
            tasks
                .iter()
                .map(|t| TaskView {
                    id: t.id,
                    name: t.name.clone(),
                    mount: t.mount.clone(),
                    total: t.total,
                    sent: t.sent,
                    speed: t.speed,
                    eta_secs: t.eta_secs,
                    status: t.status,
                    error: t.error.clone(),
                    age: t
                        .finished
                        .map(|at| now.duration_since(at))
                        .unwrap_or_default(),
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    pub fn has_running(&self) -> bool {
        self.tasks
            .lock()
            .map(|tasks| tasks.iter().any(|t| t.status == Status::Running))
            .unwrap_or(false)
    }
}

static MANAGER: OnceLock<UploadManager> = OnceLock::new();

pub fn global() -> &'static UploadManager {
    MANAGER.get_or_init(UploadManager::new)
}

/// 当前正在跑的上传数量。退出时靠它决定要不要弹「还有 N 个文件在上传」的确认框；
/// 界面本身是按 snapshot() 逐条画卡片，不用这个计数。
pub fn active_count() -> usize {
    global()
        .snapshot()
        .iter()
        .filter(|t| t.status == Status::Running)
        .count()
}

// 保留给后台线程做节流采样用，避免每块都刷 UI
#[allow(dead_code)]
pub struct SampleWindow {
    items: VecDeque<(Instant, u64)>,
}

#[allow(dead_code)]
impl SampleWindow {
    pub fn new() -> Self {
        Self {
            items: VecDeque::new(),
        }
    }

    pub fn push(&mut self, at: Instant, bytes: u64) {
        self.items.push_back((at, bytes));
        while self.items.len() > 8 {
            self.items.pop_front();
        }
    }
}
