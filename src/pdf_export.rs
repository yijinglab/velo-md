//! 出版级原生矢量 PDF 导出管线（Markdown + MiTeX/LaTeX 公式 + Mermaid 矢量图 -> Typst 0.13 -> `typst-pdf`）。
//!
//! 架构优势：
//! - 复用 `typst_engine` 全局 `OnceLock` 内置字体单例（零系统字体扫描、零外部 CLI 依赖）；
//! - 标题自动生成层次化 PDF 目录书签（`/Outlines`）；
//! - 数学公式与 Mermaid 图表以纯矢量路径与字形轮廓直出 PDF，无限放大不锯齿且支持全文选中复制；
//! - 单个残缺公式自动降级为代码样式，绝不中断整篇文档导出；
//! - 采用 `.tmp` -> `sync_all` -> `rename` 原子落盘，防半截文件损坏。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use crate::document::Document;
use crate::image_engine::{self, ImageSource};
use crate::markdown::{self, AlertKind, InlineItem, ListMarker, RichNode, SpanStyle};
use crate::mermaid;
use crate::typst_engine;

/// 单篇 PDF 最多内嵌本地图片总字节上限（24 MiB），防超大文档耗尽内存。
const MAX_PDF_EMBED_IMAGE_BYTES: usize = 24 * 1024 * 1024;
/// 单张内嵌本地图片最大字节数（6 MiB）。
const MAX_SINGLE_EMBED_BYTES: u64 = 6 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PdfExportStats {
    pub pages: usize,
    pub bytes: usize,
    pub embedded_images: usize,
    pub elapsed_ms: f64,
}

