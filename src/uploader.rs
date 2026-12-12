//! 图床上传引擎：纯 Rust 实现 GitHub 图床、腾讯云 COS（XML V5 签名）、阿里云 OSS / COS（V1 签名）与自定义 Web 图床。
//!
//! 零额外加密 crate：内置经 FIPS 180-4 / RFC 2202 向量验证的 SHA-1、HMAC-SHA1、Base64 与
//! 独立于系统区域设置的 RFC 1123 GMT 时间格式化器，确保 Windows 中文环境与 macOS 行为完全一致。

use std::io::Cursor;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::settings::{
    parse_json, push_json_string, AliyunOssConfig, AppSettings, CustomWebBedConfig,
    GithubBedConfig, ImageBedProvider, JsonVal, TencentCosConfig,
};

fn upload_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .redirects(5)
            .build()
    })
}

/// 按当前设置中的 `image_bed_provider` 上传图片字节，成功返回可直接插入 Markdown 的公网 URL。
pub fn upload_image_bytes(
    settings: &AppSettings,
    ext: &str,
    bytes: &[u8],
) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("待上传图片数据为空".to_owned());
    }
    match settings.image_bed_provider {
        ImageBedProvider::Local => Err("当前未启用云端图床（模式为仅本地保存）".to_owned()),
        ImageBedProvider::Github => upload_to_github(&settings.github, ext, bytes),
        ImageBedProvider::TencentCos => upload_to_tencent_cos(&settings.tencent_cos, ext, bytes),
        ImageBedProvider::AliyunOss => upload_to_aliyun_oss(&settings.aliyun_oss, ext, bytes),
        ImageBedProvider::CustomWeb => upload_to_custom_web(&settings.custom_web, ext, bytes),
    }
}

/// 生成合法的 1×1 PNG 字节，供设置面板「测试图床上传」使用。
pub fn tiny_test_png_bytes() -> Vec<u8> {
    let mut img = image::RgbaImage::new(1, 1);
    img.put_pixel(0, 0, image::Rgba([0x63, 0x66, 0xF1, 0xFF]));
    let mut buf = Vec::new();
    let _ = image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut buf), image::ImageFormat::Png);
    buf
}

/// 根据扩展名返回标准 HTTP Content-Type。
pub fn mime_for_ext(ext: &str) -> &'static str {
    match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "tif" | "tiff" => "image/tiff",
        _ => "application/octet-stream",
    }
}

/// 生成唯一且 Markdown/URL 安全的对象键（`<prefix>/image-YYYYMMDD-HHMMSS-mmmSSS.<ext>`）。
pub fn build_unique_object_key(path_prefix: &str, ext: &str) -> String {
    static UPLOAD_SEQ: AtomicU32 = AtomicU32::new(0);
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs();
    let days = (total_secs / 86_400) as i64;
    let rem = total_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let millis = dur.subsec_millis();
    let seq = UPLOAD_SEQ.fetch_add(1, Ordering::Relaxed) % 1000;
    let (year, month, day) = civil_from_days(days);

    let clean_ext = match ext.trim().trim_start_matches('.').to_ascii_lowercase().as_str() {
        "png" => "png",
        "jpg" | "jpeg" => "jpg",
        "gif" => "gif",
        "webp" => "webp",
        "svg" => "svg",
        "bmp" => "bmp",
        "ico" => "ico",
        "tif" | "tiff" => "tiff",
        _ => "png",
    };

    let fname = format!(
        "image-{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{millis:03}{seq:03}.{clean_ext}"
    );
    let clean_prefix = normalize_path_prefix(path_prefix);
    if clean_prefix.is_empty() {
        fname
    } else {
        format!("{clean_prefix}/{fname}")
    }
}

fn normalize_path_prefix(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .split('/')
        .map(str::trim)
        .filter(|seg| !seg.is_empty() && *seg != "." && *seg != "..")
        .collect::<Vec<_>>()
        .join("/")
}

/// 按 RFC 3986 对对象路径的每个分段进行百分比编码（保留 `/` 分隔符，十六进制大写 `%XX`）。
pub fn encode_uri_path_segments(key: &str) -> String {
    key.split('/')
        .map(|seg| percent_encode_unreserved(seg))
        .collect::<Vec<_>>()
        .join("/")
}

