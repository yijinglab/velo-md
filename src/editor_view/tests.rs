use gpui_kit::FontWeight;

use super::helpers::{
    classify_draft_edit, collect_rich_block_plain_text, compute_auto_close_on_enter,
    detect_block_format_label, detect_opening_code_fence_at_cursor,
    estimate_sidebar_tab_content_height, merge_text_selection_highlight,
    reconstruct_gfm_table_markdown, span_highlight, table_markdown_for_copy,
};
use super::AtomicEditKind;
use crate::markdown::{self, RichNode, SpanStyle};
use crate::theme::Theme;

#[test]
fn merge_text_selection_highlight_keeps_sorted_non_overlapping_utf8_spans() {
    let text = "你好 **世界** 与 `Rust` 编辑器";
    let t = Theme::dark();
    let bold_start = text.find("世界").unwrap();
    let bold_end = bold_start + "世界".len();
    let code_start = text.find("Rust").unwrap();
    let code_end = code_start + "Rust".len();
    let existing = vec![
        (
            bold_start..bold_end,
            span_highlight(SpanStyle::Bold, FontWeight::NORMAL, t).unwrap(),
        ),
        (
            code_start..code_end,
            span_highlight(SpanStyle::Code, FontWeight::NORMAL, t).unwrap(),
        ),
    ];
    // 故意传入非 UTF-8 字符边界字节偏移，验证自动钳位且输出严格递增不重叠。
    let merged = merge_text_selection_highlight(text, existing, 1..(code_start + 2), t);
    assert!(!merged.is_empty());
    let mut prev_end = 0usize;
    for (r, _) in &merged {
        assert!(r.start < r.end);
        assert!(r.start >= prev_end);
        assert!(text.is_char_boundary(r.start));
        assert!(text.is_char_boundary(r.end));
        prev_end = r.end;
    }
}

#[test]
fn detect_block_format_label_identifies_all_common_markdown_blocks() {
    assert_eq!(detect_block_format_label(""), "空白段落");
    assert_eq!(detect_block_format_label("# 一级标题"), "H1 标题");
    assert_eq!(detect_block_format_label("### 三级标题"), "H3 标题");
    assert_eq!(detect_block_format_label("> 引用文本"), "引用块");
    assert_eq!(detect_block_format_label("- [x] 完成任务"), "任务列表");
    assert_eq!(detect_block_format_label("1. 第一项\n2. 第二项"), "有序列表");
    assert_eq!(detect_block_format_label("- 普通列表"), "无序列表");
    assert_eq!(detect_block_format_label("```rust\nfn main() {}\n```"), "代码块");
    assert_eq!(detect_block_format_label("$$\nE = mc^2\n$$"), "公式块");
    assert_eq!(
        detect_block_format_label("| 列A | 列B |\n| --- | --- |\n| 1 | 2 |"),
        "表格"
    );
    assert_eq!(detect_block_format_label("---"), "分割线");
    assert_eq!(detect_block_format_label("普通中文段落"), "正文段落");
}

#[test]
fn table_markdown_copy_preserves_raw_table_and_reconstructs_mixed_blocks() {
    let raw_table = "| 平台 | 架构 |\n| :--- | :---: |\n| Windows | x86_64 |\n| macOS | Universal2 |";
    let parsed = markdown::parse_rich_block(raw_table);
    let Some(RichNode::Table { headers, rows }) = parsed.nodes.first() else {
        panic!("expected table node");
    };
    assert_eq!(table_markdown_for_copy(raw_table, headers, rows), raw_table);

    let rebuilt = reconstruct_gfm_table_markdown(headers, rows);
    assert!(rebuilt.contains("| 平台 | 架构 |"));
    assert!(rebuilt.contains("| --- | --- |"));
    assert!(rebuilt.contains("| macOS | Universal2 |"));

    // 混合块（标题 + 表格）回退为纯表格重建，不混入非表格行
    let mixed = format!("### 表格标题\n{raw_table}");
    let copied = table_markdown_for_copy(&mixed, headers, rows);
    assert!(!copied.contains("### 表格标题"));
    assert!(copied.contains("| Windows | x86_64 |"));
}

