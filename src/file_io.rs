//! 文件工作区、最近打开、导入转换、HTML/Typst/纯文本导出与打印预览引擎。
//!
//! 设计约束：
//! - 零新增外部 crate：离线公式内嵌使用纯 Rust stored-DEFLATE PNG + Base64 编码，
//!   将 `typst_engine` 的 2x 超采样 BGRA 预乘位图还原为标准直通 RGBA PNG 内联进 HTML/打印页。
//! - 遵循 `AGENTS.md` 红队铁律：大文件导出流式写入且限制冷渲染公式预算，杜绝 UI 挂死。

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag};

use crate::document::Document;

/// 工作区文件树单条节点（已按展开状态扁平化，方便侧栏直接渲染）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub depth: usize,
}

const MAX_FOLDER_DEPTH: usize = 6;
const MAX_RECENT_FILES: usize = 8;
const MAX_EXPORT_UNIQUE_FORMULAS: usize = 512;

/// 扫描本地文件夹生成扁平文件树（目录优先、忽略大小写排序，跳过构建与 VCS 目录）。
pub fn scan_workspace_folder(
    root: &Path,
    expanded: &HashSet<PathBuf>,
    max_entries: usize,
) -> Vec<FolderEntry> {
    let mut out = Vec::new();
    scan_dir_rec(root, 0, expanded, max_entries, &mut out);
    out
}

fn scan_dir_rec(
    dir: &Path,
    depth: usize,
    expanded: &HashSet<PathBuf>,
    max_entries: usize,
    out: &mut Vec<FolderEntry>,
) {
    if depth > MAX_FOLDER_DEPTH || out.len() >= max_entries {
        return;
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };

    let mut dirs: Vec<(String, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();

    for entry in read_dir.flatten() {
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if is_ignored_dir(&name) {
                continue;
            }
            dirs.push((name, path));
        } else if ft.is_file() && is_supported_workspace_file(&path) {
            files.push((name, path));
        }
    }

    dirs.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));
    files.sort_by(|a, b| a.0.to_ascii_lowercase().cmp(&b.0.to_ascii_lowercase()));

    for (name, path) in dirs {
        if out.len() >= max_entries {
            return;
        }
        let is_open = expanded.contains(&path);
        out.push(FolderEntry {
            path: path.clone(),
            name,
            is_dir: true,
            depth,
        });
        if is_open {
            scan_dir_rec(&path, depth + 1, expanded, max_entries, out);
        }
    }

    for (name, path) in files {
        if out.len() >= max_entries {
            return;
        }
        out.push(FolderEntry {
            path,
            name,
            is_dir: false,
            depth,
        });
    }
}

fn is_ignored_dir(name: &str) -> bool {
    matches!(
        name,
        "target" | "node_modules" | "dist" | "build" | "__pycache__" | ".git" | ".svn" | ".idea"
    )
}

fn is_supported_workspace_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown"
            | "mdown"
            | "mkd"
            | "txt"
            | "csv"
            | "tsv"
            | "html"
            | "htm"
            | "tex"
            | "typ"
            | "json"
            | "toml"
            | "yaml"
            | "yml"
            | "rs"
            | "py"
            | "js"
            | "ts"
    )
}

/// 判断文件是否可以直接按原生 Markdown 文本打开（否则走智能导入转换）。
pub fn is_native_markdown_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return true;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown" | "mdown" | "mkd" | "txt"
    )
}

// ------------------------------------------------------------------ 最近打开文件持久化

fn recent_store_path() -> PathBuf {
    std::env::temp_dir().join("velo-md-recent-files.txt")
}

pub fn load_recent_files() -> Vec<PathBuf> {
    let Ok(content) = fs::read_to_string(recent_store_path()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let p = PathBuf::from(trimmed);
        if p.exists() && !out.contains(&p) {
            out.push(p);
            if out.len() >= MAX_RECENT_FILES {
                break;
            }
        }
    }
    out
}

pub fn push_recent_file(recent: &mut Vec<PathBuf>, path: &Path) {
    let owned = path.to_path_buf();
    recent.retain(|p| p != &owned);
    recent.insert(0, owned);
    if recent.len() > MAX_RECENT_FILES {
        recent.truncate(MAX_RECENT_FILES);
    }
    save_recent_files(recent);
}

pub fn clear_recent_files(recent: &mut Vec<PathBuf>) {
    recent.clear();
    let _ = fs::remove_file(recent_store_path());
}

fn save_recent_files(recent: &[PathBuf]) {
    let mut text = String::new();
    for p in recent {
        if let Some(s) = p.to_str() {
            text.push_str(s);
            text.push('\n');
        }
    }
    let _ = fs::write(recent_store_path(), text);
}

// ------------------------------------------------------------------ 智能导入（转规范 Markdown）

