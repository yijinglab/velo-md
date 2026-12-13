//! 纯 Rust 原生 Mermaid 图表解析与 Typst 0.13 矢量排版引擎。
//!
//! 架构亮点：
//! - 零 JavaScript / 零 WebView / 零 `mmdc` 外部进程；
//! - 支持 `flowchart` / `graph`（TD/TB/LR/RL/BT）、`sequenceDiagram`、`stateDiagram(-v2)`、`pie`、`classDiagram`、`gantt`；
//! - 输出标准 Typst 0.13 内置矢量原语（`#box` / `#place` / `#rect` / `#line` / `#polygon` / `#text`），
//!   桌面预览走全局 `OnceLock` 零系统字体扫描 + `2x` BGRA 锐利光栅化，PDF 导出则自动保持原生矢量清晰度！

use std::collections::{HashMap, VecDeque};

use crate::typst_engine::{self, RenderedFormula};

const MERMAID_CACHE_TAG: &str = "__velo_mermaid_v1__";

/// 计算 Mermaid 图表的全局缓存键（纳入主题与屏幕缩放因子）。
pub fn mermaid_key(code: &str, scale_factor: f32, is_dark: bool) -> u64 {
    typst_engine::snippet_key(MERMAID_CACHE_TAG, code, scale_factor, is_dark)
}

/// 同步快路径查询 Mermaid 已渲染位图缓存。
pub fn lookup_cached(code: &str, scale_factor: f32, is_dark: bool) -> Option<RenderedFormula> {
    typst_engine::lookup_snippet_cached(MERMAID_CACHE_TAG, code, scale_factor, is_dark)
}

/// 将 Mermaid 源码编译为 Typst 矢量图并光栅化为 2x BGRA 位图（带全局 LRU 与 `comemo::evict(32)`）。
pub fn render_mermaid(
    code: &str,
    scale_factor: f32,
    is_dark: bool,
) -> Result<RenderedFormula, String> {
    let typst_src = mermaid_to_typst_page(code, is_dark)?;
    typst_engine::render_typst_snippet(MERMAID_CACHE_TAG, code, &typst_src, scale_factor, is_dark)
}

/// 生成供内嵌 PDF / Typst 导出使用的纯矢量 `#box(...)` 片段（不含 `#set page(...)`）。
pub fn mermaid_to_typst_box(code: &str, is_dark: bool) -> Result<String, String> {
    let trimmed = code.trim();
    if trimmed.is_empty() {
        return Err("Mermaid 图表源码为空".to_owned());
    }
    let first_line = trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("%%"))
        .unwrap_or("");
    let lower = first_line.to_ascii_lowercase();
    let pal = Palette::for_theme(is_dark);

    if lower.starts_with("flowchart") || lower.starts_with("graph") {
        render_flowchart_box(trimmed, pal)
    } else if lower.starts_with("sequencediagram") {
        render_sequence_box(trimmed, pal)
    } else if lower.starts_with("statediagram") {
        render_state_box(trimmed, pal)
    } else if lower.starts_with("pie") {
        render_pie_box(trimmed, pal)
    } else if lower.starts_with("classdiagram") {
        render_class_box(trimmed, pal)
    } else if lower.starts_with("gantt") {
        render_gantt_box(trimmed, pal)
    } else {
        Err(format!(
            "暂不支持的 Mermaid 图表头: `{first_line}`（当前支持 flowchart/graph、sequenceDiagram、stateDiagram、pie、classDiagram、gantt）"
        ))
    }
}

/// 生成独立可编译的 Typst 页面源码（供桌面预览光栅化）。
pub fn mermaid_to_typst_page(code: &str, is_dark: bool) -> Result<String, String> {
    let body = mermaid_to_typst_box(code, is_dark)?;
    let pal = Palette::for_theme(is_dark);
    Ok(format!(
        "#set page(width: auto, height: auto, margin: 10pt, fill: none)\n\
         #set text(size: 9pt, fill: rgb(\"{}\"))\n\
         {body}\n",
        pal.text
    ))
}

