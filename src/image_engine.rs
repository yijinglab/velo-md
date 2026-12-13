//! 高性能渐进式图片加载引擎：
//!
//! 1. **0-CLS 零解码头部探测**（`< 0.02 ms`）：通过 `image::ImageReader::with_guessed_format`
//!    读取文件头魔数与尺寸（兼容扩展名与真实格式不一致的截图），零像素解压即确定精确宽高比；
//! 2. **两阶段渐进式解码（LQIP 预览 -> Bicubic CatmullRom 高清 Retina BGRA）**：
//!    大截图先输出 `128px` 极速 BGRA 预览消除白框闪烁，再平滑替换为贴合屏幕物理像素的锐利 BGRA 位图；
//! 3. **128 MiB 字节预算全局 LRU 缓存 + 零拷贝 `memmap2` 读取 + 解压炸弹护栏**：
//!    避免 4K/8K 原图堆满显存，确保千图长文 120Hz 丝滑不卡顿；
//! 4. **全路径兼容**：原生支持 Windows 绝对路径（含空格与中文，如
//!    `F:\我的坚果云\Typora\MSF 3rd\1554871479817.png`）、相对路径、`file://`、`%20` 编码与 `data:image/...;base64,...`。

use std::fs::{self, File};
use std::hash::{BuildHasher, Hasher};
use std::io::{BufReader, Cursor, Read};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, ImageFormat, ImageReader, Limits, RgbaImage};
use lru::LruCache;
use memmap2::Mmap;
use parking_lot::Mutex;

/// 全局高清 BGRA 位图缓存字节预算（128 MiB），防止百张 4K 截图撑爆内存。
const IMAGE_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
/// 缓存最大条数上限（配合字节预算双重护栏）。
const IMAGE_CACHE_MAX_ENTRIES: usize = 256;
/// 轻量头部元数据缓存条数（每条仅 ~48 字节，可常驻 2048 张图元数据）。
const META_CACHE_CAP: usize = 2048;
/// 第一阶段渐进式预览最大宽度（像素）。
const PREVIEW_MAX_WIDTH: u32 = 128;
/// 单张远程网络图片拉取体积硬上限（32 MiB），防止恶意超长流打爆内存。
const MAX_REMOTE_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

/// 解析后的图片来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageSource {
    LocalFile(PathBuf),
    DataUri(Vec<u8>),
    RemoteUrl(String),
}

/// 零解码头部探测产物。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageMeta {
    pub orig_w: u32,
    pub orig_h: u32,
    pub file_bytes: u64,
    pub format_label: &'static str,
}

/// 渐进式图像质量阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ImageQuality {
    /// 第一阶段：128px 极速渐进预览（毫秒级上屏，彻底告别空白占位框）。
    Preview,
    /// 第二阶段：按显示尺寸 × 屏幕缩放因子精确重采样的锐利 Retina BGRA 位图。
    Full,
}

/// 单张动图（GIF / Animated WebP）最大解码帧数上限，防超长动图撑爆内存。
const MAX_ANIM_FRAMES: usize = 64;
/// 动图单帧最大缩放宽度（像素）。
const MAX_ANIM_WIDTH: u32 = 800;

/// 单帧已转为 BGRA8 的动图帧及其帧间隔（毫秒）。
#[derive(Clone)]
pub struct AnimatedFrame {
    pub bgra: Vec<u8>,
    pub delay_ms: u32,
}

/// 已转为 GPUI 原生 `BGRA8` 字节序的解码位图。
#[derive(Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub orig_w: u32,
    pub orig_h: u32,
    pub file_bytes: u64,
    pub format_label: &'static str,
    pub quality: ImageQuality,
    pub decode_ms: f64,
    /// GPUI 纹理字节流（`width * height * 4`，已原地完成 `RGBA -> BGRA` 翻转）。
    pub bgra: Arc<Vec<u8>>,
    /// 多帧动图序列（仅多帧 GIF / Animated WebP 非空；静态图恒为 `None` 零额外开销）。
    pub anim_frames: Option<Arc<Vec<AnimatedFrame>>>,
}

impl DecodedImage {
    fn byte_cost(&self) -> usize {
        match &self.anim_frames {
            Some(frames) => frames.iter().map(|f| f.bgra.len()).sum::<usize>().max(self.bgra.len()),
            None => self.bgra.len(),
        }
    }
}

/// 第一阶段渐进输出：含可立即上屏的预览（或小图直出高清）与待第二阶段重采样的原始 RGBA。
pub struct IntermediateDecode {
    pub image: DecodedImage,
    pub pending_rgba: Option<RgbaImage>,
    pub orig_w: u32,
    pub orig_h: u32,
    pub file_bytes: u64,
    pub format_label: &'static str,
    pub decode_ms: f64,
}

struct ByteBudgetCache {
    lru: LruCache<u64, Arc<DecodedImage>>,
    total_bytes: usize,
}

impl ByteBudgetCache {
    fn new() -> Self {
        let cap = NonZeroUsize::new(IMAGE_CACHE_MAX_ENTRIES).unwrap_or(NonZeroUsize::MIN);
        Self {
            lru: LruCache::new(cap),
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: &u64) -> Option<Arc<DecodedImage>> {
        self.lru.get(key).cloned()
    }

    fn insert(&mut self, key: u64, entry: Arc<DecodedImage>) {
        let new_bytes = entry.byte_cost();
        if let Some(prev) = self.lru.pop(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.byte_cost());
        }
        while self.total_bytes + new_bytes > IMAGE_CACHE_MAX_BYTES {
            let Some((_, evicted)) = self.lru.pop_lru() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.byte_cost());
        }
        if let Some((_, displaced)) = self.lru.push(key, entry) {
            self.total_bytes = self.total_bytes.saturating_sub(displaced.byte_cost());
        }
        self.total_bytes = self.total_bytes.saturating_add(new_bytes);
    }
}