#[test]
fn collect_rich_block_plain_text_joins_table_cells_and_nodes_deterministically() {
    let block = markdown::parse_rich_block("| A | B |\n| --- | --- |\n| 1 | 2 |");
    let plain = collect_rich_block_plain_text(&block);
    assert_eq!(plain, "A\tB\n1\t2");

    let math_block = markdown::parse_rich_block("$$\nE = mc^2\n$$");
    let math_plain = collect_rich_block_plain_text(&math_block);
    assert_eq!(math_plain, "$$\nE = mc^2\n$$");
}

#[test]
fn auto_close_code_fence_and_math_fence_on_enter() {
    // 1) 纯 ``` + Enter -> 自动补全尾部 ```，光标停在首尾之间空行
    assert_eq!(
        compute_auto_close_on_enter("```", 3, None),
        Some(("```\n\n```".to_owned(), 4))
    );

    // 2) ```b + 补全确认 bash -> ```bash\n\n``` 且光标停在中间空行
    assert_eq!(
        compute_auto_close_on_enter("```b", 4, Some("bash")),
        Some(("```bash\n\n```".to_owned(), 8))
    );

    // 3) ```rust + Enter（无补全覆盖）-> 自动补全尾部 ```
    assert_eq!(
        compute_auto_close_on_enter("```rust", 7, None),
        Some(("```rust\n\n```".to_owned(), 8))
    );

    // 4) 已闭合代码块更新语言名，绝不重复插入尾部 ```
    let existing = "```py\nprint(1)\n```";
    assert_eq!(
        compute_auto_close_on_enter(existing, 5, Some("python")),
        Some(("```python\nprint(1)\n```".to_owned(), 10))
    );
    // 已闭合代码块无补全覆盖按 Enter -> 返回 None（放行普通换行）
    assert_eq!(compute_auto_close_on_enter(existing, 5, None), None);

    // 5) 光标位于闭合尾部 ``` 行 -> 不误触发自动闭合
    let closed = "```rust\nfn main() {}\n```";
    assert_eq!(detect_opening_code_fence_at_cursor(closed, closed.len()), None);
    assert_eq!(compute_auto_close_on_enter(closed, closed.len(), None), None);

    // 6) $$ + Enter -> 自动补全为标准三行公式源码，光标停在中间空行
    assert_eq!(
        compute_auto_close_on_enter("$$", 2, None),
        Some(("$$\n\n$$".to_owned(), 3))
    );
    // 闭合的 $$ 行按 Enter -> 返回 None
    let closed_math = "$$\nE = mc^2\n$$";
    assert_eq!(
        compute_auto_close_on_enter(closed_math, closed_math.len(), None),
        None
    );
    // 代码块内部的 $$ 绝不误触发公式自动闭合
    let inside_code = "```tex\n$$";
    assert_eq!(
        compute_auto_close_on_enter(inside_code, inside_code.len(), None),
        None
    );
}

#[test]
fn classify_draft_edit_distinguishes_typing_newline_delete_and_discrete() {
    assert_eq!(classify_draft_edit("a", "ab"), (AtomicEditKind::TypingWord, 1));
    assert_eq!(
        classify_draft_edit("ab", "ab "),
        (AtomicEditKind::WhitespaceOrPunct, 1)
    );
    assert_eq!(classify_draft_edit("ab", "ab\n"), (AtomicEditKind::Newline, 1));
    assert_eq!(classify_draft_edit("abc", "ab"), (AtomicEditKind::Delete, 1));
    assert_eq!(
        classify_draft_edit("", "你好世界"),
        (AtomicEditKind::Discrete, 4)
    );
    assert_eq!(
        classify_draft_edit("hello", "world"),
        (AtomicEditKind::Discrete, 5)
    );
}

