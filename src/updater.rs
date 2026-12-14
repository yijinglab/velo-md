//! 安全软件更新引擎（零新增外部加密依赖，纯 Rust 实现）：
//!
//! 1. **预设通道与防劫持白名单**：
//!    - 严格锁定官方仓库 `yijinglab/velo-md` 与硬编码 HTTPS 域名白名单，绝不信任 JSON 中任意外部 `browser_download_url`；
//!    - 所有安装包下载链接均由本地校验通过的严格 SemVer 标签与平台资产名白名单重建；
//!    - 每次请求及重定向后校验 `resp.get_url()` 协议（强制 HTTPS）与宿主白名单，阻断降级与开放重定向劫持。
//! 2. **智能慢速检测与自动切换大陆镜像**：
//!    - 「智能自动」模式下，更新检测阶段先以 2.5s 快速预算探测 GitHub 官方源，超时或失败自动无缝切换预设中国大陆镜像；
//!    - 下载阶段实时监控吞吐速率：若直连 GitHub 连接超时或持续低于 `128 KB/s`，自动无缝切换至大陆镜像高速通道，同时保持官方 SHA-256 指纹锁定。
//! 3. **多源防劫持哈希交叉核验 + 二进制魔数 + 流式 FIPS 180-4 SHA-256**：
//!    - 镜像通道发现新版本时，强制与 GitHub 官方 `expanded_assets` 交叉核验 64 位 SHA-256；
//!    - 当网络完全无法触达 `github.com` 时，要求来自两个独立运营方的大陆镜像源（`edgeone.gh-proxy.org`/`gh-proxy.com` 与独立源 `ghfast.top`）
//!      对 `(version, asset_name, sha256)` 达成 100% 一致，绝不轻信单一未核验镜像；
//!    - 流式写入 `.part` 时强制 200 MiB 上限、512 KiB 下限、二进制格式魔数（`MZ` / `PK\x03\x04` / `\x1f\x8b` / `!<arch>\n`）与常量时间 SHA-256 校验，
//!      任一不匹配立即删除临时文件并触发安全拦截告警。

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::RwLock;

use crate::settings::{self, parse_json, ChinaMirrorId, JsonVal, UpdateChannelMode};

/// 当前编译版本（唯一权威来源 `Cargo.toml`）。
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 可选编译期固定的官方 Ed25519 / Minisign 发布公钥（由 CI 环境变量 `VELO_RELEASE_PUBKEY` 注入）。
/// 配置后，更新器将对 `update-manifest.json` + `.minisig` 执行 `verify_strict` 非对称验签。
pub const PINNED_RELEASE_PUBKEY: Option<&str> = option_env!("VELO_RELEASE_PUBKEY");

#[inline]
fn pinned_release_pubkey() -> Option<&'static str> {
    PINNED_RELEASE_PUBKEY
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// 官方仓库固定标识（硬编码防窜库）。
const CANONICAL_OWNER: &str = "yijinglab";
const CANONICAL_REPO: &str = "velo-md";
const CANONICAL_FULL_REPO: &str = "yijinglab/velo-md";

/// 官方 GitHub Releases 网页地址。
pub const OFFICIAL_RELEASES_URL: &str = "https://github.com/yijinglab/velo-md/releases";

/// 「智能自动」模式下 GitHub 官方检测快慢分界阈值（2.5 秒）。
const GITHUB_FAST_PROBE_CONNECT: Duration = Duration::from_millis(2000);
const GITHUB_FAST_PROBE_READ: Duration = Duration::from_millis(2500);

/// GitHub 直连模式与镜像通道检测超时。
const GITHUB_DIRECT_TIMEOUT: Duration = Duration::from_secs(8);
const OFFICIAL_CROSS_VERIFY_TIMEOUT: Duration = Duration::from_millis(4500);
const MIRROR_CHECK_TIMEOUT: Duration = Duration::from_secs(6);

/// 下载阶段慢速判据：智能自动模式下直连 GitHub 预热 3.5s 后若滚动速率低于 128 KB/s 自动切换大陆镜像。
const GITHUB_DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_millis(3500);
const GITHUB_DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(8);
const MIRROR_DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const MIRROR_DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(25);
const SLOW_GITHUB_WARMUP_SECS: f64 = 3.5;
const SLOW_GITHUB_WINDOW_SECS: f64 = 3.5;
const SLOW_GITHUB_MIN_BPS: u64 = 128 * 1024;

/// 元数据与安装包体积硬上下限（防 OOM / 拒绝服务 / 劫持门户 HTML 伪装）。
const MAX_METADATA_BYTES: u64 = 2 * 1024 * 1024;
const MIN_UPDATE_PACKAGE_BYTES: u64 = 512 * 1024;
const MAX_UPDATE_PACKAGE_BYTES: u64 = 200 * 1024 * 1024;

const UPDATER_USER_AGENT: &str = concat!("Velo-MD/", env!("CARGO_PKG_VERSION"), " (SecureUpdater)");

// ------------------------------------------------------------------ 严格语义化版本（防降级）

/// 严格三段语义化版本 `MAJOR.MINOR.PATCH`（拒绝预发布/非法路径字符）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl SemVer {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let body = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let mut parts = body.split('.');
        let major_s = parts.next()?;
        let minor_s = parts.next()?;
        let patch_s = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        if major_s.is_empty() || minor_s.is_empty() || patch_s.is_empty() {
            return None;
        }
        if !major_s.bytes().all(|b| b.is_ascii_digit())
            || !minor_s.bytes().all(|b| b.is_ascii_digit())
            || !patch_s.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        Some(Self {
            major: major_s.parse().ok()?,
            minor: minor_s.parse().ok()?,
            patch: patch_s.parse().ok()?,
        })
    }

    pub fn tag_string(&self) -> String {
        format!("v{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

pub fn current_semver() -> SemVer {
    SemVer::parse(CURRENT_VERSION).unwrap_or(SemVer {
        major: 1,
        minor: 1,
        patch: 0,
    })
}

// ------------------------------------------------------------------ 预设中国大陆镜像白名单

#[derive(Debug, Clone, Copy)]
pub struct MirrorSpec {
    pub id: ChinaMirrorId,
    pub label: &'static str,
    pub host: &'static str,
    pub prefix: &'static str,
    /// 独立运营方分组编号：双源交叉核验时要求来自不同分组。
    pub operator_group: u8,
    /// 是否支持反代 `api.github.com` JSON 接口。
    pub supports_api_json: bool,
}

const PRESET_MIRRORS: [MirrorSpec; 3] = [
    MirrorSpec {
        id: ChinaMirrorId::EdgeOne,
        label: "中国大陆镜像 · EdgeOne 专线",
        host: "edgeone.gh-proxy.org",
        prefix: "https://edgeone.gh-proxy.org/",
        operator_group: 1,
        supports_api_json: true,
    },
    MirrorSpec {
        id: ChinaMirrorId::GhFast,
        label: "中国大陆镜像 · GHFast 独立源",
        host: "ghfast.top",
        prefix: "https://ghfast.top/",
        operator_group: 2,
        supports_api_json: false,
    },
    MirrorSpec {
        id: ChinaMirrorId::GhProxy,
        label: "中国大陆镜像 · GH-Proxy 主干",
        host: "gh-proxy.com",
        prefix: "https://gh-proxy.com/",
        operator_group: 1,
        supports_api_json: true,
    },
];

pub fn ordered_mirrors(pref: ChinaMirrorId) -> Vec<&'static MirrorSpec> {
    let mut list: Vec<&'static MirrorSpec> = PRESET_MIRRORS.iter().collect();
    match pref {
        ChinaMirrorId::AutoFastest | ChinaMirrorId::EdgeOne => {}
        ChinaMirrorId::GhFast => {
            list.sort_by_key(|m| if m.id == ChinaMirrorId::GhFast { 0 } else { 1 });
        }
        ChinaMirrorId::GhProxy => {
            list.sort_by_key(|m| if m.id == ChinaMirrorId::GhProxy { 0 } else { 1 });
        }
    }
    list
}

// ------------------------------------------------------------------ 对外数据结构

/// 安全信任级别（展示在「关于」与启动更新提示条中）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustProof {
    /// 官方通道 + Ed25519 / Minisign 非对称签名严格验签通过。
    Ed25519SignedOfficial,
    /// 大陆加速镜像通道，但清单已通过编译期固定公钥的 Ed25519 非对称签名严格验签。
    Ed25519SignedMirror(&'static str),
    /// 直接通过 `rustls` HTTPS 从官方 `api.github.com` / `github.com` 获取并锁定 SHA-256。
    OfficialDirect,
    /// 由大陆加速镜像探测，但已与官方 `github.com` 核对 64 位 SHA-256 完全一致。
    OfficialCrossVerified,
    /// 官方直连不可达时，经两个独立运营方大陆镜像源交叉核验 SHA-256 100% 一致。
    DualIndependentMirrorConsensus(&'static str, &'static str),
}

impl TrustProof {
    pub fn badge_text(&self) -> String {
        match self {
            Self::Ed25519SignedOfficial => "Ed25519 非对称签名 + 官方 TLS 校验通过".to_owned(),
            Self::Ed25519SignedMirror(_) => "Ed25519 非对称签名严格校验通过".to_owned(),
            Self::OfficialDirect => "官方 GitHub TLS 直连校验".to_owned(),
            Self::OfficialCrossVerified => "官方 GitHub SHA-256 交叉核验通过".to_owned(),
            Self::DualIndependentMirrorConsensus(_, _) => {
                "双独立镜像源 SHA-256 交叉核验通过".to_owned()
            }
        }
    }
}

/// 二进制差分更新补丁元数据（由 CI 针对上一版本生成并写入 `update-manifest.json` 的 `deltas` 数组）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaPatchMeta {
    pub from_version: String,
    pub target_asset: String,
    pub delta_name: String,
    pub delta_size: u64,
    pub delta_sha256: String,
    pub base_sha256: String,
}

/// 经严格防劫持校验后确认可安装的新版本信息。
#[derive(Debug, Clone)]
pub struct VerifiedUpdateInfo {
    pub version: String,
    pub tag: String,
    pub published_at: String,
    pub notes_preview: String,
    pub asset_name: String,
    /// 精确字节数（来自 GitHub API 或 `update-manifest.json`）；网页回退模式为 `None`。
    pub exact_size: Option<u64>,
    /// 供界面展示的估算或精确体积（字节）。
    pub display_size: u64,
    /// 64 位小写十六进制 SHA-256 权威指纹。
    pub expected_sha256: String,
    pub trust_proof: TrustProof,
    pub ed25519_verified: bool,
    /// 若存在匹配本机当前版本的二进制差分补丁，则优先下载极小 `.vdelta` 补丁，失败自动回退完整包。
    pub delta_patch: Option<DeltaPatchMeta>,
    pub detected_channel: String,
    pub switched_to_mirror: bool,
    pub elapsed_ms: u64,
    #[allow(dead_code)]
    pub release_html_url: String,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckOutcome {
    UpToDate {
        #[allow(dead_code)]
        current_version: String,
        channel_label: String,
        elapsed_ms: u64,
        switched_to_mirror: bool,
    },
    Available(VerifiedUpdateInfo),
}

#[derive(Debug, Clone)]
pub struct UpdateError {
    pub message: String,
    pub is_security_alert: bool,
}

impl UpdateError {
    pub fn network(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            is_security_alert: false,
        }
    }

    pub fn security(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            is_security_alert: true,
        }
    }
}