fn hasher() -> &'static ahash::RandomState {
    static H: OnceLock<ahash::RandomState> = OnceLock::new();
    H.get_or_init(|| {
        ahash::RandomState::with_seeds(0x517C_C1B7, 0x2722_0A95, 0x9E37_79B9, 0xBF58_476D)
    })
}

fn pixel_cache() -> &'static Mutex<ByteBudgetCache> {
    static CACHE: OnceLock<Mutex<ByteBudgetCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ByteBudgetCache::new()))
}

fn meta_cache() -> &'static Mutex<LruCache<u64, Result<ImageMeta, String>>> {
    static CACHE: OnceLock<Mutex<LruCache<u64, Result<ImageMeta, String>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let cap = NonZeroUsize::new(META_CACHE_CAP).unwrap_or(NonZeroUsize::MIN);
        Mutex::new(LruCache::new(cap))
    })
}

/// 解析 Markdown / HTML 图片路径：兼容 Windows 盘符路径（含空格与中文）、相对路径、`file://`、`%20` 编码与 `data:` URI。
pub fn resolve_image_source(
    raw_src: &str,
    doc_path: Option<&Path>,
    workspace_dir: Option<&Path>,
) -> ImageSource {
    let trimmed = raw_src
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim();

    if trimmed.is_empty() {
        return ImageSource::LocalFile(PathBuf::new());
    }

    if let Some(bytes) = decode_data_uri_image(trimmed) {
        return ImageSource::DataUri(bytes);
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return ImageSource::RemoteUrl(trimmed.to_owned());
    }
    // 兼容网页/Markdown 中的协议相对外链（如 `//cdn.example.com/a.png`），自动补全 `https:`。
    if trimmed.starts_with("//") && !trimmed.starts_with("///") {
        if let Some(authority) = trimmed[2..].split('/').next() {
            if authority.contains('.') && !authority.contains('\\') {
                return ImageSource::RemoteUrl(format!("https:{trimmed}"));
            }
        }
    }

    // 剥离 `file:///` 或 `file://` URI 前缀（如 `file:///F:/%E6%88%91.../1.png`）。
    let stripped = if let Some(rest) = strip_ascii_prefix_ci(trimmed, "file:///") {
        if is_windows_drive_path(rest) {
            rest
        } else if cfg!(windows) {
            rest
        } else {
            // Unix 绝对路径保留前导 `/`
            &trimmed["file://".len()..]
        }
    } else if let Some(rest) = strip_ascii_prefix_ci(trimmed, "file://") {
        rest
    } else {
        trimmed
    };

    let decoded = percent_decode_utf8(stripped);

    // 1) Windows 盘符绝对路径（如 `F:\我的坚果云\Typora\MSF 3rd\1554871479817.png`）或 UNC 路径
    if is_windows_drive_path(stripped) || stripped.starts_with("\\\\") {
        let direct = PathBuf::from(stripped);
        if direct.exists() {
            return ImageSource::LocalFile(direct);
        }
        if decoded != stripped {
            let dec_path = PathBuf::from(&decoded);
            if dec_path.exists() {
                return ImageSource::LocalFile(dec_path);
            }
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(wsl) = windows_drive_to_wsl_path(&decoded) {
                if wsl.exists() {
                    return ImageSource::LocalFile(wsl);
                }
            }
            if let Some(wsl) = windows_drive_to_wsl_path(stripped) {
                if wsl.exists() {
                    return ImageSource::LocalFile(wsl);
                }
            }
        }
        return ImageSource::LocalFile(if decoded != stripped {
            PathBuf::from(decoded)
        } else {
            direct
        });
    }

    // 2) Unix 绝对路径
    let as_path = Path::new(stripped);
    if as_path.is_absolute() {
        if as_path.exists() {
            return ImageSource::LocalFile(as_path.to_path_buf());
        }
        let dec_path = PathBuf::from(&decoded);
        if dec_path.exists() {
            return ImageSource::LocalFile(dec_path);
        }
        return ImageSource::LocalFile(as_path.to_path_buf());
    }

    // 3) 相对路径：优先相对当前文档目录，其次相对工作区目录，最后相对当前进程目录。
    let rel_raw = normalize_rel_separators(stripped);
    let rel_dec = normalize_rel_separators(&decoded);

    let mut bases: Vec<&Path> = Vec::with_capacity(2);
    if let Some(parent) = doc_path.and_then(Path::parent) {
        if !parent.as_os_str().is_empty() {
            bases.push(parent);
        }
    }
    if let Some(ws) = workspace_dir {
        bases.push(ws);
    }

    for base in &bases {
        let cand = base.join(&rel_raw);
        if cand.exists() {
            return ImageSource::LocalFile(cand);
        }
        if rel_dec != rel_raw {
            let cand_dec = base.join(&rel_dec);
            if cand_dec.exists() {
                return ImageSource::LocalFile(cand_dec);
            }
        }
    }

    let cwd_cand = PathBuf::from(&rel_raw);
    if cwd_cand.exists() {
        return ImageSource::LocalFile(cwd_cand);
    }
    if rel_dec != rel_raw {
        let cwd_dec = PathBuf::from(&rel_dec);
        if cwd_dec.exists() {
            return ImageSource::LocalFile(cwd_dec);
        }
    }

    if let Some(first_base) = bases.first() {
        ImageSource::LocalFile(first_base.join(&rel_dec))
    } else {
        ImageSource::LocalFile(PathBuf::from(rel_dec))
    }
}

/// 头部元数据缓存键（与目标缩放宽度无关）。
pub fn meta_key(source: &ImageSource) -> u64 {
    let mut h = hasher().build_hasher();
    match source {
        ImageSource::LocalFile(p) => {
            h.write_u8(1);
            h.write(p.to_string_lossy().as_bytes());
        }
        ImageSource::DataUri(bytes) => {
            h.write_u8(2);
            h.write_usize(bytes.len());
            let head = bytes.len().min(256);
            h.write(&bytes[..head]);
            if bytes.len() > 256 {
                h.write(&bytes[bytes.len() - 64..]);
            }
        }
        ImageSource::RemoteUrl(url) => {
            h.write_u8(3);
            h.write(url.as_bytes());
        }
    }
    h.finish()
}

