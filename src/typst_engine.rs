//! 内存内 Typst 公式渲染。
//!
//! 输入一条 LaTeX 公式，经 `mitex` 转成 Typst 数学源码，用 Typst 在内存中
//! 排版并光栅化，输出 BGRA 字节序的位图（可直接喂 `gpui::RenderImage`）。
//!
//! 设计约束（对应 `AGENTS.md` 红队铁律）：
//! - 全局 `OnceLock<SharedTypstResources>` 单例，只加载 `typst_assets::fonts()`
//!   内置字体，**绝不扫描系统字体目录**。
//! - `typst_render::render` 传入 `scale * 2.0` 做高分屏超采样。
//! - tiny-skia 输出 RGBA（预乘 alpha），这里原地 `swap(0, 2)` 转 BGRA。
//! - 结果进 `LruCache`（容量 1024），键为 `crate::markdown::math_hash`。
//! - 任何失败都返回 `Err(String)`，不 panic。

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use lru::LruCache;
use parking_lot::Mutex;
use typst::diag::FileError;
use typst::foundations::{Bytes, Datetime};
use typst::layout::PagedDocument;
use typst::syntax::{FileId, Source, VirtualPath};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::{Library, World};

/// 渲染好的公式位图，已经是 BGRA 字节序（可直接喂 `gpui::RenderImage`）。
#[derive(Clone, Debug)]
pub struct RenderedFormula {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// 本次渲染耗时（毫秒）：命中缓存时是查表耗时，冷启动时是编译+光栅化耗时。
    pub compile_ms: f64,
    /// 是否命中 LRU 缓存。
    pub cache_hit: bool,
}

/// 进程内共享的 Typst 资源：标准库、字体册、字体表、固定主文件 ID。
///
/// `LazyHash` 让 `World::library` / `World::book` 返回带惰性哈希的引用，
/// 这是 `typst::World` 的硬性要求。
struct SharedTypstResources {
    library: LazyHash<Library>,
    book: LazyHash<FontBook>,
    fonts: Vec<Font>,
    main_id: FileId,
}

/// 全局单例。首次渲染时初始化，之后所有渲染复用。
fn shared() -> &'static SharedTypstResources {
    static SHARED: OnceLock<SharedTypstResources> = OnceLock::new();
    SHARED.get_or_init(|| {
        // 只加载内置字体（typst-assets 的 fonts feature）。
        let fonts: Vec<Font> = typst_assets::fonts()
            .filter_map(|data| Font::new(Bytes::new(data), 0))
            .collect();
        let book = FontBook::from_fonts(&fonts);

        // 固定虚拟路径：必须以 `/` 开头，`VirtualPath::new` 会做归一化。
        let main_id = FileId::new(None, VirtualPath::new("/formula.typ"));

        SharedTypstResources {
            library: LazyHash::new(Library::default()),
            book: LazyHash::new(book),
            fonts,
            main_id,
        }
    })
}

/// 单次渲染的 `World`：主文件内容随公式变化，其余资源来自全局单例。
struct FormulaWorld<'a> {
    resources: &'a SharedTypstResources,
    main: FileId,
    source: Source,
}

impl World for FormulaWorld<'_> {
    fn library(&self) -> &LazyHash<Library> {
        &self.resources.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        &self.resources.book
    }

    fn main(&self) -> FileId {
        self.main
    }

    fn source(&self, id: FileId) -> Result<Source, FileError> {
        if id == self.main {
            Ok(self.source.clone())
        } else {
            Err(FileError::NotFound(PathBuf::from("/formula.typ")))
        }
    }

    fn file(&self, id: FileId) -> Result<Bytes, FileError> {
        Err(FileError::NotFound(
            id.vpath().as_rooted_path().to_path_buf(),
        ))
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.resources.fonts.get(index).cloned()
    }

    fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
        // 公式模板不依赖日期；返回 None 不会影响编译。
        None
    }
}

/// 结果缓存：`math_hash -> 位图`。
fn cache() -> &'static Mutex<LruCache<u64, Arc<RenderedFormula>>> {
    static CACHE: OnceLock<Mutex<LruCache<u64, Arc<RenderedFormula>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        // 1024 恒定非零，`unwrap_or` 只是为满足 `NonZeroUsize`，不会 panic。
        let cap = NonZeroUsize::new(1024).unwrap_or(NonZeroUsize::MIN);
        Mutex::new(LruCache::new(cap))
    })
}

