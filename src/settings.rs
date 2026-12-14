//! 全局应用设置：排版（字体/字号/字重/行间距/段间距）、自定义临时目录与图床配置持久化。
//!
//! 零额外序列化依赖：内置标准 RFC 8259 JSON 序列化与递归下降解析器，支持原子写回
//! `%APPDATA%\Velo-MD\settings.json`（Windows）/ `~/Library/Application Support/Velo-MD/settings.json`（macOS）/
//! `$XDG_CONFIG_HOME/velo-md/settings.json`（Linux），并同步全局线程安全临时目录供后台图片/导出引擎读取。

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::OnceLock;

use parking_lot::RwLock;

/// 默认正文字号（px）。
pub const DEFAULT_FONT_SIZE: f32 = 14.5;
/// 默认正文字重。
pub const DEFAULT_FONT_WEIGHT: u16 = 400;
/// 默认行高倍数（14.5 * 1.55 ≈ 22.5px）。
pub const DEFAULT_LINE_HEIGHT_SCALE: f32 = 1.55;
/// 默认段间距（px）。
pub const DEFAULT_PARAGRAPH_GAP: f32 = 6.0;

/// 排版度量快照（Copy，供行高估算与富文本渲染共享，确保测量与排版 1:1 对齐）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypographyMetrics {
    pub font_size: f32,
    pub font_weight: u16,
    pub line_height_scale: f32,
    pub paragraph_gap: f32,
}

impl Default for TypographyMetrics {
    fn default() -> Self {
        Self {
            font_size: DEFAULT_FONT_SIZE,
            font_weight: DEFAULT_FONT_WEIGHT,
            line_height_scale: DEFAULT_LINE_HEIGHT_SCALE,
            paragraph_gap: DEFAULT_PARAGRAPH_GAP,
        }
    }
}

impl TypographyMetrics {
    /// 是否完全处于默认参数（用于零回归快路径，保持既有单测与 50MB 基准估算完全一致）。
    #[inline]
    pub fn is_default(&self) -> bool {
        (self.font_size - DEFAULT_FONT_SIZE).abs() < 0.01
            && self.font_weight == DEFAULT_FONT_WEIGHT
            && (self.line_height_scale - DEFAULT_LINE_HEIGHT_SCALE).abs() < 0.005
            && (self.paragraph_gap - DEFAULT_PARAGRAPH_GAP).abs() < 0.01
    }

    /// 相对默认字号（14.5px）的缩放比例。
    #[inline]
    pub fn scale(&self) -> f32 {
        self.font_size / DEFAULT_FONT_SIZE
    }

    /// 正文字号（px）。
    #[inline]
    pub fn body_size(&self) -> f32 {
        self.font_size
    }

    /// 正文行高（px）。
    #[inline]
    pub fn body_line_h(&self) -> f32 {
        if self.is_default() {
            22.5
        } else {
            (self.font_size * self.line_height_scale).max(self.font_size + 3.0)
        }
    }

    /// H1~H6 标题的 `(字号, 行高)`。
    pub fn heading_metrics(&self, level: u8) -> (f32, f32) {
        if self.is_default() {
            return match level {
                1 => (23.0, 31.0),
                2 => (19.0, 26.0),
                3 => (16.5, 23.0),
                4 => (14.5, 21.0),
                5 => (13.5, 20.0),
                _ => (12.5, 19.0),
            };
        }
        let base = match level {
            1 => 23.0,
            2 => 19.0,
            3 => 16.5,
            4 => 14.5,
            5 => 13.5,
            _ => 12.5,
        };
        let size = (base * self.scale()).clamp(11.0, 44.0);
        let line_h = (size * (self.line_height_scale * 0.90).max(1.22)).max(size + 4.0);
        (size, line_h)
    }

    /// 列表项 `(字号, 行高)`。
    pub fn list_metrics(&self) -> (f32, f32) {
        if self.is_default() {
            return (14.0, 22.0);
        }
        let size = (self.font_size - 0.5).max(10.5);
        let line_h = (size * self.line_height_scale).max(size + 3.0);
        (size, line_h)
    }

    /// 引用块 `(字号, 行高)`。
    pub fn quote_metrics(&self) -> (f32, f32) {
        if self.is_default() {
            return (13.5, 21.5);
        }
        let size = (self.font_size - 1.0).max(10.5);
        let line_h = (size * (self.line_height_scale * 1.02)).max(size + 3.0);
        (size, line_h)
    }

    /// 表格单元格 `(字号, 行高)`。
    pub fn table_metrics(&self) -> (f32, f32) {
        if self.is_default() {
            return (12.5, 18.5);
        }
        let size = (self.font_size - 2.0).clamp(11.0, 20.0);
        let line_h = (size * (self.line_height_scale * 0.94).max(1.25)).max(size + 3.0);
        (size, line_h)
    }
}

/// 将任意字重值规整到支持的五档字重（300 / 400 / 500 / 600 / 700）。
pub fn normalize_font_weight(w: u16) -> u16 {
    if w <= 350 {
        300
    } else if w <= 450 {
        400
    } else if w <= 550 {
        500
    } else if w <= 650 {
        600
    } else {
        700
    }
}

/// 粘贴 / 拖入图片时的图床目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ImageBedProvider {
    #[default]
    Local,
    Github,
    TencentCos,
    AliyunOss,
    CustomWeb,
}

