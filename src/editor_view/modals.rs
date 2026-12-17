//! 公式/图片放大灯箱、帮助浮层、安全更新状态机与关于窗口。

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
    // ---------------------------------------------------------------- 2x 公式灯箱与帮助浮层

    pub(super) fn formula_modal_overlay(&self, modal: &FormulaModalState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let copy_latex = modal.latex.clone();
        let edit_ix = modal.block_ix;
        let timing_label = if modal.error.is_some() {
            "Render Failed".to_owned()
        } else {
            match (modal.compile_ms, modal.cache_hit) {
                (Some(ms), true) => format!("LRU Hit · {ms:.3}ms"),
                (Some(ms), false) => format!("Cold 4x · {ms:.2}ms"),
                (None, _) => "Rendering…".to_owned(),
            }
        };
        let stage_body: AnyElement = if modal.loading {
            div()
                .text_size(px(13.0))
                .text_color(rgb(t.accent_bar))
                .child("正在以 4x 超采样光栅化高分公式…")
                .into_any_element()
        } else if let Some(err) = &modal.error {
            div()
                .p(px(12.0))
                .rounded(px(6.0))
                .bg(rgb(t.danger_bg))
                .text_size(px(12.0))
                .text_color(rgb(t.danger))
                .child(format!("渲染失败: {err}"))
                .into_any_element()
        } else if let Some(entry) = &modal.entry {
            img(entry.image.clone())
                .w(px(entry.logical_w))
                .h(px(entry.logical_h))
                .into_any_element()
        } else {
            div().into_any_element()
        };

        div()
            .id("formula-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.formula_modal = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("formula-modal-card")
                    .w(px(680.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 顶栏
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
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
                                    .child(pill_badge(
                                        "BGRA8 VERIFIED · 2x RETINA",
                                        t.emerald,
                                        t.emerald_soft_bg,
                                    ))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(format!(
                                                "scale {:.1}x · {timing_label}",
                                                modal.scale_factor * 4.0
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("modal-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .text_size(px(13.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        |this, _ev: &ClickEvent, window, cx| {
                                            this.formula_modal = None;
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        },
                                    ))
                                    .child("✕"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 高分预览舞台
                    .child(
                        div()
                            .w_full()
                            .min_h(px(200.0))
                            .p(px(28.0))
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(stage_body),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 底栏：源码 + 管线追踪 + 动作按钮
                    .child(
                        div()
                            .p(px(14.0))
                            .bg(rgb(t.bg_sidebar))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .p(px(8.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.bg_code_card))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .text_size(px(11.5))
                                    .text_color(rgb(t.text_primary))
                                    .child(modal.latex.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(t.text_muted))
                                            .child("mitex → typst::compile → tiny_skia → px.swap(0, 2) · 零锯齿"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .id("modal-copy-latex")
                                                    .h(px(26.0))
                                                    .px(px(10.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(5.0))
                                                    .border_1()
                                                    .border_color(rgb(t.border_subtle))
                                                    .bg(rgb(t.bg_elevated))
                                                    .text_size(px(11.0))
                                                    .text_color(rgb(t.text_primary))
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, _window, cx| {
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(
                                                                    copy_latex.clone(),
                                                                ),
                                                            );
                                                            this.show_toast("✓ 已复制 LaTeX 源码", false);
                                                            cx.notify();
                                                        },
                                                    ))
                                                    .child("复制 LaTeX"),
                                            )
                                            .child(
                                                div()
                                                    .id("modal-edit-block")
                                                    .h(px(26.0))
                                                    .px(px(10.0))
                                                    .flex()
                                                    .items_center()
                                                    .rounded(px(5.0))
                                                    .bg(rgb(t.accent))
                                                    .text_size(px(11.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xFFFF_FFFF))
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _ev: &ClickEvent, window, cx| {
                                                            this.formula_modal = None;
                                                            this.activate_block(edit_ix, window, cx);
                                                        },
                                                    ))
                                                    .child("编辑源码"),
                                            ),
                                    ),
                            ),
                    ),
            )
    }

    pub(super) fn image_modal_overlay(&self, modal: &ImageModalState, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let copy_src = modal.raw_src.clone();
        let edit_ix = modal.block_ix;
        let title_label = if !modal.alt.trim().is_empty() {
            truncate(modal.alt.trim(), 40)
        } else {
            truncate(
                modal
                    .raw_src
                    .rsplit(['\\', '/'])
                    .next()
                    .unwrap_or(&modal.raw_src),
                40,
            )
        };

        let meta_info = if let Some(ref e) = modal.entry {
            format!(
                "{} · {}×{} · {} · {:.1}ms",
                e.format_label,
                e.orig_w,
                e.orig_h,
                image_engine::format_bytes(e.file_bytes),
                e.decode_ms
            )
        } else if modal.loading {
            "正在按原图高分辨率解码…".to_owned()
        } else {
            "加载失败".to_owned()
        };

        let stage_body: AnyElement = if let Some(ref e) = modal.entry {
            let (lw, lh) =
                image_engine::compute_logical_size(e.orig_w, e.orig_h, 880.0, 520.0, None);
            img(e.image.clone())
                .w(px(lw))
                .h(px(lh))
                .rounded(px(6.0))
                .into_any_element()
        } else if let Some(ref err) = modal.error {
            div()
                .p(px(12.0))
                .rounded(px(6.0))
                .bg(rgb(t.danger_bg))
                .text_size(px(12.0))
                .text_color(rgb(t.danger))
                .child(format!("图片加载失败: {err}"))
                .into_any_element()
        } else {
            div()
                .text_size(px(13.0))
                .text_color(rgb(t.accent_bar))
                .child("正在后台零拷贝解码高清原图…")
                .into_any_element()
        };

        div()
            .id("image-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.image_modal = None;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("image-modal-card")
                    .w(px(940.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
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
                                    .child(pill_badge("IMAGE LIGHTBOX · BGRA8", t.emerald, t.emerald_soft_bg))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(title_label),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(rgb(t.text_muted))
                                            .child(meta_info),
                                    ),
                            )
                            .child(
                                div()
                                    .id("img-modal-close")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.bg_elevated))
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.image_modal = None;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child("关闭 (Esc)"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .w_full()
                            .min_h(px(260.0))
                            .p(px(20.0))
                            .bg(rgb(t.bg_canvas))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(stage_body),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(
                        div()
                            .px(px(16.0))
                            .py(px(10.0))
                            .bg(rgb(t.bg_sidebar))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(truncate(&modal.raw_src, 96)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("img-modal-copy")
                                            .h(px(26.0))
                                            .px(px(10.0))
                                            .flex()
                                            .items_center()
                                            .rounded(px(5.0))
                                            .bg(rgb(t.bg_elevated))
                                            .border_1()
                                            .border_color(rgb(t.border_hairline))
                                            .text_size(px(11.0))
                                            .text_color(rgb(t.text_primary))
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(rgb(t.bg_hover)))
                                            .on_click(cx.listener(
                                                move |this, _ev: &ClickEvent, _window, cx| {
                                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                                        copy_src.clone(),
                                                    ));
                                                    this.show_toast("✓ 已复制图片路径", false);
                                                    cx.notify();
                                                },
                                            ))
                                            .child("复制路径"),
                                    )
                                    .child(
                                        div()
                                            .id("img-modal-edit")
                                            .h(px(26.0))
                                            .px(px(10.0))
                                            .flex()
                                            .items_center()
                                            .rounded(px(5.0))
                                            .bg(rgb(t.accent))
                                            .text_size(px(11.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0xFFFF_FFFF))
                                            .cursor_pointer()
                                            .on_click(cx.listener(
                                                move |this, _ev: &ClickEvent, window, cx| {
                                                    this.image_modal = None;
                                                    this.activate_block(edit_ix, window, cx);
                                                },
                                            ))
                                            .child("编辑源码"),
                                    ),
                            ),
                    ),
            )
    }

    pub(super) fn help_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let rows = [
            ("Alt + F / E / P / O / V / H", "快速展开一级菜单：文件 / 编辑 / 段落 / 格式 / 视图 / 帮助"),
            ("Ctrl + N / Shift+N", "新建空白文稿 / 新建独立桌面窗口"),
            ("Ctrl + O / Shift+O", "打开本地文件 / 打开工作区文件夹（左侧文件树）"),
            ("Ctrl + S / Shift+S", "原子保存（.tmp → sync_all → rename）/ 另存为"),
            ("Ctrl + P", "生成 A4 印刷级预览（离线 4x Typst 公式）并打印 / 另存 PDF"),
            ("Ctrl + /  或  Ctrl+Shift+D", "切换纯源码模式 / 左右分栏实时对照模式"),
            ("Ctrl + B / I / K / M", "行内加粗 / 斜体 / 插入超链接 / 行内数学公式"),
            ("Ctrl + V / 拖放图片", "直接粘贴系统截图、图片文件或 Data URI（自动落盘渲染）"),
            ("Ctrl + 1~4 / Ctrl + 0", "快速切换一级~四级标题与正文段落"),
            ("Ctrl + F / Ctrl + H", "打开全文搜索 / 查找并替换（全部支持撤销）"),
            ("单击任意位置 / 直接打字", "画布任意处点击即落光标输入，文末空白自动续行，无需先建区块"),
            ("Alt+↑/↓ / Alt+Shift+↑/↓", "行级上下移动当前行（边界无缝跨块）/ 向上或向下复制当前行"),
            ("Ctrl + D / L / J", "复制当前行 / 选中整行（连按扩展）/ 合并下一行"),
            ("Ctrl+Shift+Backspace", "删除当前行；无选区 Ctrl+C / X 可直接复制或剪切整行"),
            ("段首 Backspace / 双击 Enter", "段首退格无缝合并上段 / 标题与空行回车即刻渲染并进入新行"),
            ("双击公式 / 点 🔍 2x", "打开 2x Retina 高分屏 BGRA 放大灯箱"),
            ("Ctrl + Shift + E / L / B", "专注模式 / 明暗双主题 / 显隐快捷工具栏"),
        ];

        let mut body = div().p(px(16.0)).flex().flex_col().gap(px(7.0));
        for (k, v) in rows {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(rgb(t.bg_code_inline))
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(t.accent_bar))
                            .child(k),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(t.text_secondary))
                            .child(v),
                    ),
            );
        }

        div()
            .id("help-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(24.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.help_open = false;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("help-modal-card")
                    .w(px(540.0))
                    .max_w_full()
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    .child(
                        div()
                            .h(px(40.0))
                            .px(px(16.0))
                            .bg(rgb(t.bg_frame))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child("Velo-MD 快捷键与交互指南 (F1)"),
                            )
                            .child(
                                div()
                                    .id("help-close-btn")
                                    .w(px(24.0))
                                    .h(px(24.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .text_size(px(13.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(
                                        |this, _ev: &ClickEvent, window, cx| {
                                            this.help_open = false;
                                            this.focus_handle.focus(window, cx);
                                            cx.notify();
                                        },
                                    ))
                                    .child("✕"),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    .child(body),
            )
    }

    // ---------------------------------------------------------------- 安全软件更新（启动自动检测 + 防劫持通道 + 关于弹窗更新中心）

    pub(super) fn trigger_update_check(&mut self, manual: bool, cx: &mut Context<Self>) {
        if matches!(self.update_state, UpdateUiState::Downloading { .. }) {
            if manual {
                self.show_toast("正在下载已校验更新包，请等待完成或先取消", false);
                cx.notify();
            }
            return;
        }
        self.update_check_gen = self.update_check_gen.wrapping_add(1);
        let check_gen = self.update_check_gen;
        let mode = self.settings.update_channel;
        let mirror_pref = self.settings.update_mirror;

        if manual {
            self.update_state = UpdateUiState::Checking;
            cx.notify();
        }

        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if !manual {
                // 启动静默检测延迟 5s，避免用户在刚启动打开首个文件/文件夹时争抢 Windows DLL 加载锁与后台线程池。
                executor.timer(Duration::from_millis(5000)).await;
                let still_valid = this
                    .update(cx, |this, _cx| {
                        if this.update_check_gen != check_gen
                            || matches!(this.update_state, UpdateUiState::Downloading { .. })
                        {
                            return false;
                        }
                        if matches!(
                            this.update_state,
                            UpdateUiState::Idle | UpdateUiState::Error { .. }
                        ) {
                            this.update_state = UpdateUiState::Checking;
                        }
                        true
                    })
                    .unwrap_or(false);
                if !still_valid {
                    return;
                }
            }
            let res = executor
                .spawn(async move { updater::check_for_updates(mode, mirror_pref) })
                .await;

            this.update(cx, |this, cx| {
                if this.update_check_gen != check_gen {
                    return;
                }
                if matches!(this.update_state, UpdateUiState::Downloading { .. }) {
                    return;
                }
                match res {
                    Ok(UpdateCheckOutcome::UpToDate {
                        channel_label,
                        elapsed_ms,
                        switched_to_mirror,
                        ..
                    }) => {
                        this.update_state = UpdateUiState::UpToDate {
                            channel: channel_label,
                            elapsed_ms,
                            switched_mirror: switched_to_mirror,
                        };
                        this.update_banner_visible = false;
                    }
                    Ok(UpdateCheckOutcome::Available(info)) => {
                        let skipped = !manual
                            && !this.settings.skipped_update_version.is_empty()
                            && this.settings.skipped_update_version == info.version;
                        if !skipped && (!this.update_banner_dismissed || manual) {
                            this.update_banner_visible = !this.about_open;
                        }
                        this.update_state = UpdateUiState::Available(info);
                    }
                    Err(err) => {
                        if manual {
                            this.update_state = UpdateUiState::Error {
                                message: err.message,
                                is_security_alert: err.is_security_alert,
                            };
                        } else if err.is_security_alert {
                            this.update_state = UpdateUiState::Error {
                                message: err.message,
                                is_security_alert: true,
                            };
                            this.update_banner_visible = true;
                        } else {
                            // 启动离线或网络波动时保持静默，不弹窗打扰写作。
                            this.update_state = UpdateUiState::Idle;
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn start_update_download(&mut self, cx: &mut Context<Self>) {
        let info = match &self.update_state {
            UpdateUiState::Available(info) => info.clone(),
            UpdateUiState::ReadyToInstall { info, .. } => info.clone(),
            _ => return,
        };
        let mode = self.settings.update_channel;
        let mirror_pref = self.settings.update_mirror;
        let initial_channel = match mode {
            UpdateChannelMode::GithubDirect => "GitHub 官方直连",
            UpdateChannelMode::ChinaMirror => "中国大陆镜像加速",
            UpdateChannelMode::Auto => {
                if info.switched_to_mirror {
                    "中国大陆镜像加速（已自动切换）"
                } else {
                    "GitHub 官方直连（过慢自动切镜像）"
                }
            }
        };
        let total_hint = info.exact_size.unwrap_or(info.display_size);
        let progress = Arc::new(DownloadProgress::new(total_hint, initial_channel));
        self.update_state = UpdateUiState::Downloading {
            info: info.clone(),
            progress: progress.clone(),
        };
        self.update_banner_visible = false;
        cx.notify();

        let executor = cx.background_executor().clone();
        let poll_executor = executor.clone();
        let info_bg = info.clone();
        let progress_bg = progress.clone();

        cx.spawn(async move |this, cx| {
            let res = executor
                .spawn(async move {
                    updater::download_and_verify_update(&info_bg, mode, mirror_pref, progress_bg)
                })
                .await;

            this.update(cx, |this, cx| {
                match res {
                    Ok(done) => {
                        this.update_state = UpdateUiState::ReadyToInstall {
                            info: info.clone(),
                            saved_path: done.saved_path,
                            sha256_hex: done.sha256_hex,
                            channel: done.channel_label,
                            switched_mirror: done.switched_to_mirror,
                            can_self_replace: done.can_windows_self_replace,
                            used_delta: done.used_delta,
                            downloaded_bytes: done.downloaded_bytes,
                        };
                        let toast_msg = if done.used_delta {
                            this.tr(
                                "✓ 差分补丁重建并已通过 SHA-256 严格校验",
                                "✓ Delta patch reconstructed & verified via SHA-256",
                            )
                        } else {
                            this.tr(
                                "✓ 更新包已通过防劫持 SHA-256 严格校验",
                                "✓ Update package verified via SHA-256",
                            )
                        };
                        this.show_toast(toast_msg, false);
                    }
                    Err(err) => {
                        if err.message.contains("已取消") {
                            this.update_state = UpdateUiState::Available(info.clone());
                            this.show_toast("已取消更新下载", false);
                        } else {
                            this.update_state = UpdateUiState::Error {
                                message: err.message,
                                is_security_alert: err.is_security_alert,
                            };
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();

        // 轻量 150ms 进度刷新循环：下载结束或取消后自动退出。
        cx.spawn(async move |this, cx| {
            loop {
                poll_executor.timer(Duration::from_millis(150)).await;
                let keep = this
                    .update(cx, |this, cx| {
                        let active = matches!(this.update_state, UpdateUiState::Downloading { .. });
                        if active {
                            cx.notify();
                        }
                        active
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn cancel_update_download(&mut self, cx: &mut Context<Self>) {
        if let UpdateUiState::Downloading { progress, .. } = &self.update_state {
            progress.cancel_requested.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    pub(super) fn apply_downloaded_update(&mut self, cx: &mut Context<Self>) {
        let (saved_path, sha256_hex, can_self_replace) = match &self.update_state {
            UpdateUiState::ReadyToInstall {
                saved_path,
                sha256_hex,
                can_self_replace,
                ..
            } => (saved_path.clone(), sha256_hex.clone(), *can_self_replace),
            _ => return,
        };

        if can_self_replace {
            if self.has_unsaved_changes(cx) {
                self.show_toast("⚠ 当前文稿有未保存修改，请先按 Ctrl+S 保存后再重启更新", true);
                cx.notify();
                return;
            }
            match updater::apply_windows_self_update_and_spawn(&saved_path, &sha256_hex) {
                Ok(()) => {
                    self.allow_close_without_prompt = true;
                    cx.quit();
                }
                Err(err) => {
                    self.show_toast(err, true);
                    let _ = updater::reveal_downloaded_package(&saved_path);
                    cx.notify();
                }
            }
        } else {
            match updater::reveal_downloaded_package(&saved_path) {
                Ok(()) => self.show_toast("✓ 已打开已校验安装包所在目录", false),
                Err(err) => self.show_toast(format!("打开目录失败: {err}"), true),
            }
            cx.notify();
        }
    }

    /// 启动自动检测发现新版本（或触发安全劫持告警）时的顶部非阻塞提示条（欢迎页与编辑页共用）。
    pub(super) fn update_prompt_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.update_banner_visible {
            return None;
        }
        let t = self.theme();
        match &self.update_state {
            UpdateUiState::Available(info) => {
                let ver_text = format!("发现新版本 v{}", info.version);
                let detail_text = if info.switched_to_mirror {
                    format!(
                        "{} · GitHub 较慢已自动切换大陆镜像",
                        info.trust_proof.badge_text()
                    )
                } else {
                    format!(
                        "{} · 通道：{}",
                        info.trust_proof.badge_text(),
                        info.detected_channel
                    )
                };
                let skip_ver = info.version.clone();
                Some(
                    div()
                        .id("update-prompt-banner")
                        .min_h(px(36.0))
                        .w_full()
                        .px(px(14.0))
                        .py(px(5.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .bg(rgb(t.emerald_soft_bg))
                        .child(
                            div()
                                .px(px(7.0))
                                .py(px(2.0))
                                .rounded(px(999.0))
                                .bg(rgb(t.emerald))
                                .text_size(px(10.5))
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .child(ver_text),
                        )
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(t.text_primary))
                                .child(format!("🛡 {detail_text}")),
                        )
                        .child(div().flex_1())
                        .child(
                            div()
                                .id("update-banner-now")
                                .h(px(24.0))
                                .px(px(10.0))
                                .flex()
                                .items_center()
                                .rounded(px(5.0))
                                .bg(rgb(t.accent))
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.open_menu = None;
                                    this.help_open = false;
                                    this.settings_open = false;
                                    this.about_open = true;
                                    this.update_banner_visible = false;
                                    this.start_update_download(cx);
                                }))
                                .child("立即安全更新"),
                        )
                        .child(
                            div()
                                .id("update-banner-detail")
                                .h(px(24.0))
                                .px(px(9.0))
                                .flex()
                                .items_center()
                                .rounded(px(5.0))
                                .border_1()
                                .border_color(rgb(t.border_subtle))
                                .bg(rgb(t.bg_elevated))
                                .text_size(px(11.0))
                                .text_color(rgb(t.text_primary))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.open_menu = None;
                                    this.help_open = false;
                                    this.settings_open = false;
                                    this.about_open = true;
                                    this.update_banner_visible = false;
                                    cx.notify();
                                }))
                                .child("查看详情"),
                        )
                        .child(
                            div()
                                .id("update-banner-skip")
                                .h(px(24.0))
                                .px(px(8.0))
                                .flex()
                                .items_center()
                                .rounded(px(5.0))
                                .text_size(px(11.0))
                                .text_color(rgb(t.text_secondary))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                    this.settings.skipped_update_version = skip_ver.clone();
                                    let _ = this.settings.save();
                                    this.update_banner_visible = false;
                                    this.update_banner_dismissed = true;
                                    this.show_toast(
                                        format!("已忽略 v{} 的启动提醒（仍可在「关于」手动更新）", skip_ver),
                                        false,
                                    );
                                    cx.notify();
                                }))
                                .child("忽略此版"),
                        )
                        .child(
                            div()
                                .id("update-banner-close")
                                .w(px(22.0))
                                .h(px(22.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(4.0))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.update_banner_visible = false;
                                    this.update_banner_dismissed = true;
                                    cx.notify();
                                }))
                                .child(
                                    Icon::new(IconName::Close)
                                        .small()
                                        .text_color(rgb(t.text_secondary)),
                                ),
                        )
                        .into_any_element(),
                )
            }
            UpdateUiState::Error {
                message,
                is_security_alert: true,
            } => Some(
                div()
                    .id("update-security-banner")
                    .min_h(px(36.0))
                    .w_full()
                    .px(px(14.0))
                    .py(px(5.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .bg(rgb(t.danger_bg))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(t.danger))
                            .child(format!("⛔ 更新通道安全拦截：{message}")),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("update-sec-detail")
                            .h(px(24.0))
                            .px(px(9.0))
                            .flex()
                            .items_center()
                            .rounded(px(5.0))
                            .border_1()
                            .border_color(rgb(t.danger))
                            .text_size(px(11.0))
                            .text_color(rgb(t.danger))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.about_open = true;
                                this.update_banner_visible = false;
                                cx.notify();
                            }))
                            .child("打开关于处理"),
                    )
                    .child(
                        div()
                            .id("update-sec-close")
                            .w(px(22.0))
                            .h(px(22.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.update_banner_visible = false;
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::Close).small().text_color(rgb(t.danger))),
                    )
                    .into_any_element(),
            ),
            _ => None,
        }
    }

    pub(super) fn about_modal_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme();
        let auto_check = self.settings.auto_check_updates;
        let active_channel = self.settings.update_channel;
        let active_mirror = self.settings.update_mirror;
        let show_mirror_picker = matches!(
            active_channel,
            UpdateChannelMode::Auto | UpdateChannelMode::ChinaMirror
        );

        let channel_btn = |id_str: &'static str,
                           mode: UpdateChannelMode,
                           label: &'static str,
                           cx: &mut Context<Self>| {
            let selected = active_channel == mode;
            div()
                .id(id_str)
                .flex_1()
                .h(px(28.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(rgb(if selected {
                    t.accent
                } else {
                    t.border_hairline
                }))
                .bg(rgb(if selected {
                    t.accent_soft_bg
                } else {
                    t.bg_elevated
                }))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.0))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(rgb(if selected {
                    t.accent_bar
                } else {
                    t.text_secondary
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                    this.settings.update_channel = mode;
                    let _ = this.settings.save();
                    cx.notify();
                }))
                .child(label)
        };

        let mirror_btn = |id_str: &'static str,
                          mid: ChinaMirrorId,
                          label: &'static str,
                          cx: &mut Context<Self>| {
            let selected = active_mirror == mid;
            div()
                .id(id_str)
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(5.0))
                .border_1()
                .border_color(rgb(if selected {
                    t.emerald
                } else {
                    t.border_hairline
                }))
                .bg(rgb(if selected {
                    t.emerald_soft_bg
                } else {
                    t.bg_elevated
                }))
                .flex()
                .items_center()
                .text_size(px(10.5))
                .font_weight(if selected {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::NORMAL
                })
                .text_color(rgb(if selected {
                    t.emerald
                } else {
                    t.text_secondary
                }))
                .cursor_pointer()
                .hover(move |s| s.bg(rgb(t.bg_hover)))
                .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                    this.settings.update_mirror = mid;
                    let _ = this.settings.save();
                    cx.notify();
                }))
                .child(label)
        };

        let status_panel: AnyElement = match &self.update_state {
            UpdateUiState::Idle => div()
                .w_full()
                .p(px(10.0))
                .rounded(px(7.0))
                .bg(rgb(t.bg_elevated))
                .border_1()
                .border_color(rgb(t.border_hairline))
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(t.text_secondary))
                        .child("🛡 防劫持严格校验已就绪：限定 HTTPS 预设白名单 · 官方源 / 双独立源 SHA-256 交叉核验 · 二进制文件头校验"),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("about-check-update-idle")
                                .h(px(28.0))
                                .px(px(14.0))
                                .rounded(px(6.0))
                                .bg(rgb(t.accent))
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .text_size(px(11.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xFFFF_FFFF))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    this.trigger_update_check(true, cx);
                                }))
                                .child(
                                    Icon::new(IconName::RotateCw)
                                        .small()
                                        .text_color(rgb(0xFFFF_FFFF)),
                                )
                                .child("立即检查更新"),
                        )
                        .child(
                            div()
                                .id("about-open-releases-idle")
                                .h(px(28.0))
                                .px(px(10.0))
                                .rounded(px(6.0))
                                .border_1()
                                .border_color(rgb(t.border_subtle))
                                .bg(rgb(t.bg_canvas))
                                .flex()
                                .items_center()
                                .gap(px(4.0))
                                .text_size(px(11.0))
                                .text_color(rgb(t.text_secondary))
                                .cursor_pointer()
                                .hover(move |s| s.bg(rgb(t.bg_hover)))
                                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                    if let Err(err) = updater::open_official_release_page(None) {
                                        this.show_toast(format!("打开浏览器失败: {err}"), true);
                                        cx.notify();
                                    }
                                }))
                                .child(
                                    Icon::new(IconName::ExternalLink)
                                        .small()
                                        .text_color(rgb(t.text_secondary)),
                                )
                                .child("官方发布页"),
                        ),
                )
                .into_any_element(),

            UpdateUiState::Checking => {
                let checking_msg = match active_channel {
                    UpdateChannelMode::Auto => {
                        "⏳ 正在探测 GitHub 官方通道（超过 2.5s 将自动切换中国大陆镜像并交叉核验 SHA-256）…"
                    }
                    UpdateChannelMode::GithubDirect => {
                        "⏳ 正在通过 GitHub 官方 TLS 通道检测最新版本…"
                    }
                    UpdateChannelMode::ChinaMirror => {
                        "⏳ 正在通过中国大陆加速镜像检测更新并执行防劫持 SHA-256 交叉核验…"
                    }
                };
                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.accent_soft_bg))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        Icon::new(IconName::RotateCw)
                            .small()
                            .text_color(rgb(t.accent_bar)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(11.5))
                            .text_color(rgb(t.text_primary))
                            .child(checking_msg),
                    )
                    .into_any_element()
            }

            UpdateUiState::UpToDate {
                channel,
                elapsed_ms,
                switched_mirror,
            } => {
                let channel_note = if *switched_mirror {
                    format!("通道：{channel}（{elapsed_ms} ms · GitHub 较慢已自动切镜像）")
                } else {
                    format!("通道：{channel}（{elapsed_ms} ms）")
                };
                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.emerald_soft_bg))
                    .border_1()
                    .border_color(rgb(t.emerald))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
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
                                    .gap(px(6.0))
                                    .child(
                                        Icon::new(IconName::CircleCheck)
                                            .small()
                                            .text_color(rgb(t.emerald)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(t.emerald))
                                            .child(format!(
                                                "当前已是最新版本 (v{})",
                                                updater::CURRENT_VERSION
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("about-recheck-uptodate")
                                    .h(px(24.0))
                                    .px(px(9.0))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_primary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("重新检查"),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(channel_note),
                    )
                    .into_any_element()
            }

            UpdateUiState::Available(info) => {
                let sha_full = info.expected_sha256.clone();
                let sha_short = if sha_full.len() >= 24 {
                    format!("{}…{}", &sha_full[..12], &sha_full[sha_full.len() - 10..])
                } else {
                    sha_full.clone()
                };
                let size_str = if let Some(ref d) = info.delta_patch {
                    format!(
                        "{}（⚡ 差分补丁 {}）",
                        if info.display_size > 0 {
                            updater::format_human_bytes(info.display_size)
                        } else {
                            "全量包".to_owned()
                        },
                        updater::format_human_bytes(d.delta_size)
                    )
                } else if info.display_size > 0 {
                    updater::format_human_bytes(info.display_size)
                } else {
                    "校验时确认".to_owned()
                };
                let tag_open = info.tag.clone();
                let meta_line = if info.published_at.is_empty() {
                    format!("安装包：{} ({size_str})", info.asset_name)
                } else {
                    format!(
                        "安装包：{} ({size_str}) · 发布日期 {}",
                        info.asset_name, info.published_at
                    )
                };
                let channel_line = if info.switched_to_mirror {
                    format!(
                        "🛡 {} · 通道：{}（GitHub 较慢已自动切换）",
                        info.trust_proof.badge_text(),
                        info.detected_channel
                    )
                } else {
                    format!(
                        "🛡 {} · 通道：{} ({} ms)",
                        info.trust_proof.badge_text(),
                        info.detected_channel,
                        info.elapsed_ms
                    )
                };

                let mut box_el = div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.accent_soft_bg))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(format!("发现新版本 Velo-MD {}", info.tag)),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.emerald_soft_bg))
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.emerald))
                                    .child(if info.ed25519_verified {
                                        "Ed25519 + SHA-256"
                                    } else {
                                        "SHA-256 已锁定"
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.emerald))
                            .child(channel_line),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_secondary))
                            .child(meta_line),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(rgb(t.bg_canvas))
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_muted))
                                    .child(format!("SHA-256: {sha_short}")),
                            )
                            .child(
                                div()
                                    .id("about-copy-sha256")
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.accent_bar))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            sha_full.clone(),
                                        ));
                                        this.show_toast("✓ 已复制完整 64 位 SHA-256 校验指纹", false);
                                        cx.notify();
                                    }))
                                    .child("复制指纹"),
                            ),
                    );

                if !info.notes_preview.is_empty() {
                    box_el = box_el.child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(format!("更新摘要：{}", info.notes_preview)),
                    );
                }

                box_el
                    .child(
                        div()
                            .mt(px(2.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("about-start-download")
                                    .h(px(28.0))
                                    .px(px(14.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.accent))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.start_update_download(cx);
                                    }))
                                    .child("安全下载并校验更新"),
                            )
                            .child(
                                div()
                                    .id("about-open-tag-release")
                                    .h(px(28.0))
                                    .px(px(10.0))
                                    .rounded(px(6.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .gap(px(4.0))
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_primary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                        if let Err(err) =
                                            updater::open_official_release_page(Some(&tag_open))
                                        {
                                            this.show_toast(format!("打开浏览器失败: {err}"), true);
                                            cx.notify();
                                        }
                                    }))
                                    .child(
                                        Icon::new(IconName::ExternalLink)
                                            .small()
                                            .text_color(rgb(t.text_secondary)),
                                    )
                                    .child("官方发布页"),
                            )
                            .child(
                                div()
                                    .id("about-recheck-avail")
                                    .h(px(28.0))
                                    .px(px(8.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("刷新"),
                            ),
                    )
                    .into_any_element()
            }

            UpdateUiState::Downloading { info, progress } => {
                let done = progress.downloaded_bytes.load(Ordering::Relaxed);
                let total = progress.total_bytes.load(Ordering::Relaxed);
                let speed = progress.speed_bps.load(Ordering::Relaxed);
                let switched = progress.switched_to_mirror.load(Ordering::Relaxed);
                let channel_now = progress.channel();
                let ratio = if total > 0 {
                    (done as f64 / total as f64).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let pct = (ratio * 100.0).round() as u32;
                let track_w = 436.0f32;
                let fill_w = if total > 0 {
                    (track_w * ratio).max(if done > 0 { 6.0 } else { 0.0 })
                } else if done > 0 {
                    88.0
                } else {
                    18.0
                };
                let stats_text = if total > 0 {
                    format!(
                        "{pct}% · {} / {} · {}/s",
                        updater::format_human_bytes(done),
                        updater::format_human_bytes(total),
                        updater::format_human_bytes(speed)
                    )
                } else {
                    format!(
                        "已下载 {} · {}/s",
                        updater::format_human_bytes(done),
                        updater::format_human_bytes(speed)
                    )
                };
                let channel_desc = if switched {
                    format!("⚡ GitHub 过慢已自动切换：{channel_now}（锁定官方 SHA-256 校验）")
                } else {
                    format!("当前下载通道：{channel_now}（实时监控速率与 SHA-256 流式校验）")
                };

                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.accent_soft_bg))
                    .border_1()
                    .border_color(rgb(t.accent))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child(format!("正在安全下载 {}", info.asset_name)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.accent_bar))
                                    .child(stats_text),
                            ),
                    )
                    .child(
                        div()
                            .w(px(track_w))
                            .max_w_full()
                            .h(px(7.0))
                            .rounded(px(999.0))
                            .bg(rgb(t.bg_canvas))
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(px(fill_w))
                                    .rounded(px(999.0))
                                    .bg(rgb(t.accent)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_secondary))
                                    .child(channel_desc),
                            )
                            .child(
                                div()
                                    .id("about-cancel-download")
                                    .h(px(24.0))
                                    .px(px(9.0))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.danger))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.cancel_update_download(cx);
                                    }))
                                    .child("取消"),
                            ),
                    )
                    .into_any_element()
            }

            UpdateUiState::ReadyToInstall {
                info,
                saved_path,
                sha256_hex,
                channel,
                switched_mirror,
                can_self_replace,
                used_delta,
                downloaded_bytes,
            } => {
                let sha_short = if sha256_hex.len() >= 24 {
                    format!(
                        "{}…{}",
                        &sha256_hex[..12],
                        &sha256_hex[sha256_hex.len() - 10..]
                    )
                } else {
                    sha256_hex.clone()
                };
                let saved_display = saved_path.display().to_string();
                let path_for_reveal = saved_path.clone();
                let linux_cmd = updater::linux_install_command_hint(saved_path);
                let delta_tag = if *used_delta {
                    format!(" · ⚡ 差分下载 {}", updater::format_human_bytes(*downloaded_bytes))
                } else {
                    String::new()
                };
                let channel_info = if *switched_mirror {
                    format!("下载通道：{channel}（自动加速）{delta_tag} · 二进制头与 SHA-256 全量一致")
                } else {
                    format!("下载通道：{channel}{delta_tag} · 二进制头与 SHA-256 全量一致")
                };

                let mut actions = div().mt(px(2.0)).flex().flex_row().items_center().gap(px(8.0));
                if *can_self_replace {
                    actions = actions.child(
                        div()
                            .id("about-apply-self-update")
                            .h(px(28.0))
                            .px(px(14.0))
                            .rounded(px(6.0))
                            .bg(rgb(t.emerald))
                            .flex()
                            .items_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xFFFF_FFFF))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.apply_downloaded_update(cx);
                            }))
                            .child("立即替换并重启完成更新"),
                    );
                }
                actions = actions.child(
                    div()
                        .id("about-reveal-package")
                        .h(px(28.0))
                        .px(px(11.0))
                        .rounded(px(6.0))
                        .bg(rgb(if *can_self_replace {
                            t.bg_elevated
                        } else {
                            t.emerald
                        }))
                        .border_1()
                        .border_color(rgb(if *can_self_replace {
                            t.border_subtle
                        } else {
                            t.emerald
                        }))
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .text_size(px(11.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if *can_self_replace {
                            t.text_primary
                        } else {
                            0xFFFF_FFFF
                        }))
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                            match updater::reveal_downloaded_package(&path_for_reveal) {
                                Ok(()) => this.show_toast("✓ 已定位已校验安装包", false),
                                Err(err) => this.show_toast(format!("打开目录失败: {err}"), true),
                            }
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::FolderOpen)
                                .small()
                                .text_color(rgb(if *can_self_replace {
                                    t.text_secondary
                                } else {
                                    0xFFFF_FFFF
                                })),
                        )
                        .child("打开安装包目录"),
                );

                #[cfg(target_os = "linux")]
                {
                    actions = actions.child(
                        div()
                            .id("about-copy-linux-cmd")
                            .h(px(28.0))
                            .px(px(10.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(rgb(t.border_subtle))
                            .bg(rgb(t.bg_elevated))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_primary))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(linux_cmd.clone()));
                                this.show_toast("✓ 已复制终端安装命令", false);
                                cx.notify();
                            }))
                            .child(Icon::new(IconName::Copy).small().text_color(rgb(t.text_secondary)))
                            .child("复制安装命令"),
                    );
                }
                #[cfg(not(target_os = "linux"))]
                let _ = linux_cmd;

                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(t.emerald_soft_bg))
                    .border_1()
                    .border_color(rgb(t.emerald))
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Icon::new(IconName::CircleCheck)
                                    .small()
                                    .text_color(rgb(t.emerald)),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.emerald))
                                    .child(format!(
                                        "Velo-MD {} 下载完成并通过严格 SHA-256 校验！",
                                        info.tag
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(channel_info),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_secondary))
                            .child(format!("核验指纹：{sha_short} (100% 匹配)")),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_muted))
                            .child(format!("保存路径：{}", truncate(&saved_display, 58))),
                    )
                    .child(actions)
                    .into_any_element()
            }

            UpdateUiState::Error {
                message,
                is_security_alert,
            } => {
                let bg_c = if *is_security_alert {
                    t.danger_bg
                } else {
                    t.amber_soft_bg
                };
                let accent_c = if *is_security_alert {
                    t.danger
                } else {
                    t.amber
                };
                let title_str = if *is_security_alert {
                    "⛔ 防劫持安全校验拦截"
                } else {
                    "⚠ 检查或下载更新未完成"
                };
                div()
                    .w_full()
                    .p(px(10.0))
                    .rounded(px(7.0))
                    .bg(rgb(bg_c))
                    .border_1()
                    .border_color(rgb(accent_c))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                Icon::new(IconName::CircleAlert)
                                    .small()
                                    .text_color(rgb(accent_c)),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(accent_c))
                                    .child(title_str),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(t.text_primary))
                            .child(message.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("about-retry-update")
                                    .h(px(26.0))
                                    .px(px(12.0))
                                    .rounded(px(5.0))
                                    .bg(rgb(t.accent))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("重新检测"),
                            )
                            .child(
                                div()
                                    .id("about-switch-github-retry")
                                    .h(px(26.0))
                                    .px(px(10.0))
                                    .rounded(px(5.0))
                                    .border_1()
                                    .border_color(rgb(t.border_subtle))
                                    .bg(rgb(t.bg_elevated))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_primary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        this.settings.update_channel =
                                            UpdateChannelMode::GithubDirect;
                                        let _ = this.settings.save();
                                        this.trigger_update_check(true, cx);
                                    }))
                                    .child("改用 GitHub 官方直连重试"),
                            )
                            .child(
                                div()
                                    .id("about-open-rel-err")
                                    .h(px(26.0))
                                    .px(px(9.0))
                                    .rounded(px(5.0))
                                    .flex()
                                    .items_center()
                                    .text_size(px(11.0))
                                    .text_color(rgb(t.text_secondary))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                        if let Err(err) = updater::open_official_release_page(None) {
                                            this.show_toast(format!("打开浏览器失败: {err}"), true);
                                            cx.notify();
                                        }
                                    }))
                                    .child("官方发布页"),
                            ),
                    )
                    .into_any_element()
            }
        };

        let mut update_card = div()
            .mt(px(4.0))
            .w_full()
            .p(px(12.0))
            .rounded(px(8.0))
            .bg(rgb(t.bg_canvas))
            .border_1()
            .border_color(rgb(t.border_hairline))
            .flex()
            .flex_col()
            .gap(px(9.0))
            // 标题行 + 启动自动检测开关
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
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(t.text_primary))
                                    .child("软件更新与通道安全校验"),
                            )
                            .child(
                                div()
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .rounded(px(4.0))
                                    .bg(rgb(t.emerald_soft_bg))
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.emerald))
                                    .child("防劫持校验"),
                            ),
                    )
                    .child(
                        div()
                            .id("about-auto-check-toggle")
                            .h(px(24.0))
                            .px(px(9.0))
                            .rounded(px(999.0))
                            .border_1()
                            .border_color(rgb(if auto_check {
                                t.emerald
                            } else {
                                t.border_subtle
                            }))
                            .bg(rgb(if auto_check {
                                t.emerald_soft_bg
                            } else {
                                t.bg_elevated
                            }))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .text_size(px(10.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(if auto_check {
                                t.emerald
                            } else {
                                t.text_muted
                            }))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.settings.auto_check_updates =
                                    !this.settings.auto_check_updates;
                                let _ = this.settings.save();
                                cx.notify();
                            }))
                            .child(if auto_check {
                                "● 启动自动检测：开"
                            } else {
                                "○ 启动自动检测：关"
                            }),
                    ),
            )
            // 更新通道选择（预设 GitHub 官方 / 中国大陆镜像 / 智能自动切镜像）
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(t.text_secondary))
                                    .child("更新通道（预设白名单）"),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(t.text_muted))
                                    .child(match active_channel {
                                        UpdateChannelMode::Auto => {
                                            "优先 GitHub，过慢（>2.5s 或 <128KB/s）自动切大陆镜像"
                                        }
                                        UpdateChannelMode::GithubDirect => {
                                            "仅直连 GitHub 官方 HTTPS 通道"
                                        }
                                        UpdateChannelMode::ChinaMirror => {
                                            "直走大陆加速镜像 + 强制官方/双源 SHA-256 核验"
                                        }
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(channel_btn(
                                "about-chan-auto",
                                UpdateChannelMode::Auto,
                                "⚡ 智能自动 (推荐)",
                                cx,
                            ))
                            .child(channel_btn(
                                "about-chan-github",
                                UpdateChannelMode::GithubDirect,
                                "GitHub 官方",
                                cx,
                            ))
                            .child(channel_btn(
                                "about-chan-cn",
                                UpdateChannelMode::ChinaMirror,
                                "中国大陆镜像加速",
                                cx,
                            )),
                    ),
            );

        if show_mirror_picker {
            update_card = update_card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(t.text_muted))
                            .child("中国大陆镜像节点预设（仅允许官方仓库 + 硬编码 HTTPS 节点）："),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(5.0))
                            .child(mirror_btn(
                                "about-mirror-auto",
                                ChinaMirrorId::AutoFastest,
                                "自动优选",
                                cx,
                            ))
                            .child(mirror_btn(
                                "about-mirror-edgeone",
                                ChinaMirrorId::EdgeOne,
                                "EdgeOne 专线",
                                cx,
                            ))
                            .child(mirror_btn(
                                "about-mirror-ghfast",
                                ChinaMirrorId::GhFast,
                                "GHFast 独立源",
                                cx,
                            ))
                            .child(mirror_btn(
                                "about-mirror-ghproxy",
                                ChinaMirrorId::GhProxy,
                                "GH-Proxy 主干",
                                cx,
                            )),
                    ),
            );
        }

        update_card = update_card.child(status_panel);

        div()
            .id("about-modal-backdrop")
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(rgba(t.backdrop_rgba))
            .flex()
            .items_center()
            .justify_center()
            .p(px(20.0))
            .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                this.about_open = false;
                this.focus_handle.focus(window, cx);
                cx.notify();
            }))
            .child(
                div()
                    .id("about-modal-card")
                    .w(px(520.0))
                    .max_w_full()
                    .max_h(px(680.0))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(rgb(t.border_subtle))
                    .bg(rgb(t.bg_elevated))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                    }))
                    // 顶部品牌抬头
                    .child(
                        div()
                            .px(px(20.0))
                            .pt(px(16.0))
                            .pb(px(12.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(12.0))
                            .child(
                                img(self.app_icon.clone())
                                    .w(px(48.0))
                                    .h(px(48.0))
                                    .rounded(px(11.0)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(17.5))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(t.text_primary))
                                            .child(concat!("Velo-MD v", env!("CARGO_PKG_VERSION"))),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .text_color(rgb(t.text_secondary))
                                            .child("高性能桌面Markdown编辑器"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("about-top-close")
                                    .w(px(26.0))
                                    .h(px(26.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(t.bg_hover)))
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.about_open = false;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child(
                                        Icon::new(IconName::Close)
                                            .small()
                                            .text_color(rgb(t.text_secondary)),
                                    ),
                            ),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 可滚动主体（规格卡片 + 软件更新与安全校验中心）
                    .child(
                        div()
                            .id("about-modal-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .px(px(20.0))
                            .py(px(14.0))
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .w_full()
                                    .p(px(11.0))
                                    .rounded(px(8.0))
                                    .bg(rgb(t.bg_canvas))
                                    .border_1()
                                    .border_color(rgb(t.border_hairline))
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.5))
                                    .child(spec_kv(
                                        "UI 引擎",
                                        "Rust + GPUI (DX11 / Metal / Vulkan)".to_owned(),
                                        t.text_primary,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "文本底座",
                                        "memmap2 + Ropey + 4096B SIMD".to_owned(),
                                        t.emerald,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "公式管线",
                                        "MiTeX + Typst 0.13 + BGRA8 2x".to_owned(),
                                        t.accent_bar,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "平台支持",
                                        "Win10+ · macOS 12.3+ · Linux x64/ARM64".to_owned(),
                                        t.text_secondary,
                                        t,
                                    ))
                                    .child(spec_kv(
                                        "开源协议",
                                        "Apache-2.0".to_owned(),
                                        t.text_secondary,
                                        t,
                                    )),
                            )
                            .child(update_card),
                    )
                    .child(div().h(px(1.0)).w_full().bg(rgb(t.border_hairline)))
                    // 底部操作栏
                    .child(
                        div()
                            .px(px(20.0))
                            .py(px(10.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(rgb(t.text_muted))
                                    .child("官方仓库：github.com/yijinglab/velo-md"),
                            )
                            .child(
                                div()
                                    .id("about-close-btn")
                                    .h(px(28.0))
                                    .px(px(18.0))
                                    .rounded(px(6.0))
                                    .bg(rgb(t.accent))
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xFFFF_FFFF))
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _ev: &ClickEvent, window, cx| {
                                        this.about_open = false;
                                        this.focus_handle.focus(window, cx);
                                        cx.notify();
                                    }))
                                    .child("确定"),
                            ),
                    ),
            )
    }

}
