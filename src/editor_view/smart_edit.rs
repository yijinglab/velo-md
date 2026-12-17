//! 核心书写手感与行级编辑引擎（纯函数状态机，零 UI 耦合，全量单测覆盖）：
//! 1. `Enter` 智能续写与无感分段：管道表格展开、列表/引用续写、标题/分割线与空行回车即时渲染并进入下一行；
//! 2. 行级操作：`Alt+Up/Down` 移动当前行、`Ctrl+D` / `Alt+Shift+Up/Down` 复制当前行、
//!    `Ctrl+Shift+Backspace` 删除当前行、`Ctrl+L` 选中整行、`Ctrl+J` 合并行、单行格式切换；
//! 3. 预览坐标 -> Markdown 源码精确行列映射（点击渲染态任意字符直达源码对应行列）；
//! 4. `Tab` / `Shift+Tab` 列表缩进与括号/引号/公式智能配对。

use std::ops::Range;

use crate::formatting::{self, clamp_char_boundary, BlockFormat, BlockOutcome};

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

// ------------------------------------------------------------------ 行级编辑操作引擎

/// 计算选区（或光标）所覆盖的所有完整逻辑行字节区间 `[span_start, span_end]`（不含末行尾部 `\n`）。
pub(super) fn selected_line_span(text: &str, sel: Range<usize>) -> (usize, usize) {
    let len = text.len();
    let s = clamp_char_boundary(text, sel.start.min(len));
    let e = clamp_char_boundary(text, sel.end.min(len)).max(s);
    let span_start = text[..s].rfind('\n').map(|i| i + 1).unwrap_or(0);
    // 若选区非空且恰好落在某行行首（紧随 `\n` 之后），不把下一行误卷入操作范围。
    let effective_end = if e > s && e > 0 && text.as_bytes()[e - 1] == b'\n' {
        e - 1
    } else {
        e
    };
    let span_end = text[effective_end..]
        .find('\n')
        .map(|o| effective_end + o)
        .unwrap_or(len);
    (span_start, span_end.max(span_start))
}

/// 在块内将当前行（或选区覆盖的多行）上移（`delta < 0`）或下移（`delta > 0`）一行。
/// 若已处于块首（上移）或块尾（下移）则返回 `None`，由调用方无缝衔接跨块移动。
pub(super) fn compute_move_lines_edit(
    text: &str,
    sel: Range<usize>,
    delta: isize,
) -> Option<(String, Range<usize>)> {
    if delta == 0 || !text.contains('\n') {
        return None;
    }
    let len = text.len();
    let s = clamp_char_boundary(text, sel.start.min(len));
    let e = clamp_char_boundary(text, sel.end.min(len)).max(s);
    let (span_start, span_end) = selected_line_span(text, s..e);

    if delta < 0 {
        if span_start == 0 {
            return None;
        }
        let prev_nl = span_start - 1;
        let prev_start = text[..prev_nl].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let prev_line = &text[prev_start..prev_nl];
        let moved = &text[span_start..span_end];

        let mut out = String::with_capacity(len);
        out.push_str(&text[..prev_start]);
        out.push_str(moved);
        out.push('\n');
        out.push_str(prev_line);
        out.push_str(&text[span_end..]);

        let shift = span_start - prev_start;
        let ns = s.saturating_sub(shift);
        let ne = e.saturating_sub(shift).max(ns).min(out.len());
        Some((out, ns..ne))
    } else {
        if span_end >= len {
            return None;
        }
        let next_start = span_end + 1;
        let next_end = text[next_start..]
            .find('\n')
            .map(|o| next_start + o)
            .unwrap_or(len);
        let next_line = &text[next_start..next_end];
        let moved = &text[span_start..span_end];

        let mut out = String::with_capacity(len);
        out.push_str(&text[..span_start]);
        out.push_str(next_line);
        out.push('\n');
        out.push_str(moved);
        out.push_str(&text[next_end..]);

        let shift = next_line.len() + 1;
        let ns = (s + shift).min(out.len());
        let ne = (e + shift).min(out.len()).max(ns);
        Some((out, ns..ne))
    }
}

