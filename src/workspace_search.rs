//! 工作区跨文件极速全文搜索、模糊匹配评分器与磁盘变更指纹（`DiskStamp`）。
//!
//! 设计原则：
//! 1. 纯 Rust 零 UI 依赖，可在无头单元测试与后台线程直接运行；
//! 2. 搜索核心使用 `memchr::memmem` + 小工作区单线程 / 大工作区 `std::thread::scope` 并行扫描；
//! 3. 自动跳过 `.git`、`node_modules`、`target` 等目录及 `> 8 MiB` 二进制/超大载荷，永不卡死 UI。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use memchr::memmem;

/// 跨文件扫描的单文件字节上限（8 MiB，跳过 50MB 压测载荷以保毫秒级响应）。
const MAX_SCAN_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 单次搜索最多扫描的文件数。
const MAX_SCAN_FILES: usize = 2_000;
/// 单个文件最多采集的命中条数（防止日志型文件独占全部结果）。
const MAX_HITS_PER_FILE: usize = 24;

/// 磁盘文件元数据指纹，用于低开销检测外部程序（Git / IDE / AI Agent）修改。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl DiskStamp {
    /// 读取文件当前 `(字节长度, 修改时间)` 快照。
    pub fn capture(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    /// 检查磁盘文件是否相对当前指纹发生了变化；若文件被删除则返回 `false`（由保存时处理）。
    pub fn differs_from_disk(&self, path: &Path) -> bool {
        let Some(now) = Self::capture(path) else {
            return false;
        };
        now != *self
    }
}

/// 工作区单条命中记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceMatch {
    pub path: PathBuf,
    pub rel_path: String,
    /// 与 `Document` 空行分块近似对齐的 0-based 块下标，便于点击即跳定位。
    pub block_ix: usize,
    /// 1-based 行号。
    pub line_no: usize,
    /// 裁剪后的单行上下文片段（UTF-8 安全）。
    pub snippet: String,
    /// 命中词在 `snippet` 中的字节起始与长度。
    pub match_start: usize,
    pub match_len: usize,
}

/// 工作区跨文件搜索汇总。
#[derive(Debug, Clone, Default)]
pub struct WorkspaceSearchResult {
    pub query: String,
    pub hits: Vec<WorkspaceMatch>,
    pub files_scanned: usize,
    pub total_hits: usize,
    pub elapsed_ms: f64,
    pub truncated: bool,
}

fn is_ignored_dir_name(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "target" | "node_modules" | "dist" | "build" | "__pycache__" | "vendor" | ".venv"
        )
}

fn is_searchable_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "md" | "markdown" | "mdown" | "mkd" | "mdx" | "txt" | "tex" | "typ" | "rst" | "org"
    )
}

/// 递归收集工作区及额外候选文件（去重并保持稳定排序）。
pub fn collect_searchable_files(root: Option<&Path>, extra_files: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(dir) = root {
        collect_dir_rec(dir, &mut out, &mut seen, 0);
    }

    for p in extra_files {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        if p.is_file() && seen.insert(p.clone()) {
            out.push(p.clone());
        }
    }

    out.sort();
    out
}

fn collect_dir_rec(
    dir: &Path,
    out: &mut Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
    depth: usize,
) {
    if depth > 12 || out.len() >= MAX_SCAN_FILES {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
    entries.sort();
    for path in entries {
        if out.len() >= MAX_SCAN_FILES {
            break;
        }
        if path.is_dir() {
            let skip = path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(is_ignored_dir_name);
            if !skip {
                collect_dir_rec(&path, out, seen, depth + 1);
            }
        } else if path.is_file() && is_searchable_file(&path) && seen.insert(path.clone()) {
            out.push(path);
        }
    }
}

/// 在工作区目录及附加文件集合中执行极速全文搜索（支持忽略大小写与 UTF-8 中文）。
pub fn search_workspace(
    root: Option<&Path>,
    extra_files: &[PathBuf],
    query: &str,
    max_hits: usize,
) -> WorkspaceSearchResult {
    let t0 = Instant::now();
    let trimmed = query.trim();
    if trimmed.is_empty() || max_hits == 0 {
        return WorkspaceSearchResult {
            query: trimmed.to_owned(),
            ..Default::default()
        };
    }

    let files = collect_searchable_files(root, extra_files);
    let files_scanned = files.len();
    let needle_lower = trimmed.to_lowercase();
    let is_ascii_query = trimmed.is_ascii();

    let per_file: Vec<Vec<WorkspaceMatch>> = if files.len() < 12 {
        files
            .iter()
            .map(|p| scan_single_file(p, root, &needle_lower, is_ascii_query))
            .collect()
    } else {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get().clamp(2, 6))
            .unwrap_or(4);
        let chunk_size = files.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for chunk in files.chunks(chunk_size) {
                let needle_ref = needle_lower.as_str();
                handles.push(scope.spawn(move || {
                    chunk
                        .iter()
                        .map(|p| scan_single_file(p, root, needle_ref, is_ascii_query))
                        .collect::<Vec<_>>()
                }));
            }
            let mut merged = Vec::with_capacity(files.len());
            for h in handles {
                if let Ok(mut part) = h.join() {
                    merged.append(&mut part);
                }
            }
            merged
        })
    };

    let mut total_hits = 0usize;
    let mut hits = Vec::with_capacity(max_hits.min(128));
    let mut truncated = false;
    for list in per_file {
        for item in list {
            total_hits += 1;
            if hits.len() < max_hits {
                hits.push(item);
            } else {
                truncated = true;
            }
        }
    }

    WorkspaceSearchResult {
        query: trimmed.to_owned(),
        hits,
        files_scanned,
        total_hits,
        elapsed_ms: t0.elapsed().as_secs_f64() * 1000.0,
        truncated,
    }
}