#[derive(Clone, Copy)]
struct Palette {
    node_fill: &'static str,
    node_stroke: &'static str,
    accent_fill: &'static str,
    accent_stroke: &'static str,
    edge: &'static str,
    text: &'static str,
    muted: &'static str,
    badge_bg: &'static str,
    series: [&'static str; 6],
}

impl Palette {
    fn for_theme(is_dark: bool) -> Self {
        if is_dark {
            Self {
                node_fill: "#1B2130",
                node_stroke: "#6366F1",
                accent_fill: "#1F2937",
                accent_stroke: "#10B981",
                edge: "#818CF8",
                text: "#E6E9F0",
                muted: "#9AA2B2",
                badge_bg: "#13161D",
                series: ["#6366F1", "#10B981", "#F59E0B", "#EC4899", "#38BDF8", "#A78BFA"],
            }
        } else {
            Self {
                node_fill: "#FFFFFF",
                node_stroke: "#4F46E5",
                accent_fill: "#EEF2FF",
                accent_stroke: "#059669",
                edge: "#4F46E5",
                text: "#1C1E21",
                muted: "#575B66",
                badge_bg: "#F4F3EE",
                series: ["#4F46E5", "#059669", "#D97706", "#DB2777", "#0284C7", "#7C3AED"],
            }
        }
    }
}

fn escape_typst(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '#' | '$' | '*' | '_' | '@' | '<' | '>' | '\\' | '[' | ']' | '`' | '~' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn clean_label(raw: &str) -> String {
    let s = raw.trim();
    let s = s
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .unwrap_or(s);
    s.replace("<br/>", " ")
        .replace("<br>", " ")
        .replace("<br />", " ")
        .trim()
        .to_owned()
}

fn estimate_label_width(label: &str, min_w: f32, max_w: f32) -> f32 {
    let units: f32 = label
        .chars()
        .map(|c| if c.is_ascii() { 5.4 } else { 9.6 })
        .sum();
    (units + 24.0).clamp(min_w, max_w)
}

fn push_arrow_line(
    out: &mut String,
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
    color: &str,
    dashed: bool,
    thick: bool,
    with_head: bool,
) {
    let sw = if thick { "1.8pt" } else { "1.1pt" };
    let stroke = if dashed {
        format!("(paint: rgb(\"{color}\"), thickness: {sw}, dash: \"dashed\")")
    } else {
        format!("{sw} + rgb(\"{color}\")")
    };
    out.push_str(&format!(
        "#place(top + left, dx: 0pt, dy: 0pt)[#line(start: ({x1:.1}pt, {y1:.1}pt), end: ({x2:.1}pt, {y2:.1}pt), stroke: {stroke})]\n"
    ));

    if with_head {
        let dx = x2 - x1;
        let dy = y2 - y1;
        let len = (dx * dx + dy * dy).sqrt();
        if len > 4.0 {
            let ux = dx / len;
            let uy = dy / len;
            let px = -uy;
            let py = ux;
            let head_len = 6.5f32;
            let head_w = 3.6f32;
            let bx = x2 - ux * head_len;
            let by = y2 - uy * head_len;
            let lx = bx + px * head_w;
            let ly = by + py * head_w;
            let rx = bx - px * head_w;
            let ry = by - py * head_w;
            out.push_str(&format!(
                "#place(top + left, dx: 0pt, dy: 0pt)[#polygon(fill: rgb(\"{color}\"), ({x2:.1}pt, {y2:.1}pt), ({lx:.1}pt, {ly:.1}pt), ({rx:.1}pt, {ry:.1}pt))]\n"
            ));
        }
    }
}

// ============================================================================
// 1. Flowchart / Graph / StateDiagram
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeShape {
    Rect,
    Rounded,
    Stadium,
    Diamond,
    Circle,
}

#[derive(Clone)]
struct FlowNode {
    id: String,
    label: String,
    shape: NodeShape,
}

#[derive(Clone)]
struct FlowEdge {
    from: String,
    to: String,
    label: String,
    dashed: bool,
    thick: bool,
    arrow: bool,
}

fn parse_node_token(raw: &str) -> (String, Option<(String, NodeShape)>) {
    let s = raw.trim();
    if s.is_empty() {
        return (String::new(), None);
    }
    // 按最具体形态匹配：((...)), ([...]), [(...)], [...], (...), {...}
    let patterns: &[(&str, &str, NodeShape)] = &[
        ("((", "))", NodeShape::Circle),
        ("([", "])", NodeShape::Stadium),
        ("[(", ")]", NodeShape::Stadium),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Diamond),
    ];
    for &(open, close, shape) in patterns {
        if let Some(pos) = s.find(open) {
            if pos > 0 && s.ends_with(close) && s.len() > pos + open.len() + close.len() {
                let id = s[..pos].trim().to_owned();
                let inner = &s[pos + open.len()..s.len() - close.len()];
                if !id.is_empty() {
                    return (id, Some((clean_label(inner), shape)));
                }
            }
        }
    }
    let id = s
        .split_whitespace()
        .next()
        .unwrap_or(s)
        .trim_end_matches(';')
        .to_owned();
    (id, None)
}

fn upsert_node(
    nodes: &mut Vec<FlowNode>,
    idx_map: &mut HashMap<String, usize>,
    raw_token: &str,
    default_shape: NodeShape,
) -> Option<String> {
    let (id, parsed) = parse_node_token(raw_token);
    if id.is_empty() {
        return None;
    }
    if let Some(&ix) = idx_map.get(&id) {
        if let Some((label, shape)) = parsed {
            if !label.is_empty() {
                nodes[ix].label = label;
            }
            nodes[ix].shape = shape;
        }
        return Some(id);
    }
    let (label, shape) = parsed.unwrap_or_else(|| (id.clone(), default_shape));
    let ix = nodes.len();
    idx_map.insert(id.clone(), ix);
    nodes.push(FlowNode {
        id: id.clone(),
        label: if label.is_empty() { id.clone() } else { label },
        shape,
    });
    Some(id)
}

fn split_flow_edge_line(line: &str) -> Option<(&str, &str, String, bool, bool, bool)> {
    // 形式 1: `A -- label --> B` / `A -. label .-> B` / `A == label ==> B`
    if let Some(p1) = line.find(" -- ") {
        if let Some(rel2) = line[p1 + 4..].find(" --> ") {
            let lhs = line[..p1].trim();
            let label = clean_label(&line[p1 + 4..p1 + 4 + rel2]);
            let rhs = line[p1 + 4 + rel2 + 5..].trim();
            if !lhs.is_empty() && !rhs.is_empty() {
                return Some((lhs, rhs, label, false, false, true));
            }
        }
    }
    // 形式 2: 常规箭头，可选 `|label|`
    let arrows: &[(&str, bool, bool, bool)] = &[
        ("-.->", true, false, true),
        ("==>", false, true, true),
        ("-->", false, false, true),
        ("---", false, false, false),
        ("->", false, false, true),
    ];
    for &(sym, dashed, thick, arrow) in arrows {
        if let Some(pos) = line.find(sym) {
            let lhs = line[..pos].trim();
            let mut rest = line[pos + sym.len()..].trim();
            let mut label = String::new();
            if let Some(after_bar) = rest.strip_prefix('|') {
                if let Some(end_bar) = after_bar.find('|') {
                    label = clean_label(&after_bar[..end_bar]);
                    rest = after_bar[end_bar + 1..].trim();
                }
            }
            if !lhs.is_empty() && !rest.is_empty() {
                return Some((lhs, rest, label, dashed, thick, arrow));
            }
        }
    }
    None
}

fn render_flowchart_box(code: &str, pal: Palette) -> Result<String, String> {
    let mut lines = code
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("%%"));
    let header = lines.next().unwrap_or("");
    let header_upper = header.to_ascii_uppercase();
    let horizontal = header_upper.contains(" LR") || header_upper.contains(" RL");
    let reverse = header_upper.contains(" RL") || header_upper.contains(" BT");

