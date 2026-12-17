//! 纯辅助函数、矢量图标构建、表格 Markdown 重建、选区高亮合并与围栏自动闭合引擎。

#![allow(unused_imports)]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::{v_virtual_list, VirtualListScrollHandle};
use gpui_kit::component::input::{
    Enter, Escape, IndentInline, Input, InputState, MoveDown, MoveLeft, MoveRight, MoveUp, Paste,
    Redo, Textarea, TextareaState, Undo,
};
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::component::{Icon, IconName, Sizable};
use gpui_kit::*;
use lru::LruCache;

use crate::document::{Document, HeadingEntry};
use crate::file_io::{self, FolderEntry};
use crate::formatting::{self, BlockFormat, BlockOutcome, InlineFormat};
use crate::image_engine::{self, DecodedImage, ImageMeta, ImageQuality, ImageSource};
use crate::markdown::{self, InlineItem, ListMarker, RichBlock, RichNode, SpanStyle};
use crate::settings::{self, AppSettings, ChinaMirrorId, ImageBedProvider, UpdateChannelMode};
use crate::syntax;
use crate::theme::Theme;
use crate::typst_engine::{self, RenderedFormula};
use crate::updater::{self, DownloadProgress, UpdateCheckOutcome, VerifiedUpdateInfo};
use crate::uploader;


use super::*;

// ---------------------------------------------------------------- 纯辅助函数

/// 清洗另存为/导出对话框的建议文件名，剔除路径分隔符、控制字符与 Windows 非法文件名字符。
pub(super) fn sanitize_dialog_file_name(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 若用户在另存为 Markdown 对话框中输入了无后缀裸文件名，自动补齐 `.md` 扩展名（已显式指定后缀则原样保留）。
pub(super) fn ensure_markdown_extension(path: PathBuf) -> PathBuf {
    if path.extension().is_some() {
        return path;
    }
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return path;
    };
    if name.trim().is_empty() || name.ends_with('.') {
        return path;
    }
    path.with_extension("md")
}

/// 剥离剪贴板单行路径首尾成对引号与 `file://` 前缀（兼容 Windows `file:///C:/...` 与 macOS `file:///Users/...`）。
pub(super) fn unquote_local_image_path(raw: &str) -> &str {
    let mut s = raw.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = &s[1..s.len() - 1];
    }
    if let Some(rest) = s.strip_prefix("file:///") {
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return rest;
        }
        return &s["file://".len()..];
    }
    if let Some(rest) = s.strip_prefix("file://") {
        return rest;
    }
    s
}

pub(super) fn pill_badge(label: &'static str, fg: u32, bg: u32) -> impl IntoElement {
    div()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(4.0))
        .bg(rgb(bg))
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(fg))
        .child(label)
}

pub(super) fn spec_kv(k: &'static str, v: String, value_color: u32, t: Theme) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .text_size(px(10.5))
        .child(div().text_color(rgb(t.text_muted)).child(k))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(value_color))
                .child(v),
        )
}

/// 将 `SpanStyle` 转为 `StyledText` 的局部 `HighlightStyle`。
pub(super) fn span_highlight(style: SpanStyle, base_weight: FontWeight, t: Theme) -> Option<HighlightStyle> {
    match style {
        SpanStyle::Text | SpanStyle::Heading(_) | SpanStyle::Quote => None,
        SpanStyle::Bold => Some(HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            color: Some(rgb(t.text_primary).into()),
            ..Default::default()
        }),
        SpanStyle::Italic => Some(HighlightStyle {
            font_style: Some(FontStyle::Italic),
            color: Some(rgb(t.text_secondary).into()),
            ..Default::default()
        }),
        SpanStyle::BoldItalic => Some(HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            font_style: Some(FontStyle::Italic),
            color: Some(rgb(t.text_primary).into()),
            ..Default::default()
        }),
        SpanStyle::Strike => Some(HighlightStyle {
            color: Some(rgb(t.text_muted).into()),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(rgb(t.text_muted).into()),
            }),
            ..Default::default()
        }),
        SpanStyle::Link => Some(HighlightStyle {
            color: Some(rgb(t.accent_bar).into()),
            font_weight: Some(base_weight),
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(rgb(t.accent_bar).into()),
                ..Default::default()
            }),
            ..Default::default()
        }),
        SpanStyle::Code | SpanStyle::CodeBlock => Some(HighlightStyle {
            color: Some(rgb(t.accent_bar).into()),
            background_color: Some(rgb(t.bg_code_inline).into()),
            ..Default::default()
        }),
        SpanStyle::Task(done) => Some(HighlightStyle {
            color: Some(rgb(if done { t.emerald } else { t.text_muted }).into()),
            ..Default::default()
        }),
        SpanStyle::Superscript | SpanStyle::Subscript => Some(HighlightStyle {
            color: Some(rgb(t.text_secondary).into()),
            ..Default::default()
        }),
        SpanStyle::FootnoteRef => Some(HighlightStyle {
            font_weight: Some(FontWeight::SEMIBOLD),
            color: Some(rgb(t.accent_bar).into()),
            background_color: Some(rgb(t.accent_soft_bg).into()),
            ..Default::default()
        }),
    }
}

/// 用于含行内公式混排时的轻量文本 span（支持字符级选区高亮）。
pub(super) fn render_inline_text_span(
    text: &str,
    style: SpanStyle,
    base_size: f32,
    base_weight: FontWeight,
    base_color: u32,
    local_sel: Option<Range<usize>>,
    t: Theme,
) -> AnyElement {
    let (size, weight, color, chip) = match style {
        SpanStyle::Bold => (base_size, FontWeight::BOLD, t.text_primary, false),
        SpanStyle::Italic => (base_size, base_weight, t.text_secondary, false),
        SpanStyle::BoldItalic => (base_size, FontWeight::BOLD, t.text_primary, false),
        SpanStyle::Strike => (base_size, base_weight, t.text_muted, false),
        SpanStyle::Link => (base_size, base_weight, t.accent_bar, false),
        SpanStyle::Code | SpanStyle::CodeBlock => {
            ((base_size - 1.5).max(11.0), FontWeight::NORMAL, t.accent_bar, true)
        }
        SpanStyle::Task(done) => (
            base_size,
            base_weight,
            if done { t.emerald } else { t.text_muted },
            false,
        ),
        SpanStyle::Superscript | SpanStyle::Subscript => (
            (base_size * 0.78).max(10.0),
            base_weight,
            t.text_secondary,
            false,
        ),
        SpanStyle::FootnoteRef => (
            (base_size * 0.78).max(10.0),
            FontWeight::SEMIBOLD,
            t.accent_bar,
            true,
        ),
        SpanStyle::Text | SpanStyle::Heading(_) | SpanStyle::Quote => {
            (base_size, base_weight, base_color, false)
        }
    };

    let mut el = div()
        .text_size(px(size))
        .font_weight(weight)
        .text_color(rgb(color));
    if matches!(style, SpanStyle::Italic | SpanStyle::BoldItalic) {
        el = el.italic();
    }
    if matches!(style, SpanStyle::Strike) {
        el = el.line_through();
    }
    if chip {
        el = el
            .bg(rgb(t.bg_code_inline))
            .rounded(px(4.0))
            .px(px(4.0))
            .py(px(0.5));
    }
    if let Some(sel) = local_sel {
        let hl = merge_text_selection_highlight(text, Vec::new(), sel, t);
        if hl.is_empty() {
            el.child(text.to_owned()).into_any_element()
        } else {
            el.child(StyledText::new(text.to_owned()).with_highlights(hl))
                .into_any_element()
        }
    } else {
        el.child(text.to_owned()).into_any_element()
    }
}