fn percent_encode_unreserved(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

fn format_ureq_error(provider: &str, err: ureq::Error) -> String {
    #[allow(unreachable_patterns)]
    match err {
        ureq::Error::Status(code, resp) => {
            let body = resp.into_string().unwrap_or_default();
            let compact = body
                .replace(['\r', '\n'], " ")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let snippet: String = compact.chars().take(240).collect();
            if snippet.is_empty() {
                format!("{provider} 返回 HTTP {code}")
            } else {
                format!("{provider} 返回 HTTP {code}: {snippet}")
            }
        }
        ureq::Error::Transport(t) => format!("{provider} 网络连接失败: {t}"),
        other => format!("{provider} 请求失败: {other}"),
    }
}

// ------------------------------------------------------------------ 1. GitHub 图床

pub fn build_github_public_url(cfg: &GithubBedConfig, encoded_key: &str) -> String {
    let owner = cfg.owner.trim();
    let repo = cfg.repo.trim();
    let branch = if cfg.branch.trim().is_empty() {
        "main"
    } else {
        cfg.branch.trim()
    };
    let domain = cfg.custom_domain.trim();
    if !domain.is_empty() {
        if domain.contains("{path}")
            || domain.contains("{owner}")
            || domain.contains("{repo}")
            || domain.contains("{branch}")
        {
            return domain
                .replace("{owner}", owner)
                .replace("{repo}", repo)
                .replace("{branch}", branch)
                .replace("{path}", encoded_key);
        }
        let base = domain.trim_end_matches('/');
        if base.starts_with("http://") || base.starts_with("https://") {
            return format!("{base}/{encoded_key}");
        }
        return format!("https://{base}/{encoded_key}");
    }
    format!("https://raw.githubusercontent.com/{owner}/{repo}/{branch}/{encoded_key}")
}

fn upload_to_github(cfg: &GithubBedConfig, ext: &str, bytes: &[u8]) -> Result<String, String> {
    let owner = cfg.owner.trim();
    let repo = cfg.repo.trim();
    let token = cfg.token.trim();
    let branch = if cfg.branch.trim().is_empty() {
        "main"
    } else {
        cfg.branch.trim()
    };

    if owner.is_empty() || repo.is_empty() || token.is_empty() {
        return Err("GitHub 图床配置不完整：请填写 Owner、Repo 与 Personal Access Token".to_owned());
    }

    let key = build_unique_object_key(&cfg.path_prefix, ext);
    let encoded_key = encode_uri_path_segments(&key);
    let api_url = format!("https://api.github.com/repos/{owner}/{repo}/contents/{encoded_key}");

    let content_b64 = base64_encode(bytes);
    let mut payload = String::with_capacity(content_b64.len() + 160);
    payload.push_str("{\"message\":");
    push_json_string(&mut payload, &format!("chore(velo-md): upload {key}"));
    payload.push_str(",\"content\":");
    push_json_string(&mut payload, &content_b64);
    payload.push_str(",\"branch\":");
    push_json_string(&mut payload, branch);
    payload.push('}');

    upload_agent()
        .put(&api_url)
        .set("Authorization", &format!("Bearer {token}"))
        .set("Accept", "application/vnd.github+json")
        .set("X-GitHub-Api-Version", "2022-11-28")
        .set("User-Agent", concat!("Velo-MD/", env!("CARGO_PKG_VERSION")))
        .set("Content-Type", "application/json")
        .send_string(&payload)
        .map_err(|e| format_ureq_error("GitHub API", e))?;

    Ok(build_github_public_url(cfg, &encoded_key))
}

// ------------------------------------------------------------------ 2. 腾讯云 COS (V5 签名)

/// 规范化腾讯云 COS 的 `(bucket, region)`，兼容用户误粘贴完整域名或 `cos.ap-nanjing.myqcloud.com`。
pub fn normalize_tencent_bucket_region(raw_bucket: &str, raw_region: &str) -> (String, String) {
    let mut bucket = raw_bucket
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    let mut region = raw_region
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();

    if let Some((b_part, rest)) = bucket.split_once(".cos.") {
        let new_bucket = b_part.to_owned();
        if region.is_empty() {
            region = rest.to_owned();
        }
        bucket = new_bucket;
    }
    if let Some(stripped) = region.strip_prefix("cos.") {
        region = stripped.to_owned();
    }
    if let Some(stripped) = region.strip_suffix(".myqcloud.com") {
        region = stripped.to_owned();
    }
    if !bucket.is_empty() {
        let b_prefix = format!("{bucket}.cos.");
        if let Some(stripped) = region.strip_prefix(&b_prefix) {
            region = stripped.to_owned();
        }
    }
    (bucket, region)
}

/// 构造腾讯云 COS XML API V5 `Authorization` 签名头（已严格按 COS 规范使用 40 字符十六进制 `SignKey`）。
pub fn build_tencent_cos_authorization(
    secret_id: &str,
    secret_key: &str,
    method: &str,
    uri_pathname: &str,
    host: &str,
    key_time: &str,
) -> String {
    let method_lower = method.to_ascii_lowercase();
    let sign_key_hex = hmac_sha1_hex(secret_key.as_bytes(), key_time.as_bytes());
    let http_string = format!("{method_lower}\n{uri_pathname}\n\nhost={host}\n");
    let http_hash = sha1_hex(http_string.as_bytes());
    let string_to_sign = format!("sha1\n{key_time}\n{http_hash}\n");
    // 腾讯云 COS V5 规范：`Signature = HMAC-SHA1(SignKeyHexAscii, StringToSign)`。
    let signature = hmac_sha1_hex(sign_key_hex.as_bytes(), string_to_sign.as_bytes());
    format!(
        "q-sign-algorithm=sha1&q-ak={secret_id}&q-sign-time={key_time}&q-key-time={key_time}&q-header-list=host&q-url-param-list=&q-signature={signature}"
    )
}

pub fn build_cos_or_oss_public_url(
    custom_domain: &str,
    default_host: &str,
    encoded_key: &str,
) -> String {
    let domain = custom_domain.trim().trim_end_matches('/');
    if !domain.is_empty() {
        if domain.starts_with("http://") || domain.starts_with("https://") {
            return format!("{domain}/{encoded_key}");
        }
        return format!("https://{domain}/{encoded_key}");
    }
    format!("https://{default_host}/{encoded_key}")
}

/// 构造带可选「网址后缀」的对象存储公开访问链接（仅拼接于最终外链，绝不参与 PUT 签名）。
pub fn build_cos_or_oss_public_url_with_suffix(
    custom_domain: &str,
    default_host: &str,
    encoded_key: &str,
    url_suffix: &str,
) -> String {
    let mut base = build_cos_or_oss_public_url(custom_domain, default_host, encoded_key);
    let suffix = url_suffix.trim();
    if !suffix.is_empty() {
        base.push_str(suffix);
    }
    base
}

fn upload_to_tencent_cos(
    cfg: &TencentCosConfig,
    ext: &str,
    bytes: &[u8],
) -> Result<String, String> {
    let secret_id = cfg.secret_id.trim();
    let secret_key = cfg.secret_key.trim();
    let (bucket, region) = normalize_tencent_bucket_region(&cfg.bucket, &cfg.region);

    if secret_id.is_empty() || secret_key.is_empty() || bucket.is_empty() || region.is_empty() {
        return Err(
            "腾讯云 COS 配置不完整：请填写 SecretId、SecretKey、Bucket（含 APPID）与 Region"
                .to_owned(),
        );
    }

    let raw_key = build_unique_object_key(&cfg.path_prefix, ext);
    let encoded_key = encode_uri_path_segments(&raw_key);
    let host = format!("{bucket}.cos.{region}.myqcloud.com");
    let raw_uri_pathname = format!("/{raw_key}");
    let url = format!("https://{host}/{encoded_key}");
    let mime = mime_for_ext(ext);

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let key_time = format!("{};{}", now_secs.saturating_sub(60), now_secs + 3600);
    let auth = build_tencent_cos_authorization(
        secret_id,
        secret_key,
        "PUT",
        &raw_uri_pathname,
        &host,
        &key_time,
    );

    upload_agent()
        .put(&url)
        .set("Host", &host)
        .set("Content-Type", mime)
        .set("Authorization", &auth)
        .send_bytes(bytes)
        .map_err(|e| format_ureq_error("腾讯云 COS", e))?;

    Ok(build_cos_or_oss_public_url_with_suffix(
        &cfg.custom_domain,
        &host,
        &encoded_key,
        &cfg.url_suffix,
    ))
}

// ------------------------------------------------------------------ 3. 阿里云 OSS / COS (V1 签名)

/// 规范化阿里云 OSS Endpoint，兼容 `oss-cn-hangzhou`、`https://oss-cn-hangzhou.aliyuncs.com`
/// 以及用户误带 `{bucket}.` 前缀的情况。
pub fn normalize_aliyun_endpoint(raw_bucket: &str, raw_endpoint: &str) -> String {
    let bucket = raw_bucket.trim();
    let mut ep = raw_endpoint
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_owned();
    if let Some((host_part, _)) = ep.split_once('/') {
        ep = host_part.to_owned();
    }
    if !bucket.is_empty() {
        let prefix = format!("{bucket}.");
        if let Some(stripped) = ep.strip_prefix(&prefix) {
            ep = stripped.to_owned();
        }
    }
    if !ep.is_empty() && !ep.contains('.') {
        ep.push_str(".aliyuncs.com");
    }
    ep
}

/// 构造阿里云 OSS V1 Header `Authorization`（`OSS <AccessKeyId>:<Base64(HMAC-SHA1)>`）。
pub fn build_aliyun_oss_authorization(
    access_key_id: &str,
    access_key_secret: &str,
    method: &str,
    content_type: &str,
    date_gmt: &str,
    bucket: &str,
    raw_object_key: &str,
) -> String {
    let clean_key = raw_object_key.trim_start_matches('/');
    let canonical_resource = format!("/{bucket}/{clean_key}");
    let string_to_sign = format!(
        "{}\n\n{content_type}\n{date_gmt}\n{canonical_resource}",
        method.to_ascii_uppercase()
    );
    let mac = hmac_sha1(access_key_secret.as_bytes(), string_to_sign.as_bytes());
    let sig_b64 = base64_encode(&mac);
    format!("OSS {access_key_id}:{sig_b64}")
}

fn upload_to_aliyun_oss(
    cfg: &AliyunOssConfig,
    ext: &str,
    bytes: &[u8],
) -> Result<String, String> {
    let ak_id = cfg.access_key_id.trim();
    let ak_secret = cfg.access_key_secret.trim();
    let bucket = cfg.bucket.trim();
    let endpoint_host = normalize_aliyun_endpoint(bucket, &cfg.endpoint);

    if ak_id.is_empty() || ak_secret.is_empty() || bucket.is_empty() || endpoint_host.is_empty() {
        return Err(
            "阿里云 OSS (COS) 配置不完整：请填写 AccessKeyId、AccessKeySecret、Bucket 与 Endpoint"
                .to_owned(),
        );
    }

    let raw_key = build_unique_object_key(&cfg.path_prefix, ext);
    let encoded_key = encode_uri_path_segments(&raw_key);
    let host = format!("{bucket}.{endpoint_host}");
    let url = format!("https://{host}/{encoded_key}");
    let mime = mime_for_ext(ext);
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let date_gmt = rfc1123_gmt(now_secs);
    let auth = build_aliyun_oss_authorization(
        ak_id,
        ak_secret,
        "PUT",
        mime,
        &date_gmt,
        bucket,
        &raw_key,
    );

    upload_agent()
        .put(&url)
        .set("Host", &host)
        .set("Date", &date_gmt)
        .set("Content-Type", mime)
        .set("Authorization", &auth)
        .send_bytes(bytes)
        .map_err(|e| format_ureq_error("阿里云 OSS", e))?;

    Ok(build_cos_or_oss_public_url_with_suffix(
        &cfg.custom_domain,
        &host,
        &encoded_key,
        &cfg.url_suffix,
    ))
}

// ------------------------------------------------------------------ 4. 自定义 Web 图床 (Multipart / JSON)

fn normalize_custom_api_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("自定义 Web 图床配置不完整：请填写 API 地址".to_owned());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("https://{trimmed}"))
    }
}