/// 线程安全实时下载进度（供后台下载线程写入、UI 定时刷新渲染进度条）。
pub struct DownloadProgress {
    pub downloaded_bytes: AtomicU64,
    pub total_bytes: AtomicU64,
    pub speed_bps: AtomicU64,
    pub switched_to_mirror: AtomicBool,
    pub cancel_requested: AtomicBool,
    active_channel: RwLock<String>,
}

impl DownloadProgress {
    pub fn new(total_bytes: u64, initial_channel: impl Into<String>) -> Self {
        Self {
            downloaded_bytes: AtomicU64::new(0),
            total_bytes: AtomicU64::new(total_bytes),
            speed_bps: AtomicU64::new(0),
            switched_to_mirror: AtomicBool::new(false),
            cancel_requested: AtomicBool::new(false),
            active_channel: RwLock::new(initial_channel.into()),
        }
    }

    pub fn set_channel(&self, label: impl Into<String>) {
        *self.active_channel.write() = label.into();
    }

    pub fn channel(&self) -> String {
        self.active_channel.read().clone()
    }
}

/// 下载并完成严格 SHA-256 校验后的落盘结果。
#[derive(Debug, Clone)]
pub struct VerifiedDownloadResult {
    pub saved_path: PathBuf,
    pub sha256_hex: String,
    pub channel_label: String,
    pub switched_to_mirror: bool,
    pub can_windows_self_replace: bool,
    pub used_delta: bool,
    pub downloaded_bytes: u64,
}

// ------------------------------------------------------------------ 内部清单解析模型

#[derive(Debug, Clone)]
struct ReleaseAssetMeta {
    name: String,
    exact_size: Option<u64>,
    display_size: u64,
    sha256_hex: String,
}

#[derive(Debug, Clone)]
struct ReleaseManifest {
    version: SemVer,
    tag: String,
    published_at: String,
    notes: String,
    assets: Vec<ReleaseAssetMeta>,
    deltas: Vec<DeltaPatchMeta>,
    ed25519_verified: bool,
}

// ------------------------------------------------------------------ 严格 URL / 资产名 / 重定向安全门禁

/// 严格校验发布包文件名白名单：仅允许安全 ASCII 字符，杜绝目录穿越与非法扩展名。
pub fn is_allowed_asset_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 96 {
        return false;
    }
    if name.contains("..") || name.contains('/') || name.contains('\\') || name.contains('%') {
        return false;
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return false;
    }
    let valid_prefix = name.starts_with("Velo-MD-") || name.starts_with("velo-md");
    let valid_ext = name.ends_with(".exe")
        || name.ends_with(".zip")
        || name.ends_with(".dmg")
        || name.ends_with(".tar.gz")
        || name.ends_with(".deb")
        || name.ends_with(".vdelta");
    valid_prefix && valid_ext
}

/// 根据硬编码官方仓库、已验证语义化版本与白名单资产名本地重构唯一合法下载 URL。
/// 彻底无视网络 JSON 中可能被镜像篡改的 `browser_download_url`。
pub fn build_canonical_asset_url(
    mirror: Option<&MirrorSpec>,
    ver: &SemVer,
    asset_name: &str,
) -> Result<String, String> {
    if !is_allowed_asset_name(asset_name) {
        return Err(format!("非法发布包文件名（已阻断）：{asset_name}"));
    }
    let clean_tag = ver.tag_string();
    let official = format!(
        "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/download/{clean_tag}/{asset_name}"
    );
    match mirror {
        Some(m) => Ok(format!("{}{}", m.prefix, official)),
        None => Ok(official),
    }
}

/// 解析 HTTPS URL 的小写主机名（拒绝非 HTTPS、含 `@` 用户凭证、端口伪装或控制字符）。
pub fn extract_https_host(url: &str) -> Result<&str, String> {
    if url.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("URL 含非法控制字符".to_owned());
    }
    let rest = url
        .strip_prefix("https://")
        .ok_or_else(|| format!("安全拦截：拒绝非 HTTPS 协议链接 ({url})"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("安全拦截：URL 含非法凭证或空主机名 ({url})"));
    }
    let host = authority.split(':').next().unwrap_or("");
    if host.is_empty() || host.starts_with('[') || host.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return Err(format!("安全拦截：禁止 IP 直连或非法主机 ({url})"));
    }
    Ok(host)
}

fn is_official_github_host(host_lower: &str) -> bool {
    host_lower == "github.com"
        || host_lower == "api.github.com"
        || host_lower.ends_with(".githubusercontent.com")
        || (host_lower.starts_with("github-production-release-asset-")
            && host_lower.ends_with(".s3.amazonaws.com"))
        || (host_lower.starts_with("productionresultssa")
            && host_lower.ends_with(".blob.core.windows.net"))
}

/// 校验 HTTP 重定向完成后的最终 URL 是否仍处于 HTTPS 且严格落在官方或预设镜像白名单内。
pub fn validate_final_url(final_url: &str, allowed_mirror_host: Option<&str>) -> Result<(), String> {
    let host = extract_https_host(final_url)?;
    let host_lower = host.to_ascii_lowercase();
    if is_official_github_host(&host_lower) {
        return Ok(());
    }
    if let Some(m_host) = allowed_mirror_host {
        let m_lower = m_host.to_ascii_lowercase();
        if host_lower == m_lower {
            return Ok(());
        }
        // 允许同一预设镜像族子域名边缘调度（例如 `edgeone.gh-proxy.org` <-> `*.gh-proxy.org`）。
        if (m_lower.ends_with("gh-proxy.org") && host_lower.ends_with(".gh-proxy.org"))
            || (m_lower.ends_with("gh-proxy.com") && host_lower.ends_with(".gh-proxy.com"))
        {
            return Ok(());
        }
    }
    Err(format!(
        "安全拦截：更新通道发生未授权跨域重定向至 `{host}`，已中止请求以防劫持"
    ))
}

/// 校验二进制包魔数头，彻底拦截宽带劫持页 / 404 HTML / 伪造空包。
pub fn verify_package_magic_bytes(asset_name: &str, header: &[u8]) -> Result<(), String> {
    if asset_name.ends_with(".exe") {
        if header.len() >= 2 && &header[..2] == b"MZ" {
            return Ok(());
        }
        return Err("文件头校验失败：期望 Windows PE 可执行文件 (MZ)，实际内容疑似被劫持或损坏".to_owned());
    }
    if asset_name.ends_with(".zip") {
        if header.len() >= 4 && &header[..4] == b"PK\x03\x04" {
            return Ok(());
        }
        return Err("文件头校验失败：期望 ZIP 压缩包 (PK\\x03\\x04)，实际内容疑似被劫持或损坏".to_owned());
    }
    if asset_name.ends_with(".tar.gz") {
        if header.len() >= 2 && header[0] == 0x1F && header[1] == 0x8B {
            return Ok(());
        }
        return Err("文件头校验失败：期望 Gzip 压缩归档 (1F 8B)，实际内容疑似被劫持或损坏".to_owned());
    }
    if asset_name.ends_with(".deb") {
        if header.len() >= 8 && &header[..8] == b"!<arch>\n" {
            return Ok(());
        }
        return Err("文件头校验失败：期望 Debian 安装包 (!<arch>)，实际内容疑似被劫持或损坏".to_owned());
    }
    if asset_name.ends_with(".vdelta") {
        if header.len() >= 8 && &header[..8] == crate::delta::VDELTA_MAGIC {
            return Ok(());
        }
        return Err("文件头校验失败：期望 Velo-MD 差分补丁 (VDELTA01)，实际内容疑似被劫持或损坏".to_owned());
    }
    if asset_name.ends_with(".dmg") {
        let looks_like_html_or_json = header.starts_with(b"<")
            || header.starts_with(b"<!")
            || header.starts_with(b"{")
            || header.starts_with(b"HTTP/");
        if header.len() >= 8 && !looks_like_html_or_json {
            return Ok(());
        }
        return Err("文件头校验失败：期望 macOS DMG 磁盘镜像，实际内容疑似劫持页或损坏".to_owned());
    }
    Err(format!("不支持的安装包格式：{asset_name}"))
}

// ------------------------------------------------------------------ HTTP 工具

fn build_agent(connect_timeout: Duration, read_timeout: Duration, redirects: u32) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(connect_timeout)
        .timeout_read(read_timeout)
        .timeout_write(Duration::from_secs(10))
        .redirects(redirects)
        .build()
}

fn fetch_text_checked(
    url: &str,
    allowed_mirror_host: Option<&str>,
    connect_timeout: Duration,
    read_timeout: Duration,
    accept: &str,
) -> Result<(String, String), String> {
    validate_final_url(url, allowed_mirror_host)?;
    let agent = build_agent(connect_timeout, read_timeout, 5);
    let resp = agent
        .get(url)
        .set("User-Agent", UPDATER_USER_AGENT)
        .set("Accept", accept)
        .call()
        .map_err(|err| format_ureq_err(err))?;

    let final_url = resp.get_url().to_owned();
    validate_final_url(&final_url, allowed_mirror_host)?;

    let mut buf = Vec::with_capacity(16 * 1024);
    resp.into_reader()
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取更新元数据失败: {e}"))?;
    if buf.len() as u64 > MAX_METADATA_BYTES {
        return Err("安全拦截：更新元数据响应体积异常超出 2 MiB 上限".to_owned());
    }
    let text = String::from_utf8(buf).map_err(|_| "更新元数据不是合法 UTF-8 文本".to_owned())?;
    Ok((text, final_url))
}

fn format_ureq_err(err: ureq::Error) -> String {
    #[allow(unreachable_patterns)]
    match err {
        ureq::Error::Status(code, _) => format!("HTTP {code}"),
        ureq::Error::Transport(t) => format!("网络连接失败 ({t})"),
        other => format!("请求失败 ({other})"),
    }
}

// ------------------------------------------------------------------ 元数据解析（API JSON / 网页 expanded_assets / manifest JSON / SHA256SUMS）

fn normalize_sha256_field(raw: &str) -> Option<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    if is_valid_sha256_hex(hex) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

fn clean_release_notes_preview(body: &str) -> String {
    let mut lines = Vec::new();
    for raw_line in body.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("<!--")
            || trimmed.starts_with("**Full Changelog**")
        {
            continue;
        }
        let clean = trimmed
            .trim_start_matches('#')
            .trim()
            .replace("**", "")
            .replace('`', "");
        if !clean.is_empty() {
            lines.push(clean);
            if lines.len() >= 3 {
                break;
            }
        }
    }
    let joined = lines.join(" · ");
    let mut out: String = joined.chars().take(180).collect();
    if joined.chars().count() > 180 {
        out.push('…');
    }
    out
}