/// 像素位图缓存键：把目标宽度按 128px 档位量化，窗口微调时直接复用已解码纹理。
pub fn image_key(source: &ImageSource, target_px_w: u32) -> u64 {
    let bucket = target_px_w.clamp(128, 2560).div_ceil(128) * 128;
    let mut h = hasher().build_hasher();
    h.write_u64(meta_key(source));
    h.write_u32(bucket);
    h.finish()
}

/// 同步查询已缓存的头部元数据（零阻塞，供首帧 0-CLS 精确行高估算）。
pub fn lookup_meta(mkey: u64) -> Option<Result<ImageMeta, String>> {
    meta_cache().lock().get(&mkey).cloned()
}

/// 清除单张图的元数据与失败缓存（用户点击「重试」时调用）。
pub fn invalidate_meta(mkey: u64) {
    let _ = meta_cache().lock().pop(&mkey);
}

/// 清除指定图片来源的元数据与远程磁盘缓存（供点击「重试」强制重新拉取网络图片）。
pub fn invalidate_source_cache(source: &ImageSource) {
    invalidate_meta(meta_key(source));
    if let ImageSource::RemoteUrl(url) = source {
        let (h1, _) = remote_url_hashes(url);
        let _guard = remote_fetch_locks()[(h1 as usize) & 31].lock();
        let path = remote_cache_file_path(url);
        let _ = fs::remove_file(path);
    }
}

/// 将刚上传至云端图床的原始图片字节直接预写入本地远程磁盘缓存，避免替换链接后二次下载闪烁。
pub fn seed_remote_cache(url: &str, bytes: &[u8]) {
    if url.trim().is_empty() || bytes.is_empty() {
        return;
    }
    let (h1, _) = remote_url_hashes(url);
    let _guard = remote_fetch_locks()[(h1 as usize) & 31].lock();
    let path = remote_cache_file_path(url);
    if let Some(parent) = path.parent() {
        if fs::create_dir_all(parent).is_ok() {
            let _ = write_file_atomic(&path, bytes);
        }
    }
}

/// 清空远程网络图片磁盘缓存目录并返回删除的文件数量（供「设置 -> 存储与临时目录」调用）。
pub fn clear_remote_disk_cache() -> usize {
    let dir = remote_cache_dir();
    let mut removed = 0usize;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && fs::remove_file(&p).is_ok() {
                removed += 1;
            }
        }
    }
    meta_cache().lock().clear();
    removed
}

/// 统计远程网络图片磁盘缓存目录的 `(文件数量, 总字节数)`，供设置面板存储页展示。
pub fn remote_disk_cache_stats() -> (usize, u64) {
    let dir = remote_cache_dir();
    let mut count = 0usize;
    let mut bytes = 0u64;
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    count += 1;
                    bytes = bytes.saturating_add(meta.len());
                }
            }
        }
    }
    (count, bytes)
}

/// 同步查询 128 MiB 全局 LRU 中的已解码 BGRA 位图（回滚视口时 0.001ms 零闪烁直出）。
pub fn lookup_cached(key: u64) -> Option<Arc<DecodedImage>> {
    pixel_cache().lock().get(&key)
}

/// 查询当前全局图片像素缓存占用（条数、总字节数）。
#[cfg(test)]
pub fn cache_stats() -> (usize, usize) {
    let guard = pixel_cache().lock();
    (guard.lru.len(), guard.total_bytes)
}

/// 按原始分辨率、容器上限与可选 HTML `width`/`zoom` 提示计算自然逻辑显示尺寸。
pub fn compute_logical_size(
    orig_w: u32,
    orig_h: u32,
    max_w: f32,
    max_h: f32,
    width_hint: Option<f32>,
) -> (f32, f32) {
    let ow = orig_w.max(1) as f32;
    let oh = orig_h.max(1) as f32;
    let aspect = ow / oh;

    let mut lw = match width_hint {
        Some(v) if (0.05..=1.0).contains(&v) => ow * v,
        Some(v) if v > 1.0 => v,
        _ => ow,
    };
    let mut lh = lw / aspect;

    let safe_max_w = max_w.max(120.0);
    let safe_max_h = max_h.max(120.0);
    if lw > safe_max_w {
        let s = safe_max_w / lw;
        lw *= s;
        lh *= s;
    }
    if lh > safe_max_h {
        let s = safe_max_h / lh;
        lw *= s;
        lh *= s;
    }
    (lw.max(24.0), lh.max(24.0))
}

/// Stage 0：极速头部尺寸探测（只读文件头魔数与尺寸，不解压任何像素）。
pub fn probe_metadata(source: &ImageSource) -> Result<ImageMeta, String> {
    let mkey = meta_key(source);
    if let Some(hit) = meta_cache().lock().get(&mkey).cloned() {
        return hit;
    }

    let result = match source {
        ImageSource::RemoteUrl(url) => {
            ensure_remote_cached_file(url).and_then(|path| probe_file_meta(&path))
        }
        ImageSource::DataUri(bytes) => probe_bytes_meta(bytes),
        ImageSource::LocalFile(path) => probe_file_meta(path),
    };

    meta_cache().lock().put(mkey, result.clone());
    result
}