fn json_scalar_to_string(v: &JsonVal) -> Option<String> {
    match v {
        JsonVal::Str(s) => Some(s.clone()),
        JsonVal::Bool(b) => Some(if *b { "true" } else { "false" }.to_owned()),
        JsonVal::Num(n) => {
            if n.fract() == 0.0 && n.abs() < (i64::MAX as f64) {
                Some(format!("{}", *n as i64))
            } else {
                Some(format!("{n}"))
            }
        }
        _ => None,
    }
}

/// 解析自定义请求头：兼容 PicGo JSON 对象 `{"Authorization": "Bearer ..."}` 以及 `;`/换行分隔的 `Key: Value`。
pub fn parse_custom_headers(raw: &str) -> Vec<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if trimmed.starts_with('{') {
        if let Ok(JsonVal::Object(map)) = parse_json(trimmed) {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let key = k.trim();
                if key.is_empty() {
                    continue;
                }
                if let Some(val) = json_scalar_to_string(&v) {
                    out.push((key.to_owned(), val));
                }
            }
            out.sort_by(|a, b| a.0.cmp(&b.0));
            return out;
        }
    }
    let mut out = Vec::new();
    for part in trimmed.split(['\n', '\r', ';']) {
        let seg = part.trim();
        if seg.is_empty() {
            continue;
        }
        if let Some((k, v)) = seg.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() {
                out.push((key.to_owned(), val.to_owned()));
            }
        }
    }
    out
}

