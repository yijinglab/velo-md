//! 视口级 Markdown 解析。
//!
//! 只对 `VirtualList` 当前可见、且不是 `active_block` 的块调用 `parse_block`；
//! 其余块零解析开销（对应 `PLAN.md` Day 3 的硬性要求）。
//!
//! 实现上刻意只匹配 `Event::Start(tag)` / `Event::End(_)` / 文本与公式事件，
//! 样式由标签栈推导，从而不依赖 `TagEnd` 各变体的具体形状。

use std::borrow::Cow;
use std::hash::{BuildHasher, Hasher};
use std::sync::OnceLock;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag};
use smallvec::SmallVec;

/// 单个文本段的样式。字重/字号由 UI 层按此映射到 gpui 样式链。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanStyle {
    Text,
    Heading(u8),
    Bold,
    Italic,
    BoldItalic,
    Strike,
    Link,
    Quote,
    Code,
    CodeBlock,
    Task(bool),
    Superscript,
    Subscript,
    FootnoteRef,
}

/// GitHub Alerts 语义提示框类型（`> [!NOTE]` 等）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlertKind {
    Note,
    Tip,
    Important,
    Warning,
    Caution,
}

impl AlertKind {
    pub fn from_marker(marker: &str) -> Option<Self> {
        match marker.trim().to_ascii_uppercase().as_str() {
            "[!NOTE]" => Some(Self::Note),
            "[!TIP]" => Some(Self::Tip),
            "[!IMPORTANT]" => Some(Self::Important),
            "[!WARNING]" => Some(Self::Warning),
            "[!CAUTION]" => Some(Self::Caution),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Note => "NOTE · 注意",
            Self::Tip => "TIP · 提示",
            Self::Important => "IMPORTANT · 重要",
            Self::Warning => "WARNING · 警告",
            Self::Caution => "CAUTION · 危险",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Note => "ℹ",
            Self::Tip => "💡",
            Self::Important => "★",
            Self::Warning => "⚠",
            Self::Caution => "⛔",
        }
    }
}

/// 一个块的渲染片段。
#[derive(Debug, Clone, PartialEq)]
pub enum Segment {
    Styled {
        text: String,
        style: SpanStyle,
    },
    Math {
        latex: String,
        display: bool,
        hash: u64,
    },
    /// 围栏代码块：语言标签 + 代码正文。
    CodeBlock {
        lang: String,
        code: String,
    },
    /// 水平分割线。
    Rule,
}

impl Segment {
    pub fn text(&self) -> &str {
        match self {
            Segment::Styled { text, .. } => text.as_str(),
            Segment::Math { latex, .. } => latex.as_str(),
            Segment::CodeBlock { code, .. } => code.as_str(),
            Segment::Rule => "",
        }
    }
}

fn hasher() -> &'static ahash::RandomState {
    static H: OnceLock<ahash::RandomState> = OnceLock::new();
    H.get_or_init(|| {
        ahash::RandomState::with_seeds(0x9E37_79B9, 0x7F4A_7C15, 0x85EB_CA6B, 0xC2B2_AE35)
    })
}

/// 公式缓存键：`(latex, display, scale_bits)` 的 64 位哈希。
pub fn math_hash(latex: &str, display: bool, scale_bits: u32) -> u64 {
    let mut h = hasher().build_hasher();
    h.write(latex.as_bytes());
    h.write_u8(u8::from(display));
    h.write_u32(scale_bits);
    h.finish()
}

fn heading_number(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// 由标签栈推导当前文本段应有的样式（后出现的标题/代码块优先）。
fn style_of(stack: &[Tag<'_>]) -> SpanStyle {
    let mut heading = None;
    let mut bold = false;
    let mut italic = false;
    let mut strike = false;
    let mut link = false;
    let mut quote = false;
    let mut code_block = false;

    for tag in stack {
        match tag {
            Tag::Heading { level, .. } => heading = Some(heading_number(*level)),
            Tag::Strong => bold = true,
            Tag::Emphasis => italic = true,
            Tag::Strikethrough => strike = true,
            Tag::Link { .. } => link = true,
            Tag::BlockQuote(_) => quote = true,
            Tag::CodeBlock(_) => code_block = true,
            _ => {}
        }
    }

    if let Some(level) = heading {
        return SpanStyle::Heading(level);
    }
    if code_block {
        return SpanStyle::CodeBlock;
    }
    if strike {
        return SpanStyle::Strike;
    }
    if link {
        return SpanStyle::Link;
    }
    match (bold, italic) {
        (true, true) => SpanStyle::BoldItalic,
        (true, false) => SpanStyle::Bold,
        (false, true) => SpanStyle::Italic,
        (false, false) if quote => SpanStyle::Quote,
        (false, false) => SpanStyle::Text,
    }
}

fn push_styled(out: &mut Vec<Segment>, text: &str, style: SpanStyle) {
    if text.is_empty() {
        return;
    }
    // 与上一段同样式则合并，减少 span 数量（上屏元素越少，帧耗时越低）。
    if let Some(Segment::Styled {
        text: prev,
        style: prev_style,
    }) = out.last_mut()
    {
        if *prev_style == style {
            prev.push_str(text);
            return;
        }
    }
    out.push(Segment::Styled {
        text: text.to_string(),
        style,
    });
}

/// 解析单个块。Markdown 控制符在输出里被完全隐藏。
pub fn parse_block(text: &str) -> Vec<Segment> {
    let normalized = normalize_latex_delimiters_for_cmark(text);
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let mut out: Vec<Segment> = Vec::new();
    let mut stack: Vec<Tag<'_>> = Vec::new();
    // 围栏代码块需要把块内文本攒起来整体输出，而不是逐段染色。
    let mut code: Option<(String, String)> = None;

    for ev in Parser::new_ext(&normalized, opts) {
        match ev {
            Event::Start(tag) => {
                if let Tag::CodeBlock(kind) = &tag {
                    let lang = match kind {
                        CodeBlockKind::Fenced(lang) => lang.to_string(),
                        CodeBlockKind::Indented => String::new(),
                    };
                    code = Some((lang, String::new()));
                }
                stack.push(tag);
            }
            Event::End(_) => {
                stack.pop();
                // 代码块闭合：栈里已无 CodeBlock，把攒到的正文整体吐出。
                if code.is_some() && !stack.iter().any(|t| matches!(t, Tag::CodeBlock(_))) {
                    if let Some((lang, body)) = code.take() {
                        if is_math_fence_lang(&lang) {
                            let latex = body.trim().to_string();
                            out.push(Segment::Math {
                                hash: math_hash(&latex, true, 0),
                                latex,
                                display: true,
                            });
                        } else {
                            out.push(Segment::CodeBlock {
                                lang,
                                code: body.trim_end_matches('\n').to_string(),
                            });
                        }
                    }
                }
            }
            Event::Text(s) => {
                if let Some((_, body)) = code.as_mut() {
                    body.push_str(&s);
                } else {
                    push_styled(&mut out, &s, style_of(&stack));
                }
            }
            Event::Code(s) => push_styled(&mut out, &s, SpanStyle::Code),
            Event::TaskListMarker(done) => push_styled(
                &mut out,
                if done { "☑ " } else { "☐ " },
                SpanStyle::Task(done),
            ),
            Event::InlineMath(s) => out.push(Segment::Math {
                hash: math_hash(&s, false, 0),
                latex: s.to_string(),
                display: false,
            }),
            Event::DisplayMath(s) => out.push(Segment::Math {
                hash: math_hash(&s, true, 0),
                latex: s.to_string(),
                display: true,
            }),
            Event::Rule => out.push(Segment::Rule),
            Event::SoftBreak | Event::HardBreak => push_styled(&mut out, " ", SpanStyle::Text),
            _ => {}
        }
    }

    out
}

/// 富文本块内的行内元素：带样式文本、行内/嵌入公式、或嵌套图片（如列表项/引用/表格内的截图）。
#[derive(Debug, Clone, PartialEq)]
pub enum InlineItem {
    Text { text: String, style: SpanStyle },
    Math { latex: String, display: bool },
    Image {
        alt: String,
        src: String,
        width_hint: Option<f32>,
    },
}

/// 列表项前缀标记。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListMarker {
    /// 无序圆点列表（含嵌套层级）。
    Bullet(u8),
    /// 有序编号列表。
    Ordered(u64),
    /// 任务复选框（`ordinal` 与 `Document::toggle_task_in_block` 的 0-based 序号对齐）。
    Task { checked: bool, ordinal: usize },
}

/// 单条列表项。
#[derive(Debug, Clone, PartialEq)]
pub struct RichListItem {
    pub depth: u8,
    pub marker: ListMarker,
    pub content: Vec<InlineItem>,
}

/// 块级多行排版节点。
#[derive(Debug, Clone, PartialEq)]
pub enum RichNode {
    Heading {
        level: u8,
        content: Vec<InlineItem>,
    },
    Paragraph {
        content: Vec<InlineItem>,
    },
    Quote {
        lines: Vec<Vec<InlineItem>>,
    },
    List {
        items: Vec<RichListItem>,
    },
    CodeBlock {
        lang: String,
        code: String,
    },
    DisplayMath {
        latex: String,
    },
    /// 块级图片卡片（兼容 Windows 含空格/反斜杠路径、相对路径、`file://`、`data:` URI 与 HTML `<img>`）。
    Image {
        alt: String,
        src: String,
        width_hint: Option<f32>,
    },
    Table {
        headers: Vec<Vec<InlineItem>>,
        rows: Vec<Vec<Vec<InlineItem>>>,
    },
    /// GitHub Alerts 五色语义提示块（`> [!NOTE]` / `[!TIP]` / `[!IMPORTANT]` / `[!WARNING]` / `[!CAUTION]`）。
    Alert {
        kind: AlertKind,
        lines: Vec<Vec<InlineItem>>,
    },
    /// `<details><summary>...</summary>...</details>` 可交互折叠块。
    Details {
        summary: String,
        body_lines: Vec<String>,
    },
    /// 文档头部 YAML Frontmatter 结构化元信息卡片。
    Frontmatter {
        entries: Vec<(String, String)>,
    },
    /// 脚注定义块（`[^id]: 正文说明`）。
    FootnoteDef {
        label: String,
        content: Vec<InlineItem>,
    },
    /// 原生 Mermaid 矢量图表块（```` ```mermaid ````）。
    Mermaid {
        code: String,
    },
    Rule,
}

/// 单个文档块的完整多行排版结构（仅对视口内可见且未激活的块调用）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RichBlock {
    pub nodes: Vec<RichNode>,
}

#[derive(Default)]
struct TableBuilder {
    headers: Vec<Vec<InlineItem>>,
    rows: Vec<Vec<Vec<InlineItem>>>,
    current_row: Vec<Vec<InlineItem>>,
    current_cell: Vec<InlineItem>,
    in_head: bool,
    in_cell: bool,
}

fn push_inline_text(target: &mut Vec<InlineItem>, text: &str, style: SpanStyle) {
    if text.is_empty() {
        return;
    }
    if let Some(InlineItem::Text {
        text: prev,
        style: prev_style,
    }) = target.last_mut()
    {
        if *prev_style == style {
            prev.push_str(text);
            return;
        }
    }
    target.push(InlineItem::Text {
        text: text.to_string(),
        style,
    });
}

