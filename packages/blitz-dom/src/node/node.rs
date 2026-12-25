use super::{CustomElementRegistry, SpecialElementData};
use crate::Document;
use crate::layout::damage::ALL_DAMAGE;
use crate::layout::paint_tree::{HoistedPaintChild, StackingContext};
use bitflags::bitflags;
use blitz_traits::events::{
    BlitzPointerEvent, BlitzPointerId, BlitzScrollEvent, DomEventData, HitResult, PointerCoords,
};
use blitz_traits::node_id::NodeId;
use blitz_traits::shell::ShellProvider;
use keyboard_types::Modifiers;
use kurbo::{Affine, Rect as KurboRect};
use markup5ever::{LocalName, local_name};
use parley::{BreakReason, Cluster, ClusterSide};
use selectors::matching::ElementSelectorFlags;
use std::cell::{Cell, RefCell};
use std::fmt::Write;
use std::ops::{Deref, Range};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use style::computed_values::flex_direction::T as FlexDirection;
use style::computed_values::isolation::T as Isolation;
use style::computed_values::overflow_x::T as Overflow;
use style::computed_values::white_space_collapse::T as WhiteSpaceCollapse;
use style::dom::OpaqueNode;
use style::invalidation::element::restyle_hints::RestyleHint;
use style::properties::ComputedValues;
use style::properties::generated::longhands::position::computed_value::T as Position;
use style::selector_parser::RestyleDamage;
use style::servo_arc::Arc as ServoArc;
use style::shared_lock::SharedRwLock;
use style::stylesheets::UrlExtraData;
use style::values::computed::Display as StyloDisplay;
use style::values::computed::Rotate;
use style::values::generics::transform::{Scale, Translate};
use style::values::specified::box_::{DisplayInside, DisplayOutside};
use style_dom::ElementState;
use style_traits::values::ToCss;
use stylo_taffy::CopyStyleGetters;
use stylo_taffy::WritingModeExt;
use taffy::{Cache, prelude::Layout};
use thin_vec::ThinVec;

use super::stylo_data::{ComputedStyleRef, StyloData};
use super::{Attribute, DocumentData, ElementData, LayoutData};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayOuter {
    Block,
    Inline,
    None,
}

bitflags! {
    #[derive(Clone, Copy, PartialEq)]
    pub struct NodeFlags: u32 {
        /// Whether the node is the root node of an Inline Formatting Context
        const IS_INLINE_ROOT = 0b00000001;
        /// Whether the node is the root node of an Table formatting context
        const IS_TABLE_ROOT = 0b00000010;
        /// Whether the node is "in the document" (~= has a parent and isn't a template node)
        const IS_IN_DOCUMENT = 0b00000100;
        /// Whether the node is an inline box whose in-flow content is block-level only
        const IS_INLINE_WITH_ONLY_BLOCK_CHILDREN = 0b00001000;
    }
}

impl NodeFlags {
    #[inline(always)]
    pub fn is_inline_root(&self) -> bool {
        self.contains(Self::IS_INLINE_ROOT)
    }

    #[inline(always)]
    pub fn is_table_root(&self) -> bool {
        self.contains(Self::IS_TABLE_ROOT)
    }

    #[inline(always)]
    pub fn is_in_document(&self) -> bool {
        self.contains(Self::IS_IN_DOCUMENT)
    }

    #[inline(always)]
    pub fn reset_construction_flags(&mut self) {
        self.remove(Self::IS_INLINE_ROOT);
        self.remove(Self::IS_TABLE_ROOT);
        self.remove(Self::IS_INLINE_WITH_ONLY_BLOCK_CHILDREN);
    }
}

pub struct Node {
    // The actual tree we belong to. This is unsafe!!
    tree: *mut crate::NodeTree,

    /// Our Id
    pub id: NodeId,
    /// The token Stylo's `OpaqueNode` carries on 32-bit targets. Assigned by
    /// [`crate::NodeTree::insert_with_key`]; see [`crate::tree`].
    #[cfg(target_pointer_width = "32")]
    pub(crate) stylo_token: u32,
    /// Our parent's ID
    pub parent: Option<NodeId>,
    pub child_idx: usize,
    // What are our children?
    pub children: ThinVec<NodeId>,
    /// Our parent in the layout hierachy: a separate list that includes anonymous collections of inline elements
    pub layout_parent: Cell<Option<NodeId>>,
    /// A separate child list that includes anonymous collections of inline elements
    pub layout_children: RefCell<Option<ThinVec<NodeId>>>,
    /// Out-of-flow (absolutely/fixed positioned) boxes for which this node is the
    /// containing block. Recorded by Taffy's out-of-flow positioning pass. The
    /// `Layout.location` of these boxes is relative to this node's border box.
    pub hoisted_children: RefCell<ThinVec<NodeId>>,
    /// For an out-of-flow box that was hoisted by Taffy's out-of-flow positioning
    /// pass, the node whose `hoisted_children` list contains it (its containing
    /// block). The box's `Layout.location` is relative to this node rather than
    /// to its `layout_parent`. `None` for in-flow boxes.
    pub oof_containing_block: Cell<Option<NodeId>>,
    /// Anonymous block boxes created for this node during layout construction.
    ///
    /// Anonymous blocks live only in the slab (they are not part of the DOM
    /// `children` list), so we track the ones we own here to be able to
    /// deallocate them when this node is reconstructed.
    pub anonymous_blocks: ThinVec<NodeId>,
    /// The same as layout_children, but sorted by z-index
    pub paint_children: RefCell<Option<ThinVec<NodeId>>>,
    pub stacking_context: Option<Box<StackingContext>>,
    /// The hoisted entries this node's subtree pushed into the enclosing
    /// stacking context on its last (non-skipped) paint-tree build. Replayed
    /// when the subtree is skipped as clean. Empty for stacking-context roots.
    pub sc_contribution_cache: RefCell<ThinVec<HoistedPaintChild>>,

    // Flags
    pub flags: NodeFlags,
    /// Whether the node's box is out of flow (absolutely positioned and not `display: none`).
    /// Written by the style traversal from the node's new primary style, so that layout
    /// passes can test it without reading styles.
    pub out_of_flow: AtomicBool,

    /// Node type (Element, TextNode, etc) specific data.
    ///
    /// For element nodes this holds the [`ElementData`], which stores most of
    /// the per-node style/layout state. For the document node it holds the
    /// [`DocumentData`]. Access the moved fields through the forwarding methods
    /// on [`Node`] (e.g. [`Node::primary_styles`], [`Node::final_layout`]).
    pub data: NodeData,
}

unsafe impl Send for Node {}
unsafe impl Sync for Node {}

/// The side of the content box that lines running down the page stack from
/// (<https://drafts.csswg.org/css-writing-modes-4/#block-flow>).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalLines {
    FromLeft,
    FromRight,
}

/// Selector matching on different Stylo workers can set bits on the same node.
#[derive(Default)]
pub struct AtomicSelectorFlags(AtomicUsize);

impl AtomicSelectorFlags {
    pub fn get(&self) -> ElementSelectorFlags {
        ElementSelectorFlags::from_bits_retain(self.0.load(Ordering::Relaxed))
    }

    pub fn insert(&self, flags: ElementSelectorFlags) {
        self.0.fetch_or(flags.bits(), Ordering::Relaxed);
    }
}

/// Generates forwarding accessors for fields that live on both [`ElementData`]
/// (element / anonymous block nodes) and [`DocumentData`] (the document node).
macro_rules! universal_accessors {
    ($($(#[$meta:meta])* $field:ident / $field_mut:ident : $ty:ty),* $(,)?) => {
        impl Node {
            $(
                $(#[$meta])*
                #[inline]
                pub fn $field(&self) -> &$ty {
                    match &self.data {
                        NodeData::Element(data) | NodeData::AnonymousBlock(data) => &data.$field,
                        NodeData::Document(data) => &data.$field,
                        _ => panic!(concat!("`", stringify!($field), "` is not available on this node kind")),
                    }
                }

                $(#[$meta])*
                #[inline]
                pub fn $field_mut(&mut self) -> &mut $ty {
                    match &mut self.data {
                        NodeData::Element(data) | NodeData::AnonymousBlock(data) => &mut data.$field,
                        NodeData::Document(data) => &mut data.$field,
                        _ => panic!(concat!("`", stringify!($field), "` is not available on this node kind")),
                    }
                }
            )*
        }
    };
}

universal_accessors! {
    stylo_element_data / stylo_element_data_mut: StyloData,
    transform / transform_mut: Option<Box<Affine>>,
    display_constructed_as / display_constructed_as_mut: StyloDisplay,
    // The document node is styled/snapshotted like an element, so it also
    // carries these:
    element_state / element_state_mut: ElementState,
    snapshot_handled / snapshot_handled_mut: AtomicBool,
    // `apply_selector_flags` deposits `for_parent()` flags on the parent node,
    // and the parent of the root <html> element is the document -- so the
    // document has to be able to hold selector flags too.
    selector_flags / selector_flags_mut: AtomicSelectorFlags,
}

impl Node {
    // https://drafts.csswg.org/css-values-5/#tree-counting — a shadow root or document fragment has no selector-flags slot, unlike elements, anonymous blocks, and the document node.
    #[inline]
    pub fn try_selector_flags(&self) -> Option<&AtomicSelectorFlags> {
        match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => Some(&data.selector_flags),
            NodeData::Document(data) => Some(&data.selector_flags),
            _ => None,
        }
    }

    /// This node's layout output state, or a shared default if layout has
    /// never written to this node.
    ///
    /// Panics for node kinds which do not participate in layout (text and
    /// comment nodes).
    #[inline]
    pub fn layout_data(&self) -> &LayoutData {
        match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => data.layout_data(),
            NodeData::Document(data) => data.layout_data(),
            _ => panic!("`layout_data` is not available on this node kind"),
        }
    }

    /// Mutable access to this node's layout output state, allocating it if it
    /// does not yet exist.
    ///
    /// Panics for node kinds which do not participate in layout (text and
    /// comment nodes).
    #[inline]
    pub fn layout_data_mut(&mut self) -> &mut LayoutData {
        match &mut self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => data.layout_data_mut(),
            NodeData::Document(data) => data.layout_data_mut(),
            _ => panic!("`layout_data` is not available on this node kind"),
        }
    }

    /// This node's layout output state, if it has been allocated. Returns
    /// `None` for node kinds which do not participate in layout.
    #[inline]
    pub fn try_layout_data(&self) -> Option<&LayoutData> {
        match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => data.layout_data.as_deref(),
            NodeData::Document(data) => data.layout_data.as_deref(),
            _ => None,
        }
    }

    /// Mutable access to this node's layout output state, if it has been
    /// allocated. Never allocates. Returns `None` for node kinds which do not
    /// participate in layout.
    #[inline]
    pub fn try_layout_data_mut(&mut self) -> Option<&mut LayoutData> {
        match &mut self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
                data.layout_data.as_deref_mut()
            }
            NodeData::Document(data) => data.layout_data.as_deref_mut(),
            _ => None,
        }
    }

    /// Clear any loaded image on this node and invalidate layout/paint.
    pub fn clear_image_data(&mut self) {
        let Some(el) = self.element_data_mut() else {
            return;
        };
        if matches!(el.special_data, SpecialElementData::Image(_)) {
            el.special_data = SpecialElementData::None;
            self.clear_layout_cache();
            self.insert_damage(ALL_DAMAGE);
        }
    }

    /// Clear this node's taffy layout cache without allocating `LayoutData`
    /// for nodes that have never been laid out.
    #[inline]
    pub fn clear_layout_cache(&mut self) {
        if let Some(layout_data) = self.try_layout_data_mut() {
            layout_data.cache.clear();
        }
    }

    /// Clear this node's taffy layout cache and any cached inline
    /// `content_widths`, forcing a full relayout of it on the next pass.
    pub fn invalidate_layout_cache(&mut self) {
        self.clear_layout_cache();
        if let Some(inline_layout) = self
            .data
            .downcast_element_mut()
            .and_then(|el| el.inline_layout_data.as_mut())
        {
            inline_layout.content_widths = None;
        }
    }

    #[inline]
    pub fn cache(&self) -> &Cache {
        &self.layout_data().cache
    }

    #[inline]
    pub fn cache_mut(&mut self) -> &mut Cache {
        &mut self.layout_data_mut().cache
    }

    #[inline]
    pub fn unrounded_layout(&self) -> &Layout {
        &self.layout_data().unrounded_layout
    }

    #[inline]
    pub fn unrounded_layout_mut(&mut self) -> &mut Layout {
        &mut self.layout_data_mut().unrounded_layout
    }

    #[inline]
    pub fn final_layout(&self) -> &Layout {
        &self.layout_data().final_layout
    }

    #[inline]
    pub fn final_layout_mut(&mut self) -> &mut Layout {
        &mut self.layout_data_mut().final_layout
    }

    #[inline]
    pub fn scroll_offset(&self) -> &crate::Point<f64> {
        &self.layout_data().scroll_offset
    }

    #[inline]
    /// The data of a `scroll` or `scrollend` event for this node
    pub fn scroll_event_data(&self) -> BlitzScrollEvent {
        let offset = *self.scroll_offset();
        let layout = *self.final_layout();
        BlitzScrollEvent {
            scroll_top: offset.y,
            scroll_left: offset.x,
            scroll_width: self.scroll_width() as i32,
            scroll_height: self.scroll_height() as i32,
            client_width: layout.size.width as i32,
            client_height: layout.size.height as i32,
        }
    }

    pub fn scroll_offset_mut(&mut self) -> &mut crate::Point<f64> {
        &mut self.layout_data_mut().scroll_offset
    }

    #[inline]
    pub fn scrollable_overflow(&self) -> &KurboRect {
        &self.layout_data().scrollable_overflow
    }

    #[inline]
    pub fn scrollable_overflow_mut(&mut self) -> &mut KurboRect {
        &mut self.layout_data_mut().scrollable_overflow
    }

    /// Style data from stylo, if this node kind carries it (element or document
    /// nodes). Returns `None` for text/comment nodes.
    #[inline]
    pub fn try_stylo_element_data(&self) -> Option<&StyloData> {
        match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
                Some(&data.stylo_element_data)
            }
            NodeData::Document(data) => Some(&data.stylo_element_data),
            _ => None,
        }
    }

    #[inline]
    pub fn try_stylo_element_data_mut(&mut self) -> Option<&mut StyloData> {
        match &mut self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
                Some(&mut data.stylo_element_data)
            }
            NodeData::Document(data) => Some(&mut data.stylo_element_data),
            _ => None,
        }
    }

    /// The `dirty_descendants` flag, if this node kind carries it (element or
    /// document nodes). Returns `None` for text/comment nodes.
    #[inline]
    fn dirty_descendants_flag(&self) -> Option<&AtomicBool> {
        match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
                Some(&data.dirty_descendants)
            }
            NodeData::Document(data) => Some(&data.dirty_descendants),
            _ => None,
        }
    }

    /// The `damaged_descendants` flag, if this node kind carries it (element or
    /// document nodes). Returns `None` for text/comment nodes.
    #[inline]
    fn damaged_descendants_flag(&self) -> Option<&AtomicBool> {
        match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
                Some(&data.damaged_descendants)
            }
            NodeData::Document(data) => Some(&data.damaged_descendants),
            _ => None,
        }
    }

    /// The document's shared style lock. Only available on element and
    /// document nodes.
    #[inline]
    pub fn guard(&self) -> &SharedRwLock {
        let guard = match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => data.guard.as_ref(),
            NodeData::Document(data) => data.guard.as_ref(),
            _ => None,
        };
        guard.expect("`guard` is not available on this node kind")
    }

    #[inline]
    pub fn has_snapshot(&self) -> bool {
        match &self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => data.has_snapshot,
            NodeData::Document(data) => data.has_snapshot,
            _ => false,
        }
    }

    #[inline]
    pub fn set_has_snapshot(&mut self, value: bool) {
        match &mut self.data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => data.has_snapshot = value,
            NodeData::Document(data) => data.has_snapshot = value,
            _ => {}
        }
    }

    #[inline]
    pub fn before(&self) -> Option<NodeId> {
        self.element_data().and_then(|data| data.before)
    }

    #[inline]
    pub fn after(&self) -> Option<NodeId> {
        self.element_data().and_then(|data| data.after)
    }
}