    let mut nodes: Vec<FlowNode> = Vec::new();
    let mut idx_map: HashMap<String, usize> = HashMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();

    for raw in lines {
        let line = raw.trim_end_matches(';').trim();
        let low = line.to_ascii_lowercase();
        if line.is_empty()
            || low.starts_with("subgraph")
            || low == "end"
            || low.starts_with("style ")
            || low.starts_with("classdef ")
            || low.starts_with("class ")
            || low.starts_with("linkstyle ")
            || low.starts_with("direction ")
        {
            continue;
        }
        if let Some((lhs, rhs, label, dashed, thick, arrow)) = split_flow_edge_line(line) {
            if let (Some(from), Some(to)) = (
                upsert_node(&mut nodes, &mut idx_map, lhs, NodeShape::Rounded),
                upsert_node(&mut nodes, &mut idx_map, rhs, NodeShape::Rounded),
            ) {
                edges.push(FlowEdge {
                    from,
                    to,
                    label,
                    dashed,
                    thick,
                    arrow,
                });
            }
        } else {
            let _ = upsert_node(&mut nodes, &mut idx_map, line, NodeShape::Rounded);
        }
    }

    if nodes.is_empty() {
        return Err("Flowchart 未识别到任何节点".to_owned());
    }
    Ok(layout_layered_graph(&nodes, &edges, horizontal, reverse, pal))
}

fn render_state_box(code: &str, pal: Palette) -> Result<String, String> {
    let mut nodes: Vec<FlowNode> = Vec::new();
    let mut idx_map: HashMap<String, usize> = HashMap::new();
    let mut edges: Vec<FlowEdge> = Vec::new();
    let mut start_counter = 0usize;

    for raw in code.lines().skip(1) {
        let line = raw.trim().trim_end_matches(';');
        if line.is_empty() || line.starts_with("%%") || line.starts_with("note ") || line == "}" {
            continue;
        }
        if let Some(pos) = line.find("-->") {
            let lhs = line[..pos].trim();
            let rest = line[pos + 3..].trim();
            let (rhs, label) = match rest.find(':') {
                Some(c) => (rest[..c].trim(), clean_label(&rest[c + 1..])),
                None => (rest, String::new()),
            };
            let lhs_tok = if lhs == "[*]" {
                start_counter += 1;
                format!("__start_{start_counter}((●))")
            } else {
                format!("{lhs}({lhs})")
            };
            let rhs_tok = if rhs == "[*]" {
                start_counter += 1;
                format!("__end_{start_counter}((◎))")
            } else {
                format!("{rhs}({rhs})")
            };
            if let (Some(from), Some(to)) = (
                upsert_node(&mut nodes, &mut idx_map, &lhs_tok, NodeShape::Rounded),
                upsert_node(&mut nodes, &mut idx_map, &rhs_tok, NodeShape::Rounded),
            ) {
                edges.push(FlowEdge {
                    from,
                    to,
                    label,
                    dashed: false,
                    thick: false,
                    arrow: true,
                });
            }
        }
    }

    if nodes.is_empty() {
        return Err("StateDiagram 未识别到任何状态转移".to_owned());
    }
    Ok(layout_layered_graph(&nodes, &edges, false, false, pal))
}