/// 解析 GitHub Releases API JSON（`api.github.com/repos/yijinglab/velo-md/releases/latest`）。
/// 强制校验 `url`/`html_url` 归属 `yijinglab/velo-md`，忽略 `browser_download_url`。
fn parse_github_release_json(raw: &str) -> Result<ReleaseManifest, String> {
    let root = match parse_json(raw).map_err(|e| format!("JSON 解析失败: {e}"))? {
        JsonVal::Object(m) => m,
        _ => return Err("发布接口返回非 JSON 对象".to_owned()),
    };

    // 校验返回对象确属官方仓库 `yijinglab/velo-md`（防镜像路由错库）。
    let repo_verified = match (root.get("html_url"), root.get("url")) {
        (Some(JsonVal::Str(h)), _) => h.starts_with(&format!(
            "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/"
        )),
        (_, Some(JsonVal::Str(u))) => u.starts_with(&format!(
            "https://api.github.com/repos/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/"
        )),
        _ => false,
    };
    if !repo_verified {
        return Err("安全拦截：更新元数据不属于官方仓库 yijinglab/velo-md".to_owned());
    }

    if matches!(root.get("draft"), Some(JsonVal::Bool(true)))
        || matches!(root.get("prerelease"), Some(JsonVal::Bool(true)))
    {
        return Err("忽略草稿或预发布版本".to_owned());
    }

    let tag_raw = match root.get("tag_name") {
        Some(JsonVal::Str(s)) => s.as_str(),
        _ => return Err("更新元数据缺少 tag_name".to_owned()),
    };
    let version = SemVer::parse(tag_raw)
        .ok_or_else(|| format!("安全拦截：版本号 `{tag_raw}` 不符合严格 SemVer 规范"))?;
    let published_at = match root.get("published_at") {
        Some(JsonVal::Str(s)) => s.chars().take(10).collect(),
        _ => String::new(),
    };
    let notes = match root.get("body") {
        Some(JsonVal::Str(s)) => clean_release_notes_preview(s),
        _ => String::new(),
    };

    let mut assets = Vec::new();
    if let Some(JsonVal::Array(arr)) = root.get("assets") {
        for item in arr {
            let JsonVal::Object(obj) = item else {
                continue;
            };
            let Some(JsonVal::Str(name)) = obj.get("name") else {
                continue;
            };
            if !is_allowed_asset_name(name) {
                continue;
            }
            let size = match obj.get("size") {
                Some(JsonVal::Num(n)) if *n > 0.0 && n.is_finite() => *n as u64,
                _ => 0,
            };
            let sha256_hex = match obj.get("digest") {
                Some(JsonVal::Str(d)) => normalize_sha256_field(d).unwrap_or_default(),
                _ => String::new(),
            };
            if !sha256_hex.is_empty() {
                assets.push(ReleaseAssetMeta {
                    name: name.clone(),
                    exact_size: if size > 0 { Some(size) } else { None },
                    display_size: size,
                    sha256_hex,
                });
            }
        }
    }

    Ok(ReleaseManifest {
        tag: version.tag_string(),
        version,
        published_at,
        notes,
        assets,
        deltas: Vec::new(),
        ed25519_verified: false,
    })
}

/// 解析 CI 发布的 `update-manifest.json`（含全量资产清单与可选 `deltas` 二进制差分补丁列表）。
fn parse_update_manifest_json(raw: &str) -> Result<ReleaseManifest, String> {
    let root = match parse_json(raw).map_err(|e| format!("清单 JSON 解析失败: {e}"))? {
        JsonVal::Object(m) => m,
        _ => return Err("update-manifest.json 格式无效".to_owned()),
    };
    match root.get("repo") {
        Some(JsonVal::Str(r)) if r == CANONICAL_FULL_REPO => {}
        _ => return Err("安全拦截：update-manifest.json 仓库归属不匹配".to_owned()),
    }
    let tag_raw = match root.get("tag").or_else(|| root.get("version")) {
        Some(JsonVal::Str(s)) => s.as_str(),
        _ => return Err("update-manifest.json 缺少版本字段".to_owned()),
    };
    let version = SemVer::parse(tag_raw)
        .ok_or_else(|| format!("安全拦截：清单版本号 `{tag_raw}` 非法"))?;
    let published_at = match root.get("published_at") {
        Some(JsonVal::Str(s)) => s.chars().take(10).collect(),
        _ => String::new(),
    };

    let mut assets = Vec::new();
    if let Some(JsonVal::Array(arr)) = root.get("assets") {
        for item in arr {
            let JsonVal::Object(obj) = item else {
                continue;
            };
            let Some(JsonVal::Str(name)) = obj.get("name") else {
                continue;
            };
            if !is_allowed_asset_name(name) {
                continue;
            }
            let size = match obj.get("size") {
                Some(JsonVal::Num(n)) if *n > 0.0 && n.is_finite() => *n as u64,
                _ => 0,
            };
            let Some(JsonVal::Str(hash_raw)) = obj.get("sha256") else {
                continue;
            };
            let Some(sha256_hex) = normalize_sha256_field(hash_raw) else {
                continue;
            };
            assets.push(ReleaseAssetMeta {
                name: name.clone(),
                exact_size: if size > 0 { Some(size) } else { None },
                display_size: size,
                sha256_hex,
            });
        }
    }

    let mut deltas = Vec::new();
    if let Some(JsonVal::Array(arr)) = root.get("deltas") {
        for item in arr {
            let JsonVal::Object(obj) = item else {
                continue;
            };
            let Some(JsonVal::Str(from_version)) = obj.get("from_version") else {
                continue;
            };
            let Some(JsonVal::Str(target_asset)) = obj.get("target_asset") else {
                continue;
            };
            let Some(JsonVal::Str(delta_name)) = obj.get("delta_name") else {
                continue;
            };
            let Some(JsonVal::Str(delta_sha_raw)) = obj.get("delta_sha256") else {
                continue;
            };
            let Some(JsonVal::Str(base_sha_raw)) = obj.get("base_sha256") else {
                continue;
            };
            let delta_size = match obj.get("delta_size") {
                Some(JsonVal::Num(n)) if *n > 0.0 && n.is_finite() => *n as u64,
                _ => continue,
            };
            if !is_allowed_asset_name(target_asset)
                || !is_allowed_asset_name(delta_name)
                || !delta_name.ends_with(".vdelta")
            {
                continue;
            }
            let Some(delta_sha256) = normalize_sha256_field(delta_sha_raw) else {
                continue;
            };
            let Some(base_sha256) = normalize_sha256_field(base_sha_raw) else {
                continue;
            };
            deltas.push(DeltaPatchMeta {
                from_version: from_version.trim().trim_start_matches(['v', 'V']).to_owned(),
                target_asset: target_asset.clone(),
                delta_name: delta_name.clone(),
                delta_size,
                delta_sha256,
                base_sha256,
            });
        }
    }

    Ok(ReleaseManifest {
        tag: version.tag_string(),
        version,
        published_at,
        notes: String::new(),
        assets,
        deltas,
        ed25519_verified: false,
    })
}

/// 严格校验经 Ed25519 / Minisign 签名的 `update-manifest.json` 原始字节并提取其差分补丁清单。
#[allow(dead_code)]
pub fn verify_signed_manifest_bytes(
    manifest_bytes: &[u8],
    sig_text: &str,
    pubkey_text: &str,
) -> Result<Vec<DeltaPatchMeta>, String> {
    crate::delta::verify_ed25519_detached(manifest_bytes, sig_text, pubkey_text)?;
    let raw = std::str::from_utf8(manifest_bytes)
        .map_err(|_| "update-manifest.json 不是合法 UTF-8 文本".to_owned())?;
    let parsed = parse_update_manifest_json(raw)?;
    Ok(parsed.deltas)
}

/// 端到端差分重建并校验魔数与最终目标 64 位 SHA-256（供运行期更新器与 CI 红队单测共用）。
pub fn reconstruct_package_from_delta(
    base_bytes: &[u8],
    delta_bytes: &[u8],
    asset_name: &str,
    expected_target_sha256: &str,
) -> Result<Vec<u8>, String> {
    verify_package_magic_bytes("velo-md.vdelta", delta_bytes)?;
    let rebuilt = crate::delta::apply_delta(base_bytes, delta_bytes)?;
    verify_package_magic_bytes(asset_name, &rebuilt)?;
    let actual = sha256_hex(&rebuilt);
    if !constant_time_eq_hex(&actual, expected_target_sha256) {
        return Err("安全拦截：差分重建后完整包 SHA-256 与官方声明不一致！".to_owned());
    }
    Ok(rebuilt)
}

/// 解析 GitHub Release 页面 `expanded_assets/<tag>` HTML（免受 60/hr API 限流，且自带服务端计算 `sha256:` 摘要）。
fn parse_expanded_assets_html(tag_raw: &str, html: &str) -> Result<ReleaseManifest, String> {
    let version = SemVer::parse(tag_raw)
        .ok_or_else(|| format!("安全拦截：Release 标签 `{tag_raw}` 非法"))?;
    let clean_tag = version.tag_string();
    let expected_href_prefix = format!(
        "href=\"/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/download/{clean_tag}/"
    );

    let mut assets = Vec::new();
    let mut published_at = String::new();

    for chunk in html.split("<li ") {
        let Some(href_pos) = chunk.find(&expected_href_prefix) else {
            continue;
        };
        let after_prefix = &chunk[href_pos + expected_href_prefix.len()..];
        let Some(quote_end) = after_prefix.find('"') else {
            continue;
        };
        let asset_name = &after_prefix[..quote_end];
        if !is_allowed_asset_name(asset_name) {
            continue;
        }

        // 在同一 <li> 块内提取 GitHub 生成的 `value="sha256:<64-hex>"` 或 `sha256:<64-hex>`。
        let sha256_hex = extract_sha256_from_html_row(chunk);
        let Some(sha256_hex) = sha256_hex else {
            continue;
        };

        if published_at.is_empty() {
            if let Some(dt_pos) = chunk.find("datetime=\"") {
                let dt_rest = &chunk[dt_pos + 10..];
                if let Some(dt_end) = dt_rest.find('"') {
                    published_at = dt_rest[..dt_end].chars().take(10).collect();
                }
            }
        }

        let approx_size = parse_human_size_from_html_row(chunk).unwrap_or(0);
        assets.push(ReleaseAssetMeta {
            name: asset_name.to_owned(),
            exact_size: None,
            display_size: approx_size,
            sha256_hex,
        });
    }

    if assets.is_empty() {
        return Err("未能从 Release 资产页提取有效的官方 SHA-256 摘要".to_owned());
    }

    Ok(ReleaseManifest {
        tag: clean_tag,
        version,
        published_at,
        notes: String::new(),
        assets,
        deltas: Vec::new(),
        ed25519_verified: false,
    })
}

fn extract_sha256_from_html_row(row: &str) -> Option<String> {
    let mut cursor = row;
    while let Some(pos) = cursor.find("sha256:") {
        let rest = &cursor[pos + 7..];
        if rest.len() >= 64 {
            let cand = &rest[..64];
            if is_valid_sha256_hex(cand) {
                return Some(cand.to_ascii_lowercase());
            }
        }
        cursor = &cursor[pos + 7..];
    }
    None
}

fn parse_human_size_from_html_row(row: &str) -> Option<u64> {
    for unit_pair in [(" MB<", 1024.0 * 1024.0), (" KB<", 1024.0), (" GB<", 1024.0 * 1024.0 * 1024.0)] {
        if let Some(pos) = row.find(unit_pair.0) {
            let before = &row[..pos];
            if let Some(gt) = before.rfind('>') {
                let num_str = before[gt + 1..].trim();
                if let Ok(val) = num_str.parse::<f64>() {
                    if val > 0.0 && val.is_finite() {
                        return Some((val * unit_pair.1) as u64);
                    }
                }
            }
        }
    }
    None
}

/// 解析标准 `SHA256SUMS.txt`（每行 `<64-hex>  <filename>`）。
#[allow(dead_code)]
pub fn parse_sha256sums_txt(txt: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in txt.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(hash) = parts.next() else { continue };
        let Some(raw_name) = parts.next() else { continue };
        let name = raw_name.trim_start_matches('*');
        if is_valid_sha256_hex(hash) && is_allowed_asset_name(name) {
            out.insert(name.to_owned(), hash.to_ascii_lowercase());
        }
    }
    out
}