/// Stage 1：零拷贝 `mmap` 解码并立即产出第一阶段渐进式位图。
///
/// - 小图（`<= 480×480` 或总像素 `<= 360k`）直接完成 `Full` BGRA 并入缓存（`pending_rgba = None`）；
/// - 大图立即返回 `<= 128px` 极速 `Preview` BGRA 供主线程首帧上屏，并附带 `pending_rgba` 供 Stage 2 后台锐化重采样。
pub fn decode_stage_first(
    key: u64,
    source: &ImageSource,
    target_px_w: u32,
) -> Result<IntermediateDecode, String> {
    let started = Instant::now();

    if let Some(cached) = lookup_cached(key) {
        return Ok(IntermediateDecode {
            orig_w: cached.orig_w,
            orig_h: cached.orig_h,
            file_bytes: cached.file_bytes,
            format_label: cached.format_label,
            decode_ms: started.elapsed().as_secs_f64() * 1000.0,
            image: (*cached).clone(),
            pending_rgba: None,
        });
    }

    let clamped_target = target_px_w.clamp(128, 2560);

    // 动图快速通道（仅 GIF / Animated WebP）：完整解码多帧 BGRA 供 GPUI 原生 GPU 播放。
    if let Some(anim) = try_decode_animated_source(source, clamped_target, started) {
        let mkey = meta_key(source);
        meta_cache().lock().put(
            mkey,
            Ok(ImageMeta {
                orig_w: anim.orig_w,
                orig_h: anim.orig_h,
                file_bytes: anim.file_bytes,
                format_label: anim.format_label,
            }),
        );
        pixel_cache().lock().insert(key, Arc::new(anim.clone()));
        return Ok(IntermediateDecode {
            orig_w: anim.orig_w,
            orig_h: anim.orig_h,
            file_bytes: anim.file_bytes,
            format_label: anim.format_label,
            decode_ms: anim.decode_ms,
            image: anim,
            pending_rgba: None,
        });
    }

    let (rgba, format_label, file_bytes) = match source {
        ImageSource::RemoteUrl(url) => {
            let cached_path = ensure_remote_cached_file(url)?;
            decode_file_to_rgba(&cached_path)?
        }
        ImageSource::DataUri(bytes) => decode_bytes_to_rgba(bytes)?,
        ImageSource::LocalFile(path) => decode_file_to_rgba(path)?,
    };

    let (orig_w, orig_h) = rgba.dimensions();
    let mkey = meta_key(source);
    meta_cache().lock().put(
        mkey,
        Ok(ImageMeta {
            orig_w,
            orig_h,
            file_bytes,
            format_label,
        }),
    );

    let is_small = (orig_w <= 480 && orig_h <= 480)
        || (orig_w <= clamped_target && u64::from(orig_w) * u64::from(orig_h) <= 360_000);

    if is_small {
        let final_img = if orig_w > clamped_target {
            let new_h = ((u64::from(orig_h) * u64::from(clamped_target)) / u64::from(orig_w.max(1)))
                .max(1) as u32;
            image::imageops::resize(&rgba, clamped_target, new_h, FilterType::CatmullRom)
        } else {
            rgba
        };
        let (fw, fh) = final_img.dimensions();
        let bgra = rgba_to_bgra(final_img.into_raw());
        let decode_ms = started.elapsed().as_secs_f64() * 1000.0;
        let decoded = DecodedImage {
            width: fw,
            height: fh,
            orig_w,
            orig_h,
            file_bytes,
            format_label,
            quality: ImageQuality::Full,
            decode_ms,
            bgra: Arc::new(bgra),
            anim_frames: None,
        };
        pixel_cache().lock().insert(key, Arc::new(decoded.clone()));
        return Ok(IntermediateDecode {
            image: decoded,
            pending_rgba: None,
            orig_w,
            orig_h,
            file_bytes,
            format_label,
            decode_ms,
        });
    }

    // 大图先输出 128px 极速渐进预览（Triangle 仅需 ~0.2ms），消除空白等待。
    let prev_w = orig_w.min(PREVIEW_MAX_WIDTH).max(1);
    let prev_h = ((u64::from(orig_h) * u64::from(prev_w)) / u64::from(orig_w.max(1))).max(1) as u32;
    let preview_rgba = image::imageops::resize(&rgba, prev_w, prev_h, FilterType::Triangle);
    let preview_bgra = rgba_to_bgra(preview_rgba.into_raw());
    let decode_ms = started.elapsed().as_secs_f64() * 1000.0;

    let preview = DecodedImage {
        width: prev_w,
        height: prev_h,
        orig_w,
        orig_h,
        file_bytes,
        format_label,
        quality: ImageQuality::Preview,
        decode_ms,
        bgra: Arc::new(preview_bgra),
        anim_frames: None,
    };

    Ok(IntermediateDecode {
        image: preview,
        pending_rgba: Some(rgba),
        orig_w,
        orig_h,
        file_bytes,
        format_label,
        decode_ms,
    })
}

/// Stage 2：对大图执行 Bicubic `CatmullRom` 高清 Retina 重采样与 BGRA 转换，并写入 128 MiB 全局 LRU。
pub fn finish_stage_full(
    key: u64,
    inter: IntermediateDecode,
    target_px_w: u32,
) -> Arc<DecodedImage> {
    let Some(rgba) = inter.pending_rgba else {
        return Arc::new(inter.image);
    };

    let t0 = Instant::now();
    let clamped_target = target_px_w.clamp(128, 2560);
    let (orig_w, orig_h) = (inter.orig_w.max(1), inter.orig_h.max(1));
    let final_img = if orig_w > clamped_target {
        let new_h = ((u64::from(orig_h) * u64::from(clamped_target)) / u64::from(orig_w)).max(1)
            as u32;
        image::imageops::resize(&rgba, clamped_target, new_h, FilterType::CatmullRom)
    } else {
        rgba
    };
    let (fw, fh) = final_img.dimensions();
    let bgra = rgba_to_bgra(final_img.into_raw());
    let total_ms = inter.decode_ms + t0.elapsed().as_secs_f64() * 1000.0;

    let decoded = Arc::new(DecodedImage {
        width: fw,
        height: fh,
        orig_w: inter.orig_w,
        orig_h: inter.orig_h,
        file_bytes: inter.file_bytes,
        format_label: inter.format_label,
        quality: ImageQuality::Full,
        decode_ms: total_ms,
        bgra: Arc::new(bgra),
        anim_frames: None,
    });

    pixel_cache().lock().insert(key, decoded.clone());
    decoded
}