impl ImageBedProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Github => "github",
            Self::TencentCos => "tencent_cos",
            Self::AliyunOss => "aliyun_oss",
            Self::CustomWeb => "custom_web",
        }
    }

    pub fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "github" => Self::Github,
            "tencent_cos" | "tencent" | "cos" => Self::TencentCos,
            "aliyun_oss" | "aliyun_cos" | "aliyun" | "oss" => Self::AliyunOss,
            "custom_web" | "custom" | "web" | "web_uploader" => Self::CustomWeb,
            _ => Self::Local,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Local => "仅本地保存",
            Self::Github => "GitHub 图床",
            Self::TencentCos => "腾讯云 COS",
            Self::AliyunOss => "阿里云 OSS (COS)",
            Self::CustomWeb => "自定义 Web",
        }
    }
}

/// GitHub 图床配置（Contents REST API）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubBedConfig {
    pub owner: String,
    pub repo: String,
    pub branch: String,
    pub token: String,
    pub path_prefix: String,
    pub custom_domain: String,
}

impl Default for GithubBedConfig {
    fn default() -> Self {
        Self {
            owner: String::new(),
            repo: String::new(),
            branch: "main".to_owned(),
            token: String::new(),
            path_prefix: "images".to_owned(),
            custom_domain: String::new(),
        }
    }
}

/// 腾讯云 COS 对象存储图床配置（XML API V5 签名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TencentCosConfig {
    pub secret_id: String,
    pub secret_key: String,
    pub bucket: String,
    pub region: String,
    pub path_prefix: String,
    pub custom_domain: String,
    /// 可选网址后缀（如数据万象 `?imageMogr2/format/webp` 或样式 `!watermark`，仅拼接到外链末尾）。
    pub url_suffix: String,
}

impl Default for TencentCosConfig {
    fn default() -> Self {
        Self {
            secret_id: String::new(),
            secret_key: String::new(),
            bucket: String::new(),
            region: String::new(),
            path_prefix: "images".to_owned(),
            custom_domain: String::new(),
            url_suffix: String::new(),
        }
    }
}

/// 阿里云 OSS (COS) 对象存储图床配置（OSS V1 Header 签名）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AliyunOssConfig {
    pub access_key_id: String,
    pub access_key_secret: String,
    pub bucket: String,
    pub endpoint: String,
    pub path_prefix: String,
    pub custom_domain: String,
    /// 可选网址后缀（如图片处理 `?x-oss-process=image/format,webp` 或样式 `!watermark`，仅拼接到外链末尾）。
    pub url_suffix: String,
}

impl Default for AliyunOssConfig {
    fn default() -> Self {
        Self {
            access_key_id: String::new(),
            access_key_secret: String::new(),
            bucket: String::new(),
            endpoint: String::new(),
            path_prefix: "images".to_owned(),
            custom_domain: String::new(),
            url_suffix: String::new(),
        }
    }
}

/// 自定义 Web 图床配置（兼容 PicGo web-uploader / LskyPro / Chevereto / EasyImages / 自定义 API）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomWebBedConfig {
    /// 必填：HTTP(S) POST 上传 API 地址。
    pub api_url: String,
    /// 必填：表单文件字段名（如 `file`、`image`、`source`、`smfile`），默认 `file`。
    pub post_param: String,
    /// 可选：从响应 JSON 提取外链的路径（如 `data.links.url`、`image.url`、`0.src`）。
    pub json_path: String,
    /// 可选：自定义请求头（支持 JSON 对象 `{"Authorization":"Bearer ..."}` 或 `Key: Value; ...`）。
    pub custom_headers: String,
    /// 可选：自定义请求体（JSON 附加表单字段，或含 `{base64}`/`{filename}` 模板的 Raw/JSON Body）。
    pub custom_body: String,
}

impl Default for CustomWebBedConfig {
    fn default() -> Self {
        Self {
            api_url: String::new(),
            post_param: "file".to_owned(),
            json_path: String::new(),
            custom_headers: String::new(),
            custom_body: String::new(),
        }
    }
}

/// 软件更新通道策略（严格限定在预设 HTTPS 官方源与大陆加速镜像白名单内）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateChannelMode {
    /// 智能自动（推荐）：优先探测 GitHub 官方源，超时或下载过慢自动切换中国大陆镜像加速通道。
    #[default]
    Auto,
    /// 仅使用 GitHub 官方直连通道（`api.github.com` / `github.com`）。
    GithubDirect,
    /// 优先使用中国大陆镜像加速通道（强制配合官方源或双独立源 SHA-256 交叉核验防劫持）。
    ChinaMirror,
}

impl UpdateChannelMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::GithubDirect => "github",
            Self::ChinaMirror => "china_mirror",
        }
    }

    pub fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "github" | "github_direct" | "official" => Self::GithubDirect,
            "china_mirror" | "mirror" | "cn" | "china" => Self::ChinaMirror,
            _ => Self::Auto,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Auto => "智能自动",
            Self::GithubDirect => "GitHub 官方",
            Self::ChinaMirror => "中国大陆镜像",
        }
    }
}

