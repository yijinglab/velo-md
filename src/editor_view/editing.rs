//! 块级编辑激活/写回、跨块导航、单步撤销重做、围栏补全、查找替换与快捷键。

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

impl EditorView {
    // ------------------------------------------------------------ 块级编辑与操作

    pub(super) fn activate_block(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.vertical_goal_x = None;
        self.activate_block_with_cursor(ix, None, window, cx);
    }

    /// 激活指定块并可选将输入光标精准定位到 `cursor_byte`（UTF-8 字节偏移）。
    pub(super) fn activate_block_with_cursor(
        &mut self,
        ix: usize,
        cursor_byte: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ix >= self.doc.block_count() {
            return;
        }
        if self.active_block == Some(ix) {
            if let Some(pos) = cursor_byte {
                let text = self.input.read(cx).value().to_string();
                let clamped = formatting::clamp_char_boundary(&text, pos.min(text.len()));
                self.input.update(cx, |state, cx| {
                    state.set_selected_range(clamped..clamped, cx);
                });
            }
            let handle = self.input.read(cx).focus_handle(cx);
            handle.focus(window, cx);
            cx.notify();
            return;
        }
        self.commit_active_block_with_span(None, cx);
        if ix >= self.doc.block_count() {
            return;
        }

        let text = self.doc.edit_text(ix);
        let clamped_cursor =
            cursor_byte.map(|pos| formatting::clamp_char_boundary(&text, pos.min(text.len())));
        self.clear_canvas_selection();

        let active_h = if self.view_mode == ViewMode::Source {
            self.source_editor_and_row_height(ix, &text, self.last_source_content_w)
                .1
        } else {
            let base_h = self.base_heights.get(ix).copied().unwrap_or(38.0);
            let disp_h = self.display_height_for(ix, base_h);
            let lines = text.split('\n').count().max(1);
            let math_extra = if first_latex_in_text(&text).is_some() {
                46.0
            } else {
                0.0
            };
            ((lines as f32) * 21.0 + 96.0 + math_extra)
                .clamp(128.0, 680.0)
                .max(disp_h.min(680.0))
        };

        let placeholder = if self.view_mode == ViewMode::Source {
            ""
        } else {
            "输入 Markdown 正文、代码块或 $LaTeX$ 公式（Esc 完成，Ctrl+Enter 新建下一段）"
        };

        let init_cursor = clamped_cursor.unwrap_or(text.len());
        let init_text_for_hist = text.clone();
        // 用 `&mut *window` 重借用，避免 `&mut Window` 被闭包移走。
        self.input.update(cx, |state, cx| {
            state.set_placeholder(placeholder, &mut *window, cx);
            state.set_value(text, &mut *window, cx);
            if let Some(pos) = clamped_cursor {
                state.set_selected_range(pos..pos, cx);
            }
        });

        self.active_block = Some(ix);
        self.selected_block = Some(ix);
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        self.reset_active_history(ix, init_text_for_hist, init_cursor);
        self.set_item_height(ix, active_h);

        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    /// 写回当前激活块并返回 `(原块下标, 写回后块数)`；
    /// 若存在块内多次原子操作，按步骤链逐条压入 `Document::history`，确保跨提交撤销依然每次仅退一步。
    pub(super) fn commit_active_block_with_span(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Option<(usize, usize)> {
        self.sync_active_draft_history(cx);
        let ix = self.active_block.take()?;
        let hist = self.active_history.take();
        self.fence_popup = None;
        self.dismissed_fence_key = None;

        let raw_value = self.input.read(cx).value().to_string();
        let raw = self.doc.block_text(ix);
        let body = raw.trim_end_matches(&['\n', '\r'][..]);

        // 未改动快路径：跨块上下方向键游走时零 Rope 写入、零缓存清空、零大纲重扫。
        if raw_value == body {
            let disp_h = if self.view_mode == ViewMode::Source {
                self.source_editor_and_row_height(ix, body, self.last_source_content_w)
                    .1
            } else {
                let h = self.base_heights.get(ix).copied().unwrap_or(38.0);
                self.display_height_for(ix, h)
            };
            self.set_item_height(ix, disp_h);
            self.selected_block = Some(ix.min(self.doc.block_count().saturating_sub(1)));
            if let Some(w) = window {
                self.focus_handle.focus(w, cx);
            }
            cx.notify();
            return Some((ix, 1));
        }

        // 已编辑的独立单行公式块（如 `$$E=mc^2$$`）自动规范化为标准三行源码形式 `"$$\nE=mc^2\n$$"`。
        let value = formatting::normalize_standalone_display_math(&raw_value);
        let separator = &raw[body.len()..];
        let suffix = if separator.is_empty() { "\n\n" } else { separator };
        let new_text = format!("{value}{suffix}");

        // 构造原子步骤写回序列：保留本次编辑会话中每一步（含最终规范化态），供 Ctrl+Z 逐步回退。
        let mut step_payloads: Vec<String> = Vec::new();
        if let Some(h) = hist.filter(|h| h.block_ix == ix && h.cursor_idx > 0) {
            for step in h.steps.iter().skip(1).take(h.cursor_idx) {
                let payload = format!("{}{suffix}", step.text);
                if step_payloads.last().map(|s| s.as_str()) != Some(payload.as_str()) {
                    step_payloads.push(payload);
                }
            }
        }
        if step_payloads.last().map(|s| s.as_str()) != Some(new_text.as_str()) {
            step_payloads.push(new_text.clone());
        }

        let maybe_heading =
            text_may_contain_heading(&raw) || text_may_contain_heading(&new_text);

        let new_blocks = if let Some(edit) = self.doc.replace_block_with_steps(ix, &step_payloads) {
            self.splice_heights(ix, 1, edit.new_blocks);
            self.parsed_cache.clear();
            self.refresh_headings_after_edit(ix, 1, edit.new_blocks, maybe_heading);
            // 若提交后的块包含公式，尝试同步测一次 LRU 命中耗时，实时反馈到顶栏 HUD。
            if let Some(latex) = first_latex_in_text(&new_text) {
                let display = new_text.contains("$$");
                if let Some(hit) = typst_engine::lookup_cached(
                    &latex,
                    display,
                    self.last_scale_factor,
                    self.dark,
                ) {
                    self.last_typst_warm_ms = Some(hit.compile_ms);
                }
            }
            let landed = if edit.new_blocks == 0 {
                ix.saturating_sub(1)
            } else {
                ix + edit.new_blocks - 1
            };
            self.selected_block = Some(landed.min(self.doc.block_count().saturating_sub(1)));
            edit.new_blocks
        } else {
            // 极端兜底：恢复旧高度。
            let h = self.base_heights.get(ix).copied().unwrap_or(38.0);
            let disp_h = self.display_height_for(ix, h);
            self.set_item_height(ix, disp_h);
            1
        };

        if let Some(w) = window {
            self.focus_handle.focus(w, cx);
        }
        cx.notify();
        Some((ix, new_blocks))
    }

    /// 写回当前激活块，保留该块原有的空行分隔符；完成后按需恢复根节点焦点。
    pub(super) fn commit_active_block(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) -> Option<usize> {
        self.commit_active_block_with_span(window, cx)
            .map(|(ix, _)| ix)
    }

    /// 仅当目标块临近或越出当前可视窗口边缘时柔和滚动，避免视口内跨块游走产生画面跳动。
    pub(super) fn ensure_block_visible_for_nav(&mut self, target_ix: usize, moving_down: bool) {
        let v_start = self.visible_window.0.load(Ordering::Relaxed);
        let v_end = self.visible_window.1.load(Ordering::Relaxed);
        if moving_down {
            if target_ix + 2 >= v_end || target_ix < v_start {
                self.scroll_handle
                    .scroll_to_item(target_ix, ScrollStrategy::Bottom);
            }
        } else if target_ix <= v_start + 1 || target_ix >= v_end {
            self.scroll_handle
                .scroll_to_item(target_ix, ScrollStrategy::Top);
        }
    }

    /// 跨块上下方向键游走：
    /// - 仅当光标位于当前块真正的第一视觉行（按 `↑`）或最后视觉行（按 `↓`）时跨块；
    /// - 优先读取 `TextareaState::range_to_bounds` 实际排版坐标以精确支持软折行段落，
    ///   首帧未排版（如长按连发）时回退至 `source_visual_lines` 确定性折行模型；
    /// - IME 组合输入期间或存在选区时一律放行给输入法 / 原生文本框。
    pub(super) fn try_cross_block_vertical_move(
        &mut self,
        dir: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .last_cross_block_nav_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(10))
        {
            return true;
        }
        let Some(ix) = self.active_block else {
            return false;
        };

        let (avail_w, font_px) = if self.view_mode == ViewMode::Source {
            (self.last_source_content_w, self.source_metrics().0)
        } else {
            ((self.last_preview_content_w - 40.0).max(120.0), 13.5)
        };

        let (at_boundary, col_x, at_row_end, may_split) = {
            let state = self.input.read(cx);
            if state.is_composing() {
                return false;
            }
            let sel = state.selected_range();
            if sel.start != sel.end {
                return false;
            }
            let val = state.value().to_string();
            let len = val.len();
            let cursor = formatting::clamp_char_boundary(&val, sel.start.min(len));
            let vlines = Self::source_visual_lines(&val, avail_w, font_px);
            let row_idx = Self::visual_row_for_cursor(&vlines, cursor);
            let row_end = vlines[row_idx].end;
            let row_at_end = cursor >= row_end;
            let has_blank_split = val.contains("\n\n") || val.contains("\r\n\r\n");

            if let (Some(cb), Some(fb), Some(lb)) = (
                state.range_to_bounds(&(cursor..cursor)),
                state.range_to_bounds(&(0..0)),
                state.range_to_bounds(&(len..len)),
            ) {
                let lh = state
                    .line_height()
                    .map(|p| p.as_f32())
                    .unwrap_or(20.0)
                    .max(10.0);
                let cy = cb.origin.y.as_f32();
                let boundary = if dir < 0 {
                    cy <= fb.origin.y.as_f32() + lh * 0.45
                } else {
                    cy >= lb.origin.y.as_f32() - lh * 0.45
                };
                let cx_px = (cb.origin.x.as_f32() - fb.origin.x.as_f32()).max(0.0);
                (boundary, cx_px, row_at_end, has_blank_split)
            } else {
                let boundary = if dir < 0 {
                    row_idx == 0
                } else {
                    row_idx + 1 >= vlines.len()
                };
                let row_start = vlines[row_idx].start.min(cursor);
                let cx_px = Self::visual_width_of_slice(&val[row_start..cursor], font_px);
                (boundary, cx_px, row_at_end, has_blank_split)
            }
        };

        if !at_boundary {
            return false;
        }
        if dir < 0 && ix == 0 {
            return false;
        }
        if dir > 0 && ix + 1 >= self.doc.block_count() && !may_split {
            return false;
        }

        let goal_x = match self.vertical_goal_x {
            Some((gx, at)) if at_row_end && at.elapsed() < Duration::from_millis(1800) => {
                gx.max(col_x)
            }
            _ => col_x,
        };
        self.vertical_goal_x = Some((goal_x, Instant::now()));

        let Some((committed_ix, new_blocks)) = self.commit_active_block_with_span(None, cx) else {
            return false;
        };
        let count = self.doc.block_count();
        if count == 0 {
            return true;
        }

        let target_ix = if dir < 0 {
            if committed_ix == 0 {
                return false;
            }
            committed_ix - 1
        } else {
            let after = committed_ix + new_blocks;
            if after >= count {
                // 已在文档末块：恢复末块编辑态，不丢焦点。
                let last_ix = count - 1;
                let last_len = self.doc.edit_text(last_ix).len();
                self.activate_block_with_cursor(last_ix, Some(last_len), window, cx);
                self.last_cross_block_nav_at = Some(Instant::now());
                return true;
            }
            after
        };

        let target_text = self.doc.edit_text(target_ix);
        let target_vlines = Self::source_visual_lines(&target_text, avail_w, font_px);
        let target_row = if dir < 0 {
            target_vlines.last().cloned().unwrap_or(0..0)
        } else {
            target_vlines.first().cloned().unwrap_or(0..0)
        };
        let target_byte =
            Self::byte_offset_at_visual_x(&target_text, target_row, goal_x, font_px);

        self.ensure_block_visible_for_nav(target_ix, dir > 0);
        self.activate_block_with_cursor(target_ix, Some(target_byte), window, cx);
        self.last_cross_block_nav_at = Some(Instant::now());
        true
    }

    /// 跨块左右方向键游走：在块首按 `←` 跳至上一块末尾，在块尾按 `→` 跳至下一块开头。
    pub(super) fn try_cross_block_horizontal_move(
        &mut self,
        dir: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.vertical_goal_x = None;
        if self
            .last_cross_block_nav_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(10))
        {
            return true;
        }
        let Some(ix) = self.active_block else {
            return false;
        };

        let at_edge = {
            let state = self.input.read(cx);
            if state.is_composing() {
                return false;
            }
            let sel = state.selected_range();
            if sel.start != sel.end {
                return false;
            }
            if dir < 0 {
                sel.start == 0 && ix > 0
            } else {
                let val = state.value();
                sel.start == val.len()
                    && (ix + 1 < self.doc.block_count()
                        || val.contains("\n\n")
                        || val.contains("\r\n\r\n"))
            }
        };
        if !at_edge {
            return false;
        }

        let Some((committed_ix, new_blocks)) = self.commit_active_block_with_span(None, cx) else {
            return false;
        };
        let count = self.doc.block_count();
        if count == 0 {
            return true;
        }

        let (target_ix, target_byte) = if dir < 0 {
            let prev = committed_ix.saturating_sub(1);
            (prev, self.doc.edit_text(prev).len())
        } else {
            let after = committed_ix + new_blocks;
            if after >= count {
                let last = count - 1;
                let end = self.doc.edit_text(last).len();
                self.activate_block_with_cursor(last, Some(end), window, cx);
                self.last_cross_block_nav_at = Some(Instant::now());
                return true;
            }
            (after, 0)
        };

        self.ensure_block_visible_for_nav(target_ix, dir > 0);
        self.activate_block_with_cursor(target_ix, Some(target_byte), window, cx);
        self.last_cross_block_nav_at = Some(Instant::now());
        true
    }