/// 将外部文件（CSV/TSV/HTML/LaTeX/源码/纯文本）转换为规范 Markdown 文稿。
/// 返回 `(markdown_body, suggested_md_name)`。
pub fn import_to_markdown(path: &Path) -> io::Result<(String, String)> {
    let bytes = fs::read(path)?;
    let raw = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("imported");
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("imported");
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let md = match ext.as_str() {
        "csv" => csv_to_markdown(stem, &raw, ','),
        "tsv" => csv_to_markdown(stem, &raw, '\t'),
        "html" | "htm" => html_to_markdown(stem, &raw),
        "tex" => latex_to_markdown(stem, &raw),
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "cpp" | "cc" | "h" | "hpp" | "go"
        | "java" | "json" | "toml" | "yaml" | "yml" | "sh" | "bash" | "sql" | "css" | "xml"
        | "typ" => {
            format!("# {file_name}\n\n```{ext}\n{}\n```\n\n", raw.trim_end())
        }
        _ => {
            if raw.ends_with("\n\n") {
                raw
            } else {
                format!("{}\n\n", raw.trim_end())
            }
        }
    };

    Ok((md, format!("{stem}.md")))
}

/// 将 CSV/TSV 解析为 GFM Markdown 表格。
pub fn csv_to_markdown(title: &str, input: &str, delim: char) -> String {
    let mut rows: Vec<Vec<String>> = Vec::new();
    for line in input.lines() {
        if line.trim().is_empty() {
            continue;
        }
        rows.push(parse_delimited_row(line, delim));
    }
    if rows.is_empty() {
        return format!("# {title}\n\n（空数据表）\n\n");
    }

    let cols = rows.iter().map(|r| r.len()).max().unwrap_or(1).max(1);
    let mut out = format!("# {title}\n\n");

    let write_row = |buf: &mut String, row: &[String]| {
        buf.push('|');
        for c in 0..cols {
            let cell = row.get(c).map(|s| s.as_str()).unwrap_or("");
            let escaped = cell.trim().replace('|', "\\|");
            buf.push(' ');
            buf.push_str(&escaped);
            buf.push_str(" |");
        }
        buf.push('\n');
    };

    write_row(&mut out, &rows[0]);
    out.push('|');
    for _ in 0..cols {
        out.push_str(" --- |");
    }
    out.push('\n');
    for row in rows.iter().skip(1) {
        write_row(&mut out, row);
    }
    out.push('\n');
    out
}

fn parse_delimited_row(line: &str, delim: char) -> Vec<String> {
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(ch);
            }
        } else if ch == '"' && cur.is_empty() {
            in_quotes = true;
        } else if ch == delim {
            cells.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur);
    cells
}

/// 轻量级标签感知 HTML -> Markdown 转换器。
pub fn html_to_markdown(fallback_title: &str, html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut i = 0usize;
    let bytes = html.as_bytes();
    let mut skip_tag: Option<&'static str> = None;
    let mut in_pre = false;
    let mut link_href: Option<String> = None;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let Some(rel_end) = html[i..].find('>') else {
                break;
            };
            let raw_tag = &html[i + 1..i + rel_end];
            i = i + rel_end + 1;

            let trimmed = raw_tag.trim();
            if trimmed.starts_with('!') || trimmed.starts_with('?') {
                continue;
            }
            let closing = trimmed.starts_with('/');
            let body = if closing {
                trimmed[1..].trim()
            } else {
                trimmed
            };
            let name_end = body
                .find(|c: char| c.is_ascii_whitespace() || c == '/')
                .unwrap_or(body.len());
            let tag_name = body[..name_end].to_ascii_lowercase();

            if let Some(skip) = skip_tag {
                if closing && tag_name == skip {
                    skip_tag = None;
                }
                continue;
            }
            if !closing && (tag_name == "script" || tag_name == "style" || tag_name == "head") {
                skip_tag = Some(match tag_name.as_str() {
                    "script" => "script",
                    "style" => "style",
                    _ => "head",
                });
                continue;
            }

            match (tag_name.as_str(), closing) {
                ("h1", false) => push_block_sep(&mut out, "# "),
                ("h2", false) => push_block_sep(&mut out, "## "),
                ("h3", false) => push_block_sep(&mut out, "### "),
                ("h4", false) => push_block_sep(&mut out, "#### "),
                ("h5", false) => push_block_sep(&mut out, "##### "),
                ("h6", false) => push_block_sep(&mut out, "###### "),
                ("h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div", true) => {
                    if !out.ends_with("\n\n") {
                        out.push_str("\n\n");
                    }
                }
                ("br", false) => out.push('\n'),
                ("hr", false) => push_block_sep(&mut out, "---\n\n"),
                ("strong" | "b", _) => out.push_str("**"),
                ("em" | "i", _) => out.push('*'),
                ("del" | "s", _) => out.push_str("~~"),
                ("code", false) if !in_pre => out.push('`'),
                ("code", true) if !in_pre => out.push('`'),
                ("pre", false) => {
                    in_pre = true;
                    push_block_sep(&mut out, "```\n");
                }
                ("pre", true) => {
                    in_pre = false;
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                    out.push_str("```\n\n");
                }
                ("blockquote", false) => push_block_sep(&mut out, "> "),
                ("blockquote", true) => out.push_str("\n\n"),
                ("li", false) => {
                    if !out.ends_with('\n') && !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str("- ");
                }
                ("li", true) => {
                    if !out.ends_with('\n') {
                        out.push('\n');
                    }
                }
                ("ul" | "ol", true) => {
                    if !out.ends_with("\n\n") {
                        out.push_str("\n\n");
                    }
                }
                ("a", false) => {
                    link_href = extract_html_attr(body, "href");
                    out.push('[');
                }
                ("a", true) => {
                    if let Some(href) = link_href.take() {
                        out.push_str("](");
                        out.push_str(&href);
                        out.push(')');
                    } else {
                        out.push(']');
                    }
                }
                _ => {}
            }
        } else {
            let next_tag = html[i..].find('<').map(|rel| i + rel).unwrap_or(bytes.len());
            if skip_tag.is_none() {
                let text = unescape_html_entities(&html[i..next_tag]);
                if in_pre {
                    out.push_str(&text);
                } else {
                    let collapsed = collapse_html_ws(&text);
                    if !collapsed.is_empty() {
                        out.push_str(&collapsed);
                    }
                }
            }
            i = next_tag;
        }
    }

    let cleaned = normalize_blank_lines(&out);
    if cleaned.trim().is_empty() {
        format!("# {fallback_title}\n\n")
    } else {
        format!("{cleaned}\n\n")
    }
}

