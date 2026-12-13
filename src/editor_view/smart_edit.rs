//! 核心书写手感引擎（纯函数状态机，零 UI 耦合，全量单测覆盖）：
//! 1. `Enter` 智能续写：管道表格首行回车自动展开表头分割线与首数据行、无序/有序/任务列表与引用续写及空项自动退出；
//! 2. `Tab` / `Shift+Tab` 列表与任务项智能缩进/反缩进；
//! 3. 括号/引号/公式/行内标记智能配对（有选区自动包裹、空对内按 Backspace 一键双删）。

use std::ops::Range;

use crate::formatting::clamp_char_boundary;

/// 在非代码/公式围栏触发时，计算 `Enter` 键的智能续写（表格展开 / 列表续写 / 空列表退出）。
pub(super) fn compute_smart_enter_edit(text: &str, cursor: usize) -> Option<(String, usize)> {
    let cur = clamp_char_boundary(text, cursor.min(text.len()));
    let line_start = text[..cur].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[cur..]
        .find('\n')
        .map(|o| cur + o)
        .unwrap_or(text.len());
    let line = &text[line_start..line_end];

    // 若当前位于围栏代码块内部则放行原生换行
    if is_inside_code_fence(text, line_start) {
        return None;
    }

    // 1. 管道表格表头行自动展开：仅当光标在行尾、尚未有分割线且含至少 2 个 `|` 单元格
    if cur == line_end {
        if let Some(expanded) = try_expand_pipe_table_header(text, line_start, line_end) {
            return Some(expanded);
        }
    }

    // 2. 任务列表 / 无序列表 / 有序列表 / 引用块续写与空前缀自动退出
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let indent = &line[..indent_len];
    let rest = &line[indent_len..];

    // (a) 任务列表 `- [ ] ` / `- [x] ` / `* [ ] `
    for prefix in ["- [ ] ", "- [x] ", "- [X] ", "* [ ] ", "* [x] ", "* [X] "] {
        if let Some(after) = rest.strip_prefix(prefix) {
            if cur == line_end && after.trim().is_empty() {
                let mut next = String::with_capacity(text.len());
                next.push_str(&text[..line_start]);
                next.push_str(&text[line_end..]);
                return Some((next, line_start));
            }
            let marker = if prefix.starts_with('*') {
                "* [ ] "
            } else {
                "- [ ] "
            };
            let insert = format!("\n{indent}{marker}");
            let mut next = String::with_capacity(text.len() + insert.len());
            next.push_str(&text[..cur]);
            next.push_str(&insert);
            next.push_str(&text[cur..]);
            return Some((next, cur + insert.len()));
        }
    }

    // (b) 无序列表 `- ` / `* ` / `+ `
    for marker in ["- ", "* ", "+ "] {
        if let Some(after) = rest.strip_prefix(marker) {
            if cur == line_end && after.trim().is_empty() {
                let mut next = String::with_capacity(text.len());
                next.push_str(&text[..line_start]);
                next.push_str(&text[line_end..]);
                return Some((next, line_start));
            }
            let insert = format!("\n{indent}{marker}");
            let mut next = String::with_capacity(text.len() + insert.len());
            next.push_str(&text[..cur]);
            next.push_str(&insert);
            next.push_str(&text[cur..]);
            return Some((next, cur + insert.len()));
        }
    }

    // (c) 有序列表 `1. ` / `12. `
    if let Some((num, marker_len)) = parse_ordered_marker(rest) {
        let after = &rest[marker_len..];
        if cur == line_end && after.trim().is_empty() {
            let mut next = String::with_capacity(text.len());
            next.push_str(&text[..line_start]);
            next.push_str(&text[line_end..]);
            return Some((next, line_start));
        }
        let insert = format!("\n{indent}{}. ", num.saturating_add(1));
        let mut next = String::with_capacity(text.len() + insert.len());
        next.push_str(&text[..cur]);
        next.push_str(&insert);
        next.push_str(&text[cur..]);
        return Some((next, cur + insert.len()));
    }

    // (d) 引用块 `> `（排除 `[!NOTE]` 等 Alert 头行时同样自然续写 `> `）
    if let Some(after) = rest.strip_prefix("> ") {
        if cur == line_end && after.trim().is_empty() {
            let mut next = String::with_capacity(text.len());
            next.push_str(&text[..line_start]);
            next.push_str(&text[line_end..]);
            return Some((next, line_start));
        }
        let insert = format!("\n{indent}> ");
        let mut next = String::with_capacity(text.len() + insert.len());
        next.push_str(&text[..cur]);
        next.push_str(&insert);
        next.push_str(&text[cur..]);
        return Some((next, cur + insert.len()));
    }

    None
}