    /// 在 `before` 之前（上方）插入新段落块并立即进入编辑态；`Some(0)` 或 `None` 表示插到文档最顶部。
    pub(super) fn insert_and_edit_before(
        &mut self,
        before: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_canvas_selection();
        let target_ix = if self.active_block.is_some() {
            self.commit_active_block_with_span(None, cx)
                .map(|(ix, _)| ix)
                .or(before)
        } else {
            before
        };
        let new_ix = match target_ix {
            Some(ix) => self.doc.insert_block_before(ix, ""),
            None => self.doc.insert_block_after(None, ""),
        };
        self.splice_heights(new_ix, 0, 1);
        self.parsed_cache.clear();
        self.refresh_headings_after_edit(new_ix, 0, 1, false);
        self.activate_block(new_ix, window, cx);
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
    }

    /// 在 `after` 之后（下方）插入新段落块并立即进入编辑态。
    pub(super) fn insert_and_edit_after(
        &mut self,
        after: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.clear_canvas_selection();
        let base_anchor = if self.active_block.is_some() {
            self.commit_active_block_with_span(None, cx)
                .map(|(ix, count)| {
                    if count == 0 {
                        ix.checked_sub(1)
                    } else {
                        Some(ix + count - 1)
                    }
                })
                .unwrap_or(after)
        } else {
            after.or_else(|| self.doc.block_count().checked_sub(1))
        };
        let new_ix = self.doc.insert_block_after(base_anchor, "");
        self.splice_heights(new_ix, 0, 1);
        self.parsed_cache.clear();
        self.refresh_headings_after_edit(new_ix, 0, 1, false);
        self.activate_block(new_ix, window, cx);
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
    }