/// 预设中国大陆镜像加速节点（硬编码白名单 HTTPS 节点，杜绝任意 URL 注入劫持）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChinaMirrorId {
    /// 自动优选：按顺序在多独立大陆加速节点间自动测速与故障转移。
    #[default]
    AutoFastest,
    /// 腾讯云 EdgeOne 加速节点（`edgeone.gh-proxy.org`）。
    EdgeOne,
    /// GHFast 独立加速源（`ghfast.top`）。
    GhFast,
    /// GH-Proxy 亚洲主干节点（`gh-proxy.com`）。
    GhProxy,
}

impl ChinaMirrorId {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AutoFastest => "auto_fastest",
            Self::EdgeOne => "edgeone",
            Self::GhFast => "ghfast",
            Self::GhProxy => "ghproxy",
        }
    }

    pub fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "edgeone" => Self::EdgeOne,
            "ghfast" => Self::GhFast,
            "ghproxy" | "gh-proxy" => Self::GhProxy,
            _ => Self::AutoFastest,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::AutoFastest => "自动优选",
            Self::EdgeOne => "EdgeOne 专线",
            Self::GhFast => "GHFast 独立源",
            Self::GhProxy => "GH-Proxy 主干",
        }
    }
}

/// 界面显示语言（轻量零依赖双语国际化：简体中文 / English）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiLang {
    #[default]
    ZhCn,
    EnUs,
}

impl UiLang {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::EnUs => "en-US",
        }
    }

    pub fn from_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "en" | "en-us" | "en_us" | "english" => Self::EnUs,
            _ => Self::ZhCn,
        }
    }

    pub fn short_code(&self) -> &'static str {
        match self {
            Self::ZhCn => "中文",
            Self::EnUs => "EN",
        }
    }

    pub fn native_name(&self) -> &'static str {
        match self {
            Self::ZhCn => "简体中文",
            Self::EnUs => "English",
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::ZhCn => Self::EnUs,
            Self::EnUs => Self::ZhCn,
        }
    }
}

/// Velo-MD 完整持久化设置。
#[derive(Debug, Clone, PartialEq)]
pub struct AppSettings {
    /// 界面显示语言（`zh-CN` / `en-US`）。
    pub language: UiLang,
    /// 全局界面主题：true 为暗黑极客，false 为暖白纸感。
    pub dark_mode: bool,
    /// 自定义正文字体族名称；空串表示跟随操作系统默认 UI 字体。
    pub font_family: String,
    /// 正文字号（11.0 ~ 26.0 px，默认 14.5）。
    pub font_size: f32,
    /// 正文字重（300 / 400 / 500 / 600 / 700，默认 400）。
    pub font_weight: u16,
    /// 行间距倍数（1.15 ~ 2.40，默认 1.55）。
    pub line_height_scale: f32,
    /// 段落间距（0.0 ~ 32.0 px，默认 6.0）。
    pub paragraph_gap: f32,
    /// 自定义临时 / 缓存目录；空串表示使用系统默认临时目录。
    pub custom_temp_dir: String,
    /// 粘贴 / 拖入图片时的生效图床。
    pub image_bed_provider: ImageBedProvider,
    pub github: GithubBedConfig,
    pub tencent_cos: TencentCosConfig,
    pub aliyun_oss: AliyunOssConfig,
    pub custom_web: CustomWebBedConfig,
    /// 启动时后台自动检测更新并提示（默认开启；离线或无更新静默不打扰）。
    pub auto_check_updates: bool,
    /// 软件更新通道策略（智能自动 / GitHub 官方 / 中国大陆镜像）。
    pub update_channel: UpdateChannelMode,
    /// 预设中国大陆镜像加速节点偏好。
    pub update_mirror: ChinaMirrorId,
    /// 用户点击「忽略此版本」后记录的版本号（如 `1.2.0`），启动自动提示跳过该版。
    pub skipped_update_version: String,
    /// 防抖自动保存（仅对已落盘且 `<= 8 MiB`、无外部冲突的文档生效）。
    pub auto_save_enabled: bool,
    /// 自动保存防抖延迟（毫秒，范围 500..=30000，默认 1500）。
    pub auto_save_delay_ms: u32,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: UiLang::ZhCn,
            dark_mode: true,
            font_family: String::new(),
            font_size: DEFAULT_FONT_SIZE,
            font_weight: DEFAULT_FONT_WEIGHT,
            line_height_scale: DEFAULT_LINE_HEIGHT_SCALE,
            paragraph_gap: DEFAULT_PARAGRAPH_GAP,
            custom_temp_dir: String::new(),
            image_bed_provider: ImageBedProvider::Local,
            github: GithubBedConfig::default(),
            tencent_cos: TencentCosConfig::default(),
            aliyun_oss: AliyunOssConfig::default(),
            custom_web: CustomWebBedConfig::default(),
            auto_check_updates: true,
            update_channel: UpdateChannelMode::Auto,
            update_mirror: ChinaMirrorId::AutoFastest,
            skipped_update_version: String::new(),
            auto_save_enabled: true,
            auto_save_delay_ms: 1500,
        }
    }
}

impl AppSettings {
    /// 提取排版度量快照。
    #[inline]
    pub fn typography_metrics(&self) -> TypographyMetrics {
        TypographyMetrics {
            font_size: self.font_size.clamp(11.0, 26.0),
            font_weight: normalize_font_weight(self.font_weight),
            line_height_scale: self.line_height_scale.clamp(1.15, 2.40),
            paragraph_gap: self.paragraph_gap.clamp(0.0, 32.0),
        }
    }