/// 预处理 Markdown 图片语法，使 `pulldown-cmark` 能够无损解析含空格、反斜杠与括号的
/// Windows/Typora 路径（如 `![1554871479817](F:\我的坚果云\Typora\MSF 3rd\1554871479817.png)`）。
///
/// 不含 `![` 的普通段落零分配直接借用返回，对 50MB 文档零开销。
pub fn normalize_markdown_images_for_cmark(text: &str) -> Cow<'_, str> {
    if !text.contains("![") {
        return Cow::Borrowed(text);
    }

    let mut out = String::with_capacity(text.len() + 32);
    let mut changed = false;
    let mut in_fence: Option<(u8, usize)> = None;

    for segment in text.split_inclusive('\n') {
        let line_no_nl = segment.trim_end_matches(&['\n', '\r'][..]);
        let nl_suffix = &segment[line_no_nl.len()..];

        // 跳过围栏代码块内部，避免改写示例代码里的 Markdown 图片语法。
        let trimmed_lead = line_no_nl.trim_start_matches(' ');
        let lead_spaces = line_no_nl.len() - trimmed_lead.len();
        if let Some((marker, min_len)) = in_fence {
            if lead_spaces <= 3 {
                let run = trimmed_lead.bytes().take_while(|&b| b == marker).count();
                if run >= min_len && trimmed_lead[run..].bytes().all(|b| b == b' ' || b == b'\t') {
                    in_fence = None;
                }
            }
            out.push_str(segment);
            continue;
        } else if lead_spaces <= 3 {
            if let Some(&first) = trimmed_lead.as_bytes().first() {
                if first == b'`' || first == b'~' {
                    let run = trimmed_lead.bytes().take_while(|&b| b == first).count();
                    if run >= 3 && !(first == b'`' && trimmed_lead[run..].as_bytes().contains(&b'`')) {
                        in_fence = Some((first, run));
                        out.push_str(segment);
                        continue;
                    }
                }
            }
        }

        if !line_no_nl.contains("![") {
            out.push_str(segment);
            continue;
        }

        if rewrite_images_on_line(line_no_nl, &mut out) {
            changed = true;
        }
        out.push_str(nl_suffix);
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

fn rewrite_images_on_line(line: &str, out: &mut String) -> bool {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut code_ticks = 0usize;
    let mut changed = false;

    while i < len {
        // 追踪行内反引号代码段，避免改写 `` `![alt](path)` ``。
        if bytes[i] == b'`' {
            let mut run = 0usize;
            while i + run < len && bytes[i + run] == b'`' {
                run += 1;
            }
            if code_ticks == 0 {
                code_ticks = run;
            } else if code_ticks == run {
                code_ticks = 0;
            }
            out.push_str(&line[i..i + run]);
            i += run;
            continue;
        }

        if code_ticks == 0 && bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'[') {
            if let Some((alt_end, dest_start, dest_end, raw_dest, title_part)) =
                parse_inline_image_span(line, i)
            {
                let needs_wrap = raw_dest.bytes().any(|b| {
                    b == b' ' || b == b'\\' || b == b'(' || b == b')' || b == b'<' || b == b'>'
                });
                if needs_wrap || bytes.get(dest_start) == Some(&b'<') {
                    changed = true;
                    // 复制 `![alt](`
                    out.push_str(&line[i..=alt_end + 1]);
                    out.push('<');
                    for ch in raw_dest.chars() {
                        match ch {
                            '\\' => out.push_str("\\\\"),
                            '<' => out.push_str("%3C"),
                            '>' => out.push_str("%3E"),
                            _ => out.push(ch),
                        }
                    }
                    out.push('>');
                    if !title_part.is_empty() {
                        out.push(' ');
                        out.push_str(title_part);
                    }
                    out.push(')');
                    i = dest_end + 1;
                    continue;
                }
            }
        }

        let ch_len = line[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        out.push_str(&line[i..i + ch_len]);
        i += ch_len;
    }

    changed
}

/// 尝试在单行 `line` 的 `start`（指向 `![`）处匹配 `![alt](dest [title])`。
/// 返回 `(closing_bracket_idx, dest_open_after_paren, closing_paren_idx, raw_dest, title_part)`。
fn parse_inline_image_span<'a>(
    line: &'a str,
    start: usize,
) -> Option<(usize, usize, usize, &'a str, &'a str)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    // 1) 找匹配的 `]`（支持嵌套 `[...]` 与 `\]` 转义）
    let mut j = start + 2;
    let mut bracket_depth = 1usize;
    while j < len {
        if bytes[j] == b'\\' && j + 1 < len {
            j += 2;
            continue;
        }
        if bytes[j] == b'[' {
            bracket_depth += 1;
        } else if bytes[j] == b']' {
            bracket_depth -= 1;
            if bracket_depth == 0 {
                break;
            }
        }
        j += 1;
    }
    if j >= len || bytes.get(j + 1) != Some(&b'(') {
        return None;
    }

    let alt_end = j;
    let dest_open = j + 2;
    let mut k = dest_open;
    while k < len && (bytes[k] == b' ' || bytes[k] == b'\t') {
        k += 1;
    }
    if k >= len {
        return None;
    }

    // 情况 A：已经用 `<...>` 包裹
    if bytes[k] == b'<' {
        let inner_start = k + 1;
        let mut m = inner_start;
        while m < len && bytes[m] != b'>' {
            m += 1;
        }
        if m >= len {
            return None;
        }
        let raw_dest = &line[inner_start..m];
        let mut close_p = m + 1;
        while close_p < len && bytes[close_p] != b')' {
            close_p += 1;
        }
        if close_p >= len {
            return None;
        }
        let title_part = line[m + 1..close_p].trim();
        return Some((alt_end, k, close_p, raw_dest, title_part));
    }

    // 情况 B：裸路径（支持含空格如 `MSF 3rd`、反斜杠与成对括号如 `img (1).png`）
    let mut m = k;
    let mut paren_depth = 0usize;
    while m < len {
        match bytes[m] {
            b'(' => paren_depth += 1,
            b')' => {
                if paren_depth == 0 {
                    break;
                }
                paren_depth -= 1;
            }
            _ => {}
        }
        m += 1;
    }
    if m >= len {
        return None;
    }

    let inner = line[k..m].trim();
    if inner.is_empty() {
        return None;
    }

    // 检查尾部是否带可选引号标题：`path/to/img.png "title"` 或 `'title'`
    let (raw_dest, title_part) = split_optional_image_title(inner);
    if raw_dest.is_empty() {
        return None;
    }
    Some((alt_end, k, m, raw_dest, title_part))
}

fn split_optional_image_title(inner: &str) -> (&str, &str) {
    let trimmed = inner.trim();
    for quote in ['"', '\''] {
        if trimmed.ends_with(quote) && trimmed.len() >= 4 {
            let without_last = &trimmed[..trimmed.len() - 1];
            if let Some(open_q) = without_last.rfind(quote) {
                if open_q >= 2 && trimmed.as_bytes()[open_q - 1] == b' ' {
                    let dest = trimmed[..open_q].trim_end();
                    let title = &trimmed[open_q..];
                    if !dest.is_empty() {
                        return (dest, title);
                    }
                }
            }
        }
    }
    (trimmed, "")
}

/// 解析 Typora / Markdown 中常见的 HTML `<img src="..." alt="..." width="..." style="zoom:50%;" />`。
fn parse_html_img_tag(html: &str) -> Option<(String, String, Option<f32>)> {
    let lower = html.to_ascii_lowercase();
    let img_pos = lower.find("<img")?;
    let after = html.as_bytes().get(img_pos + 4)?;
    if !after.is_ascii_whitespace() {
        return None;
    }
    let tag_slice = &html[img_pos + 4..];
    let tag_end = tag_slice.find('>')?;
    let attrs = &tag_slice[..tag_end];

    let src = extract_html_attr(attrs, "src")?;
    if src.trim().is_empty() {
        return None;
    }
    let alt = extract_html_attr(attrs, "alt").unwrap_or_default();
    let mut width_hint = extract_html_attr(attrs, "width").and_then(|w| parse_width_or_zoom(&w));
    if width_hint.is_none() {
        if let Some(style) = extract_html_attr(attrs, "style") {
            width_hint = parse_style_zoom_or_width(&style);
        }
    }
    Some((src, alt, width_hint))
}

fn extract_html_attr(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(rel) = lower[search_from..].find(name) {
        let pos = search_from + rel;
        let prev_ok = pos == 0
            || attrs.as_bytes()[pos - 1].is_ascii_whitespace()
            || attrs.as_bytes()[pos - 1] == b';';
        let after_name = pos + name.len();
        search_from = after_name;
        if !prev_ok {
            continue;
        }
        let rest = attrs[after_name..].trim_start();
        let Some(after_eq) = rest.strip_prefix('=') else {
            continue;
        };
        let val_start = after_eq.trim_start();
        if let Some(q) = val_start.chars().next() {
            if q == '"' || q == '\'' {
                let inner = &val_start[1..];
                let end = inner.find(q)?;
                return Some(inner[..end].to_owned());
            }
            let end = val_start
                .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                .unwrap_or(val_start.len());
            return Some(val_start[..end].to_owned());
        }
    }
    None
}

fn parse_width_or_zoom(raw: &str) -> Option<f32> {
    let s = raw.trim().to_ascii_lowercase();
    if let Some(pct) = s.strip_suffix('%') {
        let v = pct.trim().parse::<f32>().ok()?;
        if v > 0.0 && v <= 400.0 {
            return Some((v / 100.0).clamp(0.05, 1.0));
        }
        return None;
    }
    let clean = s.strip_suffix("px").unwrap_or(&s).trim();
    let v = clean.parse::<f32>().ok()?;
    if v > 0.0 { Some(v) } else { None }
}

fn parse_style_zoom_or_width(style: &str) -> Option<f32> {
    for decl in style.split(';') {
        let Some((k, v)) = decl.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        if key == "zoom" {
            let val = v.trim();
            if let Some(pct) = val.strip_suffix('%') {
                if let Ok(p) = pct.trim().parse::<f32>() {
                    if p > 0.0 {
                        return Some((p / 100.0).clamp(0.05, 1.0));
                    }
                }
            } else if let Ok(z) = val.parse::<f32>() {
                if z > 0.0 {
                    return Some(z.clamp(0.05, 1.0));
                }
            }
        } else if key == "width" {
            if let Some(w) = parse_width_or_zoom(v) {
                return Some(w);
            }
        }
    }
    None
}

/// 按文档阅读顺序收集块内全部图片引用 `(src, width_hint)`，供行高联动与 Lookahead-3 预加载使用。
pub fn collect_block_images<'a>(block: &'a RichBlock, out: &mut Vec<(&'a str, Option<f32>)>) {
    fn collect_inline<'a>(items: &'a [InlineItem], out: &mut Vec<(&'a str, Option<f32>)>) {
        for item in items {
            if let InlineItem::Image {
                src, width_hint, ..
            } = item
            {
                out.push((src.as_str(), *width_hint));
            }
        }
    }

    for node in &block.nodes {
        match node {
            RichNode::Image {
                src, width_hint, ..
            } => out.push((src.as_str(), *width_hint)),
            RichNode::Heading { content, .. }
            | RichNode::Paragraph { content }
            | RichNode::FootnoteDef { content, .. } => collect_inline(content, out),
            RichNode::Quote { lines } | RichNode::Alert { lines, .. } => {
                for line in lines {
                    collect_inline(line, out);
                }
            }
            RichNode::List { items } => {
                for item in items {
                    collect_inline(&item.content, out);
                }
            }
            RichNode::Table { headers, rows } => {
                for cell in headers {
                    collect_inline(cell, out);
                }
                for row in rows {
                    for cell in row {
                        collect_inline(cell, out);
                    }
                }
            }
            RichNode::CodeBlock { .. }
            | RichNode::DisplayMath { .. }
            | RichNode::Details { .. }
            | RichNode::Frontmatter { .. }
            | RichNode::Mermaid { .. }
            | RichNode::Rule => {}
        }
    }
}

/// 判定围栏代码块的语言标签是否属于专用数学公式围栏（GitHub / Typora / GitLab 约定）。
fn is_math_fence_lang(lang: &str) -> bool {
    let tag = lang.split_whitespace().next().unwrap_or("");
    tag.eq_ignore_ascii_case("math") || tag.eq_ignore_ascii_case("katex")
}