impl Node {
    pub(crate) fn new(
        tree: *mut crate::NodeTree,
        id: NodeId,
        guard: SharedRwLock,
        mut data: NodeData,
    ) -> Self {
        // Store a handle to the document's shared style lock on the node data.
        // Both element and document nodes are styled by stylo and so need it.
        match &mut data {
            NodeData::Element(data) | NodeData::AnonymousBlock(data) => {
                data.guard = Some(guard);
            }
            NodeData::Document(data) => data.guard = Some(guard),
            _ => {}
        }

        Self {
            tree,

            id,
            #[cfg(target_pointer_width = "32")]
            stylo_token: 0,
            parent: None,
            child_idx: 0,
            children: ThinVec::new(),
            layout_parent: Cell::new(None),
            oof_containing_block: Cell::new(None),
            layout_children: RefCell::new(None),
            hoisted_children: RefCell::new(ThinVec::new()),
            anonymous_blocks: ThinVec::new(),
            paint_children: RefCell::new(None),
            stacking_context: None,
            sc_contribution_cache: RefCell::new(ThinVec::new()),

            flags: NodeFlags::empty(),
            out_of_flow: AtomicBool::new(false),
            data,
        }
    }

    pub fn set_transform(&mut self, scale: f32) -> Option<Affine> {
        let transform = self.primary_styles().and_then(|s| {
            let box_styles = s.get_box();
            let reference_box = crate::stylo_to_kurbo::css_transform_reference_box(
                self.final_layout(),
                box_styles.transform_box,
            );
            // Resolve the transform in CSS pixels, then convert it to device-pixel space
            // (S * T * S^-1): translation components are scaled, linear components are not.
            crate::resolve_2d_transform(box_styles, reference_box).map(|t| {
                let scale = scale as f64;
                let [m11, m12, m21, m22, m41, m42] = t.as_coeffs();
                Affine::new([m11, m12, m21, m22, m41 * scale, m42 * scale])
            })
        });

        let slot = self.transform_mut();
        match (slot.as_deref_mut(), transform) {
            (Some(existing), Some(new)) => *existing = new,
            (None, Some(new)) => *slot = Some(Box::new(new)),
            (_, None) => *slot = None,
        }
        transform
    }

    pub fn pe_by_index(&self, index: usize) -> Option<NodeId> {
        match index {
            0 => self.after(),
            1 => self.before(),
            _ => panic!("Invalid pseudo element index"),
        }
    }

    pub fn set_pe_by_index(&mut self, index: usize, value: Option<NodeId>) {
        let Some(data) = self.element_data_mut() else {
            return;
        };
        match index {
            0 => data.after = value,
            1 => data.before = value,
            _ => panic!("Invalid pseudo element index"),
        }
    }

    /// The `display` the node is laid out with. Buttons follow button layout
    /// (<https://html.spec.whatwg.org/multipage/rendering.html#button-layout>),
    /// so a button input acts as an inline-block or flow root. Any other
    /// replaced box whose computed value is layout-internal is laid out as
    /// inline (<https://drafts.csswg.org/css-display/#layout-specific-display>).
    /// Neither changes the computed value.
    pub fn display_style(&self) -> Option<StyloDisplay> {
        let display = self.primary_styles().as_ref()?.clone_display();
        let Some(element) = self.element_data() else {
            return Some(display);
        };
        Some(if element.is_button_input() {
            stylo_taffy::convert::button_input_display(display)
        } else if !element.is_button() && crate::layout::replaced::is_replaced_box(element) {
            crate::layout::replaced::replaced_used_display(display)
        } else {
            display
        })
    }

    pub fn is_or_contains_block(&self) -> bool {
        let display = self.display_style().unwrap_or(StyloDisplay::inline());

        // display: contents generates no box (so its own position and float don't apply):
        // its children participate in the parent's formatting context in its place
        if display.inside() == DisplayInside::Contents {
            return self.any_child_is_or_contains_block();
        }

        let style = self.primary_styles();
        let style = style.as_ref();

        // Ignore out-of-flow items
        let position = style
            .map(|s| s.clone_position())
            .unwrap_or(Position::Relative);
        let is_in_flow = matches!(
            position,
            Position::Static | Position::Relative | Position::Sticky
        );
        if !is_in_flow {
            return false;
        }
        // Floated boxes do not break up the inline flow: they participate in the
        // inline formatting context as out-of-flow inline boxes
        let is_floating = style
            .map(|s| s.clone_float().is_floating())
            .unwrap_or(false);
        if is_floating {
            return false;
        }
        match display.outside() {
            DisplayOutside::None => false,
            DisplayOutside::Block => true,
            _ => display.inside() == DisplayInside::Flow && self.any_child_is_or_contains_block(),
        }
    }

    fn any_child_is_or_contains_block(&self) -> bool {
        self.flat_children()
            .iter()
            .any(|&child_id| self.tree()[child_id].is_or_contains_block())
    }

    /// Whether box-tree construction found this to be an inline box with block-level in-flow content only.
    /// It is laid out as a block box, so its own background and borders must not be painted
    /// over that content. Inline text or inline children keep the painting.
    pub fn is_inline_with_only_block_children(&self) -> bool {
        self.flags
            .contains(NodeFlags::IS_INLINE_WITH_ONLY_BLOCK_CHILDREN)
    }

    pub fn is_whitespace_node(&self) -> bool {
        match &self.data {
            NodeData::Text(data) => data.content.chars().all(|c| c.is_ascii_whitespace()),
            _ => false,
        }
    }

    /// Whether this is an empty or whitespace-only text node whose whitespace may be collapsed
    /// away under the `white-space-collapse` it inherits from its parent.
    pub fn is_collapsible_whitespace_node(&self) -> bool {
        let NodeData::Text(data) = &self.data else {
            return false;
        };
        if data.content.is_empty() {
            return true;
        }
        if !data.content.chars().all(|c| c.is_ascii_whitespace()) {
            return false;
        }
        let white_space_collapse = self
            .parent
            .and_then(|parent_id| self.with(parent_id).primary_styles())
            .map(|style| style.clone_white_space_collapse());
        match white_space_collapse {
            Some(
                WhiteSpaceCollapse::Preserve
                | WhiteSpaceCollapse::BreakSpaces
                | WhiteSpaceCollapse::PreserveSpaces,
            ) => false,
            Some(WhiteSpaceCollapse::PreserveBreaks) => !data.content.contains('\n'),
            Some(WhiteSpaceCollapse::Collapse) | None => true,
        }
    }

    pub fn is_focussable(&self) -> bool {
        self.data
            .downcast_element()
            .map(|el| el.is_focussable)
            .unwrap_or(false)
    }

    pub fn set_restyle_hint(&mut self, hint: RestyleHint) {
        if let Some(stylo_element_data) = self.try_stylo_element_data_mut() {
            if let Some(mut element_data) = stylo_element_data.get_mut() {
                element_data.hint.insert(hint);
            }
        }
        // Mark all ancestors as having dirty descendants so the style traversal
        // will visit this node's subtree
        self.mark_ancestors_dirty();
    }