/// 向上（`upward = true`）或向下（`upward = false`）复制当前行或选区覆盖的多行。
pub(super) fn compute_duplicate_lines_edit(
    text: &str,
    sel: Range<usize>,
    upward: bool,
) -> (String, Range<usize>) {
    let len = text.len();
    let s = clamp_char_boundary(text, sel.start.min(len));
    let e = clamp_char_boundary(text, sel.end.min(len)).max(s);
    let (span_start, span_end) = selected_line_span(text, s..e);
    let chunk = &text[span_start..span_end];

    let mut out = String::with_capacity(len + chunk.len() + 1);
    out.push_str(&text[..span_end]);
    out.push('\n');
    out.push_str(chunk);
    out.push_str(&text[span_end..]);

    if upward {
        (out, s..e)
    } else {
        let shift = chunk.len() + 1;
        (out, (s + shift)..(e + shift))
    }
}

/// 删除当前行或选区覆盖的所有行。
/// 若删除范围覆盖整块内容，返回 `None`，由调用方执行整块删除并平滑切换焦点。
pub(super) fn compute_delete_lines_edit(text: &str, sel: Range<usize>) -> Option<(String, usize)> {
    let len = text.len();
    let (span_start, span_end) = selected_line_span(text, sel);
    if span_start == 0 && span_end >= len {
        return None;
    }

    let (rm_start, rm_end, next_cursor) = if span_end < len {
        // 移除本行及其尾部 `\n`，光标停留在顶上来的下一行行首
        (span_start, span_end + 1, span_start)
    } else {
        // 移除末行及其前导 `\n`，光标停留在上一行行首
        let cut_start = span_start.saturating_sub(1);
        let prev_line_start = text[..cut_start].rfind('\n').map(|i| i + 1).unwrap_or(0);
        (cut_start, len, prev_line_start)
    };

    let mut out = String::with_capacity(len.saturating_sub(rm_end - rm_start));
    out.push_str(&text[..rm_start]);
    out.push_str(&text[rm_end..]);
    let clamped = clamp_char_boundary(&out, next_cursor.min(out.len()));
    Some((out, clamped))
}

/// `Ctrl/Cmd + L` 选中当前整行；若当前已整行选中则继续向下扩展一行（VS Code 手感）。
pub(super) fn compute_select_line_edit(text: &str, sel: Range<usize>) -> Range<usize> {
    let len = text.len();
    if len == 0 {
        return 0..0;
    }
    let s = clamp_char_boundary(text, sel.start.min(len));
    let e = clamp_char_boundary(text, sel.end.min(len)).max(s);
    let line_start = text[..s].rfind('\n').map(|i| i + 1).unwrap_or(0);

    // 已经以整行起止选中（末尾落在 `\n` 之后）时，向下一行扩展。
    if s == line_start && e > s && e < len && text.as_bytes()[e - 1] == b'\n' {
        let next_end = text[e..]
            .find('\n')
            .map(|o| (e + o + 1).min(len))
            .unwrap_or(len);
        return s..next_end;
    }

    let line_end = text[e..]
        .find('\n')
        .map(|o| (e + o + 1).min(len))
        .unwrap_or(len);
    line_start..line_end
}

