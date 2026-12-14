//! 可视化 Markdown 表格编辑器（单元格直编、增删行列、上下移行、列对齐切换与规范 GFM 原子写回）。

#![allow(unused_imports)]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::base::{v_virtual_list, VirtualListScrollHandle};
use gpui_kit::component::input::{
    Enter, Escape, IndentInline, Input, InputState, MoveDown, MoveLeft, MoveRight, MoveUp, Paste,
    Redo, Textarea, TextareaState, Undo,
};
use gpui_kit::component::theme::{Theme as KitTheme, ThemeMode};
use gpui_kit::component::{Icon, IconName, Sizable};
use gpui_kit::*;
use lru::LruCache;

use crate::document::{Document, HeadingEntry};
use crate::file_io::{self, FolderEntry};
use crate::formatting::{self, BlockFormat, BlockOutcome, InlineFormat};
use crate::image_engine::{self, DecodedImage, ImageMeta, ImageQuality, ImageSource};
use crate::markdown::{self, InlineItem, ListMarker, RichBlock, RichNode, SpanStyle};
use crate::settings::{self, AppSettings, ChinaMirrorId, ImageBedProvider, UpdateChannelMode};
use crate::syntax;
use crate::theme::Theme;
use crate::typst_engine::{self, RenderedFormula};
use crate::updater::{self, DownloadProgress, UpdateCheckOutcome, VerifiedUpdateInfo};
use crate::uploader;

use super::helpers::*;
use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TableAlign {
    Left,
    Center,
    Right,
}

impl TableAlign {
    pub(super) fn cycle(self) -> Self {
        match self {
            Self::Left => Self::Center,
            Self::Center => Self::Right,
            Self::Right => Self::Left,
        }
    }

    pub(super) fn marker(self) -> &'static str {
        match self {
            Self::Left => ":---",
            Self::Center => ":---:",
            Self::Right => "---:",
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Left => "左对齐",
            Self::Center => "居中",
            Self::Right => "右对齐",
        }
    }
}

/// 纯数据 GFM 表格模型，可独立单测并无损序列化回 Markdown。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TableGrid {
    pub(super) headers: Vec<String>,
    pub(super) alignments: Vec<TableAlign>,
    pub(super) rows: Vec<Vec<String>>,
}