/// 将 `Document` 导出为出版级原生矢量 PDF。
pub fn export_pdf(
    doc: &Document,
    out_path: &Path,
    title: &str,
) -> Result<PdfExportStats, String> {
    let t0 = Instant::now();
    let (typst_source, assets) = markdown_to_typst_document(doc, title);
    let embedded_images = assets.len();

    let paged = typst_engine::compile_typst_with_assets(&typst_source, &assets)?;
    let pages = paged.pages.len();
    let pdf_bytes = typst_pdf::pdf(&paged, &typst_pdf::PdfOptions::default()).map_err(|errs| {
        if errs.is_empty() {
            "PDF 编码失败（无诊断信息）".to_owned()
        } else {
            errs.iter()
                .map(|d| d.message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        }
    })?;

    write_atomic(out_path, &pdf_bytes)?;
    Ok(PdfExportStats {
        pages,
        bytes: pdf_bytes.len(),
        embedded_images,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// 将整篇 Markdown 文档转为完整可编译的 Typst 0.13 排版源码，并收集可内嵌的本地图片字节。
pub fn markdown_to_typst_document(
    doc: &Document,
    title: &str,
) -> (String, HashMap<String, Vec<u8>>) {
    let mut out = String::with_capacity((doc.byte_len() * 2).clamp(4096, 2 * 1024 * 1024));
    let mut assets: HashMap<String, Vec<u8>> = HashMap::new();
    let mut total_embed_bytes = 0usize;
    let doc_path = doc.path();

    let safe_title = escape_typst_string(title);
    out.push_str(&format!(
        "#set document(title: \"{safe_title}\", author: \"Velo-MD\")\n\
         #set page(\n  paper: \"a4\",\n  margin: (x: 20mm, y: 21mm),\n  numbering: \"1 / 1\",\n  footer: context align(right, text(size: 8.5pt, fill: luma(125))[#counter(page).display(\"1 / 1\", both: true)])\n)\n\
         #set text(size: 10.5pt, fill: rgb(\"#1C1E21\"))\n\
         #set par(leading: 0.72em, justify: false)\n\
         #set heading(outlined: true)\n\
         #show heading.where(level: 1): it => block(above: 1.35em, below: 0.65em)[\n  #set text(size: 18pt, weight: \"bold\", fill: rgb(\"#111827\"))\n  #it\n  #v(-4pt)\n  #line(length: 100%, stroke: 0.6pt + rgb(\"#E5E7EB\"))\n]\n\
         #show heading.where(level: 2): it => block(above: 1.2em, below: 0.55em)[\n  #set text(size: 14pt, weight: \"bold\", fill: rgb(\"#1F2937\"))\n  #it\n]\n\
         #show heading.where(level: 3): it => block(above: 1.0em, below: 0.45em)[\n  #set text(size: 12pt, weight: \"semibold\", fill: rgb(\"#374151\"))\n  #it\n]\n\
         #import \"/mitex_scope.typ\": *\n\n"
    ));

    for ix in 0..doc.block_count() {
        let block_text = doc.block_text(ix);
        if block_text.trim().is_empty() {
            continue;
        }
        let is_code_chunk = doc.code_chunks.get(ix).copied().unwrap_or(false);
        let is_hard = doc.hard_splits.get(ix).copied().unwrap_or(false)
            && !is_code_chunk
            && markdown::is_unbroken_hard_chunk(block_text.as_bytes());
        if is_hard {
            push_raw_code_block(&mut out, "", block_text.trim());
            continue;
        }

        let parsed = markdown::parse_rich_block(&block_text);
        for node in &parsed.nodes {
            emit_node(
                &mut out,
                node,
                doc_path,
                &mut assets,
                &mut total_embed_bytes,
            );
        }
    }

    (out, assets)
}

fn emit_node(
    out: &mut String,
    node: &RichNode,
    doc_path: Option<&Path>,
    assets: &mut HashMap<String, Vec<u8>>,
    total_embed_bytes: &mut usize,
) {
    match node {
        RichNode::Frontmatter { entries } => {
            if entries.is_empty() {
                return;
            }
            out.push_str(
                "#block(width: 100%, inset: 9pt, radius: 5pt, fill: rgb(\"#F8FAFC\"), stroke: 0.7pt + rgb(\"#E2E8F0\"))[\n",
            );
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str("  #h(10pt) ");
                }
                out.push_str(&format!(
                    "#text(size: 8.5pt, weight: \"bold\", fill: rgb(\"#4F46E5\"))[{}]: #text(size: 8.5pt, fill: rgb(\"#334155\"))[{}]",
                    escape_typst_markup(k),
                    escape_typst_markup(v)
                ));
            }
            out.push_str("\n]\n\n");
        }
        RichNode::Heading { level, content } => {
            let eqs = "=".repeat((*level as usize).clamp(1, 6));
            out.push_str(&eqs);
            out.push(' ');
            emit_inline_items(out, content);
            out.push_str("\n\n");
        }
        RichNode::Paragraph { content } => {
            emit_inline_items(out, content);
            out.push_str("\n\n");
        }
        RichNode::Quote { lines } => {
            out.push_str(
                "#block(width: 100%, inset: (left: 10pt, y: 6pt, right: 8pt), fill: rgb(\"#F8F7F4\"), stroke: (left: 2.5pt + rgb(\"#4F46E5\")))[\n",
            );
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    out.push_str(" \\\n");
                }
                emit_inline_items(out, line);
            }
            out.push_str("\n]\n\n");
        }
        RichNode::Alert { kind, lines } => {
            let (accent, bg) = match kind {
                AlertKind::Note => ("#4F46E5", "#EEF2FF"),
                AlertKind::Tip => ("#059669", "#ECFDF5"),
                AlertKind::Important => ("#7C3AED", "#F5F3FF"),
                AlertKind::Warning => ("#D97706", "#FFFBEB"),
                AlertKind::Caution => ("#DC2626", "#FEF2F2"),
            };
            out.push_str(&format!(
                "#block(width: 100%, inset: 9pt, radius: 5pt, fill: rgb(\"{bg}\"), stroke: (left: 3pt + rgb(\"{accent}\"), rest: 0.5pt + rgb(\"#E5E7EB\")))[\n\
                 #text(size: 9pt, weight: \"bold\", fill: rgb(\"{accent}\"))[{}] \\\n",
                escape_typst_markup(kind.label())
            ));
            for (i, line) in lines.iter().enumerate() {
                if i > 0 {
                    out.push_str(" \\\n");
                }
                emit_inline_items(out, line);
            }
            out.push_str("\n]\n\n");
        }
        RichNode::Details {
            summary,
            body_lines,
        } => {
            out.push_str(&format!(
                "#block(width: 100%, inset: 9pt, radius: 5pt, fill: rgb(\"#F9FAFB\"), stroke: 0.7pt + rgb(\"#E5E7EB\"))[\n\
                 #text(weight: \"semibold\", fill: rgb(\"#111827\"))[▸ {}] \\\n",
                escape_typst_markup(summary)
            ));
            for (i, line) in body_lines.iter().enumerate() {
                if i > 0 {
                    out.push_str(" \\\n");
                }
                out.push_str(&escape_typst_markup(line));
            }
            out.push_str("\n]\n\n");
        }
        RichNode::FootnoteDef { label, content } => {
            out.push_str(&format!(
                "#block(width: 100%, inset: (y: 3pt))[#text(size: 9pt, weight: \"semibold\", fill: rgb(\"#4F46E5\"))[\\[^{}\\]] #h(4pt) #text(size: 9pt, fill: rgb(\"#4B5563\"))[",
                escape_typst_markup(label)
            ));
            emit_inline_items(out, content);
            out.push_str("]]\n\n");
        }
        RichNode::List { items } => {
            for item in items {
                let indent = "  ".repeat(item.depth as usize);
                match item.marker {
                    ListMarker::Bullet(_) => {
                        out.push_str(&indent);
                        out.push_str("- ");
                    }
                    ListMarker::Ordered(_) => {
                        out.push_str(&indent);
                        out.push_str("+ ");
                    }
                    ListMarker::Task { checked, .. } => {
                        out.push_str(&indent);
                        out.push_str(if checked { "- [x] " } else { "- [ ] " });
                    }
                }
                emit_inline_items(out, &item.content);
                out.push('\n');
            }
            out.push('\n');
        }
        RichNode::CodeBlock { lang, code } => {
            push_raw_code_block(out, lang, code);
        }
        RichNode::DisplayMath { latex } => {
            let trimmed = latex.trim();
            if trimmed.is_empty() {
                return;
            }
            match typst_engine::convert_latex_for_export(trimmed, true) {
                Ok(typst_math) => {
                    // 校验单条公式在 Typst 中可编译，若失败则降级原样代码展示以保证整份 PDF 零中断。
                    let probe = format!(
                        "#set page(width: auto, height: auto)\n#import \"/mitex_scope.typ\": *\n$ {} $",
                        typst_math.trim()
                    );
                    if typst_engine::compile_typst_document(&probe).is_ok() {
                        out.push_str(&format!(
                            "#align(center)[$ {} $]\n\n",
                            typst_math.trim()
                        ));
                    } else {
                        push_raw_code_block(out, "tex", trimmed);
                    }
                }
                Err(_) => {
                    push_raw_code_block(out, "tex", trimmed);
                }
            }
        }
        RichNode::Mermaid { code } => {
            match mermaid::mermaid_to_typst_box(code, false) {
                Ok(box_src) => {
                    out.push_str(&format!(
                        "#align(center)[#block(inset: 6pt, radius: 5pt, stroke: 0.6pt + rgb(\"#E5E7EB\"))[{box_src}]]\n\n"
                    ));
                }
                Err(_) => {
                    push_raw_code_block(out, "mermaid", code);
                }
            }
        }
        RichNode::Image { alt, src, .. } => {
            if let Some(vpath) = try_embed_image(src, doc_path, assets, total_embed_bytes) {
                out.push_str(&format!(
                    "#align(center)[#image(\"{vpath}\", width: 82%)]\n"
                ));
                if !alt.trim().is_empty() {
                    out.push_str(&format!(
                        "#align(center)[#text(size: 8.5pt, fill: luma(110))[{}]]\n",
                        escape_typst_markup(alt.trim())
                    ));
                }
                out.push('\n');
            } else {
                let caption = if alt.trim().is_empty() { src.as_str() } else { alt.trim() };
                out.push_str(&format!(
                    "#block(width: 100%, inset: 7pt, radius: 4pt, fill: rgb(\"#F3F4F6\"), stroke: 0.5pt + rgb(\"#D1D5DB\"))[#text(size: 9pt, fill: rgb(\"#4B5563\"))[\\[Image: {}\\]]]\n\n",
                    escape_typst_markup(caption)
                ));
            }
        }
        RichNode::Table { headers, rows } => {
            let col_count = headers
                .len()
                .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                .max(1);
            out.push_str(&format!(
                "#table(\n  columns: {col_count},\n  inset: 6pt,\n  stroke: 0.5pt + rgb(\"#D5D2C8\"),\n  fill: (_, y) => if y == 0 {{ rgb(\"#EFECE4\") }} else if calc.odd(y) {{ rgb(\"#FAF9F6\") }} else {{ white }},\n"
            ));
            if !headers.is_empty() {
                for ci in 0..col_count {
                    out.push_str("  [#strong[");
                    if let Some(cell) = headers.get(ci) {
                        emit_inline_items(out, cell);
                    }
                    out.push_str("]],\n");
                }
            }
            for row in rows {
                for ci in 0..col_count {
                    out.push_str("  [");
                    if let Some(cell) = row.get(ci) {
                        emit_inline_items(out, cell);
                    }
                    out.push_str("],\n");
                }
            }
            out.push_str(")\n\n");
        }
        RichNode::Rule => {
            out.push_str("#line(length: 100%, stroke: 0.6pt + rgb(\"#D5D2C8\"))\n\n");
        }
    }
}