    /// 规整数值范围并修剪字段首尾空白。
    pub fn sanitize(&mut self) {
        if !self.font_size.is_finite() {
            self.font_size = DEFAULT_FONT_SIZE;
        }
        self.font_size = (self.font_size.clamp(11.0, 26.0) * 2.0).round() / 2.0;
        self.font_weight = normalize_font_weight(self.font_weight);
        if !self.line_height_scale.is_finite() {
            self.line_height_scale = DEFAULT_LINE_HEIGHT_SCALE;
        }
        self.line_height_scale = (self.line_height_scale.clamp(1.15, 2.40) * 100.0).round() / 100.0;
        if !self.paragraph_gap.is_finite() {
            self.paragraph_gap = DEFAULT_PARAGRAPH_GAP;
        }
        self.paragraph_gap = self.paragraph_gap.clamp(0.0, 32.0).round();

        self.font_family = self.font_family.trim().to_owned();
        self.custom_temp_dir = self.custom_temp_dir.trim().to_owned();

        self.github.owner = self.github.owner.trim().to_owned();
        self.github.repo = self.github.repo.trim().to_owned();
        self.github.branch = self.github.branch.trim().to_owned();
        if self.github.branch.is_empty() {
            self.github.branch = "main".to_owned();
        }
        self.github.token = self.github.token.trim().to_owned();
        self.github.path_prefix = self.github.path_prefix.trim().to_owned();
        self.github.custom_domain = self.github.custom_domain.trim().to_owned();

        self.tencent_cos.secret_id = self.tencent_cos.secret_id.trim().to_owned();
        self.tencent_cos.secret_key = self.tencent_cos.secret_key.trim().to_owned();
        self.tencent_cos.bucket = self.tencent_cos.bucket.trim().to_owned();
        self.tencent_cos.region = self.tencent_cos.region.trim().to_owned();
        self.tencent_cos.path_prefix = self.tencent_cos.path_prefix.trim().to_owned();
        self.tencent_cos.custom_domain = self.tencent_cos.custom_domain.trim().to_owned();
        self.tencent_cos.url_suffix = self.tencent_cos.url_suffix.trim().to_owned();

        self.aliyun_oss.access_key_id = self.aliyun_oss.access_key_id.trim().to_owned();
        self.aliyun_oss.access_key_secret = self.aliyun_oss.access_key_secret.trim().to_owned();
        self.aliyun_oss.bucket = self.aliyun_oss.bucket.trim().to_owned();
        self.aliyun_oss.endpoint = self.aliyun_oss.endpoint.trim().to_owned();
        self.aliyun_oss.path_prefix = self.aliyun_oss.path_prefix.trim().to_owned();
        self.aliyun_oss.custom_domain = self.aliyun_oss.custom_domain.trim().to_owned();
        self.aliyun_oss.url_suffix = self.aliyun_oss.url_suffix.trim().to_owned();

        self.custom_web.api_url = self.custom_web.api_url.trim().to_owned();
        self.custom_web.post_param = self.custom_web.post_param.trim().to_owned();
        if self.custom_web.post_param.is_empty() {
            self.custom_web.post_param = "file".to_owned();
        }
        self.custom_web.json_path = self.custom_web.json_path.trim().to_owned();
        self.custom_web.custom_headers = self.custom_web.custom_headers.trim().to_owned();
        self.custom_web.custom_body = self.custom_web.custom_body.trim().to_owned();
        self.skipped_update_version = self
            .skipped_update_version
            .trim()
            .trim_start_matches(['v', 'V'])
            .to_owned();
        self.auto_save_delay_ms = self.auto_save_delay_ms.clamp(500, 30_000);
    }

    /// 重置排版参数为出厂默认值（保留临时目录与图床凭证）。
    pub fn reset_typography(&mut self) {
        self.font_family.clear();
        self.font_size = DEFAULT_FONT_SIZE;
        self.font_weight = DEFAULT_FONT_WEIGHT;
        self.line_height_scale = DEFAULT_LINE_HEIGHT_SCALE;
        self.paragraph_gap = DEFAULT_PARAGRAPH_GAP;
    }

    /// 从操作系统配置目录加载设置；不存在或损坏时安全回退默认配置，并同步全局临时目录。
    pub fn load() -> Self {
        let path = config_file_path();
        let mut settings = match fs::read_to_string(&path) {
            Ok(raw) => Self::from_json_str(&raw),
            Err(_) => Self::default(),
        };
        settings.sanitize();
        sync_runtime_temp_dir(&settings.custom_temp_dir);
        settings
    }

    /// 原子持久化设置到配置目录，并立即同步全局临时目录。
    pub fn save(&self) -> io::Result<()> {
        let mut clean = self.clone();
        clean.sanitize();
        sync_runtime_temp_dir(&clean.custom_temp_dir);

        let path = config_file_path();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let json = clean.to_json_string();
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json.as_bytes())?;
        if let Err(_rename_err) = fs::rename(&tmp, &path) {
            // Windows 上目标文件已存在时 `rename` 可能返回错误，回退覆写并清理临时文件。
            fs::write(&path, json.as_bytes())?;
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }

    /// 序列化为格式化 JSON 文本。
    pub fn to_json_string(&self) -> String {
        let mut out = String::with_capacity(1024);
        out.push_str("{\n");
        push_kv_str(&mut out, "  ", "language", self.language.as_str(), true);
        out.push_str(&format!(
            "  \"dark_mode\": {},\n",
            if self.dark_mode { "true" } else { "false" }
        ));
        push_kv_str(&mut out, "  ", "font_family", &self.font_family, true);
        out.push_str(&format!("  \"font_size\": {:.2},\n", self.font_size));
        out.push_str(&format!("  \"font_weight\": {},\n", self.font_weight));
        out.push_str(&format!(
            "  \"line_height_scale\": {:.2},\n",
            self.line_height_scale
        ));
        out.push_str(&format!(
            "  \"paragraph_gap\": {:.1},\n",
            self.paragraph_gap
        ));
        push_kv_str(
            &mut out,
            "  ",
            "custom_temp_dir",
            &self.custom_temp_dir,
            true,
        );
        push_kv_str(
            &mut out,
            "  ",
            "image_bed_provider",
            self.image_bed_provider.as_str(),
            true,
        );

        out.push_str("  \"github\": {\n");
        push_kv_str(&mut out, "    ", "owner", &self.github.owner, true);
        push_kv_str(&mut out, "    ", "repo", &self.github.repo, true);
        push_kv_str(&mut out, "    ", "branch", &self.github.branch, true);
        push_kv_str(&mut out, "    ", "token", &self.github.token, true);
        push_kv_str(
            &mut out,
            "    ",
            "path_prefix",
            &self.github.path_prefix,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "custom_domain",
            &self.github.custom_domain,
            false,
        );
        out.push_str("  },\n");

        out.push_str("  \"tencent_cos\": {\n");
        push_kv_str(
            &mut out,
            "    ",
            "secret_id",
            &self.tencent_cos.secret_id,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "secret_key",
            &self.tencent_cos.secret_key,
            true,
        );
        push_kv_str(&mut out, "    ", "bucket", &self.tencent_cos.bucket, true);
        push_kv_str(&mut out, "    ", "region", &self.tencent_cos.region, true);
        push_kv_str(
            &mut out,
            "    ",
            "path_prefix",
            &self.tencent_cos.path_prefix,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "custom_domain",
            &self.tencent_cos.custom_domain,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "url_suffix",
            &self.tencent_cos.url_suffix,
            false,
        );
        out.push_str("  },\n");

        out.push_str("  \"aliyun_oss\": {\n");
        push_kv_str(
            &mut out,
            "    ",
            "access_key_id",
            &self.aliyun_oss.access_key_id,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "access_key_secret",
            &self.aliyun_oss.access_key_secret,
            true,
        );
        push_kv_str(&mut out, "    ", "bucket", &self.aliyun_oss.bucket, true);
        push_kv_str(
            &mut out,
            "    ",
            "endpoint",
            &self.aliyun_oss.endpoint,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "path_prefix",
            &self.aliyun_oss.path_prefix,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "custom_domain",
            &self.aliyun_oss.custom_domain,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "url_suffix",
            &self.aliyun_oss.url_suffix,
            false,
        );
        out.push_str("  },\n");

        out.push_str("  \"custom_web\": {\n");
        push_kv_str(&mut out, "    ", "api_url", &self.custom_web.api_url, true);
        push_kv_str(
            &mut out,
            "    ",
            "post_param",
            &self.custom_web.post_param,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "json_path",
            &self.custom_web.json_path,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "custom_headers",
            &self.custom_web.custom_headers,
            true,
        );
        push_kv_str(
            &mut out,
            "    ",
            "custom_body",
            &self.custom_web.custom_body,
            false,
        );
        out.push_str("  },\n");
        out.push_str(&format!(
            "  \"auto_check_updates\": {},\n",
            if self.auto_check_updates {
                "true"
            } else {
                "false"
            }
        ));
        push_kv_str(
            &mut out,
            "  ",
            "update_channel",
            self.update_channel.as_str(),
            true,
        );
        push_kv_str(
            &mut out,
            "  ",
            "update_mirror",
            self.update_mirror.as_str(),
            true,
        );
        push_kv_str(
            &mut out,
            "  ",
            "skipped_update_version",
            &self.skipped_update_version,
            true,
        );
        out.push_str(&format!(
            "  \"auto_save_enabled\": {},\n",
            if self.auto_save_enabled {
                "true"
            } else {
                "false"
            }
        ));
        out.push_str(&format!(
            "  \"auto_save_delay_ms\": {}\n",
            self.auto_save_delay_ms
        ));
        out.push_str("}\n");
        out
    }

