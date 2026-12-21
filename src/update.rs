//! 版本检查：读一个极简的清单 JSON，比当前版本新就提示，并直接打开下载页（蓝奏云）。
//!
//! 清单格式（放哪个静态地址都行，URL 写在 settings.json 的 update_manifest_url）：
//! { "version": "0.2.0", "url": "https://xxx.lanzou.com/b0xxxx", "notes": "本次改动..." }

use std::time::Duration;

#[derive(Clone, Debug)]
pub struct UpdateInfo {
    pub version: String,
    pub url: String,
    pub notes: String,
}

pub fn current_version() -> &'static str {
    crate::APP_VERSION
}

/// 比较 "1.2.3" 形式的版本号，返回远端是否更新
pub fn is_newer(remote: &str, local: &str) -> bool {
    fn parts(v: &str) -> Vec<u64> {
        v.trim()
            .trim_start_matches('v')
            .trim_start_matches('V')
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<u64>().unwrap_or(0))
            .collect()
    }
    let r = parts(remote);
    let l = parts(local);
    if r.is_empty() {
        return false;
    }
    let n = r.len().max(l.len());
    for i in 0..n {
        let a = *r.get(i).unwrap_or(&0);
        let b = *l.get(i).unwrap_or(&0);
        if a != b {
            return a > b;
        }
    }
    false
}

pub fn check(manifest_url: &str, page_url: &str) -> Result<Option<UpdateInfo>, String> {
    let manifest_url = manifest_url.trim();
    if manifest_url.is_empty() {
        return Err("尚未配置更新源（settings.json → update_manifest_url）".to_string());
    }
    // 不挂任何代理：清单地址本身就是国内能直连的镜像，
    // 用户没开代理软件也该查得到新版本
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|e| format!("创建请求失败: {}", e))?;
    let text = client
        .get(manifest_url)
        .header("Cache-Control", "no-cache")
        .send()
        .map_err(|e| format!("检查更新失败: {}", e))?
        .error_for_status()
        .map_err(|e| format!("检查更新失败: {}", e))?
        .text()
        .map_err(|e| format!("读取清单失败: {}", e))?;
    let value: serde_json::Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("清单不是合法 JSON: {}", e))?;
    let version = value
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if version.is_empty() {
        return Err("清单里没有 version 字段".to_string());
    }
    let notes = value
        .get("notes")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    let url = value
        .get("url")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(page_url)
        .to_string();
    if is_newer(&version, current_version()) {
        Ok(Some(UpdateInfo {
            version,
            url,
            notes,
        }))
    } else {
        Ok(None)
    }
}

/// 备用镜像：jsdelivr 的国内节点。
/// 比 gh-proxy 稳，但对分支有最长 12 小时缓存，新版本可能延迟半天才可见，
/// 所以只当兜底。
pub const MANIFEST_MIRROR: &str =
    "https://testingcf.jsdelivr.net/gh/niustark/webdavmount@main/version.json";

/// 按顺序试候选清单地址：前一个连不上/解析失败就换下一个，全失败才报错
pub fn check_any(candidates: &[&str], page_url: &str) -> Result<Option<UpdateInfo>, String> {
    let mut last_error = String::from("尚未配置更新源");
    for candidate in candidates {
        let url = candidate.trim();
        if url.is_empty() {
            continue;
        }
        match check(url, page_url) {
            Ok(result) => return Ok(result),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

/// 用默认浏览器打开链接（蓝奏云下载页）
pub fn open_url(url: &str) -> bool {
    let url = url.trim();
    if url.is_empty() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .is_ok()
    }
    #[cfg(not(windows))]
    {
        false
    }
}