    /// Returns whether this node has any descendants that need restyling.
    pub fn has_dirty_descendants(&self) -> bool {
        self.dirty_descendants_flag()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Sets the dirty_descendants flag on this node.
    pub fn set_dirty_descendants(&self) {
        if let Some(flag) = self.dirty_descendants_flag() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Clears the dirty_descendants flag on this node.
    pub fn unset_dirty_descendants(&self) {
        if let Some(flag) = self.dirty_descendants_flag() {
            flag.store(false, Ordering::Relaxed);
        }
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#the-slot-element
    pub fn is_html_slot(&self) -> bool {
        self.element_data().is_some_and(|el| {
            el.name.local == local_name!("slot") && el.name.ns == markup5ever::ns!(html)
        })
    }

    fn first_slot(
        &self,
        shadow_root_id: NodeId,
        matches: impl Fn(&Node) -> bool,
    ) -> Option<NodeId> {
        let mut stack: Vec<NodeId> = self
            .with(shadow_root_id)
            .children
            .iter()
            .rev()
            .copied()
            .collect();
        while let Some(id) = stack.pop() {
            let node = self.with(id);
            if node.is_html_slot() && matches(node) {
                return Some(id);
            }
            stack.extend(node.children.iter().rev().copied());
        }
        None
    }

    fn first_slot_with_name(&self, shadow_root_id: NodeId, desired: &str) -> Option<NodeId> {
        self.first_slot(shadow_root_id, |slot| {
            slot.attr(local_name!("name")).unwrap_or("") == desired
        })
    }

    // https://html.spec.whatwg.org/multipage/scripting.html#manually-assigned-nodes
    fn manually_assigned_nodes(&self) -> &[NodeId] {
        match self.element_data().map(|element| &element.special_data) {
            Some(SpecialElementData::Slot(nodes)) => nodes,
            _ => &[],
        }
    }

    // https://dom.spec.whatwg.org/#shadowroot-slot-assignment
    fn has_manual_slot_assignment(&self) -> bool {
        matches!(&self.data, NodeData::ShadowRoot { init, .. } if init.manual_slot_assignment)
    }

    // https://dom.spec.whatwg.org/#find-a-slot
    pub fn assigned_slot_id(&self) -> Option<NodeId> {
        let parent_id = self.parent?;
        let sr_id = self.with(parent_id).element_data()?.shadow_root?;
        let desired = match &self.data {
            NodeData::Element(el) => el.attr(local_name!("slot")).unwrap_or(""),
            NodeData::Text(_) => "",
            _ => return None,
        };
        if self.with(sr_id).has_manual_slot_assignment() {
            return self.first_slot(sr_id, |slot| {
                slot.manually_assigned_nodes().contains(&self.id)
            });
        }
        self.first_slot_with_name(sr_id, desired)
    }

    // https://dom.spec.whatwg.org/#find-slottables
    pub fn assigned_slottables(&self) -> Vec<NodeId> {
        if !self.is_html_slot() {
            return Vec::new();
        }
        let mut root_id = self.parent;
        let (sr_id, host_id) = loop {
            let Some(id) = root_id else {
                return Vec::new();
            };
            let node = self.with(id);
            if let NodeData::ShadowRoot { host, .. } = node.data {
                break (id, host);
            }
            root_id = node.parent;
        };
        if self.with(sr_id).has_manual_slot_assignment() {
            return self
                .manually_assigned_nodes()
                .iter()
                .copied()
                .filter(|&id| {
                    self.tree()
                        .get(id)
                        .is_some_and(|node| node.parent == Some(host_id))
                })
                .collect();
        }
        let desired = self.attr(local_name!("name")).unwrap_or("");
        if self.first_slot_with_name(sr_id, desired) != Some(self.id) {
            return Vec::new();
        }
        self.with(host_id)
            .children
            .iter()
            .copied()
            .filter(|&child_id| match &self.with(child_id).data {
                NodeData::Element(el) => el.attr(local_name!("slot")).unwrap_or("") == desired,
                NodeData::Text(_) => desired.is_empty(),
                _ => false,
            })
            .collect()
    }

    // https://drafts.csswg.org/css-scoping-1/#flat-tree
    pub fn flat_children(&self) -> std::borrow::Cow<'_, [NodeId]> {
        if let Some(sr_id) = self.element_data().and_then(|el| el.shadow_root) {
            return std::borrow::Cow::Borrowed(&self.with(sr_id).children);
        }
        if self.is_html_slot() {
            let assigned = self.assigned_slottables();
            if !assigned.is_empty() {
                return std::borrow::Cow::Owned(assigned);
            }
        }
        std::borrow::Cow::Borrowed(&self.children)
    }

    // https://drafts.csswg.org/css-scoping-1/#flat-tree
    pub fn flat_parent(&self) -> Option<NodeId> {
        if let NodeData::ShadowRoot { host, .. } = self.data {
            return Some(host);
        }
        if let Some(slot_id) = self.assigned_slot_id() {
            return Some(slot_id);
        }
        let parent_id = self.parent?;
        if let NodeData::ShadowRoot { host, .. } = self.tree()[parent_id].data {
            return Some(host);
        }
        Some(parent_id)
    }

    pub fn mark_ancestors_dirty(&self) {
        let mut current_id = self.flat_parent();
        while let Some(parent_id) = current_id {
            let parent = &self.tree()[parent_id];
            // If this ancestor already has dirty_descendants set, we can stop
            // because all further ancestors must also have it set
            if let Some(flag) = parent.dirty_descendants_flag() {
                if flag.swap(true, Ordering::Relaxed) {
                    break;
                }
            }
            current_id = parent.flat_parent();
        }
    }

    /// Returns whether this node or any of its descendants may carry damage.
    pub fn has_damaged_descendants(&self) -> bool {
        self.damaged_descendants_flag()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    /// Clears the damaged_descendants flag on this node.
    pub fn unset_damaged_descendants(&self) {
        if let Some(flag) = self.damaged_descendants_flag() {
            flag.store(false, Ordering::Relaxed);
        }
    }

    /// Marks this node and all of its ancestors as (potentially) carrying
    /// damage, so that the damage propagation pass visits this node's subtree.
    ///
    /// The invariant is: if a node carries damage (or needs damage-phase
    /// processing such as pseudo-element style syncing), then it and all of
    /// its ancestors have `damaged_descendants` set.
    pub fn mark_damaged(&self) {
        if let Some(flag) = self.damaged_descendants_flag() {
            if flag.swap(true, Ordering::Relaxed) {
                return;
            }
        }
        let mut current_id = self.flat_parent();
        while let Some(parent_id) = current_id {
            let parent = &self.tree()[parent_id];
            // If this ancestor already has damaged_descendants set, we can stop
            // because all further ancestors must also have it set
            if let Some(flag) = parent.damaged_descendants_flag() {
                if flag.swap(true, Ordering::Relaxed) {
                    break;
                }
            }
            current_id = parent.flat_parent();
        }
    }

    // pub fn damage_mut(&mut self) -> Option<&mut RestyleDamage> {
    //     self.stylo_element_data
    //         .get_mut()
    //         .map(|mut data: ElementDataMut<'a>| &'a mut data.damage)
    // }

    pub fn damage(&self) -> Option<RestyleDamage> {
        self.try_stylo_element_data()
            .and_then(|stylo| stylo.get().map(|data| data.damage))
    }

    pub fn set_damage(&mut self, damage: RestyleDamage) {
        if let Some(stylo) = self.try_stylo_element_data_mut() {
            if let Some(mut data) = stylo.get_mut() {
                data.damage = damage;
            }
        }
    }

    pub fn insert_damage(&mut self, damage: RestyleDamage) {
        if let Some(stylo) = self.try_stylo_element_data_mut() {
            if let Some(mut data) = stylo.get_mut() {
                data.damage |= damage;
            }
        }
        if !damage.is_empty() {
            self.mark_damaged();
        }
    }

    pub fn remove_damage(&mut self, damage: RestyleDamage) {
        if let Some(stylo) = self.try_stylo_element_data_mut() {
            if let Some(mut data) = stylo.get_mut() {
                data.damage.remove(damage);
            }
        }
    }

    pub fn clear_damage_mut(&mut self) {
        if let Some(stylo) = self.try_stylo_element_data_mut() {
            if let Some(mut data) = stylo.get_mut() {
                data.damage = RestyleDamage::empty();
            }
        }
    }

    // State changes (hover/focus/active/disabled) do not set a restyle hint.
    // Invalidation is driven by element snapshots: the style traversal diffs the
    // snapshotted (pre-change) state against the current state and invalidates
    // only the elements matched by selectors that depend on the changed state
    // bits. Ancestors are marked dirty so the traversal reaches this node.
    pub fn hover(&mut self) {
        if let Some(data) = self.element_data_mut() {
            data.element_state.insert(ElementState::HOVER);
        }
        self.mark_ancestors_dirty();
    }

    pub fn unhover(&mut self) {
        if let Some(data) = self.element_data_mut() {
            data.element_state.remove(ElementState::HOVER);
        }
        self.mark_ancestors_dirty();
    }

    pub fn is_hovered(&self) -> bool {
        self.element_data()
            .is_some_and(|data| data.element_state.contains(ElementState::HOVER))
    }

    /// Mark this node as containing focus (`:focus-within`). Set on the
    /// focused element and all of its DOM ancestors.
    pub fn add_focus_within(&mut self) {
        if let Some(data) = self.element_data_mut() {
            data.element_state.insert(ElementState::FOCUS_WITHIN);
        }
        self.mark_ancestors_dirty();
    }

    /// Mark this node as no longer containing focus (`:focus-within`).
    pub fn remove_focus_within(&mut self) {
        if let Some(data) = self.element_data_mut() {
            data.element_state.remove(ElementState::FOCUS_WITHIN);
        }
        self.mark_ancestors_dirty();
    }

    /// Whether this node is the focused node or one of its DOM ancestors (`:focus-within`).
    pub fn contains_focus(&self) -> bool {
        self.element_data()
            .is_some_and(|data| data.element_state.contains(ElementState::FOCUS_WITHIN))
    }

    pub fn focus(&mut self, shell_provider: Arc<dyn ShellProvider>, focus_visible: bool) {
        if let Some(data) = self.element_data_mut() {
            data.element_state.insert(ElementState::FOCUS);
            data.element_state
                .set(ElementState::FOCUSRING, focus_visible);
        }
        self.mark_ancestors_dirty();

        // If focussing a text input, enable IME and set IME area
        if self
            .element_data()
            .and_then(|elem| elem.text_input_data())
            .is_some()
        {
            shell_provider.set_ime_enabled(true);
            let mut pos = self.absolute_position(0.0, 0.0);
            pos.x += self.final_layout().content_box_x();
            pos.y += self.final_layout().content_box_y();
            let width = self.final_layout().content_box_width();
            let height = self.final_layout().content_box_height();
            shell_provider.set_ime_cursor_area(pos.x, pos.y, width, height);
        }
    }

    pub fn blur(&mut self, shell_provider: Arc<dyn ShellProvider>) {
        if let Some(data) = self.element_data_mut() {
            data.element_state
                .remove(ElementState::FOCUS | ElementState::FOCUSRING);
        }
        self.mark_ancestors_dirty();

        // If blurring a text input, disable IME
        if self
            .element_data()
            .and_then(|elem| elem.text_input_data())
            .is_some()
        {
            shell_provider.set_ime_enabled(false);
        }
    }

    pub fn is_focussed(&self) -> bool {
        self.element_data()
            .is_some_and(|data| data.element_state.contains(ElementState::FOCUS))
    }

    pub fn active(&mut self) {
        if let Some(data) = self.element_data_mut() {
            data.element_state.insert(ElementState::ACTIVE);
        }
        self.mark_ancestors_dirty();
    }

    pub fn unactive(&mut self) {
        if let Some(data) = self.element_data_mut() {
            data.element_state.remove(ElementState::ACTIVE);
        }
        self.mark_ancestors_dirty();
    }

    pub fn is_active(&self) -> bool {
        self.element_data()
            .is_some_and(|data| data.element_state.contains(ElementState::ACTIVE))
    }

    // Marks the node as disabled if it can be.
    // It does not disable any children which should be disabled as well (relevant for the `select` element).
    pub fn disable(&mut self) {
        if let Some(data) = self.element_data_mut() {
            if data.can_be_disabled() {
                data.element_state.insert(ElementState::DISABLED);
                data.element_state.remove(ElementState::ENABLED);
            }
        }
        self.mark_ancestors_dirty();
    }

    // Marks the node as enabled if it can be.
    // It does not enable any children which should be enabled as well (relevant for the `select` element).
    pub fn enable(&mut self) {
        if let Some(data) = self.element_data_mut() {
            if data.can_be_disabled() {
                data.element_state.insert(ElementState::ENABLED);
                data.element_state.remove(ElementState::DISABLED);
            }
        }
        self.mark_ancestors_dirty();
    }

    pub fn subdoc(&self) -> Option<&dyn Document> {
        self.element_data().and_then(|el| el.sub_doc_data())
    }

    pub fn subdoc_mut(&mut self) -> Option<&mut dyn Document> {
        self.element_data_mut().and_then(|el| el.sub_doc_data_mut())
    }

    pub fn text_input_v_centering_offset(&self) -> f64 {
        self.element_data()
            .and_then(|el| el.text_input_data())
            .map_or(0.0, |input| {
                f64::from(input.vertical_centering_offset(self.final_layout().content_box_height()))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NodeKind {
    Document,
    Element,
    AnonymousBlock,
    Text,
    Comment,
    Doctype,
    ProcessingInstruction,
    CDataSection,
    Fragment,
    ShadowRoot,
}

/// Shadow-root-scoped author stylesheets and cascade data
/// (<https://drafts.csswg.org/css-scoping/#shadow-trees>).
pub struct ShadowStyles(
    pub Box<style::author_styles::AuthorStyles<style::stylesheets::DocumentStyleSheet>>,
);

impl Default for ShadowStyles {
    fn default() -> Self {
        Self(Box::new(style::author_styles::AuthorStyles::new()))
    }
}

impl std::fmt::Debug for ShadowStyles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ShadowStyles")
    }
}

impl Clone for ShadowStyles {
    fn clone(&self) -> Self {
        Self::default()
    }
}

/// The different kinds of nodes in the DOM.
#[derive(Debug, Clone)]
pub enum NodeData {
    /// The `Document` itself - the root node of a HTML document.
    Document(Box<DocumentData>),

    /// An element with attributes.
    Element(Box<ElementData>),

    /// An anonymous block box
    AnonymousBlock(Box<ElementData>),

    /// A text node.
    Text(TextNodeData),

    /// A comment.
    Comment {
        /// The textual content of the comment
        contents: String,
    },
    /// A `DOCTYPE` with name, public id, and system id. See
    /// [document type declaration on wikipedia][https://en.wikipedia.org/wiki/Document_type_declaration]
    Doctype {
        /// The doctype name (usually `html`).
        name: String,
        /// The public identifier, if any.
        public_id: String,
        /// The system identifier, if any.
        system_id: String,
    },

    /// A processing instruction with target and data.
    ProcessingInstruction {
        /// The PI target.
        target: String,
        /// The PI data (contents).
        contents: String,
        /// The pseudo-attributes parsed from `contents`. A DOM attribute
        /// mutation keeps them and rewrites `contents`; a data write
        /// re-derives them, so the style-sheet loader and the attribute
        /// accessors read one list
        /// (<https://www.w3.org/TR/xml-stylesheet/#dt-parsing>).
        attributes: Vec<(String, String)>,
    },

    /// A CDATA section. Like text it holds character data, but it is its
    /// own node kind
    /// (<https://dom.spec.whatwg.org/#interface-cdatasection>).
    CDataSection {
        /// The textual content of the section.
        contents: String,
    },

    /// A document fragment: a container whose children are its content.
    /// Template contents fragments live here, detached from the document
    /// tree and referenced by their host element's `template_contents`
    /// slot (<https://dom.spec.whatwg.org/#interface-documentfragment>).
    /// `host` is the template element for template contents, if any.
    /// Cycle checks treating the fragment as a child of its host are
    /// enforced tinybrowser-side (see `ensure_no_cycle` in
    /// `crates/renderer/src/js/bindings/node.rs`), not in this crate; the
    /// link here is the host-including ancestry input
    /// (<https://dom.spec.whatwg.org/#concept-tree-host-including-inclusive-ancestor>).
    Fragment {
        /// The template element hosting these contents, if any.
        host: Option<NodeId>,
    },

    /// A shadow root. It is a document fragment whose host element is
    /// `host`, and it is not a child of that host
    /// (<https://dom.spec.whatwg.org/#interface-shadowroot>).
    ShadowRoot {
        /// The element that hosts this shadow tree.
        host: NodeId,
        /// The flags the root was attached with.
        init: ShadowRootInit,
        /// Shadow-scoped `<style>` and adopted stylesheets plus their compiled cascade data.
        author_styles: ShadowStyles,
        /// Adopted stylesheets for this shadow root, in cascade order.
        adopted_stylesheets: Vec<style::stylesheets::DocumentStyleSheet>,
    },
}

/// A shadow root's own state
/// (<https://dom.spec.whatwg.org/#interface-shadowroot>).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShadowRootInit {
    /// `true` when the mode is `"closed"`.
    pub closed: bool,
    pub delegates_focus: bool,
    pub serializable: bool,
    pub clonable: bool,
    /// `true` when the slot assignment is `"manual"`.
    pub manual_slot_assignment: bool,
    /// The parser attached the root from a `<template shadowrootmode>`, so
    /// `attachShadow` may still claim it.
    pub declarative: bool,
    /// (<https://dom.spec.whatwg.org/#shadowroot-custom-element-registry>)
    pub custom_element_registry: CustomElementRegistry,
}

impl NodeData {
    pub fn downcast_element(&self) -> Option<&ElementData> {
        match self {
            Self::Element(data) => Some(data),
            Self::AnonymousBlock(data) => Some(data),
            _ => None,
        }
    }

    pub fn downcast_element_mut(&mut self) -> Option<&mut ElementData> {
        match self {
            Self::Element(data) => Some(data),
            Self::AnonymousBlock(data) => Some(data),
            _ => None,
        }
    }

    pub fn is_element_with_tag_name(&self, name: &impl PartialEq<LocalName>) -> bool {
        let Some(elem) = self.downcast_element() else {
            return false;
        };
        *name == elem.name.local
    }

    pub fn attrs(&self) -> Option<&[Attribute]> {
        Some(&self.downcast_element()?.attrs)
    }

    pub fn attr(&self, name: impl PartialEq<LocalName>) -> Option<&str> {
        self.downcast_element()?.attr(name)
    }

    pub fn has_attr(&self, name: impl PartialEq<LocalName>) -> bool {
        self.downcast_element()
            .is_some_and(|elem| elem.has_attr(name))
    }

    pub fn kind(&self) -> NodeKind {
        match self {
            NodeData::Document(_) => NodeKind::Document,
            NodeData::Element(_) => NodeKind::Element,
            NodeData::AnonymousBlock(_) => NodeKind::AnonymousBlock,
            NodeData::Text(_) => NodeKind::Text,
            NodeData::Comment { .. } => NodeKind::Comment,
            NodeData::Doctype { .. } => NodeKind::Doctype,
            NodeData::ProcessingInstruction { .. } => NodeKind::ProcessingInstruction,
            NodeData::CDataSection { .. } => NodeKind::CDataSection,
            NodeData::Fragment { .. } => NodeKind::Fragment,
            NodeData::ShadowRoot { .. } => NodeKind::ShadowRoot,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TextNodeData {
    /// The textual content of the text node
    pub content: String,
}

impl TextNodeData {
    pub fn new(content: String) -> Self {
        Self { content }
    }
}

/*
-> Computed styles
-> Layout
-----> Needs to happen only when styles are computed
*/

// type DomRefCell<T> = RefCell<T>;

// pub struct DomData {
//     // ... we can probs just get away with using the html5ever types directly. basically just using the servo dom, but without the bindings
//     local_name: html5ever::LocalName,
//     tag_name: html5ever::QualName,
//     namespace: html5ever::Namespace,
//     prefix: DomRefCell<Option<html5ever::Prefix>>,
//     attrs: DomRefCell<Vec<Attr>>,
//     // attrs: DomRefCell<Vec<Dom<Attr>>>,
//     id_attribute: DomRefCell<Option<Atom>>,
//     is: DomRefCell<Option<LocalName>>,
//     // style_attribute: DomRefCell<Option<Arc<Locked<PropertyDeclarationBlock>>>>,
//     // attr_list: MutNullableDom<NamedNodeMap>,
//     // class_list: MutNullableDom<DOMTokenList>,
//     state: Cell<ElementState>,
// }

/// Where a hit test's results go.
///
/// The pointer-target query wants the topmost box under the point;
/// `elementsFromPoint` wants every painted box under it, topmost first.
/// Both are the same paint-order descent, so the collector decides when the
/// walk has enough
/// (<https://drafts.csswg.org/cssom-view/#dom-document-elementsfrompoint>).
pub(crate) struct HitCollector {
    hits: Vec<HitResult>,
    /// Stop after the first hit, which is the topmost box.
    first_only: bool,
    /// The innermost overlay scrollbar thumb under the point, if any.
    pub(crate) scrollbar: Option<crate::node::ScrollbarRef>,
}

impl HitCollector {
    /// A collector for the topmost box only.
    pub(crate) fn first() -> Self {
        Self {
            hits: Vec::new(),
            first_only: true,
            scrollbar: None,
        }
    }

    /// A collector for every painted box under the point, topmost first.
    pub(crate) fn all() -> Self {
        Self {
            hits: Vec::new(),
            first_only: false,
            scrollbar: None,
        }
    }

    /// The collected boxes, topmost first.
    pub(crate) fn into_hits(self) -> Vec<HitResult> {
        self.hits
    }

    fn done(&self) -> bool {
        self.first_only && !self.hits.is_empty()
    }

    fn push(&mut self, hit: HitResult) {
        self.hits.push(hit);
    }
}

impl Node {
    pub fn tree(&self) -> &crate::NodeTree {
        unsafe { &*self.tree }
    }

    #[track_caller]
    pub fn with(&self, id: NodeId) -> &Node {
        self.tree().get(id).unwrap()
    }

    /// The node's DOM parent.
    pub fn parent_node(&self) -> Option<&Node> {
        self.parent.map(|id| self.with(id))
    }

    /// The node's first DOM child that is an element.
    pub fn first_element_child(&self) -> Option<&Node> {
        self.children
            .iter()
            .map(|id| self.with(*id))
            .find(|child| child.is_element())
    }

    /// The root of the tree containing the node: the document node, for a node in the document.
    pub fn owner_doc(&self) -> &Node {
        // Walk up the (layout-)parent chain to the root Document node. A
        // shadow root is not a child of its host, so `flat_parent` is what
        // reaches the host and then the document
        // (<https://dom.spec.whatwg.org/#concept-node-document>).
        let mut node = self;
        while let Some(parent_id) = node.flat_parent() {
            node = node.with(parent_id);
        }
        node
    }

    /// The node's identity in Stylo (the key of its snapshot).
    pub(crate) fn opaque(&self) -> OpaqueNode {
        #[cfg(target_pointer_width = "64")]
        {
            OpaqueNode(self.id.as_u64() as usize)
        }
        #[cfg(target_pointer_width = "32")]
        {
            OpaqueNode(self.stylo_token as usize)
        }
    }

    pub fn print_tree(&self, level: usize) {
        println!(
            "{} {} {:?} {} {:?}",
            "  ".repeat(level),
            self.id,
            self.parent,
            self.node_debug_str().replace('\n', ""),
            self.children
        );
        // println!("{} {:?}", "  ".repeat(level), self.children);
        for child_id in self.children.iter() {
            let child = self.with(*child_id);
            child.print_tree(level + 1)
        }
    }

    // Get the index of the current node in the parents child list
    pub fn index_of_child(&self, child_id: NodeId) -> Option<usize> {
        self.children.iter().position(|id| *id == child_id)
    }

    // Get the index of the current node in the parents child list
    pub fn child_index(&self) -> Option<usize> {
        let parent = self.parent?;
        #[cfg(debug_assertions)]
        {
            if let Some(position) = self.tree()[parent]
                .children
                .iter()
                .position(|id| *id == self.id)
            {
                debug_assert_eq!(position, self.child_idx);
            }
        }
        match self.tree()[parent].children.get(self.child_idx) {
            Some(id) if *id == self.id => Some(self.child_idx),
            _ => None,
        }
    }

    // Get the nth node in the parents child list
    pub fn forward(&self, n: usize) -> Option<&Node> {
        let child_idx = self.child_index().unwrap_or(0);
        self.tree()[self.parent?]
            .children
            .get(child_idx + n)
            .map(|id| self.with(*id))
    }

    pub fn backward(&self, n: usize) -> Option<&Node> {
        let child_idx = self.child_index().unwrap_or(0);
        if child_idx < n {
            return None;
        }

        self.tree()[self.parent?]
            .children
            .get(child_idx - n)
            .map(|id| self.with(*id))
    }

    pub fn is_element(&self) -> bool {
        matches!(self.data, NodeData::Element { .. })
    }

    /// Whether this is the document's root element (`<html>`). Its containing block is the
    /// document node, so `containing_block().is_none()` does not tell it apart.
    pub fn is_root_element(&self) -> bool {
        self.is_element()
            && self
                .parent
                .is_some_and(|parent| matches!(self.with(parent).data, NodeData::Document(_)))
    }

    /// Whether the viewport positions this box rather than the page: a fixed box whose
    /// containing block is the root element, or a box inside one. Such a box does not move
    /// when the page scrolls.
    pub fn is_viewport_anchored(&self) -> bool {
        let Some(containing_block) = self.containing_block().map(|id| self.with(id)) else {
            return false;
        };
        (self.position() == Position::Fixed && containing_block.is_root_element())
            || containing_block.is_viewport_anchored()
    }

    pub fn is_anonymous(&self) -> bool {
        matches!(self.data, NodeData::AnonymousBlock { .. })
    }

    pub fn is_text_node(&self) -> bool {
        matches!(self.data, NodeData::Text { .. })
    }

    pub fn element_data(&self) -> Option<&ElementData> {
        match self.data {
            NodeData::Element(ref data) => Some(data),
            NodeData::AnonymousBlock(ref data) => Some(data),
            _ => None,
        }
    }

    pub fn element_data_mut(&mut self) -> Option<&mut ElementData> {
        match self.data {
            NodeData::Element(ref mut data) => Some(data),
            NodeData::AnonymousBlock(ref mut data) => Some(data),
            _ => None,
        }
    }

    pub fn text_data(&self) -> Option<&TextNodeData> {
        match self.data {
            NodeData::Text(ref data) => Some(data),
            _ => None,
        }
    }

    pub fn text_data_mut(&mut self) -> Option<&mut TextNodeData> {
        match self.data {
            NodeData::Text(ref mut data) => Some(data),
            _ => None,
        }
    }

    pub fn node_debug_str(&self) -> String {
        let mut s = String::new();

        match &self.data {
            NodeData::Document(_) => write!(s, "DOCUMENT"),
            NodeData::Doctype { name, .. } => write!(s, "DOCTYPE {name}"),
            NodeData::ProcessingInstruction { target, .. } => write!(s, "PI {target}"),
            NodeData::CDataSection { .. } => write!(s, "CDATA"),
            NodeData::Fragment { .. } => write!(s, "FRAGMENT"),
            NodeData::ShadowRoot { .. } => write!(s, "SHADOW-ROOT"),
            NodeData::Text(data) => {
                let bytes = data.content.as_bytes();
                write!(
                    s,
                    "TEXT {}",
                    std::str::from_utf8(bytes.split_at(10.min(bytes.len())).0)
                        .unwrap_or("INVALID UTF8")
                )
            }
            NodeData::Comment { .. } => write!(s, "COMMENT"),
            NodeData::AnonymousBlock(_) => write!(s, "AnonymousBlock"),
            NodeData::Element(data) => {
                let name = &data.name;
                let class = self.attr(local_name!("class")).unwrap_or("");
                let id = self.attr(local_name!("id")).unwrap_or("");
                let display = self.display_constructed_as().to_css_string();
                write!(s, "<{}", name.local).unwrap();
                if !id.is_empty() {
                    write!(s, " #{id}").unwrap();
                }
                if !class.is_empty() {
                    if class.contains(' ') {
                        write!(s, " class=\"{class}\"").unwrap()
                    } else {
                        write!(s, " .{class}").unwrap()
                    }
                }
                write!(s, "> ({display})")
            }
        }
        .unwrap();
        s
    }

    pub fn attrs(&self) -> Option<&[Attribute]> {
        Some(&self.element_data()?.attrs)
    }

    pub fn attr(&self, name: LocalName) -> Option<&str> {
        let attr = self.attrs()?.iter().find(|id| id.name.local == name)?;
        Some(&attr.value)
    }

    /// The element's `crossorigin` CORS settings state, or `None` for a
    /// non-element or an absent attribute
    /// (<https://html.spec.whatwg.org/multipage/urls-and-fetching.html#cors-settings-attributes>).
    pub fn cors_setting(&self) -> Option<blitz_traits::net::CorsSetting> {
        self.element_data()?.cors_setting()
    }

    /// The element's `referrerpolicy` state
    /// (<https://html.spec.whatwg.org/multipage/urls-and-fetching.html#referrer-policy-attribute>).
    pub fn referrer_policy(&self) -> Option<blitz_traits::net::ReferrerPolicy> {
        self.element_data()?.referrer_policy()
    }

    pub fn primary_styles(&self) -> Option<impl Deref<Target = ServoArc<ComputedValues>>> {
        self.try_stylo_element_data()
            .and_then(|stylo| stylo.primary_styles())
    }

    /// A lazy Taffy style backed by this node's primary stylo style.
    ///
    /// Panics if the node has no computed styles: layout always runs after
    /// styling, and the only unstyled nodes (text, comments, descendants of
    /// `display: none`) are never queried by Taffy.
    pub fn layout_style(&self) -> stylo_taffy::TaffyStyloStyle<ComputedStyleRef<'_>> {
        let styles = self
            .try_stylo_element_data()
            .and_then(|stylo| stylo.computed_styles())
            .expect("layout_style() called on a node without computed styles");

        let mut flags = stylo_taffy::StyleFlags::empty();
        if let Some(el) = self.data.downcast_element() {
            if crate::layout::replaced::is_replaced_element(el) {
                flags |= stylo_taffy::StyleFlags::IS_REPLACED;
            }
            if el.name.local == local_name!("button") {
                flags |= stylo_taffy::StyleFlags::IS_BUTTON;
            }
            if el.is_button_input() {
                flags |= stylo_taffy::StyleFlags::IS_BUTTON_INPUT;
            }
            if let Some(inline_layout) = el.inline_layout_data.as_deref() {
                flags |= inline_layout.span_cb_flags;
            }
        }

        #[cfg(feature = "writing-mode")]
        {
            // Own-layout_wm by default: the node's own algorithm reads its style in its own axes
            let layout_wm = styles.writing_mode;
            stylo_taffy::TaffyStyloStyle::new_in(styles, flags, layout_wm)
        }
        #[cfg(not(feature = "writing-mode"))]
        {
            stylo_taffy::TaffyStyloStyle::new(styles, flags)
        }
    }

    /// The node's style for Taffy, expressed in the axes of the writing mode `layout_wm` (the writing
    /// mode of the box laying this node out). Used for the child-style getters.
    #[cfg(feature = "writing-mode")]
    pub fn layout_style_in(
        &self,
        layout_wm: stylo_taffy::WritingMode,
    ) -> stylo_taffy::TaffyStyloStyle<ComputedStyleRef<'_>> {
        let mut style = self.layout_style();
        style.layout_wm = layout_wm;
        style
    }

    /// Whether the node has any `contain` value, which blocks `writing-mode` propagation from
    /// `<body>` to the root (css-writing-modes-3 §8).
    #[cfg(feature = "writing-mode")]
    pub(crate) fn has_containment(&self) -> bool {
        self.primary_styles()
            .is_some_and(|style| !style.clone_contain().is_empty())
    }

    /// Whether the node is a flex container with a column `flex-direction`, i.e. aligns its
    /// children's `align-self` in its inline axis.
    #[cfg(feature = "writing-mode")]
    pub(crate) fn is_column_flex_container(&self) -> bool {
        self.primary_styles().is_some_and(|s| {
            s.clone_display().inside() == DisplayInside::Flex
                && !self.element_data().is_some_and(|el| el.is_button_input())
                && matches!(
                    s.get_position().flex_direction,
                    FlexDirection::Column | FlexDirection::ColumnReverse
                )
        })
    }

    /// The node's computed `writing-mode` (horizontal-tb for nodes without styles)
    #[cfg(feature = "writing-mode")]
    pub fn writing_mode(&self) -> stylo_taffy::WritingMode {
        self.primary_styles()
            .map(|s| s.writing_mode)
            .unwrap_or(stylo_taffy::WritingMode::empty())
    }

    /// The node's `display` as a [`taffy::Display`]. Returns [`taffy::Display::Block`]
    /// for nodes without computed styles (e.g. text nodes).
    pub fn taffy_display(&self) -> taffy::Display {
        self.primary_styles()
            .map(|style| {
                let display = style.clone_display();
                if self.element_data().is_some_and(|el| el.is_button_input())
                    && !matches!(
                        display.inside(),
                        DisplayInside::None | DisplayInside::Contents
                    )
                {
                    taffy::Display::FlowRoot
                } else {
                    stylo_taffy::convert::display(display)
                }
            })
            .unwrap_or(taffy::Display::Block)
    }

    /// The node's computed `position` (`static` for nodes without styles).
    pub fn position(&self) -> Position {
        self.primary_styles()
            .map(|s| s.get_box().position)
            .unwrap_or(Position::Static)
    }

    /// Whether the node is an out-of-flow box that Taffy positions from its containing
    /// block's hoisted child list rather than from its parent (`display: none` boxes
    /// generate no box and are never hoisted).
    pub fn is_out_of_flow(&self) -> bool {
        self.primary_styles()
            .is_some_and(|s| style_is_out_of_flow(&s))
    }

    /// Record in [`Node::out_of_flow`] whether `style` (the node's new primary style)
    /// makes its box out of flow.
    pub(crate) fn record_out_of_flow(&self, style: &ComputedValues) {
        self.out_of_flow
            .store(style_is_out_of_flow(style), Ordering::Relaxed);
    }

    pub fn text_content(&self) -> String {
        let mut out = String::new();
        self.write_text_content(&mut out);
        out
    }

    /// Recompute [`ElementState::PLACEHOLDER_SHOWN`] from this control's
    /// live value, or from its attributes and text content before an editor exists.
    pub fn flush_placeholder_shown(&mut self) {
        let is_control = self
            .element_data()
            .is_some_and(|element| matches!(element.name.local.as_ref(), "input" | "textarea"));
        if !is_control {
            return;
        }
        let text_empty = self.text_content().is_empty();
        if let Some(element) = self.element_data_mut() {
            element.sync_placeholder_shown(text_empty);
        }
    }

    fn write_text_content(&self, out: &mut String) {
        match &self.data {
            NodeData::Text(data) => {
                out.push_str(&data.content);
            }
            // A CDATA section is character data: it contributes to the
            // text content of its ancestors exactly like text.
            NodeData::CDataSection { contents } => {
                out.push_str(contents);
            }
            // A fragment contributes its children's text.
            NodeData::Fragment { .. } | NodeData::ShadowRoot { .. } => {
                for child_id in self.children.iter() {
                    self.tree()[*child_id].write_text_content(out);
                }
            }
            NodeData::Element(..) | NodeData::AnonymousBlock(..) => {
                for child_id in self.children.iter() {
                    self.with(*child_id).write_text_content(out);
                }
            }
            _ => {}
        }
    }

    pub fn flush_style_attribute(&mut self, url_extra_data: &UrlExtraData) {
        let quirks = self.tree().quirks_mode();
        if let NodeData::Element(ref mut elem_data) = self.data {
            if let Some(guard) = elem_data.guard.clone() {
                elem_data.flush_style_attribute(&guard, url_extra_data, quirks);
            }
        }
    }

    /// The `order` sort key of this node within a flex/grid container's
    /// `layout_children`. The list is stable-sorted by this key when the
    /// container's children are constructed (`collect_layout_children`) and
    /// re-collected when a child's `order` changes (`REORDER_CHILDREN` damage).
    ///
    /// ::before/::after pseudos are flex/grid items and honor `order`. They
    /// sit first/last in the constructed list, and the sort is stable, so
    /// ties keep ::before first and ::after last. Out-of-flow children are
    /// not flex/grid items, so they key as 0 and keep source order.
    pub fn order(&self) -> i32 {
        self.primary_styles()
            .filter(|s| !matches!(s.get_box().position, Position::Absolute | Position::Fixed))
            .map(|s| s.clone_order())
            .unwrap_or(0)
    }

    pub fn z_index(&self) -> i32 {
        self.primary_styles()
            .map(|s| s.clone_z_index().integer_or(0))
            .unwrap_or(0)
    }

    // https://developer.mozilla.org/en-US/docs/Web/CSS/CSS_positioned_layout/Stacking_context#features_creating_stacking_contexts
    pub fn is_stacking_context_root(&self, is_flex_or_grid_item: bool) -> bool {
        let Some(style) = self.primary_styles() else {
            return false;
        };

        let position = style.clone_position();
        let has_z_index = !style.clone_z_index().is_auto();

        if style.clone_opacity() != 1.0 {
            return true;
        }

        let position_based = match position {
            Position::Fixed | Position::Sticky => true,
            Position::Relative | Position::Absolute => has_z_index,
            Position::Static => has_z_index && is_flex_or_grid_item,
        };
        if position_based {
            return true;
        }

        let box_style = style.get_box();
        if !box_style.transform.0.is_empty()
            || !matches!(box_style.rotate, Rotate::None)
            || !matches!(box_style.scale, Scale::None)
            || !matches!(box_style.translate, Translate::None)
        {
            return true;
        }

        if self.applies_atomic_paint_effect() {
            return true;
        }

        if style.get_box().isolation == Isolation::Isolate {
            return true;
        }

        if style.get_effects().mix_blend_mode != style::computed_values::mix_blend_mode::T::Normal {
            return true;
        }
        // TODO: contain

        false
    }

    /// Whether this node's styles apply an atomic paint effect (opacity, filter,
    /// clip-path, mask) to its subtree.
    pub(crate) fn applies_atomic_paint_effect(&self) -> bool {
        use style::values::computed::basic_shape::ClipPath;
        use style::values::generics::image::GenericImage;

        let Some(style) = self.primary_styles() else {
            return false;
        };

        if style.clone_opacity() != 1.0 {
            return true;
        }

        let effects = style.get_effects();
        if !effects.filter.0.is_empty() {
            return true;
        }

        if !matches!(style.get_clip_path(), ClipPath::None) {
            return true;
        }

        style
            .get_svg()
            .mask_image
            .0
            .iter()
            .any(|image| !matches!(image, GenericImage::None))
    }

    /// Walks the box painted at this node's position, collecting the boxes under
    /// an (x, y) point relative to this node's top-left corner into `collector`.
    /// The walk follows paint order, so the topmost box is collected first, and
    /// it stops early only when the collector asks for one hit.
    ///
    /// Hit testing may run between a DOM mutation and the next `resolve`, so the
    /// paint lists and inline layouts it walks can still name nodes the mutation
    /// dropped; those are skipped.
    pub fn hit(&self, x: f32, y: f32, scale: f64) -> Option<HitResult> {
        let mut collector = HitCollector::first();
        self.hit_inner(x, y, scale, &mut collector);
        collector.into_hits().pop()
    }

    /// [`hit`](Self::hit), walking the whole paint order and also resolving the
    /// innermost overlay scrollbar thumb under the point (so thumb hit-testing
    /// shares the exact coordinate handling — transforms included — of every
    /// other hit test).
    pub(crate) fn hit_inner(&self, x: f32, y: f32, scale: f64, collector: &mut HitCollector) {
        use style::computed_values::pointer_events::T as PointerEvents;
        use style::computed_values::visibility::T as Visibility;

        // Don't hit on visbility:hidden elements
        if let Some(style) = self.primary_styles() {
            if matches!(
                style.clone_visibility(),
                Visibility::Hidden | Visibility::Collapse
            ) {
                return;
            }
        }

        // pointer-events:none makes this element transparent to hits, but its
        // descendants are still tested (one may restore pointer-events:auto).
        let pointer_events_none = self
            .primary_styles()
            .is_some_and(|style| style.clone_pointer_events() == PointerEvents::None);

        let mut x = x - self.final_layout().location.x;
        let mut y = y - self.final_layout().location.y;

        if let Some(t) = self.transform().as_deref() {
            let p = t.inverse() * kurbo::Point::new(x as f64 * scale, y as f64 * scale);
            // A non-invertible transform hides the entire subtree from hit testing.
            if !p.is_finite() {
                return;
            }
            x = (p.x / scale) as f32;
            y = (p.y / scale) as f32;
        }
        // The transform moves the box, and its scrolling moves the content within it.
        x += self.scroll_offset().x as f32;
        y += self.scroll_offset().y as f32;

        let size = self.final_layout().size;
        let matches_self = !(x < self.scroll_offset().x as f32
            || x > size.width + self.scroll_offset().x as f32
            || y < self.scroll_offset().y as f32
            || y > size.height + self.scroll_offset().y as f32);

        let layout = self.final_layout();
        let overflow_rect = layout.scrollable_overflow_rect;
        // Not `layout_style()`: hit testing also reaches elements that have no computed styles
        // yet (a pointer event before the first resolve). Those count as left-to-right.
        let is_rtl = self.primary_styles().is_some_and(|style| {
            style.clone_direction() == style::computed_values::direction::T::Rtl
        });
        let (gutter_left, gutter_top) = (is_rtl, false);
        #[cfg(feature = "writing-mode")]
        let (gutter_left, gutter_top) = {
            let wm = self.layout_data().writing_mode;
            if wm.swaps_axes() {
                (wm.block_left_is_end(), wm.direction().is_rtl())
            } else {
                (gutter_left, gutter_top)
            }
        };
        let client_x = layout.border.left
            + if gutter_left {
                layout.scrollbar_size.width
            } else {
                0.0
            };
        let client_y = layout.border.top
            + if gutter_top {
                layout.scrollbar_size.height
            } else {
                0.0
            };
        let matches_content = !(x < overflow_rect.left() + client_x
            || x > overflow_rect.right() + client_x
            || y < overflow_rect.top() + client_y
            || y > overflow_rect.bottom() + client_y);

        let matches_hoisted_content = match &self.stacking_context {
            Some(sc) => {
                // Both the point (after the scroll adjustment above) and the
                // bbox are in this node's unscrolled content coordinates.
                let bbox = sc.hoisted_content_bbox(self.tree(), self.id, scale);
                x >= bbox.left && x <= bbox.right && y >= bbox.top && y <= bbox.bottom
            }
            None => false,
        };

        // `scrollable_overflow` is stored in device (scaled) pixels, whereas the
        // coordinates here are in CSS pixels, so unscale it before comparing.
        let overflow = *self.scrollable_overflow();

        let matches_overflow = x >= (overflow.x0 / scale) as f32
            && x <= (overflow.x1 / scale) as f32
            && y >= (overflow.y0 / scale) as f32
            && y <= (overflow.y1 / scale) as f32;

        let is_root_element = self.is_root_element();

        if !is_root_element
            && !matches_self
            && !matches_content
            && !matches_hoisted_content
            && !matches_overflow
        {
            return;
        }

        // Descendants overwrite, so the innermost scroll container's thumb
        // wins. Thumb coords are border-box relative (unscrolled).
        // A box with no area cannot receive a hit itself: a zero-height
        // block's top edge still matches the inclusive bottom-edge test, so
        // `elementFromPoint` would otherwise name a box that paints nothing
        // (and, at the viewport origin, `head`).
        let has_area = size.width > 0.0 && size.height > 0.0;

        if matches_self
            && has_area
            && let Some(sb) = self.scrollbar_at_local(
                (x - self.scroll_offset().x as f32) as f64,
                (y - self.scroll_offset().y as f32) as f64,
            )
        {
            collector.scrollbar = Some(sb);
        }

        // Text clusters and callers of the returned coordinates work in the
        // inline root's content box, but embedded boxes store border-box
        // relative locations like every other child; apply the offset only
        // where content-box coordinates are wanted, or atomic inlines in a
        // padded inline root are hit one padding down and right of where
        // they are painted.
        let content_box_offset = if self.flags.is_inline_root() {
            taffy::Point {
                x: self.final_layout().padding.left + self.final_layout().border.left,
                y: self.final_layout().padding.top + self.final_layout().border.top,
            }
        } else {
            taffy::Point { x: 0.0, y: 0.0 }
        };

        // Positive z_index hoisted children
        if matches_hoisted_content {
            if let Some(hoisted) = &self.stacking_context {
                for hoisted_child in hoisted.pos_z_hoisted_children().rev() {
                    let Some(child) = self.tree().get(hoisted_child.node_id) else {
                        continue;
                    };
                    let pos = hoisted_child.position(self.tree(), self.id);
                    let x = x - pos.x;
                    let y = y - pos.y;
                    child.hit_inner(x, y, scale, collector);
                    if collector.done() {
                        return;
                    }
                }
            }
        }

        // Children in paint order, topmost first
        for child_id in self.paint_children.borrow().iter().flatten().rev() {
            let Some(child) = self.tree().get(*child_id) else {
                continue;
            };
            let child_position = child.position();
            let mut child_x = x;
            let mut child_y = y;
            if child_position.is_absolutely_positioned() {
                // Fixed-position children of the root element are positioned
                // against the viewport and do not scroll with it. (A fixed box
                // whose containing block is a transformed ancestor scrolls with
                // that ancestor like any other out-of-flow box.)
                if child_position == Position::Fixed && self.is_root_element() {
                    child_x -= self.scroll_offset().x as f32;
                    child_y -= self.scroll_offset().y as f32;
                    let viewport_scroll = self.tree().viewport_scroll();
                    child_x -= viewport_scroll.x as f32;
                    child_y -= viewport_scroll.y as f32;
                }
            } else if let Some(offset) = child.lifted_paint_offset(self.id) {
                child_x -= offset.x;
                child_y -= offset.y;
            }
            child.hit_inner(child_x, child_y, scale, collector);
            if collector.done() {
                return;
            }
        }

        // Negative z_index hoisted children
        if matches_hoisted_content {
            if let Some(hoisted) = &self.stacking_context {
                for hoisted_child in hoisted.neg_z_hoisted_children().rev() {
                    let Some(child) = self.tree().get(hoisted_child.node_id) else {
                        continue;
                    };
                    let pos = hoisted_child.position(self.tree(), self.id);
                    let x = x - pos.x;
                    let y = y - pos.y;
                    child.hit_inner(x, y, scale, collector);
                    if collector.done() {
                        return;
                    }
                }
            }
        }

        // Line boxes are clipped to the padding box on axes where overflow is not visible.
        let clips_point = self.primary_styles().is_some_and(|style| {
            let x = x - self.scroll_offset().x as f32;
            let y = y - self.scroll_offset().y as f32;
            (style.clone_overflow_x() != Overflow::Visible
                && (x < layout.border.left || x > size.width - layout.border.right))
                || (style.clone_overflow_y() != Overflow::Visible
                    && (y < layout.border.top || y > size.height - layout.border.bottom))
        });

        // Inline children
        if self.flags.is_inline_root() {
            let x = x - content_box_offset.x;
            let y = y - content_box_offset.y;
            let element_data = &self.element_data().unwrap();
            if let Some(ild) = element_data.inline_layout_data.as_ref() {
                // https://drafts.csswg.org/cssom-view/#dom-document-elementfrompoint
                if !clips_point
                    && let Some((node_id, _)) =
                        self.inline_box_at(ild, self.content_box_point_to_line(x, y))
                {
                    if let Some(text_node) = self.tree().get(node_id)
                        && !text_node.primary_styles().is_some_and(|style| {
                            style.clone_pointer_events() == PointerEvents::None
                        })
                    {
                        collector.push(HitResult {
                            node_id,
                            x,
                            y,
                            is_text: true,
                        });
                        if collector.done() {
                            return;
                        }
                    }
                }
            }
        }

        // Self (this node)
        if matches_self && has_area && !pointer_events_none {
            collector.push(HitResult {
                node_id: self.id,
                x: x - content_box_offset.x,
                y: y - content_box_offset.y,
                is_text: false,
            });
        }
    }

    /// The inline box whose text is at `point`, in the axes of the lines of this inline root,
    /// and how far relative positioning moved it there. A relatively positioned box is painted
    /// over the text it is moved onto.
    fn inline_box_at(
        &self,
        text_layout: &super::TextLayout,
        point: taffy::Point<f32>,
    ) -> Option<(NodeId, taffy::Point<f32>)> {
        let layout = &text_layout.layout;
        let scale = layout.scale();
        text_layout
            .relative_inlines
            .iter()
            .rev()
            .map(|inline| inline.offset)
            .chain([taffy::Point::ZERO])
            .find_map(|offset| {
                let x = (point.x - offset.x) * scale;
                let y = (point.y - offset.y - text_layout.block_offset) * scale;
                if !(0.0..=layout.height()).contains(&y) {
                    return None;
                }
                let (cluster, _side) = Cluster::from_point_exact(layout, x, y)?;
                let node_id = cluster.style().brush.id;
                let node = self.tree().get(node_id)?;
                (text_layout.relative_offset(node) == offset).then_some((node_id, offset))
            })
    }

    /// Find the inline root ancestor of this node (or self if this is an inline root).
    /// Returns None if no inline root ancestor exists. A node whose box is gone keeps the
    /// key of the anonymous block that held it, which resolves to nothing once freed.
    pub fn inline_root_ancestor(&self) -> Option<&Node> {
        let mut node = self;
        loop {
            if node.flags.is_inline_root() {
                return Some(node);
            }
            let id = node.layout_parent.get()?;
            node = self.tree().get(id)?;
        }
    }

    /// Get the text byte offset at a given point, using coordinates already transformed
    /// to be relative to this inline root's content box.
    /// Returns Some(byte_offset) if the point hits text, None otherwise.
    pub fn text_offset_at_point(&self, x: f32, y: f32) -> Option<usize> {
        if !self.flags.is_inline_root() {
            return None;
        }

        let element_data = self.element_data()?;
        let inline_layout = element_data.inline_layout_data.as_ref()?;
        let layout = &inline_layout.layout;
        let scale = layout.scale();
        let point = self.content_box_point_to_line(x, y);
        let moved = self
            .inline_box_at(inline_layout, point)
            .map_or(taffy::Point::ZERO, |(_, offset)| offset);
        let (x, y) = (
            point.x - moved.x,
            point.y - moved.y - inline_layout.block_offset,
        );

        // Use Parley's cluster hit testing (from_point is more forgiving than from_point_exact)
        let (cluster, side) = Cluster::from_point(layout, x * scale, y * scale)?;

        // Determine byte offset based on which side of the cluster was clicked
        // For LTR text: left side = start of cluster, right side = end of cluster
        // For RTL text: left side = end of cluster, right side = start of cluster
        // Also, explicit line breaks should always use start to avoid cursor appearing on next line
        let is_leading = side == ClusterSide::Left;
        let offset = if cluster.is_rtl() {
            if is_leading {
                cluster.text_range().end
            } else {
                cluster.text_range().start
            }
        } else {
            // LTR text
            if is_leading || cluster.is_line_break() == Some(BreakReason::Explicit) {
                cluster.text_range().start
            } else {
                cluster.text_range().end
            }
        };

        Some(offset)
    }

    /// Whether this node is a non-atomic inline element: one that has no layout box of its
    /// own because it is flattened into the containing inline root's text layout as a style
    /// span.
    pub fn is_non_atomic_inline(&self) -> bool {
        let Some(element) = self.element_data() else {
            return false;
        };
        if self.flags.is_inline_root() || crate::layout::replaced::is_replaced_box(element) {
            return false;
        }
        self.primary_styles().is_some_and(|styles| {
            let display = styles.clone_display();
            display.outside() == DisplayOutside::Inline && display.inside() == DisplayInside::Flow
        })
    }

    /// The node whose box this node's `Layout.location` is relative to: the
    /// `oof_containing_block` for a hoisted out-of-flow box, otherwise the
    /// `layout_parent`.
    pub fn containing_block(&self) -> Option<NodeId> {
        self.oof_containing_block
            .get()
            .or_else(|| self.layout_parent.get())
    }

    /// Computes the Document-relative coordinates of the `Node`
    pub fn absolute_position(&self, x: f32, y: f32) -> crate::util::Point<f32> {
        let x = x + self.final_layout().location.x - self.scroll_offset().x as f32;
        let y = y + self.final_layout().location.y - self.scroll_offset().y as f32;

        // Recurse up the positioning hierarchy
        self.containing_block()
            .map(|i| self.with(i).absolute_position(x, y))
            .unwrap_or(crate::util::Point { x, y })
    }

    /// Whether this node can act as an [`offset_parent`](Self::offset_parent)
    /// (<https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetparent>): a
    /// containing block for absolutely-positioned descendants, the body
    /// element, or, for an element whose own `position` is static, a `td`,
    /// `th`, or `table` ancestor.
    ///
    /// `static_element` is the queried element's computed `position`, which the
    /// last rule depends on. `in_fixed_containing_block` restricts the answer
    /// to ancestors that establish a containing block for `position: fixed`.
    pub(crate) fn is_offset_parent(
        &self,
        static_element: bool,
        in_fixed_containing_block: bool,
    ) -> bool {
        let claims = self.containing_block_claims();
        if in_fixed_containing_block {
            return claims.fixed;
        }
        claims.absolute
            || self.is_html_body()
            || (static_element
                && (self.data.is_element_with_tag_name(&local_name!("td"))
                    || self.data.is_element_with_tag_name(&local_name!("th"))
                    || self.data.is_element_with_tag_name(&local_name!("table"))))
    }

    /// Which out-of-flow descendants this node's computed style contains.
    ///
    /// Transforms and containment do not apply to non-atomic inline boxes, so
    /// those use [`stylo_taffy::convert::inline_containing_block_claims`]
    /// (<https://drafts.csswg.org/css-transforms-1/#transformable-element>).
    fn containing_block_claims(&self) -> taffy::ContainingBlockClaims {
        let Some(styles) = self.primary_styles() else {
            return taffy::ContainingBlockClaims {
                absolute: false,
                fixed: false,
            };
        };
        if self.is_non_atomic_inline() {
            stylo_taffy::convert::inline_containing_block_claims(&styles)
        } else {
            stylo_taffy::convert::containing_block_claims(&styles)
        }
    }

    /// The ancestors of this node in the flat tree, nearest first.
    ///
    /// `offsetParent` walks flat-tree ancestors rather than DOM or layout
    /// ancestors, so it crosses shadow-root and slot boundaries
    /// (<https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetparent>).
    fn flat_ancestors(&self) -> impl Iterator<Item = &Node> + '_ {
        std::iter::successors(self.flat_parent().map(|id| self.with(id)), |node| {
            node.flat_parent().map(|id| node.with(id))
        })
    }

    /// Whether this node's computed `position` is `static`. A `td`, `th`, or
    /// `table` ancestor is an offset parent only for such an element
    /// (<https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetparent>).
    pub(crate) fn is_statically_positioned(&self) -> bool {
        self.primary_styles()
            .is_none_or(|styles| styles.get_box().position == Position::Static)
    }

    /// Whether this node is a non-positioned `body` element. When such an element is the
    /// `offsetParent`, `offsetLeft`/`offsetTop` are measured from the initial containing
    /// block origin rather than from the `body`'s padding edge.
    pub(crate) fn is_static_body(&self) -> bool {
        self.is_html_body()
            && self
                .primary_styles()
                .is_some_and(|styles| styles.get_box().position == Position::Static)
    }

    fn is_html_body(&self) -> bool {
        self.data.is_element_with_tag_name(&local_name!("body"))
    }

    /// The nearest ancestor that is an offset parent, as in CSSOM View's
    /// `offsetParent`
    /// (<https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetparent>).
    pub fn offset_parent(&self) -> Option<&Node> {
        if !self.has_boxes() || self.is_root_element() || self.is_html_body() {
            return None;
        }
        let position = self.primary_styles()?.get_box().position;
        let in_fixed_containing_block = position == Position::Fixed
            && self
                .flat_ancestors()
                .any(|ancestor| ancestor.containing_block_claims().fixed);
        if position == Position::Fixed && !in_fixed_containing_block {
            return None;
        }
        let static_element = position == Position::Static;
        self.flat_ancestors()
            .find(|ancestor| ancestor.is_offset_parent(static_element, in_fixed_containing_block))
    }

    /// The per-line-box fragment boxes of a non-atomic inline element, in CSS pixels relative
    /// to the border box of its inline root.
    ///
    /// Returns `None` for nodes that have their own layout box.
    pub fn inline_fragment_boxes(&self) -> Option<impl Iterator<Item = taffy::Rect<f32>> + '_> {
        use parley::PositionedLayoutItem;

        if !self.is_non_atomic_inline() {
            return None;
        }

        let inline_root = self.inline_root_ancestor()?;
        let inline_layout = inline_root.element_data()?.inline_layout_data.as_ref()?;
        let layout = &inline_layout.layout;

        // Walk up the flat tree from `id` to check whether it is (or is inside) the
        // target node, stopping at the inline root. A shadow host's boxes come from its
        // shadow tree, which has no DOM parent link to the host
        // (<https://drafts.csswg.org/css-scoping-1/#flat-tree>).
        let inline_root_id = inline_root.id;
        let is_in_target = move |mut id: NodeId| -> bool {
            loop {
                if id == self.id {
                    return true;
                }
                if id == inline_root_id {
                    return false;
                }
                match self.with(id).flat_parent() {
                    Some(parent) => id = parent,
                    None => return false,
                }
            }
        };

        let to_border_box = self.line_rect_to_border_box(inline_root, inline_layout);

        fn union(acc: &mut Option<taffy::Rect<f32>>, left: f32, top: f32, right: f32, bottom: f32) {
            *acc = Some(match *acc {
                Some(rect) => taffy::Rect {
                    left: rect.left.min(left),
                    top: rect.top.min(top),
                    right: rect.right.max(right),
                    bottom: rect.bottom.max(bottom),
                },
                None => taffy::Rect {
                    left,
                    top,
                    right,
                    bottom,
                },
            });
        }

        // One rect per line box: the union of all of the target's fragments on that line
        let line_fragment = move |line: parley::Line<'_, super::TextBrush>| {
            let line_metrics = line.metrics();
            let mut line_rect: Option<taffy::Rect<f32>> = None;

            for item in line.items() {
                match item {
                    PositionedLayoutItem::GlyphRun(glyph_run) => {
                        if !is_in_target(glyph_run.style().brush.id) {
                            continue;
                        }
                        let x0 = glyph_run.offset();
                        let x1 = x0 + glyph_run.advance();
                        // Use the line box's block extent rather than the
                        // run's font ascent/descent: fonts with small
                        // typographic metrics would otherwise produce rects
                        // that clip the rendered glyphs. This matches the
                        // geometry used for text selection highlights.
                        let y0 = line_metrics.block_min_coord;
                        let y1 = line_metrics.block_max_coord;
                        union(&mut line_rect, x0, y0, x1, y1);
                    }
                    PositionedLayoutItem::InlineBox(inline_box) => {
                        if !is_in_target(NodeId::from_u64(inline_box.id)) {
                            continue;
                        }
                        let x0 = inline_box.x;
                        // An inline box's fragment covers the line box's block
                        // extent, not the atomic child's own box: an
                        // `inline-block` taller than the line does not make
                        // its wrapping inline's client rect that tall
                        // (<https://drafts.csswg.org/css2/#inline-box-height>,
                        // <https://drafts.csswg.org/cssom-view/#dom-element-getclientrects>).
                        let y0 = line_metrics.block_min_coord;
                        let y1 = line_metrics.block_max_coord;
                        union(&mut line_rect, x0, y0, x0 + inline_box.width, y1);
                    }
                }
            }

            line_rect.map(to_border_box)
        };
        let mut fragments = layout.lines().filter_map(line_fragment).peekable();

        // A box with no content still has one fragment, with no advance.
        let empty = match fragments.peek() {
            Some(_) => None,
            None => inline_layout.empty_inline_position(is_in_target),
        }
        .map(|(x, top, bottom)| {
            to_border_box(taffy::Rect {
                left: x,
                top,
                right: x,
                bottom,
            })
        });
        Some(fragments.chain(empty))
    }

    /// Maps a rect in the layout units of `inline_layout`, which is `inline_root`'s, to where
    /// this node is drawn, in CSS px from the root's border box.
    fn line_rect_to_border_box<'a>(
        &'a self,
        inline_root: &'a Node,
        inline_layout: &'a super::TextLayout,
    ) -> impl Fn(taffy::Rect<f32>) -> taffy::Rect<f32> + Copy + 'a {
        let root_layout = self.physical_unrounded_layout(inline_root);
        let content_box_inset = root_layout.padding + root_layout.border;
        let content_box_width = root_layout.content_box_width();
        let scale = inline_layout.layout.scale();
        let block_offset = inline_layout.block_offset;
        let relative = inline_layout.relative_offset(self);
        move |line_relative: taffy::Rect<f32>| {
            let rect = inline_root.line_rect_to_content_box(
                taffy::Rect {
                    left: relative.x + line_relative.left / scale,
                    top: relative.y + block_offset + line_relative.top / scale,
                    right: relative.x + line_relative.right / scale,
                    bottom: relative.y + block_offset + line_relative.bottom / scale,
                },
                content_box_width,
            );
            taffy::Rect {
                left: content_box_inset.left + rect.left,
                top: content_box_inset.top + rect.top,
                right: content_box_inset.left + rect.right,
                bottom: content_box_inset.top + rect.bottom,
            }
        }
    }

