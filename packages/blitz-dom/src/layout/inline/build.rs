use blitz_traits::node_id::NodeId;
use markup5ever::local_name;
use parley::{FloatedBox, FontContext, InlineBox, LayoutContext, WhiteSpaceCollapse};
use style::{
    computed_values::position::T as PositionProperty,
    values::computed::Contain,
    values::{
        computed::{Display, Float},
        specified::box_::{DisplayInside, DisplayOutside},
    },
};
use stylo_taffy::CopyStyleGetters;

use crate::{
    NodeData,
    layout::list::BULLET_FONT_FAMILY,
    layout::replaced::is_replaced_box,
    node::{
        EmptyInline, InlineLayoutBox, InlineLayoutBoxKind, ListItemLayout, ListItemLayoutPosition,
        Marker, RelativeInline, TextBrush, TextLayout,
    },
    text::parley::stylo_to_parley,
};
use parley_web::{CaseTransform, InlineBuilder, InlineBuilderScratch};

type Builder<'a> = InlineBuilder<'a, TextBrush>;

pub(crate) fn build_inline_layout_into(
    nodes: &crate::NodeTree,
    layout_ctx: &mut LayoutContext<TextBrush>,
    font_ctx: &mut FontContext,
    inline_scratch: &mut InlineBuilderScratch,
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

    let text_transform = root_node_style
        .as_deref()
        .map(|s| stylo_to_parley::case_transform(s))
        .unwrap_or(CaseTransform::NONE);

    // https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
    let drop_down = root_node.element_data().is_some_and(is_drop_down_box);
    // The labels are shaped as lines of one layout, whose widest line is the widest label.
    // https://drafts.csswg.org/css-contain-2/#containment-size
    let contains_size = root_node_style.as_deref().is_some_and(|style| {
        style
            .clone_contain()
            .intersects(Contain::SIZE | Contain::INLINE_SIZE)
    });
    text_layout.labels_width = drop_down.then(|| {
        let mut style = parley_style.clone();
        style.white_space_collapse = WhiteSpaceCollapse::Preserve;
        style.text_wrap_mode = parley::TextWrapMode::NoWrap;
        let mut builder = InlineBuilder::new(
            layout_ctx.style_run_builder(font_ctx, scale, true),
            inline_scratch,
            style,
            text_transform.clone(),
            String::new(),
        );
        builder.push_text(
            inline_context_root_node_id.as_u64(),
            &if contains_size {
                String::new()
            } else {
                select_labels(nodes, root_node).join("\n")
            },
        );
        let mut layout = parley::Layout::new();
        builder.build_into(&mut layout);
        layout.calculate_content_widths().max
    });
    let mut parley_style = parley_style;
    if drop_down {
        // The box is one line, however narrow it is made.
        parley_style.text_wrap_mode = parley::TextWrapMode::NoWrap;
    }

    let runs = layout_ctx.style_run_builder(font_ctx, scale, true);
    let mut builder = InlineBuilder::new(
        runs,
        inline_scratch,
        parley_style,
        text_transform,
        std::mem::take(&mut text_layout.text),
    );
    if let Some(style) = root_node_style.as_deref() {
        builder.set_base_direction(stylo_to_parley::base_direction(
            style.clone_direction(),
            style.clone_unicode_bidi(),
        ));
    }

    // Render position-inside list items
    if let Some(ListItemLayout {
        marker,
        position: ListItemLayoutPosition::Inside,
        ..
    }) = root_node
        .element_data()
        .and_then(|el| el.list_item_data.as_deref())
    {
        let marker_id = inline_context_root_node_id.as_u64();
        match marker {
            // Bullet glyphs live in the bundled bullet font. The position-outside
            // path already asks for it; without the same span here a marker like
            // disclosure-closed (U+25B8) falls back to the element's own font and
            // renders as a missing glyph.
            Marker::Char(char) => {
                builder.push_modified_span(
                    [parley::StyleProperty::FontFamily(BULLET_FONT_FAMILY.into())],
                    CaseTransform::NONE,
                );
                builder.push_generated_text(marker_id, &format!("{char} "));
                builder.pop_span();
            }
            Marker::String(str) => builder.push_generated_text(marker_id, str),
        }
    };
    // The marker is a separate box, so words in the content don't continue from it.
    builder.push_word_boundary();
    text_layout.boxes.clear();
    text_layout.empty_inlines.clear();
    text_layout.relative_inlines.clear();

    // https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
    // A select rendered as a drop-down box shows the label of its selected
    // option; a listbox option renders its label rather than raw DOM children.
    if let Some(text) = drop_down_select_shown_text(nodes, inline_context_root_node_id)
        .or_else(|| option_shown_text(nodes, inline_context_root_node_id))
    {
        if !text.is_empty() {
            builder.push_text(inline_context_root_node_id.as_u64(), &text);
        } else if drop_down {
            // An empty drop-down box is still a line tall, with a baseline.
            builder.push_text(inline_context_root_node_id.as_u64(), "\u{200B}");
        }
        let (text, offset_map) = builder.build_into(&mut text_layout.layout);
        text_layout.text = text;
        text_layout.offset_map = offset_map;
        return;
    }

    build_inline_children(&mut builder, text_layout, nodes, root_node);

    let (text, offset_map) = builder.build_into(&mut text_layout.layout);
    text_layout.text = text;
    text_layout.offset_map = offset_map;
    return;

    fn build_inline_children(
        builder: &mut Builder,
        text_layout: &mut TextLayout,
        nodes: &crate::NodeTree,
        node: &crate::Node,
    ) {
        if let Some(before_id) = node.before() {
            build_inline_layout_recursive(builder, text_layout, nodes, before_id);
        }
        for &child_id in node.flat_children().iter() {
            build_inline_layout_recursive(builder, text_layout, nodes, child_id);
        }
        if let Some(after_id) = node.after() {
            build_inline_layout_recursive(builder, text_layout, nodes, after_id);
        }
    }

    fn build_inline_layout_recursive(
        builder: &mut Builder,
        text_layout: &mut TextLayout,
        nodes: &crate::NodeTree,
        node_id: NodeId,
    ) {
        let node = &nodes[node_id];

        let style = node.primary_styles();
        let style = style.as_ref();

        let text_transform = style
            .map(|s| stylo_to_parley::case_transform(s))
            .unwrap_or(CaseTransform::NONE);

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
                    (DisplayOutside::None, DisplayInside::None) => {}
                    (DisplayOutside::None, DisplayInside::Contents) => {
                        let properties = style.map(|s| {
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
                            ]
                        });
                        builder
                            .push_modified_span(properties.into_iter().flatten(), text_transform);
                        build_inline_children(builder, text_layout, nodes, node);
                        builder.pop_span();
                    }
                    (DisplayOutside::Inline, DisplayInside::Flow)
                        if !is_replaced_box(element_data) =>
                    {
                        let text_index = builder.text().len();
                        if *tag_name == local_name!("br") {
                            // TODO: update span id for br spans
                            builder.push_line_break(node_id.as_u64());
                            text_layout.empty_inlines.push(EmptyInline {
                                node_id,
                                text_index,
                                follows_pending_space: false,
                                holds_collapsed_space: false,
                            });
                            return;
                        }
                        if style.is_some_and(|s| s.clone_position() == PositionProperty::Relative) {
                            text_layout.relative_inlines.push(RelativeInline {
                                node_id,
                                offset: taffy::Point::ZERO,
                            });
                        }
                        let follows_pending_space = builder.has_pending_whitespace();
                        if node.before().is_some()
                            || !node.flat_children().is_empty()
                            || node.after().is_some()
                        {
                            let style = style
                                .map(|s| stylo_to_parley::style(node.id, s))
                                .unwrap_or_else(|| parley::TextStyle {
                                    white_space_collapse: WhiteSpaceCollapse::Collapse,
                                    ..Default::default()
                                });
                            builder.push_span(style, text_transform);
                            build_inline_children(builder, text_layout, nodes, node);
                            builder.pop_span();
                        }
                        if builder.text().len() == text_index {
                            text_layout.empty_inlines.push(EmptyInline {
                                node_id,
                                text_index,
                                follows_pending_space,
                                holds_collapsed_space: has_text(nodes, node),
                            });
                        }
                    }
                    (_, _) => {
                        let id = node_id.as_u64();
                        let position = style
                            .map(|s| s.clone_position())
                            .unwrap_or(PositionProperty::Static);
                        let float = style.map(|s| s.clone_float()).unwrap_or(Float::None);
                        let (kind, text_index) = if position.is_absolutely_positioned() {
                            (
                                InlineLayoutBoxKind::Absolute,
                                builder.push_out_of_flow_box(id),
                            )
                        } else if cfg!(feature = "floats") && float.is_floating() {
                            let floated_box = FloatedBox { id, index: 0 };
                            (
                                InlineLayoutBoxKind::Floated,
                                builder.push_floated_box(id, floated_box),
                            )
                        } else {
                            let inline_box = InlineBox {
                                id,
                                index: 0,
                                width: 0.0,
                                height: 0.0,
                                baseline: None,
                                vertical_align: style
                                    .map(|s| stylo_to_parley::vertical_align(s))
                                    .unwrap_or_default(),
                            };
                            (
                                InlineLayoutBoxKind::Inline,
                                builder.push_inline_box(id, inline_box),
                            )
                        };
                        text_layout.boxes.push(InlineLayoutBox {
                            node_id,
                            text_index,
                            kind,
                        });
                    }
                };
            }
            NodeData::Text(data) => builder.push_text(node_id.as_u64(), &data.content),
            // A CDATA section renders as its character data, exactly like text.
            NodeData::CDataSection { contents } => builder.push_text(node_id.as_u64(), contents),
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

