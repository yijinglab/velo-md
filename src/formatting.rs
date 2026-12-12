//! UTF-8 安全的 Markdown 行内与块级格式化引擎。
//!
//! 供顶部快捷工具栏、`段落(P)` / `格式(O)` 菜单及快捷键共用：
//! - 激活编辑态：按选区包裹/取消包裹（如 `**粗体**`）或在光标处插入规范占位模板；
//! - 预览态：对当前选中块做原地结构变换或在其下方插入新模板块，全程走 `Document` 撤销栈。

use std::ops::Range;

/// 行内格式动作（对应工具栏 `B` `I` `S` `` ` `` `🔗` `🖼` `$` 与「格式」菜单）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineFormat {
    Bold,
    Italic,
    Strike,
    Code,
    Math,
    Link,
    Image { alt: String, url: String },
    Clear,
}

/// 块级结构动作（对应工具栏 `H` `</>` `❞` `•≡` `1.≡` `☑` `⊞` `—` `∑` 与「段落」菜单）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockFormat {
    Heading(u8),
    CycleHeading,
    Paragraph,
    CodeBlock,
    MathBlock,
    Quote,
    BulletList,
    OrderedList,
    TaskList,
    Table,
    HorizontalRule,
}

/// 块级格式化结果：修改当前块，或保留当前块并在下方插入新块。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockOutcome {
    ModifyCurrent(String),
    InsertNew(String),
}

/// 将任意字节偏移安全钳制到 `text` 的合法 UTF-8 字符边界上，绝不 panic。
pub fn clamp_char_boundary(text: &str, mut byte_idx: usize) -> usize {
    if byte_idx >= text.len() {
        return text.len();
    }
    while byte_idx > 0 && !text.is_char_boundary(byte_idx) {
        byte_idx -= 1;
    }
    byte_idx
}

/// 对 `text` 中 `sel` 字节选区应用行内格式化，返回更新后的完整文本。
#[allow(dead_code)]
pub fn apply_inline_format(text: &str, sel: Range<usize>, fmt: InlineFormat) -> String {
    let s = clamp_char_boundary(text, sel.start);
    let e = clamp_char_boundary(text, sel.end).max(s);
    let selected = &text[s..e];
    let replacement = inline_replacement_for_selection(selected, fmt);
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(&text[..s]);
    out.push_str(&replacement);
    out.push_str(&text[e..]);
    out
}

/// 针对选区文本生成替换片段（支持已有标记的二次点击取消包裹）。
pub fn inline_replacement_for_selection(selected: &str, fmt: InlineFormat) -> String {
    match fmt {
        InlineFormat::Bold => toggle_wrap(selected, "**", "粗体文本"),
        InlineFormat::Italic => toggle_wrap(selected, "*", "斜体文本"),
        InlineFormat::Strike => toggle_wrap(selected, "~~", "删除线文本"),
        InlineFormat::Code => toggle_wrap(selected, "`", "code"),
        InlineFormat::Math => toggle_wrap(selected, "$", "E = mc^2"),
        InlineFormat::Link => {
            if selected.is_empty() {
                "[链接描述](https://example.com)".to_owned()
            } else if selected.starts_with("http://") || selected.starts_with("https://") {
                format!("[链接描述]({selected})")
            } else {
                format!("[{selected}](https://example.com)")
            }
        }
        InlineFormat::Image { alt, url } => {
            let label = if !alt.is_empty() {
                alt
            } else if !selected.is_empty() {
                selected.to_owned()
            } else {
                "图片说明".to_owned()
            };
            format!("![{label}]({url})")
        }
        InlineFormat::Clear => strip_inline_markers(selected),
    }
}

fn toggle_wrap(selected: &str, marker: &str, placeholder: &str) -> String {
    if selected.is_empty() {
        return format!("{marker}{placeholder}{marker}");
    }
    let min_len = marker.len() * 2;
    if selected.len() >= min_len && selected.starts_with(marker) && selected.ends_with(marker) {
        let inner = &selected[marker.len()..selected.len() - marker.len()];
        // 防止 `*` 误把 `**bold**` 剥成 `*bold*`
        if marker == "*" && inner.starts_with('*') && inner.ends_with('*') {
            return format!("{marker}{selected}{marker}");
        }
        return inner.to_owned();
    }
    format!("{marker}{selected}{marker}")
}