    /// The inline root whose layout holds the text of this text node.
    pub fn text_inline_root(&self) -> Option<&Node> {
        self.with(self.layout_parent.get()?).inline_root_ancestor()
    }

    /// The boxes of the part of this text node between the byte offsets `source` of its text,
    /// one for each run of it that is contiguous on a line, in CSS px from the border box of
    /// [`text_inline_root`](Self::text_inline_root). An empty `source` gives the box of the
    /// caret at that offset.
    /// <https://drafts.csswg.org/cssom-view/#dom-range-getclientrects>
    pub fn text_fragment_boxes(&self, source: Range<usize>) -> Vec<taffy::Rect<f32>> {
        let Some(inline_root) = self.text_inline_root() else {
            return Vec::new();
        };
        let Some(inline_layout) = inline_root
            .element_data()
            .and_then(|element| element.inline_layout_data.as_deref())
        else {
            return Vec::new();
        };
        let map = &inline_layout.offset_map;
        let node = self.id.as_u64();
        let (Some(whole), Some(start), Some(end)) = (
            map.layout_range(node),
            map.layout_offset(node, source.start),
            map.layout_offset(node, source.end),
        ) else {
            return Vec::new();
        };
        let collapsed = source.is_empty();
        if whole.start == whole.end || (!collapsed && start >= end) {
            return Vec::new();
        }
        let to_border_box = self.line_rect_to_border_box(inline_root, inline_layout);
        let mut boxes = Vec::new();
        for line in inline_layout.layout.lines() {
            let baseline = line.metrics().baseline;
            let line_text = line.text_range();
            let visible_end = inline_layout.end_without_hanging_spaces(line_text.clone());
            // A caret sits after the character before it, not before the one after it, at the
            // end of the node's text and in the spaces that hang at the end of a line.
            let (caret, caret_after) = if start >= whole.end {
                (whole.end, true)
            } else if line_text.contains(&start) && start >= visible_end {
                (visible_end, true)
            } else {
                (start, false)
            };
            let holds_selection = |cluster: Range<usize>| {
                if !collapsed {
                    cluster.start < end.min(visible_end) && cluster.end > start
                } else if caret_after {
                    cluster.start < caret && cluster.end >= caret
                } else {
                    cluster.contains(&caret)
                }
            };
            let mut current: Option<(taffy::Rect<f32>, bool)> = None;
            let mut previous_run = None;
            for item in line.items() {
                let parley::PositionedLayoutItem::GlyphRun(glyph_run) = item else {
                    continue;
                };
                let run = glyph_run.run();
                if previous_run.replace(run.index()) == Some(run.index()) {
                    continue;
                }
                let metrics = run.font_metrics();
                let is_rtl = run.is_rtl();
                let mut x = glyph_run.offset();
                for cluster in run.visual_clusters() {
                    let left = x;
                    x += cluster.advance();
                    if !holds_selection(cluster.text_range()) {
                        continue;
                    }
                    let (left, right) = match (collapsed, caret_after != is_rtl) {
                        (false, _) => (left, x),
                        (true, false) => (left, left),
                        (true, true) => (x, x),
                    };
                    let rect = taffy::Rect {
                        left,
                        right,
                        top: baseline - metrics.ascent,
                        bottom: baseline + metrics.descent,
                    };
                    match &mut current {
                        Some((open, open_rtl))
                            if *open_rtl == is_rtl && (open.right - rect.left).abs() < 0.5 =>
                        {
                            open.right = rect.right;
                            open.top = open.top.min(rect.top);
                            open.bottom = open.bottom.max(rect.bottom);
                        }
                        _ => {
                            boxes.extend(current.replace((rect, is_rtl)).map(|(open, _)| open));
                        }
                    }
                }
            }
            boxes.extend(current.map(|(open, _)| open));
        }
        boxes.into_iter().map(to_border_box).collect()
    }