/// 将 LaTeX 风格定界符 `\[ ... \]` 与 `\( ... \)` 归一化为 `$$ ... $$` 与 `$...$`，
/// 使 `pulldown-cmark` 能无缝解析 Typora / Pandoc / MathJax / 论文笔记中的公式。
///
/// - 跳过围栏代码块（`` ``` `` / `~~~`）、行内反引号代码与已有 `$` / `$$` 公式内部；
/// - 正确区分双反斜杠换行（如 `\\[4pt]`）与真正的 `\[` 公式起点；
/// - 不含 `\[` 或 `\(` 的块零分配直接借用返回。
pub fn normalize_latex_delimiters_for_cmark(text: &str) -> Cow<'_, str> {
    if !text.contains("\\[") && !text.contains("\\(") {
        return Cow::Borrowed(text);
    }

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 16);
    let mut changed = false;
    let mut i = 0usize;
    let mut at_line_start = true;
    let mut in_fence: Option<(u8, usize)> = None;
    let mut code_ticks = 0usize;
    let mut dollar_delim = 0usize; // 0 = 普通文本, 1 = $...$, 2 = $$...$$

    while i < len {
        // 1) 行首识别围栏代码块开闭，围栏内原样透传。
        if at_line_start && code_ticks == 0 && dollar_delim == 0 {
            let line_end = memchr::memchr(b'\n', &bytes[i..])
                .map(|rel| i + rel)
                .unwrap_or(len);
            let line_raw = &bytes[i..line_end];
            let line_no_cr = line_raw.strip_suffix(b"\r").unwrap_or(line_raw);
            let lead_spaces = line_no_cr.iter().take_while(|&&b| b == b' ').count();
            let trimmed = &line_no_cr[lead_spaces..];

            if let Some((marker, min_len)) = in_fence {
                if lead_spaces <= 3 {
                    let run = trimmed.iter().take_while(|&&b| b == marker).count();
                    if run >= min_len
                        && trimmed[run..].iter().all(|&b| b == b' ' || b == b'\t')
                    {
                        in_fence = None;
                    }
                }
                let next_i = if line_end < len { line_end + 1 } else { len };
                out.push_str(&text[i..next_i]);
                i = next_i;
                at_line_start = true;
                continue;
            } else if lead_spaces <= 3 {
                if let Some(&first) = trimmed.first() {
                    if first == b'`' || first == b'~' {
                        let run = trimmed.iter().take_while(|&&b| b == first).count();
                        if run >= 3 && !(first == b'`' && trimmed[run..].contains(&b'`')) {
                            in_fence = Some((first, run));
                            let next_i = if line_end < len { line_end + 1 } else { len };
                            out.push_str(&text[i..next_i]);
                            i = next_i;
                            at_line_start = true;
                            continue;
                        }
                    }
                }
            }
        }

        // 2) 追踪行内反引号代码段，代码段内绝不改写。
        if dollar_delim == 0 && bytes[i] == b'`' {
            let mut run = 0usize;
            while i + run < len && bytes[i + run] == b'`' {
                run += 1;
            }
            if code_ticks == 0 {
                code_ticks = run;
            } else if code_ticks == run {
                code_ticks = 0;
            }
            out.push_str(&text[i..i + run]);
            i += run;
            at_line_start = false;
            continue;
        }

        if code_ticks > 0 {
            let Some(ch) = text.get(i..).and_then(|s| s.chars().next()) else {
                break;
            };
            out.push(ch);
            i += ch.len_utf8();
            at_line_start = ch == '\n';
            continue;
        }

        // 2.5) 跳过已规范化的 Markdown 图片尖括号目标 `](<...>)`，避免误伤含 `\[` 的 Windows 路径。
        if dollar_delim == 0 && text[i..].starts_with("](<") {
            if let Some(rel_end) = text[i + 3..].find(">)") {
                let next_i = i + 3 + rel_end + 2;
                out.push_str(&text[i..next_i]);
                i = next_i;
                at_line_start = false;
                continue;
            }
        }

        // 3) 追踪已有 `$` / `$$` 公式区，避免改写矩阵内的 `\\[4pt]` 等转义。
        if bytes[i] == b'$' && !preceded_by_odd_backslashes(bytes, i) {
            let is_double = i + 1 < len && bytes[i + 1] == b'$';
            let width = if is_double { 2 } else { 1 };
            if dollar_delim == 0 {
                dollar_delim = width;
            } else if dollar_delim == width {
                dollar_delim = 0;
            }
            out.push_str(&text[i..i + width]);
            i += width;
            at_line_start = false;
            continue;
        }

        // 4) 普通文本中匹配未转义的 `\[ ... \]` -> `$$ ... $$` 与 `\( ... \)` -> `$...$`。
        if dollar_delim == 0
            && bytes[i] == b'\\'
            && i + 1 < len
            && !preceded_by_odd_backslashes(bytes, i)
        {
            if bytes[i + 1] == b'[' {
                if let Some(close_pos) = find_closing_latex_delim(bytes, i + 2, b']', true) {
                    let body = &text[i + 2..close_pos];
                    if !body.trim().is_empty() {
                        out.push_str("$$");
                        out.push_str(body);
                        out.push_str("$$");
                        i = close_pos + 2;
                        at_line_start = false;
                        changed = true;
                        continue;
                    }
                }
            } else if bytes[i + 1] == b'(' {
                if let Some(close_pos) = find_closing_latex_delim(bytes, i + 2, b')', false) {
                    // `pulldown-cmark` 要求单 `$` 行内公式紧贴首尾无空格，故剥离首尾水平空白。
                    let body = text[i + 2..close_pos].trim_matches(&[' ', '\t'][..]);
                    if !body.is_empty() && !body.contains('\n') {
                        out.push('$');
                        out.push_str(body);
                        out.push('$');
                        i = close_pos + 2;
                        at_line_start = false;
                        changed = true;
                        continue;
                    }
                }
            }
        }

        let Some(ch) = text.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
        at_line_start = ch == '\n';
    }

    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

fn preceded_by_odd_backslashes(bytes: &[u8], idx: usize) -> bool {
    let mut count = 0usize;
    let mut k = idx;
    while k > 0 && bytes[k - 1] == b'\\' {
        count += 1;
        k -= 1;
    }
    count % 2 == 1
}

fn find_closing_latex_delim(
    bytes: &[u8],
    start: usize,
    close_char: u8,
    allow_newline: bool,
) -> Option<usize> {
    let mut j = start;
    while j + 1 < bytes.len() {
        if !allow_newline && bytes[j] == b'\n' {
            return None;
        }
        if bytes[j] == b'\\' && bytes[j + 1] == close_char && !preceded_by_odd_backslashes(bytes, j)
        {
            return Some(j);
        }
        j += 1;
    }
    None
}

/// 识别独立多行公式围栏 `$$\n...\n$$`（或 `\[\n...\n\]`），涵盖刚自动闭合的空公式块 `$$\n\n$$`
/// 以及内部含空行的多行对齐公式，避免 `pulldown-cmark` 因内部空行将 `$$` 拆碎为普通段落。
fn extract_standalone_fenced_display_math(trimmed: &str) -> Option<String> {
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() < 2 {
        return None;
    }
    let first = lines.first()?.trim();
    let last = lines.last()?.trim();
    let (open, close) = if first == "$$" && last == "$$" {
        ("$$", "$$")
    } else if first == "\\[" && last == "\\]" {
        ("\\[", "\\]")
    } else {
        return None;
    };
    let inner_lines = &lines[1..lines.len() - 1];
    if inner_lines.iter().any(|l| {
        let t = l.trim();
        t == open || t == close
    }) {
        return None;
    }
    Some(inner_lines.join("\n").trim().to_owned())
}

/// 解析独立 YAML Frontmatter 块（首尾均为 `---`，内部包含至少一条 `key: value`）。
fn extract_yaml_frontmatter_entries(trimmed: &str) -> Option<Vec<(String, String)>> {
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() < 3 {
        return None;
    }
    if lines.first()?.trim() != "---" || lines.last()?.trim() != "---" {
        return None;
    }
    let mut entries = Vec::new();
    for raw in &lines[1..lines.len() - 1] {
        let l = raw.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        if let Some(colon) = l.find(':') {
            let key = l[..colon].trim();
            let val = l[colon + 1..].trim().trim_matches(['"', '\'']).to_owned();
            let valid_key = !key.is_empty()
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.');
            if valid_key {
                entries.push((key.to_owned(), val));
                continue;
            }
        }
        // 支持 YAML 列表项续行（如 `  - rust`）附加到上一个键
        if let Some(item) = l.strip_prefix("- ") {
            if let Some(last) = entries.last_mut() {
                if !last.1.is_empty() {
                    last.1.push_str(", ");
                }
                last.1.push_str(item.trim().trim_matches(['"', '\'']));
                continue;
            }
        }
        return None;
    }
    if entries.is_empty() {
        None
    } else {
        Some(entries)
    }
}

/// 解析独立 `<details><summary>...</summary>...</details>` 折叠块。
fn extract_details_block(trimmed: &str) -> Option<(String, Vec<String>)> {
    let low = trimmed.to_ascii_lowercase();
    if !low.starts_with("<details") || !low.ends_with("</details>") {
        return None;
    }
    let open_end = trimmed.find('>')?;
    let close_start = low.rfind("</details>")?;
    if open_end + 1 > close_start {
        return None;
    }
    let inner = &trimmed[open_end + 1..close_start];
    let inner_low = inner.to_ascii_lowercase();
    let (summary, body_str) = if let (Some(s_open), Some(s_close)) =
        (inner_low.find("<summary"), inner_low.find("</summary>"))
    {
        let s_tag_end = inner[s_open..].find('>').map(|o| s_open + o)?;
        if s_tag_end + 1 <= s_close {
            let sum = inner[s_tag_end + 1..s_close].trim().to_owned();
            let rest = &inner[s_close + "</summary>".len()..];
            (sum, rest)
        } else {
            ("展开详情".to_owned(), inner)
        }
    } else {
        ("展开详情".to_owned(), inner)
    };
    let summary = if summary.is_empty() {
        "展开详情".to_owned()
    } else {
        summary
    };
    let body_lines: Vec<String> = body_str
        .trim()
        .lines()
        .map(|l| l.trim_end().to_owned())
        .collect();
    Some((summary, body_lines))
}

/// 识别独立脚注定义块（一行或多行 `[^label]: 正文`）。
fn extract_footnote_defs(trimmed: &str) -> Option<Vec<(String, String)>> {
    let mut defs: Vec<(String, String)> = Vec::new();
    for line in trimmed.lines() {
        if let Some(rest) = line.strip_prefix("[^") {
            if let Some(close) = rest.find("]:") {
                let label = rest[..close].trim();
                if !label.is_empty() && !label.contains(char::is_whitespace) {
                    let body = rest[close + 2..].trim().to_owned();
                    defs.push((label.to_owned(), body));
                    continue;
                }
            }
        }
        if !defs.is_empty() && (line.starts_with("  ") || line.starts_with('\t')) {
            if let Some(last) = defs.last_mut() {
                if !last.1.is_empty() {
                    last.1.push(' ');
                }
                last.1.push_str(line.trim());
                continue;
            }
        }
        return None;
    }
    if defs.is_empty() {
        None
    } else {
        Some(defs)
    }
}

/// 若引用块首行以 `[!NOTE]` / `[!TIP]` 等 GitHub Alert 标记开头，则转换为 `RichNode::Alert`。
fn quote_to_alert_or_quote(mut lines: Vec<Vec<InlineItem>>) -> RichNode {
    if let Some(first_line) = lines.first_mut() {
        if let Some(InlineItem::Text { text, .. }) = first_line.first_mut() {
            let trimmed_start = text.trim_start();
            if let Some(close_br) = trimmed_start.find(']') {
                let candidate = &trimmed_start[..=close_br];
                if let Some(kind) = AlertKind::from_marker(candidate) {
                    let after = trimmed_start[close_br + 1..]
                        .trim_start_matches([' ', '\t', '\n', '\r'])
                        .to_owned();
                    if after.is_empty() {
                        first_line.remove(0);
                    } else {
                        *text = after;
                    }
                    if first_line.is_empty() {
                        lines.remove(0);
                    }
                    return RichNode::Alert { kind, lines };
                }
            }
        }
    }
    RichNode::Quote { lines }
}

/// 在行内普通文本段上展开 `[^id]` 脚注引用、`^上标^` 与单波浪 `~下标~`（保护 `~~删除线~~`）。
fn expand_inline_extensions(items: Vec<InlineItem>) -> Vec<InlineItem> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let InlineItem::Text { text, style } = item else {
            out.push(item);
            continue;
        };
        if matches!(
            style,
            SpanStyle::Code
                | SpanStyle::CodeBlock
                | SpanStyle::Superscript
                | SpanStyle::Subscript
                | SpanStyle::FootnoteRef
        ) || (!text.contains("[^") && !text.contains('^') && !text.contains('~'))
        {
            out.push(InlineItem::Text { text, style });
            continue;
        }

        let bytes = text.as_bytes();
        let mut i = 0usize;
        let mut seg_start = 0usize;
        while i < bytes.len() {
            // 1) `[^label]` 脚注上标引用
            if bytes[i] == b'[' && i + 2 < bytes.len() && bytes[i + 1] == b'^' {
                if let Some(rel_end) = text[i + 2..].find(']') {
                    let label = &text[i + 2..i + 2 + rel_end];
                    if !label.is_empty() && label.len() <= 24 && !label.contains(char::is_whitespace) {
                        if i > seg_start {
                            push_inline_text(&mut out, &text[seg_start..i], style);
                        }
                        push_inline_text(&mut out, &format!("[{label}]"), SpanStyle::FootnoteRef);
                        i = i + 2 + rel_end + 1;
                        seg_start = i;
                        continue;
                    }
                }
            }
            // 2) `^sup^` 上标
            if bytes[i] == b'^' && i + 2 < bytes.len() && !bytes[i + 1].is_ascii_whitespace() {
                if let Some(rel_end) = text[i + 1..].find('^') {
                    let inner = &text[i + 1..i + 1 + rel_end];
                    if !inner.is_empty() && inner.len() <= 32 && !inner.contains('\n') {
                        if i > seg_start {
                            push_inline_text(&mut out, &text[seg_start..i], style);
                        }
                        push_inline_text(&mut out, inner, SpanStyle::Superscript);
                        i = i + 1 + rel_end + 1;
                        seg_start = i;
                        continue;
                    }
                }
            }
            // 3) 单波浪 `~sub~` 下标（跳过 `~~`）
            if bytes[i] == b'~'
                && i + 2 < bytes.len()
                && bytes[i + 1] != b'~'
                && !bytes[i + 1].is_ascii_whitespace()
            {
                if let Some(rel_end) = text[i + 1..].find('~') {
                    let end_pos = i + 1 + rel_end;
                    let next_is_tilde = bytes.get(end_pos + 1).copied() == Some(b'~');
                    let inner = &text[i + 1..end_pos];
                    if !next_is_tilde && !inner.is_empty() && inner.len() <= 32 && !inner.contains('\n') {
                        if i > seg_start {
                            push_inline_text(&mut out, &text[seg_start..i], style);
                        }
                        push_inline_text(&mut out, inner, SpanStyle::Subscript);
                        i = end_pos + 1;
                        seg_start = i;
                        continue;
                    }
                }
            }
            let ch_len = text[i..].chars().next().map(char::len_utf8).unwrap_or(1);
            i += ch_len;
        }
        if seg_start < text.len() {
            push_inline_text(&mut out, &text[seg_start..], style);
        }
    }
    out
}