fn emit_inline_items(out: &mut String, items: &[InlineItem]) {
    for item in items {
        match item {
            InlineItem::Text { text, style } => {
                if text.is_empty() {
                    continue;
                }
                match style {
                    SpanStyle::Bold => {
                        out.push_str("#strong[");
                        out.push_str(&escape_typst_markup(text));
                        out.push(']');
                    }
                    SpanStyle::Italic => {
                        out.push_str("#emph[");
                        out.push_str(&escape_typst_markup(text));
                        out.push(']');
                    }
                    SpanStyle::BoldItalic => {
                        out.push_str("#strong[#emph[");
                        out.push_str(&escape_typst_markup(text));
                        out.push_str("]]");
                    }
                    SpanStyle::Strike => {
                        out.push_str("#strike[");
                        out.push_str(&escape_typst_markup(text));
                        out.push(']');
                    }
                    SpanStyle::Code | SpanStyle::CodeBlock => {
                        out.push_str("#raw(\"");
                        out.push_str(&escape_typst_string(text));
                        out.push_str("\")");
                    }
                    SpanStyle::Link => {
                        out.push_str("#text(fill: rgb(\"#4F46E5\"))[#underline[");
                        out.push_str(&escape_typst_markup(text));
                        out.push_str("]]");
                    }
                    SpanStyle::Superscript => {
                        out.push_str("#super[");
                        out.push_str(&escape_typst_markup(text));
                        out.push(']');
                    }
                    SpanStyle::Subscript => {
                        out.push_str("#sub[");
                        out.push_str(&escape_typst_markup(text));
                        out.push(']');
                    }
                    SpanStyle::FootnoteRef => {
                        out.push_str("#super[#text(size: 8pt, fill: rgb(\"#4F46E5\"))[");
                        out.push_str(&escape_typst_markup(text));
                        out.push_str("]]");
                    }
                    _ => {
                        out.push_str(&escape_typst_markup(text));
                    }
                }
            }
            InlineItem::Math { latex, display } => {
                let trimmed = latex.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(typst_math) = typst_engine::convert_latex_for_export(trimmed, *display) {
                    let probe = format!(
                        "#set page(width: auto, height: auto)\n#import \"/mitex_scope.typ\": *\n${}$",
                        typst_math.trim()
                    );
                    if typst_engine::compile_typst_document(&probe).is_ok() {
                        out.push('$');
                        out.push_str(typst_math.trim());
                        out.push('$');
                        continue;
                    }
                }
                out.push_str("#raw(\"");
                out.push_str(&escape_typst_string(trimmed));
                out.push_str("\")");
            }
            InlineItem::Image { alt, src, .. } => {
                let label = if alt.trim().is_empty() { src.as_str() } else { alt.trim() };
                out.push_str(&format!("[{}]", escape_typst_markup(label)));
            }
        }
    }
}