    /// Whether the lines of this inline root run down the page, and if so
    /// whether they stack from its right edge
    /// (<https://drafts.csswg.org/css-writing-modes-4/#block-flow>).
    pub fn vertical_lines(&self) -> Option<VerticalLines> {
        #[cfg(feature = "writing-mode")]
        {
            let wm = self.layout_data().writing_mode;
            wm.swaps_axes().then(|| {
                if wm.block_left_is_end() {
                    VerticalLines::FromRight
                } else {
                    VerticalLines::FromLeft
                }
            })
        }
        #[cfg(not(feature = "writing-mode"))]
        None
    }

    /// Maps a rect in the axes of this inline root's lines (x along a line, y
    /// across the lines) to its content box, `content_box_width` wide.
    fn line_rect_to_content_box(
        &self,
        rect: taffy::Rect<f32>,
        content_box_width: f32,
    ) -> taffy::Rect<f32> {
        let (left, right) = match self.vertical_lines() {
            None => return rect,
            Some(VerticalLines::FromLeft) => (rect.top, rect.bottom),
            Some(VerticalLines::FromRight) => (
                content_box_width - rect.bottom,
                content_box_width - rect.top,
            ),
        };
        taffy::Rect {
            left,
            right,
            top: rect.left,
            bottom: rect.right,
        }
    }