/// 把「公式哈希 + 主题」合成缓存键。
///
/// 同一公式在明暗两套配色下是两张不同的位图，键里必须带主题，
/// 否则切换主题后会复用上一套配色的图，暗色下黑字直接隐身。
pub fn cache_key(hash: u64, is_dark: bool) -> u64 {
    if is_dark {
        hash ^ 0xD1B5_4A32_D192_ED03
    } else {
        hash
    }
}

/// 统一公式缓存键：涵盖 `(latex, display, scale, is_dark)`，避免 UI 层与引擎层键不一致。
pub fn formula_key(latex: &str, display: bool, scale: f32, is_dark: bool) -> u64 {
    cache_key(
        crate::markdown::math_hash(latex, display, scale.to_bits()),
        is_dark,
    )
}

/// 同步快路径查询：直接查全局 LRU 缓存，命中时零后台调度延迟、零占位符闪烁。
pub fn lookup_cached(
    latex: &str,
    display: bool,
    scale: f32,
    is_dark: bool,
) -> Option<RenderedFormula> {
    if !scale.is_finite() || scale <= 0.0 || scale > 16.0 {
        return None;
    }
    let key = formula_key(latex, display, scale, is_dark);
    let started = std::time::Instant::now();
    let mut cache = cache().lock();
    let hit = cache.get(&key)?;
    let mut formula = (**hit).clone();
    formula.cache_hit = true;
    formula.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    Some(formula)
}

/// 当前 LRU 缓存已驻留的公式纹理数，供状态栏与侧栏遥测使用。
pub fn cached_count() -> usize {
    cache().lock().len()
}

/// 渲染一条 LaTeX 公式。`display` 为 true 表示块级 `$$..$$`。
///
/// 失败时返回可读错误字符串，不 panic。
pub fn render_formula(
    latex: &str,
    display: bool,
    scale: f32,
    is_dark: bool,
) -> Result<RenderedFormula, String> {
    // 上限 16 是防御性护栏：避免异常缩放导致 tiny-skia 分配超大 Pixmap 时 panic。
    if !scale.is_finite() || scale <= 0.0 || scale > 16.0 {
        return Err(format!("非法缩放系数: {scale}"));
    }

    // 主题进哈希键：同一公式在明暗两套配色下是两张不同的位图。
    let key = formula_key(latex, display, scale, is_dark);
    let started = std::time::Instant::now();

    // 先查缓存，命中即返回（锁在作用域结束自动释放，不阻塞渲染）。
    {
        let mut cache = cache().lock();
        if let Some(hit) = cache.get(&key) {
            let mut formula = (**hit).clone();
            formula.cache_hit = true;
            formula.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
            return Ok(formula);
        }
    }

    let typst_math = convert_latex_to_typst(latex, display, 0)?;
    let source = build_source(&typst_math, display, is_dark);

    // 高分屏超采样：外部 scale 再乘 2。
    let mut rendered = render_typst(&source, scale * 2.0)?;
    rendered.compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    rendered.cache_hit = false;

    // 控制 comemo 全局缓存水位，避免长时间编辑把内存撑大。
    comemo::evict(32);

    let _ = cache().lock().put(key, Arc::new(rendered.clone()));
    Ok(rendered)
}