/// `Ctrl/Cmd + J` 将当前行与下一行合并（选区跨多行时依次合并）。
/// 若当前已在块内最后一行且无下一行可合并，返回 `None` 交由调用方跨块合并。
pub(super) fn compute_join_lines_edit(text: &str, sel: Range<usize>) -> Option<(String, usize)> {
    let len = text.len();
    let s = clamp_char_boundary(text, sel.start.min(len));
    let e = clamp_char_boundary(text, sel.end.min(len)).max(s);
    let (span_start, span_end) = selected_line_span(text, s..e);

    let join_end = if text[span_start..span_end].contains('\n') {
        span_end
    } else if span_end < len {
        let next_start = span_end + 1;
        text[next_start..]
            .find('\n')
            .map(|o| next_start + o)
            .unwrap_or(len)
    } else {
        return None;
    };

    let mut joined = String::with_capacity(join_end - span_start);
    let mut last_join_cursor = span_start;
    for (idx, raw_line) in text[span_start..join_end].split('\n').enumerate() {
        let line = raw_line.trim_end_matches('\r');
        if idx == 0 {
            let trimmed = line.trim_end_matches([' ', '\t']);
            joined.push_str(trimmed);
            last_join_cursor = span_start + joined.len();
        } else {
            let trimmed = line.trim_start_matches([' ', '\t']);
            if !trimmed.is_empty() {
                if !joined.is_empty() && !joined.ends_with(' ') {
                    joined.push(' ');
                }
                last_join_cursor = span_start + joined.len();
                joined.push_str(trimmed);
            }
        }
    }

    let mut out = String::with_capacity(len);
    out.push_str(&text[..span_start]);
    out.push_str(&joined);
    out.push_str(&text[join_end..]);
    let cur = clamp_char_boundary(&out, last_join_cursor.min(out.len()));
    Some((out, cur))
}

/// 提取光标所在整行正文（供无选区 `Ctrl+C` / `Ctrl+X` 行级复制剪切使用）。
pub(super) fn compute_current_line_text(text: &str, cursor: usize) -> String {
    let (s, e) = selected_line_span(text, cursor..cursor);
    text[s..e].trim_end_matches('\r').to_owned()
}

/// 判断光标是否处于未闭合的多行数学公式围栏（`$$` 或 `\[`）内部。
fn is_inside_math_fence(text: &str, before_byte: usize) -> bool {
    let mut in_code = false;
    let mut in_dollar_math = false;
    let mut in_bracket_math = false;
    for raw_line in text[..before_byte].lines() {
        let t = raw_line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_code = !in_code;
            continue;
        }
        if in_code {
            continue;
        }
        if t == "$$" {
            in_dollar_math = !in_dollar_math;
        } else if t == "\\[" {
            in_bracket_math = true;
        } else if t == "\\]" {
            in_bracket_math = false;
        }
    }
    in_dollar_math || in_bracket_math
}

fn is_standalone_heading_or_rule_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches(' ');
    let lead = line.len() - trimmed.len();
    if lead > 3 || trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('#') {
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) {
            let after = &trimmed[hashes..];
            if after.starts_with(' ') || after.starts_with('\t') {
                return !after.trim().is_empty();
            }
        }
    }
    let t = trimmed.trim_end();
    if t.len() >= 3 {
        if let Some(&first) = t.as_bytes().first() {
            if matches!(first, b'-' | b'*' | b'_')
                && t.bytes().all(|b| b == first || b == b' ' || b == b'\t')
                && t.bytes().filter(|&b| b == first).count() >= 3
            {
                return true;
            }
        }
    }
    false
}

