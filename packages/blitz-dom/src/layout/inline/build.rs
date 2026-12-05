use blitz_traits::node_id::NodeId;
use markup5ever::local_name;
use parley::{
    FloatedBox, FontContext, InlineBox, LayoutContext, StyleRunBuilder, WhiteSpaceCollapse,
};
use style::{
    computed_values::position::T as PositionProperty,
    values::{
        computed::{Display, Float},
        specified::box_::{DisplayInside, DisplayOutside},
    },
};
use stylo_taffy::CopyStyleGetters;

use crate::{
    NodeData,
    layout::list::BULLET_FONT_FAMILY,
    layout::replaced::is_inline_box_element,
    node::{
        InlineLayoutBox, InlineLayoutBoxKind, ListItemLayout, ListItemLayoutPosition, Marker,
        TextBrush, TextLayout,
    },
    text::parley::stylo_to_parley,
};
use parley_web::{CaseTransform, TextTransformer, WhiteSpace, WhiteSpaceCollapser};

pub(crate) fn build_inline_layout_into(
    nodes: &crate::NodeTree,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    text_transformer: &mut TextTransformer,
    text_layout: &mut TextLayout,
    scale: f32,
    inline_context_root_node_id: NodeId,
) {
    // Get the inline context's root node's text styles
    let root_node = &nodes[inline_context_root_node_id];
    let root_node_style = root_node.primary_styles().or_else(|| {
        root_node
            .parent
            .and_then(|parent_id| nodes[parent_id].primary_styles())
    });

    let parley_style = root_node_style
        .as_ref()
        .map(|s| stylo_to_parley::style(inline_context_root_node_id, s))
        .unwrap_or_else(|| parley::TextStyle {
            white_space_collapse: WhiteSpaceCollapse::Collapse,
            ..Default::default()
        });

    // Create a parley style run builder
    let mut builder = layout_ctx.style_run_builder(font_ctx, scale, true);
    let root_style_index = builder.push_style(parley_style, None);
    let root_span = StyleSpan {
        index: root_style_index,
        parent: None,
    };
    if let Some(style) = root_node_style.as_deref() {
        builder.set_base_direction(stylo_to_parley::base_direction(
            style.clone_direction(),
            style.clone_unicode_bidi(),
        ));
    }

    let mut collapser = WhiteSpaceCollapser::with_text(std::mem::take(&mut text_layout.text));
    let root_white_space = white_space(root_node_style.as_deref().map(|style| &**style));

    let text_transform = root_node_style
        .as_deref()
        .map(|s| stylo_to_parley::case_transform(s))
        .unwrap_or(CaseTransform::NONE);

    // Render position-inside list items
    if let Some(ListItemLayout {
        marker,
        position: ListItemLayoutPosition::Inside,
        ..
    }) = root_node
        .element_data()
        .and_then(|el| el.list_item_data.as_deref())
    {
        match marker {
            // Bullet glyphs live in the bundled bullet font. The position-outside
            // path already asks for it; without the same span here a marker like
            // disclosure-closed (U+25B8) falls back to the element's own font and
            // renders as a missing glyph.
            Marker::Char(char) => {
                let marker_style_index = builder.push_modified_style(
                    root_style_index,
                    None,
                    [parley::StyleProperty::FontFamily(BULLET_FONT_FAMILY.into())],
                );
                collapser.push_generated(
                    &mut builder,
                    marker_style_index,
                    None,
                    inline_context_root_node_id,
                    &format!("{char} "),
                    root_white_space,
                );
            }
            Marker::String(str) => collapser.push_generated(
                &mut builder,
                root_style_index,
                None,
                inline_context_root_node_id,
                str,
                root_white_space,
            ),
        }
    };
    // The marker is a separate box, so words in the content don't continue from it.
    text_transformer.word_break(collapser.text().len());
    let boxes = &mut text_layout.boxes;
    boxes.clear();

    // https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
    // A select rendered as a drop-down box shows the label of its selected
    // option; a listbox option renders its label rather than raw DOM children.
    if let Some(text) = drop_down_select_shown_text(nodes, inline_context_root_node_id)
        .or_else(|| option_shown_text(nodes, inline_context_root_node_id))
    {
        if !text.is_empty() {
            let (transformed, _changes) = text_transformer.transform(
                &text,
                &text_transform,
                collapser.text(),
                collapser.has_pending_whitespace(),
            );
            collapser.push_generated(
                &mut builder,
                root_style_index,
                None,
                inline_context_root_node_id,
                transformed,
                root_white_space,
            );
        }
        let (text, offset_map) = collapser.finish();
        builder.build_into(&mut text_layout.layout, &text);
        text_layout.text = text;
        text_layout.offset_map = offset_map;
        return;
    }

    if let Some(before_id) = root_node.before() {
        build_inline_layout_recursive(
            &mut builder,
            boxes,
            &mut collapser,
            text_transformer,
            nodes,
            before_id,
            root_span,
            &text_transform,
            root_white_space,
        );
    }
    for child_id in root_node.flat_children().iter().copied() {
        build_inline_layout_recursive(
            &mut builder,
            boxes,
            &mut collapser,
            text_transformer,
            nodes,
            child_id,
            root_span,
            &text_transform,
            root_white_space,
        );
    }
    if let Some(after_id) = root_node.after() {
        build_inline_layout_recursive(
            &mut builder,
            boxes,
            &mut collapser,
            text_transformer,
            nodes,
            after_id,
            root_span,
            &text_transform,
            root_white_space,
        );
    }

    let (text, offset_map) = collapser.finish();
    builder.build_into(&mut text_layout.layout, &text);
    text_layout.text = text;
    text_layout.offset_map = offset_map;
    return;

    #[derive(Clone, Copy)]
    struct StyleSpan {
        index: u16,
        parent: Option<u16>,
    }

    #[allow(clippy::too_many_arguments)]
    fn build_inline_layout_recursive(
        builder: &mut StyleRunBuilder<TextBrush>,
        boxes: &mut Vec<InlineLayoutBox>,
        collapser: &mut WhiteSpaceCollapser<NodeId>,
        text_transformer: &mut TextTransformer,
        nodes: &crate::NodeTree,
        node_id: NodeId,
        parent_span: StyleSpan,
        parent_text_transform: &CaseTransform,
        parent_white_space: WhiteSpace,
    ) {
        let node = &nodes[node_id];

        let style = node.primary_styles();
        let style = style.as_ref();

        let text_transform = style
            .map(|s| stylo_to_parley::case_transform(s))
            .unwrap_or(CaseTransform::NONE);
        let white_space = style.map_or(parent_white_space, |s| white_space(Some(s)));

        match &node.data {
            NodeData::Element(element_data) | NodeData::AnonymousBlock(element_data) => {
                // if the input type is hidden, hide it
                if *element_data.name.local == *"input" {
                    if let Some("hidden") = element_data.attr(local_name!("type")) {
                        return;
                    }
                }

                let display = node.display_style().unwrap_or(Display::inline());
                let tag_name = &element_data.name.local;
                match (display.outside(), display.inside()) {
                    (DisplayOutside::None, DisplayInside::None) => {
                        // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                    }
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        let child_span = style.map_or(parent_span, |s| StyleSpan {
                            index: builder.push_modified_style(
                                parent_span.index,
                                parent_span.parent,
                                [
                                    parley::StyleProperty::WhiteSpaceCollapse(
                                        stylo_to_parley::white_space_collapse(
                                            s.clone_white_space_collapse(),
                                        ),
                                    ),
                                    parley::StyleProperty::TextWrapMode(
                                        stylo_to_parley::text_wrap_mode(s.clone_text_wrap_mode()),
                                    ),
                                    parley::StyleProperty::CollapsedSpace(
                                        stylo_to_parley::collapsed_space(s.clone_text_transform()),
                                    ),
                                ],
                            ),
                            parent: parent_span.parent,
                        });
                        if let Some(before_id) = node.before() {
                            build_inline_layout_recursive(
                                builder,
                                boxes,
                                collapser,
                                text_transformer,
                                nodes,
                                before_id,
                                child_span,
                                &text_transform,
                                white_space,
                            );
                        }
                        for child_id in node.flat_children().iter().copied() {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            build_inline_layout_recursive(
                                builder,
                                boxes,
                                collapser,
                                text_transformer,
                                nodes,
                                child_id,
                                child_span,
                                &text_transform,
                                white_space,
                            );
                        }
                        if let Some(after_id) = node.after() {
                            build_inline_layout_recursive(
                                builder,
                                boxes,
                                collapser,
                                text_transformer,
                                nodes,
                                after_id,
                                child_span,
                                &text_transform,
                                white_space,
                            );
                        }
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow)
                        if !is_inline_box_element(tag_name) =>
                    {
                        if *tag_name == local_name!("br") {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            // TODO: update span id for br spans
                            collapser.push_line_break(builder, parent_span.index, node_id);
                            text_transformer.word_break(collapser.text().len());
                        } else if node.before().is_some()
                            || !node.flat_children().is_empty()
                            || node.after().is_some()
                        {
                            // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                            let style = node
                                .primary_styles()
                                .map(|s| stylo_to_parley::style(node.id, &s))
                                .unwrap_or_else(|| parley::TextStyle {
                                    white_space_collapse: WhiteSpaceCollapse::Collapse,
                                    ..Default::default()
                                });

                            let style_index = builder.push_style(style, Some(parent_span.index));
                            let child_span = StyleSpan {
                                index: style_index,
                                parent: Some(parent_span.index),
                            };

                            if let Some(before_id) = node.before() {
                                build_inline_layout_recursive(
                                    builder,
                                    boxes,
                                    collapser,
                                    text_transformer,
                                    nodes,
                                    before_id,
                                    child_span,
                                    &text_transform,
                                    white_space,
                                );
                            }

                            for child_id in node.flat_children().iter().copied() {
                                build_inline_layout_recursive(
                                    builder,
                                    boxes,
                                    collapser,
                                    text_transformer,
                                    nodes,
                                    child_id,
                                    child_span,
                                    &text_transform,
                                    white_space,
                                );
                            }
                            if let Some(after_id) = node.after() {
                                build_inline_layout_recursive(
                                    builder,
                                    boxes,
                                    collapser,
                                    text_transformer,
                                    nodes,
                                    after_id,
                                    child_span,
                                    &text_transform,
                                    white_space,
                                );
                            }
                        }
                    }
                    (_, _) => {
                        let position = style
                            .map(|s| s.clone_position())
                            .unwrap_or(PositionProperty::Static);
                        let float = style.map(|s| s.clone_float()).unwrap_or(Float::None);
                        let (kind, text_index) = if position.is_absolutely_positioned() {
                            (
                                InlineLayoutBoxKind::Absolute,
                                collapser.push_out_of_flow_box(node_id),
                            )
                        } else if cfg!(feature = "floats") && float.is_floating() {
                            let text_index = collapser.push_out_of_flow_box(node_id);
                            builder.push_floated_box(FloatedBox {
                                id: node_id.as_u64(),
                                index: text_index,
                            });
                            (InlineLayoutBoxKind::Floated, text_index)
                        } else {
                            let text_index = collapser.push_inline_box(
                                builder,
                                parent_span.index,
                                node_id,
                                InlineBox {
                                    id: node_id.as_u64(),
                                    index: 0,
                                    width: 0.0,
                                    height: 0.0,
                                    baseline: None,
                                    vertical_align: style
                                        .map(|s| stylo_to_parley::vertical_align(s))
                                        .unwrap_or_default(),
                                },
                            );
                            text_transformer.word_break(collapser.text().len());
                            (InlineLayoutBoxKind::Inline, text_index)
                        };
                        boxes.push(InlineLayoutBox {
                            node_id,
                            text_index,
                            kind,
                        });
                    }
                };
            }
            NodeData::Text(data) => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
                // dbg!(&data.content);

                let (text, changes) = text_transformer.transform(
                    &data.content,
                    parent_text_transform,
                    collapser.text(),
                    collapser.has_pending_whitespace(),
                );
                collapser.push_text(
                    builder,
                    parent_span.index,
                    parent_span.parent,
                    node_id,
                    &data.content,
                    text,
                    changes,
                    parent_white_space,
                );
            }
            // A CDATA section renders as its character data, exactly like
            // text.
            NodeData::CDataSection { contents } => {
                let (text, changes) = text_transformer.transform(
                    contents,
                    parent_text_transform,
                    collapser.text(),
                    collapser.has_pending_whitespace(),
                );
                collapser.push_text(
                    builder,
                    parent_span.index,
                    parent_span.parent,
                    node_id,
                    contents,
                    text,
                    changes,
                    parent_white_space,
                );
            }
            NodeData::Comment { .. }
            | NodeData::Doctype { .. }
            | NodeData::ProcessingInstruction { .. }
            | NodeData::Fragment { .. }
            | NodeData::ShadowRoot { .. } => {
                // node.remove_damage(CONSTRUCT_DESCENDENT | CONSTRUCT_FC | CONSTRUCT_BOX);
            }
            NodeData::Document(_) => unreachable!(),
        }
    }
}