/// 将 LaTeX 数学源码转为 Typst 数学源码，额外兼容 `\textcolor{color}{body}`。
///
/// `mitex` 0.2 默认不内置 `\textcolor`，而带色公式（如 `\textcolor{red}{E=mc^2}`）
/// 是 BGRA 色彩验收与教学公式常用语法。这里用配对花括号安全展开，
/// 任何残缺语法直接回退 `mitex`，保证零 panic。
fn convert_latex_to_typst(latex: &str, display: bool, depth: usize) -> Result<String, String> {
    if depth > 8 || !latex.contains("\\textcolor") {
        return mitex::convert_math(latex, None)
            .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"));
    }

    // 独立快路径：整条公式就是 `\textcolor{color}{body}`，无需占位符，直接包裹 #text(fill: ...)。
    let trimmed = latex.trim();
    if let Some(after_cmd) = trimmed.strip_prefix("\\textcolor") {
        if let Some((color_raw, after_color)) = parse_braced_arg(after_cmd, 0) {
            if let Some((body_raw, after_body)) = parse_braced_arg(after_cmd, after_color) {
                if after_cmd[after_body..].trim().is_empty() {
                    let inner_typst = convert_latex_to_typst(body_raw, display, depth + 1)?;
                    let inner_trimmed = inner_typst.trim();
                    if inner_trimmed.is_empty() {
                        return Ok(String::new());
                    }
                    if let Some(typst_color) = map_latex_color(color_raw) {
                        return Ok(format!("#text(fill: {typst_color})[${inner_trimmed}$]"));
                    }
                    return Ok(inner_trimmed.to_string());
                }
            }
        }
    }

    // 复合表达式路径：用纯数学下标占位符向 mitex 自校准转换串，杜绝版本差异或多余包裹。
    let mut rewritten = String::with_capacity(latex.len());
    let mut patches: Vec<(String, String)> = Vec::new();
    let mut pos = 0usize;

    while let Some(rel) = latex[pos..].find("\\textcolor") {
        let cmd_start = pos + rel;
        rewritten.push_str(&latex[pos..cmd_start]);
        let after_cmd = cmd_start + "\\textcolor".len();

        let Some((color_raw, after_color)) = parse_braced_arg(latex, after_cmd) else {
            return mitex::convert_math(latex, None)
                .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"));
        };
        let Some((body_raw, after_body)) = parse_braced_arg(latex, after_color) else {
            return mitex::convert_math(latex, None)
                .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"));
        };

        let inner_typst = convert_latex_to_typst(body_raw, display, depth + 1)?;
        let inner_trimmed = inner_typst.trim();
        let replacement = if inner_trimmed.is_empty() {
            String::new()
        } else if let Some(typst_color) = map_latex_color(color_raw) {
            format!("#text(fill: {typst_color})[${inner_trimmed}$]")
        } else {
            inner_trimmed.to_string()
        };

        let marker_latex = format!("v_{{987654{}}}", patches.len());
        let marker_typst = mitex::convert_math(&marker_latex, None)
            .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"))?;
        let marker_pat = marker_typst.trim().to_owned();

        rewritten.push('{');
        rewritten.push_str(&marker_latex);
        rewritten.push('}');
        patches.push((marker_pat, replacement));
        pos = after_body;
    }
    rewritten.push_str(&latex[pos..]);

    let mut typst_out = mitex::convert_math(&rewritten, None)
        .map_err(|err| format!("LaTeX 转 Typst 失败: {err}"))?;

    for (marker_pat, replacement) in patches {
        if !marker_pat.is_empty() && typst_out.contains(&marker_pat) {
            typst_out = typst_out.replacen(&marker_pat, &replacement, 1);
        }
    }
    Ok(typst_out)
}

/// 从 `start` 起跳过空白，解析一对平衡花括号 `{...}`，返回 `(内部切片, 闭合后偏移)`。
fn parse_braced_arg(src: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = src.as_bytes();
    let mut i = start;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    let inner_start = i + 1;
    i = inner_start;
    let mut depth = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                // 跳过转义字符（如 `\{` / `\}`），避免破坏配对计数。
                i += 2;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&src[inner_start..i], i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 将常见 LaTeX 颜色名或 `#RRGGBB` 映射为 Typst 颜色表达式。
fn map_latex_color(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix('#') {
        if (hex.len() == 6 || hex.len() == 3) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(format!("rgb(\"#{hex}\")"));
        }
        return None;
    }
    let expr = match trimmed.to_ascii_lowercase().as_str() {
        "red" => "rgb(255, 0, 0)",
        "blue" => "rgb(59, 130, 246)",
        "green" => "rgb(16, 185, 129)",
        "orange" => "rgb(249, 115, 22)",
        "purple" | "violet" => "rgb(168, 85, 247)",
        "cyan" | "teal" => "rgb(6, 182, 212)",
        "magenta" | "pink" => "rgb(236, 72, 153)",
        "yellow" | "amber" => "rgb(234, 179, 8)",
        "gray" | "grey" => "rgb(148, 163, 184)",
        "white" => "rgb(255, 255, 255)",
        "black" => "rgb(0, 0, 0)",
        _ => return None,
    };
    Some(expr.to_owned())
}

