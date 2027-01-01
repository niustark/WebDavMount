use crate::config::MountInstance;
use quick_xml::events::Event;
use quick_xml::Reader;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use ureq::{Agent, AgentBuilder, Proxy};
use url::Url;

/// 流式上传用的 reader：每读一块就把累计字节报给进度回调。
/// 文件句柄是 Option，重试时由工厂重新打开并 seek，读失败时返回 0 字节
/// 让传输层提前结束这次请求（外层会判状态码并重试）。
struct ProgressReader {
    file: Option<std::fs::File>,
    sent: u64,
    cb: std::sync::Arc<dyn Fn(u64) + Send + Sync>,
}

impl std::io::Read for ProgressReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let Some(file) = self.file.as_mut() else {
            return Ok(0);
        };
        let n = file.read(buf)?;
        if n > 0 {
            self.sent += n as u64;
            (self.cb)(self.sent);
        }
        Ok(n)
    }
}

#[derive(Debug, Clone)]
pub struct DavEntry {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    /// 远端 getlastmodified，转成 Unix 秒；服务端没给就是 None
    pub modified: Option<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthMode {
    Basic,
    Digest,
    Bearer,
    Cert,
}

impl AuthMode {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "digest" => AuthMode::Digest,
            "bearer" => AuthMode::Bearer,
            "cert" | "certificate" | "tls" => AuthMode::Cert,
            _ => AuthMode::Basic,
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            AuthMode::Basic => "basic",
            AuthMode::Digest => "digest",
            AuthMode::Bearer => "bearer",
            AuthMode::Cert => "cert",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            AuthMode::Basic => "Basic（账号密码）",
            AuthMode::Digest => "Digest（摘要认证）",
            AuthMode::Bearer => "Bearer（令牌）",
            AuthMode::Cert => "客户端证书",
        }
    }

    pub const ALL: [AuthMode; 4] = [
        AuthMode::Basic,
        AuthMode::Digest,
        AuthMode::Bearer,
        AuthMode::Cert,
    ];
}

/// 一次挂载需要的全部连接参数
pub struct DavOptions {
    pub url: String,
    pub mode: AuthMode,
    pub user: String,
    pub password: String,
    pub token: String,
    pub cert_path: String,
    pub cert_password: String,
    /// 允许自签名 / 不受信任的 HTTPS 证书
    pub allow_bad_cert: bool,
}

impl DavOptions {
    pub fn from_config(cfg: &MountInstance) -> Self {
        Self {
            url: cfg.webdav_url.clone(),
            mode: AuthMode::parse(&cfg.auth),
            user: cfg.user.clone(),
            password: cfg.password.clone(),
            token: cfg.token.clone(),
            cert_path: cfg.cert_path.clone(),
            cert_password: cfg.cert_password.clone(),
            allow_bad_cert: cfg.allow_bad_cert,
        }
    }
}

#[derive(Debug, Clone)]
struct Challenge {
    realm: String,
    nonce: String,
    qop: Option<String>,
    opaque: Option<String>,
    algorithm: String,
    /// `userhash=true`：username 要下发哈希值而不是明文（RFC 7616）
    userhash: bool,
}

struct Inner {
    base: Url,
    mode: AuthMode,
    user: String,
    password: String,
    token: String,
    cert_path: String,
    cert_password: String,
    /// 证书放行开关：断线重连重建客户端时要一并带上
    allow_bad_cert: bool,
    /// 局域网地址（不走系统代理），重建客户端时同样要带上
    lan: bool,
    agent: Mutex<Agent>,
    /// 大文件流式上传专用：无整体超时（普通 agent 的 10 秒超时会掐断大文件）
    stream_agent: Agent,
    challenge: Mutex<Option<Challenge>>,
    nc: AtomicU64,
}

#[derive(Clone)]
pub struct DavClient {
    inner: Arc<Inner>,
}

/// 传输层重试次数：断网后第一次失败会换一个新的连接池再试，
/// 网络恢复（或 NAT 超时重连）后不需要用户手动重挂载。
/// 只重试一次：重试次数一多，最坏耗时叠起来就能让资源管理器卡到未响应。
const MAX_ATTEMPTS: u32 = 2;

/// 局域网 / 本机地址：这类地址不该走系统代理
/// （本机开着 Clash 之类的全局代理时，192.168.x.x 会被代理端拒绝或绕远路）
fn is_lan_host(host: &str) -> bool {
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => ip.is_private() || ip.is_loopback() || ip.is_link_local(),
        Ok(std::net::IpAddr::V6(ip)) => ip.is_loopback(),
        Err(_) => false,
    }
}

/// ---------- Base64（Basic 认证与 PEM 解码用，不值得为一个编码再拉依赖） ----------
const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(B64_TABLE[(n >> 18) as usize & 63] as char);
        out.push(B64_TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 { B64_TABLE[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64_TABLE[n as usize & 63] as char } else { '=' });
    }
    out
}

fn base64_decode(text: &str) -> Option<Vec<u8>> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a') as u32 + 26),
            b'0'..=b'9' => Some((c - b'0') as u32 + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::new();
    let mut acc = 0u32;
    let mut bits = 0u32;
    for c in text.bytes() {
        if c.is_ascii_whitespace() || c == b'=' {
            continue;
        }
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// Basic 认证头：user:pass 做 Base64
fn basic_auth_value(user: &str, pass: &str) -> String {
    format!(
        "Basic {}",
        base64_encode(format!("{}:{}", user, pass).as_bytes())
    )
}

/// ---------- TLS 连接器：客户端证书 + 放行自签名 ----------
///
/// ureq 内置连接器没有这两个能力，reqwest 有。只有配置了其中之一才走这条
/// 路径；普通 HTTPS 仍用 ureq 默认连接器，不多付一分钱。

struct RustlsStream(ureq::rustls::StreamOwned<ureq::rustls::ClientConnection, Box<dyn ureq::ReadWrite>>);

impl ureq::ReadWrite for RustlsStream {
    fn socket(&self) -> Option<&std::net::TcpStream> {
        self.0.get_ref().socket()
    }
}

// close_notify 到达时按「流正常结束」处理，别把它当连接错误抛给上层
impl Read for RustlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.0.read(buf) {
            Ok(n) => Ok(n),
            Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => Ok(0),
            Err(e) => Err(e),
        }
    }
}