enum CustomBodyPayload {
    MultipartFields(Vec<(String, String)>),
    RawBody {
        body: String,
        default_content_type: &'static str,
    },
}

fn has_body_template_placeholder(s: &str) -> bool {
    s.contains("{base64}")
        || s.contains("{{base64}}")
        || s.contains("$base64")
        || s.contains("{data_uri}")
        || s.contains("{{data_uri}}")
        || s.contains("{filename}")
        || s.contains("{{filename}}")
        || s.contains("{ext}")
        || s.contains("{{ext}}")
        || s.contains("{mime}")
        || s.contains("{{mime}}")
}

fn prepare_custom_body(
    raw_body: &str,
    headers: &[(String, String)],
    post_param: &str,
    filename: &str,
    ext: &str,
    mime: &str,
    bytes: &[u8],
) -> CustomBodyPayload {
    let trimmed = raw_body.trim();
    let explicit_ct = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.to_ascii_lowercase());
    let force_raw = explicit_ct
        .as_deref()
        .is_some_and(|ct| !ct.starts_with("multipart/"));

    if trimmed.is_empty() && !force_raw {
        return CustomBodyPayload::MultipartFields(Vec::new());
    }

    if force_raw || has_body_template_placeholder(trimmed) {
        let b64 = base64_encode(bytes);
        let data_uri = format!("data:{mime};base64,{b64}");
        let substituted = trimmed
            .replace("{{base64}}", &b64)
            .replace("{base64}", &b64)
            .replace("$base64", &b64)
            .replace("{{data_uri}}", &data_uri)
            .replace("{data_uri}", &data_uri)
            .replace("{{filename}}", filename)
            .replace("{filename}", filename)
            .replace("{{ext}}", ext)
            .replace("{ext}", ext)
            .replace("{{mime}}", mime)
            .replace("{mime}", mime)
            .replace("{{param}}", post_param)
            .replace("{param}", post_param);
        let default_ct = if substituted.trim_start().starts_with('{')
            || substituted.trim_start().starts_with('[')
        {
            "application/json"
        } else {
            "application/x-www-form-urlencoded"
        };
        return CustomBodyPayload::RawBody {
            body: substituted,
            default_content_type: default_ct,
        };
    }

    if trimmed.starts_with('{') {
        if let Ok(JsonVal::Object(map)) = parse_json(trimmed) {
            let mut fields = Vec::with_capacity(map.len());
            for (k, v) in map {
                let key = k.trim();
                if key.is_empty() {
                    continue;
                }
                if let Some(val) = json_scalar_to_string(&v) {
                    fields.push((key.to_owned(), val));
                }
            }
            fields.sort_by(|a, b| a.0.cmp(&b.0));
            return CustomBodyPayload::MultipartFields(fields);
        }
    }

    let mut kv_fields = Vec::new();
    for pair in trimmed.split('&') {
        let seg = pair.trim();
        if let Some((k, v)) = seg.split_once('=') {
            let key = k.trim();
            if !key.is_empty() {
                kv_fields.push((key.to_owned(), v.trim().to_owned()));
            }
        }
    }
    if !kv_fields.is_empty() {
        return CustomBodyPayload::MultipartFields(kv_fields);
    }

    CustomBodyPayload::RawBody {
        body: trimmed.to_owned(),
        default_content_type: "text/plain; charset=utf-8",
    }
}