/// 流式无感回车分段：
/// 1) 在非空 ATX 标题行（`# ...`）或分割线（`---`）按 `Enter` -> 立即切出上段渲染并把光标落到下方新行；
/// 2) 在正文段落末尾或中段的空白行再次按 `Enter`（双击回车）-> 立即提交上段渲染并进入下方新段落；
/// 3) 围栏代码块与多行公式块内永不误拆，保持原样换行。
/// 返回 `Some((upper_body, lower_body))`。
pub(super) fn compute_enter_split_paragraph(text: &str, cursor: usize) -> Option<(String, String)> {
    let cur = clamp_char_boundary(text, cursor.min(text.len()));
    let line_start = text[..cur].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let line_end = text[cur..]
        .find('\n')
        .map(|o| cur + o)
        .unwrap_or(text.len());
    if is_inside_code_fence(text, line_start) || is_inside_math_fence(text, line_start) {
        return None;
    }

    let line = text[line_start..line_end].trim_end_matches('\r');

    // Case 1: ATX 标题或独立分割线，按下 Enter 直接渲染当前标题/分割线并在下方开新行。
    if cur > line_start && is_standalone_heading_or_rule_line(line) {
        let upper = text[..cur].trim_end_matches('\r').to_owned();
        let lower = text[cur..]
            .strip_prefix("\r\n")
            .or_else(|| text[cur..].strip_prefix('\n'))
            .unwrap_or(&text[cur..])
            .to_owned();
        return Some((upper, lower));
    }

    // Case 2: 光标位于空行且上方已有实质内容（连续按两次 Enter 开启新段落）
    if line.trim().is_empty() && cur == line_end && !text[..line_start].trim().is_empty() {
        let upper = text[..line_start]
            .trim_end_matches(&['\r', '\n'][..])
            .to_owned();
        let lower = text[line_end..]
            .trim_start_matches(&['\r', '\n'][..])
            .to_owned();
        return Some((upper, lower));
    }

    None
}

/// 在多行激活块中按行应用标题/段落/引用/列表格式（仅作用于光标所在行或选区覆盖的行，避免误改同块其余行）。
/// 对单行块或整块模板（代码块/公式块/表格/分割线）返回 `None`，回落原有整块逻辑。
pub(super) fn apply_line_block_format_if_multiline(
    text: &str,
    sel: Range<usize>,
    fmt: BlockFormat,
) -> Option<(String, Range<usize>)> {
    if !text.contains('\n') {
        return None;
    }
    if matches!(
        fmt,
        BlockFormat::CodeBlock
            | BlockFormat::MathBlock
            | BlockFormat::Table
            | BlockFormat::HorizontalRule
    ) {
        return None;
    }
    let (span_start, span_end) = selected_line_span(text, sel);
    if span_start == 0 && span_end >= text.len() {
        return None;
    }
    let slice = &text[span_start..span_end];
    let BlockOutcome::ModifyCurrent(replaced) = formatting::apply_block_format(slice, fmt) else {
        return None;
    };
    let mut out = String::with_capacity(text.len() + replaced.len());
    out.push_str(&text[..span_start]);
    out.push_str(&replaced);
    out.push_str(&text[span_end..]);
    let end_cur = span_start + replaced.len();
    Some((out, end_cur..end_cur))
}