/// 将含行内公式段落的长文本按字符边界切分为适合 `flex_wrap` 的短片段，避免不折行溢出。
pub(super) fn split_wrap_chunks(text: &str, max_chars: usize) -> Vec<&str> {
    if text.chars().count() <= max_chars {
        return vec![text];
    }
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut count = 0usize;
    let mut last_space: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        if ch.is_whitespace() {
            last_space = Some(idx + ch.len_utf8());
        }
        count += 1;
        if count >= max_chars {
            let cut = last_space
                .filter(|&s| s > start)
                .unwrap_or(idx + ch.len_utf8());
            out.push(&text[start..cut]);
            start = cut;
            count = 0;
            last_space = None;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// 把 `image_engine` 产出的 BGRA8 解码缓冲封装为 GPUI `RenderImage`（原生支持多帧 GIF / Animated WebP）。
pub(super) fn to_image_view_entry(decoded: &DecodedImage) -> Option<ImageViewEntry> {
    let image = if let Some(anim) = decoded.anim_frames.as_ref().filter(|f| f.len() > 1) {
        let mut frames: smallvec::SmallVec<[image::Frame; 1]> =
            smallvec::SmallVec::with_capacity(anim.len());
        for f in anim.iter() {
            let buf = image::RgbaImage::from_raw(decoded.width, decoded.height, f.bgra.clone())?;
            let delay = image::Delay::from_numer_denom_ms(f.delay_ms.max(20), 1);
            frames.push(image::Frame::from_parts(buf, 0, 0, delay));
        }
        Arc::new(RenderImage::new(frames))
    } else {
        let buffer =
            image::RgbaImage::from_raw(decoded.width, decoded.height, (*decoded.bgra).clone())?;
        Arc::new(RenderImage::new([image::Frame::new(buffer)]))
    };
    Some(ImageViewEntry {
        image,
        orig_w: decoded.orig_w,
        orig_h: decoded.orig_h,
        file_bytes: decoded.file_bytes,
        format_label: decoded.format_label,
        quality: decoded.quality,
        decode_ms: decoded.decode_ms,
    })
}

/// 判断粘贴文本是否为多段 / 结构化 Markdown（如多段落、标题、列表、表格、分割线、代码块或公式块），
/// 供流式模式空白激活块粘贴时自动提交并即时富文本渲染。
pub(super) fn is_structured_multiline_markdown(s: &str) -> bool {
    let trimmed = s.trim();
    if !trimmed.contains('\n') {
        return false;
    }
    if trimmed.contains("\n\n") {
        return true;
    }
    let mut structural_lines = 0usize;
    for line in trimmed.lines() {
        let t = line.trim_start();
        if t.is_empty() {
            continue;
        }
        let is_struct = t.starts_with('#')
            || t.starts_with("- ")
            || t.starts_with("* ")
            || t.starts_with("+ ")
            || t.starts_with("> ")
            || t.starts_with('|')
            || t.starts_with("```")
            || t.starts_with("~~~")
            || t.starts_with("$$")
            || t == "---"
            || t == "***"
            || t == "___"
            || {
                let bytes = t.as_bytes();
                let mut k = 0usize;
                while k < bytes.len() && k < 6 && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                k > 0 && bytes.get(k) == Some(&b'.') && bytes.get(k + 1) == Some(&b' ')
            };
        if is_struct {
            structural_lines += 1;
            if structural_lines >= 2 {
                return true;
            }
        }
    }
    false
}

/// 零延迟包装编译期预烘焙的 256×256 BGRA 品牌图标为 GPUI `RenderImage`（不再做 R/B 交换）。
pub(super) fn load_app_icon() -> Arc<RenderImage> {
    debug_assert_eq!(APP_ICON_BGRA_256.len(), 256 * 256 * 4);
    let buffer = image::RgbaImage::from_raw(256, 256, APP_ICON_BGRA_256.to_vec())
        .expect("pre-baked 256x256 BGRA app icon must match buffer length");
    Arc::new(RenderImage::new([image::Frame::new(buffer)]))
}

/// 还原 256×256 RGBA 窗口图标，供 Linux X11 (`_NET_WM_ICON`) 在任务栏与 Alt+Tab 中展示品牌图标。
pub(crate) fn load_window_rgba_icon() -> Option<Arc<image::RgbaImage>> {
    let mut rgba = APP_ICON_BGRA_256.to_vec();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    image::RgbaImage::from_raw(256, 256, rgba).map(Arc::new)
}

/// 把渲染好的 BGRA 位图包成 GPUI `RenderImage`，并按 2x 超采样换算自然逻辑像素尺寸。
///
/// GPUI 的纹理格式本身就是 BGRA；`RgbaImage` 在这里只当字节容器用，
/// **不要再做 R/B 交换**，否则会得到红蓝互换的「阿凡达蓝」。
pub(super) fn to_formula_entry(
    formula: &RenderedFormula,
    scale_factor: f32,
    display: bool,
) -> Option<FormulaEntry> {
    let buffer =
        image::RgbaImage::from_raw(formula.width, formula.height, formula.bgra.clone())?;
    let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
    let divisor = (scale_factor * 2.0).max(1.0);
    // 13.5pt Typst 字号 × 1.18 与 14.5px 正文视觉比例自然对齐。
    let scale_pt_to_px = if display { 1.24 } else { 1.12 };
    let mut lw = (formula.width as f32 / divisor) * scale_pt_to_px;
    let mut lh = (formula.height as f32 / divisor) * scale_pt_to_px;

    let max_w = if display { COLUMN_WIDTH - 56.0 } else { 420.0 };
    if lw > max_w && lw > 0.0 {
        let ratio = max_w / lw;
        lw *= ratio;
        lh *= ratio;
    }
    if !display && lh > 36.0 {
        let ratio = 36.0 / lh;
        lw *= ratio;
        lh *= ratio;
    }
    Some(FormulaEntry {
        image,
        logical_w: lw.max(8.0),
        logical_h: lh.max(12.0),
        pixel_w: formula.width,
        pixel_h: formula.height,
    })
}

/// 2x 放大灯箱的位图尺寸封装（放大展示并保证不超出 620×340 舞台）。
pub(super) fn to_modal_formula_entry(formula: &RenderedFormula, modal_scale: f32) -> Option<FormulaEntry> {
    let buffer =
        image::RgbaImage::from_raw(formula.width, formula.height, formula.bgra.clone())?;
    let image = Arc::new(RenderImage::new([image::Frame::new(buffer)]));
    let divisor = (modal_scale * 2.0).max(1.0);
    let mut lw = (formula.width as f32 / divisor) * 2.15;
    let mut lh = (formula.height as f32 / divisor) * 2.15;
    if lw > 610.0 {
        let r = 610.0 / lw;
        lw *= r;
        lh *= r;
    }
    if lh > 320.0 {
        let r = 320.0 / lh;
        lw *= r;
        lh *= r;
    }
    Some(FormulaEntry {
        image,
        logical_w: lw.max(24.0),
        logical_h: lh.max(24.0),
        pixel_w: formula.width,
        pixel_h: formula.height,
    })
}

/// 提取文本中第一条 `$$...$$`、`\[...\]`、` ```math `、`\( ... \)` 或 `$...$` 公式源码（供双击公式块与缓存测速用）。
pub(super) fn first_latex_in_text(text: &str) -> Option<String> {
    if let Some(start) = text.find("$$") {
        let after = &text[start + 2..];
        if let Some(end) = after.find("$$") {
            let body = after[..end].trim();
            if !body.is_empty() {
                return Some(body.to_owned());
            }
        }
    }
    if let Some(start) = text.find("\\[") {
        let after = &text[start + 2..];
        if let Some(end) = after.find("\\]") {
            let body = after[..end].trim();
            if !body.is_empty() {
                return Some(body.to_owned());
            }
        }
    }
    let trimmed = text.trim();
    if let Some(first_nl) = trimmed.find('\n') {
        let head = trimmed[..first_nl].trim();
        let fence_lang = head
            .strip_prefix("```")
            .or_else(|| head.strip_prefix("~~~"))
            .map(|s| s.split_whitespace().next().unwrap_or(""));
        if let Some(lang) = fence_lang {
            if lang.eq_ignore_ascii_case("math") || lang.eq_ignore_ascii_case("katex") {
                let inner = strip_trailing_closing_fence(&trimmed[first_nl + 1..]);
                let body = inner.trim();
                if !body.is_empty() {
                    return Some(body.to_owned());
                }
            }
        }
    }
    if let Some(start) = text.find("\\(") {
        let after = &text[start + 2..];
        if let Some(end) = after.find("\\)") {
            let body = after[..end].trim();
            if !body.is_empty() && !body.contains('\n') {
                return Some(body.to_owned());
            }
        }
    }
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &text[i + 1..];
            if let Some(end) = rest.find('$') {
                let body = rest[..end].trim();
                if !body.is_empty() && !body.contains('\n') {
                    return Some(body.to_owned());
                }
            }
            break;
        }
        i += 1;
    }
    None
}