// https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
// A select without `multiple` and with a display size of one renders as a
// drop-down box whose shown text is the label of its selected option; an
// authored <selectedcontent> renders that text itself.
pub(crate) fn drop_down_select_shown_text(
    nodes: &crate::NodeTree,
    select_id: NodeId,
) -> Option<String> {
    let select = &nodes[select_id];
    let element = select.element_data()?;
    if element.name.local != local_name!("select") || element.has_attr(local_name!("multiple")) {
        return None;
    }
    // https://html.spec.whatwg.org/multipage/form-elements.html#dom-select-size
    let display_size = element
        .attr(local_name!("size"))
        .and_then(|size| size.trim().parse::<u32>().ok())
        .unwrap_or(1);
    if display_size > 1 {
        return None;
    }
    let mut stack: Vec<NodeId> = select.children.iter().rev().copied().collect();
    while let Some(current) = stack.pop() {
        let node = &nodes[current];
        if node
            .element_data()
            .is_some_and(|element| element.name.local == local_name!("selectedcontent"))
        {
            return None;
        }
        stack.extend(node.children.iter().rev().copied());
    }
    stack = select.children.iter().rev().copied().collect();
    while let Some(current) = stack.pop() {
        let node = &nodes[current];
        if !node
            .element_data()
            .is_some_and(|element| element.name.local == local_name!("option"))
        {
            stack.extend(node.children.iter().rev().copied());
            continue;
        }
        if node
            .element_data()
            .is_some_and(|element| element.selectedness())
        {
            return Some(option_label(node));
        }
    }
    Some(String::new())
}

