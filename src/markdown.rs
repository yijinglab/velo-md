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
            RichNode::Heading { content, .. } | RichNode::Paragraph { content } => {
                collect_inline(content, out)
            }
            RichNode::Quote { lines } => {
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
            RichNode::CodeBlock { .. } | RichNode::DisplayMath { .. } | RichNode::Rule => {}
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
            let ch = text[i..].chars().next().unwrap();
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

        let ch = text[i..].chars().next().unwrap();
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

/// 多行块级解析：完整支持标题、段落、引用、嵌套列表、任务框、围栏代码块、
/// GFM 表格、水平分割线、行内/块级公式与 Windows/HTML 图片。
pub fn parse_rich_block(text: &str) -> RichBlock {
    let trimmed = text.trim_end_matches(&['\n', '\r'][..]);
    if trimmed.trim().is_empty() {
        return RichBlock::default();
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
                            nodes.push(RichNode::Quote {
                                lines: std::mem::take(&mut quote_lines),
                            });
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
                    let style = style_of(&stack);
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
        nodes.push(RichNode::Quote { lines: quote_lines });
    }

    RichBlock { nodes }
}

/// 行高估算：纯字节扫描，不跑 `pulldown-cmark`，供 50 万块行高表初始化与增量更新使用。
pub fn estimate_block_height(raw: &[u8]) -> f32 {
    estimate_block_height_with_flag(raw, false)
}

/// 带硬切标记的行高估算。
///
/// 返回逻辑像素高度（已含上下留白）。普通段落按中英字节宽度启发式估算折行数，
/// 4096B 硬切块收口为固定摘要卡片高度，避免超长 Base64 在滚动时撑出巨型空白。
pub fn estimate_block_height_with_flag(raw: &[u8], hard_split: bool) -> f32 {
    if hard_split {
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

    let base_h = match first {
        // 围栏代码块（支持 ``` 与 ~~~）：按视觉折行数估算，允许长代码块完整展示不截断
        b'`' if rest.starts_with(b"```") => return estimate_fenced_code_height(rest),
        b'~' if rest.starts_with(b"~~~") => return estimate_fenced_code_height(rest),
        // 块级公式卡片（渲染完成后若实际矩阵更高还会按真实像素微调）
        b'$' if rest.starts_with(b"$$") => return 104.0,
        // 标题：H1..H6 递减字号 + 底部留白
        b'#' => {
            let mut level = 0usize;
            while level < 6 && rest.get(level) == Some(&b'#') {
                level += 1;
            }
            if rest.get(level) == Some(&b' ') {
                let base: f32 = match level {
                    1 => 56.0,
                    2 => 50.0,
                    3 => 44.0,
                    4 => 40.0,
                    5 => 38.0,
                    _ => 36.0,
                };
                let extra: f32 = if rest.len() > 110 { 24.0 } else { 0.0 };
                (base + extra).clamp(36.0, 120.0)
            } else {
                38.0
            }
        }
        // 水平分割线（`---` / `***` / `___`）
        b'-' | b'*' | b'_'
            if rest.len() >= 3
                && rest.len() <= 12
                && rest.iter().all(|b| *b == first || *b == b' ') =>
        {
            28.0
        }
        // GFM 表格：首行表头 + 数据行（跳过分隔线那一行）
        b'|' => {
            let raw_rows = memchr::memchr_iter(b'\n', rest).count() + 1;
            let visible_rows = if raw_rows >= 2 { raw_rows - 1 } else { raw_rows };
            (visible_rows as f32 * 30.0 + 20.0).clamp(64.0, 2400.0)
        }
        // 引用块：按显式行数 + 长行折行估算
        b'>' => {
            let lines = estimate_wrapped_lines(rest, 96, 76);
            (26.0 + lines as f32 * 23.0).clamp(48.0, 2400.0)
        }
        // 无序列表 / 任务列表
        b'-' | b'*' | b'+' if rest.get(1) == Some(&b' ') => {
            let lines = estimate_wrapped_lines(rest, 100, 80);
            (20.0 + lines as f32 * 24.5).clamp(40.0, 2400.0)
        }
        // 有序列表 `1. `
        b'0'..=b'9' if is_ordered_list_prefix(rest) => {
            let lines = estimate_wrapped_lines(rest, 100, 80);
            (20.0 + lines as f32 * 24.5).clamp(40.0, 2400.0)
        }
        // 普通段落：中英混排按字节宽度估算折行（快路径，O(1) 抽样 + 单趟换行统计）
        _ => {
            let lines = estimate_wrapped_lines(rest, 112, 86);
            (20.0 + lines as f32 * 23.5).clamp(38.0, 2400.0)
        }
    };

    let img_count = count_image_markers(rest);
    if img_count > 0 {
        (base_h + (img_count as f32) * 260.0).clamp(120.0, 3600.0)
    } else {
        base_h
    }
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
}