/// 判断块文本首行（忽略前导空格/制表符）是否以围栏代码块起始标记开头。
pub(super) fn starts_with_fence_marker(text: &str) -> bool {
    let trimmed = text.trim_start_matches([' ', '\t']);
    trimmed.starts_with("```") || trimmed.starts_with("~~~")
}

/// 剥离超长围栏代码块末尾续块上的结束围栏行（如 ```` ``` ```` 或 `~~~`），保留真实代码内容。
pub(super) fn strip_trailing_closing_fence(text: &str) -> String {
    let body = text.trim_end_matches(['\n', '\r']);
    let mut lines: Vec<&str> = body.lines().collect();
    if let Some(last) = lines.last() {
        let trimmed = last.trim();
        let is_backtick_fence =
            trimmed.len() >= 3 && trimmed.bytes().all(|b| b == b'`');
        let is_tilde_fence =
            trimmed.len() >= 3 && trimmed.bytes().all(|b| b == b'~');
        if is_backtick_fence || is_tilde_fence {
            lines.pop();
        }
    }
    lines.join("\n")
}

/// 千分位格式化（用于大文档块号与字节数展示）。
pub(super) fn format_commas(n: usize) -> String {
    if n == 0 {
        return "0".to_owned();
    }
    let mut digits = Vec::with_capacity(20);
    let mut v = n;
    while v > 0 {
        digits.push(b'0' + (v % 10) as u8);
        v /= 10;
    }
    digits.reverse();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, d) in digits.iter().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*d as char);
    }
    out
}

/// 按字符数截断，避免把 CJK 或 Emoji 切坏。
pub(super) fn truncate(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars * 3);
    for (i, ch) in text.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------- 纯 GPUI 单色几何工具栏图标

pub(super) fn icon_pencil(color: u32) -> AnyElement {
    div()
        .text_size(px(13.0))
        .text_color(rgb(color))
        .child("✎")
        .into_any_element()
}

pub(super) fn icon_split_pane(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(12.0))
        .rounded(px(2.0))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .items_center()
        .justify_center()
        .child(div().w(px(1.0)).h_full().bg(rgb(color)))
        .into_any_element()
}