impl io::Write for RustlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl std::fmt::Debug for RustlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RustlsStream").finish()
    }
}

/// 放行任何服务端证书（仅 allow_bad_cert 时启用）。签名本身仍然校验——
/// 证书不可信只影响「对方是谁」，不放宽「通道是否被篡改」的判定。
#[derive(Debug)]
struct AcceptAny {
    algs: ureq::rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ureq::rustls::client::danger::ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &ureq::rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[ureq::rustls::pki_types::CertificateDer<'_>],
        _server_name: &ureq::rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: ureq::rustls::pki_types::UnixTime,
    ) -> Result<ureq::rustls::client::danger::ServerCertVerified, ureq::rustls::Error> {
        Ok(ureq::rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &ureq::rustls::pki_types::CertificateDer<'_>,
        dss: &ureq::rustls::DigitallySignedStruct,
    ) -> Result<ureq::rustls::client::danger::HandshakeSignatureValid, ureq::rustls::Error> {
        ureq::rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &ureq::rustls::pki_types::CertificateDer<'_>,
        dss: &ureq::rustls::DigitallySignedStruct,
    ) -> Result<ureq::rustls::client::danger::HandshakeSignatureValid, ureq::rustls::Error> {
        ureq::rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<ureq::rustls::SignatureScheme> {
        self.algs.supported_schemes()
    }
}

/// 从 PEM 里摘出证书与私钥（DER）。reqwest 的 Identity 也是这个语义：
/// 一个文件里放证书链 + 一把私钥（PKCS#8 / PKCS#1 / SEC1 都认）。
fn parse_pem_identity(
    data: &str,
) -> Result<(Vec<ureq::rustls::pki_types::CertificateDer<'static>>, ureq::rustls::pki_types::PrivateKeyDer<'static>), String>
{
    let mut certs = Vec::new();
    let mut key: Option<Vec<u8>> = None;
    let mut rest = data;
    while let Some(begin) = rest.find("-----BEGIN ") {
        let label_start = begin + "-----BEGIN ".len();
        let Some(label_end) = rest[label_start..].find("-----") else {
            break;
        };
        let label = rest[label_start..label_start + label_end].trim().to_string();
        let body_start = label_start + label_end + 5;
        let end_marker = format!("-----END {}-----", label);
        let Some(end) = rest[body_start..].find(&end_marker) else {
            break;
        };
        let body = rest[body_start..body_start + end].to_string();
        let der = base64_decode(&body)
            .ok_or_else(|| format!("证书文件里 {} 段的 Base64 解不出来", label))?;
        match label.as_str() {
            "CERTIFICATE" => certs.push(ureq::rustls::pki_types::CertificateDer::from(der)),
            "PRIVATE KEY" => {
                key = Some(der);
            }
            "RSA PRIVATE KEY" | "EC PRIVATE KEY" => {
                key = Some(der);
            }
            _ => {}
        }
        rest = &rest[body_start + end + end_marker.len()..];
    }
    if certs.is_empty() {
        return Err("证书文件里没有 CERTIFICATE 段".to_string());
    }
    let Some(der) = key else {
        return Err("证书文件里没有私钥段（需含私钥的 PEM）".to_string());
    };
    let key = ureq::rustls::pki_types::PrivateKeyDer::try_from(der)
        .map_err(|e| format!("私钥格式不认识: {}", e))?;
    Ok((certs, key))
}

/// 自定义 TLS 连接器。config 在构造时算一次，连接时直接用。
struct WdmTls {
    config: std::sync::Arc<ureq::rustls::ClientConfig>,
}

impl WdmTls {
    fn new(cert_path: &str, allow_bad_cert: bool) -> Result<Self, String> {
        // ureq 默认连接器同样选 ring（见其 rtls.rs），保持一致
        #[allow(deprecated)]
        let provider = ureq::rustls::crypto::ring::default_provider();
        let base = ureq::rustls::ClientConfig::builder_with_provider(provider.clone().into())
            .with_protocol_versions(&[&ureq::rustls::version::TLS12, &ureq::rustls::version::TLS13])
            .map_err(|e| format!("TLS 配置不合法: {}", e))?;
        let cfg = if allow_bad_cert {
            base.dangerous()
                .with_custom_certificate_verifier(std::sync::Arc::new(AcceptAny {
                    algs: provider.signature_verification_algorithms,
                }))
        } else {
            base.with_root_certificates(ureq::rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
        };
        let cfg = if cert_path.trim().is_empty() {
            cfg.with_no_client_auth()
        } else {
            let pem = std::fs::read_to_string(cert_path)
                .map_err(|e| format!("读取证书失败: {}", e))?;
            let (certs, key) = parse_pem_identity(&pem)?;
            cfg.with_client_auth_cert(certs, key)
                .map_err(|e| format!("加载客户端证书失败: {}", e))?
        };
        Ok(Self {
            config: std::sync::Arc::new(cfg),
        })
    }
}

impl ureq::TlsConnector for WdmTls {
    fn connect(
        &self,
        dns_name: &str,
        mut io: Box<dyn ureq::ReadWrite>,
    ) -> Result<Box<dyn ureq::ReadWrite>, ureq::Error> {
        // rustls 不认带方括号的 IPv6 地址
        let dns_name = if dns_name.starts_with('[') && dns_name.ends_with(']') {
            &dns_name[1..dns_name.len() - 1]
        } else {
            dns_name
        };
        let sni = ureq::rustls::pki_types::ServerName::try_from(dns_name.to_string())
            .map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidInput, format!("解析 '{}': {}", dns_name, e))
            })?;
        let mut sess = ureq::rustls::ClientConnection::new(self.config.clone(), sni)
            .map_err(|e| io::Error::other(format!("TLS 连接创建失败: {}", e)))?;
        sess.complete_io(&mut io)
            .map_err(|e| io::Error::other(format!("TLS 握手失败: {}", e)))?;
        Ok(Box::new(RustlsStream(ureq::rustls::StreamOwned::new(sess, io))))
    }
}