fn layout_layered_graph(
    nodes: &[FlowNode],
    edges: &[FlowEdge],
    horizontal: bool,
    reverse: bool,
    pal: Palette,
) -> String {
    let n = nodes.len();
    let id_to_ix: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, nd)| (nd.id.as_str(), i))
        .collect();

    // 拓扑最长路径分层（含环路保护）。
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    let mut indeg = vec![0usize; n];
    for e in edges {
        if let (Some(&u), Some(&v)) = (id_to_ix.get(e.from.as_str()), id_to_ix.get(e.to.as_str())) {
            if u != v {
                adj[u].push(v);
                indeg[v] += 1;
            }
        }
    }

    let mut layer = vec![0usize; n];
    let mut q = VecDeque::new();
    for (i, &d) in indeg.iter().enumerate() {
        if d == 0 {
            q.push_back(i);
        }
    }
    let mut visited = 0usize;
    while let Some(u) = q.pop_front() {
        visited += 1;
        for &v in &adj[u] {
            if layer[u] + 1 > layer[v] && layer[u] + 1 < n {
                layer[v] = layer[u] + 1;
            }
            indeg[v] = indeg[v].saturating_sub(1);
            if indeg[v] == 0 {
                q.push_back(v);
            }
        }
    }
    if visited < n {
        // 含环图兜底按边推进一步
        for _ in 0..n.min(8) {
            for u in 0..n {
                for &v in &adj[u] {
                    if layer[v] <= layer[u] && layer[u] + 1 < n {
                        layer[v] = layer[u] + 1;
                    }
                }
            }
        }
    }

    let max_layer = layer.iter().copied().max().unwrap_or(0);
    if reverse {
        for l in &mut layer {
            *l = max_layer - *l;
        }
    }

    let mut buckets: Vec<Vec<usize>> = vec![Vec::new(); max_layer + 1];
    for (i, &l) in layer.iter().enumerate() {
        buckets[l].push(i);
    }

    let node_sizes: Vec<(f32, f32)> = nodes
        .iter()
        .map(|nd| match nd.shape {
            NodeShape::Circle => {
                let d = estimate_label_width(&nd.label, 34.0, 76.0).min(76.0);
                (d, d.min(48.0))
            }
            NodeShape::Diamond => (estimate_label_width(&nd.label, 88.0, 150.0), 40.0),
            _ => (estimate_label_width(&nd.label, 78.0, 168.0), 32.0),
        })
        .collect();

    let pad = 16.0f32;
    let gap_primary = if horizontal { 58.0f32 } else { 44.0f32 };
    let gap_cross = 22.0f32;

    // 计算每层主轴跨度与交叉轴总宽
    let mut layer_primary_size = vec![0.0f32; buckets.len()];
    let mut layer_cross_total = vec![0.0f32; buckets.len()];
    for (li, b) in buckets.iter().enumerate() {
        let mut cross_sum = 0.0f32;
        let mut prim_max = 32.0f32;
        for (bi, &ni) in b.iter().enumerate() {
            let (w, h) = node_sizes[ni];
            if bi > 0 {
                cross_sum += gap_cross;
            }
            if horizontal {
                prim_max = prim_max.max(w);
                cross_sum += h;
            } else {
                prim_max = prim_max.max(h);
                cross_sum += w;
            }
        }
        layer_primary_size[li] = prim_max;
        layer_cross_total[li] = cross_sum;
    }

    let max_cross = layer_cross_total
        .iter()
        .copied()
        .fold(120.0f32, f32::max);
    let total_primary: f32 = layer_primary_size.iter().sum::<f32>()
        + (buckets.len().saturating_sub(1) as f32) * gap_primary;

    let (canvas_w, canvas_h) = if horizontal {
        (total_primary + pad * 2.0, max_cross + pad * 2.0)
    } else {
        (max_cross + pad * 2.0, total_primary + pad * 2.0)
    };

    // 分配每个节点的中心坐标 `(cx, cy)`
    let mut centers = vec![(0.0f32, 0.0f32); n];
    let mut prim_cursor = pad;
    for (li, b) in buckets.iter().enumerate() {
        let prim_sz = layer_primary_size[li];
        let mut cross_cursor = pad + (max_cross - layer_cross_total[li]) * 0.5;
        for &ni in b {
            let (w, h) = node_sizes[ni];
            if horizontal {
                centers[ni] = (prim_cursor + prim_sz * 0.5, cross_cursor + h * 0.5);
                cross_cursor += h + gap_cross;
            } else {
                centers[ni] = (cross_cursor + w * 0.5, prim_cursor + prim_sz * 0.5);
                cross_cursor += w + gap_cross;
            }
        }
        prim_cursor += prim_sz + gap_primary;
    }

    let mut out = format!("#box(width: {canvas_w:.1}pt, height: {canvas_h:.1}pt)[\n");

    // 1. 先绘制连线（在节点底层）
    for e in edges {
        let (Some(&u), Some(&v)) = (id_to_ix.get(e.from.as_str()), id_to_ix.get(e.to.as_str())) else {
            continue;
        };
        let (ux, uy) = centers[u];
        let (vx, vy) = centers[v];
        let (uw, uh) = node_sizes[u];
        let (vw, vh) = node_sizes[v];

        let (x1, y1, x2, y2) = if horizontal {
            if vx >= ux {
                (ux + uw * 0.5, uy, vx - vw * 0.5, vy)
            } else {
                (ux - uw * 0.5, uy, vx + vw * 0.5, vy)
            }
        } else if vy >= uy {
            (ux, uy + uh * 0.5, vx, vy - vh * 0.5)
        } else {
            (ux, uy - uh * 0.5, vx, vy + vh * 0.5)
        };

        push_arrow_line(&mut out, x1, y1, x2, y2, pal.edge, e.dashed, e.thick, e.arrow);

        if !e.label.is_empty() {
            let mx = (x1 + x2) * 0.5;
            let my = (y1 + y2) * 0.5;
            let lw = estimate_label_width(&e.label, 24.0, 120.0) - 10.0;
            let lx = (mx - lw * 0.5).max(2.0);
            let ly = (my - 8.0).max(2.0);
            out.push_str(&format!(
                "#place(top + left, dx: {lx:.1}pt, dy: {ly:.1}pt)[#rect(width: {lw:.1}pt, height: 15pt, radius: 3pt, fill: rgb(\"{}\"), stroke: none)[#align(center + horizon)[#text(size: 7.5pt, fill: rgb(\"{}\"))[{}]]]]\n",
                pal.badge_bg,
                pal.muted,
                escape_typst(&e.label)
            ));
        }
    }

    // 2. 绘制节点
    for (i, nd) in nodes.iter().enumerate() {
        let (cx, cy) = centers[i];
        let (w, h) = node_sizes[i];
        let x = cx - w * 0.5;
        let y = cy - h * 0.5;
        let escaped = escape_typst(&nd.label);

        match nd.shape {
            NodeShape::Diamond => {
                let top = (cx, y);
                let right = (x + w, cy);
                let bottom = (cx, y + h);
                let left = (x, cy);
                out.push_str(&format!(
                    "#place(top + left, dx: 0pt, dy: 0pt)[#polygon(fill: rgb(\"{}\"), stroke: 1.2pt + rgb(\"{}\"), ({:.1}pt, {:.1}pt), ({:.1}pt, {:.1}pt), ({:.1}pt, {:.1}pt), ({:.1}pt, {:.1}pt))]\n",
                    pal.accent_fill, pal.accent_stroke, top.0, top.1, right.0, right.1, bottom.0, bottom.1, left.0, left.1
                ));
                out.push_str(&format!(
                    "#place(top + left, dx: {x:.1}pt, dy: {y:.1}pt)[#box(width: {w:.1}pt, height: {h:.1}pt)[#align(center + horizon)[#text(size: 8.5pt, weight: \"semibold\", fill: rgb(\"{}\"))[{escaped}]]]]\n",
                    pal.text
                ));
            }
            NodeShape::Circle => {
                out.push_str(&format!(
                    "#place(top + left, dx: {x:.1}pt, dy: {y:.1}pt)[#rect(width: {w:.1}pt, height: {h:.1}pt, radius: 99pt, fill: rgb(\"{}\"), stroke: 1.2pt + rgb(\"{}\"))[#align(center + horizon)[#text(size: 8.5pt, weight: \"semibold\", fill: rgb(\"{}\"))[{escaped}]]]]\n",
                    pal.accent_fill, pal.accent_stroke, pal.text
                ));
            }
            NodeShape::Stadium => {
                out.push_str(&format!(
                    "#place(top + left, dx: {x:.1}pt, dy: {y:.1}pt)[#rect(width: {w:.1}pt, height: {h:.1}pt, radius: 16pt, fill: rgb(\"{}\"), stroke: 1.2pt + rgb(\"{}\"))[#align(center + horizon)[#text(size: 8.5pt, weight: \"medium\", fill: rgb(\"{}\"))[{escaped}]]]]\n",
                    pal.node_fill, pal.node_stroke, pal.text
                ));
            }
            NodeShape::Rounded => {
                out.push_str(&format!(
                    "#place(top + left, dx: {x:.1}pt, dy: {y:.1}pt)[#rect(width: {w:.1}pt, height: {h:.1}pt, radius: 6pt, fill: rgb(\"{}\"), stroke: 1.2pt + rgb(\"{}\"))[#align(center + horizon)[#text(size: 8.5pt, weight: \"medium\", fill: rgb(\"{}\"))[{escaped}]]]]\n",
                    pal.node_fill, pal.node_stroke, pal.text
                ));
            }
            NodeShape::Rect => {
                out.push_str(&format!(
                    "#place(top + left, dx: {x:.1}pt, dy: {y:.1}pt)[#rect(width: {w:.1}pt, height: {h:.1}pt, radius: 2pt, fill: rgb(\"{}\"), stroke: 1.2pt + rgb(\"{}\"))[#align(center + horizon)[#text(size: 8.5pt, weight: \"medium\", fill: rgb(\"{}\"))[{escaped}]]]]\n",
                    pal.node_fill, pal.node_stroke, pal.text
                ));
            }
        }
    }

    out.push(']');
    Ok(out)
}