pub(super) fn icon_save_disk(color: u32, dirty: bool, dot_color: u32) -> AnyElement {
    let disk = div()
        .w(px(13.0))
        .h(px(13.0))
        .rounded(px(2.0))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .flex_col()
        .items_center()
        .justify_between()
        .py(px(1.0))
        .child(
            div()
                .w(px(7.0))
                .h(px(3.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(
            div()
                .w(px(8.0))
                .h(px(4.0))
                .border_1()
                .border_color(rgb(color)),
        );
    if dirty {
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(1.0))
            .child(disk)
            .child(div().w(px(4.5)).h(px(4.5)).rounded(px(2.5)).bg(rgb(dot_color)))
            .into_any_element()
    } else {
        disk.into_any_element()
    }
}

pub(super) fn icon_printer(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(14.0))
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .child(
            div()
                .w(px(8.0))
                .h(px(3.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(
            div()
                .w(px(14.0))
                .h(px(6.0))
                .rounded(px(1.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(
            div()
                .w(px(8.0))
                .h(px(4.0))
                .border_1()
                .border_color(rgb(color)),
        )
        .into_any_element()
}

pub(super) fn icon_strike_s(color: u32) -> AnyElement {
    div()
        .relative()
        .w(px(14.0))
        .h(px(16.0))
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .text_size(px(13.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(color))
                .child("S"),
        )
        .child(
            div()
                .absolute()
                .w(px(12.0))
                .h(px(1.5))
                .bg(rgb(color)),
        )
        .into_any_element()
}

pub(super) fn icon_bullet_list(color: u32) -> AnyElement {
    let row = || {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.5))
            .child(div().w(px(2.5)).h(px(2.5)).rounded(px(1.5)).bg(rgb(color)))
            .child(div().w(px(9.0)).h(px(1.5)).rounded(px(0.5)).bg(rgb(color)))
    };
    div()
        .w(px(14.0))
        .h(px(12.0))
        .flex()
        .flex_col()
        .justify_between()
        .child(row())
        .child(row())
        .child(row())
        .into_any_element()
}

pub(super) fn icon_ordered_list(color: u32) -> AnyElement {
    let row = |num: &'static str| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .child(
                div()
                    .w(px(5.0))
                    .text_size(px(7.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(color))
                    .child(num),
            )
            .child(div().w(px(8.0)).h(px(1.5)).rounded(px(0.5)).bg(rgb(color)))
    };
    div()
        .w(px(15.0))
        .h(px(13.0))
        .flex()
        .flex_col()
        .justify_between()
        .child(row("1"))
        .child(row("2"))
        .into_any_element()
}

pub(super) fn icon_task_box(color: u32) -> AnyElement {
    div()
        .w(px(13.0))
        .h(px(13.0))
        .rounded(px(2.5))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(9.5))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(color))
        .child("✓")
        .into_any_element()
}

pub(super) fn icon_link_chain(color: u32) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .child(
            div()
                .w(px(7.5))
                .h(px(5.0))
                .rounded(px(2.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .child(div().w(px(3.0)).h(px(1.5)).bg(rgb(color)))
        .child(
            div()
                .w(px(7.5))
                .h(px(5.0))
                .rounded(px(2.5))
                .border_1()
                .border_color(rgb(color)),
        )
        .into_any_element()
}

pub(super) fn icon_table_grid(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(12.0))
        .rounded(px(2.0))
        .border_1()
        .border_color(rgb(color))
        .flex()
        .flex_col()
        .child(div().h(px(3.5)).w_full().bg(rgb(color)))
        .child(
            div()
                .flex_1()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .child(div().w(px(1.0)).h_full().bg(rgb(color))),
        )
        .into_any_element()
}

pub(super) fn icon_hrule(color: u32) -> AnyElement {
    div()
        .w(px(14.0))
        .h(px(2.0))
        .rounded(px(1.0))
        .bg(rgb(color))
        .into_any_element()
}

pub(super) fn icon_settings_sliders(color: u32) -> AnyElement {
    let row = |knob_left: f32| {
        div()
            .relative()
            .w(px(14.0))
            .h(px(4.0))
            .flex()
            .items_center()
            .child(div().w_full().h(px(1.5)).rounded(px(0.75)).bg(rgb(color)))
            .child(
                div()
                    .absolute()
                    .left(px(knob_left))
                    .w(px(3.5))
                    .h(px(3.5))
                    .rounded(px(2.0))
                    .bg(rgb(color)),
            )
    };
    div()
        .w(px(14.0))
        .h(px(13.0))
        .flex()
        .flex_col()
        .justify_between()
        .child(row(2.5))
        .child(row(8.5))
        .child(row(4.5))
        .into_any_element()
}

pub(super) fn gpui_font_weight(weight: u16) -> FontWeight {
    match settings::normalize_font_weight(weight) {
        300 => FontWeight::LIGHT,
        500 => FontWeight::MEDIUM,
        600 => FontWeight::SEMIBOLD,
        700 => FontWeight::BOLD,
        _ => FontWeight::NORMAL,
    }
}

pub(super) fn text_may_contain_heading(s: &str) -> bool {
    s.contains('#') || s.contains("===") || s.contains("---")
}

pub(super) fn make_setting_input(
    initial: &str,
    placeholder: &'static str,
    is_secret: bool,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) -> Entity<InputState> {
    let init = initial.to_owned();
    let entity = cx.new(|cx| {
        let mut state = InputState::new(&mut *window, cx).placeholder(placeholder);
        if is_secret {
            state = state.masked(true);
        }
        state
    });
    if !init.is_empty() {
        entity.update(cx, |s, cx| s.set_value(init, &mut *window, cx));
    }
    entity
}

pub(super) fn build_settings_inputs(
    s: &AppSettings,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) -> SettingsInputs {
    SettingsInputs {
        font_family: make_setting_input(
            &s.font_family,
            "留空为系统默认字体，例如 Microsoft YaHei / LXGW WenKai",
            false,
            window,
            cx,
        ),
        temp_dir: make_setting_input(
            &s.custom_temp_dir,
            "留空使用操作系统默认临时目录",
            false,
            window,
            cx,
        ),
        gh_owner: make_setting_input(&s.github.owner, "GitHub 用户名或组织名", false, window, cx),
        gh_repo: make_setting_input(&s.github.repo, "图床仓库名", false, window, cx),
        gh_branch: make_setting_input(&s.github.branch, "main", false, window, cx),
        gh_token: make_setting_input(
            &s.github.token,
            "ghp_... 或 github_pat_...",
            true,
            window,
            cx,
        ),
        gh_prefix: make_setting_input(&s.github.path_prefix, "images", false, window, cx),
        gh_domain: make_setting_input(
            &s.github.custom_domain,
            "可选，如 https://cdn.jsdelivr.net/gh/{owner}/{repo}@{branch}/{path}",
            false,
            window,
            cx,
        ),
        cos_secret_id: make_setting_input(
            &s.tencent_cos.secret_id,
            "AKID...",
            false,
            window,
            cx,
        ),
        cos_secret_key: make_setting_input(
            &s.tencent_cos.secret_key,
            "SecretKey",
            true,
            window,
            cx,
        ),
        cos_bucket: make_setting_input(
            &s.tencent_cos.bucket,
            "examplebucket-1250000000",
            false,
            window,
            cx,
        ),
        cos_region: make_setting_input(&s.tencent_cos.region, "ap-nanjing", false, window, cx),
        cos_prefix: make_setting_input(&s.tencent_cos.path_prefix, "images", false, window, cx),
        cos_domain: make_setting_input(
            &s.tencent_cos.custom_domain,
            "可选自定义域名",
            false,
            window,
            cx,
        ),
        cos_url_suffix: make_setting_input(
            &s.tencent_cos.url_suffix,
            "可选，如 ?imageMogr2/format/webp 或 !watermark",
            false,
            window,
            cx,
        ),
        oss_ak_id: make_setting_input(
            &s.aliyun_oss.access_key_id,
            "LTAI...",
            false,
            window,
            cx,
        ),
        oss_ak_secret: make_setting_input(
            &s.aliyun_oss.access_key_secret,
            "AccessKeySecret",
            true,
            window,
            cx,
        ),
        oss_bucket: make_setting_input(&s.aliyun_oss.bucket, "my-bucket", false, window, cx),
        oss_endpoint: make_setting_input(
            &s.aliyun_oss.endpoint,
            "oss-cn-hangzhou.aliyuncs.com",
            false,
            window,
            cx,
        ),
        oss_prefix: make_setting_input(&s.aliyun_oss.path_prefix, "images", false, window, cx),
        oss_domain: make_setting_input(
            &s.aliyun_oss.custom_domain,
            "可选自定义域名",
            false,
            window,
            cx,
        ),
        oss_url_suffix: make_setting_input(
            &s.aliyun_oss.url_suffix,
            "可选，如 ?x-oss-process=image/format,webp 或 !watermark",
            false,
            window,
            cx,
        ),
        web_api_url: make_setting_input(
            &s.custom_web.api_url,
            "https://img.example.com/api/v1/upload",
            false,
            window,
            cx,
        ),
        web_post_param: make_setting_input(
            &s.custom_web.post_param,
            "file",
            false,
            window,
            cx,
        ),
        web_json_path: make_setting_input(
            &s.custom_web.json_path,
            "留空自动识别，如 data.links.url / 0.src",
            false,
            window,
            cx,
        ),
        web_headers: make_setting_input(
            &s.custom_web.custom_headers,
            "可选，如 {\"Authorization\": \"Bearer xxx\"}",
            false,
            window,
            cx,
        ),
        web_body: make_setting_input(
            &s.custom_web.custom_body,
            "可选，如 {\"strategy_id\": 1} 或 {\"image\": \"{base64}\"}",
            false,
            window,
            cx,
        ),
    }
}

pub(super) fn set_input_if_diff(
    ent: &Entity<InputState>,
    val: &str,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) {
    if ent.read(cx).value().to_string() != val {
        let owned = val.to_owned();
        ent.update(cx, |st, cx| st.set_value(owned, &mut *window, cx));
    }
}

pub(super) fn sync_inputs_from_settings(
    inputs: &SettingsInputs,
    s: &AppSettings,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) {
    set_input_if_diff(&inputs.font_family, &s.font_family, window, cx);
    set_input_if_diff(&inputs.temp_dir, &s.custom_temp_dir, window, cx);
    set_input_if_diff(&inputs.gh_owner, &s.github.owner, window, cx);
    set_input_if_diff(&inputs.gh_repo, &s.github.repo, window, cx);
    set_input_if_diff(&inputs.gh_branch, &s.github.branch, window, cx);
    set_input_if_diff(&inputs.gh_token, &s.github.token, window, cx);
    set_input_if_diff(&inputs.gh_prefix, &s.github.path_prefix, window, cx);
    set_input_if_diff(&inputs.gh_domain, &s.github.custom_domain, window, cx);
    set_input_if_diff(&inputs.cos_secret_id, &s.tencent_cos.secret_id, window, cx);
    set_input_if_diff(&inputs.cos_secret_key, &s.tencent_cos.secret_key, window, cx);
    set_input_if_diff(&inputs.cos_bucket, &s.tencent_cos.bucket, window, cx);
    set_input_if_diff(&inputs.cos_region, &s.tencent_cos.region, window, cx);
    set_input_if_diff(&inputs.cos_prefix, &s.tencent_cos.path_prefix, window, cx);
    set_input_if_diff(&inputs.cos_domain, &s.tencent_cos.custom_domain, window, cx);
    set_input_if_diff(&inputs.cos_url_suffix, &s.tencent_cos.url_suffix, window, cx);
    set_input_if_diff(&inputs.oss_ak_id, &s.aliyun_oss.access_key_id, window, cx);
    set_input_if_diff(
        &inputs.oss_ak_secret,
        &s.aliyun_oss.access_key_secret,
        window,
        cx,
    );
    set_input_if_diff(&inputs.oss_bucket, &s.aliyun_oss.bucket, window, cx);
    set_input_if_diff(&inputs.oss_endpoint, &s.aliyun_oss.endpoint, window, cx);
    set_input_if_diff(&inputs.oss_prefix, &s.aliyun_oss.path_prefix, window, cx);
    set_input_if_diff(&inputs.oss_domain, &s.aliyun_oss.custom_domain, window, cx);
    set_input_if_diff(&inputs.oss_url_suffix, &s.aliyun_oss.url_suffix, window, cx);
    set_input_if_diff(&inputs.web_api_url, &s.custom_web.api_url, window, cx);
    set_input_if_diff(&inputs.web_post_param, &s.custom_web.post_param, window, cx);
    set_input_if_diff(&inputs.web_json_path, &s.custom_web.json_path, window, cx);
    set_input_if_diff(&inputs.web_headers, &s.custom_web.custom_headers, window, cx);
    set_input_if_diff(&inputs.web_body, &s.custom_web.custom_body, window, cx);
}

pub(super) fn sync_single_line_input(
    entity: &Entity<InputState>,
    target: &mut String,
    window: &mut Window,
    cx: &mut Context<EditorView>,
) -> bool {
    let raw = entity.read(cx).value().to_string();
    let cleaned = if raw.contains('\n') || raw.contains('\r') {
        let c = raw.replace(['\n', '\r'], "");
        entity.update(cx, |s, cx| s.set_value(c.clone(), &mut *window, cx));
        c
    } else {
        raw
    };
    if *target != cleaned {
        *target = cleaned;
        true
    } else {
        false
    }
}

/// 0×0 零干扰坐标探针：每帧将行窗格在窗口坐标系中的真实左上角 `(x, y)` 写入共享表，
/// 供全模式鼠标拖拽选区精准反查指针命中的块与字符偏移。
pub(super) fn row_bounds_probe(
    store: Rc<RefCell<Vec<RowHitBox>>>,
    ix: usize,
    source_pane: bool,
    row_w: f32,
    row_h: f32,
) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .left_0()
        .w(px(0.0))
        .h(px(0.0))
        .child(gpui_kit::canvas(
            |_, _, _| (),
            move |bounds, (), _, _| {
                let entry = RowHitBox {
                    ix,
                    source_pane,
                    x: bounds.origin.x.as_f32(),
                    y: bounds.origin.y.as_f32(),
                    w: row_w,
                    h: row_h,
                };
                if let Ok(mut list) = store.try_borrow_mut() {
                    if let Some(slot) = list
                        .iter_mut()
                        .find(|r| r.ix == ix && r.source_pane == source_pane)
                    {
                        *slot = entry;
                    } else {
                        list.push(entry);
                    }
                }
            },
        ))
}

/// 实时识别激活编辑块的 Markdown 格式标签，供编辑卡片右上角展示。
pub(super) fn detect_block_format_label(raw: &str) -> &'static str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "空白段落";
    }
    let parsed = markdown::parse_rich_block(trimmed);
    match parsed.nodes.first() {
        Some(RichNode::Heading { level, .. }) => match *level {
            1 => "H1 标题",
            2 => "H2 标题",
            3 => "H3 标题",
            4 => "H4 标题",
            5 => "H5 标题",
            _ => "H6 标题",
        },
        Some(RichNode::Table { .. }) => "表格",
        Some(RichNode::CodeBlock { .. }) => "代码块",
        Some(RichNode::Mermaid { .. }) => "Mermaid 图表",
        Some(RichNode::DisplayMath { .. }) => "公式块",
        Some(RichNode::Alert { .. }) => "提示块 (Alert)",
        Some(RichNode::Details { .. }) => "折叠块",
        Some(RichNode::Frontmatter { .. }) => "YAML 元信息",
        Some(RichNode::FootnoteDef { .. }) => "脚注定义",
        Some(RichNode::Quote { .. }) => "引用块",
        Some(RichNode::Image { .. }) => "图片",
        Some(RichNode::Rule) => "分割线",
        Some(RichNode::List { items }) => {
            if items
                .iter()
                .any(|it| matches!(it.marker, ListMarker::Task { .. }))
            {
                "任务列表"
            } else if items
                .first()
                .is_some_and(|it| matches!(it.marker, ListMarker::Ordered(_)))
            {
                "有序列表"
            } else {
                "无序列表"
            }
        }
        Some(RichNode::Paragraph { content }) => {
            if content.iter().any(|c| matches!(c, InlineItem::Math { .. })) {
                "含公式段落"
            } else if content.iter().any(|c| matches!(c, InlineItem::Image { .. })) {
                "图文段落"
            } else {
                "正文段落"
            }
        }
        None => "正文段落",
    }
}

