//! Highlights an embedder paints over content, as a highlight pseudo-element such as
//! `::selection` does: <https://drafts.csswg.org/css-pseudo-4/#highlight-pseudos>

use std::collections::HashMap;
use std::ops::Range;

use blitz_traits::node_id::NodeId;
use style::color::AbsoluteColor;

use crate::BaseDocument;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HighlightColors {
    pub background: AbsoluteColor,
    /// `None` keeps the colour each run of text already has.
    pub color: Option<AbsoluteColor>,
}

#[derive(Clone, Debug, Default)]
pub struct Highlights {
    /// Byte ranges of an inline root's text.
    pub text: HashMap<NodeId, Vec<(Range<usize>, HighlightColors)>>,
    /// Replaced elements, painted over with a translucent colour.
    pub replaced: HashMap<NodeId, AbsoluteColor>,
    /// The text control whose own selection is painted.
    pub text_input: Option<(NodeId, HighlightColors)>,
}

impl BaseDocument {
    /// Replace Blitz's own selection painting with `highlights`, or restore it with `None`.
    /// Only painting reads them, so this asks for no restyle or layout.
    pub fn set_highlights(&mut self, highlights: Option<Highlights>) {
        self.highlights = highlights;
    }

    pub fn highlights(&self) -> Option<&Highlights> {
        self.highlights.as_ref()
    }

    /// Move the selection of the text control at `node_id` to match an embedder that keeps it
    /// elsewhere, without reporting a `selectionchange` back to it. Offsets are bytes of the value.
    pub fn sync_text_input_selection(&mut self, node_id: NodeId, anchor: usize, focus: usize) {
        let Some(text_input) = self
            .nodes
            .get_mut(node_id)
            .and_then(|node| node.element_data_mut())
            .and_then(|element| element.text_input_data_mut())
        else {
            return;
        };
        if text_input.editor.selection_anchor() == anchor
            && text_input.editor.selection_focus() == focus
        {
            return;
        }
        {
            let mut font_ctx = self.font_ctx.lock().unwrap();
            let mut driver = text_input
                .editor
                .driver(&mut font_ctx, &mut self.layout_ctx);
            driver.select_byte_range(anchor, focus);
            driver.refresh_layout();
        }
        self.clamp_text_input_scroll(node_id);
    }
}