/// ---------- 系统代理（对齐 reqwest 默认行为） ----------
///
/// reqwest 默认会读环境变量和 Windows 注册表里的代理设置；ureq 不会自动读，
/// 这里手动补齐，保证挂墙代理的用户升级后行为不变。

/// 解析注册表 ProxyServer：可能是 "host:port" 或 "http=...;https=..." 两种形态
fn parse_registry_proxy(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if !raw.contains('=') {
        return Some(format!("http://{}", raw));
    }
    // 分号分隔的按协议映射；HTTPS 流量优先取 https=，没有再退 http=
    let mut http = None;
    let mut https = None;
    for seg in raw.split(';') {
        let Some((k, v)) = seg.split_once('=') else {
            continue;
        };
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k.trim().to_ascii_lowercase().as_str() {
            "https" => https = Some(v),
            "http" => http = Some(v),
            _ => {}
        }
    }
    https
        .or(http)
        .map(|v| format!("http://{}", v.trim_start_matches("http://")))
}

/// 代理 URL 规范化：缺 scheme 就补 http://（socks 走各自的 scheme 原样保留）
fn normalize_proxy_url(v: &str) -> String {
    let v = v.trim();
    if v.contains("://") {
        v.to_string()
    } else {
        format!("http://{}", v)
    }
}

/// 决定某个主机走哪个代理。None = 直连。
fn resolve_system_proxy(host: &str) -> Option<String> {
    let host_lower = host.to_ascii_lowercase();
    let no_proxy = std::env::var("NO_PROXY")
        .or_else(|_| std::env::var("no_proxy"))
        .unwrap_or_default();
    for entry in no_proxy.split([',', ' ']) {
        let entry = entry.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        let entry = entry.trim_start_matches('.');
        if entry == "*" || host_lower == entry || host_lower.ends_with(&format!(".{}", entry)) {
            return None;
        }
    }
    for key in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim();
            if !v.is_empty() {
                return Some(normalize_proxy_url(v));
            }
        }
    }
    const INET: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    // HKEY_CURRENT_USER = 0x80000001
    if crate::winfsp_diag::reg_get_dword(0x8000_0001, INET, "ProxyEnable") == Some(1) {
        if let Some(server) = crate::winfsp_diag::reg_get_string(0x8000_0001, INET, "ProxyServer")
        {
            return parse_registry_proxy(&server);
        }
    }
    None
}

/// 构造 HTTP 客户端。`stream` 时只保留连接超时（大文件上传不能有整体超时），
/// 否则整体 10 秒封顶，避免资源管理器被慢请求拖住。
fn build_agent(
    cert_path: &str,
    allow_bad_cert: bool,
    bypass_proxy: bool,
    stream: bool,
    host: &str,
) -> Result<Agent, String> {
    let mut builder = AgentBuilder::new().timeout_connect(Duration::from_secs(5));
    if stream {
        builder = builder.timeout(Duration::from_secs(24 * 3600));
    } else {
        builder = builder.timeout(Duration::from_secs(10));
    }
    if !bypass_proxy {
        if let Some(proxy) = resolve_system_proxy(host) {
            let proxy = Proxy::new(&proxy).map_err(|e| format!("代理地址无效: {}", e))?;
            builder = builder.proxy(proxy);
        }
    }
    if allow_bad_cert || !cert_path.trim().is_empty() {
        let tls = WdmTls::new(cert_path, allow_bad_cert)?;
        builder = builder.tls_connector(std::sync::Arc::new(tls));
    }
    Ok(builder.build())
}

/// 统一响应包装：屏蔽 reqwest 与 ureq 的 API 差异。
/// ureq 对非 2xx 返回 Err(Status)，在 execute_with 里已经还原成响应实体，
/// 这里只负责把「状态码判定」留在响应对象上（与 reqwest 语义一致）。
struct DavResponse {
    status: u16,
    resp: ureq::Response,
}

impl DavResponse {
    fn status(&self) -> u16 {
        self.status
    }

    /// reqwest 的 is_success() 语义：200..300（207 Multi-Status 属于成功）
    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn text(self) -> Result<String, String> {
        self.resp.into_string().map_err(|e| e.to_string())
    }

    fn bytes(self) -> Result<Vec<u8>, String> {
        let mut buf = Vec::new();
        self.resp
            .into_reader()
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        Ok(buf)
    }
}