pub(super) fn format_compact_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}

/// 将行内元素序列化为纯文本流，与 `render_inline_items` 消费的 `preview_text_cursor` 逐字节一致。
pub(super) fn append_inline_items_stream(out: &mut String, items: &[InlineItem]) {
    for item in items {
        match item {
            InlineItem::Text { text, .. } => out.push_str(text),
            InlineItem::Math { latex, display } => {
                if *display {
                    out.push_str("$$");
                    out.push_str(latex);
                    out.push_str("$$");
                } else {
                    out.push('$');
                    out.push_str(latex);
                    out.push('$');
                }
            }
            InlineItem::Image { alt, src, .. } => {
                out.push_str("![");
                out.push_str(alt);
                out.push_str("](");
                out.push_str(src);
                out.push(')');
            }
        }
    }
}

/// 将已解析的 `RichBlock` 序列化为渲染态纯文本流（节点间 `\n`、表格列间 `\t`），
/// 确保 `render_preview_block` 的选区高亮游标与剪贴板复制内容 100% 逐字节对齐。
pub(super) fn collect_rich_block_plain_text(block: &RichBlock) -> String {
    let mut out = String::new();
    for (ni, node) in block.nodes.iter().enumerate() {
        if ni > 0 {
            out.push('\n');
        }
        match node {
            RichNode::Heading { content, .. } | RichNode::Paragraph { content } => {
                append_inline_items_stream(&mut out, content);
            }
            RichNode::Quote { lines } | RichNode::Alert { lines, .. } => {
                for (li, line) in lines.iter().enumerate() {
                    if li > 0 {
                        out.push('\n');
                    }
                    append_inline_items_stream(&mut out, line);
                }
            }
            RichNode::Details {
                summary,
                body_lines,
            } => {
                out.push_str(summary);
                for l in body_lines {
                    out.push('\n');
                    out.push_str(l);
                }
            }
            RichNode::Frontmatter { entries } => {
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str(k);
                    out.push_str(": ");
                    out.push_str(v);
                }
            }
            RichNode::FootnoteDef { label, content } => {
                out.push_str("[^");
                out.push_str(label);
                out.push_str("]: ");
                append_inline_items_stream(&mut out, content);
            }
            RichNode::Mermaid { code } => {
                out.push_str(code);
            }
            RichNode::List { items } => {
                for (li, item) in items.iter().enumerate() {
                    if li > 0 {
                        out.push('\n');
                    }
                    append_inline_items_stream(&mut out, &item.content);
                }
            }
            RichNode::CodeBlock { code, .. } => {
                out.push_str(code);
            }
            RichNode::DisplayMath { latex } => {
                out.push_str("$$\n");
                out.push_str(latex);
                out.push_str("\n$$");
            }
            RichNode::Image { alt, src, .. } => {
                out.push_str("![");
                out.push_str(alt);
                out.push_str("](");
                out.push_str(src);
                out.push(')');
            }
            RichNode::Table { headers, rows } => {
                let col_count = headers
                    .len()
                    .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                    .max(1);
                let mut wrote_row = false;
                if !headers.is_empty() {
                    for ci in 0..col_count {
                        if ci > 0 {
                            out.push('\t');
                        }
                        if let Some(cell) = headers.get(ci) {
                            append_inline_items_stream(&mut out, cell);
                        }
                    }
                    wrote_row = true;
                }
                for row in rows {
                    if wrote_row {
                        out.push('\n');
                    }
                    for ci in 0..col_count {
                        if ci > 0 {
                            out.push('\t');
                        }
                        if let Some(cell) = row.get(ci) {
                            append_inline_items_stream(&mut out, cell);
                        }
                    }
                    wrote_row = true;
                }
            }
            RichNode::Rule => {
                out.push_str("---");
            }
        }
    }
    out
}

