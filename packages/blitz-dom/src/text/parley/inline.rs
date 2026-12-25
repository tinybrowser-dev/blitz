use blitz_traits::node_id::NodeId;
use parley::ContentWidths;

use super::TextBrush;
use crate::node::Node;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineLayoutBoxKind {
    Inline,
    Floated,
    Absolute,
}

#[derive(Clone, Copy)]
pub(crate) struct InlineLayoutBox {
    pub node_id: NodeId,
    pub text_index: usize,
    pub kind: InlineLayoutBoxKind,
}

/// Where an inline box with no content sits in the text. It generates a box with no advance
/// (<https://drafts.csswg.org/css-inline-3/#invisible-line-boxes>), which Parley has no item for.
#[derive(Clone, Copy)]
pub(crate) struct EmptyInline {
    pub node_id: NodeId,
    pub text_index: usize,
    /// Whether collapsible white space before the box was still undecided at `text_index`. If
    /// it is kept, the box comes after it.
    pub follows_pending_space: bool,
    /// Whether the box has white space of its own that collapsed into that pending space. It
    /// then ends the line that space ends, rather than starting the next one
    /// (<https://drafts.csswg.org/css-text-3/#white-space-phase-1>).
    pub holds_collapsed_space: bool,
}

/// An inline box with `position: relative`.
#[derive(Clone, Copy)]
pub(crate) struct RelativeInline {
    pub node_id: NodeId,
    /// How far the content of the box is moved from where the lines place it, including by the
    /// relatively positioned inline boxes around it, in CSS px in the axes of the lines
    /// (<https://drafts.csswg.org/css-position-3/#relpos-insets>). Set by each
    /// `RunMode::PerformLayout` run of inline layout.
    pub offset: taffy::Point<f32>,
}

#[derive(Clone, Default)]
pub struct TextLayout {
    pub text: String,
    pub content_widths: Option<ContentWidths>,
    pub layout: parley::layout::Layout<TextBrush>,
    pub(crate) boxes: Vec<InlineLayoutBox>,
    pub(crate) empty_inlines: Vec<EmptyInline>,
    /// In document order, so that a box comes after the ones around it.
    pub(crate) relative_inlines: Vec<RelativeInline>,
    /// Block-axis offset (in CSS px) of the line boxes from the top of the container's content
    /// box, as applied by `align-content`.
    pub block_offset: f32,
    /// The out-of-flow positions for which some inline span with an inline box below it is a
    /// containing block (as `SPAN_*_CB` flags). The inline root claims those boxes in its place.
    /// Set by each `RunMode::PerformLayout` run of inline layout.
    pub span_cb_flags: stylo_taffy::StyleFlags,
    /// Offset (in physical CSS px) of the unrounded content box origin from the rounded one in
    /// `final_layout`. Paint draws text from the unrounded origin so that it keeps its sub-pixel
    /// position while box edges stay snapped. Set by the layout rounding pass.
    pub content_box_subpixel_offset: taffy::Point<f32>,
    /// Maps DOM offsets in the formatting context to byte offsets in `text`.
    pub offset_map: TextOffsetMap,
    /// The width of a drop-down box's widest label, in device pixels.
    pub(crate) labels_width: Option<f32>,
}

impl TextLayout {
    pub fn new() -> Self {
        Default::default()
    }

    pub fn content_widths(&mut self) -> ContentWidths {
        *self
            .content_widths
            .get_or_insert_with(|| self.layout.calculate_content_widths())
    }

    /// Whether `byte_index` of `text` is the U+FFFC character that stands in for an in-flow
    /// inline box.
    pub fn is_inline_box_char(&self, byte_index: usize) -> bool {
        self.text
            .get(byte_index..)
            .is_some_and(|rest| rest.starts_with(INLINE_BOX_CHAR))
            && self
                .boxes
                .iter()
                .any(|b| b.text_index == byte_index && b.kind == InlineLayoutBoxKind::Inline)
    }

    /// The byte index in `text` of the U+FFFC character that stands in for `node_id`, if it is
    /// an in-flow inline box of this layout.
    pub fn inline_box_char_index(&self, node_id: NodeId) -> Option<usize> {
        self.boxes
            .iter()
            .find(|b| b.node_id == node_id && b.kind == InlineLayoutBoxKind::Inline)
            .map(|b| b.text_index)
    }

    /// The position of the first box with no content that `matches`, relative to the line
    /// boxes: its inline coordinate, and the block extent of its line. A line with nothing
    /// else on it has no height
    /// (<https://drafts.csswg.org/css-inline-3/#invisible-line-boxes>).
    pub(crate) fn empty_inline_position(
        &self,
        matches: impl Fn(NodeId) -> bool,
    ) -> Option<(f32, f32, f32)> {
        let empty = self
            .empty_inlines
            .iter()
            .find(|empty| matches(empty.node_id))?;
        let kept_space = self
            .text
            .get(empty.text_index..)
            .filter(|_| empty.follows_pending_space)
            .and_then(|rest| rest.chars().next())
            .filter(|c| matches!(c, ' ' | '\u{3000}'))
            .map_or(0, char::len_utf8);
        let before = self.layout.primary_caret(empty.text_index);
        let after = self.layout.primary_caret(empty.text_index + kept_space);
        let (Some(before), Some(after)) = (before, after) else {
            return Some((0.0, 0.0, 0.0));
        };
        let wraps_after_space = before.0.text_range().start != after.0.text_range().start;
        let (line, x) = if empty.holds_collapsed_space && wraps_after_space {
            before
        } else {
            after
        };
        let metrics = line.metrics();
        let bottom = if self.text.is_empty() {
            metrics.block_min_coord
        } else {
            metrics.block_max_coord
        };
        Some((x, metrics.block_min_coord, bottom))
    }

    /// Where the line text `line` ends without the collapsible spaces that hang at its end,
    /// which CSS removes there.
    /// <https://drafts.csswg.org/css-text-3/#white-space-phase-2>
    pub fn end_without_hanging_spaces(&self, line: std::ops::Range<usize>) -> usize {
        let mut end = line.end;
        while end > line.start
            && self.text.as_bytes()[end - 1] == b' '
            && self.offset_map.is_collapsible_space(end - 1, ' ')
        {
            end -= 1;
        }
        end
    }

    /// How far relative positioning moves the content of `node`, an inline box of this layout,
    /// from where the lines place it, in CSS px in the axes of the lines.
    pub fn relative_offset(&self, node: &Node) -> taffy::Point<f32> {
        if self.relative_inlines.is_empty() {
            return taffy::Point::ZERO;
        }
        std::iter::successors(Some(node), |node| {
            node.flat_parent().map(|id| node.with(id))
        })
        .take_while(|node| !node.flags.is_inline_root())
        .find_map(|node| {
            self.relative_inlines
                .iter()
                .find(|inline| inline.node_id == node.id)
        })
        .map_or(taffy::Point::ZERO, |inline| inline.offset)
    }

    /// The byte index and node id of each box in document order.
    pub fn boxes_in_document_order(&self) -> impl Iterator<Item = (usize, NodeId)> + '_ {
        self.boxes.iter().map(|b| (b.text_index, b.node_id))
    }
}

pub use parley_web::{INLINE_BOX_CHAR, TextOffsetMap};

impl std::fmt::Debug for TextLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TextLayout")
    }
}
