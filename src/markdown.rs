//! 视口级 Markdown 解析。
//!
//! 只对 `VirtualList` 当前可见、且不是 `active_block` 的块调用 `parse_block`；
//! 其余块零解析开销（对应 `PLAN.md` Day 3 的硬性要求）。
//!
//! 实现上刻意只匹配 `Event::Start(tag)` / `Event::End(_)` / 文本与公式事件，
//! 样式由标签栈推导，从而不依赖 `TagEnd` 各变体的具体形状。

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
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);

    let mut out: Vec<Segment> = Vec::new();
    let mut stack: Vec<Tag<'_>> = Vec::new();
    // 围栏代码块需要把块内文本攒起来整体输出，而不是逐段染色。
    let mut code: Option<(String, String)> = None;

    for ev in Parser::new_ext(text, opts) {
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
                        out.push(Segment::CodeBlock {
                            lang,
                            code: body.trim_end_matches('\n').to_string(),
                        });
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

/// 富文本块内的行内元素：要么是带样式文本，要么是行内/嵌入公式。
#[derive(Debug, Clone, PartialEq)]
pub enum InlineItem {
    Text { text: String, style: SpanStyle },
    Math { latex: String, display: bool },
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

/// 多行块级解析：完整支持标题、段落、引用、嵌套列表、任务框、围栏代码块、
/// GFM 表格、水平分割线与行内/块级公式。
pub fn parse_rich_block(text: &str) -> RichBlock {
    let trimmed = text.trim_end_matches(&['\n', '\r'][..]);
    if trimmed.trim().is_empty() {
        return RichBlock::default();
    }

    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_TABLES);

    let mut nodes: Vec<RichNode> = Vec::new();
    let mut stack: Vec<Tag<'_>> = Vec::new();
    let mut inline_buf: Vec<InlineItem> = Vec::new();
    let mut code: Option<(String, String)> = None;
    let mut in_heading: Option<u8> = None;
    let mut quote_depth: usize = 0;
    let mut quote_lines: Vec<Vec<InlineItem>> = Vec::new();
    let mut list_stack: Vec<Option<u64>> = Vec::new();
    let mut active_list_items: Vec<RichListItem> = Vec::new();
    let mut current_item: Option<RichListItem> = None;
    let mut task_ordinal: usize = 0;
    let mut table: Option<TableBuilder> = None;

    for ev in Parser::new_ext(trimmed, opts) {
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
                    Tag::Image { .. } => {
                        let target = if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                            &mut tb.current_cell
                        } else if let Some(item) = current_item.as_mut() {
                            &mut item.content
                        } else {
                            &mut inline_buf
                        };
                        push_inline_text(target, "🖼 ", SpanStyle::Link);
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
                            nodes.push(RichNode::CodeBlock {
                                lang,
                                code: body.trim_end_matches('\n').to_string(),
                            });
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
                    _ => {}
                }
            }
            Event::Text(s) => {
                if let Some((_, body)) = code.as_mut() {
                    body.push_str(&s);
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
                let target = if let Some(tb) = table.as_mut().filter(|t| t.in_cell) {
                    &mut tb.current_cell
                } else if let Some(item) = current_item.as_mut() {
                    &mut item.content
                } else {
                    &mut inline_buf
                };
                push_inline_text(target, &s, SpanStyle::Code);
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

    match first {
        // 围栏代码块（支持 ``` 与 ~~~）：按视觉折行数估算，允许长代码块完整展示不截断
        b'`' if rest.starts_with(b"```") => estimate_fenced_code_height(rest),
        b'~' if rest.starts_with(b"~~~") => estimate_fenced_code_height(rest),
        // 块级公式卡片（渲染完成后若实际矩阵更高还会按真实像素微调）
        b'$' if rest.starts_with(b"$$") => 104.0,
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
    }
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
}