#[test]
fn sidebar_content_height_estimation_triggers_scrollbar_when_folders_expand() {
    let collapsed = estimate_sidebar_tab_content_height(0, true, 6, 4, 0, false);
    let expanded = estimate_sidebar_tab_content_height(0, true, 55, 6, 0, false);
    assert!(collapsed < 400.0);
    assert!(
        expanded > 1500.0,
        "展开 55 项目录后估算高度 {expanded} 必须明显超出侧栏视口以立即显现滚动条"
    );
    let capped = estimate_sidebar_tab_content_height(0, true, 1800, 0, 0, false);
    let exact_cap = estimate_sidebar_tab_content_height(0, true, 1200, 0, 0, false);
    assert!(capped > exact_cap);
}

#[test]
fn canvas_selection_orders_forward_and_backward_points_and_detects_empty() {
    use super::{CanvasSelection, CanvasSelectionPoint};

    let empty = CanvasSelection {
        source_pane: false,
        anchor: CanvasSelectionPoint {
            block_ix: 3,
            offset: 5,
        },
        focus: CanvasSelectionPoint {
            block_ix: 3,
            offset: 5,
        },
    };
    assert!(empty.is_empty());

    let backward = CanvasSelection {
        source_pane: true,
        anchor: CanvasSelectionPoint {
            block_ix: 7,
            offset: 2,
        },
        focus: CanvasSelectionPoint {
            block_ix: 2,
            offset: 10,
        },
    };
    assert!(!backward.is_empty());
    let (s, e) = backward.ordered();
    assert_eq!(s.block_ix, 2);
    assert_eq!(s.offset, 10);
    assert_eq!(e.block_ix, 7);
    assert_eq!(e.offset, 2);

    let same_block_back = CanvasSelection {
        source_pane: false,
        anchor: CanvasSelectionPoint {
            block_ix: 4,
            offset: 12,
        },
        focus: CanvasSelectionPoint {
            block_ix: 4,
            offset: 3,
        },
    };
    let (s2, e2) = same_block_back.ordered();
    assert_eq!((s2.offset, e2.offset), (3, 12));
}

#[test]
fn source_visual_lines_wrap_cjk_and_ascii_and_map_cursor_positions() {
    use super::EditorView;

    let text = "Hello world 你好世界测试长行\nsecond";
    let vlines = EditorView::source_visual_lines(text, 120.0, 14.0);
    assert!(vlines.len() >= 3, "long line + second line should wrap: {vlines:?}");
    for r in &vlines {
        assert!(text.is_char_boundary(r.start));
        assert!(text.is_char_boundary(r.end));
    }
    assert_eq!(EditorView::visual_row_for_cursor(&vlines, 0), 0);
    assert_eq!(
        EditorView::visual_row_for_cursor(&vlines, text.len()),
        vlines.len() - 1
    );
    let mid_off = EditorView::byte_offset_at_visual_x(text, vlines[0].clone(), 40.0, 14.0);
    assert!(text.is_char_boundary(mid_off));
    assert!(mid_off >= vlines[0].start && mid_off <= vlines[0].end);
}

#[test]
fn unquote_local_image_path_strips_quotes_and_file_uri_prefix() {
    use super::helpers::unquote_local_image_path;

    assert_eq!(
        unquote_local_image_path("  \"/tmp/a b.png\"  "),
        "/tmp/a b.png"
    );
    assert_eq!(
        unquote_local_image_path("'C:\\imgs\\pic.jpg'"),
        "C:\\imgs\\pic.jpg"
    );
    assert_eq!(
        unquote_local_image_path("file:///C:/Users/test/a.png"),
        "C:/Users/test/a.png"
    );
    assert_eq!(
        unquote_local_image_path("file:///Users/test/a.png"),
        "/Users/test/a.png"
    );
}

#[test]
fn first_latex_in_text_extracts_display_bracket_and_inline_math() {
    use super::helpers::first_latex_in_text;

    assert_eq!(
        first_latex_in_text("前文 $$E = mc^2$$ 后文").as_deref(),
        Some("E = mc^2")
    );
    assert_eq!(
        first_latex_in_text("行内 $a^2 + b^2 = c^2$ 结束").as_deref(),
        Some("a^2 + b^2 = c^2")
    );
    assert_eq!(
        first_latex_in_text("没有公式的纯文本"),
        None
    );
}