pub(super) fn escape_gfm_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\r', '\n'], " ")
}

pub(super) fn reconstruct_gfm_table_markdown(
    headers: &[Vec<InlineItem>],
    rows: &[Vec<Vec<InlineItem>>],
) -> String {
    let col_count = headers
        .len()
        .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
        .max(1);
    let mut lines = Vec::with_capacity(rows.len() + 2);
    let format_row = |cells: &[Vec<InlineItem>]| -> String {
        let mut line = String::from("|");
        for ci in 0..col_count {
            let mut raw_cell = String::new();
            if let Some(items) = cells.get(ci) {
                append_inline_items_stream(&mut raw_cell, items);
            }
            line.push(' ');
            line.push_str(&escape_gfm_cell(raw_cell.trim()));
            line.push_str(" |");
        }
        line
    };

    if !headers.is_empty() {
        lines.push(format_row(headers));
        let mut sep = String::from("|");
        for _ in 0..col_count {
            sep.push_str(" --- |");
        }
        lines.push(sep);
    }
    for row in rows {
        lines.push(format_row(row));
    }
    lines.join("\n")
}

/// 优先保留纯表格块的原始 Markdown（含对齐符号与行内标记），混合块则回退为规范 GFM 表格重建。
pub(super) fn table_markdown_for_copy(
    raw_block: &str,
    headers: &[Vec<InlineItem>],
    rows: &[Vec<Vec<InlineItem>>],
) -> String {
    let trimmed = raw_block.trim();
    if !trimmed.is_empty() {
        let non_empty: Vec<&str> = trimmed
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if !non_empty.is_empty() && non_empty.iter().all(|l| l.contains('|')) {
            return trimmed.to_owned();
        }
    }
    reconstruct_gfm_table_markdown(headers, rows)
}

pub(super) fn selection_highlight_bg(t: Theme) -> u32 {
    if t.bg_canvas < 0x404040 {
        0x2F3B6E
    } else {
        0xC7D2FE
    }
}

/// 将选区区间 `sel` 合并进已有的 `HighlightStyle` 列表，输出严格递增、互不重叠、
/// 且端点全部落在合法 UTF-8 字符边界的高亮区间，供 `StyledText::with_highlights` 安全渲染。
pub(super) fn merge_text_selection_highlight(
    text: &str,
    existing: Vec<(Range<usize>, HighlightStyle)>,
    sel: Range<usize>,
    t: Theme,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let len = text.len();
    let s = formatting::clamp_char_boundary(text, sel.start.min(len));
    let e = formatting::clamp_char_boundary(text, sel.end.min(len));
    if s >= e {
        return existing;
    }
    let sel_bg_hex = selection_highlight_bg(t);
    let base_sel_style = HighlightStyle {
        background_color: Some(rgb(sel_bg_hex).into()),
        ..Default::default()
    };

    let mut points = Vec::with_capacity(existing.len() * 2 + 2);
    points.push(s);
    points.push(e);
    for (r, _) in &existing {
        let rs = formatting::clamp_char_boundary(text, r.start.min(len));
        let re = formatting::clamp_char_boundary(text, r.end.min(len));
        if rs < re {
            points.push(rs);
            points.push(re);
        }
    }
    points.sort_unstable();
    points.dedup();

    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::with_capacity(points.len());
    for pair in points.windows(2) {
        let a = pair[0];
        let b = pair[1];
        if a >= b {
            continue;
        }
        let in_sel = a >= s && b <= e;
        let orig = existing
            .iter()
            .find(|(r, _)| r.start <= a && r.end >= b)
            .map(|(_, st)| st.clone());
        match (orig, in_sel) {
            (Some(mut st), true) => {
                st.background_color = Some(rgb(sel_bg_hex).into());
                out.push((a..b, st));
            }
            (Some(st), false) => {
                out.push((a..b, st));
            }
            (None, true) => {
                out.push((a..b, base_sel_style.clone()));
            }
            (None, false) => {}
        }
    }
    out
}