/// 格式化文件大小（如 `1.42 MB`、`384 KB`）。
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

// ------------------------------------------------------------ 远程网络图片拉取与磁盘缓存

fn remote_http_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(20))
            .redirects(5)
            .build()
    })
}

fn remote_fetch_locks() -> &'static [Mutex<()>; 32] {
    static LOCKS: OnceLock<[Mutex<()>; 32]> = OnceLock::new();
    LOCKS.get_or_init(|| std::array::from_fn(|_| Mutex::new(())))
}

fn remote_cache_dir() -> PathBuf {
    crate::settings::effective_temp_dir().join("velo-md-remote-images")
}

fn remote_url_hashes(url: &str) -> (u64, u64) {
    static H2: OnceLock<ahash::RandomState> = OnceLock::new();
    let h2_state = H2.get_or_init(|| {
        ahash::RandomState::with_seeds(0xC2B2_AE35, 0x85EB_CA6B, 0x27D4_EB2F, 0x1656_67B1)
    });
    let mut a = hasher().build_hasher();
    a.write(url.as_bytes());
    let mut b = h2_state.build_hasher();
    b.write(url.as_bytes());
    (a.finish(), b.finish())
}

fn remote_cache_file_path(url: &str) -> PathBuf {
    let (h1, h2) = remote_url_hashes(url);
    remote_cache_dir().join(format!("img-{h1:016x}{h2:016x}.bin"))
}

/// 规范化远程图片 HTTP(S) URL：保留合法 ASCII URL 结构，仅对未编码空格与非 ASCII 字节做百分比编码，
/// 避免含中文文件名或空格的 COS/OSS/GitHub 外链解析失败。
pub fn normalize_http_url(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let trimmed = raw.trim();
    let mut out = String::with_capacity(trimmed.len() + 16);
    for &b in trimmed.as_bytes() {
        if b == b' ' {
            out.push_str("%20");
        } else if b >= 0x80 || b < 0x20 || b == b'"' || b == b'<' || b == b'>' {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        } else {
            out.push(b as char);
        }
    }
    out
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = target.with_extension(format!("tmp-{seq}"));
    fs::write(&tmp, bytes)?;
    if fs::rename(&tmp, target).is_err() {
        fs::write(target, bytes)?;
        let _ = fs::remove_file(&tmp);
    }
    Ok(())
}

/// 单飞并发去重拉取远程图片并落盘至 `<effective_temp_dir>/velo-md-remote-images/`：
/// Stage 0 尺寸探测、Stage 1 渐进解码与 2400px 灯箱放大共享同一本地缓存文件，绝不重复下载。
fn ensure_remote_cached_file(url: &str) -> Result<PathBuf, String> {
    let (h1, _) = remote_url_hashes(url);
    let _guard = remote_fetch_locks()[(h1 as usize) & 31].lock();

    let cache_path = remote_cache_file_path(url);
    if cache_path.is_file() {
        if let Ok(meta) = fs::metadata(&cache_path) {
            if meta.len() > 0 {
                return Ok(cache_path);
            }
        }
    }

    let dir = remote_cache_dir();
    fs::create_dir_all(&dir).map_err(|e| format!("无法创建网络图片缓存目录: {e}"))?;

    let req_url = normalize_http_url(url);
    let resp = remote_http_agent()
        .get(&req_url)
        .set(
            "User-Agent",
            concat!(
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Velo-MD/",
                env!("CARGO_PKG_VERSION")
            ),
        )
        .set("Accept", "image/webp,image/apng,image/svg+xml,image/*,*/*;q=0.8")
        .call()
        .map_err(|err| {
            #[allow(unreachable_patterns)]
            match err {
                ureq::Error::Status(code, _) => format!("网络图片请求返回 HTTP {code}: {url}"),
                ureq::Error::Transport(t) => format!("拉取网络图片失败: {t}"),
                other => format!("拉取网络图片失败: {other}"),
            }
        })?;

    let content_type = resp.content_type().to_ascii_lowercase();
    let mut buf = Vec::with_capacity(64 * 1024);
    resp.into_reader()
        .take(MAX_REMOTE_IMAGE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("读取网络图片数据流失败: {e}"))?;

    if buf.is_empty() {
        return Err("网络图片返回空内容（0 字节）".to_owned());
    }
    if buf.len() as u64 > MAX_REMOTE_IMAGE_BYTES {
        return Err("网络图片超过 32 MiB 安全体积上限".to_owned());
    }
    if content_type.starts_with("text/html") && image::guess_format(&buf).is_err() {
        return Err("远程链接返回了 HTML 页面而非图片（可能触发防盗链或需要权限）".to_owned());
    }

    write_file_atomic(&cache_path, &buf).map_err(|e| format!("写入网络图片缓存失败: {e}"))?;
    Ok(cache_path)
}

// ------------------------------------------------------------ 内部解码与路径工具

fn safe_image_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(256 * 1024 * 1024);
    limits
}

fn format_label_of(fmt: Option<ImageFormat>) -> &'static str {
    match fmt {
        Some(ImageFormat::Png) => "PNG",
        Some(ImageFormat::Jpeg) => "JPEG",
        Some(ImageFormat::Gif) => "GIF",
        Some(ImageFormat::WebP) => "WEBP",
        Some(ImageFormat::Bmp) => "BMP",
        Some(ImageFormat::Ico) => "ICO",
        Some(ImageFormat::Tiff) => "TIFF",
        _ => "IMG",
    }
}