fn escape_multipart_quote(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\r', '\n'], "")
}

/// 构造标准 RFC 7578 `multipart/form-data` 二进制请求体。
pub fn build_multipart_form_body(
    boundary: &str,
    extra_fields: &[(String, String)],
    file_param: &str,
    filename: &str,
    mime: &str,
    file_bytes: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(file_bytes.len() + 512);
    for (k, v) in extra_fields {
        out.extend_from_slice(b"--");
        out.extend_from_slice(boundary.as_bytes());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                escape_multipart_quote(k)
            )
            .as_bytes(),
        );
        out.extend_from_slice(v.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
            escape_multipart_quote(file_param),
            escape_multipart_quote(filename),
            mime
        )
        .as_bytes(),
    );
    out.extend_from_slice(file_bytes);
    out.extend_from_slice(b"\r\n--");
    out.extend_from_slice(boundary.as_bytes());
    out.extend_from_slice(b"--\r\n");
    out
}

fn tokenize_json_path(path: &str) -> Vec<String> {
    let mut s = path.trim();
    if let Some(rest) = s.strip_prefix('$') {
        s = rest;
    }
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = s.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '.' => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                i += 1;
            }
            '[' => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
                i += 1;
                let mut inner = String::new();
                while i < chars.len() && chars[i] != ']' {
                    inner.push(chars[i]);
                    i += 1;
                }
                if i < chars.len() && chars[i] == ']' {
                    i += 1;
                }
                let cleaned = inner
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'')
                    .to_owned();
                if !cleaned.is_empty() {
                    tokens.push(cleaned);
                }
            }
            c => {
                cur.push(c);
                i += 1;
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn traverse_json_str(root: &JsonVal, path: &str) -> Option<String> {
    let tokens = tokenize_json_path(path);
    if tokens.is_empty() {
        return None;
    }
    let mut cur = root;
    for tok in &tokens {
        match cur {
            JsonVal::Object(map) => {
                cur = map.get(tok.as_str())?;
            }
            JsonVal::Array(items) => {
                let idx = tok.parse::<usize>().ok()?;
                cur = items.get(idx)?;
            }
            _ => return None,
        }
    }
    match cur {
        JsonVal::Str(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => None,
    }
}

fn api_url_origin(api_url: &str) -> Option<String> {
    let scheme_end = api_url.find("://")?;
    let after_scheme = &api_url[scheme_end + 3..];
    let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    if authority.is_empty() {
        return None;
    }
    Some(format!("{}://{}", &api_url[..scheme_end], authority))
}

fn resolve_extracted_web_url(raw: &str, api_url: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return Ok(trimmed.to_owned());
    }
    if trimmed.starts_with("//") {
        return Ok(format!("https:{trimmed}"));
    }
    if trimmed.starts_with('/') {
        if let Some(origin) = api_url_origin(api_url) {
            return Ok(format!("{origin}{trimmed}"));
        }
    }
    Err(format!("接口返回的链接不是有效 HTTP(S) URL: {trimmed}"))
}

/// 从自定义 Web 图床的响应体中按可选 `json_path` 提取图片公网 URL（支持相对路径自动补全域名）。
pub fn extract_url_from_web_response(
    resp_body: &str,
    json_path: &str,
    api_url: &str,
) -> Result<String, String> {
    let trimmed = resp_body.trim();
    let jpath = json_path.trim();

    if jpath.is_empty()
        && (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
        && !trimmed.chars().any(char::is_whitespace)
    {
        return Ok(trimmed.to_owned());
    }

    let snippet: String = trimmed
        .replace(['\r', '\n'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect();

    let parsed = parse_json(trimmed).map_err(|_| {
        format!("自定义 Web 图床响应不是有效 JSON 或直链 URL，响应片段: {snippet}")
    })?;

    if !jpath.is_empty() {
        let extracted = traverse_json_str(&parsed, jpath).ok_or_else(|| {
            format!("未能从响应 JSON 路径 `{jpath}` 提取图片链接，响应片段: {snippet}")
        })?;
        return resolve_extracted_web_url(&extracted, api_url);
    }

    const AUTO_PATHS: [&str; 9] = [
        "data.links.url",
        "data.url",
        "image.url",
        "url",
        "data.src",
        "0.src",
        "link",
        "src",
        "result.url",
    ];
    for candidate in AUTO_PATHS {
        if let Some(found) = traverse_json_str(&parsed, candidate) {
            if let Ok(resolved) = resolve_extracted_web_url(&found, api_url) {
                return Ok(resolved);
            }
        }
    }

    Err(format!(
        "未能自动识别图片外链，请在设置中填写「JSON 路径」（如 data.links.url），响应片段: {snippet}"
    ))
}

fn upload_to_custom_web(
    cfg: &CustomWebBedConfig,
    ext: &str,
    bytes: &[u8],
) -> Result<String, String> {
    let api_url = normalize_custom_api_url(&cfg.api_url)?;
    let post_param = if cfg.post_param.trim().is_empty() {
        "file"
    } else {
        cfg.post_param.trim()
    };
    let mime = mime_for_ext(ext);
    let filename = build_unique_object_key("", ext);
    let headers = parse_custom_headers(&cfg.custom_headers);

    let mut req = upload_agent().post(&api_url);
    let has_ua = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
    if !has_ua {
        req = req.set("User-Agent", concat!("Velo-MD/", env!("CARGO_PKG_VERSION")));
    }

    let resp = match prepare_custom_body(
        &cfg.custom_body,
        &headers,
        post_param,
        &filename,
        ext,
        mime,
        bytes,
    ) {
        CustomBodyPayload::MultipartFields(extra_fields) => {
            static BOUNDARY_SEQ: AtomicU32 = AtomicU32::new(1);
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis();
            let mut seq = BOUNDARY_SEQ.fetch_add(1, Ordering::Relaxed);
            let mut boundary = format!("----VeloMdBoundary{now_ms:016x}{seq:08x}");
            while bytes
                .windows(boundary.len())
                .any(|w| w == boundary.as_bytes())
            {
                seq = seq.wrapping_add(1);
                boundary = format!("----VeloMdBoundary{now_ms:016x}{seq:08x}");
            }
            let multipart_bytes =
                build_multipart_form_body(&boundary, &extra_fields, post_param, &filename, mime, bytes);
            for (hk, hv) in &headers {
                if !hk.eq_ignore_ascii_case("content-type") {
                    req = req.set(hk, hv);
                }
            }
            req.set(
                "Content-Type",
                &format!("multipart/form-data; boundary={boundary}"),
            )
            .send_bytes(&multipart_bytes)
            .map_err(|e| format_ureq_error("自定义 Web 图床", e))?
        }
        CustomBodyPayload::RawBody {
            body,
            default_content_type,
        } => {
            let has_ct = headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));
            for (hk, hv) in &headers {
                req = req.set(hk, hv);
            }
            if !has_ct {
                req = req.set("Content-Type", default_content_type);
            }
            req.send_string(&body)
                .map_err(|e| format_ureq_error("自定义 Web 图床", e))?
        }
    };

    let resp_text = resp
        .into_string()
        .map_err(|e| format!("读取自定义 Web 图床响应失败: {e}"))?;
    extract_url_from_web_response(&resp_text, &cfg.json_path, &api_url)
}

// ------------------------------------------------------------------ 纯 Rust 密码学与时间原语

/// RFC 3174 / FIPS 180-4 SHA-1 摘要。
pub fn sha1_digest(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(((data.len() + 9 + 63) / 64) * 64);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in padded.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDCu32),
                _ => (b ^ c ^ d, 0xCA62_C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

pub fn sha1_hex(data: &[u8]) -> String {
    bytes_to_lower_hex(&sha1_digest(data))
}

/// RFC 2104 HMAC-SHA1（返回 20 字节原始摘要）。
pub fn hmac_sha1(key: &[u8], message: &[u8]) -> [u8; 20] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha1_digest(key);
        k_block[..20].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = Vec::with_capacity(64 + message.len());
    for &b in &k_block {
        ipad.push(b ^ 0x36);
    }
    ipad.extend_from_slice(message);
    let inner = sha1_digest(&ipad);

    let mut opad = [0u8; 84];
    for i in 0..64 {
        opad[i] = k_block[i] ^ 0x5C;
    }
    opad[64..84].copy_from_slice(&inner);
    sha1_digest(&opad)
}

pub fn hmac_sha1_hex(key: &[u8], message: &[u8]) -> String {
    bytes_to_lower_hex(&hmac_sha1(key, message))
}

fn bytes_to_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// 标准 RFC 4648 Base64 编码。
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push('=');
    }
    out
}