impl TableGrid {
    pub(super) fn from_markdown(raw: &str) -> Option<Self> {
        let pipe_lines: Vec<&str> = raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && l.contains('|'))
            .collect();
        if pipe_lines.is_empty() {
            return None;
        }
        let split_cells = |line: &str| -> Vec<String> {
            let trimmed = line.trim();
            let inner = trimmed
                .strip_prefix('|')
                .unwrap_or(trimmed);
            let inner = inner.strip_suffix('|').unwrap_or(inner);
            let mut cells = Vec::new();
            let mut cur = String::new();
            let mut chars = inner.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\\' && chars.peek() == Some(&'|') {
                    cur.push('|');
                    chars.next();
                } else if c == '|' {
                    cells.push(cur.trim().to_owned());
                    cur.clear();
                } else {
                    cur.push(c);
                }
            }
            cells.push(cur.trim().to_owned());
            cells
        };

        let headers = split_cells(pipe_lines[0]);
        if headers.is_empty() {
            return None;
        }
        let mut col_count = headers.len();
        let mut alignments = vec![TableAlign::Left; col_count];
        let mut data_start = 1usize;

        if let Some(sep_line) = pipe_lines.get(1) {
            let sep_cells = split_cells(sep_line);
            let looks_like_sep = !sep_cells.is_empty()
                && sep_cells.iter().all(|c| {
                    let t = c.trim();
                    !t.is_empty() && t.bytes().all(|b| matches!(b, b'-' | b':' | b' '))
                        && t.contains('-')
                });
            if looks_like_sep {
                col_count = col_count.max(sep_cells.len());
                alignments = (0..col_count)
                    .map(|i| {
                        let t = sep_cells.get(i).map(|s| s.trim()).unwrap_or("---");
                        match (t.starts_with(':'), t.ends_with(':')) {
                            (true, true) => TableAlign::Center,
                            (false, true) => TableAlign::Right,
                            _ => TableAlign::Left,
                        }
                    })
                    .collect();
                data_start = 2;
            }
        }

        let mut rows = Vec::new();
        for line in pipe_lines.iter().skip(data_start) {
            let mut row = split_cells(line);
            col_count = col_count.max(row.len());
            row.resize(col_count, String::new());
            rows.push(row);
        }

        let mut norm_headers = headers;
        norm_headers.resize(col_count, String::new());
        alignments.resize(col_count, TableAlign::Left);
        for r in &mut rows {
            r.resize(col_count, String::new());
        }
        if rows.is_empty() {
            rows.push(vec![String::new(); col_count]);
        }

        Some(Self {
            headers: norm_headers,
            alignments,
            rows,
        })
    }

    pub(super) fn col_count(&self) -> usize {
        self.headers.len().max(1)
    }

    pub(super) fn total_rows(&self) -> usize {
        1 + self.rows.len()
    }

    pub(super) fn cell(&self, row: usize, col: usize) -> &str {
        if row == 0 {
            self.headers.get(col).map(String::as_str).unwrap_or("")
        } else {
            self.rows
                .get(row - 1)
                .and_then(|r| r.get(col))
                .map(String::as_str)
                .unwrap_or("")
        }
    }

    pub(super) fn set_cell(&mut self, row: usize, col: usize, value: String) {
        if row == 0 {
            if let Some(c) = self.headers.get_mut(col) {
                *c = value;
            }
        } else if let Some(c) = self.rows.get_mut(row - 1).and_then(|r| r.get_mut(col)) {
            *c = value;
        }
    }

    pub(super) fn add_row(&mut self, after_row: usize) -> usize {
        let cols = self.col_count();
        let insert_idx = after_row.min(self.rows.len());
        self.rows.insert(insert_idx, vec![String::new(); cols]);
        insert_idx + 1
    }

    pub(super) fn delete_row(&mut self, row: usize) -> usize {
        if row == 0 || self.rows.len() <= 1 {
            return row;
        }
        let body_idx = (row - 1).min(self.rows.len() - 1);
        self.rows.remove(body_idx);
        (body_idx + 1).min(self.rows.len())
    }

    pub(super) fn move_row(&mut self, row: usize, delta: isize) -> usize {
        if row == 0 || self.rows.len() <= 1 {
            return row;
        }
        let idx = row - 1;
        let target = idx as isize + delta;
        if target < 0 || target as usize >= self.rows.len() {
            return row;
        }
        let target_u = target as usize;
        self.rows.swap(idx, target_u);
        target_u + 1
    }

    pub(super) fn add_col(&mut self, after_col: usize) -> usize {
        let insert_at = (after_col + 1).min(self.headers.len());
        self.headers
            .insert(insert_at, format!("列 {}", self.headers.len() + 1));
        self.alignments.insert(insert_at, TableAlign::Left);
        for row in &mut self.rows {
            row.insert(insert_at, String::new());
        }
        insert_at
    }

    pub(super) fn delete_col(&mut self, col: usize) -> usize {
        if self.headers.len() <= 1 {
            return 0;
        }
        let rm = col.min(self.headers.len() - 1);
        self.headers.remove(rm);
        if rm < self.alignments.len() {
            self.alignments.remove(rm);
        }
        for row in &mut self.rows {
            if rm < row.len() {
                row.remove(rm);
            }
        }
        rm.min(self.headers.len() - 1)
    }

    pub(super) fn cycle_align(&mut self, col: usize) {
        if let Some(a) = self.alignments.get_mut(col) {
            *a = a.cycle();
        }
    }

    pub(super) fn to_markdown(&self) -> String {
        let cols = self.col_count();
        let format_row = |cells: &[String]| -> String {
            let mut line = String::from("|");
            for ci in 0..cols {
                let txt = cells.get(ci).map(String::as_str).unwrap_or("");
                line.push(' ');
                line.push_str(&escape_gfm_cell(txt.trim()));
                line.push_str(" |");
            }
            line
        };

        let mut lines = Vec::with_capacity(self.rows.len() + 2);
        lines.push(format_row(&self.headers));
        let mut sep = String::from("|");
        for ci in 0..cols {
            let a = self.alignments.get(ci).copied().unwrap_or(TableAlign::Left);
            sep.push(' ');
            sep.push_str(a.marker());
            sep.push_str(" |");
        }
        lines.push(sep);
        for r in &self.rows {
            lines.push(format_row(r));
        }
        lines.join("\n")
    }
}