/// 多行块级解析：完整支持标题、段落、引用、GitHub Alerts、YAML Frontmatter、`<details>` 折叠块、
/// 脚注定义与引用、上下标、嵌套列表、任务框、围栏代码块、Mermaid 图表、GFM 表格、公式与图片。
pub fn parse_rich_block(text: &str) -> RichBlock {
    let trimmed = text.trim_end_matches(&['\n', '\r'][..]);
    if trimmed.trim().is_empty() {
        return RichBlock::default();
    }

    if let Some(entries) = extract_yaml_frontmatter_entries(trimmed) {
        return RichBlock {
            nodes: vec![RichNode::Frontmatter { entries }],
        };
    }

    if let Some((summary, body_lines)) = extract_details_block(trimmed) {
        return RichBlock {
            nodes: vec![RichNode::Details {
                summary,
                body_lines,
            }],
        };
    }

    if let Some(defs) = extract_footnote_defs(trimmed) {
        let mut nodes = Vec::with_capacity(defs.len());
        for (label, body) in defs {
            let parsed = parse_rich_block(&body);
            let content = match parsed.nodes.into_iter().next() {
                Some(RichNode::Paragraph { content }) => content,
                _ => vec![InlineItem::Text {
                    text: body,
                    style: SpanStyle::Text,
                }],
            };
            nodes.push(RichNode::FootnoteDef { label, content });
        }
        return RichBlock { nodes };
    }

    if let Some(latex) = extract_standalone_fenced_display_math(trimmed) {
        return RichBlock {
            nodes: vec![RichNode::DisplayMath { latex }],
        };
    }

    let img_normalized = normalize_markdown_images_for_cmark(trimmed);
    let normalized = normalize_latex_delimiters_for_cmark(&img_normalized);

    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_TABLES);

    let mut nodes: Vec<RichNode> = Vec::new();
    let mut stack: Vec<Tag<'_>> = Vec::new();
    let mut inline_buf: Vec<InlineItem> = Vec::new();
    let mut code: Option<(String, String)> = None;
    let mut active_image: Option<(String, String)> = None;
    let mut in_heading: Option<u8> = None;
    let mut quote_depth: usize = 0;
    let mut quote_lines: Vec<Vec<InlineItem>> = Vec::new();
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut active_list_items: Vec<RichListItem> = Vec::new();
    let mut current_item: Option<RichListItem> = None;
    let mut task_ordinal: usize = 0;
    let mut table: Option<TableBuilder> = None;
    let mut html_sup_depth: usize = 0;
    let mut html_sub_depth: usize = 0;

    for ev in Parser::new_ext(&normalized, opts) {
        match ev {
            Event::Start(tag) => {
                match &tag {
                    Tag::Heading { level, .. } => {
                        in_heading = Some(heading_number(*level));
                        inline_buf.clear();
                    }
                    Tag::CodeBlock(kind) => {
                        let lang = match kind {
                            CodeBlockKind::Fenced(lang) => lang.to_string(),
                            CodeBlockKind::Indented => String::new(),
                        };
                        code = Some((lang, String::new()));
                    }
                    Tag::BlockQuote(_) => {
                        quote_depth += 1;
                    }
                    Tag::List(first) => {
                        // 嵌套子列表开始前，先把父列表项已收集的正文冲刷进列表。
                        if let Some(item) = current_item.take() {
                            if !item.content.is_empty() {
                                active_list_items.push(item);
                            }
                        }
                        list_stack.push(*first);
                    }
                    Tag::Item => {
                        let depth = list_stack.len().saturating_sub(1) as u8;
                        let marker = match list_stack.last_mut() {
                            Some(Some(next_num)) => {
                                let n = *next_num;
                                *next_num = next_num.saturating_add(1);
                                ListMarker::Ordered(n)
                            }
                            _ => ListMarker::Bullet(depth),
                        };
                        current_item = Some(RichListItem {
                            depth,
                            marker,
                            content: Vec::new(),
                        });
                    }
                    Tag::Table(_) => {
                        table = Some(TableBuilder::default());
                    }
                    Tag::TableHead => {
                        if let Some(tb) = table.as_mut() {
                            tb.in_head = true;
                            tb.current_row.clear();
                        }
                    }
                    Tag::TableRow => {
                        if let Some(tb) = table.as_mut() {
                            tb.current_row.clear();
                        }
                    }
                    Tag::TableCell => {
                        if let Some(tb) = table.as_mut() {
                            tb.in_cell = true;
                            tb.current_cell.clear();
                        }
                    }
                    Tag::Image { dest_url, .. } => {
                        active_image = Some((dest_url.to_string(), String::new()));
                    }
                    _ => {}
                }
                stack.push(tag);
            }
            Event::End(_) => {
                let Some(ended) = stack.pop() else {
                    continue;
                };
                match ended {
                    Tag::Heading { .. } => {
                        let level = in_heading.take().unwrap_or(1);
                        let content = std::mem::take(&mut inline_buf);
                        if !content.is_empty() {
                            nodes.push(RichNode::Heading { level, content });
                        }
                    }
                    Tag::CodeBlock(_) => {
                        if let Some((lang, body)) = code.take() {
                            if is_math_fence_lang(&lang) {
                                let latex = body.trim().to_string();
                                if !latex.is_empty() {
                                    nodes.push(RichNode::DisplayMath { latex });
                                }
                            } else if lang.trim().eq_ignore_ascii_case("mermaid") {
                                nodes.push(RichNode::Mermaid {
                                    code: body.trim_end_matches('\n').to_string(),
                                });
                            } else {
                                nodes.push(RichNode::CodeBlock {
                                    lang,
                                    code: body.trim_end_matches('\n').to_string(),
                                });
                            }
                        }
                    }
                    Tag::Paragraph => {
                        let content = std::mem::take(&mut inline_buf);
                        if !content.is_empty() {
                            if let Some(item) = current_item.as_mut() {
                                if !item.content.is_empty() {
                                    push_inline_text(&mut item.content, "\n", SpanStyle::Text);
                                }
                                item.content.extend(content);
                            } else if quote_depth > 0 {
                                quote_lines.push(content);
                            } else {
                                nodes.push(RichNode::Paragraph { content });
                            }
                        }
                    }
                    Tag::BlockQuote(_) => {
                        quote_depth = quote_depth.saturating_sub(1);
                        if !inline_buf.is_empty() {
                            quote_lines.push(std::mem::take(&mut inline_buf));
                        }
                        if quote_depth == 0 && !quote_lines.is_empty() {
                            nodes.push(quote_to_alert_or_quote(std::mem::take(&mut quote_lines)));
                        }
                    }
                    Tag::Item => {
                        if let Some(mut item) = current_item.take() {
                            if !inline_buf.is_empty() {
                                item.content.extend(std::mem::take(&mut inline_buf));
                            }
                            if !item.content.is_empty()
                                || matches!(item.marker, ListMarker::Task { .. })
                            {
                                active_list_items.push(item);
                            }
                        }
                    }
                    Tag::List(_) => {
                        list_stack.pop();
                        if list_stack.is_empty() && !active_list_items.is_empty() {
                            nodes.push(RichNode::List {
                                items: std::mem::take(&mut active_list_items),
                            });
                        }
                    }
                    Tag::TableCell => {
                        if let Some(tb) = table.as_mut() {
                            tb.in_cell = false;
                            let cell = std::mem::take(&mut tb.current_cell);
                            tb.current_row.push(cell);
                        }
                    }
                    Tag::TableHead => {
                        if let Some(tb) = table.as_mut() {
                            if !tb.current_row.is_empty() {
                                tb.headers = std::mem::take(&mut tb.current_row);
                            }
                            tb.in_head = false;
                        }
                    }
                    Tag::TableRow => {
                        if let Some(tb) = table.as_mut() {
                            let row = std::mem::take(&mut tb.current_row);
                            if !row.is_empty() {
                                if tb.in_head {
                                    tb.headers = row;
                                } else {
                                    tb.rows.push(row);
                                }
                            }
                        }
                    }
                    Tag::Table(_) => {
                        if let Some(tb) = table.take() {
                            if !tb.headers.is_empty() || !tb.rows.is_empty() {
                                nodes.push(RichNode::Table {
                                    headers: tb.headers,
                                    rows: tb.rows,
                                });
                            }
                        }
                    }
                    Tag::Image { .. } => {
                        if let Some((src, alt)) = active_image.take() {
                            if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                                tb.current_cell.push(InlineItem::Image {
                                    alt,
                                    src,
                                    width_hint: None,
                                });
                            } else if let Some(item) = current_item.as_mut() {
                                item.content.push(InlineItem::Image {
                                    alt,
                                    src,
                                    width_hint: None,
                                });
                            } else if in_heading.is_some() || quote_depth > 0 {
                                inline_buf.push(InlineItem::Image {
                                    alt,
                                    src,
                                    width_hint: None,
                                });
                            } else {
                                if !inline_buf.is_empty() {
                                    nodes.push(RichNode::Paragraph {
                                        content: std::mem::take(&mut inline_buf),
                                    });
                                }
                                nodes.push(RichNode::Image {
                                    alt,
                                    src,
                                    width_hint: None,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Event::Text(s) => {
                if let Some((_, body)) = code.as_mut() {
                    body.push_str(&s);
                } else if let Some((_, alt)) = active_image.as_mut() {
                    alt.push_str(&s);
                } else {
                    let style = if html_sup_depth > 0 {
                        SpanStyle::Superscript
                    } else if html_sub_depth > 0 {
                        SpanStyle::Subscript
                    } else {
                        style_of(&stack)
                    };
                    let target = if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                        &mut tb.current_cell
                    } else if let Some(item) = current_item.as_mut() {
                        &mut item.content
                    } else {
                        &mut inline_buf
                    };
                    push_inline_text(target, &s, style);
                }
            }
            Event::Code(s) => {
                if let Some((_, alt)) = active_image.as_mut() {
                    alt.push_str(&s);
                } else {
                    let target = if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                        &mut tb.current_cell
                    } else if let Some(item) = current_item.as_mut() {
                        &mut item.content
                    } else {
                        &mut inline_buf
                    };
                    push_inline_text(target, &s, SpanStyle::Code);
                }
            }
            Event::Html(h) | Event::InlineHtml(h) => {
                let h_low = h.trim().to_ascii_lowercase();
                if h_low == "<sup>" || h_low.starts_with("<sup ") {
                    html_sup_depth += 1;
                    continue;
                } else if h_low == "</sup>" {
                    html_sup_depth = html_sup_depth.saturating_sub(1);
                    continue;
                } else if h_low == "<sub>" || h_low.starts_with("<sub ") {
                    html_sub_depth += 1;
                    continue;
                } else if h_low == "</sub>" {
                    html_sub_depth = html_sub_depth.saturating_sub(1);
                    continue;
                }
                if let Some((src, alt, width_hint)) = parse_html_img_tag(&h) {
                    if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                        tb.current_cell.push(InlineItem::Image {
                            alt,
                            src,
                            width_hint,
                        });
                    } else if let Some(item) = current_item.as_mut() {
                        item.content.push(InlineItem::Image {
                            alt,
                            src,
                            width_hint,
                        });
                    } else if in_heading.is_some() || quote_depth > 0 {
                        inline_buf.push(InlineItem::Image {
                            alt,
                            src,
                            width_hint,
                        });
                    } else {
                        if !inline_buf.is_empty() {
                            nodes.push(RichNode::Paragraph {
                                content: std::mem::take(&mut inline_buf),
                            });
                        }
                        nodes.push(RichNode::Image {
                            alt,
                            src,
                            width_hint,
                        });
                    }
                }
            }
            Event::TaskListMarker(done) => {
                if let Some(item) = current_item.as_mut() {
                    item.marker = ListMarker::Task {
                        checked: done,
                        ordinal: task_ordinal,
                    };
                    task_ordinal += 1;
                } else {
                    push_inline_text(
                        &mut inline_buf,
                        if done { "☑ " } else { "☐ " },
                        SpanStyle::Task(done),
                    );
                }
            }
            Event::InlineMath(s) => {
                let target = if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                    &mut tb.current_cell
                } else if let Some(item) = current_item.as_mut() {
                    &mut item.content
                } else {
                    &mut inline_buf
                };
                target.push(InlineItem::Math {
                    latex: s.to_string(),
                    display: false,
                });
            }
            Event::DisplayMath(s) => {
                let latex = s.trim().to_string();
                if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                    tb.current_cell.push(InlineItem::Math {
                        latex,
                        display: true,
                    });
                } else if let Some(item) = current_item.as_mut() {
                    item.content.push(InlineItem::Math {
                        latex,
                        display: true,
                    });
                } else if in_heading.is_some() || quote_depth > 0 {
                    inline_buf.push(InlineItem::Math {
                        latex,
                        display: true,
                    });
                } else {
                    if !inline_buf.is_empty() {
                        nodes.push(RichNode::Paragraph {
                            content: std::mem::take(&mut inline_buf),
                        });
                    }
                    nodes.push(RichNode::DisplayMath { latex });
                }
            }
            Event::Rule => {
                if !inline_buf.is_empty() {
                    nodes.push(RichNode::Paragraph {
                        content: std::mem::take(&mut inline_buf),
                    });
                }
                nodes.push(RichNode::Rule);
            }
            Event::HardBreak => {
                if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                    push_inline_text(&mut tb.current_cell, " ", SpanStyle::Text);
                } else if let Some(item) = current_item.as_mut() {
                    push_inline_text(&mut item.content, "\n", SpanStyle::Text);
                } else if quote_depth > 0 && !inline_buf.is_empty() {
                    quote_lines.push(std::mem::take(&mut inline_buf));
                } else {
                    push_inline_text(&mut inline_buf, "\n", SpanStyle::Text);
                }
            }
            Event::SoftBreak => {
                let target = if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                    &mut tb.current_cell
                } else if let Some(item) = current_item.as_mut() {
                    &mut item.content
                } else {
                    &mut inline_buf
                };
                push_inline_text(target, " ", SpanStyle::Text);
            }
            _ => {}
        }
    }

    // 兜底冲刷未闭合节点，确保残缺 Markdown 也不会丢正文。
    if let Some((lang, body)) = code.take() {
        nodes.push(RichNode::CodeBlock {
            lang,
            code: body.trim_end_matches('\n').to_string(),
        });
    }
    if let Some(mut item) = current_item.take() {
        if !inline_buf.is_empty() {
            item.content.extend(std::mem::take(&mut inline_buf));
        }
        if !item.content.is_empty() {
            active_list_items.push(item);
        }
    }
    if !active_list_items.is_empty() {
        nodes.push(RichNode::List {
            items: active_list_items,
        });
    }
    if !inline_buf.is_empty() {
        if quote_depth > 0 {
            quote_lines.push(inline_buf);
        } else if let Some(level) = in_heading.take() {
            nodes.push(RichNode::Heading {
                level,
                content: inline_buf,
            });
        } else {
            nodes.push(RichNode::Paragraph {
                content: inline_buf,
            });
        }
    }
    if !quote_lines.is_empty() {
        nodes.push(quote_to_alert_or_quote(quote_lines));
    }

    // 统一对各节点的行内流展开脚注引用 `[^id]` 与上下标 `^sup^`/`~sub~`。
    for node in &mut nodes {
        match node {
            RichNode::Heading { content, .. }
            | RichNode::Paragraph { content }
            | RichNode::FootnoteDef { content, .. } => {
                let taken = std::mem::take(content);
                *content = expand_inline_extensions(taken);
            }
            RichNode::Quote { lines } | RichNode::Alert { lines, .. } => {
                for l in lines {
                    let taken = std::mem::take(l);
                    *l = expand_inline_extensions(taken);
                }
            }
            RichNode::List { items } => {
                for it in items {
                    let taken = std::mem::take(&mut it.content);
                    it.content = expand_inline_extensions(taken);
                }
            }
            RichNode::Table { headers, rows } => {
                for c in headers {
                    let taken = std::mem::take(c);
                    *c = expand_inline_extensions(taken);
                }
                for r in rows {
                    for c in r {
                        let taken = std::mem::take(c);
                        *c = expand_inline_extensions(taken);
                    }
                }
            }
            _ => {}
        }
    }

    RichBlock { nodes }
}