    /// Maps a point in this inline root's content box to the axes of its lines.
    fn content_box_point_to_line(&self, x: f32, y: f32) -> taffy::Point<f32> {
        match self.vertical_lines() {
            None => taffy::Point { x, y },
            Some(VerticalLines::FromLeft) => taffy::Point { x: y, y: x },
            Some(VerticalLines::FromRight) => taffy::Point {
                x: y,
                y: self.final_layout().content_box_width() - x,
            },
        }
    }

    /// This node's layout in physical coordinates before pixel rounding.
    ///
    /// `unrounded_layout` is written in the writing mode of the box that placed
    /// the node, so a vertical placer's coordinates are transposed and mirrored
    /// (see `physicalise_and_round_layout`). Those nodes use the rounded
    /// physical layout, which is already in physical coordinates.
    fn physical_unrounded_layout(&self, node: &Node) -> taffy::Layout {
        #[cfg(feature = "writing-mode")]
        let vertical_placer = node
            .containing_block()
            .is_some_and(|parent| self.with(parent).layout_data().writing_mode.is_vertical());
        #[cfg(not(feature = "writing-mode"))]
        let vertical_placer = false;
        if vertical_placer {
            *node.final_layout()
        } else {
            *node.unrounded_layout()
        }
    }

    /// CSSOM View's `offsetLeft`/`offsetTop`: the offset of this node's border box from the
    /// padding edge of its [`offset_parent`](Self::offset_parent).
    pub fn offset_top_left(&self) -> crate::util::Point<f32> {
        let mut x = 0.0;
        let mut y = 0.0;
        let mut current = self;
        let static_element = self.is_statically_positioned();

        // Non-atomic inlines have no layout box of their own: start from the first
        // fragment box (relative to the inline root's border box) and continue the
        // walk from the inline root.
        if let Some(mut fragments) = self.inline_fragment_boxes() {
            if let Some(first) = fragments.next() {
                x += first.left;
                y += first.top;
            }
            let Some(inline_root) = self.inline_root_ancestor() else {
                return crate::util::Point { x, y };
            };
            if inline_root.is_offset_parent(static_element, false) && !inline_root.is_static_body()
            {
                let border = self.physical_unrounded_layout(inline_root).border;
                return crate::util::Point {
                    x: x - border.left,
                    y: y - border.top,
                };
            }
            current = inline_root;
        }

        // The walk is unrounded: CSSOM View rounds the final offset, so a
        // fractional position must survive until then (a `zoom: 0.5` box at
        // y = 5.5 reports 11, not 12).
        loop {
            let layout = self.physical_unrounded_layout(current);
            x += layout.location.x;
            y += layout.location.y;

            let Some(parent_id) = current.containing_block() else {
                break;
            };
            let parent = self.with(parent_id);
            if parent.is_offset_parent(static_element, false) && !parent.is_static_body() {
                let border = self.physical_unrounded_layout(parent).border;
                let (mut border_x, mut border_y) = (border.left, border.top);
                // A table with captions is the wrapper box, whose content starts
                // at the first caption; the element's own layout is the grid
                // inside it. Measure from the wrapper's padding edge, which has
                // no border of its own.
                if let Some((grid_offset, _)) = parent.table_wrapper() {
                    x += grid_offset.x;
                    y += grid_offset.y;
                    border_x = 0.0;
                    border_y = 0.0;
                }
                x -= border_x;
                y -= border_y;
                break;
            }
            current = parent;
        }
        crate::util::Point { x, y }
    }

