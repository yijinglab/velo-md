//! 虚拟列表纯文本渲染。
//!
//! Day 1 只验证「50 万块虚拟滚动」这一件事：固定行高 + 仅渲染视口内可见块。
//! 富文本（Day 3）与 Typst 公式（Day 4）在后续阶段接入。

use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::v_virtual_list;
use gpui_kit::*;

use crate::document::Document;

/// 单块行高（Day 1 纯文本固定行高；Day 3 起改为按内容测量）。
const ROW_HEIGHT: f32 = 22.0;

pub struct EditorView {
    doc: Arc<Document>,
    item_sizes: Rc<Vec<Size<Pixels>>>,
}

impl EditorView {
    pub fn new(doc: Arc<Document>) -> Self {
        // VirtualList 需要每个块的高度；Day 1 全部等高，50 万个 `Size<Pixels>` 约 4MB。
        let item_sizes = Rc::new(
            doc.blocks
                .iter()
                .map(|_| Size::new(px(0.0), px(ROW_HEIGHT)))
                .collect::<Vec<_>>(),
        );
        Self { doc, item_sizes }
    }
}

impl Render for EditorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity();
        let doc = self.doc.clone();
        let item_sizes = self.item_sizes.clone();

        div()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .child(v_virtual_list(
                entity,
                "velo-md-blocks",
                item_sizes,
                move |_this: &mut Self,
                      range: Range<usize>,
                      _window: &mut Window,
                      _cx: &mut Context<Self>| {
                    range
                        .map(|ix| {
                            div()
                                .h(px(ROW_HEIGHT))
                                .w_full()
                                .px(px(10.0))
                                .text_size(px(13.0))
                                .text_color(rgb(0xd6d6d6))
                                .child(doc.row_text(ix))
                                .into_any_element()
                        })
                        .collect::<Vec<_>>()
                },
            ))
    }
}
