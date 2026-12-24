// https://html.spec.whatwg.org/multipage/input.html#the-placeholder-attribute
// https://drafts.csswg.org/css-pseudo-4/#placeholder-pseudo

use markup5ever::local_name;
use parley_web::{InlineBuilder, InlineBuilderScratch};
use style::color::AbsoluteColor;
use style::computed_values::visibility::T as Visibility;
use style::selector_parser::PseudoElement;
use style_dom::ElementState;
use stylo_taffy::CopyStyleGetters;

use crate::text::parley::{TextBrush, stylo_to_parley};
use crate::{BaseDocument, NodeId};

/// The placeholder of a text control, laid out with its `::placeholder` style.
pub struct PlaceholderText {
    /// The shaped text, in device pixels
    pub layout: parley::Layout<TextBrush>,
    pub color: AbsoluteColor,
    pub opacity: f32,
}

impl BaseDocument {
    /// The placeholder to paint over a text control whose content box is `width` device pixels
    /// wide, or `None` when the control shows none. It is shown exactly while
    /// `:placeholder-shown` matches.
    pub fn placeholder_text(&self, node_id: NodeId, width: f32) -> Option<PlaceholderText> {
        let element = self.get_node(node_id)?.element_data()?;
        let input = element.text_input_data()?;
        if !element
            .element_state
            .contains(ElementState::PLACEHOLDER_SHOWN)
            || !input.editor.raw_text().is_empty()
        {
            return None;
        }
        let style = self.lazy_pseudo_style(node_id, PseudoElement::Placeholder)?;
        if style.clone_visibility() != Visibility::Visible {
            return None;
        }

        let value = element.attr(local_name!("placeholder"))?;
        let text = if input.is_multiline {
            value.replace("\r\n", "\n").replace('\r', "\n")
        } else {
            value.replace(['\r', '\n'], "")
        };

        let mut text_style = stylo_to_parley::style(node_id, &style);
        // A textarea's placeholder wraps as its `white-space` says; an input's stays on one line.
        if !input.is_multiline {
            text_style.white_space_collapse = parley::WhiteSpaceCollapse::Preserve;
            text_style.text_wrap_mode = parley::TextWrapMode::NoWrap;
        }

        let mut layout = parley::Layout::new();
        let mut layout_ctx = parley::LayoutContext::new();
        let mut font_ctx = self.font_ctx.lock().unwrap();
        let mut scratch = InlineBuilderScratch::default();
        let mut builder = InlineBuilder::new(
            layout_ctx.style_run_builder(&mut font_ctx, input.editor.scale(), true),
            &mut scratch,
            text_style,
            stylo_to_parley::case_transform(&style),
            String::new(),
        );
        builder.set_base_direction(stylo_to_parley::base_direction(
            style.clone_direction(),
            style.clone_unicode_bidi(),
        ));
        builder.push_text(node_id.as_u64(), &text);
        builder.build_into(&mut layout);
        layout.break_all_lines(Some(width));
        layout.set_alignment(
            stylo_to_parley::text_align(style.clone_text_align()),
            parley::AlignmentOptions::default(),
        );

        Some(PlaceholderText {
            layout,
            color: style.clone_color(),
            opacity: style.get_effects().opacity,
        })
    }
}