    /// CSSOM View's `clientWidth`: the width of the padding box (border box minus
    /// borders and scrollbar)
    pub fn client_width(&self) -> f32 {
        let layout = self.final_layout();
        layout.size.width - layout.border.left - layout.border.right - layout.scrollbar_size.width
    }

    /// CSSOM View's `clientHeight`: the height of the padding box (border box minus
    /// borders and scrollbar)
    pub fn client_height(&self) -> f32 {
        let layout = self.final_layout();
        layout.size.height - layout.border.top - layout.border.bottom - layout.scrollbar_size.height
    }

    /// CSSOM View's `scrollWidth`: the width of the node's content, including
    /// content not visible due to overflow
    pub fn scroll_width(&self) -> f32 {
        self.cssom_scroll_size().width
    }

    /// CSSOM View's `scrollHeight`: the height of the node's content, including
    /// content not visible due to overflow
    pub fn scroll_height(&self) -> f32 {
        self.cssom_scroll_size().height
    }

    fn cssom_scroll_size(&self) -> taffy::Size<f32> {
        let layout = self.final_layout();
        if self.primary_styles().is_none() {
            return taffy::Size {
                width: self.client_width() + layout.scroll_width(),
                height: self.client_height() + layout.scroll_height(),
            };
        }
        let overflow = taffy::CoreStyle::overflow(&self.layout_style());
        if overflow.x.is_scroll_container() || overflow.y.is_scroll_container() {
            return taffy::Size {
                width: self.client_width() + layout.scroll_width(),
                height: self.client_height() + layout.scroll_height(),
            };
        }

        // Non-scroll containers retain both sides for propagation and hit testing, but do not
        // carry scroll-origin flags. CSSOM still measures their scrolling area from its origin.
        let mut inline = false;
        let mut block = false;
        let mut vertical = false;
        if let Some(style) = self.primary_styles() {
            let wm = style.writing_mode;
            inline = wm.direction().is_rtl();
            block = wm.block_left_is_end();
            vertical = wm.swaps_axes();
            if self.display_style().is_some_and(|display| {
                matches!(
                    display.inside(),
                    DisplayInside::Flex | DisplayInside::WebkitBox
                )
            }) {
                let position = style.get_position();
                let row = matches!(
                    position.flex_direction,
                    FlexDirection::Row | FlexDirection::RowReverse
                );
                let reverse = matches!(
                    position.flex_direction,
                    FlexDirection::RowReverse | FlexDirection::ColumnReverse
                );
                let wrap_reverse = position
                    .flex_wrap
                    .contains(style::values::computed::FlexWrap::WRAP_REVERSE);
                inline ^= if row { reverse } else { wrap_reverse };
                block ^= if row { wrap_reverse } else { reverse };
            }
        }
        let (reverse_x, reverse_y) = if vertical {
            (block, inline)
        } else {
            (inline, block)
        };
        let overflow = layout.scrollable_overflow_rect;
        taffy::Size {
            width: if reverse_x {
                self.client_width() - overflow.left()
            } else {
                self.client_width().max(overflow.right())
            },
            height: if reverse_y {
                self.client_height() - overflow.top()
            } else {
                self.client_height().max(overflow.bottom())
            },
        }
    }