/// 判断字符是否为撤销分词边界（空白与常见中英文标点，保证单步撤销按词/标点/换行自然拆分）。
pub(super) fn is_word_break_char(c: char) -> bool {
    c.is_whitespace()
        || c.is_ascii_punctuation()
        || matches!(
            c,
            '，' | '。'
                | '、'
                | '；'
                | '：'
                | '！'
                | '？'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

/// 对比块内草稿前后快照，将本次改动归类为细粒度原子撤销步（返回 `(步类型, 变更字符数)`）。
pub(super) fn classify_draft_edit(old: &str, new: &str) -> (AtomicEditKind, usize) {
    let old_bytes = old.as_bytes();
    let new_bytes = new.as_bytes();
    let min_len = old_bytes.len().min(new_bytes.len());

    let mut prefix = 0usize;
    while prefix < min_len && old_bytes[prefix] == new_bytes[prefix] {
        prefix += 1;
    }
    while prefix > 0 && (!old.is_char_boundary(prefix) || !new.is_char_boundary(prefix)) {
        prefix -= 1;
    }

    let mut suffix = 0usize;
    let max_suffix = min_len - prefix;
    while suffix < max_suffix
        && old_bytes[old_bytes.len() - 1 - suffix] == new_bytes[new_bytes.len() - 1 - suffix]
    {
        suffix += 1;
    }
    while suffix > 0
        && (!old.is_char_boundary(old.len() - suffix)
            || !new.is_char_boundary(new.len() - suffix))
    {
        suffix -= 1;
    }

    let removed = &old[prefix..old.len() - suffix];
    let inserted = &new[prefix..new.len() - suffix];
    let rem_chars = removed.chars().count();
    let ins_chars = inserted.chars().count();

    if ins_chars == 0 && rem_chars > 0 {
        if rem_chars == 1 && !removed.contains('\n') && !removed.contains('\r') {
            return (AtomicEditKind::Delete, 1);
        }
        return (AtomicEditKind::Discrete, rem_chars);
    }

    if rem_chars == 0 && ins_chars > 0 {
        if inserted.contains('\n') || inserted.contains('\r') {
            return (AtomicEditKind::Newline, ins_chars);
        }
        if ins_chars == 1 {
            if let Some(ch) = inserted.chars().next() {
                if is_word_break_char(ch) {
                    return (AtomicEditKind::WhitespaceOrPunct, 1);
                }
                return (AtomicEditKind::TypingWord, 1);
            }
        }
        return (AtomicEditKind::Discrete, ins_chars);
    }

    (AtomicEditKind::Discrete, rem_chars.max(ins_chars).max(1))
}

/// 计算字节偏移 `cursor` 所在逻辑行的 `(line_start, line_end)`（自动剥离行尾 `\r`，保证 UTF-8 合法边界）。
pub(super) fn line_bounds_at(text: &str, cursor: usize) -> (usize, usize) {
    let pos = formatting::clamp_char_boundary(text, cursor.min(text.len()));
    let start = text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let mut end = text[pos..]
        .find('\n')
        .map(|i| pos + i)
        .unwrap_or(text.len());
    if end > start && text.as_bytes()[end - 1] == b'\r' {
        end -= 1;
    }
    (start, end)
}

pub(super) fn iter_line_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            out.push((start, end));
            start = i + 1;
        }
        i += 1;
    }
    let end = if bytes.len() > start && bytes[bytes.len() - 1] == b'\r' {
        bytes.len() - 1
    } else {
        bytes.len()
    };
    out.push((start, end));
    out
}

/// 解析单行反引号代码块围栏（最多 3 个前导空格，至少 3 个 `` ` ``），返回 `(前导缩进, 反引号数, 围栏后内容)`。
pub(super) fn parse_backtick_fence_line(line: &str) -> Option<(&str, usize, &str)> {
    let indent_len = line.bytes().take_while(|&b| b == b' ').count();
    if indent_len > 3 {
        return None;
    }
    let rest = &line[indent_len..];
    let ticks = rest.bytes().take_while(|&b| b == b'`').count();
    if ticks < 3 {
        return None;
    }
    Some((&line[..indent_len], ticks, &rest[ticks..]))
}

/// 检测光标是否正位于一个开头代码块围栏行（如 ```` ``` ```` 或 ```` ```b ````），
/// 返回 `Some((line_start, line_end, lang_prefix, is_unclosed))`；若位于闭合围栏行或已有代码块内部则返回 `None`。
pub(super) fn detect_opening_code_fence_at_cursor(
    text: &str,
    cursor: usize,
) -> Option<(usize, usize, String, bool)> {
    let pos = formatting::clamp_char_boundary(text, cursor.min(text.len()));
    let (line_start, line_end) = line_bounds_at(text, pos);
    let cur_line = &text[line_start..line_end];
    let (indent, ticks, after) = parse_backtick_fence_line(cur_line)?;
    let fence_end = line_start + indent.len() + ticks;
    if pos < fence_end {
        return None;
    }
    if after.contains('`') || after.chars().any(char::is_whitespace) {
        return None;
    }

    let lines = iter_line_ranges(text);
    let mut open_before: Option<usize> = None;
    for &(ls, le) in &lines {
        if ls >= line_start {
            break;
        }
        if let Some((_, t, a)) = parse_backtick_fence_line(&text[ls..le]) {
            if let Some(open) = open_before {
                if t >= open && a.trim().is_empty() {
                    open_before = None;
                }
            } else if !a.contains('`') {
                open_before = Some(t);
            }
        }
    }
    if open_before.is_some() {
        return None;
    }

    let mut open_after: Option<usize> = Some(ticks);
    for &(ls, le) in &lines {
        if ls <= line_start {
            continue;
        }
        if let Some((_, t, a)) = parse_backtick_fence_line(&text[ls..le]) {
            if let Some(open) = open_after {
                if t >= open && a.trim().is_empty() {
                    open_after = None;
                }
            } else if !a.contains('`') {
                open_after = Some(t);
            }
        }
    }
    Some((line_start, line_end, after.to_owned(), open_after.is_some()))
}