fn try_expand_pipe_table_header(
    text: &str,
    line_start: usize,
    line_end: usize,
) -> Option<(String, usize)> {
    let trimmed = text[line_start..line_end].trim();
    if !trimmed.starts_with('|') || !trimmed.ends_with('|') || trimmed.len() < 4 {
        return None;
    }
    // 下一行若已经是表格分割线，则不重复展开
    if line_end + 1 < text.len() {
        let next_start = line_end + 1;
        let next_end = text[next_start..]
            .find('\n')
            .map(|o| next_start + o)
            .unwrap_or(text.len());
        let next_trimmed = text[next_start..next_end].trim();
        if next_trimmed.starts_with('|') && next_trimmed.contains("---") {
            return None;
        }
    }
    let inner = trimmed.strip_prefix('|')?.strip_suffix('|')?;
    let cells: Vec<&str> = inner.split('|').collect();
    if cells.len() < 2 {
        return None;
    }
    // 避免对分割线自身再次展开
    if cells
        .iter()
        .all(|c| c.trim().bytes().all(|b| matches!(b, b'-' | b':' | b' ')))
    {
        return None;
    }
    let col_count = cells.len();
    let mut sep = String::from("\n|");
    let mut row = String::from("\n|");
    for _ in 0..col_count {
        sep.push_str(" --- |");
        row.push_str("  |");
    }
    let insert = format!("{sep}{row}");
    let cursor_in_first_cell = line_end + sep.len() + 3; // after `\n| `
    let mut next = String::with_capacity(text.len() + insert.len());
    next.push_str(&text[..line_end]);
    next.push_str(&insert);
    next.push_str(&text[line_end..]);
    Some((next, cursor_in_first_cell))
}

fn parse_ordered_marker(rest: &str) -> Option<(u64, usize)> {
    let bytes = rest.as_bytes();
    let mut digits = 0usize;
    while digits < bytes.len() && bytes[digits].is_ascii_digit() && digits < 8 {
        digits += 1;
    }
    if digits == 0 || digits + 1 >= bytes.len() {
        return None;
    }
    if bytes[digits] == b'.' && bytes[digits + 1] == b' ' {
        let num = rest[..digits].parse::<u64>().ok()?;
        Some((num, digits + 2))
    } else {
        None
    }
}

fn is_inside_code_fence(text: &str, before_byte: usize) -> bool {
    let mut in_fence = false;
    for line in text[..before_byte].lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
        }
    }
    in_fence
}

/// `Tab` / `Shift+Tab` 列表行缩进/反缩进（每次 2 空格，非列表行返回 `None` 放行原生行为）。
pub(super) fn compute_list_indent_edit(
    text: &str,
    cursor: usize,
    outdent: bool,
) -> Option<(String, usize)> {
    let cur = clamp_char_boundary(text, cursor.min(text.len()));
    let line_start = text[..cur].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[cur..]
        .find('\n')
        .map(|o| cur + o)
        .unwrap_or(text.len());
    let line = &text[line_start..line_end];
    let trimmed = line.trim_start_matches([' ', '\t']);

    let is_list = trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("+ ")
        || parse_ordered_marker(trimmed).is_some();
    if !is_list {
        return None;
    }

    if outdent {
        let rm = if line.starts_with("  ") {
            2
        } else if line.starts_with('\t') || line.starts_with(' ') {
            1
        } else {
            return None;
        };
        let mut next = String::with_capacity(text.len() - rm);
        next.push_str(&text[..line_start]);
        next.push_str(&text[line_start + rm..]);
        let next_cur = if cur >= line_start + rm {
            cur - rm
        } else {
            line_start
        };
        Some((next, next_cur))
    } else {
        let mut next = String::with_capacity(text.len() + 2);
        next.push_str(&text[..line_start]);
        next.push_str("  ");
        next.push_str(&text[line_start..]);
        Some((next, cur + 2))
    }
}