#[test]
fn structured_markdown_and_fence_helpers_behave_consistently() {
    use super::helpers::{
        format_commas, format_compact_bytes, is_structured_multiline_markdown,
        starts_with_fence_marker, strip_trailing_closing_fence, truncate,
    };

    assert!(is_structured_multiline_markdown("# Title\n\nBody"));
    assert!(is_structured_multiline_markdown("| A | B |\n| --- | --- |\n| 1 | 2 |"));
    assert!(!is_structured_multiline_markdown("single plain line"));

    assert!(starts_with_fence_marker("```rust"));
    assert!(starts_with_fence_marker("~~~python"));
    assert!(!starts_with_fence_marker("plain text"));

    assert_eq!(
        strip_trailing_closing_fence("fn main() {}\n```"),
        "fn main() {}"
    );
    assert_eq!(format_commas(1_234_567), "1,234,567");
    assert_eq!(format_compact_bytes(512), "512 B");
    assert!(format_compact_bytes(2048).contains("KB"));
    assert_eq!(truncate("你好世界Rust", 4), "你好世界…");
    assert_eq!(truncate("短文本", 10), "短文本");
}

#[test]
fn split_wrap_chunks_respects_utf8_boundaries_and_max_chars() {
    use super::helpers::split_wrap_chunks;

    let s = "一二三四五六七八九十";
    let chunks = split_wrap_chunks(s, 4);
    assert_eq!(chunks, vec!["一二三四", "五六七八", "九十"]);
    assert_eq!(split_wrap_chunks("", 4), vec![""]);
}

#[test]
fn table_grid_parses_mutates_and_serializes_aligned_gfm_markdown() {
    use super::table_editor::{TableAlign, TableGrid};

    let raw = "| 特性 | 状态 | 备注 |\n| :--- | :---: | ---: |\n| 表格 | ✅ | 100 |\n| 公式 | ✅ | 200 |";
    let mut grid = TableGrid::from_markdown(raw).expect("parse gfm table");
    assert_eq!(grid.col_count(), 3);
    assert_eq!(grid.total_rows(), 3);
    assert_eq!(grid.alignments, vec![TableAlign::Left, TableAlign::Center, TableAlign::Right]);
    assert_eq!(grid.cell(0, 0), "特性");
    assert_eq!(grid.cell(2, 2), "200");

    let new_r = grid.add_row(2);
    grid.set_cell(new_r, 0, "Mermaid".to_owned());
    grid.set_cell(new_r, 1, "A|B".to_owned());
    grid.move_row(3, -1);
    assert_eq!(grid.cell(2, 0), "Mermaid");

    let new_c = grid.add_col(2);
    grid.cycle_align(new_c);
    assert_eq!(grid.alignments[new_c], TableAlign::Center);

    let out = grid.to_markdown();
    assert!(out.contains("| :--- | :---: | ---: | :---: |"));
    assert!(out.contains("A\\|B"));
    assert!(out.contains("Mermaid"));
}

#[test]
fn dialog_filename_sanitization_and_markdown_extension_guards() {
    use std::path::PathBuf;

    use super::helpers::{ensure_markdown_extension, sanitize_dialog_file_name};

    assert_eq!(
        sanitize_dialog_file_name("report:2026/Q1*?.md", "untitled.md"),
        "report_2026_Q1__.md"
    );
    assert_eq!(sanitize_dialog_file_name("   ... ", "untitled.md"), "untitled.md");
    assert_eq!(
        ensure_markdown_extension(PathBuf::from("/tmp/my_note")),
        PathBuf::from("/tmp/my_note.md")
    );
    assert_eq!(
        ensure_markdown_extension(PathBuf::from("/tmp/my_note.markdown")),
        PathBuf::from("/tmp/my_note.markdown")
    );
    assert_eq!(
        ensure_markdown_extension(PathBuf::from("/tmp/readme.txt")),
        PathBuf::from("/tmp/readme.txt")
    );
}