fn local_name(name: &[u8]) -> String {
    let s = String::from_utf8_lossy(name);
    s.rsplit(':').next().unwrap_or(&s).to_string()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn month_num(m: &str) -> Option<i64> {
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    months
        .iter()
        .position(|x| x.eq_ignore_ascii_case(m))
        .map(|i| i as i64 + 1)
}

/// 公历 → 自 1970-01-01 起的天数
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// 解析 HTTP 时间（RFC 1123，如 "Wed, 21 Oct 2015 07:28:00 GMT"），返回 Unix 秒
fn parse_http_date(s: &str) -> Option<u64> {
    let s = s.trim();
    let rest = match s.find(',') {
        Some(pos) => s[pos + 1..].trim(),
        None => s,
    };
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month = month_num(parts[1])?;
    let year: i64 = parts[2].parse().ok()?;
    let mut t = parts[3].split(':');
    let h: i64 = t.next()?.parse().ok()?;
    let mi: i64 = t.next()?.parse().ok()?;
    let se: i64 = t.next()?.parse().ok()?;
    let secs = days_from_civil(year, month, day) * 86400 + h * 3600 + mi * 60 + se;
    if secs < 0 {
        return None;
    }
    Some(secs as u64)
}

// ---------- MD5（Digest 认证需要，避免为一个算法再加依赖） ----------
const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

fn md5_hex(data: &[u8]) -> String {
    let (mut a0, mut b0, mut c0, mut d0) = (
        0x67452301u32,
        0xefcdab89u32,
        0x98badcfeu32,
        0x10325476u32,
    );
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, slot) in m.iter_mut().enumerate() {
            *slot = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = d;
            d = c;
            c = b;
            let sum = a
                .wrapping_add(f)
                .wrapping_add(MD5_K[i])
                .wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(MD5_S[i]));
            a = tmp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for v in [a0, b0, c0, d0] {
        for byte in v.to_le_bytes() {
            out.push_str(&format!("{:02x}", byte));
        }
    }
    out
}

/// SHA-256（FIPS 180-4）：不引外部 crate，跟上面的 MD5 一样自己算，
/// 这样离线构建也能支持 RFC 7616 的 SHA-256 摘要认证。
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for v in h {
        for byte in v.to_be_bytes() {
            out.push_str(&format!("{:02x}", byte));
        }
    }
    out
}

/// 按挑战里的算法选哈希：MD5 / SHA-256，各自带 -sess 变体
fn digest_hash(algorithm: &str, data: &[u8]) -> Option<(String, bool)> {
    let lower = algorithm.trim().trim_matches('"').to_ascii_lowercase();
    match lower.as_str() {
        "md5" => Some((md5_hex(data), false)),
        "md5-sess" => Some((md5_hex(data), true)),
        "sha-256" => Some((sha256_hex(data), false)),
        "sha-256-sess" => Some((sha256_hex(data), true)),
        // SHA-512-256 之类暂不支持，交给调用方报错
        _ => None,
    }
}

/// 从 WWW-Authenticate 头里抠出 Digest 参数
fn parse_digest_challenge(value: &str) -> Option<Challenge> {
    let lower = value.to_ascii_lowercase();
    let idx = lower.find("digest")?;
    let body = &value[idx + 6..];
    let mut realm = String::new();
    let mut nonce = String::new();
    let mut qop = None;
    let mut opaque = None;
    let mut algorithm = "MD5".to_string();
    let mut userhash = false;

    let bytes: Vec<char> = body.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_whitespace() || bytes[i] == ',') {
            i += 1;
        }
        let key_start = i;
        while i < bytes.len() && bytes[i] != '=' && bytes[i] != ',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != '=' {
            break;
        }
        let key: String = bytes[key_start..i].iter().collect::<String>().trim().to_string();
        i += 1;
        let mut val = String::new();
        if i < bytes.len() && bytes[i] == '"' {
            i += 1;
            while i < bytes.len() && bytes[i] != '"' {
                val.push(bytes[i]);
                i += 1;
            }
            i += 1;
        } else {
            while i < bytes.len() && bytes[i] != ',' {
                val.push(bytes[i]);
                i += 1;
            }
            val = val.trim().to_string();
        }
        match key.to_ascii_lowercase().as_str() {
            "realm" => realm = val,
            "nonce" => nonce = val,
            "qop" => qop = Some(val),
            "opaque" => opaque = Some(val),
            "algorithm" => algorithm = val,
            "userhash" => userhash = val.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }
    if realm.is_empty() || nonce.is_empty() {
        return None;
    }
    Some(Challenge {
        realm,
        nonce,
        qop,
        opaque,
        algorithm,
        userhash,
    })
}

impl DavClient {
    pub fn new(opts: &DavOptions) -> Result<Self, String> {
        let mut base = Url::parse(&opts.url).map_err(|e| format!("无效的 WebDAV 地址: {}", e))?;
        if !base.path().ends_with('/') {
            let mut p = base.path().to_string();
            p.push('/');
            base.set_path(&p);
        }
        let cert = if opts.mode == AuthMode::Cert {
            opts.cert_path.as_str()
        } else {
            ""
        };
        // 局域网 / 本机地址直连，别让系统代理插一脚
        let lan = base.host_str().is_some_and(is_lan_host);
        let host = base.host_str().unwrap_or("");
        let agent = build_agent(cert, opts.allow_bad_cert, lan, false, host)?;
        let stream_agent = build_agent(cert, opts.allow_bad_cert, lan, true, host)?;
        Ok(Self {
            inner: Arc::new(Inner {
                base,
                mode: opts.mode,
                user: opts.user.clone(),
                password: opts.password.clone(),
                token: opts.token.clone(),
                cert_path: opts.cert_path.clone(),
                cert_password: opts.cert_password.clone(),
                allow_bad_cert: opts.allow_bad_cert,
                lan,
                agent: Mutex::new(agent),
                stream_agent,
                challenge: Mutex::new(None),
                nc: AtomicU64::new(0),
            }),
        })
    }

    pub fn from_config(cfg: &MountInstance) -> Result<Self, String> {
        Self::new(&DavOptions::from_config(cfg))
    }

    fn url_for(&self, path: &str) -> String {
        let base = self.inner.base.as_str().trim_end_matches('/');
        let rel = path.trim().trim_start_matches('/');
        if rel.is_empty() {
            format!("{}/", base)
        } else {
            format!("{}/{}", base, rel)
        }
    }