/// 智能自动配对与选区包裹：
/// - 若存在非空选区：输入 `(`, `[`, `{`, `"`, `` ` ``, `$`, `*`, `~` 自动将选中文本包裹并保持内部选中；
/// - 若光标无选区：输入上述成对符号且右侧为空白/行尾/右括号时自动成对补全并将光标置于中间；
/// - 若光标紧邻相同右定界符且输入闭合符：平滑跳过闭合符不重复输入。
/// 返回 `(new_text, new_sel_start, new_sel_end)`。
pub(super) fn compute_auto_pair_edit(
    text: &str,
    sel: Range<usize>,
    ch: char,
) -> Option<(String, usize, usize)> {
    let s = clamp_char_boundary(text, sel.start.min(text.len()));
    let e = clamp_char_boundary(text, sel.end.min(text.len())).max(s);

    let pair = match ch {
        '(' => Some(('(', ')')),
        '[' => Some(('[', ']')),
        '{' => Some(('{', '}')),
        '"' => Some(('"', '"')),
        '`' => Some(('`', '`')),
        '$' => Some(('$', '$')),
        '*' => Some(('*', '*')),
        '~' => Some(('~', '~')),
        _ => None,
    };

    // 1. 选区包裹（支持任意上述 8 种定界符）
    if s < e {
        let (open, close) = pair?;
        let mut next = String::with_capacity(text.len() + open.len_utf8() + close.len_utf8());
        next.push_str(&text[..s]);
        next.push(open);
        next.push_str(&text[s..e]);
        next.push(close);
        next.push_str(&text[e..]);
        let ns = s + open.len_utf8();
        let ne = e + open.len_utf8();
        return Some((next, ns, ne));
    }

    // 2. 闭合符号防重复滑过（光标右侧恰好就是待输入的闭合符）
    let next_char = text[e..].chars().next();
    if matches!(ch, ')' | ']' | '}' | '"' | '`' | '$') && next_char == Some(ch) {
        // 对 ```` ``` ```` 与 `$$` 连续输入围栏时不拦截滑过，确保代码块/公式块围栏正常敲出！
        let prev_char = text[..s].chars().next_back();
        if (ch == '`' && prev_char == Some('`')) || (ch == '$' && prev_char == Some('$')) {
            return None;
        }
        let step = s + ch.len_utf8();
        return Some((text.to_owned(), step, step));
    }

    // 3. 光标空选区自动配对（仅对明确无歧义的括号/双引号/单反引号/单美元符）
    let (open, close) = match ch {
        '(' => ('(', ')'),
        '[' => ('[', ']'),
        '{' => ('{', '}'),
        '"' => ('"', '"'),
        '`' => ('`', '`'),
        '$' => ('$', '$'),
        _ => return None,
    };

    // 避免破坏 ```` ``` ```` 与 `$$` 连续围栏输入
    let prev_char = text[..s].chars().next_back();
    if (ch == '`' && prev_char == Some('`')) || (ch == '$' && prev_char == Some('$')) {
        return None;
    }
    // 对对称符号（`"`, `` ` ``, `$`），若左侧紧贴字母数字则不自动配对（如英文缩写或变量名）
    if open == close && prev_char.is_some_and(|c| c.is_alphanumeric()) {
        return None;
    }
    let right_ok = match next_char {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, ')' | ']' | '}' | ',' | '.' | ';' | ':'),
    };
    if !right_ok {
        return None;
    }

    let mut next = String::with_capacity(text.len() + open.len_utf8() + close.len_utf8());
    next.push_str(&text[..s]);
    next.push(open);
    next.push(close);
    next.push_str(&text[s..]);
    let mid = s + open.len_utf8();
    Some((next, mid, mid))
}