    /// 删除当前激活块（支持 `Ctrl+Z` 完整撤销）。
    pub(super) fn delete_active_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_canvas_selection();
        self.active_history = None;
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        let Some(ix) = self.active_block.take() else {
            return;
        };
        let maybe_heading = text_may_contain_heading(&self.doc.block_text(ix));
        let before_count = self.doc.block_count();
        if let Some(edit) = self.doc.delete_block(ix) {
            if before_count <= 1 {
                self.splice_heights(0, 1, edit.new_blocks);
            } else {
                self.splice_heights(ix, 1, edit.new_blocks);
            }
            self.parsed_cache.clear();
            let deleted_ix = if before_count <= 1 { 0 } else { ix };
            self.refresh_headings_after_edit(
                deleted_ix,
                1,
                edit.new_blocks,
                maybe_heading || before_count <= 1,
            );
            self.selected_block = Some(ix.min(self.doc.block_count().saturating_sub(1)));
            self.show_toast("已删除段落块（按 Ctrl/Cmd+Z 可撤销）", false);
        }
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    /// 直接点击任务复选框切换 `- [ ]` / `- [x]`，不打断预览流。
    pub(super) fn toggle_task(&mut self, ix: usize, ordinal: usize, cx: &mut Context<Self>) {
        if self.doc.toggle_task_in_block(ix, ordinal) {
            self.parsed_cache.clear();
            let h = self
                .doc
                .estimate_single_height_with_metrics(ix, self.settings.typography_metrics());
            if let Some(slot) = self.base_heights.get_mut(ix) {
                *slot = h;
            }
            self.set_item_height(ix, h);
            cx.notify();
        }
    }

    /// 历史操作（撤销 / 重做）后刷新派生状态。
    pub(super) fn refresh_after_history(&mut self, cx: &mut Context<Self>) {
        self.active_block = None;
        self.active_history = None;
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        self.clear_canvas_selection();
        self.parsed_cache.clear();
        self.refresh_headings();
        self.rebuild_all_heights();
        cx.notify();
    }

    // ------------------------------------------------------------ 细粒度单步撤销 / 重做与围栏智能补全

    pub(super) fn reset_active_history(&mut self, ix: usize, initial_text: String, cursor: usize) {
        self.active_history = Some(ActiveBlockHistory {
            block_ix: ix,
            steps: vec![DraftStep {
                text: initial_text,
                cursor,
                kind: AtomicEditKind::Discrete,
                run_chars: 0,
                at: Instant::now(),
            }],
            cursor_idx: 0,
            edited_fence_line: None,
        });
    }

    /// 显式记入一条不可合并的独立原子操作（粘贴、格式化、围栏自动闭合、代码语言补全等）。
    pub(super) fn record_active_discrete_step(&mut self, text: String, cursor: usize) {
        let Some(ix) = self.active_block else {
            return;
        };
        let now = Instant::now();
        match self.active_history.as_mut() {
            Some(h) if h.block_ix == ix => {
                if h.steps[h.cursor_idx].text == text {
                    h.steps[h.cursor_idx].cursor = cursor;
                    return;
                }
                h.steps.truncate(h.cursor_idx + 1);
                h.steps.push(DraftStep {
                    text,
                    cursor,
                    kind: AtomicEditKind::Discrete,
                    run_chars: 0,
                    at: now,
                });
                if h.steps.len() > 256 {
                    let excess = h.steps.len() - 256;
                    h.steps.drain(1..=excess);
                }
                h.cursor_idx = h.steps.len() - 1;
            }
            _ => {
                self.reset_active_history(ix, text, cursor);
            }
        }
    }

    /// 增量采样当前激活输入框的实时改动，按词/标点/换行/删除边界拆分为细粒度原子撤销步（IME 组合态跳过）。
    pub(super) fn sync_active_draft_history(&mut self, cx: &App) {
        let Some(ix) = self.active_block else {
            return;
        };
        let (live_text, cursor, is_composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.cursor(),
                state.is_composing(),
            )
        };
        if is_composing {
            return;
        }
        let now = Instant::now();
        let needs_init = !matches!(self.active_history.as_ref(), Some(h) if h.block_ix == ix);
        if needs_init {
            let saved = self.doc.edit_text(ix);
            self.reset_active_history(ix, saved, 0);
        }
        let Some(h) = self.active_history.as_mut() else {
            return;
        };
        if h.steps[h.cursor_idx].text == live_text {
            h.steps[h.cursor_idx].cursor = cursor;
            return;
        }

        let prev_text = h.steps[h.cursor_idx].text.clone();
        let (kind, delta_chars) = classify_draft_edit(&prev_text, &live_text);

        // 若此次编辑发生在开头的 ```` ``` ```` 围栏行上，标记行首以便已有闭合代码块也能弹出语言补全。
        let line_start = line_bounds_at(&live_text, cursor).0;
        let line_end = line_bounds_at(&live_text, cursor).1;
        let line_trimmed = live_text[line_start..line_end].trim_start();
        if line_trimmed.starts_with("```") {
            h.edited_fence_line = Some(line_start);
        } else if h.edited_fence_line == Some(line_start) {
            h.edited_fence_line = None;
        }