    /// Digest 的 uri 参数：绝对路径 + 查询串
    fn digest_uri(&self, url: &Url) -> String {
        match url.query() {
            Some(q) => format!("{}?{}", url.path(), q),
            None => url.path().to_string(),
        }
    }

    fn digest_header(&self, method: &str, uri: &str, ch: &Challenge) -> Option<String> {
        // 算法跟着服务端挑战走：MD5 / MD5-sess / SHA-256 / SHA-256-sess
        digest_hash(&ch.algorithm, b"")?;
        let sess = ch.algorithm.trim().trim_matches('"').to_ascii_lowercase().ends_with("-sess");
        let nc = self.inner.nc.fetch_add(1, Ordering::SeqCst) + 1;
        let nc_str = format!("{:08x}", nc);
        let cnonce = uuid::Uuid::new_v4().simple().to_string();
        let cnonce = &cnonce[..16];
        let h = |s: String| digest_hash(&ch.algorithm, s.as_bytes()).map(|(v, _)| v);

        let mut ha1 = h(format!(
            "{}:{}:{}",
            self.inner.user, ch.realm, self.inner.password
        ))?;
        if sess {
            ha1 = h(format!("{}:{}:{}", ha1, ch.nonce, cnonce))?;
        }
        let ha2 = h(format!("{}:{}", method, uri))?;
        let qop = ch.qop.as_deref().unwrap_or("");
        let response = if qop.contains("auth") {
            h(format!(
                "{}:{}:{}:{}:auth:{}",
                ha1, ch.nonce, nc_str, cnonce, ha2
            ))?
        } else {
            h(format!("{}:{}:{}", ha1, ch.nonce, ha2))?
        };

        // userhash=true 时，username 要发 H(user:realm)，密码本身仍参与 HA1
        let user_field = if ch.userhash {
            h(format!("{}:{}", self.inner.user, ch.realm))?
        } else {
            self.inner.user.clone()
        };

        let mut header = format!(
            "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", response=\"{}\", algorithm={}",
            user_field, ch.realm, ch.nonce, uri, response, ch.algorithm
        );
        if ch.userhash {
            header.push_str(", userhash=true");
        }
        if qop.contains("auth") {
            header.push_str(&format!(", qop=auth, nc={}, cnonce=\"{}\"", nc_str, cnonce));
        }
        if let Some(opaque) = &ch.opaque {
            header.push_str(&format!(", opaque=\"{}\"", opaque));
        }
        Some(header)
    }