fn scan_single_file(
    path: &Path,
    root: Option<&Path>,
    needle_lower: &str,
    is_ascii_query: bool,
) -> Vec<WorkspaceMatch> {
    let Ok(meta) = fs::metadata(path) else {
        return Vec::new();
    };
    if meta.len() == 0 || meta.len() > MAX_SCAN_FILE_BYTES {
        return Vec::new();
    }
    let Ok(raw_bytes) = fs::read(path) else {
        return Vec::new();
    };
    let probe_len = raw_bytes.len().min(512);
    if raw_bytes[..probe_len].contains(&0) {
        return Vec::new();
    }
    let Ok(content) = std::str::from_utf8(&raw_bytes) else {
        return Vec::new();
    };

    // 先用 SIMD 字节/大小写预筛整文件，未命中直接跳过，避免逐行分配。
    let needle_bytes = needle_lower.as_bytes();
    let finder = memmem::Finder::new(needle_bytes);
    if is_ascii_query {
        let lower_buf: Vec<u8> = raw_bytes.iter().map(|b| b.to_ascii_lowercase()).collect();
        if finder.find(&lower_buf).is_none() {
            return Vec::new();
        }
    } else if finder.find(content.as_bytes()).is_none() {
        let lower_all = content.to_lowercase();
        if finder.find(lower_all.as_bytes()).is_none() {
            return Vec::new();
        }
    }

    let rel_path = root
        .and_then(|r| path.strip_prefix(r).ok())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|| {
            path.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("file.md")
                .to_owned()
        });

    let mut out = Vec::new();
    let mut block_ix = 0usize;
    let mut prev_blank = false;
    let mut in_fence = false;

    for (line_idx, raw_line) in content.lines().enumerate() {
        let trimmed_line = raw_line.trim();
        if trimmed_line.starts_with("```") || trimmed_line.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if !in_fence && trimmed_line.is_empty() {
            if !prev_blank && line_idx > 0 {
                block_ix += 1;
            }
            prev_blank = true;
            continue;
        }
        prev_blank = false;

        let hit_span = find_case_insensitive_in_line(raw_line, needle_lower, is_ascii_query, &finder);
        if let Some((start, len)) = hit_span {
            let (snippet, s_start, s_len) = build_clipped_snippet(raw_line, start, len, 96);
            out.push(WorkspaceMatch {
                path: path.to_path_buf(),
                rel_path: rel_path.clone(),
                block_ix,
                line_no: line_idx + 1,
                snippet,
                match_start: s_start,
                match_len: s_len,
            });
            if out.len() >= MAX_HITS_PER_FILE {
                break;
            }
        }
    }

    out
}

fn find_case_insensitive_in_line(
    line: &str,
    needle_lower: &str,
    is_ascii_query: bool,
    finder: &memmem::Finder<'_>,
) -> Option<(usize, usize)> {
    if is_ascii_query {
        let lower: Vec<u8> = line.bytes().map(|b| b.to_ascii_lowercase()).collect();
        finder.find(&lower).map(|pos| (pos, needle_lower.len()))
    } else if let Some(pos) = finder.find(line.as_bytes()) {
        Some((pos, needle_lower.len()))
    } else {
        let lower = line.to_lowercase();
        let pos = finder.find(lower.as_bytes())?;
        // 将 lowercase 的字符位置映射回原行字节位置，保证 UTF-8 安全。
        let char_pos = lower[..pos].chars().count();
        let needle_chars = needle_lower.chars().count();
        let orig_start = line
            .char_indices()
            .nth(char_pos)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let orig_end = line
            .char_indices()
            .nth(char_pos + needle_chars)
            .map(|(i, _)| i)
            .unwrap_or(line.len());
        Some((orig_start, orig_end.saturating_sub(orig_start)))
    }
}