    /// Signed CSSOM scroll offsets, with zero at the initial scroll position.
    pub(crate) fn scroll_range(&self) -> (crate::Point<f64>, crate::Point<f64>) {
        let layout = self.final_layout();
        let reversed = layout.scrollable_overflow_rect.is_reversed();
        let width = layout.scroll_width() as f64;
        let height = layout.scroll_height() as f64;
        (
            crate::Point {
                x: if reversed.x { -width } else { 0.0 },
                y: if reversed.y { -height } else { 0.0 },
            },
            crate::Point {
                x: if reversed.x { 0.0 } else { width },
                y: if reversed.y { 0.0 } else { height },
            },
        )
    }

    /// The grid box's offset inside the table wrapper box and the wrapper's
    /// size, when this node is a table with captions.
    ///
    /// A table element's box is the wrapper box, which holds the caption boxes
    /// and the grid. Blitz stores the grid's box as the element's own layout, so
    /// CSSOM View's client and offset metrics read the wrapper from here
    /// (<https://drafts.csswg.org/css-tables-3/#table-wrapper-box>).
    pub fn table_wrapper(&self) -> Option<(taffy::Point<f32>, taffy::Size<f32>)> {
        let table = self.element_data()?.table_root.as_ref()?;
        if table.captions.is_empty() {
            return None;
        }
        let grid = *table.grid_layout.borrow();
        let size = *table.wrapper_size.borrow();
        Some((grid?.location, size?))
    }

    /// Whether the node is a scroll container: its `overflow` is not `visible` or `clip` on
    /// at least one axis.
    pub fn is_scroll_container(&self) -> bool {
        self.primary_styles().is_some_and(|styles| {
            let box_style = styles.get_box();
            box_style.overflow_x.is_scrollable() || box_style.overflow_y.is_scrollable()
        })
    }

    /// Whether the node's `overscroll-behavior` stops scroll chaining on each axis.
    /// `contain` and `none` both do, as Blitz draws no overscroll effect.
    pub(crate) fn contains_overscroll(&self) -> crate::Point<bool> {
        use style::values::computed::OverscrollBehavior;
        let contains = |behavior| {
            matches!(
                behavior,
                OverscrollBehavior::Contain | OverscrollBehavior::None
            )
        };
        match self.primary_styles() {
            Some(styles) => crate::Point {
                x: contains(styles.get_box().overscroll_behavior_x),
                y: contains(styles.get_box().overscroll_behavior_y),
            },
            None => crate::Point { x: false, y: false },
        }
    }

    /// Does the node generate any boxes? (e.g. `getClientRects()` returns an empty
    /// list for boxless nodes, such as `display: none`, `display: contents`, or
    /// detached elements)
    ///
    /// A node moved into a `display: none` subtree keeps the style it had, so every
    /// flat tree ancestor is checked and not only the nearest styled one.
    pub fn has_boxes(&self) -> bool {
        if !self.flags.is_in_document() {
            return false;
        }
        // https://drafts.csswg.org/css-scoping-1/#flat-tree — light-DOM nodes not assigned to a slot of a shadow host are not in the flat tree and generate no boxes.
        // https://html.spec.whatwg.org/multipage/rendering.html#replaced-elements — fallback descendants of <canvas> generate no CSS boxes.
        let mut ancestor = self;
        while let Some(dom_parent_id) = ancestor.parent {
            let dom_parent = self.with(dom_parent_id);
            if let Some(elem) = dom_parent.element_data() {
                if elem.shadow_root.is_some() && ancestor.assigned_slot_id().is_none() {
                    return false;
                }
                if elem.name.local == local_name!("canvas") {
                    return false;
                }
            }
            let Some(flat_parent_id) = ancestor.flat_parent() else {
                return false;
            };
            ancestor = self.with(flat_parent_id);
            // https://drafts.csswg.org/css-display-4/#valdef-display-none
            if ancestor
                .display_style()
                .is_some_and(|display| display.is_none())
            {
                return false;
            }
        }
        let mut node = self;
        loop {
            if let Some(display) = node.display_style() {
                return !matches!(
                    display.inside(),
                    style::values::specified::box_::DisplayInside::None
                        | style::values::specified::box_::DisplayInside::Contents
                );
            }
            let Some(parent) = node.flat_parent() else {
                return false;
            };
            node = self.with(parent);
        }
    }

    /// Creates a synthetic click event
    pub fn synthetic_click_event(&self, mods: Modifiers) -> DomEventData {
        DomEventData::Click(self.synthetic_click_event_data(mods))
    }

    pub fn synthetic_click_event_data(&self, mods: Modifiers) -> BlitzPointerEvent {
        let absolute_position = self.absolute_position(0.0, 0.0);
        let x = absolute_position.x + (self.final_layout().size.width / 2.0);
        let y = absolute_position.y + (self.final_layout().size.height / 2.0);

        BlitzPointerEvent {
            id: BlitzPointerId::MOUSE,
            is_primary: true,
            coords: PointerCoords {
                page_x: x,
                page_y: y,

                // TODO: should these be different?
                screen_x: x,
                screen_y: y,
                client_x: x,
                client_y: y,
            },
            mods,
            button: Default::default(),
            buttons: Default::default(),
            details: Default::default(),
            element: Default::default(),
            active_pointers: Default::default(),
        }
    }
}

/// It might be wrong to expose this since what does *equality* mean outside the dom?
impl PartialEq for Node {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for Node {}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // FIXME: update to reflect changes to fields
        f.debug_struct("NodeData")
            .field("parent", &self.parent)
            .field("id", &self.id)
            .field("is_inline_root", &self.flags.is_inline_root())
            .field("children", &self.children)
            .field("layout_children", &self.layout_children.borrow())
            // .field("style", &self.style)
            .field("node", &self.data)
            .field("stylo_element_data", &self.try_stylo_element_data())
            // .field("unrounded_layout", &self.unrounded_layout)
            // .field("final_layout", &self.final_layout)
            .finish()
    }
}

/// Whether a box with `style` is out of flow: Taffy positions it from its containing
/// block's hoisted child list rather than from its parent (`display: none` boxes generate
/// no box and are never hoisted).
pub(crate) fn style_is_out_of_flow(style: &ComputedValues) -> bool {
    let box_style = style.get_box();
    matches!(box_style.position, Position::Absolute | Position::Fixed)
        && !box_style.display.is_none()
}

#[cfg(test)]
mod test {
    use style_dom::ElementState;

    use crate::{Attribute, BaseDocument, DocumentConfig, ElementData, NodeData, qual_name};

    #[test]
    fn create_node_with_disabled_attr() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let node = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("button", html),
            vec![Attribute {
                name: qual_name!("disabled"),
                value: "".into(),
            }],
        ))));
        let node = document.get_node(node).unwrap();

        assert!(
            node.element_state().contains(ElementState::DISABLED),
            "form node is disabled"
        );
        assert!(
            !node.element_state().contains(ElementState::ENABLED),
            "form node is not enabled"
        );
    }

    #[test]
    fn ignore_disabled_attr_content() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let node = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("button", html),
            vec![Attribute {
                name: qual_name!("disabled"),
                value: "false".into(),
            }],
        ))));
        let node = document.get_node(node).unwrap();

        assert!(
            node.element_state().contains(ElementState::DISABLED),
            "form node is disabled"
        );
        assert!(
            !node.element_state().contains(ElementState::ENABLED),
            "form node is not enabled"
        );
    }

    #[test]
    fn create_node_with_ignored_disable() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let node = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("a"),
            vec![Attribute {
                name: qual_name!("disabled"),
                value: "".into(),
            }],
        ))));
        let node = document.get_node(node).unwrap();

        assert!(
            !node.element_state().contains(ElementState::DISABLED),
            "Non form node cannot be disabled"
        );
        assert!(
            !node.element_state().contains(ElementState::ENABLED),
            "Non form node cannot be enabled"
        );
    }

    #[test]
    fn create_empty_enabled_node() {
        let mut document = BaseDocument::new(DocumentConfig::default());
        let node = document.create_node(NodeData::Element(Box::new(ElementData::new(
            qual_name!("button", html),
            vec![],
        ))));
        let node = document.get_node(node).unwrap();

        assert!(
            node.element_state().contains(ElementState::ENABLED),
            "Button should be enabled by default"
        );
    }
}