/// 在开头围栏行按下 `Enter`（或从语言补全浮层确认候选语言）时计算自动闭合结果 `(next_text, next_cursor)`：
/// - ```` ``` ```` / ```` ```lang ```` -> 自动补全尾部 ```` ``` ```` 并将光标置于首尾标记之间的空行；
/// - 已闭合代码块确认语言补全 -> 仅更新开头语言名并将光标移至下一行，不重复插入尾部 ```` ``` ````；
/// - `$$` -> 自动补全为 `"$$\n\n$$"` 并将光标置于首尾 `$$` 之间的空行；
/// - 处于闭合围栏行或代码块内部时返回 `None`，不误触发。
pub(super) fn compute_auto_close_on_enter(
    text: &str,
    cursor: usize,
    override_lang: Option<&str>,
) -> Option<(String, usize)> {
    let pos = formatting::clamp_char_boundary(text, cursor.min(text.len()));
    let (line_start, line_end) = line_bounds_at(text, pos);
    let cur_line = &text[line_start..line_end];
    let lines = iter_line_ranges(text);

    // 先扫描光标所在行之前是否已处于未闭合代码块内部，并统计此前块外 `$$` 围栏数。
    let mut open_code_before: Option<usize> = None;
    let mut math_fences_before = 0usize;
    for &(ls, le) in &lines {
        if ls >= line_start {
            break;
        }
        let ln = &text[ls..le];
        if let Some((_, t, a)) = parse_backtick_fence_line(ln) {
            if let Some(open) = open_code_before {
                if t >= open && a.trim().is_empty() {
                    open_code_before = None;
                }
            } else if !a.contains('`') {
                open_code_before = Some(t);
            }
        } else if open_code_before.is_none() && ln.trim() == "$$" {
            math_fences_before += 1;
        }
    }

    if open_code_before.is_some() {
        return None;
    }

    // 1) 代码块开头围栏：``` 或 ```lang
    if let Some((indent, ticks, after)) = parse_backtick_fence_line(cur_line) {
        let fence_end = line_start + indent.len() + ticks;
        let at_eol = text[pos.min(line_end)..line_end].trim().is_empty();
        if pos < fence_end || after.contains('`') || (override_lang.is_none() && !at_eol) {
            return None;
        }

        let mut open_after: Option<usize> = Some(ticks);
        for &(ls, le) in &lines {
            if ls <= line_start {
                continue;
            }
            if let Some((_, t, a)) = parse_backtick_fence_line(&text[ls..le]) {
                if let Some(open) = open_after {
                    if t >= open && a.trim().is_empty() {
                        open_after = None;
                    }
                } else if !a.contains('`') {
                    open_after = Some(t);
                }
            }
        }
        let is_unclosed = open_after.is_some();
        if !is_unclosed && override_lang.is_none() {
            return None;
        }

        let lang = override_lang.unwrap_or_else(|| after.trim());
        let ticks_str = "`".repeat(ticks);
        let header = format!("{indent}{ticks_str}{lang}");
        let tail = &text[line_end..];

        if !is_unclosed {
            let nl_len = if tail.starts_with("\r\n") {
                2
            } else if tail.starts_with('\n') {
                1
            } else {
                0
            };
            let next_text = format!("{}{}{}", &text[..line_start], header, tail);
            let next_cursor = line_start + header.len() + nl_len;
            return Some((next_text, next_cursor));
        }

        if tail.trim().is_empty() {
            let next_text = format!(
                "{}{header}\n{indent}\n{indent}{ticks_str}",
                &text[..line_start]
            );
            let next_cursor = line_start + header.len() + 1 + indent.len();
            return Some((next_text, next_cursor));
        }

        let trimmed_tail = tail.trim_end_matches(['\r', '\n']);
        if override_lang.is_some() {
            let nl_len = if tail.starts_with("\r\n") {
                2
            } else if tail.starts_with('\n') {
                1
            } else {
                0
            };
            let next_text = format!(
                "{}{header}{trimmed_tail}\n{indent}{ticks_str}",
                &text[..line_start]
            );
            let next_cursor = line_start + header.len() + nl_len;
            return Some((next_text, next_cursor));
        }

        let next_text = format!(
            "{}{header}\n{indent}{trimmed_tail}\n{indent}{ticks_str}",
            &text[..line_start]
        );
        let next_cursor = line_start + header.len() + 1 + indent.len();
        return Some((next_text, next_cursor));
    }

    // 2) 公式块开头围栏：$$
    if override_lang.is_some() {
        return None;
    }
    let indent_len = cur_line.bytes().take_while(|&b| b == b' ').count();
    if indent_len > 3 || cur_line[indent_len..].trim() != "$$" {
        return None;
    }
    let at_eol = text[pos.min(line_end)..line_end].trim().is_empty();
    if pos < line_start + indent_len + 2 || !at_eol {
        return None;
    }
    // 此前块外已有奇数个 `$$` -> 当前行为闭合围栏，直接放行普通换行。
    if math_fences_before % 2 == 1 {
        return None;
    }

    let mut code_open: Option<usize> = None;
    let mut math_open = true;
    for &(ls, le) in &lines {
        if ls <= line_start {
            continue;
        }
        let ln = &text[ls..le];
        if let Some((_, t, a)) = parse_backtick_fence_line(ln) {
            if let Some(open) = code_open {
                if t >= open && a.trim().is_empty() {
                    code_open = None;
                }
            } else if !a.contains('`') {
                code_open = Some(t);
            }
        } else if code_open.is_none() && ln.trim() == "$$" {
            math_open = !math_open;
        }
    }
    if !math_open {
        return None;
    }

    let indent = &cur_line[..indent_len];
    let tail = &text[line_end..];
    if tail.trim().is_empty() {
        let next_text = format!("{}{indent}$$\n{indent}\n{indent}$$", &text[..line_start]);
        let next_cursor = line_start + indent.len() + 3 + indent.len();
        return Some((next_text, next_cursor));
    }

    let trimmed_tail = tail.trim_end_matches(['\r', '\n']);
    let next_text = format!(
        "{}{indent}$$\n{indent}{trimmed_tail}\n{indent}$$",
        &text[..line_start]
    );
    let next_cursor = line_start + indent.len() + 3 + indent.len();
    Some((next_text, next_cursor))
}

/// 估算左侧边栏当前页签内容总高度（用于展开目录首帧在 GPUI 排版产出 `max_offset` 前即刻显示滚动条）。
pub(super) fn estimate_sidebar_tab_content_height(
    tab: usize,
    has_workspace: bool,
    folder_entry_count: usize,
    recent_count: usize,
    heading_count: usize,
    has_hard_split: bool,
) -> f32 {
    match tab {
        0 => {
            let mut h = 30.0f32;
            if !has_workspace {
                h += 112.0;
            } else if folder_entry_count == 0 {
                h += 44.0;
            } else {
                let shown = folder_entry_count.min(SIDEBAR_TREE_RENDER_CAP);
                h += (shown as f32) * 28.0;
                if folder_entry_count > shown {
                    h += 26.0;
                }
            }
            if recent_count > 0 {
                h += 36.0 + (recent_count.min(6) as f32) * 27.0;
            }
            h + 12.0
        }
        1 => {
            let body = if heading_count == 0 {
                56.0
            } else {
                (heading_count.min(1024) as f32) * 32.0
            };
            32.0 + body + 12.0
        }
        _ => 390.0 + if has_hard_split { 52.0 } else { 0.0 },
    }
}