/// 把 Typst 数学源码包进最小页面模板。
///
/// Typst 的规则：`$ x $`（美元符号内侧有空白）是块级公式，
/// `$x$`（紧贴）是行内公式。因此块级加空格、行内不加。
fn build_source(typst_math: &str, display: bool, is_dark: bool) -> String {
    let body = typst_math.trim();
    let mut source = String::with_capacity(body.len() + 128);
    source.push_str("#set page(width: auto, height: auto, margin: 2pt, fill: none)\n");
    // 主题感知 + 基准字号：13.5pt 在 2x 超采样后换回逻辑像素，
    // 与正文 14.5px 视觉接近，块级公式也不会显得单薄。
    source.push_str(if is_dark {
        "#set text(size: 13.5pt, fill: rgb(\"#E2E8F0\"))\n"
    } else {
        "#set text(size: 13.5pt, fill: rgb(\"#1E293B\"))\n"
    });
    // 兼容 mitex 0.2 为 `\text{...}` 生成的 `textmath(...)` 宏。
    source.push_str("#let textmath(it) = text(it)\n");
    if display {
        source.push_str("$ ");
        source.push_str(body);
        source.push_str(" $");
    } else {
        source.push('$');
        source.push_str(body);
        source.push('$');
    }
    source
}

/// 编译并光栅化一段完整的 Typst 源码，返回 BGRA 位图。
fn render_typst(source_text: &str, pixel_per_pt: f32) -> Result<RenderedFormula, String> {
    let resources = shared();
    let source = Source::new(resources.main_id, source_text.to_owned());
    let world = FormulaWorld {
        resources,
        main: resources.main_id,
        source,
    };

    let warned = typst::compile::<PagedDocument>(&world);
    let document = warned.output.map_err(|errors| {
        if errors.is_empty() {
            return "Typst 编译失败（无诊断信息）".to_owned();
        }
        let mut message = String::new();
        for (i, diagnostic) in errors.iter().enumerate() {
            if i > 0 {
                message.push_str("; ");
            }
            message.push_str(&diagnostic.message);
        }
        message
    })?;

    let page = document
        .pages
        .first()
        .ok_or_else(|| "Typst 编译未产出任何页面".to_owned())?;

    let mut pixmap = typst_render::render(page, pixel_per_pt);
    let width = pixmap.width();
    let height = pixmap.height();
    if width == 0 || height == 0 {
        return Err("渲染结果尺寸为 0".to_owned());
    }

    // tiny-skia 的 Pixmap 是 RGBA（预乘 alpha），原地转成 gpui 需要的 BGRA。
    for px in pixmap.data_mut().chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    let data = pixmap.data().to_vec();
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "渲染尺寸溢出".to_owned())?;
    if data.len() != expected {
        return Err(format!(
            "像素缓冲区长度异常: {} != {expected}",
            data.len()
        ));
    }

    Ok(RenderedFormula {
        width,
        height,
        bgra: data,
        compile_ms: 0.0,
        cache_hit: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 红队铁律：BGRA 通道顺序。红色字形若被写成 RGBA，会变成「阿凡达蓝」。
    #[test]
    fn bgra_channel_order_is_red_not_blue() {
        // 直接用 Typst 源码，绕过 mitex，避免把转换器的问题混进通道测试。
        let source = "#set page(width: auto, height: auto, margin: 2pt, fill: none)\n\
                      #text(fill: rgb(255, 0, 0))[X]";
        // 8 倍超采样，保证字形笔画内部存在完全不透明像素。
        let image = render_typst(source, 8.0).expect("红色 X 应渲染成功");

        let mut checked = false;
        for px in image.bgra.chunks_exact(4) {
            if px[3] == 255 {
                assert_eq!(px[0], 0, "B 通道必须为 0，否则通道顺序错误（阿凡达蓝）");
                assert_eq!(px[1], 0, "G 通道必须为 0");
                assert_eq!(px[2], 255, "R 通道必须为 255");
                checked = true;
                break;
            }
        }
        assert!(checked, "未找到任何完全不透明的像素，无法验证通道顺序");
    }

    /// 残缺公式必须优雅降级：**不 panic**，成功则尺寸非零，失败则消息非空。
    ///
    /// 注意 mitex 对残缺 LaTeX 是宽容的（`\frac{1}{` 会被补成合法表达式并渲染成功），
    /// 因此这里不断言 `is_err()`——强制报错反而是更差的产品行为。
    #[test]
    fn broken_latex_degrades_without_panic() {
        for bad in [
            "\\frac{1}{",
            "\\begin{matrix}",
            "$$",
            "\\",
            "^_^",
            "",
        ] {
            match render_formula(bad, true, 1.0, true) {
                Ok(image) => assert!(
                    image.width > 0 && image.height > 0,
                    "渲染成功时尺寸必须非零: {bad:?}"
                ),
                Err(message) => assert!(!message.is_empty(), "错误信息不得为空: {bad:?}"),
            }
        }
    }

    /// 同一公式第二次走缓存，结果尺寸一致。
    #[test]
    fn cache_hit_returns_same_dimensions() {
        let first = render_formula("x^2 + y^2", false, 1.0, true).expect("首次渲染应成功");
        let second = render_formula("x^2 + y^2", false, 1.0, true).expect("缓存命中应成功");
        assert_eq!(first.width, second.width);
        assert_eq!(first.height, second.height);
        assert_eq!(first.bgra.len(), second.bgra.len());
        assert!(first.width > 0 && first.height > 0);
    }

    /// 块级公式能成功渲染且尺寸非零。
    #[test]
    fn display_formula_renders() {
        let image = render_formula("\\sum_{n=0}^\\infty \\frac{x^n}{n!}", true, 1.0, true)
            .expect("块级求和公式应渲染成功");
        assert!(image.width > 0, "宽度应大于 0");
        assert!(image.height > 0, "高度应大于 0");
    }

    /// 铁证 3：带色 LaTeX 公式（`\textcolor{red}{E=mc^2}`）必须渲染为纯正 BGRA 红色。
    #[test]
    fn textcolor_red_renders_pure_bgra_red() {
        let image = render_formula(r"\textcolor{red}{E=mc^2}", true, 4.0, true)
            .expect("带色公式应渲染成功");
        assert!(image.width > 0 && image.height > 0);

        let mut found_opaque_red = false;
        for px in image.bgra.chunks_exact(4) {
            if px[3] == 255 {
                assert_eq!(px[0], 0, "B 通道必须为 0（禁止红蓝反转）");
                assert_eq!(px[1], 0, "G 通道必须为 0");
                assert_eq!(px[2], 255, "R 通道必须为 255");
                found_opaque_red = true;
                break;
            }
        }
        assert!(
            found_opaque_red,
            "未找到任何完全不透明红色像素，无法确认 \\textcolor{{red}} 生效"
        );

        // 复合双色公式与 `\text{...}` 文本片段均应无错误渲染。
        let compound = render_formula(
            r"\textcolor{red}{E=mc^2} + \textcolor{blue}{F=ma}",
            true,
            2.0,
            true,
        )
        .expect("复合双色公式应渲染成功");
        assert!(compound.width > 0 && compound.height > 0);

        let with_text = render_formula(r"x = 1 \quad \text{if } x > 0", false, 2.0, true)
            .expect("含 \\text 的公式应渲染成功");
        assert!(with_text.width > 0 && with_text.height > 0);
    }

    /// 同步缓存查询在首次冷编译后必须命中并标记 cache_hit。
    #[test]
    fn lookup_cached_hits_after_cold_render() {
        let expr = r"\alpha^2 + \beta^2 = \gamma_{98765}^2";
        assert!(lookup_cached(expr, false, 1.0, true).is_none());
        let cold = render_formula(expr, false, 1.0, true).expect("冷渲染应成功");
        assert!(!cold.cache_hit);
        let warm = lookup_cached(expr, false, 1.0, true).expect("冷渲染后应命中同步缓存");
        assert!(warm.cache_hit);
        assert_eq!(warm.width, cold.width);
        assert_eq!(warm.height, cold.height);
        assert!(cached_count() >= 1);
    }
}