        let at_tip = h.cursor_idx + 1 == h.steps.len();
        let prev_step = &h.steps[h.cursor_idx];
        let elapsed_ms = now.saturating_duration_since(prev_step.at).as_millis();
        let can_coalesce = at_tip
            && h.cursor_idx > 0
            && match (prev_step.kind, kind) {
                (AtomicEditKind::TypingWord, AtomicEditKind::TypingWord) => {
                    elapsed_ms <= 480 && prev_step.run_chars + delta_chars <= 14
                }
                (AtomicEditKind::Delete, AtomicEditKind::Delete) => {
                    elapsed_ms <= 420 && delta_chars <= 1 && prev_step.run_chars + delta_chars <= 10
                }
                (AtomicEditKind::WhitespaceOrPunct, AtomicEditKind::WhitespaceOrPunct) => {
                    elapsed_ms <= 280 && delta_chars <= 1 && prev_step.run_chars + delta_chars <= 4
                }
                _ => false,
            };

        if can_coalesce {
            let cur = &mut h.steps[h.cursor_idx];
            cur.text = live_text;
            cur.cursor = cursor;
            cur.run_chars += delta_chars;
            cur.at = now;
        } else {
            h.steps.truncate(h.cursor_idx + 1);
            h.steps.push(DraftStep {
                text: live_text,
                cursor,
                kind,
                run_chars: delta_chars,
                at: now,
            });
            if h.steps.len() > 256 {
                let excess = h.steps.len() - 256;
                h.steps.drain(1..=excess);
            }
            h.cursor_idx = h.steps.len() - 1;
        }
    }

    pub(super) fn active_in_block_undo_steps(&self, cx: &App) -> usize {
        let Some(ix) = self.active_block else {
            return 0;
        };
        let Some(h) = self.active_history.as_ref().filter(|h| h.block_ix == ix) else {
            return 0;
        };
        let extra = usize::from(self.input.read(cx).value().as_ref() != h.steps[h.cursor_idx].text);
        h.cursor_idx + extra
    }

    pub(super) fn can_undo_any(&self, cx: &App) -> bool {
        self.active_in_block_undo_steps(cx) > 0 || self.doc.history.can_undo()
    }

    pub(super) fn can_redo_any(&self) -> bool {
        let in_block = self
            .active_block
            .and_then(|ix| self.active_history.as_ref().filter(|h| h.block_ix == ix))
            .is_some_and(|h| h.cursor_idx + 1 < h.steps.len());
        in_block || self.doc.history.can_redo()
    }

    pub(super) fn total_undo_depth(&self, cx: &App) -> usize {
        self.doc.history.depth() + self.active_in_block_undo_steps(cx)
    }

    /// 统一单步撤销入口（覆盖 `Ctrl/Cmd+Z`、工具栏、编辑菜单，同时打通块内单步与跨块单步）。
    pub(super) fn perform_undo(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.welcome {
            return false;
        }
        self.sync_active_draft_history(cx);

        // 1) 优先在当前激活块内仅撤销 1 步（保留编辑焦点与精准光标，不退出编辑态）。
        if let Some(ix) = self.active_block {
            if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
                if h.cursor_idx > 0 {
                    h.cursor_idx -= 1;
                    let target_text = h.steps[h.cursor_idx].text.clone();
                    let target_cursor = formatting::clamp_char_boundary(
                        &target_text,
                        h.steps[h.cursor_idx].cursor.min(target_text.len()),
                    );
                    self.fence_popup = None;
                    self.dismissed_fence_key = None;
                    self.input.update(cx, |state, cx| {
                        state.set_value(target_text.clone(), &mut *window, cx);
                        state.set_selected_range(target_cursor..target_cursor, cx);
                    });
                    self.update_active_row_height_for_text(ix, &target_text);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                    self.show_toast("已撤销上一步操作", false);
                    cx.notify();
                    return true;
                }
            }
            // 当前块已回退到刚进入该块时的初态 -> 提交空改动并平滑衔接撤销文档历史中的上一步。
            self.commit_active_block(None, cx);
        }

        let target_ix = self.doc.history.peek_undo_index();
        if self.doc.undo() {
            self.refresh_after_history(cx);
            if let Some(tix) = target_ix {
                let clamped = tix.min(self.doc.block_count().saturating_sub(1));
                self.selected_block = Some(clamped);
                self.scroll_handle
                    .scroll_to_item(clamped, ScrollStrategy::Center);
                if self.view_mode == ViewMode::Source && self.doc.block_count() > 0 {
                    let end_off = self.doc.edit_text(clamped).len();
                    self.activate_block_with_cursor(clamped, Some(end_off), window, cx);
                }
            }
            self.show_toast("已撤销上一步修改", false);
            cx.notify();
            return true;
        }
        false
    }

    /// 统一单步重做入口（覆盖 `Ctrl/Cmd+Y`、`Ctrl/Cmd+Shift+Z`、工具栏、编辑菜单）。
    pub(super) fn perform_redo(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.welcome {
            return false;
        }
        self.sync_active_draft_history(cx);

        if let Some(ix) = self.active_block {
            if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
                if h.cursor_idx + 1 < h.steps.len() {
                    h.cursor_idx += 1;
                    let target_text = h.steps[h.cursor_idx].text.clone();
                    let target_cursor = formatting::clamp_char_boundary(
                        &target_text,
                        h.steps[h.cursor_idx].cursor.min(target_text.len()),
                    );
                    self.fence_popup = None;
                    self.dismissed_fence_key = None;
                    self.input.update(cx, |state, cx| {
                        state.set_value(target_text.clone(), &mut *window, cx);
                        state.set_selected_range(target_cursor..target_cursor, cx);
                    });
                    self.update_active_row_height_for_text(ix, &target_text);
                    let handle = self.input.read(cx).focus_handle(cx);
                    handle.focus(window, cx);
                    self.show_toast("已重做下一步操作", false);
                    cx.notify();
                    return true;
                }
            }
            if self.doc.history.can_redo() {
                self.commit_active_block(None, cx);
            }
        }

        let target_ix = self.doc.history.peek_redo_index();
        if self.doc.redo() {
            self.refresh_after_history(cx);
            if let Some(tix) = target_ix {
                let clamped = tix.min(self.doc.block_count().saturating_sub(1));
                self.selected_block = Some(clamped);
                self.scroll_handle
                    .scroll_to_item(clamped, ScrollStrategy::Center);
                if self.view_mode == ViewMode::Source && self.doc.block_count() > 0 {
                    let end_off = self.doc.edit_text(clamped).len();
                    self.activate_block_with_cursor(clamped, Some(end_off), window, cx);
                }
            }
            self.show_toast("已重做修改", false);
            cx.notify();
            return true;
        }
        false
    }

    pub(super) fn update_active_row_height_for_text(&mut self, ix: usize, text: &str) {
        let active_h = if self.view_mode == ViewMode::Source {
            self.source_editor_and_row_height(ix, text, self.last_source_content_w)
                .1
        } else {
            let lines = text.split('\n').count().max(1);
            let base_h = self.base_heights.get(ix).copied().unwrap_or(128.0);
            let disp_h = self.display_height_for(ix, base_h);
            let math_extra = if first_latex_in_text(text).is_some() {
                46.0
            } else {
                0.0
            };
            ((lines as f32) * 21.0 + 96.0 + math_extra)
                .clamp(128.0, 680.0)
                .max(disp_h.min(680.0))
        };
        self.set_item_height(ix, active_h);
    }

    pub(super) fn dedup_active_key_intercept(&mut self) -> bool {
        if self
            .last_key_intercept_at
            .is_some_and(|t| t.elapsed() < Duration::from_millis(16))
        {
            return true;
        }
        self.last_key_intercept_at = Some(Instant::now());
        false
    }

    pub(super) fn try_intercept_active_undo(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.perform_undo(window, cx);
        true
    }

    pub(super) fn try_intercept_active_redo(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.perform_redo(window, cx);
        true
    }

    /// 实时同步代码块语言自动补全浮层（当光标位于开头的 ```` ``` ```` 或 ```` ```b ```` 行时触发）。
    pub(super) fn sync_fence_completion_popup(&mut self, cx: &App) {
        let Some(ix) = self.active_block else {
            self.fence_popup = None;
            return;
        };
        if self.settings_open
            || self.help_open
            || self.about_open
            || self.search_open
            || self.pending_action.is_some()
            || self.formula_modal.is_some()
            || self.image_modal.is_some()
        {
            self.fence_popup = None;
            return;
        }

        let (text, sel, composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.selected_range(),
                state.is_composing(),
            )
        };
        if composing || sel.start != sel.end {
            self.fence_popup = None;
            return;
        }
        let cursor = formatting::clamp_char_boundary(&text, sel.start.min(text.len()));
        let edited_line = self
            .active_history
            .as_ref()
            .filter(|h| h.block_ix == ix)
            .and_then(|h| h.edited_fence_line);

        let Some((line_start, line_end, prefix, is_unclosed)) =
            detect_opening_code_fence_at_cursor(&text, cursor)
        else {
            self.fence_popup = None;
            return;
        };

        // 对已经闭合的既有代码块，仅在用户主动编辑开头围栏行且有非空前缀时弹出，绝不干扰方向键浏览。
        let allow_popup = is_unclosed || (edited_line == Some(line_start) && !prefix.is_empty());
        if !allow_popup {
            self.fence_popup = None;
            return;
        }

        if let Some((d_ix, d_ls, ref d_pref)) = self.dismissed_fence_key {
            if d_ix == ix && d_ls == line_start && d_pref == &prefix {
                self.fence_popup = None;
                return;
            }
        }

        let candidates = syntax::complete_code_languages(&prefix);
        if candidates.is_empty() {
            self.fence_popup = None;
            return;
        }

        let selected_idx = match self.fence_popup.as_ref() {
            Some(prev)
                if prev.block_ix == ix
                    && prev.line_start == line_start
                    && prev.prefix == prefix =>
            {
                prev.selected_idx.min(candidates.len().saturating_sub(1))
            }
            _ => 0,
        };

        self.fence_popup = Some(FenceCompletionPopup {
            block_ix: ix,
            line_start,
            line_end,
            prefix,
            candidates,
            selected_idx,
        });
    }

    pub(super) fn try_fence_popup_move(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        self.sync_active_draft_history(cx);
        self.sync_fence_completion_popup(cx);
        let Some((block_ix, line_start, prefix_empty, selected_idx, len)) =
            self.fence_popup.as_ref().map(|p| {
                (
                    p.block_ix,
                    p.line_start,
                    p.prefix.is_empty(),
                    p.selected_idx,
                    p.candidates.len(),
                )
            })
        else {
            return false;
        };
        if len == 0 {
            return false;
        }
        // 仅输入了 ```（前缀为空）且停在首项「纯代码块」时按 ↑，自动收起浮层并放行光标向上移动。
        if delta < 0 && prefix_empty && selected_idx == 0 {
            if let Some(p) = self.fence_popup.take() {
                self.dismissed_fence_key = Some((block_ix, line_start, p.prefix));
            }
            cx.notify();
            return false;
        }
        if self.dedup_active_key_intercept() {
            return true;
        }
        if let Some(popup) = self.fence_popup.as_mut() {
            let n = len as isize;
            popup.selected_idx = ((selected_idx as isize + delta).rem_euclid(n)) as usize;
        }
        cx.notify();
        true
    }

    pub(super) fn try_dismiss_fence_popup(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(popup) = self.fence_popup.take() else {
            return false;
        };
        self.dismissed_fence_key = Some((popup.block_ix, popup.line_start, popup.prefix));
        self.last_key_intercept_at = Some(Instant::now());
        cx.notify();
        true
    }

    pub(super) fn confirm_fence_candidate(
        &mut self,
        candidate_idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ix) = self.active_block else {
            return false;
        };
        let Some(popup) = self.fence_popup.clone() else {
            return false;
        };
        let Some(opt) = popup.candidates.get(candidate_idx) else {
            return false;
        };
        self.sync_active_draft_history(cx);
        let text = self.input.read(cx).value().to_string();
        let cursor = self.input.read(cx).cursor();
        let Some((next_text, next_cursor)) =
            compute_auto_close_on_enter(&text, cursor, Some(opt.id))
        else {
            return false;
        };
        self.fence_popup = None;
        self.dismissed_fence_key = None;
        if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
            h.edited_fence_line = None;
        }
        self.input.update(cx, |state, cx| {
            state.set_value(next_text.clone(), &mut *window, cx);
            state.set_selected_range(next_cursor..next_cursor, cx);
        });
        self.record_active_discrete_step(next_text.clone(), next_cursor);
        self.update_active_row_height_for_text(ix, &next_text);
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
        true
    }

    pub(super) fn try_confirm_fence_popup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.input.read(cx).is_composing() {
            return false;
        }
        let Some(idx) = self.fence_popup.as_ref().map(|p| p.selected_idx) else {
            return false;
        };
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.confirm_fence_candidate(idx, window, cx)
    }

    /// 激活编辑态按 `Enter`：
    /// 1. 若代码块语言补全浮层开启，确定选中语言并自动闭合尾部 ```` ``` ````，光标停在中间空行；
    /// 2. 否则检测当前行是否为未闭合的 ```` ``` ```` / ```` ```lang ```` 或 `"$$"`，自动补全尾部闭合标记并将光标移至中间行。
    pub(super) fn try_handle_active_enter(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ix) = self.active_block else {
            return false;
        };
        let (text, sel, composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.selected_range(),
                state.is_composing(),
            )
        };
        if composing || sel.start != sel.end {
            return false;
        }

        // 先同步草稿与语言补全浮层，杜绝高速连打时的跨帧竞态。
        self.sync_active_draft_history(cx);
        self.sync_fence_completion_popup(cx);

        // 检查是否触发了语言补全浮层、围栏自动闭合、或智能表格展开/列表续写
        let override_lang = self
            .fence_popup
            .as_ref()
            .and_then(|p| p.candidates.get(p.selected_idx))
            .map(|o| o.id);

        let Some((next_text, next_cursor)) =
            compute_auto_close_on_enter(&text, sel.start, override_lang)
                .or_else(|| compute_smart_enter_edit(&text, sel.start))
        else {
            return false;
        };
        if self.dedup_active_key_intercept() {
            return true;
        }

        self.fence_popup = None;
        self.dismissed_fence_key = None;
        if let Some(h) = self.active_history.as_mut().filter(|h| h.block_ix == ix) {
            h.edited_fence_line = None;
        }
        self.input.update(cx, |state, cx| {
            state.set_value(next_text.clone(), &mut *window, cx);
            state.set_selected_range(next_cursor..next_cursor, cx);
        });
        self.record_active_discrete_step(next_text.clone(), next_cursor);
        self.update_active_row_height_for_text(ix, &next_text);
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
        true
    }

    /// `Tab` / `Shift+Tab`：优先确认代码语言补全浮层，否则对列表/任务行执行 2 空格缩进/反缩进。
    pub(super) fn try_handle_active_tab(
        &mut self,
        outdent: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !outdent && self.try_confirm_fence_popup(window, cx) {
            return true;
        }
        let Some(ix) = self.active_block else {
            return false;
        };
        let (text, sel, composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.selected_range(),
                state.is_composing(),
            )
        };
        if composing || sel.start != sel.end {
            return false;
        }
        let Some((next_text, next_cursor)) = compute_list_indent_edit(&text, sel.start, outdent)
        else {
            return false;
        };
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.sync_active_draft_history(cx);
        self.input.update(cx, |state, cx| {
            state.set_value(next_text.clone(), &mut *window, cx);
            state.set_selected_range(next_cursor..next_cursor, cx);
        });
        self.record_active_discrete_step(next_text.clone(), next_cursor);
        self.update_active_row_height_for_text(ix, &next_text);
        cx.notify();
        true
    }

    /// 智能括号/引号/公式/行内标记配对与选区包裹。
    pub(super) fn try_handle_active_auto_pair(
        &mut self,
        key: &str,
        shift: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let ch = match (key, shift) {
            ("(", _) | ("9", true) => '(',
            (")", _) | ("0", true) => ')',
            ("[", false) => '[',
            ("{", _) | ("[", true) => '{',
            ("]", false) => ']',
            ("}", _) | ("]", true) => '}',
            ("\"", _) | ("'", true) => '"',
            ("`", false) => '`',
            ("~", _) | ("`", true) => '~',
            ("$", _) | ("4", true) => '$',
            ("*", _) | ("8", true) => '*',
            _ => return false,
        };
        let Some(ix) = self.active_block else {
            return false;
        };
        let (text, sel, composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.selected_range(),
                state.is_composing(),
            )
        };
        if composing {
            return false;
        }
        let Some((next_text, ns, ne)) = compute_auto_pair_edit(&text, sel, ch) else {
            return false;
        };
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.sync_active_draft_history(cx);
        self.input.update(cx, |state, cx| {
            state.set_value(next_text.clone(), &mut *window, cx);
            state.set_selected_range(ns..ne, cx);
        });
        self.record_active_discrete_step(next_text.clone(), ne);
        self.update_active_row_height_for_text(ix, &next_text);
        cx.notify();
        true
    }

    /// 空自动配对内按 `Backspace` 一键成对删除。
    pub(super) fn try_handle_active_smart_backspace(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ix) = self.active_block else {
            return false;
        };
        let (text, sel, composing) = {
            let state = self.input.read(cx);
            (
                state.value().to_string(),
                state.selected_range(),
                state.is_composing(),
            )
        };
        if composing || sel.start != sel.end {
            return false;
        }
        let Some((next_text, next_cursor)) = compute_smart_backspace_pair(&text, sel.start) else {
            return false;
        };
        if self.dedup_active_key_intercept() {
            return true;
        }
        self.sync_active_draft_history(cx);
        self.input.update(cx, |state, cx| {
            state.set_value(next_text.clone(), &mut *window, cx);
            state.set_selected_range(next_cursor..next_cursor, cx);
        });
        self.record_active_discrete_step(next_text.clone(), next_cursor);
        self.update_active_row_height_for_text(ix, &next_text);
        cx.notify();
        true
    }

    /// `Alt + Up` / `Alt + Down` 上下整块移动（支持预览态与编辑态，带完整原子撤销）。
    pub(super) fn move_block_vertical(
        &mut self,
        delta: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.welcome || self.doc.block_count() < 2 {
            return false;
        }
        let was_active = self.active_block.is_some();
        let saved_cursor = if was_active {
            Some(self.input.read(cx).cursor())
        } else {
            None
        };
        let Some(ix) = self.active_block.or(self.selected_block) else {
            return false;
        };
        if was_active {
            self.commit_active_block(None, cx);
        }
        let Some(new_ix) = self.doc.swap_adjacent_blocks(ix, delta) else {
            if was_active && ix < self.doc.block_count() {
                self.activate_block_with_cursor(ix, saved_cursor, window, cx);
            }
            return false;
        };
        self.parsed_cache.clear();
        self.refresh_headings();
        self.rebuild_all_heights();
        self.selected_block = Some(new_ix);
        self.scroll_handle
            .scroll_to_item(new_ix, ScrollStrategy::Center);
        if was_active {
            self.activate_block_with_cursor(new_ix, saved_cursor, window, cx);
        } else {
            cx.notify();
        }
        true
    }

    // ------------------------------------------------------------ 搜索与导航

    pub(super) fn run_search(&mut self, query: &str) {
        self.last_query = query.to_owned();
        let (hits, total, ms) = self.doc.search_blocks(query, 5_000);
        self.match_set = hits.iter().copied().collect();
        self.matches = hits;
        self.match_total_hits = total;
        self.search_ms = ms;
        self.match_cursor = 0;
        if let Some(&first_block) = self.matches.first() {
            self.selected_block = Some(first_block);
            self.scroll_handle
                .scroll_to_item(first_block, ScrollStrategy::Center);
        }
    }

    pub(super) fn goto_match(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.matches.is_empty() {
            return;
        }
        let len = self.matches.len() as isize;
        let next = ((self.match_cursor as isize + delta) % len + len) % len;
        self.match_cursor = next as usize;
        let block = self.matches[self.match_cursor];
        self.selected_block = Some(block);
        self.scroll_handle
            .scroll_to_item(block, ScrollStrategy::Center);
        cx.notify();
    }

    pub(super) fn close_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_open = false;
        self.replace_open = false;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn open_search(&mut self, with_replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.open_menu = None;
        if self.welcome {
            return;
        }
        self.search_open = true;
        self.replace_open = with_replace;
        let handle = self.search_input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    pub(super) fn replace_current_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().replace(['\n', '\r'], "");
        let replacement = self.replace_input.read(cx).value().replace(['\n', '\r'], "");
        if query.is_empty() || self.matches.is_empty() {
            return;
        }
        self.commit_active_block(None, cx);
        let target = self.matches[self.match_cursor.min(self.matches.len() - 1)];
        if self.doc.replace_first_in_block(target, &query, &replacement) {
            self.parsed_cache.clear();
            self.refresh_headings();
            self.rebuild_all_heights();
            self.run_search(&query);
            self.show_toast("✓ 已替换当前命中项（Ctrl+Z 可撤销）", false);
        }
        let _ = window;
        cx.notify();
    }

    pub(super) fn replace_all_matches(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let query = self.search_input.read(cx).value().replace(['\n', '\r'], "");
        let replacement = self.replace_input.read(cx).value().replace(['\n', '\r'], "");
        if query.is_empty() {
            return;
        }
        self.commit_active_block(None, cx);
        let replaced = self.doc.replace_all(&query, &replacement);
        if replaced > 0 {
            self.parsed_cache.clear();
            self.refresh_headings();
            self.rebuild_all_heights();
            self.run_search(&query);
            self.show_toast(
                format!("✓ 已全部替换 {} 处（Ctrl+Z 可逐步撤销）", format_commas(replaced)),
                false,
            );
        } else {
            self.show_toast("未找到可替换的匹配项", false);
        }
        cx.notify();
    }

    pub(super) fn jump_to_block(&mut self, block: usize, strategy: ScrollStrategy, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.doc.block_count();
        if count == 0 {
            return;
        }
        self.commit_active_block(None, cx);
        let target = block.min(count - 1);
        self.selected_block = Some(target);
        self.scroll_handle.scroll_to_item(target, strategy);
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    // ------------------------------------------------------------ 全局快捷键

    pub(super) fn handle_shortcut(
        &mut self,
        ev: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = ev.keystroke.key.as_str();
        let m = &ev.keystroke.modifiers;
        let cmd = m.control || m.platform;

        // 1) 浮层与下拉菜单优先响应 Esc。
        if key == "escape" {
            if self.palette_open {
                self.close_palette(window, cx);
                return;
            }
            if self.table_editor.is_some() {
                self.close_table_editor(window, cx);
                return;
            }
            if self.open_menu.is_some() {
                self.open_menu = None;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.formula_modal.is_some() || self.image_modal.is_some() {
                self.formula_modal = None;
                self.image_modal = None;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.settings_open {
                self.close_settings(window, cx);
                return;
            }
            if self.help_open || self.about_open {
                self.help_open = false;
                self.about_open = false;
                self.focus_handle.focus(window, cx);
                cx.notify();
                return;
            }
            if self.pending_action.is_some() {
                self.pending_action = None;
                cx.notify();
                return;
            }
            if self.search_open {
                self.close_search(window, cx);
                return;
            }
            if self.canvas_selection.is_some() {
                self.clear_canvas_selection();
                cx.notify();
                return;
            }
            if self.active_block.is_some() {
                self.commit_active_block(Some(window), cx);
                return;
            }
        }

        // 命令面板前景导航快捷键
        if self.palette_open {
            match key {
                "up" => {
                    if !self.dedup_palette_key() {
                        self.move_palette_selection(-1, cx);
                    }
                    return;
                }
                "down" => {
                    if !self.dedup_palette_key() {
                        self.move_palette_selection(1, cx);
                    }
                    return;
                }
                "enter" => {
                    if !self.dedup_palette_key() {
                        self.confirm_palette_selection(window, cx);
                    }
                    return;
                }
                "tab" => {
                    if !self.dedup_palette_key() {
                        self.toggle_palette_mode(window, cx);
                    }
                    return;
                }
                _ => {}
            }
        }

        // 未保存确认弹窗处于前景时，按 Enter 快速执行「保存并继续 / 保存并退出」。
        if let Some(action) = self.pending_action.clone() {
            if !cmd && !m.alt && !m.shift && key == "enter" {
                if self.save(window, cx) {
                    self.execute_action(action, window, cx);
                }
                return;
            }
        }

        if key == "f1" {
            self.open_menu = None;
            self.about_open = false;
            self.help_open = !self.help_open;
            cx.notify();
            return;
        }

        // Alt + Up / Down 上下移动当前块；Alt + 助记字母快速展开一级菜单。
        if m.alt && !cmd {
            if !m.shift && key == "up" {
                if self.move_block_vertical(-1, window, cx) {
                    return;
                }
            } else if !m.shift && key == "down" {
                if self.move_block_vertical(1, window, cx) {
                    return;
                }
            }
            let menu = match (key, m.shift) {
                ("f", false) => Some(MenuId::File),
                ("e", false) => Some(MenuId::Edit),
                ("p", false) => Some(MenuId::Paragraph),
                ("o", false) => Some(MenuId::Format),
                ("v", false) => Some(MenuId::View),
                ("h", false) => Some(MenuId::Help),
                ("5", true) => {
                    self.apply_inline_action(InlineFormat::Strike, window, cx);
                    return;
                }
                _ => None,
            };
            if let Some(menu_id) = menu {
                self.open_menu = if self.open_menu == Some(menu_id) {
                    None
                } else {
                    Some(menu_id)
                };
                cx.notify();
                return;
            }
        }

        // 2) 组合快捷键（macOS Cmd / Windows+Linux Ctrl）。
        if cmd {
            match (key, m.shift) {
                ("s", false) => {
                    if !self.welcome {
                        self.save(window, cx);
                    }
                }
                ("s", true) => {
                    if !self.welcome {
                        self.save_as(window, cx);
                    }
                }
                ("o", false) => self.request_action(PendingAction::Open, window, cx),
                ("o", true) => self.open_folder_dialog(window, cx),
                ("n", false) => self.request_action(PendingAction::New, window, cx),
                ("n", true) => self.new_window(cx),
                ("p", false) => self.print_document(window, cx),
                ("p", true) => self.open_palette(PaletteMode::All, window, cx),
                ("t", false) => self.new_tab(window, cx),
                ("tab", false) => self.cycle_tab(1, window, cx),
                ("tab", true) => self.cycle_tab(-1, window, cx),
                ("w", false) => {
                    if !self.welcome {
                        self.request_close_tab(self.active_tab, window, cx);
                    }
                }
                ("q", false) => self.request_action(PendingAction::QuitApp, window, cx),
                ("z", false) => {
                    if !self.welcome {
                        self.perform_undo(window, cx);
                    }
                }
                ("z", true) | ("y", false) => {
                    if !self.welcome {
                        self.perform_redo(window, cx);
                    }
                }
                ("v", false) | ("v", true) if !m.alt => {
                    if !self.help_open
                        && !self.about_open
                        && !self.settings_open
                        && self.formula_modal.is_none()
                        && self.image_modal.is_none()
                    {
                        if self.active_block.is_some() {
                            self.try_intercept_active_paste(window, cx);
                        } else {
                            self.paste_from_clipboard(window, cx);
                        }
                    }
                }
                (",", false) => {
                    if self.settings_open {
                        self.close_settings(window, cx);
                    } else {
                        self.open_settings(window, cx);
                    }
                }
                ("b", false) => self.apply_inline_action(InlineFormat::Bold, window, cx),
                ("b", true) => {
                    if !self.welcome {
                        self.toolbar_open = !self.toolbar_open;
                        cx.notify();
                    }
                }
                ("i", false) => self.apply_inline_action(InlineFormat::Italic, window, cx),
                ("i", true) => self.insert_image_dialog(window, cx),
                ("k", false) if m.alt => self.apply_inline_action(InlineFormat::Link, window, cx),
                ("k", false) => self.open_palette(PaletteMode::All, window, cx),
                ("k", true) => self.apply_block_action(BlockFormat::CodeBlock, window, cx),
                ("`", false) => self.apply_inline_action(InlineFormat::Code, window, cx),
                ("m", false) => self.apply_inline_action(InlineFormat::Math, window, cx),
                ("m", true) => self.apply_block_action(BlockFormat::MathBlock, window, cx),
                ("q", true) => self.apply_block_action(BlockFormat::Quote, window, cx),
                ("u", true) => self.apply_block_action(BlockFormat::BulletList, window, cx),
                ("7", true) => self.apply_block_action(BlockFormat::OrderedList, window, cx),
                ("x", true) => self.apply_block_action(BlockFormat::TaskList, window, cx),
                ("t", true) => self.apply_block_action(BlockFormat::Table, window, cx),
                ("1", false) => self.apply_block_action(BlockFormat::Heading(1), window, cx),
                ("2", false) => self.apply_block_action(BlockFormat::Heading(2), window, cx),
                ("3", false) => self.apply_block_action(BlockFormat::Heading(3), window, cx),
                ("4", false) => self.apply_block_action(BlockFormat::Heading(4), window, cx),
                ("0", false) => self.apply_block_action(BlockFormat::Paragraph, window, cx),
                ("/", _) => {
                    if !self.welcome {
                        let next = if self.view_mode == ViewMode::Source {
                            ViewMode::Live
                        } else {
                            ViewMode::Source
                        };
                        self.set_view_mode(next, window, cx);
                    }
                }
                ("d", true) => {
                    if !self.welcome {
                        let next = if self.view_mode == ViewMode::Split {
                            ViewMode::Live
                        } else {
                            ViewMode::Split
                        };
                        self.set_view_mode(next, window, cx);
                    }
                }
                ("l", true) => {
                    self.set_dark_mode(!self.dark, cx);
                }
                ("e", true) => {
                    if !self.welcome {
                        self.zen_mode = !self.zen_mode;
                        cx.notify();
                    }
                }
                ("\\", _) => {
                    if !self.welcome {
                        self.zen_mode = false;
                        self.sidebar_open = !self.sidebar_open;
                        cx.notify();
                    }
                }
                ("c", false) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && self.canvas_selection.is_some()
                    {
                        self.copy_canvas_selection(false, cx);
                    }
                }
                ("c", true) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && self.canvas_selection.is_some()
                    {
                        self.copy_canvas_selection(true, cx);
                    }
                }
                ("x", false) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && self.canvas_selection.is_some()
                    {
                        self.copy_canvas_selection(false, cx);
                        self.delete_canvas_selection(window, cx);
                    }
                }
                ("a", false) => {
                    if !self.welcome
                        && self.active_block.is_none()
                        && !self.search_open
                        && !self.settings_open
                        && !self.help_open
                        && !self.about_open
                        && self.formula_modal.is_none()
                        && self.image_modal.is_none()
                    {
                        self.select_all_blocks(window, cx);
                    }
                }
                ("f", true) => self.open_palette(PaletteMode::SearchWorkspace, window, cx),
                ("f", false) => self.open_search(false, window, cx),
                ("h", false) => self.open_search(true, window, cx),
                ("enter", true) => {
                    if !self.welcome {
                        let anchor = self.active_block.or(self.selected_block);
                        self.insert_and_edit_before(anchor, window, cx);
                    }
                }
                ("enter", false) => {
                    if !self.welcome {
                        let anchor = self.active_block.or(self.selected_block);
                        self.insert_and_edit_after(anchor, window, cx);
                    }
                }
                ("home", false) => {
                    if !self.welcome && self.active_block.is_none() {
                        self.scroll_canvas_to_ratio(0.0);
                        cx.notify();
                    }
                }
                ("end", false) => {
                    if !self.welcome && self.active_block.is_none() {
                        self.scroll_canvas_to_ratio(1.0);
                        cx.notify();
                    }
                }
                _ => {}
            }
            return;
        }

        // Shift + Insert（Windows / Linux 经典粘贴快捷键）
        if m.shift && !cmd && !m.alt && key == "insert" {
            if !self.help_open
                && !self.about_open
                && self.formula_modal.is_none()
                && self.image_modal.is_none()
            {
                if self.active_block.is_some() {
                    self.try_intercept_active_paste(window, cx);
                } else {
                    self.paste_from_clipboard(window, cx);
                }
            }
            return;
        }

        // 3) 预览态方向键 / 翻页键导航 + Enter 快速编辑。
        if !self.welcome
            && self.active_block.is_none()
            && !self.search_open
            && self.open_menu.is_none()
            && self.formula_modal.is_none()
            && self.image_modal.is_none()
            && !self.help_open
            && !self.about_open
        {
            let count = self.doc.block_count();
            if count == 0 {
                return;
            }
            match key {
                "down" => {
                    let next = self
                        .selected_block
                        .map(|i| (i + 1).min(count - 1))
                        .unwrap_or(0);
                    self.selected_block = Some(next);
                    self.scroll_handle
                        .scroll_to_item(next, ScrollStrategy::Center);
                    cx.notify();
                }
                "up" => {
                    let prev = self
                        .selected_block
                        .map(|i| i.saturating_sub(1))
                        .unwrap_or(0);
                    self.selected_block = Some(prev);
                    self.scroll_handle
                        .scroll_to_item(prev, ScrollStrategy::Center);
                    cx.notify();
                }
                "pagedown" => {
                    let (_, view_h) = self.canvas_viewport_metrics(window);
                    self.scroll_canvas_by_pixels(-(view_h * 0.85));
                    cx.notify();
                }
                "pageup" => {
                    let (_, view_h) = self.canvas_viewport_metrics(window);
                    self.scroll_canvas_by_pixels(view_h * 0.85);
                    cx.notify();
                }
                "home" => {
                    self.scroll_canvas_to_ratio(0.0);
                    cx.notify();
                }
                "end" => {
                    self.scroll_canvas_to_ratio(1.0);
                    cx.notify();
                }
                "enter" => {
                    let target = self.selected_block.unwrap_or(0).min(count - 1);
                    self.activate_block(target, window, cx);
                }
                "backspace" | "delete" => {
                    if self.canvas_selection.is_some() {
                        self.delete_canvas_selection(window, cx);
                    }
                }
                _ => {}
            }
        }
    }

}
