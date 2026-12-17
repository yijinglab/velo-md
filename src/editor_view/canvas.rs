//! 主画布虚拟列表、源码/编辑卡/预览块、富文本节点、公式卡与图片卡渲染。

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
    pub(super) fn canvas(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let entity = cx.entity();
        let item_sizes = self.item_sizes.clone();
        let (_, track_h) = self.canvas_viewport_metrics(window);
        let (_, _, _, divider_left, _) = self.split_pane_metrics(window);
        let selection_bar = self.selection_floating_bar(t, cx);

        let mut backdrop = div()
            .id("canvas-backdrop")
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_hidden()
            .cursor_text()
            .on_scroll(cx.listener(|_this, _ev, _window, cx| {
                // 滚轮滚动时通知视图重绘，保证右侧滚动条滑块 120Hz 实时跟随。
                cx.notify();
            }))
            .on_click(cx.listener(|this, ev: &ClickEvent, window, cx| {
                if this.should_suppress_click_activate() {
                    return;
                }
                if this.canvas_selection.is_some() {
                    this.clear_canvas_selection();
                    cx.notify();
                    return;
                }
                // 鼠标点击画布任意位置（行旁留白、块间缝隙或文末下方空白区）立即落光标输入，无需先建立区块。
                let pos = ev.position();
                this.click_canvas_anywhere_to_type(pos.x.as_f32(), pos.y.as_f32(), window, cx);
            }))
            .child(
                v_virtual_list(
                    entity,
                    "velo-md-blocks",
                    item_sizes,
                    move |this: &mut Self,
                          range: Range<usize>,
                          window: &mut Window,
                          cx: &mut Context<Self>| {
                        let t = this.theme();
                        let scale_factor = window.scale_factor().clamp(1.0, 4.0);
                        this.last_scale_factor = scale_factor;
                        let (_, split_left_w, split_right_w, _, _) = this.split_pane_metrics(window);
                        this.last_split_left_w = split_left_w;
                        let content_w = this.preview_content_width(window);
                        this.last_preview_content_w = content_w;
                        let source_w = this.source_content_width(window);
                        this.last_source_content_w = source_w;
                        this.visible_window.0.store(range.start, Ordering::Relaxed);
                        this.visible_window.1.store(range.end, Ordering::Relaxed);
                        if let Ok(mut bounds) = this.visible_row_bounds.try_borrow_mut() {
                            bounds.clear();
                        }

                        let current_match_block = this.matches.get(this.match_cursor).copied();
                        let view_mode = this.view_mode;
                        let prefetch_after = range.end;
                        let row_bounds_store = this.visible_row_bounds.clone();
                        let live_col_w = content_w + 26.0;
                        let source_col_w = source_w + 24.0;

                        let rows = range
                            .map(|ix| {
                                let active = this.active_block == Some(ix);
                                let row_height = this
                                    .item_sizes
                                    .get(ix)
                                    .map(|s| s.height)
                                    .unwrap_or(px(38.0));
                                let row_h_f32 = row_height.as_f32();

                                match view_mode {
                                    ViewMode::Live => {
                                        let inner: AnyElement = if active {
                                            this.render_active_block(ix, t, cx)
                                        } else {
                                            this.render_preview_block(
                                                ix,
                                                scale_factor,
                                                content_w,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let probe_store = row_bounds_store.clone();
                                        div()
                                            .h(row_height)
                                            .w_full()
                                            .flex()
                                            .justify_center()
                                            .px(px(16.0))
                                            .child(
                                                div()
                                                    .relative()
                                                    .w(px(COLUMN_WIDTH))
                                                    .max_w_full()
                                                    .h_full()
                                                    .child(row_bounds_probe(
                                                        probe_store,
                                                        ix,
                                                        false,
                                                        live_col_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(inner),
                                            )
                                            .into_any_element()
                                    }
                                    ViewMode::Source => {
                                        let inner: AnyElement = if active {
                                            this.render_source_active_block(ix, source_w, t, cx)
                                        } else {
                                            this.render_source_plain_block(
                                                ix,
                                                source_w,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let probe_store = row_bounds_store.clone();
                                        div()
                                            .h(row_height)
                                            .w_full()
                                            .flex()
                                            .justify_center()
                                            .px(px(16.0))
                                            .child(
                                                div()
                                                    .relative()
                                                    .w(px(SOURCE_COLUMN_WIDTH))
                                                    .max_w_full()
                                                    .h_full()
                                                    .child(row_bounds_probe(
                                                        probe_store,
                                                        ix,
                                                        true,
                                                        source_col_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(inner),
                                            )
                                            .into_any_element()
                                    }
                                    ViewMode::Split => {
                                        let left_el: AnyElement = if active {
                                            this.render_active_block(ix, t, cx)
                                        } else {
                                            this.render_source_block(
                                                ix,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let right_el: AnyElement = if active {
                                            let draft = this.input.read(cx).value().to_string();
                                            this.render_live_draft_preview(
                                                ix,
                                                &draft,
                                                scale_factor,
                                                t,
                                                cx,
                                            )
                                        } else {
                                            this.render_preview_block(
                                                ix,
                                                scale_factor,
                                                content_w,
                                                current_match_block,
                                                t,
                                                cx,
                                            )
                                        };
                                        let probe_left = row_bounds_store.clone();
                                        let probe_right = row_bounds_store.clone();
                                        div()
                                            .h(row_height)
                                            .w_full()
                                            .px(px(14.0))
                                            .flex()
                                            .flex_row()
                                            .child(
                                                div()
                                                    .relative()
                                                    .w(px(split_left_w))
                                                    .flex_shrink_0()
                                                    .h_full()
                                                    .overflow_hidden()
                                                    .child(row_bounds_probe(
                                                        probe_left,
                                                        ix,
                                                        true,
                                                        split_left_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(left_el),
                                            )
                                            .child(div().w(px(12.0)).flex_shrink_0().h_full())
                                            .child(
                                                div()
                                                    .relative()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .h_full()
                                                    .overflow_hidden()
                                                    .child(row_bounds_probe(
                                                        probe_right,
                                                        ix,
                                                        false,
                                                        split_right_w,
                                                        row_h_f32,
                                                    ))
                                                    .child(right_el),
                                            )
                                            .into_any_element()
                                    }
                                }
                            })
                            .collect::<Vec<_>>();
                        // 拖拽主画布滚动条或分栏线高速掠过时暂停 Lookahead-3 预加载，松手立即恢复。
                        if !this.is_canvas_scrollbar_dragging() && !this.is_split_divider_dragging()
                        {
                            this.schedule_lookahead_images(prefetch_after, scale_factor, cx);
                        }
                        rows
                    },
                )
                .track_scroll(&self.scroll_handle),
            );

        if self.view_mode == ViewMode::Split {
            backdrop = backdrop.child(self.split_pane_resizer(divider_left, t, cx));
        }
        if let Some(bar) = selection_bar {
            backdrop = backdrop.child(bar);
        }

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_row()
            .bg(rgb(t.bg_canvas))
            .child(backdrop)
            .child(self.canvas_scrollbar(track_h, t, cx))
    }

    /// 纯源码模式非激活态原样显示块：无边框、无卡片、无 `#序号`、不截断，点击任意字符原地直编且 0px 跳动，
    /// 并支持向下/向上拖出块边界时无缝升级为跨块文本选区。
    pub(super) fn render_source_plain_block(
        &mut self,
        ix: usize,
        source_w: f32,
        current_match_block: Option<usize>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let body = self.doc.edit_text(ix);
        if !self.is_canvas_scrollbar_dragging()
            && self.maybe_sync_source_block_height(ix, &body, source_w)
        {
            cx.notify();
        }
        let (font_px, line_h) = self.source_metrics();
        let trailing_gap = self.source_trailing_gap(ix);
        let is_current_match = current_match_block == Some(ix);
        let is_search_hit = self.search_open && self.match_set.contains(&ix);
        let sel_range = self.block_selection_byte_range(ix, true, &body);

        let bounds_cell: Rc<Cell<Option<Bounds<Pixels>>>> = Rc::new(Cell::new(None));
        let bounds_probe = bounds_cell.clone();
        let bounds_click = bounds_cell.clone();

        let text_el: AnyElement = if let Some(sel) = sel_range {
            let hl = merge_text_selection_highlight(&body, Vec::new(), sel, t);
            StyledText::new(body).with_highlights(hl).into_any_element()
        } else {
            body.into_any_element()
        };

        let mut text_div = div()
            .w_full()
            .min_w_0()
            .text_size(px(font_px))
            .line_height(px(line_h))
            .text_color(rgb(t.text_primary))
            .child(text_el);
        if !self.settings.font_family.trim().is_empty() {
            text_div = text_div.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        let mut row = div()
            .id(("src-plain", ix))
            .relative()
            .w_full()
            .h_full()
            .px(px(12.0))
            .pt(px(3.0))
            .pb(px(trailing_gap))
            .cursor_text()
            .overflow_hidden()
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    this.vertical_goal_x = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let text = this.doc.edit_text(ix);
                    let click_offset = if let Some(b) = bounds_click.get() {
                        let (fp, lh) = this.source_metrics();
                        let sw = this.source_content_width(window);
                        let local_x = (mx - b.origin.x.as_f32() - 12.0).max(0.0);
                        let local_y = (my - b.origin.y.as_f32() - 3.0).max(0.0);
                        let vlines = Self::source_visual_lines(&text, sw, fp);
                        let row_idx = ((local_y / lh.max(1.0)).floor() as usize)
                            .min(vlines.len().saturating_sub(1));
                        let row_range = vlines.get(row_idx).cloned().unwrap_or(0..text.len());
                        Self::byte_offset_at_visual_x(&text, row_range, local_x, fp)
                    } else {
                        text.len()
                    };
                    let pt = CanvasSelectionPoint {
                        block_ix: ix,
                        offset: click_offset,
                    };
                    if ev.modifiers.shift {
                        let anchor = this
                            .canvas_selection
                            .map(|s| s.anchor)
                            .or_else(|| {
                                this.active_block.or(this.selected_block).map(|bix| {
                                    CanvasSelectionPoint {
                                        block_ix: bix,
                                        offset: 0,
                                    }
                                })
                            })
                            .unwrap_or(pt);
                        if this.active_block.is_some() {
                            this.commit_active_block(Some(window), cx);
                        }
                        this.canvas_selection = Some(CanvasSelection {
                            anchor,
                            focus: pt,
                            source_pane: true,
                        });
                        this.selected_block = Some(ix);
                        this.suppress_click_activate_until =
                            Some(Instant::now() + Duration::from_millis(320));
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                        return;
                    }
                    this.clear_canvas_selection();
                    this.activate_block_with_cursor(ix, Some(click_offset), window, cx);
                    this.start_drag_select(pt, true, mx, my, true);
                }),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .w(px(0.0))
                    .h(px(0.0))
                    .child(gpui_kit::canvas(
                        |_, _, _| (),
                        move |bounds, (), _, _| {
                            bounds_probe.set(Some(bounds));
                        },
                    )),
            )
            .child(text_div);

        if is_current_match {
            row = row
                .bg(rgb(t.accent_soft_bg))
                .border_l_2()
                .border_color(rgb(t.accent));
        } else if is_search_hit {
            row = row
                .bg(rgb(t.amber_soft_bg))
                .border_l_2()
                .border_color(rgb(t.amber));
        }

        row.into_any_element()
    }

    /// 纯源码模式激活态无框直编区：无弹框、无顶栏、无边框，与原样显示完全同位同高并支持上下左右跨块游走。
    pub(super) fn render_source_active_block(
        &self,
        ix: usize,
        source_w: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (font_px, line_h) = self.source_metrics();
        let trailing_gap = self.source_trailing_gap(ix);
        let live_text = self.input.read(cx).value();
        let (editor_h, _) = self.source_editor_and_row_height(ix, live_text.as_ref(), source_w);
        let ta_h = (editor_h - 3.0).max(line_h + 2.0);

        let mut ta = Textarea::new(&self.input)
            .appearance(false)
            .bordered(false)
            .w_full()
            .h(px(ta_h))
            .p_0()
            .text_size(px(font_px))
            .line_height(px(line_h))
            .text_color(rgb(t.text_primary));
        if !self.settings.font_family.trim().is_empty() {
            ta = ta.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        div()
            .id(("src-active", ix))
            .w_full()
            .h_full()
            .px(px(12.0))
            .pt(px(3.0))
            .pb(px(trailing_gap))
            .cursor_text()
            .capture_action(cx.listener(|this, _action: &Paste, window, cx| {
                if this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Undo, window, cx| {
                if this.try_intercept_active_undo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Redo, window, cx| {
                if this.try_intercept_active_redo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary
                    && !action.shift
                    && this.try_handle_active_enter(window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &IndentInline, window, cx| {
                if this.try_handle_active_tab(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Escape, _window, cx| {
                if this.try_dismiss_fence_popup(cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveUp, window, cx| {
                if this.try_fence_popup_move(-1, cx)
                    || this.try_cross_block_vertical_move(-1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveDown, window, cx| {
                if this.try_fence_popup_move(1, cx)
                    || this.try_cross_block_vertical_move(1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveLeft, window, cx| {
                if this.try_cross_block_horizontal_move(-1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveRight, window, cx| {
                if this.try_cross_block_horizontal_move(1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                let is_paste = (cmd && !m.alt && key == "v")
                    || (m.shift && !cmd && !m.alt && key == "insert");
                if is_paste && this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if cmd && !m.alt {
                    if key == "z" {
                        let handled = if m.shift {
                            this.try_intercept_active_redo(window, cx)
                        } else {
                            this.try_intercept_active_undo(window, cx)
                        };
                        if handled {
                            cx.stop_propagation();
                            return;
                        }
                    } else if key == "y"
                        && !m.shift
                        && this.try_intercept_active_redo(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift && key == "d" && this.duplicate_active_lines(false, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift && key == "l" && this.select_active_line(window, cx) {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift && key == "j" && this.join_active_lines(window, cx) {
                        cx.stop_propagation();
                        return;
                    } else if m.shift && key == "backspace" && this.delete_active_lines(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift
                        && key == "c"
                        && this.try_copy_or_cut_current_line(false, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift
                        && key == "x"
                        && this.try_copy_or_cut_current_line(true, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                }
                if m.alt && !cmd {
                    if !m.shift && key == "up" && this.move_lines_or_block_vertical(-1, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if !m.shift && key == "down" && this.move_lines_or_block_vertical(1, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if m.shift && key == "up" && this.duplicate_active_lines(true, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if m.shift && key == "down" && this.duplicate_active_lines(false, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                }
                if !cmd && !m.alt {
                    if key == "tab" && this.try_handle_active_tab(m.shift, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if !m.shift
                        && key == "backspace"
                        && this.try_handle_active_smart_backspace(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if !m.shift
                        && key == "delete"
                        && this.try_handle_active_delete(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if this.try_handle_active_auto_pair(key, m.shift, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                }
                if !cmd && !m.alt && !m.shift {
                    let handled = match key {
                        "up" => {
                            this.try_fence_popup_move(-1, cx)
                                || this.try_cross_block_vertical_move(-1, window, cx)
                        }
                        "down" => {
                            this.try_fence_popup_move(1, cx)
                                || this.try_cross_block_vertical_move(1, window, cx)
                        }
                        "left" => this.try_cross_block_horizontal_move(-1, window, cx),
                        "right" => this.try_cross_block_horizontal_move(1, window, cx),
                        "enter" => this.try_handle_active_enter(window, cx),
                        "escape" => this.try_dismiss_fence_popup(cx),
                        _ => false,
                    };
                    if handled {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                if key == "enter" && cmd {
                    cx.stop_propagation();
                    let anchor = this.active_block.or(this.selected_block);
                    if m.shift {
                        this.insert_and_edit_before(anchor, window, cx);
                    } else {
                        this.insert_and_edit_after(anchor, window, cx);
                    }
                }
            }))
            .child(ta)
            .into_any_element()
    }

    /// 渲染纯源码块卡片（供「分栏对照模式」左侧窗格使用，支持拖拽划词与跨块连选）。
    pub(super) fn render_source_block(
        &self,
        ix: usize,
        current_match_block: Option<usize>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_current_match = current_match_block == Some(ix);
        let is_search_hit = self.search_open && self.match_set.contains(&ix);
        let is_selected = self.selected_block == Some(ix);
        let is_in_sel = self.is_block_in_canvas_selection(ix, true);
        let is_hard = self.doc.hard_splits.get(ix).copied().unwrap_or(false);

        let border_color = if is_current_match || is_in_sel {
            t.accent
        } else if is_search_hit {
            t.amber
        } else if is_selected {
            t.border_subtle
        } else {
            t.border_hairline
        };

        let raw = if is_hard {
            truncate(&self.doc.row_text(ix), 240)
        } else {
            let body = self.doc.edit_text(ix);
            if body.trim().is_empty() {
                "（空白段落 — 点击编辑源码）".to_owned()
            } else {
                truncate(&body, 4096)
            }
        };
        let raw_el: AnyElement = if let Some(sel) = self.block_selection_byte_range(ix, true, &raw) {
            let hl = merge_text_selection_highlight(&raw, Vec::new(), sel, t);
            StyledText::new(raw).with_highlights(hl).into_any_element()
        } else {
            raw.into_any_element()
        };

        div()
            .id(("src-row", ix))
            .w_full()
            .h_full()
            .py(px(3.0))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let hit = this
                        .visible_row_bounds
                        .try_borrow()
                        .ok()
                        .and_then(|list| {
                            list.iter()
                                .copied()
                                .find(|b| b.source_pane && b.ix == ix)
                        });
                    let off = if let Some(b) = hit {
                        this.map_pointer_to_block_offset(ix, true, mx, my, b.x, b.y, b.w, b.h)
                    } else {
                        0
                    };
                    let pt = CanvasSelectionPoint {
                        block_ix: ix,
                        offset: off,
                    };
                    if ev.modifiers.shift {
                        let anchor = this
                            .canvas_selection
                            .map(|s| s.anchor)
                            .or_else(|| {
                                this.selected_block.map(|bix| CanvasSelectionPoint {
                                    block_ix: bix,
                                    offset: 0,
                                })
                            })
                            .unwrap_or(pt);
                        if this.active_block.is_some() {
                            this.commit_active_block(Some(window), cx);
                        }
                        this.canvas_selection = Some(CanvasSelection {
                            anchor,
                            focus: pt,
                            source_pane: true,
                        });
                        this.selected_block = Some(ix);
                        this.suppress_click_activate_until =
                            Some(Instant::now() + Duration::from_millis(320));
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                        return;
                    }
                    if this.canvas_selection.is_some() {
                        this.canvas_selection = None;
                        cx.notify();
                    }
                    this.start_drag_select(pt, true, mx, my, false);
                }),
            )
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if this.should_suppress_click_activate() {
                    return;
                }
                this.clear_canvas_selection();
                let pos = ev.position();
                let hit = this
                    .visible_row_bounds
                    .try_borrow()
                    .ok()
                    .and_then(|list| list.iter().copied().find(|b| b.source_pane && b.ix == ix));
                let click_off = hit.map(|b| {
                    this.map_click_to_source_offset(
                        ix,
                        true,
                        pos.x.as_f32(),
                        pos.y.as_f32(),
                        b.x,
                        b.y,
                        b.w,
                        b.h,
                    )
                });
                this.activate_block_with_cursor(ix, click_off, window, cx);
            }))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(border_color))
                    .bg(rgb(t.bg_code_card))
                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                    .cursor_text()
                    .overflow_hidden()
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(10.0))
                    .child(
                        div()
                            .w(px(36.0))
                            .text_size(px(10.0))
                            .text_color(rgb(t.text_muted))
                            .child(format!("#{}", ix + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.5))
                            .line_height(px(19.0))
                            .text_color(rgb(if is_hard {
                                t.amber
                            } else {
                                t.text_primary
                            }))
                            .child(raw_el),
                    ),
            )
            .into_any_element()
    }

    /// 分栏对照模式右侧实时草稿渲染：左栏键入时同步渲染富文本与 Typst 公式。
    pub(super) fn render_live_draft_preview(
        &mut self,
        ix: usize,
        draft: &str,
        scale_factor: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tm = self.settings.typography_metrics();
        let node_gap = tm.paragraph_gap.clamp(2.0, 32.0);
        let block = markdown::parse_rich_block(draft);
        self.current_preview_sel = None;
        self.preview_text_cursor = 0;
        let mut container = div()
            .w_full()
            .h_full()
            .px(px(12.0))
            .py(px(8.0))
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(t.accent_soft_bg))
            .bg(rgb(t.bg_elevated))
            .flex()
            .flex_col()
            .gap(px(node_gap))
            .overflow_hidden();
        if !self.settings.font_family.trim().is_empty() {
            container = container.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        if block.nodes.is_empty() {
            return container
                .child(
                    div()
                        .text_size(px(12.5))
                        .italic()
                        .text_color(rgb(t.text_muted))
                        .child("实时预览区（在左侧输入 Markdown 或 $LaTeX$ 公式…）"),
                )
                .into_any_element();
        }

        let is_single_math = block.nodes.len() == 1
            && matches!(block.nodes.first(), Some(RichNode::DisplayMath { .. }));
        for (node_idx, node) in block.nodes.iter().enumerate() {
            let el = self.render_rich_node(
                ix,
                node_idx,
                node,
                scale_factor,
                is_single_math,
                t,
                cx,
            );
            container = container.child(el);
        }
        container.into_any_element()
    }

    /// 渲染激活态源码编辑卡片：四角分区布局（左上：+ 上方插块 / 移块 / 删除 / 完成；右上：格式与统计；左下：+ 下方插块；右下：快捷键提示）+ 实时公式预览带。
    pub(super) fn render_active_block(
        &self,
        ix: usize,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let live_val = self.input.read(cx).value();
        let live_str = live_val.as_ref();
        let live_bytes = live_str.len();
        let live_chars = live_str.chars().count();
        let live_lines = live_str.split('\n').count().max(1);
        let format_label = detect_block_format_label(live_str);

        let live_latex = first_latex_in_text(live_str);
        let live_math_preview: Option<(FormulaEntry, String)> = live_latex.as_ref().and_then(|latex| {
            let key = typst_engine::formula_key(latex, true, self.last_scale_factor, self.dark);
            self.formulas.get(&key).cloned().map(|e| (e, latex.clone()))
        });
        let live_math_err: Option<String> = live_latex.as_ref().and_then(|latex| {
            let key = typst_engine::formula_key(latex, true, self.last_scale_factor, self.dark);
            self.formula_errors.get(&key).cloned()
        });
        let math_preview_h = if let Some((ref entry, _)) = live_math_preview {
            (entry.logical_h + 30.0).clamp(46.0, 184.0)
        } else if live_latex.is_some() {
            46.0
        } else {
            0.0
        };

        let base_h = self.base_heights.get(ix).copied().unwrap_or(128.0);
        let disp_h = self.display_height_for(ix, base_h);
        let cur_item_h = self
            .item_sizes
            .get(ix)
            .map(|s| s.height.as_f32())
            .unwrap_or(0.0);
        let computed_h = ((live_lines as f32) * 21.0 + 96.0 + math_preview_h)
            .clamp(128.0, 680.0)
            .max(disp_h.min(680.0))
            .max(cur_item_h);
        let textarea_h = (computed_h - 80.0 - math_preview_h).max(46.0);

        div()
            .id(("active-card", ix))
            .w_full()
            .h_full()
            .py(px(4.0))
            .capture_action(cx.listener(|this, _action: &Paste, window, cx| {
                if this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Undo, window, cx| {
                if this.try_intercept_active_undo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Redo, window, cx| {
                if this.try_intercept_active_redo(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, action: &Enter, window, cx| {
                if !action.secondary
                    && !action.shift
                    && this.try_handle_active_enter(window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &IndentInline, window, cx| {
                if this.try_handle_active_tab(false, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &Escape, _window, cx| {
                if this.try_dismiss_fence_popup(cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveUp, window, cx| {
                if this.try_fence_popup_move(-1, cx)
                    || this.try_cross_block_vertical_move(-1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveDown, window, cx| {
                if this.try_fence_popup_move(1, cx)
                    || this.try_cross_block_vertical_move(1, window, cx)
                {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveLeft, window, cx| {
                if this.try_cross_block_horizontal_move(-1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(|this, _action: &MoveRight, window, cx| {
                if this.try_cross_block_horizontal_move(1, window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                let is_paste = (cmd && !m.alt && key == "v")
                    || (m.shift && !cmd && !m.alt && key == "insert");
                if is_paste && this.try_intercept_active_paste(window, cx) {
                    cx.stop_propagation();
                    return;
                }
                if cmd && !m.alt {
                    if key == "z" {
                        let handled = if m.shift {
                            this.try_intercept_active_redo(window, cx)
                        } else {
                            this.try_intercept_active_undo(window, cx)
                        };
                        if handled {
                            cx.stop_propagation();
                            return;
                        }
                    } else if key == "y"
                        && !m.shift
                        && this.try_intercept_active_redo(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift && key == "d" && this.duplicate_active_lines(false, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift && key == "l" && this.select_active_line(window, cx) {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift && key == "j" && this.join_active_lines(window, cx) {
                        cx.stop_propagation();
                        return;
                    } else if m.shift && key == "backspace" && this.delete_active_lines(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift
                        && key == "c"
                        && this.try_copy_or_cut_current_line(false, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    } else if !m.shift
                        && key == "x"
                        && this.try_copy_or_cut_current_line(true, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                }
                if m.alt && !cmd {
                    if !m.shift && key == "up" && this.move_lines_or_block_vertical(-1, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if !m.shift && key == "down" && this.move_lines_or_block_vertical(1, window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if m.shift && key == "up" && this.duplicate_active_lines(true, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if m.shift && key == "down" && this.duplicate_active_lines(false, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                }
                if !cmd && !m.alt {
                    if key == "tab" && this.try_handle_active_tab(m.shift, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                    if !m.shift
                        && key == "backspace"
                        && this.try_handle_active_smart_backspace(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if !m.shift
                        && key == "delete"
                        && this.try_handle_active_delete(window, cx)
                    {
                        cx.stop_propagation();
                        return;
                    }
                    if this.try_handle_active_auto_pair(key, m.shift, window, cx) {
                        cx.stop_propagation();
                        return;
                    }
                }
                if !cmd && !m.alt && !m.shift {
                    let handled = match key {
                        "up" => {
                            this.try_fence_popup_move(-1, cx)
                                || this.try_cross_block_vertical_move(-1, window, cx)
                        }
                        "down" => {
                            this.try_fence_popup_move(1, cx)
                                || this.try_cross_block_vertical_move(1, window, cx)
                        }
                        "left" => this.try_cross_block_horizontal_move(-1, window, cx),
                        "right" => this.try_cross_block_horizontal_move(1, window, cx),
                        "enter" => this.try_handle_active_enter(window, cx),
                        "escape" => this.try_dismiss_fence_popup(cx),
                        _ => false,
                    };
                    if handled {
                        cx.stop_propagation();
                    }
                }
            }))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                // 编辑态单击/双击留给内部 Textarea 原生选中词/行，绝不抢占放大公式灯箱。
                cx.stop_propagation();
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                let key = ev.keystroke.key.as_str();
                let m = ev.keystroke.modifiers;
                let cmd = m.control || m.platform;
                if key == "escape" {
                    cx.stop_propagation();
                    if this.try_dismiss_fence_popup(cx)
                        || this
                            .last_key_intercept_at
                            .is_some_and(|t| t.elapsed() < Duration::from_millis(16))
                    {
                        return;
                    }
                    this.commit_active_block(Some(window), cx);
                } else if key == "enter" && cmd {
                    cx.stop_propagation();
                    let anchor = this.active_block.or(this.selected_block);
                    if m.shift {
                        this.insert_and_edit_before(anchor, window, cx);
                    } else {
                        this.insert_and_edit_after(anchor, window, cx);
                    }
                }
            }))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .px(px(9.0))
                    .py(px(7.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .bg(rgb(t.bg_active_block))
                    .child(
                        div()
                            .w(px(2.5))
                            .h_full()
                            .rounded(px(2.0))
                            .bg(rgb(t.accent_bar)),
                    )
                    .child({
                        let mut body_col = div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            // 卡片顶栏：左上角（+ 上方插块 / 上下移块 / 删除 / 完成）+ 右上角（格式与统计）
                            .child(
                                div()
                                    .w_full()
                                    .h(px(22.0))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    // 左上角：+ 上方插块放在首位，随后为块移位、删除与完成
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .flex_shrink_0()
                                            .child(
                                                div()
                                                    .id(("active-insert-above", ix))
                                                    .px(px(7.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.bg_elevated))
                                                    .border_1()
                                                    .border_color(rgb(t.border_hairline))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_secondary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.insert_and_edit_before(Some(ix), window, cx);
                                                        },
                                                    ))
                                                    .child(self.tr("+ 上方插块", "+ Insert Above")),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-move-up", ix))
                                                    .px(px(5.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.bg_elevated))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                        cx.stop_propagation();
                                                        this.move_block_vertical(-1, window, cx);
                                                    }))
                                                    .child("↑"),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-move-down", ix))
                                                    .px(px(5.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.bg_elevated))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.text_muted))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                                        cx.stop_propagation();
                                                        this.move_block_vertical(1, window, cx);
                                                    }))
                                                    .child("↓"),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-delete", ix))
                                                    .px(px(7.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.danger_bg))
                                                    .text_size(px(10.0))
                                                    .text_color(rgb(t.danger))
                                                    .cursor_pointer()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.delete_active_block(window, cx);
                                                        },
                                                    ))
                                                    .child(self.tr("删除", "Delete")),
                                            )
                                            .child(
                                                div()
                                                    .id(("active-done", ix))
                                                    .px(px(7.0))
                                                    .py(px(1.5))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.accent_soft_bg))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.accent_bar))
                                                    .cursor_pointer()
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .on_click(cx.listener(
                                                        |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.commit_active_block(Some(window), cx);
                                                        },
                                                    ))
                                                    .child(self.tr("完成 (Esc)", "Done (Esc)")),
                                            ),
                                    )
                                    // 右上角：实时格式标签 + 区块大小信息
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .px(px(5.0))
                                                    .py(px(1.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.accent_soft_bg))
                                                    .text_size(px(9.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(t.accent_bar))
                                                    .flex_shrink_0()
                                                    .child(format_label),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(9.5))
                                                    .text_color(rgb(t.text_muted))
                                                    .whitespace_nowrap()
                                                    .child(format!(
                                                        "#{} · {} · {} 字 · {} 行",
                                                        format_commas(ix + 1),
                                                        format_compact_bytes(live_bytes),
                                                        format_commas(live_chars),
                                                        live_lines
                                                    )),
                                            ),
                                    ),
                            )
                            // 原生多行输入区
                            .child(Textarea::new(&self.input).h(px(textarea_h)));

                        // 实时内联公式预览带：编辑含 $...$/$$...$$ 段落时即时呈现 Typst 渲染效果
                        if let Some((entry, _)) = live_math_preview {
                            body_col = body_col.child(
                                div()
                                    .w_full()
                                    .max_h(px(164.0))
                                    .overflow_hidden()
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.bg_math_card))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(9.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.accent_bar))
                                            .child(self.tr("Σ 实时公式预览", "Σ Live Math Preview")),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(
                                                img(entry.image)
                                                    .w(px(entry.logical_w))
                                                    .h(px(entry.logical_h)),
                                            ),
                                    ),
                            );
                        } else if let Some(err) = live_math_err {
                            body_col = body_col.child(
                                div()
                                    .w_full()
                                    .px(px(10.0))
                                    .py(px(4.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.danger_bg))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.danger))
                                    .child(crate::i18n::tr_owned(
                                        self.lang(),
                                        format!("Σ 公式语法提示：{err}"),
                                        format!("Σ Math syntax hint: {err}"),
                                    )),
                            );
                        }

                        // 卡片底栏：左下角（+ 下方插块）+ 右下角快捷键轻提示
                        body_col = body_col.child(
                            div()
                                .w_full()
                                .h(px(22.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .id(("active-insert-below", ix))
                                        .flex_shrink_0()
                                        .px(px(7.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(rgb(t.bg_elevated))
                                        .border_1()
                                        .border_color(rgb(t.border_hairline))
                                        .text_size(px(10.0))
                                        .text_color(rgb(t.text_secondary))
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                cx.stop_propagation();
                                            }),
                                        )
                                        .on_click(cx.listener(
                                            move |this, _ev: &ClickEvent, window, cx| {
                                                cx.stop_propagation();
                                                this.insert_and_edit_after(Some(ix), window, cx);
                                            },
                                        ))
                                        .child(self.tr("+ 下方插块", "+ Insert Below")),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .text_size(px(9.5))
                                        .text_color(rgb(t.text_muted))
                                        .whitespace_nowrap()
                                        .child(self.tr(
                                            "Ctrl+Shift+Enter 上插 · Ctrl+Enter 下插",
                                            "Ctrl+Shift+Enter Above · Ctrl+Enter Below",
                                        )),
                                ),
                        );

                        body_col
                    }),
            )
            .into_any_element()
    }

    /// 渲染预览态富文本块：走视口 AST 缓存，零 Input 开销，支持流式鼠标拖拽单块划词与跨块连选。
    pub(super) fn render_preview_block(
        &mut self,
        ix: usize,
        scale_factor: f32,
        content_w: f32,
        current_match_block: Option<usize>,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_code_chunk = self.doc.code_chunks.get(ix).copied().unwrap_or(false);
        let is_hard_split = self.doc.hard_splits.get(ix).copied().unwrap_or(false)
            && !is_code_chunk
            && markdown::is_unbroken_hard_chunk(self.doc.block_text(ix).as_bytes());
        let is_current_match = current_match_block == Some(ix);
        let is_search_hit = self.search_open && self.match_set.contains(&ix);
        let is_selected = self.selected_block == Some(ix);
        let is_in_sel = self.is_block_in_canvas_selection(ix, false);

        let border_color = if is_current_match {
            t.accent
        } else if is_in_sel {
            t.accent_bar
        } else if is_search_hit {
            t.amber
        } else if is_selected {
            t.border_subtle
        } else {
            t.bg_canvas
        };

        let tm = self.settings.typography_metrics();
        let pad_v = (tm.paragraph_gap * 0.5 + 3.0).clamp(2.0, 20.0);
        let node_gap = tm.paragraph_gap.clamp(2.0, 32.0);
        let mut container = div()
            .id(("row", ix))
            .w_full()
            .h_full()
            .px(px(12.0))
            .py(px(pad_v))
            .flex()
            .flex_col()
            .gap(px(node_gap))
            .overflow_hidden()
            .rounded(px(8.0))
            .border_1()
            .border_color(rgb(border_color))
            .hover(move |s| s.bg(rgb(t.bg_hover)))
            .cursor_text()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu = None;
                    let mx = ev.position.x.as_f32();
                    let my = ev.position.y.as_f32();
                    let hit = this
                        .visible_row_bounds
                        .try_borrow()
                        .ok()
                        .and_then(|list| {
                            list.iter()
                                .copied()
                                .find(|b| !b.source_pane && b.ix == ix)
                        });
                    let off = if let Some(b) = hit {
                        this.map_pointer_to_block_offset(ix, false, mx, my, b.x, b.y, b.w, b.h)
                    } else {
                        0
                    };
                    let pt = CanvasSelectionPoint {
                        block_ix: ix,
                        offset: off,
                    };
                    if ev.modifiers.shift {
                        let anchor = this
                            .canvas_selection
                            .map(|s| s.anchor)
                            .or_else(|| {
                                this.selected_block.map(|bix| CanvasSelectionPoint {
                                    block_ix: bix,
                                    offset: 0,
                                })
                            })
                            .unwrap_or(pt);
                        if this.active_block.is_some() {
                            this.commit_active_block(Some(window), cx);
                        }
                        this.canvas_selection = Some(CanvasSelection {
                            anchor,
                            focus: pt,
                            source_pane: false,
                        });
                        this.selected_block = Some(ix);
                        this.suppress_click_activate_until =
                            Some(Instant::now() + Duration::from_millis(320));
                        this.focus_handle.focus(window, cx);
                        cx.notify();
                        return;
                    }
                    if this.canvas_selection.is_some() {
                        this.canvas_selection = None;
                        cx.notify();
                    }
                    this.start_drag_select(pt, false, mx, my, false);
                }),
            )
            .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                cx.stop_propagation();
                if this.should_suppress_click_activate() {
                    return;
                }
                this.clear_canvas_selection();
                let pos = ev.position();
                let hit = this
                    .visible_row_bounds
                    .try_borrow()
                    .ok()
                    .and_then(|list| list.iter().copied().find(|b| !b.source_pane && b.ix == ix));
                let click_off = hit.map(|b| {
                    this.map_click_to_source_offset(
                        ix,
                        false,
                        pos.x.as_f32(),
                        pos.y.as_f32(),
                        b.x,
                        b.y,
                        b.w,
                        b.h,
                    )
                });
                this.activate_block_with_cursor(ix, click_off, window, cx);
            }));
        if !self.settings.font_family.trim().is_empty() {
            container = container.font_family(SharedString::from(
                self.settings.font_family.trim().to_owned(),
            ));
        }

        // 4096B 硬截断分块专属防崩卡片（对齐 ui-reference.html）
        if is_hard_split {
            let snippet = truncate(&self.doc.row_text(ix), 190);
            let byte_len = self.doc.blocks.get(ix).map(|b| b.len()).unwrap_or(0);
            let snippet_el: AnyElement =
                if let Some(sel) = self.block_selection_byte_range(ix, false, &snippet) {
                    let hl = merge_text_selection_highlight(&snippet, Vec::new(), sel, t);
                    StyledText::new(snippet)
                        .with_highlights(hl)
                        .into_any_element()
                } else {
                    snippet.into_any_element()
                };
            return container
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(pill_badge(
                            "⚡ HARD CHUNK CAP (4,096B UTF-8 BOUNDARY SPLIT)",
                            t.amber,
                            t.amber_soft_bg,
                        ))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(rgb(t.text_muted))
                                .child(format!("#{} · {} B · 点击展开源码", format_commas(ix), byte_len)),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .p(px(8.0))
                        .rounded(px(6.0))
                        .bg(rgb(t.bg_code_card))
                        .border_1()
                        .border_color(rgb(t.border_hairline))
                        .text_size(px(11.5))
                        .line_height(px(17.5))
                        .text_color(rgb(t.text_secondary))
                        .child(snippet_el),
                )
                .into_any_element();
        }

        let block = self.rich_block_for(ix);
        if block.nodes.is_empty() {
            return container
                .child(
                    div()
                        .text_size(px(13.0))
                        .italic()
                        .text_color(rgb(t.text_muted))
                        .child("空白段落 — 点击输入 Markdown 正文、代码块或 $LaTeX$ 公式…"),
                )
                .into_any_element();
        }

        if !self.is_canvas_scrollbar_dragging()
            && !self.is_split_divider_dragging()
            && self.maybe_sync_rich_block_height(ix, &block, content_w)
        {
            cx.notify();
        }

        let is_single_math =
            block.nodes.len() == 1 && matches!(block.nodes.first(), Some(RichNode::DisplayMath { .. }));

        self.current_preview_sel = if is_in_sel {
            let plain = collect_rich_block_plain_text(&block);
            self.block_selection_byte_range(ix, false, &plain)
        } else {
            None
        };
        self.preview_text_cursor = 0;

        for (node_idx, node) in block.nodes.iter().enumerate() {
            if node_idx > 0 {
                self.preview_text_cursor += 1;
            }
            let el = self.render_rich_node(
                ix,
                node_idx,
                node,
                scale_factor,
                is_single_math,
                t,
                cx,
            );
            container = container.child(el);
        }

        self.current_preview_sel = None;
        self.preview_text_cursor = 0;

        container.into_any_element()
    }

    pub(super) fn render_rich_node(
        &mut self,
        ix: usize,
        node_idx: usize,
        node: &RichNode,
        scale_factor: f32,
        is_single_math: bool,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tm = self.settings.typography_metrics();
        let body_weight = gpui_font_weight(tm.font_weight);
        match node {
            RichNode::Heading { level, content } => {
                let (size, line_h) = tm.heading_metrics(*level);
                let color = match *level {
                    1..=4 => t.text_primary,
                    5 => t.text_secondary,
                    _ => t.text_muted,
                };
                let mut h = div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(self.render_inline_items(
                        ix,
                        node_idx,
                        content,
                        size,
                        line_h,
                        FontWeight::BOLD,
                        color,
                        scale_factor,
                        t,
                        cx,
                    ));
                if *level <= 2 {
                    h = h.child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
                }
                h.into_any_element()
            }
            RichNode::Paragraph { content } => self
                .render_inline_items(
                    ix,
                    node_idx,
                    content,
                    tm.body_size(),
                    tm.body_line_h(),
                    body_weight,
                    t.text_primary,
                    scale_factor,
                    t,
                    cx,
                )
                .into_any_element(),
            RichNode::Quote { lines } => {
                let (q_size, q_lh) = tm.quote_metrics();
                let mut body = div().flex_1().min_w_0().flex().flex_col().gap(px(4.0));
                for (li, line) in lines.iter().enumerate() {
                    if li > 0 {
                        self.preview_text_cursor += 1;
                    }
                    body = body.child(self.render_inline_items(
                        ix,
                        (node_idx << 4) ^ li,
                        line,
                        q_size,
                        q_lh,
                        body_weight,
                        t.text_secondary,
                        scale_factor,
                        t,
                        cx,
                    ));
                }
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .bg(rgb(t.bg_quote))
                    .child(
                        div()
                            .w(px(3.0))
                            .rounded(px(2.0))
                            .bg(rgb(t.accent_bar)),
                    )
                    .child(body)
                    .into_any_element()
            }
            RichNode::List { items } => {
                let (list_sz, list_lh) = tm.list_metrics();
                let mut col = div().w_full().flex().flex_col().gap(px(5.0));
                for (li, item) in items.iter().enumerate() {
                    if li > 0 {
                        self.preview_text_cursor += 1;
                    }
                    let indent = f32::from(item.depth) * 18.0;
                    let marker_el: AnyElement = match item.marker {
                        ListMarker::Bullet(depth) => div()
                            .w(px(16.0))
                            .pt(px(1.0))
                            .text_size(px((list_sz - 1.0).max(11.0)))
                            .text_color(rgb(t.accent_bar))
                            .child(if depth == 0 { "•" } else { "◦" })
                            .into_any_element(),
                        ListMarker::Ordered(n) => div()
                            .min_w(px(20.0))
                            .pt(px(1.0))
                            .text_size(px((list_sz - 1.5).max(11.0)))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.text_muted))
                            .child(format!("{n}."))
                            .into_any_element(),
                        ListMarker::Task { checked, ordinal } => {
                            let uid = (ix << 8) ^ ordinal;
                            div()
                                .id(("task-chk", uid))
                                .w(px(20.0))
                                .h(px(20.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.0))
                                .text_size(px(list_sz))
                                .text_color(rgb(if checked { t.emerald } else { t.text_muted }))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_elevated)))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                        cx.stop_propagation();
                                    }),
                                )
                                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                    cx.stop_propagation();
                                    this.toggle_task(ix, ordinal, cx);
                                }))
                                .child(if checked { "☑" } else { "☐" })
                                .into_any_element()
                        }
                    };

                    let item_color = match item.marker {
                        ListMarker::Task { checked: true, .. } => t.text_muted,
                        _ => t.text_primary,
                    };
                    let content_el = self.render_inline_items(
                        ix,
                        (node_idx << 6) ^ li,
                        &item.content,
                        list_sz,
                        list_lh,
                        body_weight,
                        item_color,
                        scale_factor,
                        t,
                        cx,
                    );
                    col = col.child(
                        div()
                            .w_full()
                            .pl(px(indent))
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(6.0))
                            .child(div().flex_shrink_0().child(marker_el))
                            .child(div().flex_1().min_w_0().child(content_el)),
                    );
                }
                col.into_any_element()
            }
            RichNode::CodeBlock { lang, code } => {
                let display_lang = syntax::language_display_name(lang);
                let lang_accent = syntax::language_accent_color(lang, self.dark);
                let line_count = code.lines().count().max(1);
                let is_copied = self
                    .copied_code_block
                    .is_some_and(|(b, at)| b == ix && at.elapsed() < Duration::from_secs(2));
                let copy_payload = code.clone();
                let copy_uid = (ix << 4) ^ node_idx;

                let seg_start = self.preview_text_cursor;
                let seg_end = seg_start + code.len();
                self.preview_text_cursor = seg_end;
                let syntax_hl = syntax::highlight_code(lang, code, self.dark);
                let final_hl = if let Some(ref sel) = self.current_preview_sel {
                    let ov_s = sel.start.max(seg_start);
                    let ov_e = sel.end.min(seg_end);
                    if ov_s < ov_e {
                        let local = (ov_s - seg_start)..(ov_e - seg_start);
                        merge_text_selection_highlight(code, syntax_hl, local, t)
                    } else {
                        syntax_hl
                    }
                } else {
                    syntax_hl
                };
                let code_el: AnyElement = if final_hl.is_empty() {
                    code.clone().into_any_element()
                } else {
                    StyledText::new(code.clone())
                        .with_highlights(final_hl)
                        .into_any_element()
                };

                div()
                    .w_full()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_code_card))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(28.0))
                            .px(px(10.0))
                            .bg(rgb(t.bg_code_header))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(
                                        div()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(lang_accent)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(lang_accent))
                                            .child(display_lang),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!("{line_count} 行")),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("copy-code", copy_uid))
                                    .h(px(20.0))
                                    .px(px(8.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.0))
                                    .bg(rgb(if is_copied {
                                        t.emerald_soft_bg
                                    } else {
                                        t.bg_elevated
                                    }))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(if is_copied {
                                        t.emerald
                                    } else {
                                        t.text_secondary
                                    }))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_payload.clone(),
                                            ));
                                            this.copied_code_block = Some((ix, Instant::now()));
                                            this.show_toast("✓ 已复制代码块到剪贴板", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child(if is_copied { "✓ 已复制" } else { "复制代码" }),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .w_full()
                            .px(px(12.0))
                            .py(px(9.0))
                            .text_size(px(12.0))
                            .line_height(px(18.5))
                            .text_color(rgb(t.text_primary))
                            .child(code_el),
                    )
                    .into_any_element()
            }
            RichNode::DisplayMath { latex } => {
                let seg_start = self.preview_text_cursor;
                let seg_end = seg_start + latex.len() + 6;
                self.preview_text_cursor = seg_end;
                let math_selected = self
                    .current_preview_sel
                    .as_ref()
                    .is_some_and(|sel| sel.start < seg_end && sel.end > seg_start);
                let is_dark = self.dark;
                self.ensure_formula(
                    ix,
                    latex.clone(),
                    true,
                    scale_factor,
                    is_dark,
                    is_single_math,
                    cx,
                );
                let key = typst_engine::formula_key(latex, true, scale_factor, is_dark);
                let entry = self.formulas.get(&key).cloned();
                let err = self.formula_errors.get(&key).cloned();
                self.render_display_math_card(
                    ix,
                    node_idx,
                    latex,
                    scale_factor,
                    entry.as_ref(),
                    err.as_ref(),
                    math_selected,
                    t,
                    cx,
                )
            }
            RichNode::Image {
                alt,
                src,
                width_hint,
            } => {
                self.preview_text_cursor += alt.len() + src.len() + 5;
                self.render_image_card(
                    ix,
                    node_idx,
                    alt,
                    src,
                    *width_hint,
                    scale_factor,
                    t,
                    cx,
                )
            }
            RichNode::Table { headers, rows } => {
                let (tbl_sz, tbl_lh) = tm.table_metrics();
                let hdr_lh = (tbl_lh - 0.5).max(16.0);
                let col_count = headers
                    .len()
                    .max(rows.iter().map(|r| r.len()).max().unwrap_or(0))
                    .max(1);
                let total_rows = rows.len() + usize::from(!headers.is_empty());
                let is_copied = self
                    .copied_table_block
                    .is_some_and(|(b, at)| b == ix && at.elapsed() < Duration::from_secs(2));
                let raw_source = if self.active_block == Some(ix) {
                    self.input.read(cx).value().to_string()
                } else {
                    self.doc.edit_text(ix)
                };
                let copy_payload = table_markdown_for_copy(&raw_source, headers, rows);
                let copy_uid = (ix << 4) ^ node_idx;

                let mut tbl = div()
                    .w_full()
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    // 表格非编辑态顶部工具栏：左元信息 + 右上角「复制表格」按钮
                    .child(
                        div()
                            .h(px(28.0))
                            .px(px(10.0))
                            .bg(rgb(t.bg_code_header))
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
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.accent_bar))
                                            .child("表格"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!("{total_rows} 行 × {col_count} 列")),
                                    ),
                            )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child({
                                                let edit_headers = headers.clone();
                                                let edit_rows = rows.clone();
                                                div()
                                                    .id(("edit-table", copy_uid))
                                                    .h(px(20.0))
                                                    .px(px(8.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(4.0))
                                                    .bg(rgb(t.accent_soft_bg))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(t.accent_bar))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, window, cx| {
                                                            cx.stop_propagation();
                                                            this.open_table_editor(
                                                                ix,
                                                                &edit_headers,
                                                                &edit_rows,
                                                                window,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child("✎ 编辑表格")
                                            })
                                            .child(
                                                div()
                                                    .id(("copy-table", copy_uid))
                                                    .h(px(20.0))
                                                    .px(px(8.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(4.0))
                                                    .bg(rgb(if is_copied {
                                                        t.emerald_soft_bg
                                                    } else {
                                                        t.bg_elevated
                                                    }))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(if is_copied {
                                                        t.emerald
                                                    } else {
                                                        t.text_secondary
                                                    }))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                        }),
                                                    )
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, _window, cx| {
                                                            cx.stop_propagation();
                                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                                copy_payload.clone(),
                                                            ));
                                                            this.copied_table_block = Some((ix, Instant::now()));
                                                            this.show_toast("✓ 已复制表格 Markdown 到剪贴板", false);
                                                            cx.notify();
                                                        },
                                                    ))
                                                    .child(if is_copied { "✓ 已复制" } else { "复制表格" }),
                                            ),
                                    ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));

                let mut wrote_row = false;
                if !headers.is_empty() {
                    let mut hrow = div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .bg(rgb(t.bg_table_header));
                    for ci in 0..col_count {
                        if ci > 0 {
                            self.preview_text_cursor += 1;
                            hrow = hrow.child(div().w(px(1.0)).bg(rgb(t.border_hairline)));
                        }
                        let cell_el: AnyElement = if let Some(cell) = headers.get(ci) {
                            self.render_inline_items(
                                ix,
                                (node_idx << 8) ^ ci,
                                cell,
                                tbl_sz,
                                hdr_lh,
                                FontWeight::SEMIBOLD,
                                t.text_primary,
                                scale_factor,
                                t,
                                cx,
                            )
                        } else {
                            div().into_any_element()
                        };
                        hrow = hrow.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .py(px(6.0))
                                .child(cell_el),
                        );
                    }
                    tbl = tbl.child(hrow);
                    wrote_row = true;
                }

                for (ri, row) in rows.iter().enumerate() {
                    if wrote_row {
                        self.preview_text_cursor += 1;
                    }
                    if !headers.is_empty() || ri > 0 {
                        tbl = tbl.child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)));
                    }
                    let row_bg = if ri % 2 == 1 {
                        t.bg_table_alt
                    } else {
                        t.bg_canvas
                    };
                    let mut rdiv = div().w_full().flex().flex_row().bg(rgb(row_bg));
                    for ci in 0..col_count {
                        if ci > 0 {
                            self.preview_text_cursor += 1;
                            rdiv = rdiv.child(div().w(px(1.0)).bg(rgb(t.border_hairline)));
                        }
                        let cell_el: AnyElement = if let Some(cell) = row.get(ci) {
                            self.render_inline_items(
                                ix,
                                (node_idx << 8) ^ ((ri + 1) << 4) ^ ci,
                                cell,
                                tbl_sz,
                                tbl_lh,
                                body_weight,
                                t.text_secondary,
                                scale_factor,
                                t,
                                cx,
                            )
                        } else {
                            div().into_any_element()
                        };
                        rdiv = rdiv.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .px(px(10.0))
                                .py(px(5.5))
                                .child(cell_el),
                        );
                    }
                    tbl = tbl.child(rdiv);
                    wrote_row = true;
                }
                tbl.into_any_element()
            }
            RichNode::Alert { kind, lines } => {
                let (q_size, q_lh) = tm.quote_metrics();
                let (accent, soft_bg) = match kind {
                    markdown::AlertKind::Note => (t.accent_bar, t.accent_soft_bg),
                    markdown::AlertKind::Tip => (t.emerald, t.emerald_soft_bg),
                    markdown::AlertKind::Important => (t.accent, t.accent_soft_bg),
                    markdown::AlertKind::Warning => (t.amber, t.amber_soft_bg),
                    markdown::AlertKind::Caution => (t.danger, t.danger_bg),
                };
                let mut body = div().flex_1().min_w_0().flex().flex_col().gap(px(5.0)).child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(accent))
                        .child(kind.icon())
                        .child(kind.label()),
                );
                for (li, line) in lines.iter().enumerate() {
                    if li > 0 {
                        self.preview_text_cursor += 1;
                    }
                    body = body.child(self.render_inline_items(
                        ix,
                        (node_idx << 4) ^ li,
                        line,
                        q_size,
                        q_lh,
                        body_weight,
                        t.text_primary,
                        scale_factor,
                        t,
                        cx,
                    ));
                }
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .px(px(12.0))
                    .py(px(10.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(soft_bg))
                    .child(div().w(px(3.5)).rounded(px(2.0)).bg(rgb(accent)))
                    .child(body)
                    .into_any_element()
            }
            RichNode::Details {
                summary,
                body_lines,
            } => {
                let is_open = self.expanded_details.contains(&(ix, node_idx));
                self.preview_text_cursor += summary.len();
                for l in body_lines {
                    self.preview_text_cursor += 1 + l.len();
                }
                let uid = (ix << 6) ^ node_idx;
                let mut card = div()
                    .w_full()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id(("details-toggle", uid))
                            .w_full()
                            .px(px(12.0))
                            .py(px(8.0))
                            .bg(rgb(t.bg_code_header))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                    cx.stop_propagation();
                                }),
                            )
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                cx.stop_propagation();
                                if !this.expanded_details.remove(&(ix, node_idx)) {
                                    this.expanded_details.insert((ix, node_idx));
                                }
                                let blk = this.rich_block_for(ix);
                                let w = this.last_preview_content_w;
                                let _ = this.maybe_sync_rich_block_height(ix, &blk, w);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.accent_bar))
                                    .child(if is_open { "▾" } else { "▸" }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(summary.clone()),
                            ),
                    );
                if is_open {
                    let body_text = body_lines.join("\n");
                    card = card
                        .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                        .child(
                            div()
                                .w_full()
                                .px(px(14.0))
                                .py(px(10.0))
                                .text_size(px(tm.body_size()))
                                .line_height(px(tm.body_line_h()))
                                .text_color(rgb(t.text_secondary))
                                .child(body_text),
                        );
                }
                card.into_any_element()
            }
            RichNode::Frontmatter { entries } => {
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        self.preview_text_cursor += 1;
                    }
                    self.preview_text_cursor += k.len() + 2 + v.len();
                }
                let mut rows_wrap = div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(9.0))
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(8.0));
                for (k, v) in entries {
                    rows_wrap = rows_wrap.child(
                        div()
                            .px(px(8.0))
                            .py(px(3.0))
                            .rounded(px(5.0))
                            .bg(rgb(t.bg_canvas))
                            .border_1()
                            .border_color(rgb(t.border_hairline))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .text_size(px(11.0))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .child(k.clone()),
                            )
                            .child(div().text_color(rgb(t.text_primary)).child(v.clone())),
                    );
                }
                div()
                    .w_full()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(26.0))
                            .px(px(12.0))
                            .bg(rgb(t.bg_code_header))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_secondary))
                                    .child("YAML Frontmatter · 文档元信息"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(format!("{} 项属性", entries.len())),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(rows_wrap)
                    .into_any_element()
            }
            RichNode::FootnoteDef { label, content } => {
                self.preview_text_cursor += label.len() + 5;
                let (q_size, q_lh) = tm.quote_metrics();
                let body_el = self.render_inline_items(
                    ix,
                    (node_idx << 4) ^ 9,
                    content,
                    q_size,
                    q_lh,
                    body_weight,
                    t.text_secondary,
                    scale_factor,
                    t,
                    cx,
                );
                div()
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .bg(rgb(t.bg_elevated))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(6.0))
                            .py(px(1.5))
                            .rounded(px(4.0))
                            .bg(rgb(t.accent_soft_bg))
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.accent_bar))
                            .flex_shrink_0()
                            .child(format!("[^{label}]")),
                    )
                    .child(div().flex_1().min_w_0().child(body_el))
                    .into_any_element()
            }
            RichNode::Mermaid { code } => {
                self.preview_text_cursor += code.len();
                let is_dark = self.dark;
                self.ensure_mermaid(ix, code.clone(), scale_factor, is_dark, cx);
                let key = crate::mermaid::mermaid_key(code, scale_factor, is_dark);
                let entry = self.formulas.get(&key).cloned();
                let err = self.formula_errors.get(&key).cloned();
                let copy_code = code.clone();
                let copy_uid = (ix << 5) ^ node_idx;

                let stage: AnyElement = if let Some(entry) = entry {
                    let max_w = (self.last_preview_content_w - 28.0).max(200.0);
                    let scale = if entry.logical_w > max_w {
                        max_w / entry.logical_w.max(1.0)
                    } else {
                        1.0
                    };
                    div()
                        .w_full()
                        .py(px(10.0))
                        .px(px(12.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            img(entry.image)
                                .w(px(entry.logical_w * scale))
                                .h(px(entry.logical_h * scale)),
                        )
                        .into_any_element()
                } else if let Some(err_msg) = err {
                    div()
                        .w_full()
                        .p(px(10.0))
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(rgb(t.amber))
                                .child(format!("Mermaid 降级源码展示：{err_msg}")),
                        )
                        .child(
                            div()
                                .p(px(8.0))
                                .rounded(px(5.0))
                                .bg(rgb(t.bg_code_card))
                                .text_size(px(11.5))
                                .text_color(rgb(t.text_secondary))
                                .child(code.clone()),
                        )
                        .into_any_element()
                } else {
                    div()
                        .w_full()
                        .h(px(110.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.5))
                        .text_color(rgb(t.text_muted))
                        .child("正在以纯 Rust + Typst 矢量管线渲染 Mermaid 图表…")
                        .into_any_element()
                };

                div()
                    .w_full()
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(rgb(t.border_hairline))
                    .bg(rgb(t.bg_math_card))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .h(px(28.0))
                            .px(px(10.0))
                            .bg(rgb(t.bg_code_header))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .w(px(7.0))
                                            .h(px(7.0))
                                            .rounded(px(4.0))
                                            .bg(rgb(t.emerald)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.emerald))
                                            .child("Mermaid · 原生矢量图"),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("copy-mmd", copy_uid))
                                    .h(px(20.0))
                                    .px(px(8.0))
                                    .flex()
                                    .items_center()
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_code.clone(),
                                            ));
                                            this.show_toast("✓ 已复制 Mermaid 源码", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child("复制源码"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(stage)
                    .into_any_element()
            }
            RichNode::Rule => {
                self.preview_text_cursor += 3;
                div()
                    .w_full()
                    .py(px(8.0))
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_subtle)))
                    .into_any_element()
            }
        }
    }

    /// 渲染一段行内元素：
    /// - 无行内公式时合并为单个 `StyledText::with_highlights`，走 GPUI 原生整段自动换行；
    /// - 含行内公式时用 `flex_wrap` 混排（并将长文本按词/字边界切块，确保围绕公式平滑折行）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_inline_items(
        &mut self,
        ix: usize,
        sub_seed: usize,
        items: &[InlineItem],
        base_size: f32,
        line_h: f32,
        base_weight: FontWeight,
        base_color: u32,
        scale_factor: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_embedded = items
            .iter()
            .any(|item| matches!(item, InlineItem::Math { .. } | InlineItem::Image { .. }));

        if !has_embedded {
            let mut full_text = String::new();
            let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();
            for item in items {
                if let InlineItem::Text { text, style } = item {
                    let start = full_text.len();
                    full_text.push_str(text);
                    let end = full_text.len();
                    if start < end {
                        if let Some(hl) = span_highlight(*style, base_weight, t) {
                            highlights.push((start..end, hl));
                        }
                    }
                }
            }
            let seg_start = self.preview_text_cursor;
            let seg_end = seg_start + full_text.len();
            self.preview_text_cursor = seg_end;
            if let Some(ref sel) = self.current_preview_sel {
                let ov_s = sel.start.max(seg_start);
                let ov_e = sel.end.min(seg_end);
                if ov_s < ov_e {
                    let local_sel = (ov_s - seg_start)..(ov_e - seg_start);
                    highlights = merge_text_selection_highlight(&full_text, highlights, local_sel, t);
                }
            }
            let styled = if highlights.is_empty() {
                StyledText::new(full_text)
            } else {
                StyledText::new(full_text).with_highlights(highlights)
            };
            return div()
                .w_full()
                .text_size(px(base_size))
                .line_height(px(line_h))
                .font_weight(base_weight)
                .text_color(rgb(base_color))
                .child(styled)
                .into_any_element();
        }

        // 含行内公式的段落：使用 flex_wrap 混排，并切分长文本防止单块过宽撑破折行。
        let mut flow = div()
            .w_full()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap_y(px(3.0));

        for (item_i, item) in items.iter().enumerate() {
            match item {
                InlineItem::Text { text, style } => {
                    let chunk_chars = if base_size <= 13.0 { 8 } else { 18 };
                    for chunk in split_wrap_chunks(text, chunk_chars) {
                        let c_start = self.preview_text_cursor;
                        let c_end = c_start + chunk.len();
                        self.preview_text_cursor = c_end;
                        let local_sel = self.current_preview_sel.as_ref().and_then(|sel| {
                            let ov_s = sel.start.max(c_start);
                            let ov_e = sel.end.min(c_end);
                            (ov_s < ov_e).then_some((ov_s - c_start)..(ov_e - c_start))
                        });
                        flow = flow.child(render_inline_text_span(
                            chunk,
                            *style,
                            base_size,
                            base_weight,
                            base_color,
                            local_sel,
                            t,
                        ));
                    }
                }
                InlineItem::Math { latex, display } => {
                    let token_len = if *display {
                        latex.len() + 4
                    } else {
                        latex.len() + 2
                    };
                    let m_start = self.preview_text_cursor;
                    let m_end = m_start + token_len;
                    self.preview_text_cursor = m_end;
                    let math_sel = self
                        .current_preview_sel
                        .as_ref()
                        .is_some_and(|sel| sel.start < m_end && sel.end > m_start);

                    let is_dark = self.dark;
                    self.ensure_formula(
                        ix,
                        latex.clone(),
                        *display,
                        scale_factor,
                        is_dark,
                        false,
                        cx,
                    );
                    let key = typst_engine::formula_key(latex, *display, scale_factor, is_dark);
                    let entry = self.formulas.get(&key).cloned();
                    let err = self.formula_errors.get(&key).cloned();
                    let zoom_latex = latex.clone();
                    let uid = (ix << 10) ^ (sub_seed << 4) ^ item_i;

                    let math_el: AnyElement = if let Some(entry) = entry {
                        let mut chip = div()
                            .id(("inline-math", uid))
                            .px(px(3.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(rgb(t.accent_soft_bg)))
                            .on_click(cx.listener(
                                move |this, ev: &ClickEvent, window, cx| {
                                    if ev.click_count() >= 2 || ev.modifiers().shift {
                                        cx.stop_propagation();
                                        let sf = window.scale_factor().clamp(1.0, 4.0);
                                        this.open_formula_modal(ix, zoom_latex.clone(), sf, cx);
                                    }
                                },
                            ))
                            .child(
                                img(entry.image)
                                    .w(px(entry.logical_w))
                                    .h(px(entry.logical_h)),
                            );
                        if math_sel {
                            chip = chip.bg(rgb(selection_highlight_bg(t)));
                        }
                        chip.into_any_element()
                    } else if let Some(message) = err {
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(rgb(t.danger_bg))
                            .text_size(px(11.0))
                            .text_color(rgb(t.danger))
                            .child(format!("⚠ {latex} ({message})"))
                            .into_any_element()
                    } else {
                        div()
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .bg(rgb(if math_sel {
                                selection_highlight_bg(t)
                            } else {
                                t.bg_math_card
                            }))
                            .text_size(px(12.0))
                            .text_color(rgb(t.accent_bar))
                            .child(format!("${latex}$"))
                            .into_any_element()
                    };
                    flow = flow.child(math_el);
                }
                InlineItem::Image {
                    alt,
                    src,
                    width_hint,
                } => {
                    self.preview_text_cursor += alt.len() + src.len() + 5;
                    let img_card = self.render_image_card(
                        ix,
                        (sub_seed << 4) ^ item_i,
                        alt,
                        src,
                        *width_hint,
                        scale_factor,
                        t,
                        cx,
                    );
                    flow = flow.child(div().w_full().pt(px(4.0)).child(img_card));
                }
            }
        }
        flow.into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_display_math_card(
        &self,
        ix: usize,
        node_idx: usize,
        latex: &str,
        scale_factor: f32,
        entry: Option<&FormulaEntry>,
        error: Option<&String>,
        selected: bool,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if latex.trim().is_empty() {
            return div()
                .w_full()
                .px(px(14.0))
                .py(px(14.0))
                .rounded(px(9.0))
                .border_1()
                .border_color(rgb(if selected { t.accent } else { t.border_hairline }))
                .bg(rgb(if selected {
                    t.accent_soft_bg
                } else {
                    t.bg_math_card
                }))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.0))
                .italic()
                .text_color(rgb(t.text_muted))
                .child("∑ 空白公式块 — 点击在 $$ 之间输入 LaTeX / Typst 数学公式…")
                .into_any_element();
        }
        if let Some(message) = error {
            return div()
                .w_full()
                .p(px(12.0))
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(t.danger))
                .bg(rgb(t.danger_bg))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(t.danger))
                        .child(format!("⚠ Typst / MiTeX 语法降级保护（零 Panic）— {message}")),
                )
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(rgb(t.text_primary))
                        .child(format!("$$\n{latex}\n$$")),
                )
                .into_any_element();
        }

        let uid = (ix << 6) ^ node_idx;
        let zoom_latex = latex.to_owned();
        let copy_latex = latex.to_owned();

        let body: AnyElement = if let Some(entry) = entry {
            img(entry.image.clone())
                .w(px(entry.logical_w))
                .h(px(entry.logical_h))
                .into_any_element()
        } else {
            div()
                .py(px(12.0))
                .text_size(px(12.5))
                .text_color(rgb(t.accent_bar))
                .child(format!("∑ 正在编译公式… {latex}"))
                .into_any_element()
        };

        div()
            .w_full()
            .px(px(14.0))
            .py(px(10.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(if selected { t.accent } else { t.border_hairline }))
            .bg(rgb(if selected {
                t.accent_soft_bg
            } else {
                t.bg_math_card
            }))
            .flex()
            .flex_col()
            .gap(px(4.0))
            // 卡片右上角工具胶囊：一键 2x 放大 & 复制 LaTeX
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(t.text_muted))
                            .child(if let Some(e) = entry {
                                format!(
                                    "Typst · BGRA8 · {}×{}px",
                                    e.pixel_w, e.pixel_h
                                )
                            } else {
                                "Typst Async Queue".to_owned()
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id(("math-copy", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_latex.clone(),
                                            ));
                                            this.show_toast("✓ 已复制 LaTeX 源码", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child("复制"),
                            )
                            .child(
                                div()
                                    .id(("math-zoom", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.accent_soft_bg))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            this.open_formula_modal(
                                                ix,
                                                zoom_latex.clone(),
                                                scale_factor,
                                                cx,
                                            );
                                        },
                                    ))
                                    .child("🔍 2x 放大"),
                            ),
                    ),
            )
            // 公式主体居中展示
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .py(px(4.0))
                    .child(body),
            )
            .into_any_element()
    }

    /// 渲染渐进式图片卡片：
    /// - Stage 0 零解码尺寸占位（0-CLS 无跳动） -> Stage 1 128px 渐进预览 -> Stage 2 Bicubic 高清 BGRA；
    /// - 支持双击或点「🔍 放大」打开 2400px 高清原图灯箱，路径缺失时提供「重试」与「编辑路径」。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_image_card(
        &mut self,
        ix: usize,
        node_idx: usize,
        alt: &str,
        raw_src: &str,
        width_hint: Option<f32>,
        scale_factor: f32,
        t: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_image(ix, raw_src, scale_factor, false, cx);

        let (_source, mkey, key, _target_px_w) = self.resolve_image_keys(raw_src, scale_factor);
        let entry = self.images.get(&key).cloned();
        let meta = self.image_metas.get(&mkey).cloned();
        let err = self.image_errors.get(&key).cloned();
        let (col_max_w, col_max_h) = self.image_column_limits();
        let uid = (ix << 8) ^ node_idx;

        let display_name = if !alt.trim().is_empty() {
            truncate(alt.trim(), 36)
        } else {
            let tail = raw_src
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(raw_src);
            truncate(tail, 36)
        };
        let copy_src = raw_src.to_owned();
        let zoom_alt = alt.to_owned();
        let zoom_src = raw_src.to_owned();

        // 失败 / 离线外链降级卡片（不阻塞主线程，支持一键重试或直接编辑路径）
        if let Some(err_msg) = err {
            let retry_src = raw_src.to_owned();
            return div()
                .w_full()
                .rounded(px(8.0))
                .border_1()
                .border_color(rgb(t.border_subtle))
                .bg(rgb(t.bg_code_card))
                .px(px(12.0))
                .py(px(10.0))
                .flex()
                .flex_col()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(px(8.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(pill_badge("IMAGE", t.amber, t.amber_soft_bg))
                                .child(
                                    div()
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.text_primary))
                                        .child(display_name),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .id(("img-retry", uid))
                                        .px(px(7.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(rgb(t.bg_elevated))
                                        .border_1()
                                        .border_color(rgb(t.border_hairline))
                                        .text_size(px(10.0))
                                        .text_color(rgb(t.text_secondary))
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(rgb(t.bg_hover)))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                cx.stop_propagation();
                                            }),
                                        )
                                        .on_click(cx.listener(
                                            move |this, _ev: &ClickEvent, _window, cx| {
                                                cx.stop_propagation();
                                                let sf = this.last_scale_factor;
                                                let (src_obj, mk, k, _) =
                                                    this.resolve_image_keys(&retry_src, sf);
                                                this.image_errors.remove(&k);
                                                this.image_metas.remove(&mk);
                                                this.images.pop(&k);
                                                image_engine::invalidate_source_cache(&src_obj);
                                                this.ensure_image(ix, &retry_src, sf, false, cx);
                                                cx.notify();
                                            },
                                        ))
                                        .child("重试"),
                                )
                                .child(
                                    div()
                                        .id(("img-edit-err", uid))
                                        .px(px(7.0))
                                        .py(px(1.5))
                                        .rounded(px(4.0))
                                        .bg(rgb(t.accent_soft_bg))
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(t.accent_bar))
                                        .cursor_pointer()
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                                cx.stop_propagation();
                                            }),
                                        )
                                        .on_click(cx.listener(
                                            move |this, _ev: &ClickEvent, window, cx| {
                                                cx.stop_propagation();
                                                this.activate_block(ix, window, cx);
                                            },
                                        ))
                                        .child("编辑路径"),
                                ),
                        ),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(t.danger))
                        .child(truncate(&err_msg, 120)),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(t.text_muted))
                        .child(truncate(raw_src, 110)),
                )
                .into_any_element();
        }

        let (meta_badge, status_pill) = if let Some(ref e) = entry {
            let info = format!(
                "{} · {}×{} · {}",
                e.format_label,
                e.orig_w,
                e.orig_h,
                image_engine::format_bytes(e.file_bytes)
            );
            let pill = match e.quality {
                ImageQuality::Preview => pill_badge("LQIP 渐进预览…", t.amber, t.amber_soft_bg),
                ImageQuality::Full => pill_badge("HD · BGRA8", t.emerald, t.emerald_soft_bg),
            };
            (info, pill)
        } else if let Some(ref m) = meta {
            let info = format!(
                "{} · {}×{} · {}",
                m.format_label,
                m.orig_w,
                m.orig_h,
                image_engine::format_bytes(m.file_bytes)
            );
            (info, pill_badge("渐进解码中…", t.accent_bar, t.accent_soft_bg))
        } else {
            let is_remote = raw_src.starts_with("http://")
                || raw_src.starts_with("https://")
                || raw_src.starts_with("//");
            if is_remote {
                (
                    "拉取远程网络图片…".to_owned(),
                    pill_badge("FETCHING", t.accent_bar, t.accent_soft_bg),
                )
            } else {
                (
                    "探测图片尺寸…".to_owned(),
                    pill_badge("LOADING", t.text_muted, t.bg_elevated),
                )
            }
        };

        let stage_el: AnyElement = if let Some(e) = entry {
            let (lw, lh) = image_engine::compute_logical_size(
                e.orig_w,
                e.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            let dbl_alt = alt.to_owned();
            let dbl_src = raw_src.to_owned();
            div()
                .id(("img-stage", uid))
                .w(px(lw))
                .h(px(lh))
                .rounded(px(6.0))
                .overflow_hidden()
                .cursor_pointer()
                .on_click(cx.listener(move |this, ev: &ClickEvent, _window, cx| {
                    if ev.click_count() >= 2 || ev.modifiers().shift {
                        cx.stop_propagation();
                        this.open_image_modal(ix, dbl_alt.clone(), dbl_src.clone(), cx);
                    }
                }))
                .child(img(e.image).w(px(lw)).h(px(lh)).rounded(px(6.0)))
                .into_any_element()
        } else if let Some(m) = meta {
            let (lw, lh) = image_engine::compute_logical_size(
                m.orig_w,
                m.orig_h,
                col_max_w,
                col_max_h,
                width_hint,
            );
            div()
                .w(px(lw))
                .h(px(lh))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(t.bg_elevated))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(t.accent_bar))
                        .child("⚡ 0-CLS 精确占位 · 正在渐进解码…"),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(t.text_muted))
                        .child(format!("{}×{} · {}", m.orig_w, m.orig_h, m.format_label)),
                )
                .into_any_element()
        } else {
            let is_remote = raw_src.starts_with("http://")
                || raw_src.starts_with("https://")
                || raw_src.starts_with("//");
            let wait_msg = if is_remote {
                format!("正在拉取远程网络图片：{} …", display_name)
            } else {
                format!("正在零解码探测图片尺寸：{} …", display_name)
            };
            div()
                .w_full()
                .h(px(180.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .bg(rgb(t.bg_elevated))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.5))
                .text_color(rgb(t.text_muted))
                .child(wait_msg)
                .into_any_element()
        };

        div()
            .w_full()
            .rounded(px(9.0))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .bg(rgb(t.bg_math_card))
            .px(px(12.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            // 图片顶栏：标题 + 格式分辨率 + 渐进状态 + 复制路径/高清放大
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(status_pill)
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(t.text_primary))
                                    .child(display_name),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(meta_badge),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .id(("img-copy-path", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_src.clone(),
                                            ));
                                            this.show_toast("✓ 已复制图片路径到剪贴板", false);
                                            cx.notify();
                                        },
                                    ))
                                    .child("复制路径"),
                            )
                            .child(
                                div()
                                    .id(("img-zoom", uid))
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.accent_soft_bg))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|_this, _ev: &MouseDownEvent, _window, cx| {
                                            cx.stop_propagation();
                                        }),
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, _window, cx| {
                                            cx.stop_propagation();
                                            this.open_image_modal(
                                                ix,
                                                zoom_alt.clone(),
                                                zoom_src.clone(),
                                                cx,
                                            );
                                        },
                                    ))
                                    .child("🔍 放大"),
                            ),
                    ),
            )
            // 图片居中展示舞台
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(stage_el),
            )
            .into_any_element()
    }

}