fn push_raw_code_block(out: &mut String, lang: &str, code: &str) {
    let escaped_code = escape_typst_string(code);
    let clean_lang = lang
        .split_whitespace()
        .next()
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '#'))
        .collect::<String>();
    out.push_str(
        "#block(width: 100%, inset: 9pt, radius: 5pt, fill: rgb(\"#F4F3EE\"), stroke: 0.6pt + rgb(\"#E3E1DA\"))[\n",
    );
    if clean_lang.is_empty() {
        out.push_str(&format!("  #raw(\"{escaped_code}\", block: true)\n"));
    } else {
        out.push_str(&format!(
            "  #raw(\"{escaped_code}\", block: true, lang: \"{clean_lang}\")\n"
        ));
    }
    out.push_str("]\n\n");
}

fn try_embed_image(
    raw_src: &str,
    doc_path: Option<&Path>,
    assets: &mut HashMap<String, Vec<u8>>,
    total_bytes: &mut usize,
) -> Option<String> {
    if *total_bytes >= MAX_PDF_EMBED_IMAGE_BYTES {
        return None;
    }
    let resolved = image_engine::resolve_image_source(raw_src, doc_path, None);
    let (bytes, ext) = match resolved {
        ImageSource::LocalFile(p) => {
            let meta = fs::metadata(&p).ok()?;
            if meta.len() == 0 || meta.len() > MAX_SINGLE_EMBED_BYTES {
                return None;
            }
            let data = fs::read(&p).ok()?;
            let ext = detect_typst_image_ext(&data)?;
            (data, ext)
        }
        ImageSource::DataUri(data) => {
            if data.is_empty() || data.len() as u64 > MAX_SINGLE_EMBED_BYTES {
                return None;
            }
            let ext = detect_typst_image_ext(&data)?;
            (data, ext)
        }
        ImageSource::RemoteUrl(_) => return None,
    };
    if *total_bytes + bytes.len() > MAX_PDF_EMBED_IMAGE_BYTES {
        return None;
    }
    *total_bytes += bytes.len();
    let idx = assets.len();
    let vpath = format!("/assets/img_{idx}.{ext}");
    assets.insert(vpath.clone(), bytes);
    Some(vpath)
}