/// Whether `node` has a rendered text descendant that isn't empty.
fn has_text(nodes: &crate::NodeTree, node: &crate::Node) -> bool {
    node.flat_children().iter().any(|&child_id| {
        let child = &nodes[child_id];
        match &child.data {
            NodeData::Text(data) => !data.content.is_empty(),
            NodeData::Element(_) => {
                child.display_style().is_some_and(|d| !d.is_none()) && has_text(nodes, child)
            }
            _ => false,
        }
    })
}

// https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
pub(crate) fn is_drop_down_box(element: &crate::node::ElementData) -> bool {
    // https://html.spec.whatwg.org/multipage/form-elements.html#dom-select-size
    let display_size = element
        .attr(local_name!("size"))
        .and_then(|size| size.trim().parse::<u32>().ok())
        .unwrap_or(1);
    element.name.local == local_name!("select")
        && !element.has_attr(local_name!("multiple"))
        && display_size <= 1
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
    if !is_drop_down_box(select.element_data()?) {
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

// "The width of the select's labels": every optgroup label, and every option label with its
// indent, which is Chromium's four spaces.
// https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
fn select_labels(nodes: &crate::NodeTree, select: &crate::Node) -> Vec<String> {
    let mut labels = Vec::new();
    let mut stack: Vec<(NodeId, bool)> = select
        .children
        .iter()
        .rev()
        .map(|&child| (child, false))
        .collect();
    while let Some((current, grouped)) = stack.pop() {
        let node = &nodes[current];
        let Some(element) = node.element_data() else {
            continue;
        };
        if element.name.local == local_name!("option") {
            let indent = if grouped { "    " } else { "" };
            labels.push(format!("{indent}{}", option_label(node)));
            continue;
        }
        let is_group = element.name.local == local_name!("optgroup");
        if is_group && let Some(label) = element.attr(local_name!("label")) {
            labels.push(label.to_owned());
        }
        stack.extend(
            node.children
                .iter()
                .rev()
                .map(|&child| (child, grouped || is_group)),
        );
    }
    for label in &mut labels {
        *label = label.replace(['\r', '\n'], " ");
    }
    labels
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