/// 判断 4096B 硬切块是否属于「无正常换行的超长单行载荷」（如 5MB Base64 或压缩单行 JSON）。
///
/// 若硬切块内部拥有正常的多行换行结构（如 >4096B 的大表格或长列表在行尾 `\n` 处被安全切分），
/// 返回 `false`，以便 UI 层继续按富文本 / 续接表格完整渲染，而非折叠成 190 字摘要卡片。
pub fn is_unbroken_hard_chunk(raw: &[u8]) -> bool {
    let mut end = raw.len();
    while end > 0 && (raw[end - 1] == b'\n' || raw[end - 1] == b'\r') {
        end -= 1;
    }
    let body = &raw[..end];
    if body.is_empty() {
        return false;
    }
    let mut start = 0usize;
    for nl in memchr::memchr_iter(b'\n', body) {
        if nl - start > 1400 {
            return true;
        }
        start = nl + 1;
    }
    body.len() - start > 1400
}

/// 尝试将超过 4096B 硬切后的 GFM 表格续块（纯 `| col1 | col2 |` 数据行，表头位于上一块）
/// 解析为无表头的 `RichNode::Table { headers: [], rows }`，保证大表格跨块连续完整展示。
pub fn parse_headless_table_continuation(
    text: &str,
    expected_cols: Option<usize>,
) -> Option<RichBlock> {
    let trimmed = text.trim_end_matches(&['\n', '\r'][..]);
    if trimmed.trim().is_empty() {
        return None;
    }
    let lines: Vec<&str> = trimmed
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    // 若本身已含表头分隔行（`| --- | --- |`），走标准 `parse_rich_block` 即可。
    if lines.len() >= 2 && is_gfm_table_delimiter(lines[1].as_bytes()) {
        return None;
    }
    for &line in &lines {
        let lb = trim_ascii_ws(line.as_bytes());
        if lb.is_empty()
            || matches!(lb[0], b'#' | b'>' | b'`' | b'~' | b'$')
            || !has_unescaped_pipe(lb)
        {
            return None;
        }
        let cells = split_gfm_table_cells(lb);
        if cells.len() < 2 && lb[0] != b'|' {
            return None;
        }
    }

    let first_cols = split_gfm_table_cells(lines[0].as_bytes()).len();
    let cols = expected_cols.unwrap_or(first_cols).clamp(1, 32);
    if cols < 2 && !lines[0].trim_start().starts_with('|') {
        return None;
    }

    let mut synth = String::with_capacity(trimmed.len() + cols * 8 + 8);
    for _ in 0..cols {
        synth.push_str("| h ");
    }
    synth.push_str("|\n");
    for _ in 0..cols {
        synth.push_str("|---");
    }
    synth.push_str("|\n");
    synth.push_str(trimmed);

    let mut parsed = parse_rich_block(&synth);
    let mut found_rows = false;
    for node in &mut parsed.nodes {
        if let RichNode::Table { headers, rows } = node {
            headers.clear();
            if !rows.is_empty() {
                found_rows = true;
            }
        }
    }
    if found_rows {
        Some(parsed)
    } else {
        None
    }
}

/// 行高估算：纯字节扫描，不跑 `pulldown-cmark`，供 50 万块行高表初始化与增量更新使用。
pub fn estimate_block_height(raw: &[u8]) -> f32 {
    estimate_block_height_with_flag(raw, false)
}

/// 按自定义排版设置估算块高度：默认设置走零回归快路径，自定义字号/行距/段距时同比缩放。
pub fn estimate_block_height_with_metrics(
    raw: &[u8],
    hard_split: bool,
    metrics: crate::settings::TypographyMetrics,
) -> f32 {
    if metrics.is_default() {
        return estimate_block_height_with_flag(raw, hard_split);
    }
    if hard_split && is_unbroken_hard_chunk(raw) {
        return 118.0;
    }
    let base_h = estimate_block_height_with_flag(raw, hard_split);
    let font_scale = metrics.scale().max(0.75);
    let lh_scale = (metrics.line_height_scale / crate::settings::DEFAULT_LINE_HEIGHT_SCALE).max(0.75);
    let gap_delta = metrics.paragraph_gap - crate::settings::DEFAULT_PARAGRAPH_GAP;
    (base_h * font_scale * lh_scale + gap_delta).clamp(28.0, 4800.0)
}

/// 带硬切标记的行高估算。
///
/// 返回逻辑像素高度（已含上下留白）：
/// - 无换行超长硬切块（如 5MB Base64）收口为固定 `118.0px` 摘要卡片；
/// - 单行块走零分配快路径，按 UTF-8 视觉像素宽度精确估算中英混排折行；
/// - 多行块（紧凑列表、多行 GFM 表格、引用、混合节点块）逐行累算真实高度，杜绝表格与列表裁切。
pub fn estimate_block_height_with_flag(raw: &[u8], hard_split: bool) -> f32 {
    if hard_split && is_unbroken_hard_chunk(raw) {
        return 118.0;
    }

    // 剥掉块尾空行分隔符，避免把 `\n\n` 多算进内容行数。
    let mut end = raw.len();
    while end > 0 && (raw[end - 1] == b'\n' || raw[end - 1] == b'\r') {
        end -= 1;
    }
    let body = &raw[..end];
    if body.is_empty() {
        return 38.0;
    }

    // 跳过前导 ASCII 空白，不做 UTF-8 解码。
    let mut i = 0usize;
    while i < body.len() && (body[i] == b' ' || body[i] == b'\t') {
        i += 1;
    }
    let Some(&first) = body.get(i) else {
        return 38.0;
    };
    let rest = &body[i..];

    // 围栏代码块（支持 ``` 与 ~~~）：按视觉折行数估算，允许长代码块完整展示不截断
    if (first == b'`' && rest.starts_with(b"```")) || (first == b'~' && rest.starts_with(b"~~~")) {
        return estimate_fenced_code_height(rest);
    }
    // 独立块级公式卡片（渲染完成后若实际矩阵更高还会按真实像素微调）
    if first == b'$' && rest.starts_with(b"$$") {
        let trimmed_end = trim_ascii_ws(rest);
        if trimmed_end.len() <= 2 || trimmed_end.ends_with(b"$$") {
            return 104.0;
        }
    }

    let base_h = if rest.contains(&b'\n') {
        estimate_multiline_markdown_height(rest)
    } else {
        estimate_single_line_markdown_height(first, rest)
    };

    let img_count = count_image_markers(rest);
    if img_count > 0 {
        (base_h + (img_count as f32) * 260.0).clamp(120.0, 3600.0)
    } else {
        base_h
    }
}