fn push_block_sep(out: &mut String, prefix: &str) {
    if !out.is_empty() && !out.ends_with("\n\n") {
        if out.ends_with('\n') {
            out.push('\n');
        } else {
            out.push_str("\n\n");
        }
    }
    out.push_str(prefix);
}

fn extract_html_attr(tag_body: &str, attr: &str) -> Option<String> {
    let lower = tag_body.to_ascii_lowercase();
    let needle = format!("{attr}=");
    let pos = lower.find(&needle)?;
    let rest = tag_body[pos + needle.len()..].trim_start();
    let mut chars = rest.chars();
    let first = chars.next()?;
    if first == '"' || first == '\'' {
        let end = rest[1..].find(first)?;
        Some(rest[1..1 + end].to_owned())
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace() || c == '>')
            .unwrap_or(rest.len());
        Some(rest[..end].to_owned())
    }
}

fn unescape_html_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

fn collapse_html_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

/// 轻量级 LaTeX -> Markdown 转换器（章节、强调、列表与公式环境）。
pub fn latex_to_markdown(fallback_title: &str, tex: &str) -> String {
    let body = if let Some(s) = tex.find("\\begin{document}") {
        let after = &tex[s + "\\begin{document}".len()..];
        if let Some(e) = after.find("\\end{document}") {
            &after[..e]
        } else {
            after
        }
    } else {
        tex
    };

    let mut out = String::with_capacity(body.len() + 64);
    let mut in_equation = false;
    for raw_line in body.lines() {
        let line = raw_line.trim();
        if line.starts_with('%') {
            continue;
        }
        if line.starts_with("\\begin{equation")
            || line.starts_with("\\begin{align")
            || line == "\\["
        {
            in_equation = true;
            out.push_str("\n$$\n");
            continue;
        }
        if line.starts_with("\\end{equation") || line.starts_with("\\end{align") || line == "\\]" {
            in_equation = false;
            out.push_str("$$\n\n");
            continue;
        }
        if in_equation {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if let Some(t) = extract_latex_cmd(line, "\\title") {
            out.push_str(&format!("# {t}\n\n"));
        } else if let Some(t) = extract_latex_cmd(line, "\\section*")
            .or_else(|| extract_latex_cmd(line, "\\section"))
        {
            out.push_str(&format!("## {t}\n\n"));
        } else if let Some(t) = extract_latex_cmd(line, "\\subsection*")
            .or_else(|| extract_latex_cmd(line, "\\subsection"))
        {
            out.push_str(&format!("### {t}\n\n"));
        } else if let Some(t) = extract_latex_cmd(line, "\\subsubsection") {
            out.push_str(&format!("#### {t}\n\n"));
        } else if let Some(rest) = line.strip_prefix("\\item") {
            out.push_str(&format!("- {}\n", convert_inline_latex(rest.trim())));
        } else if line.starts_with("\\begin{itemize}")
            || line.starts_with("\\end{itemize}")
            || line.starts_with("\\begin{enumerate}")
            || line.starts_with("\\end{enumerate}")
            || line == "\\maketitle"
        {
            out.push('\n');
        } else if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&convert_inline_latex(line));
            out.push('\n');
        }
    }

    let cleaned = normalize_blank_lines(&out);
    if cleaned.trim().is_empty() {
        format!("# {fallback_title}\n\n")
    } else {
        format!("{cleaned}\n\n")
    }
}

fn extract_latex_cmd<'a>(line: &'a str, cmd: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(cmd)?.trim_start();
    let inner = rest.strip_prefix('{')?;
    let end = inner.rfind('}')?;
    Some(inner[..end].trim())
}

fn convert_inline_latex(line: &str) -> String {
    let s = replace_latex_wrap(line, "\\textbf{", "**", "**");
    let s = replace_latex_wrap(&s, "\\textit{", "*", "*");
    let s = replace_latex_wrap(&s, "\\emph{", "*", "*");
    replace_latex_wrap(&s, "\\texttt{", "`", "`")
}