pub(super) struct TableEditorState {
    pub(super) block_ix: usize,
    pub(super) grid: TableGrid,
    pub(super) sel_row: usize,
    pub(super) sel_col: usize,
    pub(super) last_cell_text: String,
}

impl EditorView {
    pub(super) fn open_table_editor(
        &mut self,
        block_ix: usize,
        headers: &[Vec<InlineItem>],
        rows: &[Vec<Vec<InlineItem>>],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if block_ix >= self.doc.block_count() {
            return;
        }
        self.commit_active_block(None, cx);
        let raw = self.doc.edit_text(block_ix);
        let fallback_md = table_markdown_for_copy(&raw, headers, rows);
        let grid = TableGrid::from_markdown(&fallback_md).unwrap_or_else(|| TableGrid {
            headers: vec!["列 1".to_owned(), "列 2".to_owned()],
            alignments: vec![TableAlign::Left, TableAlign::Left],
            rows: vec![vec![String::new(), String::new()]],
        });
        let first_val = grid.cell(0, 0).to_owned();
        self.table_cell_input.update(cx, |s, cx| {
            s.set_value(first_val.clone(), window, cx);
        });
        let handle = self.table_cell_input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        self.table_editor = Some(TableEditorState {
            block_ix,
            grid,
            sel_row: 0,
            sel_col: 0,
            last_cell_text: first_val,
        });
        self.open_menu = None;
        cx.notify();
    }

    pub(super) fn select_table_cell(
        &mut self,
        row: usize,
        col: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(ed) = self.table_editor.as_mut() else {
            return;
        };
        let cur_val = self.table_cell_input.read(cx).value().replace(['\n', '\r'], " ");
        ed.grid.set_cell(ed.sel_row, ed.sel_col, cur_val);
        ed.sel_row = row.min(ed.grid.total_rows().saturating_sub(1));
        ed.sel_col = col.min(ed.grid.col_count().saturating_sub(1));
        let next_val = ed.grid.cell(ed.sel_row, ed.sel_col).to_owned();
        ed.last_cell_text = next_val.clone();
        self.table_cell_input.update(cx, |s, cx| {
            s.set_value(next_val, window, cx);
        });
        let handle = self.table_cell_input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn sync_table_cell_input_in_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.table_editor.is_none() {
            return;
        }
        let raw = self.table_cell_input.read(cx).value().to_string();
        if raw.contains('\n') || raw.contains('\r') {
            let cleaned = raw.replace(['\n', '\r'], "");
            let next_target = self.table_editor.as_mut().map(|ed| {
                ed.grid.set_cell(ed.sel_row, ed.sel_col, cleaned.clone());
                ed.last_cell_text = cleaned.clone();
                let next_row = (ed.sel_row + 1) % ed.grid.total_rows().max(1);
                (next_row, ed.sel_col)
            });
            self.table_cell_input
                .update(cx, |s, cx| s.set_value(cleaned, window, cx));
            if let Some((next_row, next_col)) = next_target {
                self.select_table_cell(next_row, next_col, window, cx);
            }
            return;
        }
        if let Some(ed) = self.table_editor.as_mut() {
            if raw != ed.last_cell_text {
                ed.grid.set_cell(ed.sel_row, ed.sel_col, raw.clone());
                ed.last_cell_text = raw;
            }
        }
    }