fn estimate_single_line_markdown_height(first: u8, rest: &[u8]) -> f32 {
    match first {
        // 标题：H1..H6 递减字号 + 超长标题折行留白
        b'#' => {
            let mut level = 0usize;
            while level < 6 && rest.get(level) == Some(&b'#') {
                level += 1;
            }
            if matches!(rest.get(level), Some(b' ' | b'\t')) {
                let (base, font_px, line_h): (f32, f32, f32) = match level {
                    1 => (56.0, 23.0, 31.0),
                    2 => (50.0, 19.0, 26.0),
                    3 => (44.0, 16.5, 23.0),
                    4 => (40.0, 14.5, 21.0),
                    5 => (38.0, 13.5, 20.0),
                    _ => (36.0, 12.5, 19.0),
                };
                let title_bytes = trim_ascii_ws(&rest[level..]);
                let lines = estimate_visual_lines_px(title_bytes, 748.0, font_px * 1.04);
                let extra = lines.saturating_sub(1) as f32 * line_h;
                (base + extra).clamp(36.0, 240.0)
            } else {
                38.0
            }
        }
        // 水平分割线（`---` / `***` / `___`）
        b'-' | b'*' | b'_' if is_thematic_break_bytes(rest) => 28.0,
        // 单行表格（或续块单行）
        b'|' => {
            let cols = split_gfm_table_cells(rest).len().max(1);
            let cell_w = (750.0 / cols as f32 - 22.0).max(36.0);
            let rows_lines = estimate_table_row_lines(rest, cols, cell_w);
            (rows_lines as f32 * 19.0 + 32.0).clamp(46.0, 600.0)
        }
        // 单行引用块
        b'>' => {
            let content = strip_blockquote_prefix(rest).unwrap_or(rest);
            let lines = estimate_visual_lines_px(content, 714.0, 13.5);
            (26.0 + lines as f32 * 22.0).clamp(48.0, 1200.0)
        }
        // 无序列表 / 任务列表
        b'-' | b'*' | b'+' if rest.get(1) == Some(&b' ') => {
            let lines = estimate_visual_lines_px(&rest[2..], 722.0, 14.0);
            (20.0 + lines as f32 * 23.0).clamp(40.0, 1200.0)
        }
        // 有序列表 `1. `
        b'0'..=b'9' if is_ordered_list_prefix(rest) => {
            let lines = estimate_visual_lines_px(rest, 720.0, 14.0);
            (20.0 + lines as f32 * 23.0).clamp(40.0, 1200.0)
        }
        // 普通单行段落：按 UTF-8 视觉宽度精确估算中英混排折行
        _ => {
            let lines = estimate_visual_lines_px(rest, 748.0, 14.5);
            (20.0 + lines as f32 * 23.0).clamp(38.0, 2400.0)
        }
    }
}

/// 多行块级高度精确估算：逐行识别 GFM 表格（按列宽折行）、紧凑列表、引用、标题、分割线与混合节点块。
fn estimate_multiline_markdown_height(rest: &[u8]) -> f32 {
    let mut lines: SmallVec<[&[u8]; 32]> = SmallVec::new();
    let mut start = 0usize;
    for nl in memchr::memchr_iter(b'\n', rest) {
        let mut end = nl;
        if end > start && rest[end - 1] == b'\r' {
            end -= 1;
        }
        lines.push(&rest[start..end]);
        start = nl + 1;
    }
    if start < rest.len() {
        let mut end = rest.len();
        if end > start && rest[end - 1] == b'\r' {
            end -= 1;
        }
        lines.push(&rest[start..end]);
    }
    if lines.is_empty() {
        return 38.0;
    }

    // 判定整块是否为 4096B 硬切出来的「无表头 GFM 表格续块」。
    let pure_table_continuation = lines.len() >= 2
        && !is_gfm_table_delimiter(lines[1])
        && lines.iter().all(|&l| {
            let t = trim_ascii_ws(l);
            t.is_empty()
                || (!matches!(t[0], b'#' | b'>' | b'`' | b'~' | b'$')
                    && has_unescaped_pipe(t)
                    && (t[0] == b'|' || split_gfm_table_cells(t).len() >= 2))
        });

    let mut total_h = 18.0f32;
    let mut idx = 0usize;
    let mut in_quote = false;

    if pure_table_continuation {
        let first_non_empty = lines
            .iter()
            .copied()
            .find(|l| !trim_ascii_ws(l).is_empty())
            .unwrap_or(lines[0]);
        let num_cols = split_gfm_table_cells(first_non_empty).len().clamp(1, 32);
        let cell_avail_w = (750.0 / num_cols as f32 - 22.0).max(36.0);
        for &row in &lines {
            let t = trim_ascii_ws(row);
            if t.is_empty() {
                continue;
            }
            let row_lines = estimate_table_row_lines(t, num_cols, cell_avail_w);
            total_h += 1.0 + row_lines as f32 * 19.5 + 14.0;
        }
        total_h += 8.0;
        return total_h.clamp(46.0, 3600.0);
    }

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = trim_ascii_ws(line);
        if trimmed.is_empty() {
            in_quote = false;
            idx += 1;
            continue;
        }

        // 1) GFM 表格（当前行含未转义 `|` 且下一行是 `| --- | --- |` 分隔行）
        if idx + 1 < lines.len()
            && has_unescaped_pipe(trimmed)
            && is_gfm_table_delimiter(lines[idx + 1])
        {
            in_quote = false;
            let header_cols = split_gfm_table_cells(trimmed).len();
            let delim_cols = split_gfm_table_cells(lines[idx + 1]).len();
            let num_cols = header_cols.max(delim_cols).clamp(1, 32);
            let cell_avail_w = (750.0 / num_cols as f32 - 22.0).max(36.0);
            let hdr_lines = estimate_table_row_lines(trimmed, num_cols, cell_avail_w);
            total_h += hdr_lines as f32 * 18.5 + 14.0;
            idx += 2;
            while idx < lines.len() {
                let row_t = trim_ascii_ws(lines[idx]);
                if row_t.is_empty() || !has_unescaped_pipe(row_t) {
                    break;
                }
                let row_lines = estimate_table_row_lines(row_t, num_cols, cell_avail_w);
                total_h += 1.0 + row_lines as f32 * 19.5 + 14.0;
                idx += 1;
            }
            total_h += 10.0;
            continue;
        }

        // 2) ATX 标题
        if let Some((level, title_bytes)) = parse_atx_heading_bytes(trimmed) {
            in_quote = false;
            let (font_px, line_h, extra_gap): (f32, f32, f32) = match level {
                1 => (23.0, 31.0, 12.0),
                2 => (19.0, 26.0, 10.0),
                3 => (16.5, 23.0, 8.0),
                4 => (14.5, 21.0, 6.0),
                5 => (13.5, 20.0, 5.0),
                _ => (12.5, 19.0, 4.0),
            };
            let w_lines = estimate_visual_lines_px(title_bytes, 748.0, font_px * 1.04);
            total_h += w_lines as f32 * line_h + extra_gap;
            idx += 1;
            continue;
        }

        // 3) 水平分割线
        if is_thematic_break_bytes(trimmed) {
            in_quote = false;
            total_h += 24.0;
            idx += 1;
            continue;
        }

        // 4) 引用块
        if let Some(q_content) = strip_blockquote_prefix(trimmed) {
            if !in_quote {
                total_h += 16.0;
                in_quote = true;
            }
            let w_lines = estimate_visual_lines_px(q_content, 714.0, 13.5);
            total_h += w_lines as f32 * 22.0 + 4.0;
            idx += 1;
            continue;
        }
        in_quote = false;

        // 5) 有序 / 无序 / 嵌套列表项
        if let Some((indent_px, item_content)) = strip_list_item_prefix(line) {
            let avail_w = (748.0 - indent_px).max(80.0);
            let w_lines = estimate_visual_lines_px(item_content, avail_w, 14.0);
            total_h += w_lines as f32 * 22.5 + 5.0;
            idx += 1;
            continue;
        }

        // 6) 普通正文行或列表续行
        let w_lines = estimate_visual_lines_px(trimmed, 748.0, 14.5);
        total_h += w_lines as f32 * 23.0 + 2.0;
        idx += 1;
    }

    total_h.clamp(38.0, 3600.0)
}

fn trim_ascii_ws(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if first == b' ' || first == b'\t' || first == b'\r' {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if last == b' ' || last == b'\t' || last == b'\r' {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

fn has_unescaped_pipe(bytes: &[u8]) -> bool {
    let mut i = 0usize;
    let mut code_ticks = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let mut run = 0usize;
            while i + run < bytes.len() && bytes[i + run] == b'`' {
                run += 1;
            }
            if code_ticks == 0 {
                code_ticks = run;
            } else if code_ticks == run {
                code_ticks = 0;
            }
            i += run;
            continue;
        }
        if code_ticks == 0 && bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if code_ticks == 0 && bytes[i] == b'|' {
            return true;
        }
        i += 1;
    }
    false
}

/// 按未转义 `|` 拆分 GFM 表格行（正确跳过 `\|` 转义与行内 `` `code` ``）。
fn split_gfm_table_cells(line: &[u8]) -> SmallVec<[&[u8]; 8]> {
    let mut inner = trim_ascii_ws(line);
    if inner.first() == Some(&b'|') {
        inner = &inner[1..];
    }
    if inner.last() == Some(&b'|') && !preceded_by_odd_backslashes(inner, inner.len() - 1) {
        inner = &inner[..inner.len() - 1];
    }

    let mut cells: SmallVec<[&[u8]; 8]> = SmallVec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut code_ticks = 0usize;
    while i < inner.len() {
        if inner[i] == b'`' {
            let mut run = 0usize;
            while i + run < inner.len() && inner[i + run] == b'`' {
                run += 1;
            }
            if code_ticks == 0 {
                code_ticks = run;
            } else if code_ticks == run {
                code_ticks = 0;
            }
            i += run;
            continue;
        }
        if code_ticks == 0 && inner[i] == b'\\' && i + 1 < inner.len() {
            i += 2;
            continue;
        }
        if code_ticks == 0 && inner[i] == b'|' {
            cells.push(trim_ascii_ws(&inner[start..i]));
            start = i + 1;
        }
        i += 1;
    }
    cells.push(trim_ascii_ws(&inner[start..]));
    cells
}

fn is_gfm_table_delimiter(line: &[u8]) -> bool {
    let trimmed = trim_ascii_ws(line);
    if trimmed.is_empty() || !trimmed.contains(&b'-') {
        return false;
    }
    if !trimmed.contains(&b'|') {
        return false;
    }
    if !trimmed
        .iter()
        .all(|&b| matches!(b, b'|' | b'-' | b':' | b' ' | b'\t'))
    {
        return false;
    }
    let cells = split_gfm_table_cells(trimmed);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let c = trim_ascii_ws(c);
            if c.is_empty() {
                return false;
            }
            let inner = c.strip_prefix(b":").unwrap_or(c);
            let inner = inner.strip_suffix(b":").unwrap_or(inner);
            !inner.is_empty() && inner.iter().all(|&b| b == b'-')
        })
}

fn estimate_table_row_lines(row: &[u8], num_cols: usize, cell_avail_w: f32) -> usize {
    let cells = split_gfm_table_cells(row);
    let mut max_lines = 1usize;
    for cell in cells.iter().take(num_cols.max(1)) {
        let l = estimate_visual_lines_px(cell, cell_avail_w, 12.5);
        if l > max_lines {
            max_lines = l;
        }
    }
    max_lines
}

fn parse_atx_heading_bytes(trimmed: &[u8]) -> Option<(usize, &[u8])> {
    if trimmed.first() != Some(&b'#') {
        return None;
    }
    let mut level = 0usize;
    while level < 6 && trimmed.get(level) == Some(&b'#') {
        level += 1;
    }
    if level == 0 {
        return None;
    }
    match trimmed.get(level) {
        None => Some((level, b"")),
        Some(b' ' | b'\t') => Some((level, trim_ascii_ws(&trimmed[level..]))),
        _ => None,
    }
}

fn is_thematic_break_bytes(trimmed: &[u8]) -> bool {
    let Some(&marker) = trimmed.first() else {
        return false;
    };
    if !matches!(marker, b'-' | b'*' | b'_') {
        return false;
    }
    let mut count = 0usize;
    for &b in trimmed {
        if b == marker {
            count += 1;
        } else if b != b' ' && b != b'\t' {
            return false;
        }
    }
    count >= 3
}

fn strip_blockquote_prefix(trimmed: &[u8]) -> Option<&[u8]> {
    let rest = trimmed.strip_prefix(b">")?;
    Some(rest.strip_prefix(b" ").unwrap_or(rest))
}

fn strip_list_item_prefix(line: &[u8]) -> Option<(f32, &[u8])> {
    let mut spaces = 0usize;
    let mut byte_idx = 0usize;
    while byte_idx < line.len() {
        match line[byte_idx] {
            b' ' => {
                spaces += 1;
                byte_idx += 1;
            }
            b'\t' => {
                spaces += 4;
                byte_idx += 1;
            }
            _ => break,
        }
    }
    let rest = &line[byte_idx..];
    let depth = (spaces / 2).min(6) as f32;
    let indent_px = depth * 18.0 + 26.0;
    if matches!(rest.first(), Some(b'-' | b'*' | b'+')) && rest.get(1) == Some(&b' ') {
        return Some((indent_px, &rest[2..]));
    }
    if is_ordered_list_prefix(rest) {
        let mut k = 0usize;
        while k < rest.len() && rest[k].is_ascii_digit() {
            k += 1;
        }
        return Some((indent_px + 4.0, &rest[k + 2..]));
    }
    None
}