/// 从 `/yijinglab/velo-md/releases/tag/vX.Y.Z` 路径片段提取最新语义化版本号。
pub fn extract_tag_from_release_url(url_or_path: &str) -> Option<SemVer> {
    let needle = format!("/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/tag/");
    let pos = url_or_path.find(&needle)?;
    let rest = &url_or_path[pos + needle.len()..];
    let tag_part = rest.split(['/', '?', '#', '"', '\'', '<', ' ', '\r', '\n']).next()?;
    SemVer::parse(tag_part)
}

// ------------------------------------------------------------------ 通道抓取实现

fn fetch_web_latest_manifest(
    mirror: Option<&MirrorSpec>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<ReleaseManifest, String> {
    let allowed_host = mirror.map(|m| m.host);
    let latest_url = match mirror {
        Some(m) => format!(
            "{}https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/latest",
            m.prefix
        ),
        None => format!("https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/latest"),
    };
    validate_final_url(&latest_url, allowed_host)?;

    // 用 `redirects(0)` 先抓 302 Location（0 字节响应体，极速且不消耗 GitHub API 额度）。
    let probe_agent = build_agent(connect_timeout, read_timeout, 0);
    let resp = probe_agent
        .get(&latest_url)
        .set("User-Agent", UPDATER_USER_AGENT)
        .set("Accept", "text/html,application/xhtml+xml")
        .call()
        .map_err(format_ureq_err)?;

    let mut resolved_ver = resp
        .header("location")
        .and_then(extract_tag_from_release_url)
        .or_else(|| extract_tag_from_release_url(resp.get_url()));

    if resolved_ver.is_none() {
        let (html_body, final_u) = fetch_text_checked(
            &latest_url,
            allowed_host,
            connect_timeout,
            read_timeout,
            "text/html",
        )?;
        resolved_ver = extract_tag_from_release_url(&final_u)
            .or_else(|| extract_tag_from_release_url(&html_body));
    }

    let ver = resolved_ver.ok_or_else(|| "未能从 releases/latest 解析有效版本号".to_owned())?;
    let clean_tag = ver.tag_string();

    // 优先拉取 CI 生成的 `update-manifest.json`（含精确字节数 + SHA-256），
    // 若该历史版本未附带 manifest，再无缝回退到 GitHub 原生 `expanded_assets/<tag>` HTML。
    let manifest_url = match mirror {
        Some(m) => format!(
            "{}https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/download/{clean_tag}/update-manifest.json",
            m.prefix
        ),
        None => format!(
            "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/download/{clean_tag}/update-manifest.json"
        ),
    };
    if let Ok((json_txt, _)) = fetch_text_checked(
        &manifest_url,
        allowed_host,
        connect_timeout,
        read_timeout,
        "application/json",
    ) {
        if let Ok(mut parsed) = parse_update_manifest_json(&json_txt) {
            if parsed.version == ver && !parsed.assets.is_empty() {
                if let Some(pinned_pk) = pinned_release_pubkey() {
                    let sig_url = format!("{manifest_url}.minisig");
                    if let Ok((sig_txt, _)) = fetch_text_checked(
                        &sig_url,
                        allowed_host,
                        connect_timeout,
                        read_timeout,
                        "text/plain",
                    ) {
                        crate::delta::verify_ed25519_detached(
                            json_txt.as_bytes(),
                            &sig_txt,
                            pinned_pk,
                        )?;
                        parsed.ed25519_verified = true;
                    }
                }
                return Ok(parsed);
            }
        }
    }

    let expanded_url = match mirror {
        Some(m) => format!(
            "{}https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/expanded_assets/{clean_tag}",
            m.prefix
        ),
        None => format!(
            "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/expanded_assets/{clean_tag}"
        ),
    };
    let (expanded_html, _) = fetch_text_checked(
        &expanded_url,
        allowed_host,
        connect_timeout,
        read_timeout,
        "text/html",
    )?;
    parse_expanded_assets_html(&clean_tag, &expanded_html)
}

fn fetch_official_github_manifest(
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<ReleaseManifest, String> {
    let api_url =
        format!("https://api.github.com/repos/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/latest");
    match fetch_text_checked(
        &api_url,
        None,
        connect_timeout,
        read_timeout,
        "application/vnd.github+json",
    ) {
        Ok((json_txt, _)) => {
            if let Ok(mut manifest) = parse_github_release_json(&json_txt) {
                if !manifest.assets.is_empty() {
                    // 尝试补充拉取同版本 `update-manifest.json`（获取差分补丁列表并执行 Ed25519 验签）
                    enrich_manifest_with_signed_deltas(
                        &mut manifest,
                        None,
                        connect_timeout,
                        read_timeout,
                    )?;
                    return Ok(manifest);
                }
            }
            fetch_web_latest_manifest(None, connect_timeout, read_timeout)
        }
        Err(_) => {
            // 若命中 60/hr 限流或 API 瞬时超时，回退到官方 `github.com` 网页直连（同样受 rustls TLS 保护）。
            fetch_web_latest_manifest(None, connect_timeout, read_timeout)
        }
    }
}

fn enrich_manifest_with_signed_deltas(
    manifest: &mut ReleaseManifest,
    mirror: Option<&MirrorSpec>,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<(), String> {
    let allowed_host = mirror.map(|m| m.host);
    let clean_tag = &manifest.tag;
    let manifest_url = match mirror {
        Some(m) => format!(
            "{}https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/download/{clean_tag}/update-manifest.json",
            m.prefix
        ),
        None => format!(
            "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/download/{clean_tag}/update-manifest.json"
        ),
    };
    let Ok((json_txt, _)) = fetch_text_checked(
        &manifest_url,
        allowed_host,
        connect_timeout,
        read_timeout,
        "application/json",
    ) else {
        return Ok(());
    };
    let Ok(parsed) = parse_update_manifest_json(&json_txt) else {
        return Ok(());
    };
    if parsed.version != manifest.version {
        return Ok(());
    }
    if let Some(pinned_pk) = pinned_release_pubkey() {
        let sig_url = format!("{manifest_url}.minisig");
        if let Ok((sig_txt, _)) = fetch_text_checked(
            &sig_url,
            allowed_host,
            connect_timeout,
            read_timeout,
            "text/plain",
        ) {
            crate::delta::verify_ed25519_detached(json_txt.as_bytes(), &sig_txt, pinned_pk)?;
            manifest.ed25519_verified = true;
        }
    }
    manifest.deltas = parsed.deltas;
    Ok(())
}

fn fetch_mirror_manifest(
    mirror: &MirrorSpec,
    connect_timeout: Duration,
    read_timeout: Duration,
) -> Result<ReleaseManifest, String> {
    if mirror.supports_api_json {
        let api_url = format!(
            "{}https://api.github.com/repos/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/latest",
            mirror.prefix
        );
        if let Ok((json_txt, _)) = fetch_text_checked(
            &api_url,
            Some(mirror.host),
            connect_timeout,
            read_timeout,
            "application/vnd.github+json",
        ) {
            if let Ok(mut manifest) = parse_github_release_json(&json_txt) {
                if !manifest.assets.is_empty() {
                    enrich_manifest_with_signed_deltas(
                        &mut manifest,
                        Some(mirror),
                        connect_timeout,
                        read_timeout,
                    )?;
                    return Ok(manifest);
                }
            }
        }
    }
    fetch_web_latest_manifest(Some(mirror), connect_timeout, read_timeout)
}

/// 跨源官方核验结果：区分「明确核验一致」、「明确发现篡改/不存在（安全告警）」与「网络不可达」。
enum OfficialVerifyOutcome {
    Matched { exact_size: Option<u64> },
    SecurityMismatch(String),
    Unreachable,
}

fn cross_verify_with_official_github(
    ver: &SemVer,
    asset_name: &str,
    mirror_sha256: &str,
) -> OfficialVerifyOutcome {
    let clean_tag = ver.tag_string();
    let expanded_url = format!(
        "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/expanded_assets/{clean_tag}"
    );
    let agent = build_agent(
        Duration::from_millis(3000),
        OFFICIAL_CROSS_VERIFY_TIMEOUT,
        3,
    );
    match agent
        .get(&expanded_url)
        .set("User-Agent", UPDATER_USER_AGENT)
        .set("Accept", "text/html")
        .call()
    {
        Ok(resp) => {
            if validate_final_url(resp.get_url(), None).is_err() {
                return OfficialVerifyOutcome::SecurityMismatch(
                    "安全拦截：校验 GitHub 官方通道时检测到异常跨域重定向".to_owned(),
                );
            }
            let mut buf = Vec::with_capacity(16 * 1024);
            if resp
                .into_reader()
                .take(MAX_METADATA_BYTES + 1)
                .read_to_end(&mut buf)
                .is_err()
            {
                return OfficialVerifyOutcome::Unreachable;
            }
            let Ok(html) = String::from_utf8(buf) else {
                return OfficialVerifyOutcome::Unreachable;
            };
            match parse_expanded_assets_html(&clean_tag, &html) {
                Ok(official) => {
                    let Some(official_asset) = official.assets.iter().find(|a| a.name == asset_name)
                    else {
                        return OfficialVerifyOutcome::SecurityMismatch(format!(
                            "安全拦截：GitHub 官方 {clean_tag} 发布页中不存在 `{asset_name}`，疑似镜像伪造资产！"
                        ));
                    };
                    if constant_time_eq_hex(&official_asset.sha256_hex, mirror_sha256) {
                        OfficialVerifyOutcome::Matched {
                            exact_size: official_asset.exact_size,
                        }
                    } else {
                        OfficialVerifyOutcome::SecurityMismatch(format!(
                            "安全拦截：镜像通道返回的 `{asset_name}` SHA-256 与 GitHub 官方源不一致，已阻断疑似劫持更新！"
                        ))
                    }
                }
                Err(_) => OfficialVerifyOutcome::Unreachable,
            }
        }
        Err(ureq::Error::Status(404, _)) => OfficialVerifyOutcome::SecurityMismatch(format!(
            "安全拦截：GitHub 官方仓库不存在版本 `{clean_tag}`（HTTP 404），疑似镜像伪造更新！"
        )),
        Err(_) => OfficialVerifyOutcome::Unreachable,
    }
}

// ------------------------------------------------------------------ 平台资产智能匹配

fn candidate_asset_names_for_platform(ver: &SemVer) -> Vec<String> {
    let ver_str = ver.to_string();
    #[cfg(target_os = "windows")]
    {
        let _ = ver_str;
        vec!["velo-md.exe".to_owned(), "Velo-MD-Windows.zip".to_owned()]
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        let _ = ver_str;
        vec![
            "Velo-MD-macOS-arm64.zip".to_owned(),
            "Velo-MD-macOS-universal.zip".to_owned(),
        ]
    }
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    {
        let _ = ver_str;
        vec![
            "Velo-MD-macOS-x86_64.zip".to_owned(),
            "Velo-MD-macOS-universal.zip".to_owned(),
        ]
    }
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let deb = format!("velo-md_{ver_str}_amd64.deb");
        let tar = "Velo-MD-Linux-x86_64.tar.gz".to_owned();
        if Path::new("/etc/debian_version").exists() {
            vec![deb, tar]
        } else {
            vec![tar, deb]
        }
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        let deb = format!("velo-md_{ver_str}_arm64.deb");
        let tar = "Velo-MD-Linux-aarch64.tar.gz".to_owned();
        if Path::new("/etc/debian_version").exists() {
            vec![deb, tar]
        } else {
            vec![tar, deb]
        }
    }
    #[cfg(not(any(
        target_os = "windows",
        all(target_os = "macos", any(target_arch = "aarch64", target_arch = "x86_64")),
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))
    )))]
    {
        let _ = ver_str;
        Vec::new()
    }
}