fn probe_file_meta(path: &Path) -> Result<ImageMeta, String> {
    if path.as_os_str().is_empty() {
        return Err("图片路径为空".to_owned());
    }
    let file = File::open(path)
        .map_err(|err| format!("未找到或无法读取本地图片 ({err})"))?;
    let file_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_bytes == 0 {
        return Err("图片文件为空（0 字节）".to_owned());
    }
    let reader = BufReader::with_capacity(4096, file);
    let mut guessed = ImageReader::new(reader)
        .with_guessed_format()
        .map_err(|err| format!("无法识别图片头格式: {err}"))?;
    let format_label = format_label_of(guessed.format());
    guessed.limits(safe_image_limits());
    let (orig_w, orig_h) = guessed
        .into_dimensions()
        .map_err(|err| format!("读取图片尺寸失败: {err}"))?;
    if orig_w == 0 || orig_h == 0 {
        return Err("图片尺寸为 0".to_owned());
    }
    Ok(ImageMeta {
        orig_w,
        orig_h,
        file_bytes,
        format_label,
    })
}

fn probe_bytes_meta(bytes: &[u8]) -> Result<ImageMeta, String> {
    if bytes.is_empty() {
        return Err("内嵌图片数据为空".to_owned());
    }
    let mut guessed = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| format!("无法识别内嵌图片格式: {err}"))?;
    let format_label = format_label_of(guessed.format());
    guessed.limits(safe_image_limits());
    let (orig_w, orig_h) = guessed
        .into_dimensions()
        .map_err(|err| format!("读取内嵌图片尺寸失败: {err}"))?;
    Ok(ImageMeta {
        orig_w,
        orig_h,
        file_bytes: bytes.len() as u64,
        format_label,
    })
}

fn decode_file_to_rgba(path: &Path) -> Result<(RgbaImage, &'static str, u64), String> {
    if path.as_os_str().is_empty() {
        return Err("图片路径为空".to_owned());
    }
    let mut file = File::open(path)
        .map_err(|err| format!("未找到或无法打开本地图片 ({err})"))?;
    let file_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file_bytes == 0 {
        return Err("图片文件为空（0 字节）".to_owned());
    }

    // 大图（> 4 MiB）才走零拷贝 mmap，中小截图直接复用已打开句柄顺序读取，避免 Windows 首次 Section 扫描卡顿。
    if file_bytes > 4 * 1024 * 1024 {
        if let Ok(mmap) = unsafe { Mmap::map(&file) } {
            let (rgba, fmt, _) = decode_bytes_to_rgba(&mmap)?;
            return Ok((rgba, fmt, file_bytes));
        }
    }

    let mut raw = Vec::with_capacity(usize::try_from(file_bytes).unwrap_or(0));
    file.read_to_end(&mut raw)
        .map_err(|err| format!("读取图片字节失败: {err}"))?;
    let (rgba, fmt, _) = decode_bytes_to_rgba(&raw)?;
    Ok((rgba, fmt, file_bytes))
}

fn maybe_animated_header(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some(ImageFormat::Gif);
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::WebP);
    }
    None
}

fn try_decode_animated_source(
    source: &ImageSource,
    target_px_w: u32,
    started: Instant,
) -> Option<DecodedImage> {
    let raw_bytes: Vec<u8> = match source {
        ImageSource::DataUri(bytes) => {
            maybe_animated_header(bytes)?;
            bytes.clone()
        }
        ImageSource::LocalFile(path) => {
            let mut file = File::open(path).ok()?;
            let mut hdr = [0u8; 12];
            let n = file.read(&mut hdr).ok()?;
            maybe_animated_header(&hdr[..n])?;
            let file_len = file.metadata().ok()?.len();
            if file_len == 0 || file_len > MAX_REMOTE_IMAGE_BYTES {
                return None;
            }
            let mut buf = Vec::with_capacity(usize::try_from(file_len).unwrap_or(0));
            buf.extend_from_slice(&hdr[..n]);
            file.read_to_end(&mut buf).ok()?;
            buf
        }
        ImageSource::RemoteUrl(url) => {
            let cached = ensure_remote_cached_file(url).ok()?;
            let mut file = File::open(&cached).ok()?;
            let mut hdr = [0u8; 12];
            let n = file.read(&mut hdr).ok()?;
            maybe_animated_header(&hdr[..n])?;
            let file_len = file.metadata().ok()?.len();
            if file_len == 0 || file_len > MAX_REMOTE_IMAGE_BYTES {
                return None;
            }
            let mut buf = Vec::with_capacity(usize::try_from(file_len).unwrap_or(0));
            buf.extend_from_slice(&hdr[..n]);
            file.read_to_end(&mut buf).ok()?;
            buf
        }
    };

    let fmt = maybe_animated_header(&raw_bytes)?;
    let max_w = target_px_w.min(MAX_ANIM_WIDTH).max(128);
    let mut frames_rgba: Vec<(RgbaImage, u32)> = Vec::new();
    let format_label = match fmt {
        ImageFormat::Gif => {
            let dec = GifDecoder::new(Cursor::new(&raw_bytes)).ok()?;
            for frame_res in dec.into_frames().take(MAX_ANIM_FRAMES) {
                let frame = frame_res.ok()?;
                let (num, den) = frame.delay().numer_denom_ms();
                let ms = if den == 0 { 100 } else { (num / den).clamp(20, 2000) };
                frames_rgba.push((frame.into_buffer(), ms));
            }
            "GIF"
        }
        ImageFormat::WebP => {
            let dec = WebPDecoder::new(Cursor::new(&raw_bytes)).ok()?;
            if !dec.has_animation() {
                return None;
            }
            for frame_res in dec.into_frames().take(MAX_ANIM_FRAMES) {
                let frame = frame_res.ok()?;
                let (num, den) = frame.delay().numer_denom_ms();
                let ms = if den == 0 { 100 } else { (num / den).clamp(20, 2000) };
                frames_rgba.push((frame.into_buffer(), ms));
            }
            "WEBP"
        }
        _ => return None,
    };

    if frames_rgba.len() <= 1 {
        return None;
    }

    let (orig_w, orig_h) = frames_rgba[0].0.dimensions();
    if orig_w == 0 || orig_h == 0 {
        return None;
    }
    let (out_w, out_h) = if orig_w > max_w {
        let nh = ((u64::from(orig_h) * u64::from(max_w)) / u64::from(orig_w)).max(1) as u32;
        (max_w, nh)
    } else {
        (orig_w, orig_h)
    };

    let mut anim_frames = Vec::with_capacity(frames_rgba.len());
    for (img, delay_ms) in frames_rgba {
        let resized = if img.dimensions() != (out_w, out_h) {
            image::imageops::resize(&img, out_w, out_h, FilterType::Triangle)
        } else {
            img
        };
        anim_frames.push(AnimatedFrame {
            bgra: rgba_to_bgra(resized.into_raw()),
            delay_ms,
        });
    }
    let first_bgra = anim_frames[0].bgra.clone();
    Some(DecodedImage {
        width: out_w,
        height: out_h,
        orig_w,
        orig_h,
        file_bytes: raw_bytes.len() as u64,
        format_label,
        quality: ImageQuality::Full,
        decode_ms: started.elapsed().as_secs_f64() * 1000.0,
        bgra: Arc::new(first_bgra),
        anim_frames: Some(Arc::new(anim_frames)),
    })
}