/// 剥离一段文本中的常见行内 Markdown 语法标记（`格式 -> 清除格式`）。
pub fn strip_inline_markers(input: &str) -> String {
    let mut s = input
        .replace("***", "")
        .replace("**", "")
        .replace("~~", "")
        .replace('`', "");
    // 单星号仅去除非列表前缀的成对斜体标记。
    if !s.trim_start().starts_with("* ") {
        s = s.replace('*', "");
    }
    s
}

/// 对当前块正文应用块级结构转换或生成新插入块。
pub fn apply_block_format(current_body: &str, fmt: BlockFormat) -> BlockOutcome {
    let trimmed = current_body.trim();
    match fmt {
        BlockFormat::Heading(level) => {
            let lv = level.clamp(1, 6) as usize;
            let body = strip_heading_prefix(trimmed);
            let content = if body.is_empty() { "标题文本" } else { body };
            BlockOutcome::ModifyCurrent(format!("{} {content}", "#".repeat(lv)))
        }
        BlockFormat::CycleHeading => {
            let cur_level = leading_heading_level(trimmed);
            let body = strip_heading_prefix(trimmed);
            let content = if body.is_empty() { "标题文本" } else { body };
            let next = match cur_level {
                0 => 1,
                1 => 2,
                2 => 3,
                3 => 4,
                _ => 0,
            };
            if next == 0 {
                BlockOutcome::ModifyCurrent(content.to_owned())
            } else {
                BlockOutcome::ModifyCurrent(format!("{} {content}", "#".repeat(next)))
            }
        }
        BlockFormat::Paragraph => {
            let body = strip_heading_prefix(trimmed);
            let cleaned = strip_line_prefixes(body);
            BlockOutcome::ModifyCurrent(cleaned)
        }
        BlockFormat::Quote => {
            if trimmed.is_empty() {
                return BlockOutcome::ModifyCurrent("> 引用内容".to_owned());
            }
            let lines: Vec<&str> = current_body.lines().collect();
            let all_quoted = !lines.is_empty()
                && lines
                    .iter()
                    .all(|l| l.trim_start().starts_with("> ") || l.trim_start() == ">");
            let out = lines
                .into_iter()
                .map(|l| {
                    if all_quoted {
                        let t = l.trim_start();
                        t.strip_prefix("> ")
                            .or_else(|| t.strip_prefix('>'))
                            .unwrap_or(l)
                            .to_owned()
                    } else {
                        format!("> {l}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            BlockOutcome::ModifyCurrent(out)
        }
        BlockFormat::BulletList => {
            if trimmed.is_empty() {
                return BlockOutcome::ModifyCurrent("- 列表项 1\n- 列表项 2".to_owned());
            }
            let lines: Vec<&str> = current_body.lines().collect();
            let all_bullet = !lines.is_empty()
                && lines
                    .iter()
                    .all(|l| l.trim_start().starts_with("- ") && !l.trim_start().starts_with("- ["));
            let out = lines
                .into_iter()
                .map(|l| {
                    if all_bullet {
                        l.trim_start().strip_prefix("- ").unwrap_or(l).to_owned()
                    } else {
                        let base = strip_single_list_marker(l.trim_start());
                        format!("- {base}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            BlockOutcome::ModifyCurrent(out)
        }
        BlockFormat::OrderedList => {
            if trimmed.is_empty() {
                return BlockOutcome::ModifyCurrent("1. 第一项\n2. 第二项".to_owned());
            }
            let lines: Vec<&str> = current_body.lines().collect();
            let all_ordered = !lines.is_empty()
                && lines.iter().all(|l| split_ordered_prefix(l.trim_start()).is_some());
            let out = lines
                .into_iter()
                .enumerate()
                .map(|(i, l)| {
                    if all_ordered {
                        split_ordered_prefix(l.trim_start())
                            .unwrap_or(l)
                            .to_owned()
                    } else {
                        let base = strip_single_list_marker(l.trim_start());
                        format!("{}. {base}", i + 1)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            BlockOutcome::ModifyCurrent(out)
        }
        BlockFormat::TaskList => {
            if trimmed.is_empty() {
                return BlockOutcome::ModifyCurrent("- [ ] 待办事项 1\n- [ ] 待办事项 2".to_owned());
            }
            let lines: Vec<&str> = current_body.lines().collect();
            let all_task = !lines.is_empty()
                && lines.iter().all(|l| {
                    let t = l.trim_start();
                    t.starts_with("- [ ] ") || t.starts_with("- [x] ") || t.starts_with("- [X] ")
                });
            let out = lines
                .into_iter()
                .map(|l| {
                    if all_task {
                        let t = l.trim_start();
                        t.get(6..).unwrap_or(l).to_owned()
                    } else {
                        let base = strip_single_list_marker(l.trim_start());
                        format!("- [ ] {base}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            BlockOutcome::ModifyCurrent(out)
        }
        BlockFormat::CodeBlock => {
            let tpl = "```rust\n// 在此输入代码\n```".to_owned();
            if trimmed.is_empty() {
                BlockOutcome::ModifyCurrent(tpl)
            } else if trimmed.starts_with("```") && trimmed.ends_with("```") {
                // 二次点击取消代码围栏
                let mut lines: Vec<&str> = trimmed.lines().collect();
                if lines.len() >= 2 {
                    lines.remove(0);
                    lines.pop();
                    BlockOutcome::ModifyCurrent(lines.join("\n"))
                } else {
                    BlockOutcome::ModifyCurrent(String::new())
                }
            } else {
                BlockOutcome::ModifyCurrent(format!("```\n{current_body}\n```"))
            }
        }
        BlockFormat::MathBlock => {
            let tpl = "$$\n\\int_0^\\infty e^{-x^2}\\,dx = \\frac{\\sqrt{\\pi}}{2}\n$$".to_owned();
            if trimmed.is_empty() {
                BlockOutcome::ModifyCurrent(tpl)
            } else if trimmed.starts_with("$$") && trimmed.ends_with("$$") && trimmed.len() >= 4 {
                let inner = trimmed[2..trimmed.len() - 2].trim();
                if !trimmed.contains('\n') && !inner.is_empty() {
                    // 单行 `$$formula$$` 直接规范化为 `$$\nformula\n$$`
                    BlockOutcome::ModifyCurrent(format!("$$\n{inner}\n$$"))
                } else {
                    // 已是多行公式块时二次点击取消公式围栏
                    BlockOutcome::ModifyCurrent(inner.to_owned())
                }
            } else {
                BlockOutcome::InsertNew(tpl)
            }
        }
        BlockFormat::Table => {
            let tpl = "| 列 1 | 列 2 | 列 3 |\n| --- | --- | --- |\n| 内容 1 | 内容 2 | 内容 3 |\n| 内容 4 | 内容 5 | 内容 6 |".to_owned();
            if trimmed.is_empty() {
                BlockOutcome::ModifyCurrent(tpl)
            } else {
                BlockOutcome::InsertNew(tpl)
            }
        }
        BlockFormat::HorizontalRule => {
            if trimmed.is_empty() {
                BlockOutcome::ModifyCurrent("---".to_owned())
            } else {
                BlockOutcome::InsertNew("---".to_owned())
            }
        }
    }
}

/// 将独立单行块级公式 `$$公式$$`（或 `\[公式\]`）规范化为标准三行源码形式
/// `"$$\n公式\n$$"`；代码块围栏内部及行内正文中的公式原样保留。
pub fn normalize_standalone_display_math(text: &str) -> String {
    if !text.contains("$$") && !text.contains("\\[") {
        return text.to_owned();
    }
    let mut out = Vec::new();
    let mut in_code_fence: Option<(u8, usize)> = None;
    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed_start = line.trim_start();
        let lead = line.len() - trimmed_start.len();
        let indent = &line[..lead];
        let trimmed = trimmed_start.trim_end();

        if let Some((marker, min_len)) = in_code_fence {
            if lead <= 3 {
                let run = trimmed.bytes().take_while(|&b| b == marker).count();
                if run >= min_len && trimmed[run..].trim().is_empty() {
                    in_code_fence = None;
                }
            }
            out.push(line.to_owned());
            continue;
        }
        if lead <= 3 {
            let b = trimmed.as_bytes();
            if let Some(&first) = b.first() {
                if first == b'`' || first == b'~' {
                    let run = b.iter().take_while(|&&c| c == first).count();
                    if run >= 3 && !(first == b'`' && b[run..].contains(&b'`')) {
                        in_code_fence = Some((first, run));
                        out.push(line.to_owned());
                        continue;
                    }
                }
            }
        }

        if trimmed.len() > 4 && trimmed.starts_with("$$") && trimmed.ends_with("$$") {
            let inner = trimmed[2..trimmed.len() - 2].trim();
            if !inner.is_empty() && !inner.contains("$$") {
                out.push(format!("{indent}$$"));
                out.push(format!("{indent}{inner}"));
                out.push(format!("{indent}$$"));
                continue;
            }
        } else if trimmed.len() > 4 && trimmed.starts_with("\\[") && trimmed.ends_with("\\]") {
            let inner = trimmed[2..trimmed.len() - 2].trim();
            if !inner.is_empty() && !inner.contains("\\]") {
                out.push(format!("{indent}$$"));
                out.push(format!("{indent}{inner}"));
                out.push(format!("{indent}$$"));
                continue;
            }
        }
        out.push(line.to_owned());
    }
    out.join("\n")
}

fn leading_heading_level(trimmed: &str) -> usize {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        hashes
    } else {
        0
    }
}

fn strip_heading_prefix(trimmed: &str) -> &str {
    let lv = leading_heading_level(trimmed);
    if lv > 0 {
        trimmed[lv + 1..].trim_start()
    } else {
        trimmed
    }
}

fn strip_line_prefixes(text: &str) -> String {
    text.lines()
        .map(|l| strip_single_list_marker(l.trim_start()))
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_single_list_marker(trimmed: &str) -> &str {
    if let Some(rest) = trimmed
        .strip_prefix("- [ ] ")
        .or_else(|| trimmed.strip_prefix("- [x] "))
        .or_else(|| trimmed.strip_prefix("- [X] "))
        .or_else(|| trimmed.strip_prefix("- "))
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("> "))
    {
        return rest;
    }
    if let Some(rest) = split_ordered_prefix(trimmed) {
        return rest;
    }
    trimmed
}

fn split_ordered_prefix(trimmed: &str) -> Option<&str> {
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let after = &trimmed[digits..];
    after.strip_prefix(". ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_bold_wraps_and_unwraps_cjk_safely() {
        let s = "你好世界";
        let start = "你好".len();
        let wrapped = apply_inline_format(s, start..s.len(), InlineFormat::Bold);
        assert_eq!(wrapped, "你好**世界**");

        let unwrapped = apply_inline_format(&wrapped, start..wrapped.len(), InlineFormat::Bold);
        assert_eq!(unwrapped, "你好世界");

        // 即使传入落在中文字符中间的字节偏移也不会 panic
        let safe = apply_inline_format(s, 1..4, InlineFormat::Italic);
        assert!(safe.contains('*'));
    }

    #[test]
    fn cycle_heading_progresses_and_resets() {
        assert_eq!(
            apply_block_format("第一章", BlockFormat::CycleHeading),
            BlockOutcome::ModifyCurrent("# 第一章".to_owned())
        );
        assert_eq!(
            apply_block_format("# 第一章", BlockFormat::CycleHeading),
            BlockOutcome::ModifyCurrent("## 第一章".to_owned())
        );
        assert_eq!(
            apply_block_format("#### 第一章", BlockFormat::CycleHeading),
            BlockOutcome::ModifyCurrent("第一章".to_owned())
        );
    }

    #[test]
    fn list_and_table_actions() {
        assert_eq!(
            apply_block_format("第一项\n第二项", BlockFormat::TaskList),
            BlockOutcome::ModifyCurrent("- [ ] 第一项\n- [ ] 第二项".to_owned())
        );
        assert_eq!(
            apply_block_format("- [ ] 第一项\n- [ ] 第二项", BlockFormat::TaskList),
            BlockOutcome::ModifyCurrent("第一项\n第二项".to_owned())
        );
        match apply_block_format("已有正文", BlockFormat::Table) {
            BlockOutcome::InsertNew(tbl) => assert!(tbl.contains("| --- |")),
            other => panic!("expected InsertNew, got {other:?}"),
        }
    }

    #[test]
    fn normalize_standalone_display_math_formats_to_multiline_and_skips_code_fences() {
        assert_eq!(
            normalize_standalone_display_math("$$E = mc^2$$"),
            "$$\nE = mc^2\n$$"
        );
        assert_eq!(
            normalize_standalone_display_math("\\[a^2 + b^2 = c^2\\]"),
            "$$\na^2 + b^2 = c^2\n$$"
        );
        // 代码围栏内部绝不改写
        let fenced = "```tex\n$$E = mc^2$$\n```";
        assert_eq!(normalize_standalone_display_math(fenced), fenced);
        // 已经是标准多行形式保持不变
        let multi = "$$\nE = mc^2\n$$";
        assert_eq!(normalize_standalone_display_math(multi), multi);
    }
}
