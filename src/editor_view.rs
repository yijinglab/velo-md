//! 虚拟列表 + 块级无缝切换。
//!
//! Day 1 只做纯文本虚拟滚动；Day 2 增加 `active_block` 与多行输入框：
//! - 点击任意块 -> 切成 `Textarea` 并聚焦（原生承接中日韩 IME 候选框）；
//! - 按 `Esc` 或点击其他块 -> 用 `rope.byte_to_char` 做局部写回
//!   （见 `Document::replace_block`），写回后按需二次切分。

use std::ops::Range;
use std::rc::Rc;

use gpui_kit::base::v_virtual_list;
use gpui_kit::component::input::{Textarea, TextareaState};
use gpui_kit::*;

use crate::document::Document;

/// 普通块行高。
const ROW_HEIGHT: f32 = 22.0;
/// 激活块（输入框）行高。
const ACTIVE_ROW_HEIGHT: f32 = 76.0;

pub struct EditorView {
    doc: Document,
    item_sizes: Rc<Vec<Size<Pixels>>>,
    active_block: Option<usize>,
    input: Entity<TextareaState>,
}

impl EditorView {
    pub fn new(doc: Document, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder("编辑当前块，按 Esc 写回"));

        let mut view = Self {
            doc,
            item_sizes: Rc::new(Vec::new()),
            active_block: None,
            input,
        };
        view.rebuild_sizes();
        view
    }

    /// 重建每个块的行高：激活块更高，其余为单行高度。
    fn rebuild_sizes(&mut self) {
        let active = self.active_block;
        self.item_sizes = Rc::new(
            self.doc
                .blocks
                .iter()
                .enumerate()
                .map(|(i, _)| {
                    let height = if Some(i) == active {
                        ACTIVE_ROW_HEIGHT
                    } else {
                        ROW_HEIGHT
                    };
                    Size::new(px(0.0), px(height))
                })
                .collect(),
        );
    }

    fn activate_block(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_block == Some(ix) || ix >= self.doc.block_count() {
            return;
        }
        // 切换前先把上一个块写回。
        self.commit_active_block(cx);

        let text = self.doc.edit_text(ix);
        // 用 `&mut *window` 重借用：否则 `&mut Window` 会被闭包移走，
        // 后面的 `focus(window, cx)` 就没得用了。
        self.input
            .update(cx, |state, cx| state.set_value(text, &mut *window, cx));

        self.active_block = Some(ix);
        self.rebuild_sizes();
        // 先取出 owned 的 FocusHandle，避免 `read(cx)` 的临时借用
        // 与 `focus(window, cx)` 需要的 `&mut App` 打架。
        let handle = self.input.read(cx).focus_handle(cx);
        handle.focus(window, cx);
        cx.notify();
    }

    /// 把输入框内容写回当前激活块，保留该块原有的空行分隔符。
    fn commit_active_block(&mut self, cx: &mut Context<Self>) {
        let Some(ix) = self.active_block.take() else {
            return;
        };

        let value = self.input.read(cx).value().to_string();
        let raw = self.doc.block_text(ix);
        let body = raw.trim_end_matches(&['\n', '\r'][..]);
        let separator = &raw[body.len()..];
        let new_text = if separator.is_empty() {
            // 末尾块原本没有分隔符，补一个，避免与后文粘连。
            format!("{value}\n\n")
        } else {
            format!("{value}{separator}")
        };

        // 写回可能改变块数（超 4096B 二次切分），行高表需要重建。
        let _ = self.doc.replace_block(ix, &new_text);
        self.rebuild_sizes();
        cx.notify();
    }
}

impl Render for EditorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let item_sizes = self.item_sizes.clone();

        div()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .child(v_virtual_list(
                entity,
                "velo-md-blocks",
                item_sizes,
                move |this: &mut Self,
                      range: Range<usize>,
                      _window: &mut Window,
                      cx: &mut Context<Self>| {
                    range
                        .map(|ix| {
                            if this.active_block == Some(ix) {
                                div()
                                    .h(px(ACTIVE_ROW_HEIGHT))
                                    .w_full()
                                    .px(px(8.0))
                                    .child(
                                        Textarea::new(&this.input).h(px(ACTIVE_ROW_HEIGHT - 6.0)),
                                    )
                                    .on_key_down(
                                        cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                                            if ev.keystroke.key == "escape" {
                                                this.commit_active_block(cx);
                                            }
                                        }),
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .h(px(ROW_HEIGHT))
                                    .w_full()
                                    .px(px(10.0))
                                    .text_size(px(13.0))
                                    .text_color(rgb(0xd6d6d6))
                                    .child(this.doc.row_text(ix))
                                    .on_click(cx.listener(
                                        move |this, _ev: &ClickEvent, window, cx| {
                                            this.activate_block(ix, window, cx);
                                        },
                                    ))
                                    .into_any_element()
                            }
                        })
                        .collect::<Vec<_>>()
                },
            ))
    }
}