fn build_clipped_snippet(
    line: &str,
    match_start: usize,
    match_len: usize,
    max_chars: usize,
) -> (String, usize, usize) {
    let trimmed_prefix = line.len() - line.trim_start().len();
    let trimmed = line.trim();
    let adj_start = match_start.saturating_sub(trimmed_prefix).min(trimmed.len());
    let adj_end = (adj_start + match_len).min(trimmed.len());
    let total_chars = trimmed.chars().count();
    if total_chars <= max_chars {
        return (trimmed.to_owned(), adj_start, adj_end.saturating_sub(adj_start));
    }

    let match_char = trimmed[..adj_start].chars().count();
    let win_start_char = match_char.saturating_sub(max_chars / 3);
    let win_end_char = (win_start_char + max_chars).min(total_chars);

    let byte_start = trimmed
        .char_indices()
        .nth(win_start_char)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let byte_end = trimmed
        .char_indices()
        .nth(win_end_char)
        .map(|(i, _)| i)
        .unwrap_or(trimmed.len());

    let mut out = String::with_capacity(byte_end - byte_start + 8);
    let prefix_len = if win_start_char > 0 {
        out.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    out.push_str(&trimmed[byte_start..byte_end]);
    if win_end_char < total_chars {
        out.push('…');
    }

    let new_start = prefix_len + adj_start.saturating_sub(byte_start);
    let clamped_len = adj_end.saturating_sub(adj_start).min(out.len().saturating_sub(new_start));
    (out, new_start, clamped_len)
}

/// 轻量模糊匹配评分（支持多关键词空格分词、前缀/连续命中加分与中英文大小写不敏感）。
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let cand = candidate.to_lowercase();
    if cand == q {
        return Some(10_000);
    }

    let mut total = 0i32;
    for token in q.split_whitespace() {
        if let Some(pos) = cand.find(token) {
            // 子串直接命中：前缀加最高分，单词边界次之。
            let mut score = 600 - (pos.min(200) as i32) * 2;
            if pos == 0 {
                score += 400;
            } else if cand[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| matches!(c, ' ' | '/' | '\\' | '_' | '-' | ':' | '.'))
            {
                score += 180;
            }
            total += score;
            continue;
        }

        // 子序列模糊匹配（如输入 `pdf` 匹配 `导出 PDF` 或 `epd` 匹配 `Export PDF`）。
        let mut ci = cand.chars().enumerate();
        let mut last_idx: Option<usize> = None;
        let mut sub_score = 0i32;
        for tc in token.chars() {
            let mut found = None;
            for (idx, cc) in ci.by_ref() {
                if cc == tc {
                    found = Some(idx);
                    break;
                }
            }
            let idx = found?;
            if last_idx.is_some_and(|prev| prev + 1 == idx) {
                sub_score += 24;
            } else {
                sub_score += 8;
            }
            if idx == 0 {
                sub_score += 20;
            }
            last_idx = Some(idx);
        }
        total += sub_score;
    }

    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_search_finds_ascii_and_cjk_matches_and_skips_ignored_dirs() {
        let dir = std::env::temp_dir().join(format!(
            "velo_md_ws_search_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("notes")).unwrap();
        fs::create_dir_all(dir.join("node_modules")).unwrap();
        fs::create_dir_all(dir.join(".git")).unwrap();

        fs::write(
            dir.join("README.md"),
            "# 欢迎使用 Velo-MD\n\n支持高性能 Typst 公式渲染。\n\n第三段包含 Rust 引擎。\n",
        )
        .unwrap();
        fs::write(
            dir.join("notes/arch.md"),
            "## 架构说明\n\n这里讨论 typst 编译管线与虚拟滚动。\n",
        )
        .unwrap();
        fs::write(dir.join("node_modules/ignored.md"), "typst should be ignored\n").unwrap();
        fs::write(dir.join(".git/config.md"), "typst in git ignored\n").unwrap();

        let res = search_workspace(Some(&dir), &[], "TYPST", 50);
        assert_eq!(res.files_scanned, 2);
        assert_eq!(res.total_hits, 2);
        assert!(res.hits.iter().all(|h| !h.rel_path.contains("node_modules")));
        assert!(res.hits.iter().all(|h| !h.rel_path.contains(".git")));

        let cjk = search_workspace(Some(&dir), &[], "虚拟滚动", 50);
        assert_eq!(cjk.total_hits, 1);
        assert_eq!(cjk.hits[0].line_no, 3);
        assert_eq!(cjk.hits[0].block_ix, 1);
        assert!(cjk.hits[0].snippet.contains("虚拟滚动"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fuzzy_score_ranks_exact_and_prefix_above_subsequence() {
        let exact = fuzzy_score("保存", "保存").unwrap();
        let prefix = fuzzy_score("导出", "导出 HTML 文档").unwrap();
        let subseq = fuzzy_score("dh", "导出 HTML 文档").unwrap();
        assert!(exact > prefix);
        assert!(prefix > subseq);
        assert!(fuzzy_score("xyz", "导出 HTML").is_none());
        assert!(fuzzy_score("设置 主题", "偏好设置 · 切换暗黑主题").is_some());
    }

    #[test]
    fn disk_stamp_detects_external_content_change() {
        let path = std::env::temp_dir().join(format!(
            "velo_md_disk_stamp_{}.md",
            std::process::id()
        ));
        fs::write(&path, "hello").unwrap();
        let stamp = DiskStamp::capture(&path).expect("capture stamp");
        assert!(!stamp.differs_from_disk(&path));

        fs::write(&path, "hello world modified").unwrap();
        assert!(stamp.differs_from_disk(&path));
        let _ = fs::remove_file(&path);
    }
}