/// 将预览态纯文本流中的点击字节偏移 `plain_offset` 精准映射回原始 Markdown 块文本的合法 UTF-8 字节偏移，
/// 使流式视图中单击任意行、任意词都能把编辑光标直接落在对应源码行列上。
pub(super) fn map_preview_offset_to_source_offset(
    raw_markdown: &str,
    plain_preview: &str,
    plain_offset: usize,
) -> usize {
    if raw_markdown.is_empty() {
        return 0;
    }
    let p_off = clamp_char_boundary(plain_preview, plain_offset.min(plain_preview.len()));
    let p_line_idx = plain_preview[..p_off]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    let p_line_start = plain_preview[..p_off].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let p_line_end = plain_preview[p_off..]
        .find('\n')
        .map(|o| p_off + o)
        .unwrap_or(plain_preview.len());
    let p_line = &plain_preview[p_line_start..p_line_end];
    let p_col_chars = plain_preview[p_line_start..p_off].chars().count();

    // 收集原始 Markdown 的逻辑行范围
    let mut raw_lines: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0usize;
    for seg in raw_markdown.split('\n') {
        let trimmed = seg.strip_suffix('\r').unwrap_or(seg);
        raw_lines.push((pos, pos + trimmed.len()));
        pos += seg.len() + 1;
    }
    if raw_lines.is_empty() {
        return 0;
    }

    // 1) 围栏代码块：跳过首行 ```lang
    let first_trim = raw_markdown[raw_lines[0].0..raw_lines[0].1].trim_start();
    if (first_trim.starts_with("```") || first_trim.starts_with("~~~")) && raw_lines.len() >= 2 {
        let target_idx = (p_line_idx + 1).min(raw_lines.len() - 1);
        let (ls, le) = raw_lines[target_idx];
        return advance_chars_in_range(raw_markdown, ls, le, p_col_chars);
    }

    // 2) GFM 表格：跳过分割线行 `| --- |`，并按 `\t` 列号定位到对应 `|` 单元格
    if raw_lines.len() >= 2
        && raw_markdown[raw_lines[0].0..raw_lines[0].1].contains('|')
        && raw_markdown[raw_lines[1].0..raw_lines[1].1].contains("---")
    {
        let raw_row_idx = if p_line_idx == 0 {
            0
        } else {
            (p_line_idx + 1).min(raw_lines.len() - 1)
        };
        let (ls, le) = raw_lines[raw_row_idx];
        let raw_line = &raw_markdown[ls..le];
        let p_prefix = &plain_preview[p_line_start..p_off];
        let col_idx = p_prefix.bytes().filter(|&b| b == b'\t').count();
        let col_local_chars = p_prefix
            .rsplit('\t')
            .next()
            .map(|s| s.chars().count())
            .unwrap_or(0);
        // 寻找第 col_idx 个单元格的起始位置
        let mut seen_bars = 0usize;
        let has_lead_bar = raw_line.trim_start().starts_with('|');
        let target_bars = if has_lead_bar { col_idx + 1 } else { col_idx };
        let mut cell_start = ls;
        if target_bars > 0 {
            for (rel, ch) in raw_line.char_indices() {
                if ch == '|' {
                    seen_bars += 1;
                    if seen_bars == target_bars {
                        cell_start = ls + rel + 1;
                        while cell_start < le && raw_markdown.as_bytes()[cell_start] == b' ' {
                            cell_start += 1;
                        }
                        break;
                    }
                }
            }
        }
        return advance_chars_in_range(raw_markdown, cell_start, le, col_local_chars);
    }

    // 3) 常规块（标题、段落、列表、任务、引用）：映射到对应非空源码行，跳过行首 Markdown 前缀并对齐列号
    let non_empty_lines: Vec<(usize, usize)> = raw_lines
        .iter()
        .copied()
        .filter(|&(ls, le)| !raw_markdown[ls..le].trim().is_empty())
        .collect();
    let (ls, le) = if !non_empty_lines.is_empty() {
        non_empty_lines[p_line_idx.min(non_empty_lines.len() - 1)]
    } else {
        raw_lines[p_line_idx.min(raw_lines.len() - 1)]
    };

    let raw_line = &raw_markdown[ls..le];
    let prefix_bytes = markdown_line_prefix_len(raw_line);
    let content_start = ls + prefix_bytes;
    let raw_content = &raw_markdown[content_start..le];

    // 尝试用预览行中光标前的局部文字片段精确锚定（越过 `**` / `*` / `` ` `` / `[` 等行内标记）
    if !p_line.is_empty() && p_col_chars > 0 {
        let plain_before = &plain_preview[p_line_start..p_off];
        if let Some(mapped) = map_plain_col_through_inline_markers(raw_content, plain_before) {
            return clamp_char_boundary(raw_markdown, (content_start + mapped).min(le));
        }
    }

    advance_chars_in_range(raw_markdown, content_start, le, p_col_chars)
}

fn advance_chars_in_range(text: &str, start: usize, end: usize, char_count: usize) -> usize {
    let s = clamp_char_boundary(text, start.min(text.len()));
    let e = clamp_char_boundary(text, end.min(text.len())).max(s);
    if char_count == 0 {
        return s;
    }
    for (idx, (rel, _)) in text[s..e].char_indices().enumerate() {
        if idx == char_count {
            return s + rel;
        }
    }
    e
}