// ============================================================================
// 2. Sequence Diagram
// ============================================================================

struct SeqMsg {
    from: usize,
    to: usize,
    text: String,
    dashed: bool,
}

fn render_sequence_box(code: &str, pal: Palette) -> Result<String, String> {
    let mut actors: Vec<(String, String)> = Vec::new();
    let mut actor_map: HashMap<String, usize> = HashMap::new();
    let mut msgs: Vec<SeqMsg> = Vec::new();

    let ensure_actor = |actors: &mut Vec<(String, String)>,
                        map: &mut HashMap<String, usize>,
                        id: &str,
                        alias: Option<&str>|
     -> usize {
        if let Some(&ix) = map.get(id) {
            if let Some(a) = alias {
                if !a.is_empty() {
                    actors[ix].1 = a.to_owned();
                }
            }
            return ix;
        }
        let ix = actors.len();
        let label = alias.filter(|s| !s.is_empty()).unwrap_or(id).to_owned();
        map.insert(id.to_owned(), ix);
        actors.push((id.to_owned(), label));
        ix
    };

    for raw in code.lines().skip(1) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if let Some(rest) = line
            .strip_prefix("participant ")
            .or_else(|| line.strip_prefix("actor "))
        {
            let rest = rest.trim();
            if let Some(as_pos) = rest.find(" as ") {
                let id = rest[..as_pos].trim();
                let alias = clean_label(&rest[as_pos + 4..]);
                ensure_actor(&mut actors, &mut actor_map, id, Some(&alias));
            } else if !rest.is_empty() {
                ensure_actor(&mut actors, &mut actor_map, rest, None);
            }
            continue;
        }

        let seq_arrows: &[(&str, bool)] = &[("-->>", true), ("->>", false), ("-->", true), ("->", false)];
        for &(sym, dashed) in seq_arrows {
            if let Some(pos) = line.find(sym) {
                let lhs = line[..pos].trim();
                let rest = line[pos + sym.len()..].trim();
                let (rhs, msg) = match rest.find(':') {
                    Some(c) => (rest[..c].trim(), clean_label(&rest[c + 1..])),
                    None => (rest, String::new()),
                };
                if !lhs.is_empty() && !rhs.is_empty() {
                    let from = ensure_actor(&mut actors, &mut actor_map, lhs, None);
                    let to = ensure_actor(&mut actors, &mut actor_map, rhs, None);
                    msgs.push(SeqMsg {
                        from,
                        to,
                        text: msg,
                        dashed,
                    });
                }
                break;
            }
        }
    }

    if actors.is_empty() {
        return Err("SequenceDiagram 未识别到参与者或消息".to_owned());
    }

    let col_gap = 128.0f32;
    let box_w = 96.0f32;
    let box_h = 26.0f32;
    let row_h = 34.0f32;
    let pad_x = 24.0f32;
    let pad_y = 14.0f32;

    let canvas_w = pad_x * 2.0 + box_w + (actors.len().saturating_sub(1) as f32) * col_gap;
    let top_y = pad_y + box_h;
    let body_h = (msgs.len().max(1) as f32) * row_h + 18.0;
    let bot_y = top_y + body_h;
    let canvas_h = bot_y + box_h + pad_y;

    let mut out = format!("#box(width: {canvas_w:.1}pt, height: {canvas_h:.1}pt)[\n");

    // 参与者顶框、底框与生命线
    for (i, (_, label)) in actors.iter().enumerate() {
        let cx = pad_x + box_w * 0.5 + (i as f32) * col_gap;
        let x = cx - box_w * 0.5;
        let esc = escape_typst(label);
        out.push_str(&format!(
            "#place(top + left, dx: 0pt, dy: 0pt)[#line(start: ({cx:.1}pt, {top_y:.1}pt), end: ({cx:.1}pt, {bot_y:.1}pt), stroke: (paint: rgb(\"{}\"), thickness: 0.9pt, dash: \"dashed\"))]\n",
            pal.muted
        ));
        for y in [pad_y, bot_y] {
            out.push_str(&format!(
                "#place(top + left, dx: {x:.1}pt, dy: {y:.1}pt)[#rect(width: {box_w:.1}pt, height: {box_h:.1}pt, radius: 5pt, fill: rgb(\"{}\"), stroke: 1.1pt + rgb(\"{}\"))[#align(center + horizon)[#text(size: 8.5pt, weight: \"semibold\", fill: rgb(\"{}\"))[{esc}]]]]\n",
                pal.node_fill, pal.node_stroke, pal.text
            ));
        }
    }

    // 消息箭头
    for (mi, m) in msgs.iter().enumerate() {
        let y = top_y + 20.0 + (mi as f32) * row_h;
        let x1 = pad_x + box_w * 0.5 + (m.from as f32) * col_gap;
        let x2 = pad_x + box_w * 0.5 + (m.to as f32) * col_gap;
        if m.from == m.to {
            let loop_w = 34.0f32;
            push_arrow_line(&mut out, x1, y, x1 + loop_w, y, pal.edge, m.dashed, false, false);
            push_arrow_line(&mut out, x1 + loop_w, y, x1 + loop_w, y + 12.0, pal.edge, m.dashed, false, false);
            push_arrow_line(&mut out, x1 + loop_w, y + 12.0, x1, y + 12.0, pal.edge, m.dashed, false, true);
        } else {
            push_arrow_line(&mut out, x1, y, x2, y, pal.edge, m.dashed, false, true);
        }
        if !m.text.is_empty() {
            let lx = x1.min(x2) + 6.0;
            let lw = (x2 - x1).abs().max(84.0) - 12.0;
            out.push_str(&format!(
                "#place(top + left, dx: {lx:.1}pt, dy: {:.1}pt)[#box(width: {lw:.1}pt)[#align(center)[#text(size: 8pt, fill: rgb(\"{}\"))[{}]]]]\n",
                y - 13.0,
                pal.text,
                escape_typst(&m.text)
            ));
        }
    }

    out.push(']');
    Ok(out)
}

