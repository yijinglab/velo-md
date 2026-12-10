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

/// 行高估算：纯字节扫描，不跑 `pulldown-cmark`，供初始化 50 万块行高表使用。
///
/// 返回逻辑像素高度（已含上下留白）。对普通段落走快路径，只看字节长度，
/// 不做逐字符扫描——这是它能在大文档上跑得动的前提。
pub fn estimate_block_height(raw: &[u8]) -> f32 {
    let len = raw.len();
    if len == 0 {
        return 28.0;
    }

    // 跳过前导空白（只跳 ASCII 空白，避免逐字符解码）。
    let mut i = 0usize;
    while i < len && (raw[i] == b' ' || raw[i] == b'\t') {
        i += 1;
    }
    let first = raw.get(i).copied().unwrap_or(b'\n');

    match first {
        // 围栏代码块：48 + 内行数 * 19
        b'`' if raw[i..].starts_with(b"```") => {
            let lines = memchr::memchr_iter(b'\n', raw).count() + 1;
            let inner = lines.saturating_sub(2);
            (48.0 + inner as f32 * 19.0).clamp(72.0, 420.0)
        }
        // 块级公式
        b'$' if raw[i..].starts_with(b"$$") => 96.0,
        // 标题
        b'#' => {
            let mut level = 0usize;
            while level < 6 && raw.get(i + level) == Some(&b'#') {
                level += 1;
            }
            if raw.get(i + level) == Some(&b' ') {
                44.0 + (6 - level) as f32 * 2.4
            } else {
                28.0
            }
        }
        // 表格：每行 24
        b'|' => {
            let rows = memchr::memchr_iter(b'\n', raw).count() + 1;
            (rows as f32 * 24.0 + 12.0).clamp(48.0, 420.0)
        }
        // 列表 / 引用 / 分割线：按显式换行逐行累加
        b'-' | b'*' | b'_' | b'>' | b'+' => {
            let rows = memchr::memchr_iter(b'\n', raw).count() + 1;
            (20.0 + rows as f32 * 22.0).clamp(28.0, 420.0)
        }
        // 普通段落：按 72 字节折行估算，只看长度
        _ => {
            let visual = 1 + len / 72;
            (20.0 + visual as f32 * 23.0).min(420.0)
        }
    }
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
}