fn select_platform_asset(manifest: &ReleaseManifest) -> Option<ReleaseAssetMeta> {
    let candidates = candidate_asset_names_for_platform(&manifest.version);
    for want in &candidates {
        if let Some(found) = manifest
            .assets
            .iter()
            .find(|a| &a.name == want && is_valid_sha256_hex(&a.sha256_hex))
        {
            return Some(found.clone());
        }
    }
    None
}

// ------------------------------------------------------------------ 公开 API：检测更新

/// 执行一次完整的更新检测与防劫持哈希交叉校验。
pub fn check_for_updates(
    mode: UpdateChannelMode,
    mirror_pref: ChinaMirrorId,
) -> Result<UpdateCheckOutcome, UpdateError> {
    let t0 = Instant::now();
    let current = current_semver();

    // 1. 按所选策略获取主清单
    let (manifest, channel_label, switched_to_mirror, source_mirror): (
        ReleaseManifest,
        String,
        bool,
        Option<&'static MirrorSpec>,
    ) = match mode {
        UpdateChannelMode::GithubDirect => {
            let m = fetch_official_github_manifest(GITHUB_DIRECT_TIMEOUT, GITHUB_DIRECT_TIMEOUT)
                .map_err(|e| UpdateError::network(format!("GitHub 官方通道检测失败: {e}")))?;
            (m, "GitHub 官方直连".to_owned(), false, None)
        }
        UpdateChannelMode::Auto => {
            // 智能自动：2.5 秒快探 GitHub 官方通道；超时或不可达自动切中国大陆镜像
            match fetch_official_github_manifest(GITHUB_FAST_PROBE_CONNECT, GITHUB_FAST_PROBE_READ)
            {
                Ok(m) if t0.elapsed() <= Duration::from_millis(3200) => {
                    (m, "GitHub 官方直连".to_owned(), false, None)
                }
                Ok(m) => {
                    // 虽然拿到官方元数据但耗时偏慢，标记后续下载优先走中国大陆镜像（同时已掌握官方 SHA-256！）
                    (m, "GitHub 官方（较慢，下载将自动切镜像）".to_owned(), true, None)
                }
                Err(_) => {
                    let (m, spec) = fetch_first_available_mirror(mirror_pref)?;
                    (m, spec.label.to_owned(), true, Some(spec))
                }
            }
        }
        UpdateChannelMode::ChinaMirror => {
            let (m, spec) = fetch_first_available_mirror(mirror_pref)?;
            (m, spec.label.to_owned(), false, Some(spec))
        }
    };

    let elapsed_ms = t0.elapsed().as_millis() as u64;

    // 2. 严格防降级：仅当 `remote > current` 才判定为有新版本
    if manifest.version <= current {
        return Ok(UpdateCheckOutcome::UpToDate {
            current_version: current.to_string(),
            channel_label,
            elapsed_ms,
            switched_to_mirror,
        });
    }

    // 3. 匹配当前 OS / CPU 架构对应的安装包并强制要求 64 位 SHA-256
    let mut asset = select_platform_asset(&manifest).ok_or_else(|| {
        UpdateError::network(format!(
            "发现新版本 {}，但尚未匹配到当前平台带 SHA-256 校验的安装包",
            manifest.tag
        ))
    })?;

    // 4. 严格防劫持交叉核验：若已通过编译期固定公钥 Ed25519 验签则直接获得最高加密信任；
    //    否则凡来自第三方镜像的更新，必须经官方源或独立双源哈希一致。
    let trust_proof = if manifest.ed25519_verified {
        match source_mirror {
            None => TrustProof::Ed25519SignedOfficial,
            Some(primary_mirror) => TrustProof::Ed25519SignedMirror(primary_mirror.host),
        }
    } else {
        match source_mirror {
        None => TrustProof::OfficialDirect,
        Some(primary_mirror) => {
            match cross_verify_with_official_github(
                &manifest.version,
                &asset.name,
                &asset.sha256_hex,
            ) {
                OfficialVerifyOutcome::Matched { exact_size } => {
                    if asset.exact_size.is_none() {
                        asset.exact_size = exact_size;
                    }
                    TrustProof::OfficialCrossVerified
                }
                OfficialVerifyOutcome::SecurityMismatch(alert) => {
                    return Err(UpdateError::security(alert));
                }
                OfficialVerifyOutcome::Unreachable => {
                    // 官方直连完全不可达时，要求来自不同运营方的第二大陆镜像交叉确认 SHA-256 一致
                    let second_candidates: Vec<&'static MirrorSpec> = PRESET_MIRRORS
                        .iter()
                        .filter(|m| m.operator_group != primary_mirror.operator_group)
                        .collect();

                    let mut consensus: Option<&'static MirrorSpec> = None;
                    for second in second_candidates {
                        if let Ok(other_manifest) =
                            fetch_mirror_manifest(second, MIRROR_CHECK_TIMEOUT, MIRROR_CHECK_TIMEOUT)
                        {
                            if other_manifest.version != manifest.version {
                                continue;
                            }
                            if let Some(other_asset) =
                                other_manifest.assets.iter().find(|a| a.name == asset.name)
                            {
                                if constant_time_eq_hex(&other_asset.sha256_hex, &asset.sha256_hex)
                                {
                                    if asset.exact_size.is_none() {
                                        asset.exact_size = other_asset.exact_size;
                                    }
                                    consensus = Some(second);
                                    break;
                                } else {
                                    return Err(UpdateError::security(format!(
                                        "安全拦截：`{}` 与 `{}` 返回的 `{}` SHA-256 指纹不一致，疑似通道劫持，已拒绝更新！",
                                        primary_mirror.host, second.host, asset.name
                                    )));
                                }
                            }
                        }
                    }

                    if let Some(second) = consensus {
                        TrustProof::DualIndependentMirrorConsensus(
                            primary_mirror.host,
                            second.host,
                        )
                    } else {
                        return Err(UpdateError::security(
                            "安全策略拦截：无法连接 GitHub 官方源或第二独立镜像完成防劫持 SHA-256 交叉核验，已拒绝未核验通道！"
                        ));
                    }
                }
            }
        }
    }
    };

    // 匹配针对当前运行版本与当前可执行文件 SHA-256 的二进制差分补丁（仅当补丁小于完整包 75% 且本机基线匹配时启用）
    let delta_patch = select_applicable_delta(&manifest.deltas, &asset.name, asset.display_size);

    let release_html_url = format!(
        "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/tag/{}",
        manifest.tag
    );

    Ok(UpdateCheckOutcome::Available(VerifiedUpdateInfo {
        version: manifest.version.to_string(),
        tag: manifest.tag,
        published_at: manifest.published_at,
        notes_preview: manifest.notes,
        asset_name: asset.name,
        exact_size: asset.exact_size,
        display_size: asset.display_size,
        expected_sha256: asset.sha256_hex,
        trust_proof,
        ed25519_verified: manifest.ed25519_verified,
        delta_patch,
        detected_channel: channel_label,
        switched_to_mirror,
        elapsed_ms,
        release_html_url,
    }))
}

fn current_exe_sha256_hex() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let mut f = fs::File::open(exe).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize_hex())
}