fn markdown_line_prefix_len(line: &str) -> usize {
    let lead = line.len() - line.trim_start_matches([' ', '\t']).len();
    let rest = &line[lead..];
    // ATX 标题
    if rest.starts_with('#') {
        let h = rest.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&h) && rest.as_bytes().get(h) == Some(&b' ') {
            return lead + h + 1;
        }
    }
    // 引用与列表/任务前缀
    for p in ["- [ ] ", "- [x] ", "- [X] ", "* [ ] ", "* [x] ", "* [X] ", "> ", "- ", "* ", "+ "] {
        if rest.starts_with(p) {
            return lead + p.len();
        }
    }
    if let Some((_, mlen)) = parse_ordered_marker(rest) {
        return lead + mlen;
    }
    lead
}

fn map_plain_col_through_inline_markers(raw_content: &str, plain_before: &str) -> Option<usize> {
    let mut raw_iter = raw_content.char_indices().peekable();
    let mut matched_end = 0usize;
    let mut matched_any = false;
    for target in plain_before.chars() {
        let mut found = false;
        while let Some(&(idx, ch)) = raw_iter.peek() {
            raw_iter.next();
            if ch == target {
                matched_end = idx + ch.len_utf8();
                matched_any = true;
                found = true;
                break;
            }
            // 允许跳过常见行内 Markdown 语法标记
            if matches!(ch, '*' | '_' | '~' | '`' | '[' | ']' | '$' | '\\') {
                continue;
            }
            // 遇到链接目标 `(...` 时跳过直到 `)`
            if ch == '(' {
                while let Some(&(_, c2)) = raw_iter.peek() {
                    raw_iter.next();
                    if c2 == ')' {
                        break;
                    }
                }
                continue;
            }
            return None;
        }
        if !found {
            return None;
        }
    }
    matched_any.then_some(matched_end)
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

    #[test]
    fn line_level_move_duplicate_delete_select_and_join_work_with_utf8() {
        let src = "第一行\n第二行中文\n第三行";

        // 1) 上移第 2 行，光标精准跟随
        let l2_mid = "第一行\n第二".len();
        let (moved_up, sel_up) =
            compute_move_lines_edit(src, l2_mid..l2_mid, -1).expect("move line up");
        assert_eq!(moved_up, "第二行中文\n第一行\n第三行");
        assert_eq!(&moved_up[..sel_up.start], "第二");
        // 已在首行再上移返回 None（交由上层跨块移动）
        assert_eq!(compute_move_lines_edit(&moved_up, 0..0, -1), None);

        // 2) 下移首行
        let (moved_dn, sel_dn) = compute_move_lines_edit(src, 0..0, 1).expect("move line down");
        assert_eq!(moved_dn, "第二行中文\n第一行\n第三行");
        assert_eq!(&moved_dn[sel_dn.start..], "第一行\n第三行");

        // 3) 向下复制当前行 & 向上复制当前行
        let (dup_dn, dup_sel) = compute_duplicate_lines_edit(src, 0..0, false);
        assert_eq!(dup_dn, "第一行\n第一行\n第二行中文\n第三行");
        assert_eq!(&dup_dn[dup_sel.start..dup_sel.start + "第一行".len()], "第一行");
        let (dup_up, dup_up_sel) = compute_duplicate_lines_edit(src, 0..0, true);
        assert_eq!(dup_up, "第一行\n第一行\n第二行中文\n第三行");
        assert_eq!(dup_up_sel, 0..0);

        // 4) 删除当前行（覆盖整块时返回 None）
        let (del_mid, del_cur) =
            compute_delete_lines_edit(src, l2_mid..l2_mid).expect("delete middle line");
        assert_eq!(del_mid, "第一行\n第三行");
        assert_eq!(&del_mid[del_cur..], "第三行");
        assert_eq!(compute_delete_lines_edit("单行文本", 0..0), None);

        // 5) Ctrl+L 选中整行并连续向下扩展
        let s1 = compute_select_line_edit(src, 3..3);
        assert_eq!(&src[s1.clone()], "第一行\n");
        let s2 = compute_select_line_edit(src, s1);
        assert_eq!(&src[s2], "第一行\n第二行中文\n");

        // 6) Ctrl+J 合并下一行
        let (joined, jcur) = compute_join_lines_edit("hello\n  world\nlast", 2..2).expect("join");
        assert_eq!(joined, "hello world\nlast");
        assert_eq!(&joined[..jcur], "hello ");
        assert_eq!(compute_join_lines_edit("only one line", 0..0), None);
    }

    #[test]
    fn enter_split_paragraph_handles_headings_blank_lines_and_protects_fences() {
        // ATX 标题按 Enter 立即拆出新行
        assert_eq!(
            compute_enter_split_paragraph("# 一级标题", "# 一级标题".len()),
            Some(("# 一级标题".to_owned(), String::new()))
        );
        // 标题中段按 Enter 把后半句带到新行
        let heading = "## 前半后半";
        let mid = "## 前半".len();
        assert_eq!(
            compute_enter_split_paragraph(heading, mid),
            Some(("## 前半".to_owned(), "后半".to_owned()))
        );
        // 空行双击回车拆分新段落
        assert_eq!(
            compute_enter_split_paragraph("正文第一段\n", "正文第一段\n".len()),
            Some(("正文第一段".to_owned(), String::new()))
        );
        // 单行普通正文首次 Enter 不误拆（允许块内换行）
        assert_eq!(compute_enter_split_paragraph("普通正文", "普通正文".len()), None);
        // 代码围栏与公式围栏内部绝不误拆
        assert_eq!(
            compute_enter_split_paragraph("```rust\n# 注释\n\n", "```rust\n# 注释\n\n".len()),
            None
        );
        assert_eq!(
            compute_enter_split_paragraph("$$\na + b\n", "$$\na + b\n".len()),
            None
        );
    }

    #[test]
    fn preview_offset_maps_accurately_to_markdown_source_across_blocks() {
        // 标题：跳过 `# ` 前缀并对齐列
        let raw_h = "## 你好世界";
        let off_h = map_preview_offset_to_source_offset(raw_h, "你好世界", "你好".len());
        assert_eq!(&raw_h[..off_h], "## 你好");

        // 行内粗体：跳过 `**` 精准落点
        let raw_p = "前缀 **加粗** 后缀";
        let plain_p = "前缀 加粗 后缀";
        let off_p = map_preview_offset_to_source_offset(raw_p, plain_p, "前缀 加粗".len());
        assert_eq!(&raw_p[..off_p], "前缀 **加粗");

        // 代码块：自动跳过首行 ```rust
        let raw_c = "```rust\nlet x = 1;\nlet y = 2;\n```";
        let plain_c = "let x = 1;\nlet y = 2;";
        let off_c = map_preview_offset_to_source_offset(raw_c, plain_c, "let x = 1;\nlet ".len());
        assert_eq!(&raw_c[..off_c], "```rust\nlet x = 1;\nlet ");

        // GFM 表格：自动跳过 `| --- |` 分割线并定位到第 2 列单元格
        let raw_t = "| 列A | 列B |\n| --- | --- |\n| 甲 | 乙 |";
        let plain_t = "列A\t列B\n甲\t乙";
        let off_t = map_preview_offset_to_source_offset(raw_t, plain_t, "列A\t列B\n甲\t乙".len());
        assert!(raw_t.is_char_boundary(off_t));
        assert!(raw_t[..off_t].ends_with('乙'));
    }

    #[test]
    fn multiline_block_format_only_updates_current_line() {
        let src = "第一行\n第二行\n第三行";
        let pos = "第一行\n第".len();
        let (out, _sel) =
            apply_line_block_format_if_multiline(src, pos..pos, BlockFormat::Heading(2))
                .expect("format line 2 as H2");
        assert_eq!(out, "第一行\n## 第二行\n第三行");
    }
}