// https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
pub(crate) fn option_shown_text(nodes: &crate::NodeTree, option_id: NodeId) -> Option<String> {
    let option = &nodes[option_id];
    let element = option.element_data()?;
    if element.name.local != local_name!("option") {
        return None;
    }
    Some(option_label(option))
}

// https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-label
// https://html.spec.whatwg.org/multipage/form-elements.html#dom-option-text
// https://infra.spec.whatwg.org/#strip-and-collapse-ascii-whitespace
fn option_label(node: &crate::node::Node) -> String {
    if let Some(label) = node
        .element_data()
        .and_then(|element| element.attr(local_name!("label")))
        .filter(|label| !label.is_empty())
    {
        return label.to_owned();
    }
    let mut raw = String::new();
    collect_option_text(node, &mut raw);
    let mut collapsed = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if matches!(ch, '\t' | '\n' | '\x0C' | '\r' | ' ') {
            if !collapsed.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                collapsed.push(' ');
                pending_space = false;
            }
            collapsed.push(ch);
        }
    }
    collapsed
}

fn collect_option_text(node: &crate::node::Node, out: &mut String) {
    for &child_id in &node.children {
        let child = node.with(child_id);
        match &child.data {
            NodeData::Text(text) => out.push_str(&text.content),
            NodeData::Element(el) => {
                if el.name.local != local_name!("script") {
                    collect_option_text(child, out);
                }
            }
            _ => {}
        }
    }
}

fn white_space(style: Option<&style::properties::ComputedValues>) -> WhiteSpace {
    let Some(style) = style else {
        return WhiteSpace {
            collapse: WhiteSpaceCollapse::Collapse,
            collapsed_space: " ",
            wrap: true,
        };
    };
    WhiteSpace {
        collapse: stylo_to_parley::white_space_collapse(style.clone_white_space_collapse()),
        collapsed_space: match stylo_to_parley::collapsed_space(style.clone_text_transform()) {
            parley::CollapsedSpace::IdeographicSpace => "\u{3000}",
            parley::CollapsedSpace::Space => " ",
        },
        wrap: style.clone_text_wrap_mode() == stylo_to_parley::stylo::TextWrapMode::Wrap,
    }
}