/// 零解码 UTF-8 字节视觉像素折行估算：
/// - 非 ASCII 首字节 `(b & 0xC0) == 0xC0` 按全角字宽 `1.04 * font_px` 计；
/// - ASCII 字节 `< 0x80` 按半角字宽 `0.58 * font_px` 计；
/// - UTF-8 续接字节 `(b & 0xC0) == 0x80` 计 0。
fn estimate_visual_lines_px(bytes: &[u8], avail_w: f32, font_px: f32) -> usize {
    let mut ascii = 0usize;
    let mut non_ascii = 0usize;
    for &b in bytes {
        if b < 0x80 {
            if b != b'\r' && b != b'\n' {
                ascii += 1;
            }
        } else if (b & 0xC0) == 0xC0 {
            non_ascii += 1;
        }
    }
    let visual_w = (non_ascii as f32) * (font_px * 1.04) + (ascii as f32) * (font_px * 0.58);
    let eff_w = (avail_w * 0.88).max(36.0);
    ((visual_w / eff_w).ceil() as usize).max(1)
}

/// 快速纯字节统计块内图片标记数量（`![...](` 或 `<img `），仅在命中 `!` / `<` 时触发。
fn count_image_markers(bytes: &[u8]) -> usize {
    if memchr::memchr2(b'!', b'<', bytes).is_none() {
        return 0;
    }
    let mut count = 0usize;
    let mut i = 0usize;
    while i + 4 < bytes.len() {
        if bytes[i] == b'!' && bytes[i + 1] == b'[' {
            if let Some(rel) = memchr::memchr(b']', &bytes[i + 2..]) {
                if bytes.get(i + 2 + rel + 1) == Some(&b'(') {
                    count += 1;
                    i += 2 + rel + 2;
                    continue;
                }
            }
        } else if bytes[i] == b'<'
            && bytes[i + 1..].len() >= 4
            && bytes[i + 1..i + 4].eq_ignore_ascii_case(b"img")
            && bytes[i + 4].is_ascii_whitespace()
        {
            count += 1;
            i += 5;
            continue;
        }
        i += 1;
    }
    count
}

/// 估算围栏代码块（含 >4096B 切分后的续块）渲染高度，防止长代码块在底部被裁切。
pub fn estimate_code_chunk_height(raw: &[u8]) -> f32 {
    let mut end = raw.len();
    while end > 0 && (raw[end - 1] == b'\n' || raw[end - 1] == b'\r') {
        end -= 1;
    }
    let body = &raw[..end];
    if body.is_empty() {
        return 76.0;
    }
    estimate_fenced_code_height(body)
}

fn estimate_fenced_code_height(rest: &[u8]) -> f32 {
    // 剥离首行 opening fence（若有）后按 12px 等宽字体估算折行数，保留充足留白。
    let inner = if rest.starts_with(b"```") || rest.starts_with(b"~~~") {
        if let Some(nl) = memchr::memchr(b'\n', rest) {
            &rest[nl + 1..]
        } else {
            b""
        }
    } else {
        rest
    };
    let visual_lines = if inner.is_empty() {
        1
    } else {
        estimate_wrapped_lines(inner, 104, 84)
    };
    (60.0 + visual_lines as f32 * 19.2).clamp(76.0, 3600.0)
}

fn is_ordered_list_prefix(bytes: &[u8]) -> bool {
    let mut k = 0usize;
    while k < bytes.len() && k < 6 && bytes[k].is_ascii_digit() {
        k += 1;
    }
    k > 0 && bytes.get(k) == Some(&b'.') && bytes.get(k + 1) == Some(&b' ')
}