// ============================================================================
// 3. Pie Chart (Proportional Stacked Vector Bar + Legend)
// ============================================================================

fn render_pie_box(code: &str, pal: Palette) -> Result<String, String> {
    let mut title = String::new();
    let mut slices: Vec<(String, f64)> = Vec::new();

    for raw in code.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if low.starts_with("pie") {
            if let Some(tpos) = low.find("title ") {
                title = clean_label(&line[tpos + 6..]);
            }
            continue;
        }
        if low.starts_with("title ") {
            title = clean_label(&line[6..]);
            continue;
        }
        if let Some(colon) = line.rfind(':') {
            let label = clean_label(&line[..colon]);
            if let Ok(val) = line[colon + 1..].trim().parse::<f64>() {
                if val > 0.0 && !label.is_empty() {
                    slices.push((label, val));
                }
            }
        }
    }

    if slices.is_empty() {
        return Err("Pie 图未识别到数据项".to_owned());
    }

    let sum: f64 = slices.iter().map(|(_, v)| *v).sum();
    let canvas_w = 380.0f32;
    let pad = 16.0f32;
    let bar_w = canvas_w - pad * 2.0;
    let title_h = if title.is_empty() { 0.0 } else { 22.0 };
    let row_h = 20.0f32;
    let canvas_h = pad * 2.0 + title_h + 28.0 + (slices.len() as f32) * row_h;

    let mut out = format!("#box(width: {canvas_w:.1}pt, height: {canvas_h:.1}pt)[\n");
    if !title.is_empty() {
        out.push_str(&format!(
            "#place(top + left, dx: {pad:.1}pt, dy: {pad:.1}pt)[#text(size: 10pt, weight: \"bold\", fill: rgb(\"{}\"))[{}]]\n",
            pal.text,
            escape_typst(&title)
        ));
    }

    // 比例色条
    let bar_y = pad + title_h;
    let mut bx = pad;
    for (i, (_, val)) in slices.iter().enumerate() {
        let w = ((*val / sum) as f32 * bar_w).max(2.0);
        let color = pal.series[i % pal.series.len()];
        out.push_str(&format!(
            "#place(top + left, dx: {bx:.1}pt, dy: {bar_y:.1}pt)[#rect(width: {w:.1}pt, height: 16pt, fill: rgb(\"{color}\"), stroke: none)]\n"
        ));
        bx += w;
    }

    // 图例与精确百分比
    let leg_y0 = bar_y + 26.0;
    for (i, (label, val)) in slices.iter().enumerate() {
        let y = leg_y0 + (i as f32) * row_h;
        let pct = (*val / sum) * 100.0;
        let color = pal.series[i % pal.series.len()];
        out.push_str(&format!(
            "#place(top + left, dx: {pad:.1}pt, dy: {:.1}pt)[#rect(width: 9pt, height: 9pt, radius: 2pt, fill: rgb(\"{color}\"), stroke: none)]\n",
            y + 2.0
        ));
        out.push_str(&format!(
            "#place(top + left, dx: {:.1}pt, dy: {y:.1}pt)[#text(size: 8.5pt, fill: rgb(\"{}\"))[{}]]\n",
            pad + 16.0,
            pal.text,
            escape_typst(label)
        ));
        out.push_str(&format!(
            "#place(top + left, dx: {:.1}pt, dy: {y:.1}pt)[#box(width: 96pt)[#align(right)[#text(size: 8.5pt, weight: \"semibold\", fill: rgb(\"{}\"))[{val:.0} ({pct:.1}%)]]]]\n",
            canvas_w - pad - 96.0,
            pal.muted
        ));
    }

    out.push(']');
    Ok(out)
}