    pub(super) fn commit_table_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut ed) = self.table_editor.take() else {
            return;
        };
        let cur_val = self.table_cell_input.read(cx).value().replace(['\n', '\r'], " ");
        ed.grid.set_cell(ed.sel_row, ed.sel_col, cur_val);
        let md = ed.grid.to_markdown();
        self.commit_block_body(ed.block_ix, &md, cx);
        self.focus_handle.focus(window, cx);
        self.show_toast("✓ 已更新 Markdown 表格（Ctrl+Z 可撤销）", false);
        cx.notify();
    }

    pub(super) fn close_table_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.table_editor.take().is_some() {
            self.focus_handle.focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn table_editor_modal_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let ed = self.table_editor.as_ref()?;
        let t = self.theme();
        let cols = ed.grid.col_count();
        let sel_r = ed.sel_row;
        let sel_c = ed.sel_col;
        let cur_align = ed
            .grid
            .alignments
            .get(sel_c)
            .copied()
            .unwrap_or(TableAlign::Left);

        let mut grid_el = div()
            .w_full()
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .overflow_hidden()
            .flex()
            .flex_col();

        // 表头行 (row = 0)
        let mut hrow = div().w_full().flex().flex_row().bg(rgb(t.bg_table_header));
        for ci in 0..cols {
            if ci > 0 {
                hrow = hrow.child(div().w(px(1.0)).bg(rgb(t.border_hairline)));
            }
            let selected = sel_r == 0 && sel_c == ci;
            let text = ed.grid.cell(0, ci).to_owned();
            let align_badge = ed
                .grid
                .alignments
                .get(ci)
                .copied()
                .unwrap_or(TableAlign::Left)
                .marker();
            hrow = hrow.child(
                div()
                    .id(("tbl-ed-h", ci))
                    .flex_1()
                    .min_w_0()
                    .px(px(8.0))
                    .py(px(7.0))
                    .bg(rgb(if selected {
                        t.accent_soft_bg
                    } else {
                        t.bg_table_header
                    }))
                    .border_1()
                    .border_color(rgb(if selected {
                        t.accent
                    } else {
                        t.bg_table_header
                    }))
                    .cursor_pointer()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(4.0))
                    .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.select_table_cell(0, ci, window, cx);
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.text_primary))
                            .child(if text.is_empty() {
                                "(空表头)".to_owned()
                            } else {
                                truncate(&text, 24)
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(9.0))
                            .text_color(rgb(t.text_muted))
                            .child(align_badge),
                    ),
            );
        }
        grid_el = grid_el.child(hrow);

        // 数据行 (最多展示前 14 行防止弹窗超出视口)
        for (ri, row) in ed.grid.rows.iter().take(14).enumerate() {
            let row_idx = ri + 1;
            let base_bg = if ri % 2 == 1 {
                t.bg_table_alt
            } else {
                t.bg_canvas
            };
            grid_el = grid_el.child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
            let mut rdiv = div().w_full().flex().flex_row().bg(rgb(base_bg));
            for ci in 0..cols {
                if ci > 0 {
                    rdiv = rdiv.child(div().w(px(1.0)).bg(rgb(t.border_hairline)));
                }
                let selected = sel_r == row_idx && sel_c == ci;
                let text = row.get(ci).cloned().unwrap_or_default();
                rdiv = rdiv.child(
                    div()
                        .id(("tbl-ed-c", (row_idx << 8) ^ ci))
                        .flex_1()
                        .min_w_0()
                        .px(px(8.0))
                        .py(px(6.0))
                        .bg(rgb(if selected { t.accent_soft_bg } else { base_bg }))
                        .border_1()
                        .border_color(rgb(if selected { t.accent } else { base_bg }))
                        .cursor_pointer()
                        .text_size(px(11.5))
                        .text_color(rgb(if text.is_empty() {
                            t.text_muted
                        } else {
                            t.text_secondary
                        }))
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.select_table_cell(row_idx, ci, window, cx);
                        }))
                        .child(if text.is_empty() {
                            "—".to_owned()
                        } else {
                            truncate(&text, 28)
                        }),
                );
            }
            grid_el = grid_el.child(rdiv);
        }

        let action_btn = |id: &'static str, label: &'static str, danger: bool| {
            div()
                .id(id)
                .h(px(26.0))
                .px(px(9.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(if danger { t.danger_bg } else { t.bg_code_card }))
                .flex()
                .items_center()
                .text_size(px(10.5))
                .text_color(rgb(if danger { t.danger } else { t.text_primary }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .child(label)
        };

        Some(
            div()
                .id("table-editor-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(t.backdrop_rgba))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                        cx.stop_propagation();
                    }),
                )
                .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.close_table_editor(window, cx);
                }))
                .child(
                    div()
                        .id("table-editor-dialog")
                        .w(px(760.0))
                        .max_w(px(860.0))
                        .rounded(px(12.0))
                        .border_1()
                        .border_color(rgb(t.border_subtle))
                        .bg(rgb(t.bg_elevated))
                        .p(px(18.0))
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                cx.stop_propagation();
                            }),
                        )
                        .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                            cx.stop_propagation();
                        }))
                        // 顶栏
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(px(14.0))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(t.text_primary))
                                                .child(self.tr("可视化表格编辑器", "Visual Table Editor")),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(rgb(t.text_muted))
                                                .child(crate::i18n::tr_owned(
                                                    self.lang(),
                                                    format!(
                                                        "{} 行 × {} 列 · 当前选中 R{} C{}",
                                                        ed.grid.total_rows(),
                                                        cols,
                                                        sel_r,
                                                        sel_c + 1
                                                    ),
                                                    format!(
                                                        "{} rows × {} cols · Selected R{} C{}",
                                                        ed.grid.total_rows(),
                                                        cols,
                                                        sel_r,
                                                        sel_c + 1
                                                    ),
                                                )),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(action_btn("tbl-add-row", self.tr("+ 行", "+ Row"), false).on_click(
                                            cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                let cur = this
                                                    .table_cell_input
                                                    .read(cx)
                                                    .value()
                                                    .replace(['\n', '\r'], " ");
                                                let target = this.table_editor.as_mut().map(|ed| {
                                                    ed.grid.set_cell(ed.sel_row, ed.sel_col, cur);
                                                    let new_r = ed.grid.add_row(ed.sel_row);
                                                    (new_r, ed.sel_col)
                                                });
                                                if let Some((r, c)) = target {
                                                    this.select_table_cell(r, c, window, cx);
                                                }
                                            }),
                                        ))
                                        .child(action_btn("tbl-del-row", self.tr("- 行", "- Row"), true).on_click(
                                            cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                let target = this.table_editor.as_mut().map(|ed| {
                                                    let new_r = ed.grid.delete_row(ed.sel_row);
                                                    (new_r, ed.sel_col)
                                                });
                                                if let Some((r, c)) = target {
                                                    this.select_table_cell(r, c, window, cx);
                                                }
                                            }),
                                        ))
                                        .child(action_btn("tbl-add-col", self.tr("+ 列", "+ Col"), false).on_click(
                                            cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                let cur = this
                                                    .table_cell_input
                                                    .read(cx)
                                                    .value()
                                                    .replace(['\n', '\r'], " ");
                                                let target = this.table_editor.as_mut().map(|ed| {
                                                    ed.grid.set_cell(ed.sel_row, ed.sel_col, cur);
                                                    let new_c = ed.grid.add_col(ed.sel_col);
                                                    (ed.sel_row, new_c)
                                                });
                                                if let Some((r, c)) = target {
                                                    this.select_table_cell(r, c, window, cx);
                                                }
                                            }),
                                        ))
                                        .child(action_btn("tbl-del-col", self.tr("- 列", "- Col"), true).on_click(
                                            cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                let target = this.table_editor.as_mut().map(|ed| {
                                                    let new_c = ed.grid.delete_col(ed.sel_col);
                                                    (ed.sel_row, new_c)
                                                });
                                                if let Some((r, c)) = target {
                                                    this.select_table_cell(r, c, window, cx);
                                                }
                                            }),
                                        ))
                                        .child(action_btn("tbl-up-row", "↑", false).on_click(
                                            cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                let target = this.table_editor.as_mut().map(|ed| {
                                                    let new_r = ed.grid.move_row(ed.sel_row, -1);
                                                    (new_r, ed.sel_col)
                                                });
                                                if let Some((r, c)) = target {
                                                    this.select_table_cell(r, c, window, cx);
                                                }
                                            }),
                                        ))
                                        .child(action_btn("tbl-dn-row", "↓", false).on_click(
                                            cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                let target = this.table_editor.as_mut().map(|ed| {
                                                    let new_r = ed.grid.move_row(ed.sel_row, 1);
                                                    (new_r, ed.sel_col)
                                                });
                                                if let Some((r, c)) = target {
                                                    this.select_table_cell(r, c, window, cx);
                                                }
                                            }),
                                        ))
                                        .child(
                                            action_btn("tbl-align", cur_align.label(), false)
                                                .on_click(cx.listener(
                                                    |this, _ev: &ClickEvent, _window, cx| {
                                                        if let Some(ed) = this.table_editor.as_mut()
                                                        {
                                                            ed.grid.cycle_align(ed.sel_col);
                                                            cx.notify();
                                                        }
                                                    },
                                                )),
                                        ),
                                ),
                        )
                        // 当前单元格直编输入框
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.accent_bar))
                                        .child(if sel_r == 0 {
                                            format!("表头 C{}", sel_c + 1)
                                        } else {
                                            format!("R{sel_r} C{}", sel_c + 1)
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .child(Textarea::new(&self.table_cell_input).h(px(28.0))),
                                ),
                        )
                        // 表格网格预览与点击选格
                        .child(grid_el)
                        // 底部确认栏
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(rgb(t.text_muted))
                                        .child(self.tr(
                                            "点击任意单元格切换编辑 · Enter 自动跳下一行 · Esc 取消",
                                            "Click any cell to edit · Enter moves down · Esc cancels",
                                        )),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .id("tbl-ed-cancel")
                                                .h(px(30.0))
                                                .px(px(12.0))
                                                .rounded(px(6.0))
                                                .border_1()
                                                .border_color(rgb(t.border_hairline))
                                                .bg(rgb(t.bg_code_card))
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.5))
                                                .text_color(rgb(t.text_secondary))
                                                .cursor_pointer()
                                                .on_click(cx.listener(
                                                    |this, _ev: &ClickEvent, window, cx| {
                                                        this.close_table_editor(window, cx);
                                                    },
                                                ))
                                                .child(self.tr("取消", "Cancel")),
                                        )
                                        .child(
                                            div()
                                                .id("tbl-ed-save")
                                                .h(px(30.0))
                                                .px(px(14.0))
                                                .rounded(px(6.0))
                                                .bg(rgb(t.accent))
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xFFFF_FFFF))
                                                .cursor_pointer()
                                                .on_click(cx.listener(
                                                    |this, _ev: &ClickEvent, window, cx| {
                                                        this.commit_table_editor(window, cx);
                                                    },
                                                ))
                                                .child(self.tr("应用并写回表格", "Apply Table")),
                                        ),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}