fn replace_latex_wrap(src: &str, open_cmd: &str, prefix: &str, suffix: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut pos = 0usize;
    while let Some(rel) = src[pos..].find(open_cmd) {
        let start = pos + rel;
        out.push_str(&src[pos..start]);
        let inner_start = start + open_cmd.len();
        if let Some(end_rel) = src[inner_start..].find('}') {
            out.push_str(prefix);
            out.push_str(&src[inner_start..inner_start + end_rel]);
            out.push_str(suffix);
            pos = inner_start + end_rel + 1;
        } else {
            out.push_str(&src[start..]);
            return out;
        }
    }
    out.push_str(&src[pos..]);
    out
}

fn normalize_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut empty_run = 0usize;
    for line in text.lines() {
        let t = line.trim_end();
        if t.is_empty() {
            empty_run += 1;
            if empty_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            empty_run = 0;
            out.push_str(t);
            out.push('\n');
        }
    }
    out.trim().to_owned()
}

// ------------------------------------------------------------------ 离线 PNG + Base64 编码器

/// 将 `typst_engine` 的预乘 BGRA8 位图还原为标准直通 RGBA8 PNG 并输出 Base64。
pub fn encode_bgra_premul_to_png_base64(width: u32, height: u32, bgra: &[u8]) -> Option<String> {
    let png = encode_bgra_premul_to_png(width, height, bgra)?;
    Some(base64_encode(&png))
}

pub fn encode_bgra_premul_to_png(width: u32, height: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    if width == 0 || height == 0 {
        return None;
    }
    let expected = (width as usize).checked_mul(height as usize)?.checked_mul(4)?;
    if bgra.len() != expected {
        return None;
    }

    let row_bytes = (width as usize) * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * (height as usize));
    for y in 0..height as usize {
        raw.push(0u8); // PNG filter type 0 (None)
        let row = &bgra[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(4) {
            let b = px[0];
            let g = px[1];
            let r = px[2];
            let a = px[3];
            if a == 0 {
                raw.extend_from_slice(&[0, 0, 0, 0]);
            } else if a == 255 {
                raw.extend_from_slice(&[r, g, b, 255]);
            } else {
                let a32 = u32::from(a);
                let half = a32 / 2;
                let r_s = ((u32::from(r) * 255 + half) / a32).min(255) as u8;
                let g_s = ((u32::from(g) * 255 + half) / a32).min(255) as u8;
                let b_s = ((u32::from(b) * 255 + half) / a32).min(255) as u8;
                raw.extend_from_slice(&[r_s, g_s, b_s, a]);
            }
        }
    }

    // Stored-DEFLATE zlib 流（0x78, 0x01 + 多段 <=65535B 无压缩块 + Adler-32）。
    let block_count = raw.len().div_ceil(65535);
    let mut zlib = Vec::with_capacity(2 + raw.len() + block_count * 5 + 4);
    zlib.push(0x78);
    zlib.push(0x01);

    let mut offset = 0usize;
    while offset < raw.len() {
        let end = (offset + 65535).min(raw.len());
        let bfinal = u8::from(end == raw.len());
        let len = (end - offset) as u16;
        let nlen = !len;
        zlib.push(bfinal);
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&nlen.to_le_bytes());
        zlib.extend_from_slice(&raw[offset..end]);
        offset = end;
    }

    let adler = adler32(&raw);
    zlib.extend_from_slice(&adler.to_be_bytes());

    let mut png = Vec::with_capacity(8 + 25 + 12 + zlib.len() + 12);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8; // bit depth
    ihdr[9] = 6; // RGBA
    ihdr[10] = 0;
    ihdr[11] = 0;
    ihdr[12] = 0;
    write_png_chunk(&mut png, *b"IHDR", &ihdr);
    write_png_chunk(&mut png, *b"IDAT", &zlib);
    write_png_chunk(&mut png, *b"IEND", &[]);
    Some(png)
}