// ============================================================================
// 4. Class Diagram & Gantt Chart
// ============================================================================

fn render_class_box(code: &str, pal: Palette) -> Result<String, String> {
    let mut classes: Vec<(String, Vec<String>)> = Vec::new();
    let mut class_map: HashMap<String, usize> = HashMap::new();
    let mut cur_class: Option<usize> = None;

    let ensure_cls = |classes: &mut Vec<(String, Vec<String>)>,
                      map: &mut HashMap<String, usize>,
                      name: &str|
     -> usize {
        if let Some(&ix) = map.get(name) {
            return ix;
        }
        let ix = classes.len();
        map.insert(name.to_owned(), ix);
        classes.push((name.to_owned(), Vec::new()));
        ix
    };

    for raw in code.lines().skip(1) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        if line == "}" {
            cur_class = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("class ") {
            let name = rest.trim_end_matches('{').trim();
            if !name.is_empty() {
                let ix = ensure_cls(&mut classes, &mut class_map, name);
                if rest.contains('{') {
                    cur_class = Some(ix);
                }
            }
            continue;
        }
        if let Some(ix) = cur_class {
            classes[ix].1.push(line.to_owned());
            continue;
        }
        for sym in ["<|--", "--|>", "<--", "-->", "..>", "--"] {
            if let Some(pos) = line.find(sym) {
                let a = line[..pos].trim();
                let b = line[pos + sym.len()..].split(':').next().unwrap_or("").trim();
                if !a.is_empty() && !b.is_empty() {
                    ensure_cls(&mut classes, &mut class_map, a);
                    ensure_cls(&mut classes, &mut class_map, b);
                }
                break;
            }
        }
    }

    if classes.is_empty() {
        return Err("ClassDiagram 未识别到类定义".to_owned());
    }

    let card_w = 156.0f32;
    let gap = 22.0f32;
    let pad = 16.0f32;
    let cols = classes.len().min(3).max(1);
    let rows = classes.len().div_ceil(cols);
    let max_members = classes.iter().map(|(_, m)| m.len()).max().unwrap_or(0).min(8);
    let card_h = 30.0 + (max_members as f32) * 14.0 + 10.0;
    let canvas_w = pad * 2.0 + (cols as f32) * card_w + ((cols - 1) as f32) * gap;
    let canvas_h = pad * 2.0 + (rows as f32) * card_h + ((rows - 1) as f32) * gap;

    let mut out = format!("#box(width: {canvas_w:.1}pt, height: {canvas_h:.1}pt)[\n");
    for (i, (name, members)) in classes.iter().enumerate() {
        let col = i % cols;
        let row = i / cols;
        let x = pad + (col as f32) * (card_w + gap);
        let y = pad + (row as f32) * (card_h + gap);
        out.push_str(&format!(
            "#place(top + left, dx: {x:.1}pt, dy: {y:.1}pt)[#rect(width: {card_w:.1}pt, height: {card_h:.1}pt, radius: 5pt, fill: rgb(\"{}\"), stroke: 1.1pt + rgb(\"{}\"))[]]\n",
            pal.node_fill, pal.node_stroke
        ));
        out.push_str(&format!(
            "#place(top + left, dx: {x:.1}pt, dy: {:.1}pt)[#box(width: {card_w:.1}pt)[#align(center)[#text(size: 9pt, weight: \"bold\", fill: rgb(\"{}\"))[{}]]]]\n",
            y + 6.0, pal.text, escape_typst(name)
        ));
        out.push_str(&format!(
            "#place(top + left, dx: 0pt, dy: 0pt)[#line(start: ({x:.1}pt, {:.1}pt), end: ({:.1}pt, {:.1}pt), stroke: 0.8pt + rgb(\"{}\"))]\n",
            y + 23.0, x + card_w, y + 23.0, pal.node_stroke
        ));
        for (mi, mem) in members.iter().take(8).enumerate() {
            out.push_str(&format!(
                "#place(top + left, dx: {:.1}pt, dy: {:.1}pt)[#text(size: 7.5pt, fill: rgb(\"{}\"))[{}]]\n",
                x + 8.0,
                y + 28.0 + (mi as f32) * 14.0,
                pal.muted,
                escape_typst(mem)
            ));
        }
    }
    out.push(']');
    Ok(out)
}