    /// 从 JSON 字符串解析设置（缺失字段自动回退默认值，兼容未来字段扩展）。
    pub fn from_json_str(raw: &str) -> Self {
        let mut settings = Self::default();
        let Ok(JsonVal::Object(root)) = parse_json(raw) else {
            return settings;
        };

        if let Some(s) = obj_str(&root, "language") {
            settings.language = UiLang::from_str(s);
        }
        if let Some(b) = obj_bool(&root, "dark_mode") {
            settings.dark_mode = b;
        }
        if let Some(s) = obj_str(&root, "font_family") {
            settings.font_family = s.to_owned();
        }
        if let Some(n) = obj_num(&root, "font_size") {
            settings.font_size = n as f32;
        }
        if let Some(n) = obj_num(&root, "font_weight") {
            settings.font_weight = n.clamp(100.0, 900.0).round() as u16;
        }
        if let Some(n) = obj_num(&root, "line_height_scale") {
            settings.line_height_scale = n as f32;
        }
        if let Some(n) = obj_num(&root, "paragraph_gap") {
            settings.paragraph_gap = n as f32;
        }
        if let Some(s) = obj_str(&root, "custom_temp_dir") {
            settings.custom_temp_dir = s.to_owned();
        }
        if let Some(s) = obj_str(&root, "image_bed_provider") {
            settings.image_bed_provider = ImageBedProvider::from_str(s);
        }

        if let Some(gh) = obj_map(&root, "github") {
            if let Some(s) = obj_str(gh, "owner") {
                settings.github.owner = s.to_owned();
            }
            if let Some(s) = obj_str(gh, "repo") {
                settings.github.repo = s.to_owned();
            }
            if let Some(s) = obj_str(gh, "branch") {
                settings.github.branch = s.to_owned();
            }
            if let Some(s) = obj_str(gh, "token") {
                settings.github.token = s.to_owned();
            }
            if let Some(s) = obj_str(gh, "path_prefix") {
                settings.github.path_prefix = s.to_owned();
            }
            if let Some(s) = obj_str(gh, "custom_domain") {
                settings.github.custom_domain = s.to_owned();
            }
        }

        if let Some(cos) = obj_map(&root, "tencent_cos") {
            if let Some(s) = obj_str(cos, "secret_id") {
                settings.tencent_cos.secret_id = s.to_owned();
            }
            if let Some(s) = obj_str(cos, "secret_key") {
                settings.tencent_cos.secret_key = s.to_owned();
            }
            if let Some(s) = obj_str(cos, "bucket") {
                settings.tencent_cos.bucket = s.to_owned();
            }
            if let Some(s) = obj_str(cos, "region") {
                settings.tencent_cos.region = s.to_owned();
            }
            if let Some(s) = obj_str(cos, "path_prefix") {
                settings.tencent_cos.path_prefix = s.to_owned();
            }
            if let Some(s) = obj_str(cos, "custom_domain") {
                settings.tencent_cos.custom_domain = s.to_owned();
            }
            if let Some(s) = obj_str(cos, "url_suffix") {
                settings.tencent_cos.url_suffix = s.to_owned();
            }
        }

        if let Some(oss) = obj_map(&root, "aliyun_oss") {
            if let Some(s) = obj_str(oss, "access_key_id") {
                settings.aliyun_oss.access_key_id = s.to_owned();
            }
            if let Some(s) = obj_str(oss, "access_key_secret") {
                settings.aliyun_oss.access_key_secret = s.to_owned();
            }
            if let Some(s) = obj_str(oss, "bucket") {
                settings.aliyun_oss.bucket = s.to_owned();
            }
            if let Some(s) = obj_str(oss, "endpoint") {
                settings.aliyun_oss.endpoint = s.to_owned();
            }
            if let Some(s) = obj_str(oss, "path_prefix") {
                settings.aliyun_oss.path_prefix = s.to_owned();
            }
            if let Some(s) = obj_str(oss, "custom_domain") {
                settings.aliyun_oss.custom_domain = s.to_owned();
            }
            if let Some(s) = obj_str(oss, "url_suffix") {
                settings.aliyun_oss.url_suffix = s.to_owned();
            }
        }

        if let Some(web) = obj_map(&root, "custom_web") {
            if let Some(s) = obj_str(web, "api_url") {
                settings.custom_web.api_url = s.to_owned();
            }
            if let Some(s) = obj_str(web, "post_param") {
                settings.custom_web.post_param = s.to_owned();
            }
            if let Some(s) = obj_str(web, "json_path") {
                settings.custom_web.json_path = s.to_owned();
            }
            if let Some(s) = obj_str(web, "custom_headers") {
                settings.custom_web.custom_headers = s.to_owned();
            }
            if let Some(s) = obj_str(web, "custom_body") {
                settings.custom_web.custom_body = s.to_owned();
            }
        }

        if let Some(b) = obj_bool(&root, "auto_check_updates") {
            settings.auto_check_updates = b;
        }
        if let Some(s) = obj_str(&root, "update_channel") {
            settings.update_channel = UpdateChannelMode::from_str(s);
        }
        if let Some(s) = obj_str(&root, "update_mirror") {
            settings.update_mirror = ChinaMirrorId::from_str(s);
        }
        if let Some(s) = obj_str(&root, "skipped_update_version") {
            settings.skipped_update_version = s.to_owned();
        }
        if let Some(b) = obj_bool(&root, "auto_save_enabled") {
            settings.auto_save_enabled = b;
        }
        if let Some(n) = obj_num(&root, "auto_save_delay_ms") {
            settings.auto_save_delay_ms = n.clamp(500.0, 30_000.0).round() as u32;
        }

        settings.sanitize();
        settings
    }
}

/// 操作系统原生配置文件路径。
pub fn config_file_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            if !appdata.is_empty() {
                return PathBuf::from(appdata).join("Velo-MD").join("settings.json");
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
                    .join("Velo-MD")
                    .join("settings.json");
            }
        }
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return PathBuf::from(xdg).join("velo-md").join("settings.json");
            }
        }
        if let Some(home) = std::env::var_os("HOME") {
            if !home.is_empty() {
                return PathBuf::from(home)
                    .join(".config")
                    .join("velo-md")
                    .join("settings.json");
            }
        }
    }
    std::env::temp_dir().join("velo-md-settings.json")
}