fn select_applicable_delta(
    deltas: &[DeltaPatchMeta],
    target_asset: &str,
    full_size: u64,
) -> Option<DeltaPatchMeta> {
    // 差分原地重建目前适用于单可执行文件目标（如 Windows `velo-md.exe`）
    if !target_asset.ends_with(".exe") {
        return None;
    }
    let candidates: Vec<&DeltaPatchMeta> = deltas
        .iter()
        .filter(|d| {
            d.from_version == CURRENT_VERSION
                && d.target_asset == target_asset
                && (full_size == 0 || d.delta_size < (full_size * 3) / 4)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    let local_sha = current_exe_sha256_hex()?;
    candidates
        .into_iter()
        .find(|d| constant_time_eq_hex(&d.base_sha256, &local_sha))
        .cloned()
}

fn fetch_first_available_mirror(
    mirror_pref: ChinaMirrorId,
) -> Result<(ReleaseManifest, &'static MirrorSpec), UpdateError> {
    let mut last_err = String::new();
    for spec in ordered_mirrors(mirror_pref) {
        match fetch_mirror_manifest(spec, MIRROR_CHECK_TIMEOUT, MIRROR_CHECK_TIMEOUT) {
            Ok(m) => return Ok((m, spec)),
            Err(e) => {
                last_err = format!("{}: {e}", spec.host);
            }
        }
    }
    Err(UpdateError::network(format!(
        "预设更新通道均暂不可达（最后错误：{last_err}）"
    )))
}

// ------------------------------------------------------------------ 公开 API：流式下载 + 慢速自动换镜像 + 严格 SHA-256 校验

enum SingleDownloadFailure {
    SlowGithub(String),
    Cancelled,
    SecurityViolation(String),
    Network(String),
}

/// 下载并严格校验安装包：
/// - 「智能自动」模式下若直连 GitHub 过慢（< 128 KB/s 或连接超时）自动无缝切换预设中国大陆镜像；
/// - 任何通道下载结束后均强制校验文件魔数、字节大小与常量时间 FIPS 180-4 SHA-256，校验失败立即删除 `.part`。
pub fn download_and_verify_update(
    info: &VerifiedUpdateInfo,
    mode: UpdateChannelMode,
    mirror_pref: ChinaMirrorId,
    progress: Arc<DownloadProgress>,
) -> Result<VerifiedDownloadResult, UpdateError> {
    let ver = SemVer::parse(&info.version)
        .ok_or_else(|| UpdateError::security("待下载版本号非法"))?;
    if !is_valid_sha256_hex(&info.expected_sha256) {
        return Err(UpdateError::security("缺少有效的 64 位 SHA-256 校验指纹，拒绝下载"));
    }

    let staging_dir = settings::effective_temp_dir().join("velo-md-updates");
    fs::create_dir_all(&staging_dir)
        .map_err(|e| UpdateError::network(format!("创建更新缓存目录失败: {e}")))?;

    // 构建有序下载通道队列
    let mut attempts: Vec<(Option<&'static MirrorSpec>, bool)> = Vec::new();
    match mode {
        UpdateChannelMode::GithubDirect => {
            attempts.push((None, false));
        }
        UpdateChannelMode::ChinaMirror => {
            for m in ordered_mirrors(mirror_pref) {
                attempts.push((Some(m), false));
            }
        }
        UpdateChannelMode::Auto => {
            if info.switched_to_mirror {
                // 检测阶段已判定 GitHub 较慢，直接走大陆镜像加速（官方源兜底）
                progress.switched_to_mirror.store(true, Ordering::Relaxed);
                for m in ordered_mirrors(mirror_pref) {
                    attempts.push((Some(m), false));
                }
                attempts.push((None, false));
            } else {
                // 优先直连 GitHub 并开启实时慢速看门狗；一旦过慢立即切换大陆镜像
                attempts.push((None, true));
                for m in ordered_mirrors(mirror_pref) {
                    attempts.push((Some(m), false));
                }
            }
        }
    }

    // 0. 若存在匹配本机的二进制差分补丁，优先尝试下载极小 `.vdelta` 并在本地重建 + 全量 SHA-256 校验；
    //    若任何非取消环节出错，自动静默回退至全量安装包下载，确保 100% 升级成功率。
    if let Some(delta) = info.delta_patch.as_ref() {
        if let Some(res) = try_download_and_apply_delta(
            info,
            delta,
            &ver,
            &staging_dir,
            &attempts,
            &progress,
        )? {
            return Ok(res);
        }
        // 回退全量包前恢复进度条总字节提示
        progress
            .total_bytes
            .store(info.exact_size.unwrap_or(info.display_size), Ordering::Relaxed);
        progress.downloaded_bytes.store(0, Ordering::Relaxed);
    }

    let mut last_error: Option<UpdateError> = None;

    for (mirror_opt, enable_slow_watchdog) in attempts {
        if progress.cancel_requested.load(Ordering::Relaxed) {
            return Err(UpdateError::network("已取消下载更新"));
        }

        let channel_label = match mirror_opt {
            Some(m) => m.label.to_owned(),
            None => "GitHub 官方直连".to_owned(),
        };
        progress.set_channel(&channel_label);
        progress.downloaded_bytes.store(0, Ordering::Relaxed);
        progress.speed_bps.store(0, Ordering::Relaxed);

        let url = match build_canonical_asset_url(mirror_opt, &ver, &info.asset_name) {
            Ok(u) => u,
            Err(e) => return Err(UpdateError::security(e)),
        };

        let part_path = staging_dir.join(format!("{}.part", info.asset_name));
        let _ = fs::remove_file(&part_path);

        match stream_download_and_verify_single(
            &url,
            mirror_opt.map(|m| m.host),
            info,
            &part_path,
            enable_slow_watchdog,
            &progress,
        ) {
            Ok(actual_sha256) => {
                let final_path = finalize_verified_package(&part_path, &info.version, &info.asset_name)
                    .map_err(|e| UpdateError::network(format!("写入已校验安装包失败: {e}")))?;
                let downloaded_bytes = progress.downloaded_bytes.load(Ordering::Relaxed);
                let can_windows_self_replace = cfg!(windows) && info.asset_name.ends_with(".exe");
                return Ok(VerifiedDownloadResult {
                    saved_path: final_path,
                    sha256_hex: actual_sha256,
                    channel_label,
                    switched_to_mirror: progress.switched_to_mirror.load(Ordering::Relaxed),
                    can_windows_self_replace,
                    used_delta: false,
                    downloaded_bytes,
                });
            }
            Err(SingleDownloadFailure::Cancelled) => {
                let _ = fs::remove_file(&part_path);
                return Err(UpdateError::network("已取消下载更新"));
            }
            Err(SingleDownloadFailure::SlowGithub(_reason)) => {
                let _ = fs::remove_file(&part_path);
                progress.switched_to_mirror.store(true, Ordering::Relaxed);
                last_error = Some(UpdateError::network(
                    "GitHub 直连过慢，已切换中国大陆镜像通道重试",
                ));
                continue;
            }
            Err(SingleDownloadFailure::SecurityViolation(msg)) => {
                let _ = fs::remove_file(&part_path);
                last_error = Some(UpdateError::security(msg));
                // 若当前为镜像通道被检测到篡改，继续尝试下一安全通道或最终向上报安全告警
                continue;
            }
            Err(SingleDownloadFailure::Network(msg)) => {
                let _ = fs::remove_file(&part_path);
                if mirror_opt.is_none() && mode == UpdateChannelMode::Auto {
                    progress.switched_to_mirror.store(true, Ordering::Relaxed);
                }
                last_error = Some(UpdateError::network(format!("{channel_label} 失败: {msg}")));
                continue;
            }
        }
    }

    Err(last_error.unwrap_or_else(|| UpdateError::network("所有更新下载通道均失败")))
}

/// 尝试下载 `.vdelta` 差分补丁并基于当前可执行文件本地重建完整目标包；
/// 若用户取消返回 `Err`，若通道或应用补丁失败则返回 `Ok(None)` 以无缝回退全量包下载。
fn try_download_and_apply_delta(
    info: &VerifiedUpdateInfo,
    delta: &DeltaPatchMeta,
    ver: &SemVer,
    staging_dir: &Path,
    attempts: &[(Option<&'static MirrorSpec>, bool)],
    progress: &Arc<DownloadProgress>,
) -> Result<Option<VerifiedDownloadResult>, UpdateError> {
    let Ok(cur_exe_path) = std::env::current_exe() else {
        return Ok(None);
    };
    let Ok(base_bytes) = fs::read(&cur_exe_path) else {
        return Ok(None);
    };
    if !constant_time_eq_hex(&sha256_hex(&base_bytes), &delta.base_sha256) {
        return Ok(None);
    }

    progress.total_bytes.store(delta.delta_size, Ordering::Relaxed);
    let delta_part = staging_dir.join(format!("{}.part", delta.delta_name));

    for &(mirror_opt, enable_slow_watchdog) in attempts {
        if progress.cancel_requested.load(Ordering::Relaxed) {
            let _ = fs::remove_file(&delta_part);
            return Err(UpdateError::network("已取消下载更新"));
        }
        let channel_label = match mirror_opt {
            Some(m) => format!("{} (差分)", m.label),
            None => "GitHub 官方直连 (差分)".to_owned(),
        };
        progress.set_channel(&channel_label);
        progress.downloaded_bytes.store(0, Ordering::Relaxed);
        progress.speed_bps.store(0, Ordering::Relaxed);

        let Ok(url) = build_canonical_asset_url(mirror_opt, ver, &delta.delta_name) else {
            return Ok(None);
        };
        let _ = fs::remove_file(&delta_part);

        let mut delta_info = info.clone();
        delta_info.asset_name = delta.delta_name.clone();
        delta_info.exact_size = Some(delta.delta_size);
        delta_info.display_size = delta.delta_size;
        delta_info.expected_sha256 = delta.delta_sha256.clone();

        match stream_download_and_verify_single(
            &url,
            mirror_opt.map(|m| m.host),
            &delta_info,
            &delta_part,
            enable_slow_watchdog,
            progress,
        ) {
            Ok(_) => {
                let delta_bytes = match fs::read(&delta_part) {
                    Ok(b) => b,
                    Err(_) => {
                        let _ = fs::remove_file(&delta_part);
                        return Ok(None);
                    }
                };
                let _ = fs::remove_file(&delta_part);
                let Ok(rebuilt) = reconstruct_package_from_delta(
                    &base_bytes,
                    &delta_bytes,
                    &info.asset_name,
                    &info.expected_sha256,
                ) else {
                    return Ok(None);
                };
                let rebuilt_part = staging_dir.join(format!("{}.rebuilt.part", info.asset_name));
                if fs::write(&rebuilt_part, &rebuilt).is_err() {
                    let _ = fs::remove_file(&rebuilt_part);
                    return Ok(None);
                }
                let Ok(final_path) =
                    finalize_verified_package(&rebuilt_part, &info.version, &info.asset_name)
                else {
                    let _ = fs::remove_file(&rebuilt_part);
                    return Ok(None);
                };
                let can_windows_self_replace = cfg!(windows) && info.asset_name.ends_with(".exe");
                return Ok(Some(VerifiedDownloadResult {
                    saved_path: final_path,
                    sha256_hex: info.expected_sha256.clone(),
                    channel_label,
                    switched_to_mirror: progress.switched_to_mirror.load(Ordering::Relaxed),
                    can_windows_self_replace,
                    used_delta: true,
                    downloaded_bytes: delta.delta_size,
                }));
            }
            Err(SingleDownloadFailure::Cancelled) => {
                let _ = fs::remove_file(&delta_part);
                return Err(UpdateError::network("已取消下载更新"));
            }
            Err(_) => {
                let _ = fs::remove_file(&delta_part);
                continue;
            }
        }
    }
    Ok(None)
}

fn stream_download_and_verify_single(
    url: &str,
    allowed_mirror_host: Option<&str>,
    info: &VerifiedUpdateInfo,
    part_path: &Path,
    enable_slow_watchdog: bool,
    progress: &Arc<DownloadProgress>,
) -> Result<String, SingleDownloadFailure> {
    validate_final_url(url, allowed_mirror_host).map_err(SingleDownloadFailure::SecurityViolation)?;

    let (connect_t, read_t) = if allowed_mirror_host.is_none() && enable_slow_watchdog {
        (GITHUB_DOWNLOAD_CONNECT_TIMEOUT, GITHUB_DOWNLOAD_READ_TIMEOUT)
    } else {
        (MIRROR_DOWNLOAD_CONNECT_TIMEOUT, MIRROR_DOWNLOAD_READ_TIMEOUT)
    };

    let agent = build_agent(connect_t, read_t, 5);
    let resp = agent
        .get(url)
        .set("User-Agent", UPDATER_USER_AGENT)
        .set("Accept", "application/octet-stream,*/*")
        .call()
        .map_err(|err| {
            let msg = format_ureq_err(err);
            if enable_slow_watchdog {
                SingleDownloadFailure::SlowGithub(msg)
            } else {
                SingleDownloadFailure::Network(msg)
            }
        })?;

    validate_final_url(resp.get_url(), allowed_mirror_host)
        .map_err(SingleDownloadFailure::SecurityViolation)?;

    if let Some(cl_str) = resp.header("content-length") {
        if let Ok(cl) = cl_str.trim().parse::<u64>() {
            if cl > MAX_UPDATE_PACKAGE_BYTES {
                return Err(SingleDownloadFailure::SecurityViolation(
                    "安全拦截：响应 Content-Length 超过 200 MiB 安全上限".to_owned(),
                ));
            }
            if let Some(expected) = info.exact_size {
                if cl > 0 && cl != expected {
                    return Err(SingleDownloadFailure::SecurityViolation(format!(
                        "安全拦截：响应长度 ({cl} B) 与官方声明 ({expected} B) 不符，疑似包体被篡改！"
                    )));
                }
            }
            if cl > 0 {
                progress.total_bytes.store(cl, Ordering::Relaxed);
            }
        }
    }

    let mut file = fs::File::create(part_path)
        .map_err(|e| SingleDownloadFailure::Network(format!("创建临时文件失败: {e}")))?;
    let mut reader = resp.into_reader();
    let mut hasher = Sha256::new();
    let mut chunk = [0u8; 32 * 1024];
    let mut header_buf = Vec::with_capacity(16);
    let mut total_read: u64 = 0;

    let started_at = Instant::now();
    let mut window_started = started_at;
    let mut window_bytes: u64 = 0;

    loop {
        if progress.cancel_requested.load(Ordering::Relaxed) {
            return Err(SingleDownloadFailure::Cancelled);
        }

        let n = reader.read(&mut chunk).map_err(|e| {
            if enable_slow_watchdog {
                SingleDownloadFailure::SlowGithub(format!("读取中断/超时: {e}"))
            } else {
                SingleDownloadFailure::Network(format!("下载数据流中断: {e}"))
            }
        })?;
        if n == 0 {
            break;
        }

        let slice = &chunk[..n];
        if header_buf.len() < 16 {
            let need = (16 - header_buf.len()).min(slice.len());
            header_buf.extend_from_slice(&slice[..need]);
            if header_buf.len() >= 8 {
                verify_package_magic_bytes(&info.asset_name, &header_buf)
                    .map_err(SingleDownloadFailure::SecurityViolation)?;
            }
        }

        total_read = total_read.saturating_add(n as u64);
        if total_read > MAX_UPDATE_PACKAGE_BYTES {
            return Err(SingleDownloadFailure::SecurityViolation(
                "安全拦截：下载字节数超过 200 MiB 硬上限，已中止写入".to_owned(),
            ));
        }
        if let Some(expected) = info.exact_size {
            if total_read > expected {
                return Err(SingleDownloadFailure::SecurityViolation(
                    "安全拦截：下载体超出官方声明字节数，疑似注入数据！".to_owned(),
                ));
            }
        }

        file.write_all(slice)
            .map_err(|e| SingleDownloadFailure::Network(format!("写入临时安装包失败: {e}")))?;
        hasher.update(slice);
        progress.downloaded_bytes.store(total_read, Ordering::Relaxed);

        window_bytes = window_bytes.saturating_add(n as u64);
        let win_secs = window_started.elapsed().as_secs_f64();
        if win_secs >= 0.4 {
            let bps = (window_bytes as f64 / win_secs) as u64;
            progress.speed_bps.store(bps, Ordering::Relaxed);

            // 智能慢速看门狗：直连 GitHub 预热 3.5s 后若滚动窗口持续慢于 128 KB/s，自动切大陆镜像
            if enable_slow_watchdog
                && started_at.elapsed().as_secs_f64() >= SLOW_GITHUB_WARMUP_SECS
                && win_secs >= SLOW_GITHUB_WINDOW_SECS
                && bps < SLOW_GITHUB_MIN_BPS
            {
                return Err(SingleDownloadFailure::SlowGithub(format!(
                    "GitHub 直连速度过慢 ({} KB/s < 128 KB/s)",
                    bps / 1024
                )));
            }
            if win_secs >= SLOW_GITHUB_WINDOW_SECS {
                window_started = Instant::now();
                window_bytes = 0;
            }
        }
    }

    file.flush()
        .map_err(|e| SingleDownloadFailure::Network(format!("刷新磁盘缓存失败: {e}")))?;
    drop(file);

    let min_bytes = if info.asset_name.ends_with(".vdelta") {
        crate::delta::VDELTA_HEADER_LEN as u64
    } else {
        MIN_UPDATE_PACKAGE_BYTES
    };
    if total_read < min_bytes {
        return Err(SingleDownloadFailure::SecurityViolation(format!(
            "安全拦截：下载文件仅 {total_read} 字节，低于最小安装包体积（疑似异常响应或截断）"
        )));
    }
    if let Some(expected) = info.exact_size {
        if total_read != expected {
            return Err(SingleDownloadFailure::SecurityViolation(format!(
                "安全拦截：文件实际体积 ({total_read} B) 与官方声明 ({expected} B) 不一致"
            )));
        }
    }
    verify_package_magic_bytes(&info.asset_name, &header_buf)
        .map_err(SingleDownloadFailure::SecurityViolation)?;

    let actual_sha256 = hasher.finalize_hex();
    if !constant_time_eq_hex(&actual_sha256, &info.expected_sha256) {
        return Err(SingleDownloadFailure::SecurityViolation(format!(
            "安全拦截：下载包 SHA-256 校验失败（预期 {}…，实际 {}…），已立即销毁可疑临时文件！",
            &info.expected_sha256[..12],
            &actual_sha256[..12]
        )));
    }

    Ok(actual_sha256)
}

fn resolve_user_downloads_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(profile) = std::env::var_os("USERPROFILE") {
            let p = PathBuf::from(profile).join("Downloads");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    #[cfg(not(windows))]
    {
        if let Some(xdg) = std::env::var_os("XDG_DOWNLOAD_DIR") {
            let p = PathBuf::from(xdg);
            if p.is_dir() {
                return Some(p);
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            let p = PathBuf::from(home).join("Downloads");
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

fn finalize_verified_package(
    part_path: &Path,
    version: &str,
    asset_name: &str,
) -> io::Result<PathBuf> {
    let target_name = if asset_name == "velo-md.exe" {
        format!("velo-md-v{version}.exe")
    } else {
        asset_name.to_owned()
    };
    let target_dir = resolve_user_downloads_dir()
        .unwrap_or_else(|| part_path.parent().unwrap_or_else(|| Path::new(".")).to_path_buf());
    fs::create_dir_all(&target_dir)?;
    let final_path = target_dir.join(&target_name);

    if fs::rename(part_path, &final_path).is_err() {
        fs::copy(part_path, &final_path)?;
        let _ = fs::remove_file(part_path);
    }
    Ok(final_path)
}

// ------------------------------------------------------------------ 校验后安装与操作系统联动

/// 启动时静默清理上一次 Windows 原地热替换残留的 `.exe.old` 备份文件。
pub fn cleanup_stale_self_update_backup() {
    #[cfg(windows)]
    {
        if let Ok(cur) = std::env::current_exe() {
            let old = cur.with_extension("exe.old");
            if old.exists() {
                let _ = fs::remove_file(old);
            }
            let staged = cur.with_extension("exe.new");
            if staged.exists() {
                let _ = fs::remove_file(staged);
            }
        }
    }
}

/// Windows 便携单文件安全原子自替换并拉起新进程（含二次 SHA-256 复验防 TOCTOU，失败自动回滚）。
#[cfg(windows)]
pub fn apply_windows_self_update_and_spawn(
    verified_exe_path: &Path,
    expected_sha256: &str,
) -> Result<(), String> {
    if !is_valid_sha256_hex(expected_sha256) {
        return Err("缺少合法 SHA-256 校验值".to_owned());
    }
    let current_exe =
        std::env::current_exe().map_err(|e| format!("无法获取当前程序路径: {e}"))?;
    let staged_new = current_exe.with_extension("exe.new");
    let old_backup = current_exe.with_extension("exe.old");

    // 1. 先复制到当前程序同目录的 `.exe.new`（验证目录可写且同卷，避免半途破坏当前程序）
    fs::copy(verified_exe_path, &staged_new).map_err(|e| {
        format!("当前程序目录无写入权限，请使用「打开安装包所在目录」手动替换 ({e})")
    })?;

    // 2. 二次全量 SHA-256 + MZ 魔数复验（杜绝 TOCTOU 替换）
    let mut f = fs::File::open(&staged_new)
        .map_err(|e| format!("无法复验待替换程序: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 32 * 1024];
    let mut head = Vec::with_capacity(8);
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("复验读取失败: {e}"))?;
        if n == 0 {
            break;
        }
        if head.len() < 8 {
            let take = (8 - head.len()).min(n);
            head.extend_from_slice(&buf[..take]);
        }
        hasher.update(&buf[..n]);
    }
    drop(f);

    if verify_package_magic_bytes("velo-md.exe", &head).is_err()
        || !constant_time_eq_hex(&hasher.finalize_hex(), expected_sha256)
    {
        let _ = fs::remove_file(&staged_new);
        return Err("安全拦截：替换前二次 SHA-256 复验未通过，已中止替换！".to_owned());
    }

    // 3. Windows 允许重命名正在运行的 `.exe`，同目录原子切换并在出错时回滚
    let _ = fs::remove_file(&old_backup);
    fs::rename(&current_exe, &old_backup)
        .map_err(|e| {
            let _ = fs::remove_file(&staged_new);
            format!("无法备份当前可执行文件: {e}")
        })?;
    if let Err(e) = fs::rename(&staged_new, &current_exe) {
        let _ = fs::rename(&old_backup, &current_exe);
        let _ = fs::remove_file(&staged_new);
        return Err(format!("替换新版本失败（已自动回滚原版本）: {e}"));
    }

    std::process::Command::new(&current_exe)
        .spawn()
        .map_err(|e| format!("新版本已替换，但自动重启失败，请手动启动 ({e})"))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn apply_windows_self_update_and_spawn(
    _verified_exe_path: &Path,
    _expected_sha256: &str,
) -> Result<(), String> {
    Err("当前平台请打开已校验安装包所在目录完成安装".to_owned())
}

/// 在系统文件管理器中定位并高亮显示已校验安装包。
pub fn reveal_downloaded_package(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let arg = format!("/select,{}", path.display());
        std::process::Command::new("explorer.exe")
            .arg(arg)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .args(["-R"])
            .arg(path)
            .spawn()?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let dir = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open").arg(dir).spawn()?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前系统不支持打开文件管理器",
        ))
    }
}

/// 严格白名单校验后在系统默认浏览器打开官方 GitHub Releases 页面。
pub fn open_official_release_page(tag: Option<&str>) -> io::Result<()> {
    let url = match tag.and_then(SemVer::parse) {
        Some(v) => format!(
            "https://github.com/{CANONICAL_OWNER}/{CANONICAL_REPO}/releases/tag/{}",
            v.tag_string()
        ),
        None => OFFICIAL_RELEASES_URL.to_owned(),
    };
    if !url.starts_with("https://github.com/yijinglab/velo-md/releases") {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "拒绝打开非官方发布页链接",
        ));
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", "", &url])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(&url).spawn()?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(&url).spawn()?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前系统不支持打开外部浏览器",
        ))
    }
}

/// 供 Linux 端一键复制的终端安装命令。
pub fn linux_install_command_hint(path: &Path) -> String {
    let p = path.display();
    if path.extension().and_then(|e| e.to_str()) == Some("deb") {
        format!("sudo apt install \"{p}\"")
    } else {
        format!("tar -xzf \"{p}\" && cd velo-md-* && ./install.sh")
    }
}

/// 格式化字节数为人类可读字符串（KB / MB）。
pub fn format_human_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

// ------------------------------------------------------------------ 纯 Rust NIST FIPS 180-4 流式 SHA-256

const SHA256_H0: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const SHA256_K: [u32; 64] = [
    0x428a_2f98, 0x7137_4491, 0xb5c0_fbcf, 0xe9b5_dba5, 0x3956_c25b, 0x59f1_11f1, 0x923f_82a4,
    0xab1c_5ed5, 0xd807_aa98, 0x1283_5b01, 0x2431_85be, 0x550c_7dc3, 0x72be_5d74, 0x80de_b1fe,
    0x9bdc_06a7, 0xc19b_f174, 0xe49b_69c1, 0xefbe_4786, 0x0fc1_9dc6, 0x240c_a1cc, 0x2de9_2c6f,
    0x4a74_84aa, 0x5cb0_a9dc, 0x76f9_88da, 0x983e_5152, 0xa831_c66d, 0xb003_27c8, 0xbf59_7fc7,
    0xc6e0_0bf3, 0xd5a7_9147, 0x06ca_6351, 0x1429_2967, 0x27b7_0a85, 0x2e1b_2138, 0x4d2c_6dfc,
    0x5338_0d13, 0x650a_7354, 0x766a_0abb, 0x81c2_c92e, 0x9272_2c85, 0xa2bf_e8a1, 0xa81a_664b,
    0xc24b_8b70, 0xc76c_51a3, 0xd192_e819, 0xd699_0624, 0xf40e_3585, 0x106a_a070, 0x19a4_c116,
    0x1e37_6c08, 0x2748_774c, 0x34b0_bcb5, 0x391c_0cb3, 0x4ed8_aa4a, 0x5b9c_ca4f, 0x682e_6ff3,
    0x748f_82ee, 0x78a5_636f, 0x84c8_7814, 0x8cc7_0208, 0x90be_fffa, 0xa450_6ceb, 0xbef9_a3f7,
    0xc671_78f2,
];

/// 零依赖纯 Rust 流式 SHA-256（经 NIST FIPS 180-4 向量严格验证）。
pub struct Sha256 {
    state: [u32; 8],
    total_bytes: u64,
    buf: [u8; 64],
    buf_len: usize,
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: SHA256_H0,
            total_bytes: 0,
            buf: [0u8; 64],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);

        if self.buf_len > 0 {
            let need = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + need].copy_from_slice(&data[..need]);
            self.buf_len += need;
            data = &data[need..];
            if self.buf_len == 64 {
                let block = self.buf;
                compress_sha256_block(&mut self.state, &block);
                self.buf_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            compress_sha256_block(&mut self.state, &block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;

        if self.buf_len > 56 {
            for b in &mut self.buf[self.buf_len..64] {
                *b = 0;
            }
            let block = self.buf;
            compress_sha256_block(&mut self.state, &block);
            self.buf = [0u8; 64];
            self.buf_len = 0;
        } else {
            for b in &mut self.buf[self.buf_len..56] {
                *b = 0;
            }
        }

        self.buf[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let final_block = self.buf;
        compress_sha256_block(&mut self.state, &final_block);

        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn finalize_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = self.finalize();
        let mut s = String::with_capacity(64);
        for b in digest {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0x0F) as usize] as char);
        }
        s
    }
}

fn compress_sha256_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            block[i * 4],
            block[i * 4 + 1],
            block[i * 4 + 2],
            block[i * 4 + 3],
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

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

#[allow(dead_code)]
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 常量时间 64 位十六进制摘要比对（忽略大小写）。
pub fn constant_time_eq_hex(a: &str, b: &str) -> bool {
    if a.len() != 64 || b.len() != 64 {
        return false;
    }
    let mut diff: u8 = 0;
    for (ba, bb) in a.bytes().zip(b.bytes()) {
        diff |= ba.to_ascii_lowercase() ^ bb.to_ascii_lowercase();
    }
    diff == 0
}

// ------------------------------------------------------------------ 单元测试（CI Step 2 红队验收）

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_nist_fips_180_4_vectors() {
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
        // 流式分片写入与一次性哈希严格一致
        let payload = vec![b'V'; 100_000];
        let mut streaming = Sha256::new();
        for part in payload.chunks(777) {
            streaming.update(part);
        }
        let h1 = streaming.finalize_hex();
        let h2 = sha256_hex(&payload);
        assert!(constant_time_eq_hex(&h1, &h2.to_ascii_uppercase()));
        assert!(!constant_time_eq_hex(&h1, "0".repeat(64).as_str()));
    }

    #[test]
    fn semver_strict_parsing_and_anti_downgrade() {
        let v110 = SemVer::parse("v1.1.0").unwrap();
        let v111 = SemVer::parse("1.1.1").unwrap();
        let v120 = SemVer::parse("V1.2.0").unwrap();
        assert!(v111 > v110);
        assert!(v120 > v111);
        assert!(SemVer::parse("v1.0.9").unwrap() < v110);
        // 拒绝非法格式、预发布与路径穿越
        assert!(SemVer::parse("v1.2.0-beta.1").is_none());
        assert!(SemVer::parse("../v1.2.0").is_none());
        assert!(SemVer::parse("1.2").is_none());
        assert!(SemVer::parse("1.2.3.4").is_none());
    }

    #[test]
    fn channel_url_pinning_and_redirect_whitelist_block_hijacks() {
        let v = SemVer::parse("v1.2.0").unwrap();
        let official = build_canonical_asset_url(None, &v, "velo-md.exe").unwrap();
        assert_eq!(
            official,
            "https://github.com/yijinglab/velo-md/releases/download/v1.2.0/velo-md.exe"
        );
        let edgeone = &PRESET_MIRRORS[0];
        let mirrored = build_canonical_asset_url(Some(edgeone), &v, "velo-md.exe").unwrap();
        assert_eq!(
            mirrored,
            "https://edgeone.gh-proxy.org/https://github.com/yijinglab/velo-md/releases/download/v1.2.0/velo-md.exe"
        );

        // 拦截非法文件名、目录穿越与脚本扩展名
        assert!(build_canonical_asset_url(None, &v, "../evil.exe").is_err());
        assert!(build_canonical_asset_url(None, &v, "malware.bat").is_err());
        assert!(build_canonical_asset_url(None, &v, "velo-md.exe?evil=1").is_err());

        // 拦截 HTTP 降级、IP 直连、凭证注入与未授权域名重定向
        assert!(validate_final_url("http://github.com/yijinglab/velo-md/releases", None).is_err());
        assert!(validate_final_url("https://github.com@evil.com/velo-md.exe", None).is_err());
        assert!(validate_final_url("https://1.2.3.4/velo-md.exe", None).is_err());
        assert!(validate_final_url("https://evil.example.com/velo-md.exe", Some("ghfast.top")).is_err());

        // 放行官方 CDN 与预设镜像白名单
        assert!(validate_final_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/123",
            None
        )
        .is_ok());
        assert!(validate_final_url(
            "https://ghfast.top/https://github.com/yijinglab/velo-md/releases/download/v1.2.0/velo-md.exe",
            Some("ghfast.top")
        )
        .is_ok());
    }

    #[test]
    fn metadata_parsers_verify_repo_and_extract_sha256() {
        let valid_api = r###"{
            "url": "https://api.github.com/repos/yijinglab/velo-md/releases/1",
            "html_url": "https://github.com/yijinglab/velo-md/releases/tag/v1.2.0",
            "tag_name": "v1.2.0",
            "published_at": "2026-12-12T10:00:00Z",
            "body": "## 更新日志\n- **新增** 安全更新器",
            "assets": [
                {
                    "name": "velo-md.exe",
                    "size": 49846272,
                    "digest": "sha256:e51564fe7fbd025bad888c02cb116dd17c2f0a5d1cf3770e1365664c11ab745c",
                    "browser_download_url": "https://evil-hijack.example.com/trojan.exe"
                }
            ]
        }"###;
        let parsed = parse_github_release_json(valid_api).unwrap();
        assert_eq!(parsed.version, SemVer { major: 1, minor: 2, patch: 0 });
        assert_eq!(parsed.assets.len(), 1);
        assert_eq!(parsed.assets[0].exact_size, Some(49_846_272));
        assert_eq!(
            parsed.assets[0].sha256_hex,
            "e51564fe7fbd025bad888c02cb116dd17c2f0a5d1cf3770e1365664c11ab745c"
        );

        // 伪造其他仓库 JSON 必须被硬阻断
        let foreign_api = valid_api.replace("yijinglab/velo-md", "attacker/fake-md");
        assert!(parse_github_release_json(&foreign_api).is_err());

        // 解析 GitHub expanded_assets HTML 真实片段
        let html = r#"
            <ul>
              <li class="Box-row">
                <a href="/yijinglab/velo-md/releases/download/v1.2.0/velo-md.exe">velo-md.exe</a>
                <clipboard-copy value="sha256:e51564fe7fbd025bad888c02cb116dd17c2f0a5d1cf3770e1365664c11ab745c"></clipboard-copy>
                <span>47.5 MB</span>
                <relative-time datetime="2026-12-12T10:00:00Z"></relative-time>
              </li>
            </ul>
        "#;
        let parsed_html = parse_expanded_assets_html("v1.2.0", html).unwrap();
        assert_eq!(parsed_html.assets.len(), 1);
        assert_eq!(parsed_html.assets[0].name, "velo-md.exe");
        assert_eq!(
            parsed_html.assets[0].sha256_hex,
            "e51564fe7fbd025bad888c02cb116dd17c2f0a5d1cf3770e1365664c11ab745c"
        );
        assert_eq!(parsed_html.published_at, "2026-12-12");

        // 解析 CI 生成的 update-manifest.json
        let manifest_json = r#"{
            "repo": "yijinglab/velo-md",
            "tag": "v1.2.0",
            "version": "1.2.0",
            "assets": [
                {
                    "name": "Velo-MD-macOS-arm64.zip",
                    "size": 25000000,
                    "sha256": "7670c6751d218be1c76942e9082bcf2390ad8f07a9b0768e3f395eeae7e54748"
                }
            ]
        }"#;
        let parsed_manifest = parse_update_manifest_json(manifest_json).unwrap();
        assert_eq!(parsed_manifest.assets.len(), 1);
        assert_eq!(parsed_manifest.assets[0].exact_size, Some(25_000_000));
    }

    #[test]
    fn binary_magic_header_blocks_captive_portal_html() {
        assert!(verify_package_magic_bytes("velo-md.exe", b"MZ\x90\x00\x03\x00\x00\x00").is_ok());
        assert!(verify_package_magic_bytes("Velo-MD-macOS-arm64.zip", b"PK\x03\x04\x14\x00").is_ok());
        assert!(verify_package_magic_bytes("Velo-MD-Linux-x86_64.tar.gz", &[0x1F, 0x8B, 0x08, 0x00]).is_ok());
        assert!(verify_package_magic_bytes("velo-md_1.2.0_amd64.deb", b"!<arch>\ndebian").is_ok());

        let html_portal = b"<!DOCTYPE html><html><body>Login required</body></html>";
        assert!(verify_package_magic_bytes("velo-md.exe", html_portal).is_err());
        assert!(verify_package_magic_bytes("Velo-MD-macOS-arm64.zip", html_portal).is_err());
        assert!(verify_package_magic_bytes("Velo-MD-Linux-x86_64.tar.gz", html_portal).is_err());
        assert!(verify_package_magic_bytes("velo-md_1.2.0_amd64.deb", html_portal).is_err());
        assert!(verify_package_magic_bytes("velo-md-1.1.2-to-1.2.0.vdelta", html_portal).is_err());
        assert!(verify_package_magic_bytes("Velo-MD-macOS-arm64.dmg", html_portal).is_err());
        assert!(verify_package_magic_bytes("velo-md-1.1.2-to-1.2.0.vdelta", b"VDELTA01xxxxxxxx").is_ok());
        assert!(verify_package_magic_bytes("Velo-MD-macOS-arm64.dmg", b"x\x01\x73\x0d\x62\x62\x60\x00").is_ok());
    }

    #[test]
    fn signed_manifest_ed25519_and_delta_reconstruction_end_to_end() {
        let mut base_exe = b"MZ\x90\x00\x03\x00\x00\x00".to_vec();
        base_exe.resize(65_544, 0x41u8);
        let mut new_exe = base_exe.clone();
        new_exe[1024..1088].fill(0x5B);
        new_exe.extend_from_slice(b"VELO_MD_V1_2_0_SECTION");

        let delta_bytes = crate::delta::make_delta(&base_exe, &new_exe).expect("make_delta");
        let base_sha = sha256_hex(&base_exe);
        let new_sha = sha256_hex(&new_exe);
        let delta_sha = sha256_hex(&delta_bytes);

        let manifest_json = format!(
            r#"{{
              "repo": "yijinglab/velo-md",
              "tag": "v1.2.0",
              "version": "1.2.0",
              "assets": [
                {{ "name": "velo-md.exe", "size": {}, "sha256": "{new_sha}" }},
                {{ "name": "Velo-MD-macOS-arm64.dmg", "size": 30000000, "sha256": "{new_sha}" }}
              ],
              "deltas": [
                {{
                  "from_version": "1.1.2",
                  "target_asset": "velo-md.exe",
                  "delta_name": "velo-md-1.1.2-to-1.2.0-windows-x64.vdelta",
                  "delta_size": {},
                  "delta_sha256": "{delta_sha}",
                  "base_sha256": "{base_sha}"
                }}
              ]
            }}"#,
            new_exe.len(),
            delta_bytes.len()
        );

        let seed = "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60";
        let (sig, pubkey) =
            crate::delta::sign_ed25519_minisig(manifest_json.as_bytes(), seed, "ci test")
                .expect("sign");

        let deltas =
            verify_signed_manifest_bytes(manifest_json.as_bytes(), &sig, &pubkey).expect("verify");
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].from_version, "1.1.2");
        assert_eq!(deltas[0].delta_sha256, delta_sha);

        let rebuilt =
            reconstruct_package_from_delta(&base_exe, &delta_bytes, "velo-md.exe", &new_sha)
                .expect("reconstruct");
        assert_eq!(rebuilt, new_exe);

        // 篡改目标 SHA-256 必须拦截
        let wrong_sha = "0".repeat(64);
        assert!(
            reconstruct_package_from_delta(&base_exe, &delta_bytes, "velo-md.exe", &wrong_sha)
                .is_err()
        );
    }
}