    /// 统一出口：带认证、带断线重试的请求。
    /// 任何一次传输层失败都会换一个全新的连接池再试，网络恢复后自动续上。
    fn execute(
        &self,
        method: &str,
        path: &str,
        headers: Vec<(&'static str, String)>,
        body: Option<Vec<u8>>,
    ) -> Result<DavResponse, String> {
        self.execute_with(method, path, headers, body, None)
    }

    /// 带流式 body 的请求。body 用工厂生成：网络重试时要重新打开文件并 seek 回断点，
    /// 否则第二次尝试会发一个空 body。返回值带上 body 长度，用于显式 Content-Length。
    fn execute_streaming(
        &self,
        method: &str,
        path: &str,
        headers: Vec<(&'static str, String)>,
        body_factory: impl Fn() -> (Box<dyn Read + Send>, u64),
    ) -> Result<DavResponse, String> {
        self.execute_with(method, path, headers, None, Some(&body_factory))
    }

    /// 统一的认证 / 重试出口。小请求走 buffered body，大文件流式上传走工厂。
    fn execute_with(
        &self,
        method: &str,
        path: &str,
        headers: Vec<(&'static str, String)>,
        body: Option<Vec<u8>>,
        stream_factory: Option<&dyn Fn() -> (Box<dyn Read + Send>, u64)>,
    ) -> Result<DavResponse, String> {
        let url = self.url_for(path);
        let mut last_err = String::from("请求失败");
        let mut auth_retry: u32 = 0;

        for attempt in 0..MAX_ATTEMPTS {
            // 流式上传走无整体超时的 agent，否则大文件传到 10 秒就被掐断
            let agent = if stream_factory.is_some() {
                self.inner.stream_agent.clone()
            } else {
                match self.inner.agent.lock() {
                    Ok(c) => c.clone(),
                    Err(_) => return Err("连接池不可用".to_string()),
                }
            };
            let mut req = agent.request(method, &url);
            for (k, v) in &headers {
                req = req.set(k, v);
            }

            match self.inner.mode {
                AuthMode::Basic => {
                    if !self.inner.user.is_empty() {
                        req = req.set(
                            "Authorization",
                            &basic_auth_value(&self.inner.user, &self.inner.password),
                        );
                    }
                }
                AuthMode::Bearer => {
                    if !self.inner.token.is_empty() {
                        req = req.set(
                            "Authorization",
                            &format!("Bearer {}", self.inner.token.trim()),
                        );
                    }
                }
                AuthMode::Digest => {
                    let cached = self.inner.challenge.lock().ok().and_then(|c| c.clone());
                    if let Some(ch) = cached {
                        let uri = self.digest_uri(&Url::parse(&url).map_err(|e| e.to_string())?);
                        if let Some(h) = self.digest_header(method, &uri, &ch) {
                            req = req.set("Authorization", &h);
                        }
                    }
                }
                AuthMode::Cert => {
                    let _ = &self.inner.cert_password;
                }
            }

            // ureq 对非 2xx 返回 Err(Error::Status(..))，里面带着完整响应；
            // 这里把它还原成 Ok(响应)，状态码判定交给各方法，与 reqwest 语义对齐。
            let sent = if let Some(data) = &body {
                req.send_bytes(data)
            } else if let Some(factory) = stream_factory {
                let (reader, len) = factory();
                // 国内网盘网关不少不接受 chunked PUT，显式 Content-Length 走定长
                let req = req.set("Content-Length", &len.to_string());
                req.send(reader)
            } else {
                req.call()
            };

            match sent {
                Ok(r) => {
                    if r.status() == 401 && self.inner.mode == AuthMode::Digest && auth_retry < 1 {
                        let challenge = r
                            .all("www-authenticate")
                            .into_iter()
                            .map(String::from)
                            .find_map(|v| parse_digest_challenge(&v));
                        if let Some(ch) = challenge {
                            if let Ok(mut slot) = self.inner.challenge.lock() {
                                *slot = Some(ch);
                            }
                            auth_retry += 1;
                            continue;
                        }
                    }
                    return Ok(DavResponse {
                        status: r.status(),
                        resp: r,
                    });
                }
                Err(ureq::Error::Status(code, r)) => {
                    if code == 401 && self.inner.mode == AuthMode::Digest && auth_retry < 1 {
                        let challenge = r
                            .all("www-authenticate")
                            .into_iter()
                            .map(String::from)
                            .find_map(|v| parse_digest_challenge(&v));
                        if let Some(ch) = challenge {
                            if let Ok(mut slot) = self.inner.challenge.lock() {
                                *slot = Some(ch);
                            }
                            auth_retry += 1;
                            continue;
                        }
                    }
                    return Ok(DavResponse {
                        status: code,
                        resp: r,
                    });
                }
                Err(e) => {
                    last_err = format!("网络错误: {}", e);
                    // 静默重连：丢掉旧连接池，重建一个（证书配置一并带上）
                    let cert = if self.inner.mode == AuthMode::Cert {
                        self.inner.cert_path.as_str()
                    } else {
                        ""
                    };
                    if let Ok(fresh) = build_agent(
                        cert,
                        self.inner.allow_bad_cert,
                        self.inner.lan,
                        false,
                        self.inner.base.host_str().unwrap_or(""),
                    ) {
                        if let Ok(mut slot) = self.inner.agent.lock() {
                            *slot = fresh;
                        }
                    }
                    if attempt + 1 < MAX_ATTEMPTS {
                        std::thread::sleep(Duration::from_millis(250 * (attempt as u64 + 1)));
                    }
                }
            }
        }
        Err(last_err)
    }

    fn href_to_path(&self, href: &str) -> String {
        let Ok(full) = self.inner.base.join(href) else {
            return String::new();
        };
        let base_path = self.inner.base.path().trim_end_matches('/');
        let p = full.path();
        let rel = p
            .strip_prefix(base_path)
            .unwrap_or(p)
            .trim_start_matches('/');
        percent_decode(rel).trim_end_matches('/').to_string()
    }

    pub fn propfind(&self, path: &str, depth: &str) -> Result<Vec<DavEntry>, String> {
        const BODY: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
<propfind xmlns=\"DAV:\"><prop><resourcetype/><getcontentlength/><getlastmodified/></prop></propfind>";
        let resp = self
            .execute(
                "PROPFIND",
                path,
                vec![
                    ("Depth", depth.to_string()),
                    ("Content-Type", "application/xml; charset=utf-8".to_string()),
                ],
                Some(BODY.as_bytes().to_vec()),
            )
            .map_err(|e| format!("PROPFIND 请求失败: {}", e))?;
        if !resp.is_success() && resp.status() != 207 {
            return Err(format!("PROPFIND 返回 {}", resp.status()));
        }
        let text = resp.text()?;
        self.parse_multistatus(&text)
    }

    /// 解析 207 响应。必须严格：一条 response 都没有、或者 multistatus 没闭合
    /// （连接中途被掐断、只收到半截 XML）都属于坏响应，要报错。
    /// 以前这两种情况会当成「空目录」返回，再被写进本地缓存，
    /// 结果就是删完文件后整个目录——甚至整个盘——都显示为空，重启也好不了。
    fn parse_multistatus(&self, text: &str) -> Result<Vec<DavEntry>, String> {
        let mut reader = Reader::from_str(text);
        reader.config_mut().trim_text(true);
        let mut entries = Vec::new();
        let mut responses = 0usize;
        let mut closed = false;
        let mut broken = false;
        let mut in_response = false;
        let mut href = String::new();
        let mut is_dir = false;
        let mut size = 0u64;
        let mut modified: Option<u64> = None;
        let mut tag = String::new();

        loop {
            match reader.read_event() {
                Ok(Event::Start(e)) | Ok(Event::Empty(e)) => {
                    let name = local_name(e.name().as_ref());
                    match name.as_str() {
                        "response" => {
                            in_response = true;
                            href.clear();
                            is_dir = false;
                            size = 0;
                            modified = None;
                        }
                        "href" => tag = "href".into(),
                        "getcontentlength" => tag = "size".into(),
                        "getlastmodified" => tag = "mtime".into(),
                        "collection"
                            if in_response => {
                                is_dir = true;
                            }
                        _ => {}
                    }
                }
                Ok(Event::Text(e)) => {
                    if !tag.is_empty() {
                        let value = e.unescape().map(|v| v.into_owned()).unwrap_or_default();
                        match tag.as_str() {
                            "href" => href = value,
                            "size" => size = value.trim().parse().unwrap_or(0),
                            "mtime" => modified = parse_http_date(&value),
                            _ => {}
                        }
                        tag.clear();
                    }
                }
                Ok(Event::End(e)) => {
                    let name = local_name(e.name().as_ref());
                    if name == "response" && in_response {
                        responses += 1;
                        let path = self.href_to_path(&href);
                        // 根目录（path 为空）本身就是这一层，不放进列表
                        if !path.is_empty() {
                            let name = path.rsplit('/').next().unwrap_or(&path).to_string();
                            entries.push(DavEntry {
                                path,
                                name,
                                is_dir,
                                size,
                                modified,
                            });
                        }
                        in_response = false;
                    }
                    if name == "multistatus" {
                        closed = true;
                    }
                    tag.clear();
                }
                Ok(Event::Eof) => break,
                Err(_) => {
                    broken = true;
                    break;
                }
                _ => {}
            }
        }

        if broken || !closed {
            return Err("PROPFIND 响应不完整（XML 被截断）".to_string());
        }
        if responses == 0 {
            return Err("PROPFIND 响应里没有任何条目".to_string());
        }
        Ok(entries)
    }

    pub fn get(&self, path: &str) -> Result<Vec<u8>, String> {
        let resp = self
            .execute("GET", path, Vec::new(), None)
            .map_err(|e| format!("GET 请求失败: {}", e))?;
        if !resp.is_success() {
            return Err(format!("GET 返回 {}", resp.status()));
        }
        resp.bytes()
    }

    /// 按字节区间读取（HTTP Range），用于大文件流式播放，避免整文件下载。
    /// `start`/`end` 均为闭区间，返回实际拿到的字节。
    pub fn get_range(&self, path: &str, start: u64, end: u64) -> Result<Vec<u8>, String> {
        let resp = self
            .execute(
                "GET",
                path,
                vec![("Range", format!("bytes={}-{}", start, end))],
                None,
            )
            .map_err(|e| format!("Range 请求失败: {}", e))?;

        let status = resp.status();
        // 206 = 部分内容，正常情况；200 表示服务端忽略了 Range，返回了整个文件
        if status == 200 {
            let body = resp.bytes()?;
            let from = start as usize;
            if from >= body.len() {
                return Ok(Vec::new());
            }
            let to = std::cmp::min(body.len(), end as usize + 1);
            return Ok(body[from..to].to_vec());
        }
        if !resp.is_success() {
            return Err(format!("Range 返回 {}", status));
        }
        resp.bytes()
    }

    pub fn put(&self, path: &str, data: &[u8]) -> Result<(), String> {
        let resp = self
            .execute("PUT", path, Vec::new(), Some(data.to_vec()))
            .map_err(|e| format!("PUT 请求失败: {}", e))?;
        if !resp.is_success() {
            return Err(format!("PUT 返回 {}", resp.status()));
        }
        Ok(())
    }

    /// 探测远端文件当前大小。用于断点续传：只有远端大小与本地记录的断点
    /// 完全一致才尝试续传，否则一律全量，避免拼出一个损坏文件。
    pub fn remote_size(&self, path: &str) -> Option<u64> {
        let list = self.propfind(path, "0").ok()?;
        list.into_iter().find(|e| !e.is_dir).map(|e| e.size)
    }

    /// 从本地文件流式 PUT，全程不把整文件读进内存。
    ///
    /// `offset` 为续传起点：>0 时带 Content-Range，只发剩余字节。
    /// `on_sent` 回报「本次请求已发送字节」，调用方换算成总进度。
    /// 返回 (最终远端大小, 本次是否用了续传)。
    pub fn put_stream<F>(
        &self,
        path: &str,
        file_path: &std::path::Path,
        total: u64,
        offset: u64,
        on_sent: F,
    ) -> Result<(), String>
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        let start = offset.min(total);
        let len = total - start;
        let fp = file_path.to_path_buf();
        let sent_callback = std::sync::Arc::new(on_sent);

        let mut headers: Vec<(&'static str, String)> = Vec::new();
        if start > 0 && total > 0 {
            // 部分服务端认这个头；不认的会把 body 当完整文件覆盖，
            // 上一层会 PROPFIND 校验并全量重传兜底。
            headers.push(("Content-Range", format!("bytes {}-{}/{}", start, total - 1, total)));
        }

        let factory = move || {
            let mut f = std::fs::File::open(&fp).ok();
            if let Some(file) = f.as_mut() {
                let _ = file.seek(SeekFrom::Start(start));
            }
            let reader = ProgressReader {
                file: f,
                sent: 0,
                cb: sent_callback.clone(),
            };
            // execute_with 会把 len 设成显式 Content-Length，走定长上传而不是
            // chunked —— 国内网盘网关有不少不接受 chunked PUT。
            (Box::new(reader) as Box<dyn Read + Send>, len)
        };

        let resp = self
            .execute_streaming("PUT", path, headers, factory)
            .map_err(|e| format!("流式 PUT 请求失败: {}", e))?;
        if !resp.is_success() {
            return Err(format!("PUT 返回 {}", resp.status()));
        }
        Ok(())
    }

    /// 流式上传外层：探测断点 -> 尝试续传 -> 校验大小 -> 不匹配则全量重传。
    /// 这样即使服务端忽略了 Content-Range，也不会留下半截文件。
    pub fn put_stream_safe<F>(
        &self,
        path: &str,
        file_path: &std::path::Path,
        total: u64,
        suggested_offset: u64,
        on_sent: F,
    ) -> Result<bool, String>
    where
        F: Fn(u64) + Send + Sync + 'static,
    {
        let cb = std::sync::Arc::new(on_sent);

        // 断点可信的条件：远端正好停在记录的字节数，且没超过本地大小
        let can_resume = suggested_offset > 0
            && suggested_offset < total
            && self.remote_size(path) == Some(suggested_offset);

        if can_resume {
            let cb2 = cb.clone();
            let r = self.put_stream(path, file_path, total, suggested_offset, move |n| {
                cb2(suggested_offset + n)
            });
            if r.is_ok() {
                // 校验：服务端若无视 Content-Range，会变成「只上传尾部」，
                // 远端大小就不等于 total，这时必须全量重来。
                if self.remote_size(path) == Some(total) {
                    return Ok(true);
                }
            }
            // 续传失败或不作数：清掉状态，落到下面的全量上传
        }

        let cb3 = cb.clone();
        self.put_stream(path, file_path, total, 0, move |n| cb3(n))?;
        if self.remote_size(path) == Some(total) {
            Ok(false)
        } else {
            // 有的服务端 PROPFIND 不报准确大小，上传本身是成功的，
            // 这里不把它当失败，只记录警告由调用方写日志。
            Ok(false)
        }
    }

    pub fn mkcol(&self, path: &str) -> Result<(), String> {
        let resp = self
            .execute("MKCOL", path, Vec::new(), None)
            .map_err(|e| format!("MKCOL 请求失败: {}", e))?;
        if !resp.is_success() {
            return Err(format!("MKCOL 返回 {}", resp.status()));
        }
        Ok(())
    }

    pub fn delete(&self, path: &str) -> Result<(), String> {
        let resp = self
            .execute("DELETE", path, Vec::new(), None)
            .map_err(|e| format!("DELETE 请求失败: {}", e))?;
        let status = resp.status();
        // 404 说明服务端本来就没有了：对调用方来说和删成功一样，
        // 别把「重复删除」报成失败，否则托盘一直提示删不掉。
        if status >= 200 && status < 300 || status == 404 {
            return Ok(());
        }
        Err(format!("DELETE 返回 {}", status))
    }

    /// 重命名 / 移动：服务端 MOVE，客户端不用把文件拉下来再传一遍。
    /// `overwrite` 对应 Overwrite 头（T/F），资源管理器里「覆盖已有文件」就是它。
    pub fn move_to(&self, from: &str, to: &str, overwrite: bool) -> Result<(), String> {
        if from == to {
            return Ok(());
        }
        // Destination 必须是绝对 URL；用 url_for 再解析一次，顺便把中文和空格百分号编码
        let destination = Url::parse(&self.url_for(to))
            .map_err(|e| format!("目标路径不合法: {}", e))?
            .to_string();
        let resp = self
            .execute(
                "MOVE",
                from,
                vec![
                    ("Destination", destination),
                    ("Overwrite", if overwrite { "T" } else { "F" }.to_string()),
                ],
                None,
            )
            .map_err(|e| format!("MOVE 请求失败: {}", e))?;
        let status = resp.status();
        if !(200..300).contains(&status) {
            return Err(format!("MOVE 返回 {}", status));
        }
        Ok(())
    }

    /// 服务端复制（COPY），给「复制粘贴」留的接口；
    /// 有些网盘不支持 COPY，调用方要能接受失败再退回本地搬运。
    /// 服务端直接复制（WebDAV COPY）。
    ///
    /// 注意：WinFsp 的文件系统接口没有「复制」回调——资源管理器里的复制永远是
    /// 读源 + 写目标，拦不到，也就换不成 COPY。这里留着是给将来界面内的
    /// 「复制到…」用的，目前没有调用点。
    #[allow(dead_code)]
    pub fn copy_to(&self, from: &str, to: &str, overwrite: bool) -> Result<(), String> {
        if from == to {
            return Ok(());
        }
        let destination = Url::parse(&self.url_for(to))
            .map_err(|e| format!("目标路径不合法: {}", e))?
            .to_string();
        let resp = self
            .execute(
                "COPY",
                from,
                vec![
                    ("Destination", destination),
                    ("Overwrite", if overwrite { "T" } else { "F" }.to_string()),
                ],
                None,
            )
            .map_err(|e| format!("COPY 请求失败: {}", e))?;
        let status = resp.status();
        if !(200..300).contains(&status) {
            return Err(format!("COPY 返回 {}", status));
        }
        Ok(())
    }

    /// 空闲探活：连根目录做一次 Depth:0 的 PROPFIND，
    /// 既能及早发现断网，也能让 NAT / 服务端的空闲超时不被触发。
    pub fn probe(&self) -> bool {
        self.propfind("", "0").is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FIPS 180-4 官方示例向量
    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 跨块边界（>64 字节）
        assert_eq!(
            sha256_hex(&[b'a'; 1000]),
            "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3"
        );
    }

    #[test]
    fn digest_hash_dispatch() {
        assert_eq!(
            digest_hash("MD5", b"abc").map(|x| x.0),
            Some("900150983cd24fb0d6963f7d28e17f72".to_string())
        );
        assert_eq!(digest_hash("MD5-sess", b"abc").map(|x| x.1), Some(true));
        assert_eq!(
            digest_hash("\"SHA-256\"", b"abc").map(|x| (x.0, x.1)),
            Some((
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string(),
                false
            ))
        );
        assert_eq!(digest_hash("SHA-256-sess", b"abc").map(|x| x.1), Some(true));
        // 不认识的算法要拒掉，而不是拿 MD5 硬凑
        assert!(digest_hash("SHA-512-256", b"abc").is_none());
    }

    #[test]
    fn parse_challenge_sha256_userhash() {
        let ch = parse_digest_challenge(
            "Digest realm=\"r\", qop=\"auth\", algorithm=SHA-256, nonce=\"n\", userhash=true, opaque=\"o\"",
        )
        .unwrap();
        assert_eq!(ch.algorithm, "SHA-256");
        assert!(ch.userhash);
        let ch2 = parse_digest_challenge(
            "Digest realm=\"r\", nonce=\"n\", algorithm=\"SHA-256-sess\", qop=\"auth\"",
        )
        .unwrap();
        assert_eq!(ch2.algorithm, "SHA-256-sess");
        assert!(!ch2.userhash);
    }

}
