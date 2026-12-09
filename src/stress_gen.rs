//! 50MB 极限压力测试文档生成器。
//!
//! 产物构成（对应 `PLAN.md` 铁证 1 的测试载荷）：
//! - 500,000 个段落，每段精确 92 字节（中英混排 + 周期性 Emoji），段落间空行分隔；
//! - 每 100 段插入 1 个含矩阵 / 求和 / 积分的复杂 LaTeX 公式，共 5,000 个；
//! - 结尾追加 1 段 5MiB、**完全没有换行**的 Base64 攻击载荷。
//!
//! 段落长度被刻意做成定长，使总大小可控且可复现，便于 CI 上做稳定的耗时对比。

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::time::Instant;

/// 段落总数。
pub const TARGET_PARAGRAPHS: usize = 500_000;
/// 公式总数。
pub const FORMULA_COUNT: usize = 5_000;
/// 无换行 Base64 载荷字节数（5 MiB）。
pub const BASE64_BYTES: usize = 5 * 1024 * 1024;
/// 单个段落的字节数（含结尾的 `\n\n`）。
pub const PARA_BYTES: usize = 92;

/// 公式插入间隔：每 100 段一个。
pub const FORMULA_EVERY: usize = TARGET_PARAGRAPHS / FORMULA_COUNT;

const B64_ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

#[derive(Debug, Clone, Copy)]
pub struct GenStats {
    pub bytes: u64,
    pub paragraphs: usize,
    pub formulas: usize,
    pub base64_bytes: usize,
    pub elapsed_ms: f64,
}

impl GenStats {
    pub fn mib(&self) -> f64 {
        self.bytes as f64 / (1024.0 * 1024.0)
    }
}

/// 生成压力测试文档并落盘。
pub fn generate(path: impl AsRef<Path>) -> io::Result<GenStats> {
    let t0 = Instant::now();
    let path = path.as_ref();

    let mut writer = BufWriter::with_capacity(1 << 20, File::create(path)?);
    let mut buf = String::with_capacity(PARA_BYTES * 2);
    let mut formulas = 0usize;

    for i in 0..TARGET_PARAGRAPHS {
        buf.clear();
        push_paragraph(&mut buf, i);
        writer.write_all(buf.as_bytes())?;

        if (i + 1) % FORMULA_EVERY == 0 {
            buf.clear();
            push_formula(&mut buf, formulas);
            writer.write_all(buf.as_bytes())?;
            formulas += 1;
        }
    }

    write_base64_line(&mut writer, BASE64_BYTES)?;
    writer.flush()?;
    drop(writer);

    let bytes = std::fs::metadata(path)?.len();
    Ok(GenStats {
        bytes,
        paragraphs: TARGET_PARAGRAPHS,
        formulas,
        base64_bytes: BASE64_BYTES,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
    })
}

/// 写入一个**定长**段落：正文 + 填充 + `\n\n`，总长恒为 [`PARA_BYTES`]。
fn push_paragraph(out: &mut String, i: usize) {
    let start = out.len();

    out.push_str("第");
    let _ = write!(out, "{i}");
    out.push_str("段 ");
    if i % 7 == 0 {
        out.push('🚀');
        out.push(' ');
    }
    out.push_str("中文压测正文 mixed text ");

    // 用 4 字中文短语填充到接近上限，再用 ASCII 补齐到精确字节数。
    while out.len() - start + 14 <= PARA_BYTES {
        out.push_str("压测内容");
    }
    while out.len() - start + 2 < PARA_BYTES {
        out.push('x');
    }
    out.push_str("\n\n");

    debug_assert_eq!(out.len() - start, PARA_BYTES, "段落必须定长");
}

/// 写入一个块级公式（`$$ ... $$`），带序号以便 5,000 个公式互不相同。
fn push_formula(out: &mut String, n: usize) {
    out.push_str("$$\n\\begin{pmatrix}\na_{11} & \\cdots & a_{1n} \\\\\n");
    out.push_str("\\vdots & \\ddots & \\vdots \\\\\na_{m1} & \\cdots & a_{mn}\n");
    out.push_str("\\end{pmatrix}\n+ ");
    let _ = write!(out, "{n}");
    out.push_str(
        "\\sum_{k=1}^{n} \\int_{0}^{\\infty} \\frac{1}{x^{2}+1}\\,\\mathrm{d}x = \\frac{\\pi}{2}\n$$\n\n",
    );
}

/// 写入一段**不含任何换行**的 Base64 载荷。
fn write_base64_line<W: Write>(writer: &mut W, total: usize) -> io::Result<()> {
    let mut chunk = [0u8; 8192];
    for (i, byte) in chunk.iter_mut().enumerate() {
        *byte = B64_ALPHABET[i % B64_ALPHABET.len()];
    }

    let mut written = 0usize;
    while written < total {
        let n = (total - written).min(chunk.len());
        writer.write_all(&chunk[..n])?;
        written += n;
    }
    writer.write_all(b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::{index_blocks, MAX_BLOCK_BYTES};

    #[test]
    fn paragraph_is_exactly_para_bytes() {
        for i in [0usize, 1, 7, 99, 500_000 - 1] {
            let mut buf = String::new();
            push_paragraph(&mut buf, i);
            assert_eq!(buf.len(), PARA_BYTES, "第 {i} 段长度不符");
            assert!(buf.ends_with("\n\n"));
        }
    }

    #[test]
    fn generated_shape_matches_spec() {
        // 只生成 1,000 段做形状校验，避免单测里真的写 50MB。
        let mut buf = String::new();
        let mut formulas = 0;
        for i in 0..1_000 {
            buf.clear();
            push_paragraph(&mut buf, i);
            if (i + 1) % FORMULA_EVERY == 0 {
                formulas += 1;
                push_formula(&mut buf, formulas);
            }
        }
        assert_eq!(formulas, 10);
        assert!(buf.contains("$$"));
        assert!(buf.contains("\\begin{pmatrix}"));
    }

    /// 5MB 无换行 Base64 进索引后，必须被打成 <= 4096B 的合法块。
    #[test]
    fn base64_payload_is_chunked_within_cap() {
        let mut payload = Vec::new();
        write_base64_line(&mut payload, BASE64_BYTES).unwrap();
        assert_eq!(payload.len(), BASE64_BYTES + 1, "只允许末尾一个换行");

        let blocks = index_blocks(&payload);
        // 5MiB 恰好是 4096 的整数倍，末尾那个孤立的 `\n` 会单独成为 1 字节的末块。
        assert_eq!(blocks.len(), BASE64_BYTES.div_ceil(MAX_BLOCK_BYTES) + 1);
        assert!(blocks.iter().all(|b| b.len() <= MAX_BLOCK_BYTES));
        assert!(blocks[..blocks.len() - 1]
            .iter()
            .all(|b| b.len() == MAX_BLOCK_BYTES && b.hard_split));
        assert_eq!(blocks.last().unwrap().len(), 1);
    }
}