/// 将 UNIX 秒时间戳格式化为标准 HTTP RFC 1123 GMT 字符串（如 `"Tue, 14 Nov 2023 22:13:20 GMT"`）。
pub fn rfc1123_gmt(unix_secs: u64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = (unix_secs / 86_400) as i64;
    let rem = unix_secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    let wday = ((days + 4).rem_euclid(7)) as usize;
    let month_name = MONTHS[(month.saturating_sub(1) as usize).min(11)];
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        DAYS[wday], day, month_name, year, hour, minute, second
    )
}

/// Howard Hinnant `civil_from_days`：零依赖将 UNIX 天数转为公历 `(年, 月, 日)`。
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_fips_180_4_vectors() {
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn hmac_sha1_matches_rfc_2202_vectors() {
        assert_eq!(
            hmac_sha1_hex(&[0x0b; 20], b"Hi There"),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        assert_eq!(
            hmac_sha1_hex(b"Jefe", b"what do ya want for nothing?"),
            "effcdf6ae5eb2fa2d27416d5f184df9c259a7c79"
        );
    }

    #[test]
    fn rfc1123_gmt_formats_known_epochs() {
        assert_eq!(rfc1123_gmt(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(rfc1123_gmt(1_700_000_000), "Tue, 14 Nov 2023 22:13:20 GMT");
    }

    #[test]
    fn tencent_cos_v5_signature_and_region_normalization() {
        assert_eq!(
            normalize_tencent_bucket_region(
                "icfh-imgs-1313391192",
                "https://cos.ap-nanjing.myqcloud.com/"
            ),
            ("icfh-imgs-1313391192".to_owned(), "ap-nanjing".to_owned())
        );
        assert_eq!(
            normalize_tencent_bucket_region(
                "icfh-imgs-1313391192.cos.ap-nanjing.myqcloud.com",
                ""
            ),
            ("icfh-imgs-1313391192".to_owned(), "ap-nanjing".to_owned())
        );

        let key_time = "1557989151;1557996351";
        let auth = build_tencent_cos_authorization(
            "AKID_TEST",
            "SECRET_TEST",
            "PUT",
            "/images/test.png",
            "examplebucket-1250000000.cos.ap-nanjing.myqcloud.com",
            key_time,
        );
        assert!(auth.starts_with("q-sign-algorithm=sha1&q-ak=AKID_TEST&q-sign-time=1557989151;1557996351&q-key-time=1557989151;1557996351&q-header-list=host&q-url-param-list=&q-signature="));
        let sig = auth.rsplit("q-signature=").next().unwrap();
        assert_eq!(sig.len(), 40);
        // 交叉核验：SignKey 必须以 40 字符十六进制 ASCII 串作为二阶段 HMAC 密钥
        let sign_key_hex = hmac_sha1_hex(b"SECRET_TEST", key_time.as_bytes());
        let http_hash = sha1_hex(
            b"put\n/images/test.png\n\nhost=examplebucket-1250000000.cos.ap-nanjing.myqcloud.com\n",
        );
        let sts = format!("sha1\n{key_time}\n{http_hash}\n");
        let expected_sig = hmac_sha1_hex(sign_key_hex.as_bytes(), sts.as_bytes());
        assert_eq!(sig, expected_sig);
    }

    #[test]
    fn aliyun_oss_v1_signature_and_endpoint_normalization() {
        assert_eq!(
            normalize_aliyun_endpoint("my-bucket", "oss-cn-hangzhou"),
            "oss-cn-hangzhou.aliyuncs.com"
        );
        assert_eq!(
            normalize_aliyun_endpoint("my-bucket", "https://my-bucket.oss-cn-shanghai.aliyuncs.com/"),
            "oss-cn-shanghai.aliyuncs.com"
        );

        let auth = build_aliyun_oss_authorization(
            "LTAI123",
            "SECRET456",
            "PUT",
            "image/png",
            "Tue, 14 Nov 2023 22:13:20 GMT",
            "my-bucket",
            "images/demo.png",
        );
        let expected_mac = hmac_sha1(
            b"SECRET456",
            b"PUT\n\nimage/png\nTue, 14 Nov 2023 22:13:20 GMT\n/my-bucket/images/demo.png",
        );
        let expected_auth = format!("OSS LTAI123:{}", base64_encode(&expected_mac));
        assert_eq!(auth, expected_auth);
    }

    #[test]
    fn github_public_url_supports_default_and_cdn_templates() {
        let mut cfg = GithubBedConfig::default();
        cfg.owner = "yijinglab".to_owned();
        cfg.repo = "img-host".to_owned();
        cfg.branch = "main".to_owned();
        assert_eq!(
            build_github_public_url(&cfg, "images/a.png"),
            "https://raw.githubusercontent.com/yijinglab/img-host/main/images/a.png"
        );
        cfg.custom_domain = "https://cdn.jsdelivr.net/gh/{owner}/{repo}@{branch}/{path}".to_owned();
        assert_eq!(
            build_github_public_url(&cfg, "images/a.png"),
            "https://cdn.jsdelivr.net/gh/yijinglab/img-host@main/images/a.png"
        );
        cfg.custom_domain = "https://img.example.com/".to_owned();
        assert_eq!(
            build_github_public_url(&cfg, "images/a.png"),
            "https://img.example.com/images/a.png"
        );
    }

    #[test]
    fn tiny_test_png_is_valid_png() {
        let bytes = tiny_test_png_bytes();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(image::load_from_memory(&bytes).is_ok());
    }

    #[test]
    fn cos_and_oss_public_url_appends_optional_url_suffix() {
        assert_eq!(
            build_cos_or_oss_public_url_with_suffix(
                "",
                "icfh-imgs-1313391192.cos.ap-nanjing.myqcloud.com",
                "images/demo.png",
                "?imageMogr2/format/webp",
            ),
            "https://icfh-imgs-1313391192.cos.ap-nanjing.myqcloud.com/images/demo.png?imageMogr2/format/webp"
        );
        assert_eq!(
            build_cos_or_oss_public_url_with_suffix(
                "https://cdn.example.com/",
                "my-bucket.oss-cn-hangzhou.aliyuncs.com",
                "images/demo.png",
                "!watermark",
            ),
            "https://cdn.example.com/images/demo.png!watermark"
        );
        assert_eq!(
            build_cos_or_oss_public_url_with_suffix(
                "",
                "my-bucket.oss-cn-hangzhou.aliyuncs.com",
                "images/demo.png",
                "   ",
            ),
            "https://my-bucket.oss-cn-hangzhou.aliyuncs.com/images/demo.png"
        );
    }

    #[test]
    fn custom_web_headers_json_path_and_multipart_builder() {
        let h_json = parse_custom_headers(r#"{"Authorization": "Bearer abc", "X-Num": 42}"#);
        assert_eq!(
            h_json,
            vec![
                ("Authorization".to_owned(), "Bearer abc".to_owned()),
                ("X-Num".to_owned(), "42".to_owned()),
            ]
        );
        let h_kv = parse_custom_headers("Authorization: Bearer xyz; X-API-Key: k123");
        assert_eq!(
            h_kv,
            vec![
                ("Authorization".to_owned(), "Bearer xyz".to_owned()),
                ("X-API-Key".to_owned(), "k123".to_owned()),
            ]
        );

        let lsky_resp = r#"{"status":true,"data":{"links":{"url":"https://img.example.com/2026/a.png"}}}"#;
        assert_eq!(
            extract_url_from_web_response(lsky_resp, "data.links.url", "https://img.example.com/api/v1/upload")
                .unwrap(),
            "https://img.example.com/2026/a.png"
        );
        assert_eq!(
            extract_url_from_web_response(lsky_resp, "", "https://img.example.com/api/v1/upload")
                .unwrap(),
            "https://img.example.com/2026/a.png"
        );

        let tg_resp = r#"[{"src":"/file/abc123.png"}]"#;
        assert_eq!(
            extract_url_from_web_response(tg_resp, "$[0].src", "https://cf-img.example.com/upload")
                .unwrap(),
            "https://cf-img.example.com/file/abc123.png"
        );
        assert_eq!(
            extract_url_from_web_response(
                "https://plain.example.com/pic.png",
                "",
                "https://plain.example.com/up"
            )
            .unwrap(),
            "https://plain.example.com/pic.png"
        );

        let body = build_multipart_form_body(
            "BOUND",
            &[("strategy_id".to_owned(), "1".to_owned())],
            "file",
            "demo.png",
            "image/png",
            b"PNGDATA",
        );
        let s = String::from_utf8(body).unwrap();
        assert!(s.contains("Content-Disposition: form-data; name=\"strategy_id\"\r\n\r\n1\r\n"));
        assert!(s.contains("Content-Disposition: form-data; name=\"file\"; filename=\"demo.png\"\r\nContent-Type: image/png\r\n\r\nPNGDATA\r\n--BOUND--\r\n"));
    }
}