fn decode_bytes_to_rgba(bytes: &[u8]) -> Result<(RgbaImage, &'static str, u64), String> {
    if bytes.is_empty() {
        return Err("图片数据为空".to_owned());
    }
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| format!("识别图片格式失败: {err}"))?;
    let format_label = format_label_of(reader.format());
    reader.limits(safe_image_limits());
    let dyn_img = reader
        .decode()
        .map_err(|err| format!("解码 {format_label} 图片失败: {err}"))?;
    Ok((dyn_img.into_rgba8(), format_label, bytes.len() as u64))
}

/// 原地将 RGBA8 像素翻转成 GPUI 纹理要求的 BGRA8（并将全透明像素 RGB 清零，避免边缘黑晕）。
fn rgba_to_bgra(mut bytes: Vec<u8>) -> Vec<u8> {
    for px in bytes.chunks_exact_mut(4) {
        if px[3] == 0 {
            px.fill(0);
        } else {
            px.swap(0, 2);
        }
    }
    bytes
}

fn is_windows_drive_path(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

#[cfg(target_os = "linux")]
fn windows_drive_to_wsl_path(s: &str) -> Option<PathBuf> {
    if !is_windows_drive_path(s) {
        return None;
    }
    let drive = (s.as_bytes()[0] as char).to_ascii_lowercase();
    let rest = s[3..].replace('\\', "/");
    Some(PathBuf::from(format!("/mnt/{drive}/{rest}")))
}

fn normalize_rel_separators(s: &str) -> String {
    if cfg!(windows) {
        s.to_owned()
    } else {
        s.replace('\\', "/")
    }
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() {
        return None;
    }
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// 解码 URL 百分号编码（如 `MSF%203rd` / `%E6%88%91%E7%9A%84`），非合法序列原样保留。
fn percent_decode_utf8(input: &str) -> String {
    if !input.as_bytes().contains(&b'%') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 解析并解码内联 `data:image/<type>;base64,...` 图片 URI，返回 `(推荐扩展名, 原始字节)`。
pub fn parse_data_uri_image(s: &str) -> Option<(&'static str, Vec<u8>)> {
    let rest = strip_ascii_prefix_ci(s.trim(), "data:image/")?;
    let comma = rest.find(',')?;
    let header = &rest[..comma];
    if !header.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    let sub_mime = header.split(';').next()?.trim().to_ascii_lowercase();
    let ext = match sub_mime.as_str() {
        "png" => "png",
        "jpeg" | "jpg" => "jpg",
        "gif" => "gif",
        "webp" => "webp",
        "bmp" | "x-ms-bmp" => "bmp",
        "svg+xml" | "svg" => "svg",
        "tiff" | "tif" => "tiff",
        "x-icon" | "vnd.microsoft.icon" | "ico" => "ico",
        _ => return None,
    };
    let bytes = decode_base64(&rest[comma + 1..])?;
    if bytes.is_empty() {
        return None;
    }
    Some((ext, bytes))
}

/// 解码内联 `data:image/...;base64,...` 图片 URI。
fn decode_data_uri_image(s: &str) -> Option<Vec<u8>> {
    parse_data_uri_image(s).map(|(_, bytes)| bytes)
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() / 4) * 3);
    let mut buf = [0u8; 4];
    let mut len = 0usize;
    let mut pad = 0usize;

    for &b in input.as_bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => {
                pad += 1;
                0
            }
            _ => return None,
        };
        buf[len] = val;
        len += 1;
        if len == 4 {
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if pad < 2 {
                out.push((buf[1] << 4) | (buf[2] >> 2));
            }
            if pad == 0 {
                out.push((buf[2] << 6) | buf[3]);
            }
            len = 0;
            pad = 0;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_and_progressive_bgra_decode_on_repo_logo() {
        let logo = Path::new("assets/logo.png");
        assert!(logo.exists(), "assets/logo.png 必须存在");
        let src = ImageSource::LocalFile(logo.to_path_buf());

        let meta = probe_metadata(&src).expect("应能零解码读取 PNG 头部尺寸");
        assert_eq!(meta.orig_w, 512);
        assert_eq!(meta.orig_h, 512);
        assert_eq!(meta.format_label, "PNG");
        assert!(meta.file_bytes > 10_000);

        let key = image_key(&src, 384);
        let inter = decode_stage_first(key, &src, 384).expect("Stage 1 解码应成功");
        assert_eq!(inter.image.quality, ImageQuality::Preview);
        assert_eq!(inter.image.width, 128);
        assert_eq!(inter.image.height, 128);
        assert!(inter.pending_rgba.is_some());

        let full = finish_stage_full(key, inter, 384);
        assert_eq!(full.quality, ImageQuality::Full);
        assert_eq!(full.width, 384);
        assert_eq!(full.height, 384);
        assert_eq!(full.bgra.len(), 384 * 384 * 4);

        // 命中 128 MiB 全局 LRU 缓存
        let hit = lookup_cached(key).expect("Stage 2 完成后必须命中全局 LRU 缓存");
        assert_eq!(hit.quality, ImageQuality::Full);
        assert!(cache_stats().1 >= 384 * 384 * 4);
    }

    #[test]
    fn bgra_red_channel_swap_is_verified() {
        // 构造纯红色 4x4 PNG（RGBA: 255, 0, 0, 255），验证输出 BGRA 为 (0, 0, 255, 255)。
        let mut rgba = RgbaImage::new(4, 4);
        for px in rgba.pixels_mut() {
            px.0 = [255, 0, 0, 255];
        }
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode test png");

        let src = ImageSource::DataUri(png_bytes);
        let key = image_key(&src, 128);
        let inter = decode_stage_first(key, &src, 128).expect("decode red png");
        assert_eq!(inter.image.quality, ImageQuality::Full);
        for px in inter.image.bgra.chunks_exact(4) {
            assert_eq!(px, &[0, 0, 255, 255], "纯红色必须转为 BGRA (0,0,255,255)");
        }
    }

    #[test]
    fn resolve_windows_percent_encoded_and_data_uri() {
        let win = resolve_image_source(
            r"F:\我的坚果云\Typora\MSF 3rd\1554871479817.png",
            None,
            None,
        );
        match win {
            ImageSource::LocalFile(p) => {
                let s = p.to_string_lossy();
                assert!(s.contains("MSF 3rd"));
                assert!(s.contains("1554871479817.png"));
            }
            other => panic!("期望 LocalFile，实际 {other:?}"),
        }

        let enc = resolve_image_source("assets/logo%2Epng", None, None);
        assert!(matches!(enc, ImageSource::LocalFile(p) if p.ends_with("logo.png")));

        let data = resolve_image_source(
            "data:image/png;base64,iVBORw0KGgo=",
            None,
            None,
        );
        match data {
            ImageSource::DataUri(bytes) => assert_eq!(&bytes[..4], b"\x89PNG"),
            other => panic!("期望 DataUri，实际 {other:?}"),
        }

        let proto_rel = resolve_image_source(
            "//icfh-imgs-1313391192.cos.ap-nanjing.myqcloud.com/images/202402261709085.png",
            None,
            None,
        );
        assert_eq!(
            proto_rel,
            ImageSource::RemoteUrl(
                "https://icfh-imgs-1313391192.cos.ap-nanjing.myqcloud.com/images/202402261709085.png"
                    .to_owned()
            )
        );
    }

    #[test]
    fn remote_url_normalization_and_seeded_disk_cache_pipeline() {
        assert_eq!(
            normalize_http_url("https://example.com/images/测试 1.png?q=80"),
            "https://example.com/images/%E6%B5%8B%E8%AF%95%201.png?q=80"
        );

        let url = "https://icfh-imgs-1313391192.cos.ap-nanjing.myqcloud.com/images/202402261709085.png";
        let mut rgba = RgbaImage::new(6, 4);
        for px in rgba.pixels_mut() {
            px.0 = [0x10, 0x80, 0xF0, 0xFF];
        }
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(rgba)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode seeded remote png");

        seed_remote_cache(url, &png_bytes);
        let src = resolve_image_source(url, None, None);
        let meta = probe_metadata(&src).expect("应从远程磁盘缓存零解码探测宽高");
        assert_eq!(meta.orig_w, 6);
        assert_eq!(meta.orig_h, 4);
        assert_eq!(meta.format_label, "PNG");

        let key = image_key(&src, 128);
        let inter = decode_stage_first(key, &src, 128).expect("应从远程磁盘缓存完成 BGRA 解码");
        assert_eq!(inter.image.width, 6);
        assert_eq!(inter.image.height, 4);
        assert_eq!(&inter.image.bgra[..4], &[0xF0, 0x80, 0x10, 0xFF]);

        invalidate_source_cache(&src);
    }

    #[test]
    fn animated_gif_decodes_multiple_bgra_frames_with_delays() {
        use image::codecs::gif::GifEncoder;
        use image::{Delay, Frame};

        let mut f1 = RgbaImage::new(4, 4);
        for px in f1.pixels_mut() {
            px.0 = [255, 0, 0, 255]; // red
        }
        let mut f2 = RgbaImage::new(4, 4);
        for px in f2.pixels_mut() {
            px.0 = [0, 0, 255, 255]; // blue
        }
        let mut gif_bytes = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut gif_bytes);
            enc.encode_frame(Frame::from_parts(f1, 0, 0, Delay::from_numer_denom_ms(80, 1)))
                .expect("encode frame 1");
            enc.encode_frame(Frame::from_parts(f2, 0, 0, Delay::from_numer_denom_ms(120, 1)))
                .expect("encode frame 2");
        }
        let src = ImageSource::DataUri(gif_bytes);
        let key = image_key(&src, 128);
        let inter = decode_stage_first(key, &src, 128).expect("decode animated gif");
        assert_eq!(inter.image.format_label, "GIF");
        let frames = inter
            .image
            .anim_frames
            .as_ref()
            .expect("multi-frame gif must populate anim_frames");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].delay_ms, 80);
        assert_eq!(frames[1].delay_ms, 120);
        // Frame 0 red in BGRA -> [0, 0, 255, 255]; Frame 1 blue in BGRA -> [255, 0, 0, 255]
        assert_eq!(&frames[0].bgra[..4], &[0, 0, 255, 255]);
        assert_eq!(&frames[1].bgra[..4], &[255, 0, 0, 255]);
    }
}