// ------------------------------------------------------------------ 全局线程安全临时目录

fn runtime_temp_slot() -> &'static RwLock<Option<PathBuf>> {
    static SLOT: OnceLock<RwLock<Option<PathBuf>>> = OnceLock::new();
    SLOT.get_or_init(|| RwLock::new(None))
}

/// 将设置中的自定义临时目录同步到全局运行时槽位。
pub fn sync_runtime_temp_dir(custom: &str) {
    let trimmed = custom.trim();
    let mut guard = runtime_temp_slot().write();
    if trimmed.is_empty() {
        *guard = None;
    } else {
        *guard = Some(PathBuf::from(trimmed));
    }
}

/// 若用户显式配置了非空自定义临时目录，返回该路径（不自动回退系统目录）。
pub fn custom_temp_dir_override() -> Option<PathBuf> {
    runtime_temp_slot().read().clone()
}

/// 返回当前生效的临时/缓存根目录：优先使用用户自定义目录（自动创建），失败时回退系统 `temp_dir`。
pub fn effective_temp_dir() -> PathBuf {
    if let Some(custom) = custom_temp_dir_override() {
        if fs::create_dir_all(&custom).is_ok() {
            return custom;
        }
    }
    std::env::temp_dir()
}

// ------------------------------------------------------------------ 轻量零依赖 JSON 编解码

fn push_kv_str(out: &mut String, indent: &str, key: &str, val: &str, trailing_comma: bool) {
    out.push_str(indent);
    push_json_string(out, key);
    out.push_str(": ");
    push_json_string(out, val);
    if trailing_comma {
        out.push(',');
    }
    out.push('\n');
}

/// 将任意 UTF-8 字符串按 RFC 8259 转义为 JSON 字符串字面量（含双引号）。
pub fn push_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[derive(Debug, PartialEq)]
#[allow(dead_code)]
pub(crate) enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Array(Vec<JsonVal>),
    Object(HashMap<String, JsonVal>),
}

fn obj_bool(map: &HashMap<String, JsonVal>, key: &str) -> Option<bool> {
    match map.get(key) {
        Some(JsonVal::Bool(b)) => Some(*b),
        _ => None,
    }
}

fn obj_str<'a>(map: &'a HashMap<String, JsonVal>, key: &str) -> Option<&'a str> {
    match map.get(key) {
        Some(JsonVal::Str(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn obj_num(map: &HashMap<String, JsonVal>, key: &str) -> Option<f64> {
    match map.get(key) {
        Some(JsonVal::Num(n)) => Some(*n),
        _ => None,
    }
}

fn obj_map<'a>(
    map: &'a HashMap<String, JsonVal>,
    key: &str,
) -> Option<&'a HashMap<String, JsonVal>> {
    match map.get(key) {
        Some(JsonVal::Object(m)) => Some(m),
        _ => None,
    }
}

struct JsonParser<'a> {
    src: &'a [u8],
    pos: usize,
}

pub(crate) fn parse_json(raw: &str) -> Result<JsonVal, &'static str> {
    let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let mut p = JsonParser {
        src: stripped.as_bytes(),
        pos: 0,
    };
    p.skip_ws();
    let val = p.parse_value(0)?;
    Ok(val)
}