fn write_png_chunk(out: &mut Vec<u8>, chunk_type: [u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(&chunk_type);
    out.extend_from_slice(data);
    let crc = crc32_png(&chunk_type, data);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32_png(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in chunk_type.iter().chain(data.iter()) {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in data {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    (s2 << 16) | s1
}

pub fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let mut i = 0usize;
    while i + 3 <= bytes.len() {
        let n = (u32::from(bytes[i]) << 16)
            | (u32::from(bytes[i + 1]) << 8)
            | u32::from(bytes[i + 2]);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = bytes.len() - i;
    if rem == 1 {
        let n = u32::from(bytes[i]) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = (u32::from(bytes[i]) << 16) | (u32::from(bytes[i + 1]) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

// ------------------------------------------------------------------ HTML / Typst / TXT 导出与打印

/// 导出为自包含 HTML5 文档（离线内嵌 2x Retina Typst 公式 PNG + `@media print` A4 样式）。
pub fn export_html(
    doc: &Document,
    out_path: &Path,
    title: &str,
    auto_print: bool,
) -> io::Result<()> {
    let file = File::create(out_path)?;
    let mut w = BufWriter::new(file);

    let safe_title = escape_html(title);
    write!(
        w,
        r#"<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>{safe_title}</title>
<style>
@page {{ size: A4; margin: 16mm; }}
* {{ box-sizing: border-box; }}
body {{
  margin: 0;
  padding: 0;
  background: #FAF9F6;
  color: #1C1E21;
  font-family: "Inter", -apple-system, BlinkMacSystemFont, "PingFang SC", "Microsoft YaHei", sans-serif;
  font-size: 15px;
  line-height: 1.72;
}}
.print-bar {{
  position: sticky;
  top: 0;
  z-index: 20;
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 10px 24px;
  background: #13161D;
  color: #E6E9F0;
  font-size: 13px;
  border-bottom: 1px solid #2A3140;
}}
.print-btn {{
  border: none;
  border-radius: 6px;
  padding: 6px 14px;
  background: #6366F1;
  color: #FFFFFF;
  font-weight: 600;
  cursor: pointer;
}}
.page {{
  max-width: 820px;
  margin: 28px auto 64px;
  padding: 36px 48px;
  background: #FFFFFF;
  border: 1px solid #E3E1DA;
  border-radius: 10px;
}}
h1, h2, h3, h4, h5, h6 {{
  color: #111827;
  line-height: 1.35;
  margin-top: 1.4em;
  margin-bottom: 0.55em;
  page-break-after: avoid;
}}
h1 {{ font-size: 1.9em; border-bottom: 1px solid #E5E7EB; padding-bottom: 0.25em; }}
h2 {{ font-size: 1.45em; border-bottom: 1px solid #F0EFEA; padding-bottom: 0.2em; }}
p {{ margin: 0.65em 0; }}
a {{ color: #4F46E5; text-decoration: underline; }}
code {{
  font-family: "JetBrains Mono", Consolas, monospace;
  font-size: 0.9em;
  background: #F1EFEA;
  color: #4338CA;
  padding: 1px 5px;
  border-radius: 4px;
}}
pre {{
  background: #F4F3EE;
  border: 1px solid #E3E1DA;
  border-radius: 8px;
  padding: 12px 14px;
  overflow-x: auto;
  page-break-inside: avoid;
}}
pre code {{ background: none; color: #1F2937; padding: 0; font-size: 12.5px; line-height: 1.55; }}
blockquote {{
  margin: 0.9em 0;
  padding: 8px 14px;
  border-left: 3px solid #4F46E5;
  background: #F4F3EE;
  color: #4B5563;
  border-radius: 0 6px 6px 0;
}}
table {{
  width: 100%;
  border-collapse: collapse;
  margin: 1em 0;
  font-size: 13.5px;
  page-break-inside: avoid;
}}
th, td {{ border: 1px solid #DDDAD0; padding: 7px 10px; text-align: left; }}
th {{ background: #F1EFEA; font-weight: 600; }}
tr:nth-child(even) td {{ background: #FAF9F6; }}
hr {{ border: none; border-top: 1px solid #DDDAD0; margin: 1.4em 0; }}
img {{ max-width: 100%; height: auto; }}
.math-inline {{ vertical-align: -0.22em; display: inline-block; margin: 0 2px; }}
.math-display-wrap {{
  margin: 1em 0;
  padding: 12px 16px;
  text-align: center;
  background: #F8F7F4;
  border: 1px solid #E5E3DC;
  border-radius: 8px;
  page-break-inside: avoid;
}}
.math-display {{ max-width: 100%; height: auto; }}
.math-fallback {{ color: #4338CA; background: #EEF2FF; padding: 2px 6px; border-radius: 4px; }}
.task-item {{ list-style: none; margin-left: -1.2em; }}
@media print {{
  body {{ background: #FFFFFF; }}
  .no-print {{ display: none !important; }}
  .page {{ max-width: none; margin: 0; padding: 0; border: none; border-radius: 0; }}
}}
</style>
</head>
<body>
"#
    )?;

    if auto_print {
        write!(
            w,
            r#"<div class="print-bar no-print">
  <span>Velo-MD 打印预览 — {safe_title}</span>
  <button class="print-btn" onclick="window.print()">立即打印 / 另存为 PDF</button>
</div>
"#
        )?;
    }

    w.write_all(b"<article class=\"page\">\n")?;

    let mut formula_memo: HashMap<(String, bool), Option<(String, f32, f32)>> = HashMap::new();
    let mut rendered_unique = 0usize;

    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_TABLES);

    for ix in 0..doc.block_count() {
        let block_text = doc.block_text(ix);
        if doc.hard_splits.get(ix).copied().unwrap_or(false) {
            write!(w, "<pre><code>{}</code></pre>\n", escape_html(block_text.trim()))?;
            continue;
        }
        render_markdown_block_to_html(
            &block_text,
            opts,
            &mut formula_memo,
            &mut rendered_unique,
            &mut w,
        )?;
    }

    w.write_all(b"</article>\n")?;
    if auto_print {
        w.write_all(
            b"<script>window.addEventListener('load',function(){setTimeout(function(){window.print();},160);});</script>\n",
        )?;
    }
    w.write_all(b"</body>\n</html>\n")?;
    w.flush()
}

fn render_markdown_block_to_html<W: Write>(
    src: &str,
    opts: Options,
    formula_memo: &mut HashMap<(String, bool), Option<(String, f32, f32)>>,
    rendered_unique: &mut usize,
    w: &mut W,
) -> io::Result<()> {
    let normalized = crate::markdown::normalize_markdown_images_for_cmark(src);
    let mut stack: Vec<Tag<'_>> = Vec::new();
    let mut in_head = false;
    let mut img_alt: Option<(String, String)> = None;

    for ev in Parser::new_ext(&normalized, opts) {
        match ev {
            Event::Start(tag) => {
                match &tag {
                    Tag::Heading { level, .. } => {
                        let n = heading_num(*level);
                        write!(w, "<h{n}>")?;
                    }
                    Tag::Paragraph => w.write_all(b"<p>")?,
                    Tag::BlockQuote(_) => w.write_all(b"<blockquote>")?,
                    Tag::CodeBlock(kind) => {
                        let lang = match kind {
                            CodeBlockKind::Fenced(l) => escape_html(l),
                            CodeBlockKind::Indented => String::new(),
                        };
                        if lang.is_empty() {
                            w.write_all(b"<pre><code>")?;
                        } else {
                            write!(w, "<pre><code class=\"language-{lang}\">")?;
                        }
                    }
                    Tag::List(Some(start)) => {
                        if *start == 1 {
                            w.write_all(b"<ol>")?;
                        } else {
                            write!(w, "<ol start=\"{start}\">")?;
                        }
                    }
                    Tag::List(None) => w.write_all(b"<ul>")?,
                    Tag::Item => w.write_all(b"<li>")?,
                    Tag::Strong => w.write_all(b"<strong>")?,
                    Tag::Emphasis => w.write_all(b"<em>")?,
                    Tag::Strikethrough => w.write_all(b"<del>")?,
                    Tag::Link { dest_url, .. } => {
                        write!(w, "<a href=\"{}\">", escape_html(dest_url))?;
                    }
                    Tag::Image { dest_url, .. } => {
                        img_alt = Some((dest_url.to_string(), String::new()));
                    }
                    Tag::Table(_) => w.write_all(b"<table>")?,
                    Tag::TableHead => {
                        in_head = true;
                        w.write_all(b"<thead><tr>")?;
                    }
                    Tag::TableRow => w.write_all(b"<tr>")?,
                    Tag::TableCell => {
                        w.write_all(if in_head { b"<th>" } else { b"<td>" })?;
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
                    Tag::Heading { level, .. } => {
                        let n = heading_num(level);
                        write!(w, "</h{n}>\n")?;
                    }
                    Tag::Paragraph => w.write_all(b"</p>\n")?,
                    Tag::BlockQuote(_) => w.write_all(b"</blockquote>\n")?,
                    Tag::CodeBlock(_) => w.write_all(b"</code></pre>\n")?,
                    Tag::List(Some(_)) => w.write_all(b"</ol>\n")?,
                    Tag::List(None) => w.write_all(b"</ul>\n")?,
                    Tag::Item => w.write_all(b"</li>\n")?,
                    Tag::Strong => w.write_all(b"</strong>")?,
                    Tag::Emphasis => w.write_all(b"</em>")?,
                    Tag::Strikethrough => w.write_all(b"</del>")?,
                    Tag::Link { .. } => w.write_all(b"</a>")?,
                    Tag::Image { .. } => {
                        if let Some((url, alt)) = img_alt.take() {
                            let b = url.as_bytes();
                            let html_url = if b.len() >= 3
                                && b[0].is_ascii_alphabetic()
                                && b[1] == b':'
                                && (b[2] == b'\\' || b[2] == b'/')
                            {
                                format!("file:///{}", url.replace('\\', "/"))
                            } else {
                                url
                            };
                            write!(
                                w,
                                "<img src=\"{}\" alt=\"{}\" />",
                                escape_html(&html_url),
                                escape_html(&alt)
                            )?;
                        }
                    }
                    Tag::Table(_) => w.write_all(b"</tbody></table>\n")?,
                    Tag::TableHead => {
                        in_head = false;
                        w.write_all(b"</tr></thead><tbody>\n")?;
                    }
                    Tag::TableRow => w.write_all(b"</tr>\n")?,
                    Tag::TableCell => {
                        w.write_all(if in_head { b"</th>" } else { b"</td>" })?;
                    }
                    _ => {}
                }
            }
            Event::Text(s) => {
                if let Some((_, alt)) = img_alt.as_mut() {
                    alt.push_str(&s);
                } else {
                    w.write_all(escape_html(&s).as_bytes())?;
                }
            }
            Event::Code(s) => {
                write!(w, "<code>{}</code>", escape_html(&s))?;
            }
            Event::TaskListMarker(checked) => {
                if checked {
                    w.write_all(b"<input type=\"checkbox\" checked disabled /> ")?;
                } else {
                    w.write_all(b"<input type=\"checkbox\" disabled /> ")?;
                }
            }
            Event::InlineMath(latex) => {
                write_html_formula(&latex, false, formula_memo, rendered_unique, w)?;
            }
            Event::DisplayMath(latex) => {
                w.write_all(b"<div class=\"math-display-wrap\">")?;
                write_html_formula(&latex, true, formula_memo, rendered_unique, w)?;
                w.write_all(b"</div>\n")?;
            }
            Event::Rule => w.write_all(b"<hr />\n")?,
            Event::SoftBreak => w.write_all(b"\n")?,
            Event::HardBreak => w.write_all(b"<br />\n")?,
            _ => {}
        }
    }
    Ok(())
}

fn write_html_formula<W: Write>(
    latex: &str,
    display: bool,
    memo: &mut HashMap<(String, bool), Option<(String, f32, f32)>>,
    rendered_unique: &mut usize,
    w: &mut W,
) -> io::Result<()> {
    let key = (latex.to_owned(), display);
    if !memo.contains_key(&key) {
        let entry = if *rendered_unique < MAX_EXPORT_UNIQUE_FORMULAS {
            *rendered_unique += 1;
            crate::typst_engine::render_formula(latex, display, 2.0, false)
                .ok()
                .and_then(|f| {
                    let b64 = encode_bgra_premul_to_png_base64(f.width, f.height, &f.bgra)?;
                    // scale = 2.0 -> typst_render uses 4.0 px/pt -> logical px = width / 4.0 * 1.18
                    let scale = if display { 1.24 } else { 1.12 };
                    let lw = (f.width as f32 / 4.0) * scale;
                    let lh = (f.height as f32 / 4.0) * scale;
                    Some((b64, lw.max(8.0), lh.max(10.0)))
                })
        } else {
            None
        };
        memo.insert(key.clone(), entry);
    }

    if let Some(Some((b64, lw, lh))) = memo.get(&key) {
        let cls = if display { "math-display" } else { "math-inline" };
        write!(
            w,
            "<img class=\"{cls}\" src=\"data:image/png;base64,{b64}\" style=\"width:{lw:.1}px;height:{lh:.1}px\" alt=\"{}\" />",
            escape_html(latex)
        )
    } else if display {
        write!(w, "<code class=\"math-fallback\">$${}$$</code>", escape_html(latex))
    } else {
        write!(w, "<code class=\"math-fallback\">${}$</code>", escape_html(latex))
    }
}

/// 导出为 Typst 源码（`.typ`），自动将 LaTeX 数学公式经 MiTeX 转译为 Typst 数学语法。
pub fn export_typst(doc: &Document, out_path: &Path) -> io::Result<()> {
    let file = File::create(out_path)?;
    let mut w = BufWriter::new(file);

    w.write_all(
        b"// Exported by Velo-MD\n#set page(paper: \"a4\", margin: 20mm)\n#set text(size: 11pt)\n#let textmath(it) = text(it)\n\n",
    )?;

    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_TABLES);

    for ix in 0..doc.block_count() {
        let src = doc.block_text(ix);
        let mut stack: Vec<Tag<'_>> = Vec::new();
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                Event::Start(tag) => {
                    match &tag {
                        Tag::Heading { level, .. } => {
                            let eqs = "=".repeat(heading_num(*level) as usize);
                            write!(w, "{eqs} ")?;
                        }
                        Tag::Strong => w.write_all(b"*")?,
                        Tag::Emphasis => w.write_all(b"_")?,
                        Tag::Strikethrough => w.write_all(b"#strike[")?,
                        Tag::CodeBlock(kind) => {
                            let lang = match kind {
                                CodeBlockKind::Fenced(l) => l.as_ref(),
                                CodeBlockKind::Indented => "",
                            };
                            write!(w, "```{lang}\n")?;
                        }
                        Tag::Item => w.write_all(b"- ")?,
                        Tag::BlockQuote(_) => w.write_all(b"#quote[\n")?,
                        _ => {}
                    }
                    stack.push(tag);
                }
                Event::End(_) => {
                    let Some(ended) = stack.pop() else {
                        continue;
                    };
                    match ended {
                        Tag::Heading { .. } | Tag::Paragraph => w.write_all(b"\n\n")?,
                        Tag::Strong => w.write_all(b"*")?,
                        Tag::Emphasis => w.write_all(b"_")?,
                        Tag::Strikethrough => w.write_all(b"]")?,
                        Tag::CodeBlock(_) => w.write_all(b"```\n\n")?,
                        Tag::Item => w.write_all(b"\n")?,
                        Tag::List(_) => w.write_all(b"\n")?,
                        Tag::BlockQuote(_) => w.write_all(b"]\n\n")?,
                        _ => {}
                    }
                }
                Event::Text(s) => {
                    let in_code = stack.iter().any(|t| matches!(t, Tag::CodeBlock(_)));
                    if in_code {
                        w.write_all(s.as_bytes())?;
                    } else {
                        w.write_all(escape_typst_text(&s).as_bytes())?;
                    }
                }
                Event::Code(s) => write!(w, "`{s}`")?,
                Event::InlineMath(latex) => {
                    let converted = mitex::convert_math(&latex, None).unwrap_or_else(|_| latex.to_string());
                    write!(w, "${}$", converted.trim())?;
                }
                Event::DisplayMath(latex) => {
                    let converted = mitex::convert_math(&latex, None).unwrap_or_else(|_| latex.to_string());
                    write!(w, "\n$ {} $\n\n", converted.trim())?;
                }
                Event::Rule => w.write_all(b"#line(length: 100%)\n\n")?,
                Event::SoftBreak | Event::HardBreak => w.write_all(b"\n")?,
                _ => {}
            }
        }
    }
    w.flush()
}

/// 导出为去除 Markdown 控制符的纯文本（`.txt`）。
pub fn export_plain_text(doc: &Document, out_path: &Path) -> io::Result<()> {
    let file = File::create(out_path)?;
    let mut w = BufWriter::new(file);

    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_MATH);
    opts.insert(Options::ENABLE_STRIKETHROUGH);
    opts.insert(Options::ENABLE_TASKLISTS);
    opts.insert(Options::ENABLE_TABLES);

    for ix in 0..doc.block_count() {
        let src = doc.block_text(ix);
        let mut stack: Vec<Tag<'_>> = Vec::new();
        for ev in Parser::new_ext(&src, opts) {
            match ev {
                Event::Start(tag) => {
                    if matches!(tag, Tag::Item) {
                        w.write_all(b"- ")?;
                    }
                    stack.push(tag);
                }
                Event::End(_) => {
                    if let Some(ended) = stack.pop() {
                        match ended {
                            Tag::Heading { .. } | Tag::Paragraph | Tag::CodeBlock(_) => {
                                w.write_all(b"\n\n")?;
                            }
                            Tag::Item | Tag::TableRow => w.write_all(b"\n")?,
                            Tag::TableCell => w.write_all(b"\t")?,
                            _ => {}
                        }
                    }
                }
                Event::Text(s) | Event::Code(s) => w.write_all(s.as_bytes())?,
                Event::InlineMath(s) | Event::DisplayMath(s) => w.write_all(s.as_bytes())?,
                Event::TaskListMarker(done) => {
                    w.write_all(if done { b"[x] " } else { b"[ ] " })?;
                }
                Event::Rule => w.write_all(b"----------------------------------------\n\n")?,
                Event::SoftBreak | Event::HardBreak => w.write_all(b"\n")?,
                _ => {}
            }
        }
    }
    w.flush()
}

/// 调起系统默认浏览器打开打印预览页（Windows 下禁用控制台闪烁）。
pub fn launch_in_system_browser(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::process::Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open").arg(path).spawn()?;
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open").arg(path).spawn()?;
        Ok(())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前操作系统不支持调起系统浏览器打印",
        ))
    }
}

fn heading_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_typst_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '#' | '$' | '*' | '_' | '@' | '<' | '>' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_encoder_produces_valid_signature_and_chunks() {
        // 2x2 BGRA8 测试图（纯红 B=0,G=0,R=255,A=255 + 半透明像素）
        let bgra = vec![
            0, 0, 255, 255, // red
            255, 0, 0, 255, // blue
            0, 128, 0, 128, // semi-transparent green
            0, 0, 0, 0, // transparent
        ];
        let png = encode_bgra_premul_to_png(2, 2, &bgra).expect("png bytes");
        assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), 2);
        assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), 2);
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.ends_with(b"\x00\x00\x00\x00IEND\xaeB`\x82"));

        let b64 = base64_encode(&png);
        assert!(b64.starts_with("iVBORw0KGgo"));
    }

    #[test]
    fn csv_import_builds_gfm_table() {
        let md = csv_to_markdown("scores", "姓名,分数,备注\n张三,98,\"A|优\"\n李四,92,良好", ',');
        assert!(md.contains("# scores"));
        assert!(md.contains("| 姓名 | 分数 | 备注 |"));
        assert!(md.contains("| --- | --- | --- |"));
        assert!(md.contains("| 张三 | 98 | A\\|优 |"));
    }

    #[test]
    fn html_import_preserves_headings_links_and_bold() {
        let html = "<html><head><style>body{}</style></head><body><h1>标题</h1><p>你好 <strong>世界</strong> 与 <a href=\"https://example.com\">链接</a></p></body></html>";
        let md = html_to_markdown("doc", html);
        assert!(md.contains("# 标题"));
        assert!(md.contains("**世界**"));
        assert!(md.contains("[链接](https://example.com)"));
        assert!(!md.contains("body{}"));
    }

    #[test]
    fn export_html_and_plain_text_roundtrip() {
        let doc = Document::from_bytes("# 导出标题\n\n正文含 **加粗** 与行内公式 $x^2 + 1$。\n\n".as_bytes());
        let dir = std::env::temp_dir();
        let html_path = dir.join("velo_md_unit_test_export.html");
        let txt_path = dir.join("velo_md_unit_test_export.txt");

        export_html(&doc, &html_path, "导出测试", false).expect("export html");
        export_plain_text(&doc, &txt_path).expect("export txt");

        let html = fs::read_to_string(&html_path).expect("read html");
        assert!(html.contains("<h1>导出标题</h1>"));
        assert!(html.contains("<strong>加粗</strong>"));
        assert!(html.contains("data:image/png;base64,iVBORw0KGgo"));

        let txt = fs::read_to_string(&txt_path).expect("read txt");
        assert!(txt.contains("导出标题"));
        assert!(txt.contains("加粗"));
        assert!(!txt.contains("**"));

        let _ = fs::remove_file(&html_path);
        let _ = fs::remove_file(&txt_path);
    }
}