fn detect_typst_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        Some("png")
    } else if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("jpg")
    } else if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        Some("gif")
    } else {
        None
    }
}

fn escape_typst_markup(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '#' | '$' | '*' | '_' | '@' | '<' | '>' | '\\' | '[' | ']' | '`' | '~' | '/' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn escape_typst_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\r' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn write_atomic(out_path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = out_path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent).map_err(|e| format!("无法创建目标目录: {e}"))?;
    }
    let tmp_name = format!(
        ".{}.velo-pdf-{}.tmp",
        out_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("export.pdf"),
        std::process::id()
    );
    let tmp_path = parent.join(tmp_name);
    {
        let mut f = File::create(&tmp_path).map_err(|e| format!("创建临时 PDF 失败: {e}"))?;
        f.write_all(bytes)
            .map_err(|e| format!("写入 PDF 字节失败: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("落盘同步 PDF 失败: {e}"))?;
    }
    fs::rename(&tmp_path, out_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("原子替换 PDF 文件失败: {e}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_pdf_renders_rich_markdown_math_mermaid_alerts_and_tables() {
        let md = "\
---\n\
title: Velo-MD Vector PDF Spec\n\
author: yijinglab\n\
---\n\n\
# Velo-MD Native Vector PDF\n\n\
Body text with **bold**, *italic*, `inline_code`, H<sub>2</sub>O, x^2^, footnote[^1], and inline math $E = mc^2$.\n\n\
> [!TIP]\n\
> Powered directly by Typst 0.13 + MiTeX 0.2.\n\n\
$$\n\
\\sum_{n=1}^{\\infty} \\frac{1}{n^2} = \\frac{\\pi^2}{6}\n\
$$\n\n\
| Engine | Vector | Speed |\n\
| :--- | :---: | ---: |\n\
| Typst | Yes | 50ms |\n\n\
```mermaid\n\
flowchart LR\n\
  A[Markdown] --> B[Typst 0.13]\n\
  B --> C([Vector PDF])\n\
```\n\n\
```rust\n\
fn main() { println!(\"hello\"); }\n\
```\n\n\
[^1]: Native outline bookmarks enabled.\n";

        let doc = Document::from_bytes(md.as_bytes());
        let pdf_path = std::env::temp_dir().join(format!(
            "velo_md_vector_pdf_test_{}.pdf",
            std::process::id()
        ));
        let stats = export_pdf(&doc, &pdf_path, "Velo-MD Spec").expect("export vector pdf");
        assert!(stats.pages >= 1);
        assert!(stats.bytes > 2000);
        let raw = fs::read(&pdf_path).expect("read exported pdf");
        assert!(raw.starts_with(b"%PDF-"), "output must start with %PDF- magic header");
        let _ = fs::remove_file(&pdf_path);
    }

    #[test]
    fn export_pdf_degrades_malformed_latex_without_failing_document() {
        let md = "# Fault Tolerance\n\nBroken formula:\n\n$$\n\\frac{1}{\n$$\n\nStill exports cleanly.\n";
        let doc = Document::from_bytes(md.as_bytes());
        let pdf_path = std::env::temp_dir().join(format!(
            "velo_md_pdf_malformed_{}.pdf",
            std::process::id()
        ));
        let stats = export_pdf(&doc, &pdf_path, "Fault Test").expect("malformed math must not fail pdf");
        assert!(stats.pages >= 1);
        let raw = fs::read(&pdf_path).expect("read pdf");
        assert!(raw.starts_with(b"%PDF-"));
        let _ = fs::remove_file(&pdf_path);
    }
}