/// 空自动配对内按 `Backspace` 一键成对删除（如 `(|)` -> `|`、`$|`$` -> `|`）。
pub(super) fn compute_smart_backspace_pair(text: &str, cursor: usize) -> Option<(String, usize)> {
    let cur = clamp_char_boundary(text, cursor.min(text.len()));
    let prev = text[..cur].chars().next_back()?;
    let next = text[cur..].chars().next()?;
    let matched = matches!(
        (prev, next),
        ('(', ')') | ('[', ']') | ('{', '}') | ('"', '"') | ('`', '`') | ('$', '$')
    );
    if !matched {
        return None;
    }
    let start = cur - prev.len_utf8();
    let end = cur + next.len_utf8();
    let mut out = String::with_capacity(text.len() - (end - start));
    out.push_str(&text[..start]);
    out.push_str(&text[end..]);
    Some((out, start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smart_enter_expands_pipe_table_header_and_continues_lists() {
        // 1) GFM 表头自动展开
        let tbl = "| 列A | 列B |";
        let (out, cur) = compute_smart_enter_edit(tbl, tbl.len()).expect("expand table");
        assert_eq!(out, "| 列A | 列B |\n| --- | --- |\n|  |  |");
        assert_eq!(&out[..cur], "| 列A | 列B |\n| --- | --- |\n| ");

        // 2) 任务列表续写与空项退出
        let task = "- [x] 完成 P0";
        let (t1, c1) = compute_smart_enter_edit(task, task.len()).expect("continue task");
        assert_eq!(t1, "- [x] 完成 P0\n- [ ] ");
        assert_eq!(c1, t1.len());

        let (t2, c2) = compute_smart_enter_edit("- [ ] ", 6).expect("exit empty task");
        assert_eq!(t2, "");
        assert_eq!(c2, 0);

        // 3) 有序列表自动递增
        let ord = "  3. 第三项";
        let (o1, _) = compute_smart_enter_edit(ord, ord.len()).expect("ordered");
        assert_eq!(o1, "  3. 第三项\n  4. ");

        // 4) 引用续写与退出
        let qt = "> 引用正文";
        let (q1, _) = compute_smart_enter_edit(qt, qt.len()).expect("quote");
        assert_eq!(q1, "> 引用正文\n> ");
        assert_eq!(compute_smart_enter_edit("> ", 2), Some((String::new(), 0)));
    }

    #[test]
    fn list_indent_and_outdent_adjust_leading_spaces() {
        let (ind, c1) = compute_list_indent_edit("- 项目", 8, false).expect("indent");
        assert_eq!(ind, "  - 项目");
        assert_eq!(c1, 10);

        let (out, c2) = compute_list_indent_edit(&ind, c1, true).expect("outdent");
        assert_eq!(out, "- 项目");
        assert_eq!(c2, 8);

        assert_eq!(compute_list_indent_edit("普通段落", 4, false), None);
    }

    #[test]
    fn auto_pair_wraps_selection_inserts_pairs_and_smart_backspace_cleans_up() {
        // 选区包裹
        let (wrapped, s, e) = compute_auto_pair_edit("hello world", 6..11, '*').expect("wrap");
        assert_eq!(wrapped, "hello *world*");
        assert_eq!((s, e), (7, 12));

        // 空光标配对
        let (paired, s2, e2) = compute_auto_pair_edit("公式 ", 7..7, '$').expect("pair $");
        assert_eq!(paired, "公式 $$");
        assert_eq!((s2, e2), (8, 8));

        // 空对内按 Backspace 一键双删
        let (cleaned, c) = compute_smart_backspace_pair(&paired, s2).expect("smart bs");
        assert_eq!(cleaned, "公式 ");
        assert_eq!(c, 7);

        // 跳过已有闭合括号
        let (skipped, s3, e3) = compute_auto_pair_edit("(abc)", 4..4, ')').expect("skip )");
        assert_eq!(skipped, "(abc)");
        assert_eq!((s3, e3), (5, 5));
    }
}