/// 估算在 `780px` 栏宽下的视觉行数：前 32 字节抽样判断 CJK / ASCII 密度。
fn estimate_wrapped_lines(bytes: &[u8], cjk_bytes_per_line: usize, ascii_bytes_per_line: usize) -> usize {
    let sample_len = bytes.len().min(32);
    let has_non_ascii = bytes[..sample_len].iter().any(|b| *b >= 0x80);
    let per_line = if has_non_ascii {
        cjk_bytes_per_line
    } else {
        ascii_bytes_per_line
    };

    // 显式换行较少时按逐段长度累算折行；单行段落直接除法完成。
    if !bytes.contains(&b'\n') {
        return bytes.len().div_ceil(per_line).max(1);
    }

    let mut total = 0usize;
    let mut start = 0usize;
    for nl in memchr::memchr_iter(b'\n', bytes) {
        let seg_len = nl - start;
        total += seg_len.div_ceil(per_line).max(1);
        start = nl + 1;
    }
    if start < bytes.len() {
        total += (bytes.len() - start).div_ceil(per_line).max(1);
    }
    total.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(segs: &[Segment]) -> String {
        segs.iter().map(|s| s.text()).collect()
    }

    #[test]
    fn heading_hides_markers() {
        let segs = parse_block("## 标题 文本");
        assert_eq!(plain(&segs), "标题 文本");
        assert!(!plain(&segs).contains('#'));
        assert!(matches!(
            &segs[0],
            Segment::Styled {
                style: SpanStyle::Heading(2),
                ..
            }
        ));
    }

    #[test]
    fn bold_italic_code_hide_markers() {
        let segs = parse_block("这是 **粗体** 与 *斜体* 与 `code`");
        assert_eq!(plain(&segs), "这是 粗体 与 斜体 与 code");
        assert!(segs.iter().any(|s| matches!(
            s,
            Segment::Styled {
                style: SpanStyle::Bold,
                ..
            }
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            Segment::Styled {
                style: SpanStyle::Italic,
                ..
            }
        )));
        assert!(segs.iter().any(|s| matches!(
            s,
            Segment::Styled {
                style: SpanStyle::Code,
                ..
            }
        )));
    }

    #[test]
    fn math_segments_are_extracted() {
        let segs = parse_block("行内 $a^2+b^2=c^2$ 与块级 $$\\int_0^1 x\\,dx$$");
        let math: Vec<(String, bool)> = segs
            .iter()
            .filter_map(|s| match s {
                Segment::Math {
                    latex, display, ..
                } => Some((latex.clone(), *display)),
                _ => None,
            })
            .collect();
        assert_eq!(math.len(), 2, "应拆出 2 个公式片段: {math:?}");
        assert!(!math[0].1, "第一个应为行内公式");
        assert!(math[1].1, "第二个应为块级公式");
        assert!(math[0].0.contains("a^2"));
    }

    /// 嵌套 / 残缺 / 空输入都不得 panic。
    #[test]
    fn nested_and_broken_markdown_never_panics() {
        for src in [
            "**粗 *斜* 体**",
            "*斜 **粗** 斜*",
            "`**不是粗体**`",
            "####### 七个井号",
            "**未闭合的粗体",
            "$$ 未闭合公式",
            "[链接](https://example.com) 与 ![图](x.png)",
            "| a | b |\n|---|---|\n| 1 | 2 |",
            "> 引用 **粗体**",
            "- 列表 `code`",
            "",
            "   ",
        ] {
            let segs = parse_block(src);
            let _ = plain(&segs);
        }
    }

    /// Day 3 门禁：视口 30 个混合富文本块总 CPU 耗时 < 0.8ms。
    ///
    /// 共享 Runner 噪声大（同一份代码不同轮次能差好几倍），因此预热后跑 9 轮
    /// 取**中位数**，并把分布打印出来。
    #[test]
    fn thirty_mixed_blocks_under_800us() {
        let mut blocks = Vec::new();
        for i in 0..30 {
            blocks.push(format!(
                "## 第 {i} 节 混合内容\n\n这是第 {i} 段，含 **粗体**、*斜体*、~~删除线~~、`code` 与公式 $x_{{{i}}}^2$，还有 English mixed text。"
            ));
        }

        // 预热，排除 pulldown-cmark 首次初始化开销。
        for b in &blocks {
            let _ = parse_block(b);
        }

        let mut rounds = Vec::new();
        for _ in 0..9 {
            let t = std::time::Instant::now();
            let mut total = 0usize;
            for b in &blocks {
                total += parse_block(b).len();
            }
            assert!(total > 0);
            rounds.push(t.elapsed().as_secs_f64() * 1e6);
        }
        rounds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p50 = rounds[rounds.len() / 2];
        println!(
            "[test] 30 个混合块解析：p50 {p50:.1}µs / max {:.1}µs",
            rounds.last().copied().unwrap_or(p50)
        );
        assert!(p50 < 800.0, "30 个混合块解析中位数 {p50:.1}µs 超过 800µs");
    }

    #[test]
    fn estimate_height_by_block_kind() {
        let h1 = estimate_block_height(b"# Title");
        let h6 = estimate_block_height(b"###### Title");
        assert!(h1 > h6, "H1 应高于 H6");
        assert!((44.0..=60.0).contains(&h1), "H1 高度异常: {h1}");

        let short = estimate_block_height(b"```rust\nlet a = 1;\n```");
        let long = estimate_block_height(b"```rust\n1\n2\n3\n4\n5\n6\n7\n8\n```");
        assert!(long > short, "代码块行数越多应越高");

        let one = estimate_block_height("短".as_bytes());
        let many_text = "长".repeat(400);
        let many = estimate_block_height(many_text.as_bytes());
        assert!(many > one, "段落越长应越高");

        for raw in [
            b"".as_slice(),
            b"\n\n",
            b"######",
            b"```",
            b"$$",
            b"|",
            b"---",
        ] {
            let h = estimate_block_height(raw);
            assert!((20.0..=420.0).contains(&h), "高度越界: {h}");
        }
    }

    #[test]
    fn math_hash_is_stable_and_distinct() {
        let a = math_hash("x^2", false, 0);
        let b = math_hash("x^2", false, 0);
        let c = math_hash("x^2", true, 0);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn rich_block_parses_lists_tasks_tables_quotes_code_and_math() {
        // 1) 无序 & 有序列表
        let ul = parse_rich_block("- 第一项\n- 第二项");
        assert!(matches!(
            ul.nodes.as_slice(),
            [RichNode::List { items }] if items.len() == 2
                && matches!(items[0].marker, ListMarker::Bullet(0))
        ));

        let ol = parse_rich_block("1. alpha\n2. beta");
        assert!(matches!(
            ol.nodes.as_slice(),
            [RichNode::List { items }] if items.len() == 2
                && items[0].marker == ListMarker::Ordered(1)
                && items[1].marker == ListMarker::Ordered(2)
        ));

        // 2) 任务复选框序号必须与 Document::toggle_task_in_block 0-based 对齐
        let tasks = parse_rich_block("- [ ] todo\n- [x] done");
        assert!(matches!(
            tasks.nodes.as_slice(),
            [RichNode::List { items }] if items.len() == 2
                && items[0].marker == ListMarker::Task { checked: false, ordinal: 0 }
                && items[1].marker == ListMarker::Task { checked: true, ordinal: 1 }
        ));

        // 3) GFM 表格
        let tbl = parse_rich_block("| 指标 | 数值 |\n|---|---|\n| 加载 | 75ms |\n| 写回 | 0.4ms |");
        assert!(matches!(
            tbl.nodes.as_slice(),
            [RichNode::Table { headers, rows }] if headers.len() == 2 && rows.len() == 2
        ));

        // 4) 引用块
        let q = parse_rich_block("> 第一行引用\n> 第二行引用");
        assert!(matches!(
            q.nodes.as_slice(),
            [RichNode::Quote { lines }] if !lines.is_empty()
        ));

        // 5) 块级公式独立成卡片
        let m = parse_rich_block("$$\\int_0^\\infty e^{-x^2}\\,dx$$");
        assert!(matches!(
            m.nodes.as_slice(),
            [RichNode::DisplayMath { latex }] if latex.contains("int_0")
        ));

        // 6) 围栏代码块
        let cb = parse_rich_block("```rust\nlet x = 1;\n```");
        assert!(matches!(
            cb.nodes.as_slice(),
            [RichNode::CodeBlock { lang, code }] if lang == "rust" && code == "let x = 1;"
        ));

        // 7) 残缺输入零 panic
        for broken in ["", "   \n\n", "| a |", "```unclosed\ncode", "$$unclosed", "> "] {
            let _ = parse_rich_block(broken);
        }
    }

    #[test]
    fn hard_split_height_is_bounded() {
        let big = vec![b'A'; 4096];
        assert_eq!(estimate_block_height_with_flag(&big, true), 118.0);
    }

    #[test]
    fn long_fenced_code_block_height_is_not_clipped_at_420() {
        let mut block = String::from("```shell\n");
        for i in 0..26 {
            block.push_str(&format!("line {i}: 22/tcp open ssh OpenSSH 7.1\n"));
        }
        block.push_str("```\n");
        let h = estimate_block_height(block.as_bytes());
        assert!(h > 500.0, "26 行代码块估算高度 {h} 不应被旧上限 420px 裁切");
    }

    #[test]
    fn windows_image_path_with_spaces_backslashes_and_cjk_parses_cleanly() {
        let raw = r"![1554871479817](F:\我的坚果云\Typora\MSF 3rd\1554871479817.png)";
        let block = parse_rich_block(raw);
        assert_eq!(block.nodes.len(), 1);
        match &block.nodes[0] {
            RichNode::Image {
                alt,
                src,
                width_hint,
            } => {
                assert_eq!(alt, "1554871479817");
                assert_eq!(src, r"F:\我的坚果云\Typora\MSF 3rd\1554871479817.png");
                assert_eq!(*width_hint, None);
            }
            other => panic!("期望 RichNode::Image，实际得到: {other:?}"),
        }
        assert!(
            estimate_block_height(raw.as_bytes()) >= 280.0,
            "图片块初始估算高度应预留卡片空间"
        );
    }

    #[test]
    fn windows_image_path_with_underscore_brackets_and_parens_preserves_every_char() {
        let raw = r"![scan](F:\notes\_archive\[2026]\img (1).png)";
        let block = parse_rich_block(raw);
        assert_eq!(block.nodes.len(), 1);
        match &block.nodes[0] {
            RichNode::Image { alt, src, .. } => {
                assert_eq!(alt, "scan");
                assert_eq!(src, r"F:\notes\_archive\[2026]\img (1).png");
            }
            other => panic!("期望 RichNode::Image，实际得到: {other:?}"),
        }
    }

    #[test]
    fn html_img_tag_with_typora_zoom_and_width_parses_cleanly() {
        let raw = r#"<img src="F:\我的坚果云\Typora\MSF 3rd\1554871479817.png" alt="nmap" style="zoom:50%;" />"#;
        let block = parse_rich_block(raw);
        assert_eq!(block.nodes.len(), 1);
        match &block.nodes[0] {
            RichNode::Image {
                alt,
                src,
                width_hint,
            } => {
                assert_eq!(alt, "nmap");
                assert_eq!(src, r"F:\我的坚果云\Typora\MSF 3rd\1554871479817.png");
                assert!((width_hint.unwrap() - 0.5).abs() < 1e-4);
            }
            other => panic!("期望 HTML <img> 解析为 RichNode::Image，实际得到: {other:?}"),
        }
    }

    #[test]
    fn list_item_containing_image_renders_inline_image_item() {
        let raw = "1. 执行扫描：\n   ![1554871479817](F:\\我的坚果云\\Typora\\MSF 3rd\\1554871479817.png)";
        let block = parse_rich_block(raw);
        let mut imgs = Vec::new();
        collect_block_images(&block, &mut imgs);
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].0, r"F:\我的坚果云\Typora\MSF 3rd\1554871479817.png");
    }

    #[test]
    fn latex_bracket_paren_and_math_fence_delimiters_parse_as_math() {
        let block = parse_rich_block(r"\[ \int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2} \]");
        assert_eq!(block.nodes.len(), 1);
        match &block.nodes[0] {
            RichNode::DisplayMath { latex } => assert!(latex.contains(r"\sqrt{\pi}")),
            other => panic!("期望 \\[...\\] 解析为 DisplayMath，实际得到: {other:?}"),
        }

        let inline = parse_rich_block(r"质能方程 \( E = mc^2 \) 与 \(a^2 + b^2 = c^2\)。");
        assert_eq!(inline.nodes.len(), 1);
        match &inline.nodes[0] {
            RichNode::Paragraph { content } => {
                let math_items: Vec<&str> = content
                    .iter()
                    .filter_map(|item| match item {
                        InlineItem::Math { latex, display: false } => Some(latex.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(math_items, vec!["E = mc^2", "a^2 + b^2 = c^2"]);
            }
            other => panic!("期望 \\(...\\) 解析为行内公式段落，实际得到: {other:?}"),
        }

        let fenced = parse_rich_block("```math\n\\mathbf{B} = \\nabla \\times \\mathbf{A}\n```");
        assert_eq!(fenced.nodes.len(), 1);
        match &fenced.nodes[0] {
            RichNode::DisplayMath { latex } => assert!(latex.contains(r"\mathbf{B}")),
            other => panic!("期望 ```math 围栏解析为 DisplayMath，实际得到: {other:?}"),
        }

        // 代码块与行内反引号中的 `\[...\]` / `\(...\)` 不得被误判为数学公式。
        let code_block = parse_rich_block("```rust\nlet s = r\"\\[not math\\]\";\n```");
        assert!(matches!(code_block.nodes.as_slice(), [RichNode::CodeBlock { .. }]));

        let inline_code = parse_rich_block(r"代码 `\(not math\)` 原样保留");
        match &inline_code.nodes[0] {
            RichNode::Paragraph { content } => {
                assert!(content.iter().all(|it| !matches!(it, InlineItem::Math { .. })));
            }
            other => panic!("期望普通段落，实际得到: {other:?}"),
        }
    }

    #[test]
    fn tight_heading_list_and_multiline_table_heights_are_never_underestimated() {
        let heading_plus_list = "\
### 1. 发布概况与漏洞分布\n\
* **发布时间与版本**：Apache 软件基金会（ASF）于 **2026 年 12 月 9 日** 发布 **Apache HTTP Server 2.4.72**，一次性修复 **14 个安全漏洞**（1 个严重 Critical、4 个重要 Important、4 个中等 Moderate、5 个低危 Low），其中 **8 个位于 HTTP/2 相关代码路径**。\n\
* **时间背景**：这是 Apache HTTP/2 代码在短短四周内披露的第二个严重（Critical）级漏洞（11 月 11 日的 2.4.71 刚修复过 `CVE-2026-119618`）。";
        let h_mixed = estimate_block_height(heading_plus_list.as_bytes());
        assert!(
            h_mixed >= 150.0,
            "紧凑标题+多行列表高度 {h_mixed} 绝不能再被误判为单行标题 68px"
        );

        let storyboard_table = "\
| 分镜与画面建议 | 口播文案 |\n\
| --- | --- |\n\
| 【镜1 \\| 信息总览卡】白底蓝字卡片依次淡出：`Apache HTTP Server 2.4.72 (2026.12.09)`，下方横向条形图展示 14 个漏洞分布（1 Critical / 4 Important / 4 Moderate / 5 Low），高亮其中 8 个位于 HTTP/2 路径。 | 2026 年 12 月 9 号，Apache 发布了 HTTP Server 2.4.72，一次性修复了 14 个安全漏洞。在这 14 个漏洞里，有 8 个集中在 HTTP/2 相关代码路径上，这也是短短四周内 Apache HTTP/2 披露的第二个严重级漏洞。 |\n\
| 【镜2 \\| 配置盲区动画】左侧展示 `HostnameLookups Off` 灰色开关，右侧弹出 `.htaccess` 中的 `Require host` 规则并亮起红色路径箭头直连反向 DNS 解析器。 | 很多运维觉得默认关闭了 HostnameLookups 就安全了，但只要目录或 htaccess 里配置了 Require host 访问控制规则，请求照样会触发反向 DNS 解析，踩进这个严重漏洞的触发条件。 |";

        let parsed = parse_rich_block(storyboard_table);
        match parsed.nodes.as_slice() {
            [RichNode::Table { headers, rows }] => {
                assert_eq!(headers.len(), 2);
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].len(), 2);
                assert_eq!(rows[1].len(), 2);
            }
            other => panic!("期望 2x2 GFM 表格，实际: {other:?}"),
        }

        let h_table = estimate_block_height(storyboard_table.as_bytes());
        assert!(
            h_table >= 260.0,
            "2 行多行中文分镜表格估算高度 {h_table} 必须覆盖多行单元格折行（旧值仅 110px）"
        );
    }

    #[test]
    fn oversized_gfm_table_continuation_parses_as_headless_table() {
        let mut big_table = String::from("| 分镜 | 口播文案 |\n| --- | --- |\n");
        for i in 0..30 {
            big_table.push_str(&format!(
                "| 【镜{i} \\| 画面说明】展示 Apache HTTP/2 第 {i} 帧状态机转换与内存布局 | 第 {i} 段口播内容详细拆解底层原理与防御配置步骤，确保运维能直接照着排查。 |\n"
            ));
        }
        assert!(big_table.len() > 4096);
        assert!(
            !is_unbroken_hard_chunk(big_table.as_bytes()),
            "含正常换行的超长表格不应被折叠为 Base64 防崩摘要卡"
        );
        assert!(is_unbroken_hard_chunk(&vec![b'A'; 4096]));

        let cont = "\
| 【镜15 \\| 续块首行】展示 **修补补丁** 对比 | 升级到 `2.4.72` 并核对发行版安全公告。 |\n\
| 【镜16 \\| 续块次行】总结防御清单 | 检查 `.htaccess` 与 `Require host` 配置。 |\n";
        let parsed = parse_headless_table_continuation(cont, Some(2))
            .expect("无表头续块应解析为续接表格");
        match parsed.nodes.as_slice() {
            [RichNode::Table { headers, rows }] => {
                assert!(headers.is_empty(), "续接表格不应重复渲染表头");
                assert_eq!(rows.len(), 2);
                assert_eq!(rows[0].len(), 2);
            }
            other => panic!("期望无表头续接表格，实际: {other:?}"),
        }
    }

    #[test]
    fn fenced_multiline_and_empty_display_math_parse_cleanly() {
        let empty_math = parse_rich_block("$$\n\n$$");
        assert!(matches!(
            empty_math.nodes.as_slice(),
            [RichNode::DisplayMath { latex }] if latex.is_empty()
        ));

        let with_blank = parse_rich_block("$$\na = 1\n\nb = 2\n$$");
        assert!(matches!(
            with_blank.nodes.as_slice(),
            [RichNode::DisplayMath { latex }] if latex == "a = 1\n\nb = 2"
        ));
    }

    #[test]
    fn parses_github_alerts_frontmatter_details_footnotes_scripts_and_mermaid() {
        let alert = parse_rich_block("> [!WARNING]\n> 注意原子落盘与外部冲突保护");
        assert!(matches!(
            alert.nodes.as_slice(),
            [RichNode::Alert { kind: AlertKind::Warning, lines }] if !lines.is_empty()
        ));

        let fm = parse_rich_block("---\ntitle: \"Velo-MD 架构\"\nauthor: yijinglab\ntags:\n  - rust\n  - gpui\n---");
        match fm.nodes.as_slice() {
            [RichNode::Frontmatter { entries }] => {
                assert_eq!(entries.len(), 3);
                assert_eq!(entries[0], ("title".to_owned(), "Velo-MD 架构".to_owned()));
                assert_eq!(entries[2].1, "rust, gpui");
            }
            other => panic!("expected frontmatter, got {other:?}"),
        }

        let details = parse_rich_block("<details>\n<summary>展开性能细节</summary>\n\n50MB 48ms\n</details>");
        match details.nodes.as_slice() {
            [RichNode::Details { summary, body_lines }] => {
                assert_eq!(summary, "展开性能细节");
                assert!(body_lines.iter().any(|l| l.contains("50MB")));
            }
            other => panic!("expected details, got {other:?}"),
        }

        let fdef = parse_rich_block("[^1]: 参考 Typst 0.13 官方文档");
        assert!(matches!(
            fdef.nodes.as_slice(),
            [RichNode::FootnoteDef { label, .. }] if label == "1"
        ));

        let scripts = parse_rich_block("H<sub>2</sub>O 与 x^2^ 和 CO~2~ 参考[^1]");
        match scripts.nodes.as_slice() {
            [RichNode::Paragraph { content }] => {
                assert!(content.iter().any(|i| matches!(i, InlineItem::Text { text, style: SpanStyle::Subscript } if text == "2")));
                assert!(content.iter().any(|i| matches!(i, InlineItem::Text { text, style: SpanStyle::Superscript } if text == "2")));
                assert!(content.iter().any(|i| matches!(i, InlineItem::Text { text, style: SpanStyle::FootnoteRef } if text == "[1]")));
            }
            other => panic!("expected paragraph with scripts/footnote, got {other:?}"),
        }

        let mmd = parse_rich_block("```mermaid\nflowchart LR\n  A --> B\n```");
        assert!(matches!(
            mmd.nodes.as_slice(),
            [RichNode::Mermaid { code }] if code.contains("flowchart LR")
        ));
    }
}