impl<'a> JsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.src.len()
            && matches!(self.src[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonVal, &'static str> {
        if depth > 32 {
            return Err("json nesting too deep");
        }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b't') if self.src[self.pos..].starts_with(b"true") => {
                self.pos += 4;
                Ok(JsonVal::Bool(true))
            }
            Some(b'f') if self.src[self.pos..].starts_with(b"false") => {
                self.pos += 5;
                Ok(JsonVal::Bool(false))
            }
            Some(b'n') if self.src[self.pos..].starts_with(b"null") => {
                self.pos += 4;
                Ok(JsonVal::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.parse_number().map(JsonVal::Num),
            _ => Err("unexpected token"),
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonVal, &'static str> {
        self.pos += 1; // '{'
        let mut map = HashMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonVal::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("expected object key");
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':'");
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Object(map));
                }
                _ => return Err("expected ',' or '}'"),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonVal, &'static str> {
        self.pos += 1; // '['
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonVal::Array(items));
        }
        loop {
            let val = self.parse_value(depth)?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Array(items));
                }
                _ => return Err("expected ',' or ']'"),
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, &'static str> {
        if self.peek() != Some(b'"') {
            return Err("expected '\"'");
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.src.get(self.pos).ok_or("unterminated escape")?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\x08'),
                    b'f' => out.push('\x0c'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code)
                            && self.src[self.pos..].starts_with(b"\\u")
                        {
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if (0xDC00..=0xDFFF).contains(&low) {
                                let combined = 0x10000
                                    + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                                if let Some(ch) = char::from_u32(combined) {
                                    out.push(ch);
                                }
                            }
                        } else if let Some(ch) = char::from_u32(code as u32) {
                            out.push(ch);
                        }
                    }
                    _ => return Err("invalid escape"),
                }
                continue;
            }
            // 读取完整 UTF-8 字符
            let rest = std::str::from_utf8(&self.src[self.pos..]).map_err(|_| "invalid utf-8")?;
            let ch = rest.chars().next().ok_or("unexpected eof")?;
            out.push(ch);
            self.pos += ch.len_utf8();
        }
        Err("unterminated string")
    }

    fn parse_hex4(&mut self) -> Result<u16, &'static str> {
        let slice = self
            .src
            .get(self.pos..self.pos + 4)
            .ok_or("short unicode escape")?;
        let s = std::str::from_utf8(slice).map_err(|_| "invalid hex")?;
        let v = u16::from_str_radix(s, 16).map_err(|_| "invalid hex")?;
        self.pos += 4;
        Ok(v)
    }

    fn parse_number(&mut self) -> Result<f64, &'static str> {
        let start = self.pos;
        while self.pos < self.src.len()
            && matches!(
                self.src[self.pos],
                b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E'
            )
        {
            self.pos += 1;
        }
        let s = std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| "invalid num")?;
        s.parse::<f64>().map_err(|_| "bad number")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_json_roundtrip_with_windows_paths_cjk_and_quotes() {
        let mut orig = AppSettings::default();
        orig.language = UiLang::EnUs;
        orig.dark_mode = false;
        orig.font_family = "LXGW WenKai \"Lite\"".to_owned();
        orig.font_size = 18.5;
        orig.font_weight = 500;
        orig.line_height_scale = 1.85;
        orig.paragraph_gap = 14.0;
        orig.custom_temp_dir = r"C:\Users\测试用户\AppData\Local\VeloTemp".to_owned();
        orig.image_bed_provider = ImageBedProvider::TencentCos;
        orig.github.owner = "yijinglab".to_owned();
        orig.github.repo = "img-host".to_owned();
        orig.github.branch = "assets".to_owned();
        orig.github.token = "ghp_secret\\token\"123".to_owned();
        orig.github.path_prefix = "blog/2026".to_owned();
        orig.github.custom_domain = "https://cdn.jsdelivr.net/gh/yijinglab/img-host@assets".to_owned();
        orig.tencent_cos.secret_id = "AKID_TEST_123".to_owned();
        orig.tencent_cos.secret_key = "SK_TEST_456".to_owned();
        orig.tencent_cos.bucket = "icfh-imgs-1313391192".to_owned();
        orig.tencent_cos.region = "ap-nanjing".to_owned();
        orig.tencent_cos.url_suffix = "?imageMogr2/format/webp".to_owned();
        orig.aliyun_oss.access_key_id = "LTAI_TEST".to_owned();
        orig.aliyun_oss.access_key_secret = "SECRET_TEST".to_owned();
        orig.aliyun_oss.bucket = "my-oss-bucket".to_owned();
        orig.aliyun_oss.endpoint = "oss-cn-hangzhou.aliyuncs.com".to_owned();
        orig.aliyun_oss.url_suffix = "?x-oss-process=image/format,webp".to_owned();
        orig.custom_web.api_url = "https://img.example.com/api/v1/upload".to_owned();
        orig.custom_web.post_param = "image".to_owned();
        orig.custom_web.json_path = "data.links.url".to_owned();
        orig.custom_web.custom_headers = r#"{"Authorization": "Bearer tok_123"}"#.to_owned();
        orig.custom_web.custom_body = r#"{"strategy_id": 1}"#.to_owned();
        orig.auto_check_updates = false;
        orig.update_channel = UpdateChannelMode::ChinaMirror;
        orig.update_mirror = ChinaMirrorId::GhFast;
        orig.skipped_update_version = "1.2.0".to_owned();
        orig.auto_save_enabled = false;
        orig.auto_save_delay_ms = 3000;

        let json = orig.to_json_string();
        let parsed = AppSettings::from_json_str(&json);
        assert_eq!(parsed, orig);
    }

    #[test]
    fn settings_partial_json_and_clamping() {
        let partial = r#"{
            "font_size": 99.0,
            "font_weight": 580,
            "line_height_scale": 0.4,
            "paragraph_gap": -10,
            "image_bed_provider": "aliyun_cos",
            "unknown_future_key": [1, true, null, "ok"]
        }"#;
        let parsed = AppSettings::from_json_str(partial);
        assert_eq!(parsed.font_size, 26.0);
        assert_eq!(parsed.font_weight, 600);
        assert_eq!(parsed.line_height_scale, 1.15);
        assert_eq!(parsed.paragraph_gap, 0.0);
        assert_eq!(parsed.image_bed_provider, ImageBedProvider::AliyunOss);
        assert_eq!(parsed.github.branch, "main");
        assert_eq!(parsed.language, UiLang::ZhCn);
        assert!(parsed.dark_mode);
        assert!(parsed.auto_check_updates);
        assert_eq!(parsed.update_channel, UpdateChannelMode::Auto);
        assert_eq!(parsed.update_mirror, ChinaMirrorId::AutoFastest);
        assert!(parsed.skipped_update_version.is_empty());
        assert!(parsed.auto_save_enabled);
        assert_eq!(parsed.auto_save_delay_ms, 1500);
    }

    #[test]
    fn default_typography_metrics_match_baseline() {
        let m = TypographyMetrics::default();
        assert!(m.is_default());
        assert_eq!(m.body_size(), 14.5);
        assert_eq!(m.body_line_h(), 22.5);
        assert_eq!(m.heading_metrics(1), (23.0, 31.0));
        assert_eq!(m.list_metrics(), (14.0, 22.0));
        assert_eq!(m.quote_metrics(), (13.5, 21.5));
        assert_eq!(m.table_metrics(), (12.5, 18.5));
    }
}