fn render_gantt_box(code: &str, pal: Palette) -> Result<String, String> {
    let mut title = String::new();
    let mut tasks: Vec<(String, String)> = Vec::new();
    let mut cur_sec = String::new();

    for raw in code.lines().skip(1) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("%%") {
            continue;
        }
        let low = line.to_ascii_lowercase();
        if low.starts_with("title ") {
            title = clean_label(&line[6..]);
        } else if low.starts_with("section ") {
            cur_sec = clean_label(&line[8..]);
        } else if low.starts_with("dateformat") || low.starts_with("axisformat") {
            continue;
        } else if let Some(colon) = line.find(':') {
            let name = clean_label(&line[..colon]);
            if !name.is_empty() {
                tasks.push((cur_sec.clone(), name));
            }
        }
    }

    if tasks.is_empty() {
        return Err("Gantt 图未识别到任务条目".to_owned());
    }

    let canvas_w = 420.0f32;
    let pad = 16.0f32;
    let label_w = 132.0f32;
    let track_w = canvas_w - pad * 2.0 - label_w - 10.0;
    let title_h = if title.is_empty() { 0.0 } else { 22.0 };
    let row_h = 22.0f32;
    let canvas_h = pad * 2.0 + title_h + (tasks.len() as f32) * row_h + 6.0;

    let mut out = format!("#box(width: {canvas_w:.1}pt, height: {canvas_h:.1}pt)[\n");
    if !title.is_empty() {
        out.push_str(&format!(
            "#place(top + left, dx: {pad:.1}pt, dy: {pad:.1}pt)[#text(size: 10pt, weight: \"bold\", fill: rgb(\"{}\"))[{}]]\n",
            pal.text,
            escape_typst(&title)
        ));
    }

    let n = tasks.len().max(1) as f32;
    for (i, (_, name)) in tasks.iter().enumerate() {
        let y = pad + title_h + (i as f32) * row_h;
        let color = pal.series[i % pal.series.len()];
        let seg_w = (track_w / (n * 0.65).max(1.6)).clamp(44.0, track_w * 0.65);
        let seg_x = pad + label_w + 10.0 + ((i as f32) / n) * (track_w - seg_w).max(0.0);
        out.push_str(&format!(
            "#place(top + left, dx: {pad:.1}pt, dy: {:.1}pt)[#text(size: 8pt, fill: rgb(\"{}\"))[{}]]\n",
            y + 3.0,
            pal.text,
            escape_typst(name)
        ));
        out.push_str(&format!(
            "#place(top + left, dx: {seg_x:.1}pt, dy: {:.1}pt)[#rect(width: {seg_w:.1}pt, height: 13pt, radius: 4pt, fill: rgb(\"{color}\"), stroke: none)]\n",
            y + 2.0
        ));
    }
    out.push(']');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mermaid_flowchart_sequence_pie_state_class_gantt_all_compile_to_bgra() {
        let samples = [
            "flowchart TD\n  A[Start] --> B{Ready?}\n  B -->|Yes| C([Launch])\n  B -.->|No| D((Retry))",
            "sequenceDiagram\n  participant U as User\n  participant S as Server\n  U->>S: Request\n  S-->>U: Response",
            "pie title 引擎构成\n  \"Rust\" : 70\n  \"Typst\" : 20\n  \"GPUI\" : 10",
            "stateDiagram-v2\n  [*] --> Editing\n  Editing --> Saved : Ctrl+S\n  Saved --> [*]",
            "classDiagram\n  class Document {\n    +rope: Rope\n    +save()\n  }\n  class EditorView\n  EditorView --> Document",
            "gantt\n  title 发布计划\n  section 核心\n  重构模块 : a1, 2026-12-01, 2d\n  PDF 导出 : a2, after a1, 3d",
        ];
        for (i, src) in samples.iter().enumerate() {
            let rendered = render_mermaid(src, 1.0, true)
                .unwrap_or_else(|e| panic!("sample #{i} failed: {e}"));
            assert!(rendered.width > 20 && rendered.height > 20);
            assert_eq!(rendered.bgra.len(), (rendered.width * rendered.height * 4) as usize);
        }
    }
}
