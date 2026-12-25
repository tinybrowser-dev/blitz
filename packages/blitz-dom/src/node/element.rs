use blitz_traits::node_id::NodeId;
use cssparser::Parser;
use kurbo::{Affine, Rect as KurboRect};
use linebender_resource_handle::Blob;
use markup5ever::{LocalName, QualName, local_name, ns};
use selectors::matching::QuirksMode;
use std::str::FromStr;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use crate::stylo::PresentationalHints;
use crate::stylo::author_parser_context;
use style::Atom;
use style::properties::{Importance, PropertyDeclaration, PropertyId, SourcePropertyDeclaration};
use style::stylesheets::{DocumentStyleSheet, UrlExtraData};
use style::values::AtomIdent;
use style::values::computed::Display as StyloDisplay;
use style::{
    properties::{PropertyDeclarationBlock, parse_style_attribute},
    servo_arc::Arc as ServoArc,
    shared_lock::{Locked, SharedRwLock},
    stylesheets::CssRuleType,
};
use style_dom::ElementState;
use taffy::{Cache, prelude::Layout};
use thin_vec::ThinVec;
use url::Url;

use super::AtomicSelectorFlags;
use super::stylo_data::StyloData;
#[cfg(feature = "svg")]
use super::svg::SvgImageData;
use super::{Attribute, Attributes};
use crate::layout::table::TableContext;
use crate::node::{TextBrush, TextInputData, TextLayout};
use crate::shadow_host::is_valid_custom_element_name;
use crate::{Document, ExpandedName, nsname};

#[cfg(feature = "custom-widget")]
use super::custom_widget::CustomWidgetData;

macro_rules! local_names {
    ($($name:tt),+) => {
        [$(local_name!($name),)+]
    };
}

pub(crate) fn parse_classes(value: &str) -> ThinVec<Atom> {
    value.split_ascii_whitespace().map(Atom::from).collect()
}

pub struct ElementData {
    /// The elements tag name, namespace and prefix
    pub name: QualName,

    /// The elements id attribute parsed as an atom (if it has one)
    pub id: Option<Atom>,

    /// The elements class attribute split into atoms (empty if it has none).
    /// Kept in sync with `attrs` by `ElementData::new` and the mutator's
    /// `set_attribute`/`remove_attribute`, so selector matching can compare
    /// atoms instead of re-splitting and re-interning the attribute string.
    pub classes: ThinVec<Atom>,

    /// The element's attributes
    pub attrs: Attributes,

    /// Whether the element is focussable
    pub is_focussable: bool,

    /// Whether this element's node document is an HTML document. XML
    /// documents (including XHTML) match attribute names case-sensitively, so
    /// selector matching needs the document's mode, which a detached element
    /// cannot recover from its parent chain
    /// (<https://drafts.csswg.org/selectors-4/#attribute-case>).
    pub in_html_document: bool,

    /// The element's parsed style attribute (used by stylo)
    pub style_attribute: Option<ServoArc<Locked<PropertyDeclarationBlock>>>,

    /// The declaration blocks of the element's presentational hints, built from its
    /// attributes when style matching first asks for them. Cleared when an attribute changes.
    pub(crate) presentational_hints: OnceLock<PresentationalHints>,

    /// Heterogeneous data that depends on the element's type.
    /// For example:
    ///   - The image data for \<img\> elements.
    ///   - The parley Layout for inline roots.
    ///   - The text editor for input/textarea elements
    pub special_data: SpecialElementData,

    pub background_images: ThinVec<Option<ImageResourceData>>,

    pub mask_images: ThinVec<Option<ImageResourceData>>,

    /// The images a `content` value names, fetched because the property makes
    /// them load even when nothing paints them
    /// (<https://drafts.csswg.org/css-content/#content-property>).
    pub content_images: ThinVec<Option<ImageResourceData>>,

    /// Parley text layout (elements with inline inner display mode only)
    pub inline_layout_data: Option<Box<TextLayout>>,

    /// Data associated with display: list-item. Note that this display mode
    /// does not exclude inline_layout_data
    pub list_item_data: Option<Box<ListItemLayout>>,

    /// The element's template contents (\<template\> elements only)
    pub template_contents: Option<NodeId>,

    /// The shadow root this element hosts, if it is a shadow host
    /// (<https://dom.spec.whatwg.org/#dom-element-shadowroot>).
    pub shadow_root: Option<NodeId>,

    /// Current value, checkedness, selectedness, and indeterminate, with the
    /// flags that decide whether a content attribute still drives them.
    pub form_state: FormControlState,

    /// What the element's custom element definition and its `ElementInternals`
    /// set, for a custom element that uses either
    /// (<https://html.spec.whatwg.org/multipage/custom-elements.html#the-elementinternals-interface>).
    pub custom_element: Option<Box<CustomElementState>>,

    /// The registry the element's custom element definition is looked up in
    /// (<https://dom.spec.whatwg.org/#element-custom-element-registry>).
    pub custom_element_registry: CustomElementRegistry,
    // /// Whether the node is a [HTML integration point] (https://html.spec.whatwg.org/multipage/#html-integration-point)
    // pub mathml_annotation_xml_integration_point: bool,

    // ---------------------------------------------------------------------
    // Fields moved from `Node`. These live on the element data so that the
    // `Node` struct itself only carries tree-structure information.
    // ---------------------------------------------------------------------
    /// Style data from stylo, plus a lock guard that allows access to it.
    pub stylo_element_data: StyloData,
    pub selector_flags: AtomicSelectorFlags,
    /// A clone of the document's shared style lock. Set when the owning
    /// [`Node`](super::Node) is constructed.
    pub guard: Option<SharedRwLock>,
    pub element_state: ElementState,
    pub has_snapshot: bool,
    pub snapshot_handled: AtomicBool,
    /// Whether any descendant of this node needs restyling.
    /// Used by Stylo's incremental style traversal to skip unchanged subtrees.
    pub dirty_descendants: AtomicBool,
    /// Whether this node or any of its descendants may carry `RestyleDamage`.
    /// Used by the damage propagation pass to skip unchanged subtrees.
    pub damaged_descendants: AtomicBool,
    /// Whether an animation or transition set has ever been stored for this
    /// element (or its pseudo-elements). Lets Stylo skip the animation lookups
    /// for elements that have never animated.
    pub may_have_animations: AtomicBool,

    // Pseudo element nodes
    pub before: Option<NodeId>,
    pub after: Option<NodeId>,

    /// Detailed layout information from the most recent layout (currently
    /// grid track sizing information for grid containers only). Used by
    /// devtools grid inspection and out-of-flow grid-area positioning.
    pub detailed_layout_info: taffy::DetailedLayoutInfo<Atom>,

    // Taffy layout data:
    pub display_constructed_as: StyloDisplay,
    /// Layout output state (`None` until layout first writes to this node).
    pub layout_data: Option<Box<LayoutData>>,
    pub transform: Option<Box<Affine>>,

    /// Pre-computed table layout data for an element that is a table box
    /// (`display: table`). Table structure is not replaced content, so it
    /// cannot share [`Self::special_data`] with it: a `<canvas>` styled
    /// `display: table` keeps its canvas data.
    pub table_root: Option<Arc<TableContext>>,
}

/// `DEFINED` for a new element, unless it waits for a custom element definition
/// (<https://dom.spec.whatwg.org/#concept-element-defined>).
fn initially_defined(name: &QualName, is: bool) -> ElementState {
    if name.ns == ns!(html) && (is || is_valid_custom_element_name(&name.local)) {
        ElementState::empty()
    } else {
        ElementState::DEFINED
    }
}

/// What a write to a form-control slot does to the spec's dirty flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dirtiness {
    /// Leave the flag alone: an algorithm step, not a change from script or
    /// the user.
    Keep,
    /// Set the flag: the IDL setter or a user interaction changed the value.
    Set,
    /// Clear the flag: the type-change step that reloads the default.
    Clear,
}

/// Live form-control state that is not the content attribute.
///
/// Every slot is authoritative: readers return the slot, never the attribute.
/// The `dirty_*` flags are the spec's dirty flags, so a content attribute
/// change updates a slot only while its flag is clear, and the flag means only
/// what the spec says it means. The shape matters because options and inputs
/// write selectedness and checkedness without dirtying them
/// (<https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-selectedness>,
/// <https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-dirtiness>,
/// <https://html.spec.whatwg.org/multipage/input.html#concept-input-checked>,
/// <https://html.spec.whatwg.org/multipage/input.html#concept-fe-dirty>).
#[derive(Clone, Debug, Default)]
pub struct FormControlState {
    value: String,
    dirty_value: bool,
    checkedness: bool,
    dirty_checkedness: bool,
    selectedness: bool,
    dirty_selectedness: bool,
    indeterminate: bool,
}

/// The custom element registry of an element, a shadow root, or a document
/// (<https://dom.spec.whatwg.org/#element-custom-element-registry>).
///
/// It is relative to the node document, so a node keeps the right registry
/// without being visited when the document changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CustomElementRegistry {
    /// The global registry of the node document. That is null for a document
    /// without a browsing context.
    #[default]
    Global,
    /// Null, until adoption or cloning gives the node a registry.
    Null,
    /// Null, with "keep custom element registry null" set
    /// (<https://dom.spec.whatwg.org/#element-keep-custom-element-registry-null>).
    KeptNull,
    /// A registry made by `new CustomElementRegistry()`, by the number its owner
    /// gave it.
    Scoped(u32),
}

impl CustomElementRegistry {
    /// The registry a child created by the parser inherits from this one
    /// (<https://html.spec.whatwg.org/multipage/custom-elements.html#attr-customelementregistry>).
    pub fn inherited(self) -> Self {
        match self {
            Self::KeptNull => Self::Null,
            other => other,
        }
    }
}

/// The state a custom element gets from its definition and its
/// `ElementInternals`
/// (<https://html.spec.whatwg.org/multipage/custom-elements.html#the-elementinternals-interface>).
#[derive(Clone, Debug, Default)]
pub struct CustomElementState {
    /// (<https://html.spec.whatwg.org/multipage/custom-elements.html#form-associated-custom-element>)
    pub form_associated: bool,
    /// The states set, which `:state()` matches
    /// (<https://html.spec.whatwg.org/multipage/custom-elements.html#states-set>).
    pub states: ThinVec<AtomIdent>,
    /// The internal content attribute map: the default ARIA semantics
    /// (<https://html.spec.whatwg.org/multipage/dom.html#internal-content-attribute-map>).
    pub semantics: Vec<(String, String)>,
}

impl Dirtiness {
    fn apply(self, flag: &mut bool) {
        match self {
            Self::Keep => {}
            Self::Set => *flag = true,
            Self::Clear => *flag = false,
        }
    }
}

impl FormControlState {
    /// The current value
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-fe-value>).
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Whether the value was last set by script or a user edit
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-fe-dirty>).
    pub fn dirty_value(&self) -> bool {
        self.dirty_value
    }

    /// The current checkedness
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-input-checked>).
    pub fn checkedness(&self) -> bool {
        self.checkedness
    }

    /// Whether the `checked` IDL attribute or a user interaction last set the
    /// checkedness
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-input-checked-dirty>).
    pub fn dirty_checkedness(&self) -> bool {
        self.dirty_checkedness
    }

    /// The current selectedness
    /// (<https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-selectedness>).
    pub fn selectedness(&self) -> bool {
        self.selectedness
    }

    /// Whether script last set the selectedness
    /// (<https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-dirtiness>).
    pub fn dirty_selectedness(&self) -> bool {
        self.dirty_selectedness
    }

    /// The indeterminate IDL flag
    /// (<https://html.spec.whatwg.org/multipage/input.html#dom-input-indeterminate>).
    pub fn indeterminate(&self) -> bool {
        self.indeterminate
    }
}

/// Taffy layout output state (cache, layouts, scroll offset and overflow).
///
/// Lazily boxed on [`ElementData`] / [`DocumentData`]: inline-level elements
/// are positioned by the inline (parley) layout rather than by taffy, so most
/// nodes on text-heavy pages never allocate one.
#[derive(Debug, Clone)]
pub struct LayoutData {
    pub cache: Cache,
    pub unrounded_layout: Layout,
    pub final_layout: Layout,
    pub scroll_offset: crate::Point<f64>,
    pub scrollable_overflow: KurboRect,
    /// The writing mode this node's layout algorithm ran in (the root takes it from `<body>`),
    /// recorded by the layout pass for CSSOM geometry lookups.
    #[cfg(feature = "writing-mode")]
    pub writing_mode: stylo_taffy::WritingMode,
}

impl LayoutData {
    pub const fn new() -> Self {
        Self {
            cache: Cache::new(),
            unrounded_layout: Layout::new(),
            final_layout: Layout::new(),
            scroll_offset: crate::Point::ZERO,
            scrollable_overflow: KurboRect::ZERO,
            #[cfg(feature = "writing-mode")]
            writing_mode: stylo_taffy::WritingMode::empty(),
        }
    }
}

impl Default for LayoutData {
    fn default() -> Self {
        Self::new()
    }
}

/// Shared read-only default returned by accessors for nodes whose
/// [`LayoutData`] has never been allocated.
pub(crate) static DEFAULT_LAYOUT_DATA: LayoutData = LayoutData::new();

impl ElementData {
    /// This element's layout output state, or a shared default if layout has
    /// never written to this element.
    #[inline]
    pub fn layout_data(&self) -> &LayoutData {
        self.layout_data.as_deref().unwrap_or(&DEFAULT_LAYOUT_DATA)
    }

    /// Mutable access to this element's layout output state, allocating it if
    /// it does not yet exist.
    #[inline]
    pub fn layout_data_mut(&mut self) -> &mut LayoutData {
        self.layout_data.get_or_insert_default()
    }
}

impl DocumentData {
    /// The document node's layout output state, or a shared default if layout
    /// has never written to it.
    #[inline]
    pub fn layout_data(&self) -> &LayoutData {
        self.layout_data.as_deref().unwrap_or(&DEFAULT_LAYOUT_DATA)
    }

    /// Mutable access to the document node's layout output state, allocating
    /// it if it does not yet exist.
    #[inline]
    pub fn layout_data_mut(&mut self) -> &mut LayoutData {
        self.layout_data.get_or_insert_default()
    }
}

/// Presentational margin hints supplied by the container `<frame>`/`<iframe>`
/// element's `marginwidth` and `marginheight` attributes
/// (<https://html.spec.whatwg.org/multipage/rendering.html#the-page>).
#[derive(Default)]
pub(crate) struct FrameMarginHints {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub horizontal: Option<ServoArc<Locked<PropertyDeclarationBlock>>>,
    pub vertical: Option<ServoArc<Locked<PropertyDeclarationBlock>>>,
}

/// Data specific to the [`Document`](super::super::Document) root node.
///
/// The document node participates in layout and styling like an element, so it
/// carries the same style/layout fields that were previously stored directly on
/// [`Node`](super::Node).
pub struct DocumentData {
    pub stylo_element_data: StyloData,
    /// Selector flags deposited here by `apply_selector_flags` when a
    /// `for_parent()` flag is applied while matching the root `<html>` element,
    /// whose parent node is the document.
    pub selector_flags: AtomicSelectorFlags,
    /// A clone of the document's shared style lock. Set when the owning
    /// [`Node`](super::Node) is constructed.
    pub guard: Option<SharedRwLock>,
    pub dirty_descendants: AtomicBool,
    pub damaged_descendants: AtomicBool,
    pub element_state: ElementState,
    pub has_snapshot: bool,
    pub snapshot_handled: AtomicBool,
    pub display_constructed_as: StyloDisplay,
    /// Whether this is an HTML document. XML documents (including XHTML) match
    /// attribute names case-sensitively, so the selector matcher needs to know
    /// which parser built the tree
    /// (<https://drafts.csswg.org/selectors-4/#attribute-case>).
    pub is_html_document: bool,
    pub(crate) frame_margins: FrameMarginHints,
    /// Layout output state (`None` until layout first writes to this node).
    pub layout_data: Option<Box<LayoutData>>,
    pub transform: Option<Box<Affine>>,
}

// Hand-written like `ElementData`'s, because `ElementSelectorFlags` does not
// implement `Debug`. Every other field is still reported.
impl std::fmt::Debug for DocumentData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentData")
            .field("stylo_element_data", &self.stylo_element_data)
            .field("guard", &self.guard)
            .field("dirty_descendants", &self.dirty_descendants)
            .field("damaged_descendants", &self.damaged_descendants)
            .field("element_state", &self.element_state)
            .field("has_snapshot", &self.has_snapshot)
            .field("snapshot_handled", &self.snapshot_handled)
            .field("display_constructed_as", &self.display_constructed_as)
            .field("layout_data", &self.layout_data)
            .field("transform", &self.transform)
            .finish_non_exhaustive()
    }
}

impl DocumentData {
    pub fn new() -> Self {
        Self {
            stylo_element_data: Default::default(),
            selector_flags: AtomicSelectorFlags::default(),
            guard: None,
            dirty_descendants: AtomicBool::new(true),
            damaged_descendants: AtomicBool::new(true),
            element_state: ElementState::empty(),
            has_snapshot: false,
            snapshot_handled: AtomicBool::new(false),
            display_constructed_as: StyloDisplay::Block,
            is_html_document: true,
            frame_margins: FrameMarginHints::default(),
            layout_data: None,
            transform: None,
        }
    }
}

impl Default for DocumentData {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for DocumentData {
    fn clone(&self) -> Self {
        // Runtime style/layout state is reset (the document node is not
        // meaningfully cloneable), matching `ElementData`'s clone semantics.
        Self {
            guard: self.guard.clone(),
            ..Self::new()
        }
    }
}

impl std::fmt::Debug for ElementData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ElementData")
            .field("name", &self.name)
            .field("id", &self.id)
            .field("attrs", &self.attrs)
            .field("is_focussable", &self.is_focussable)
            .field("style_attribute", &self.style_attribute)
            .field("special_data", &self.special_data)
            .field("background_images", &self.background_images)
            .field("mask_images", &self.mask_images)
            .field("content_images", &self.content_images)
            .field("inline_layout_data", &self.inline_layout_data)
            .field("list_item_data", &self.list_item_data)
            .field("template_contents", &self.template_contents)
            .field("element_state", &self.element_state)
            .field("display_constructed_as", &self.display_constructed_as)
            .finish_non_exhaustive()
    }
}

impl Clone for ElementData {
    /// Clones the *content* of the element (name, attributes, style attribute,
    /// special data, etc.). Runtime style/layout state (stylo data, taffy
    /// layout, caches, pseudo-element ids, ...) is reset to its default so that
    /// the clone behaves like a freshly-created element that has not yet been
    /// styled or laid out.
    fn clone(&self) -> Self {
        Self {
            name: self.name.clone(),
            id: self.id.clone(),
            classes: self.classes.clone(),
            attrs: self.attrs.clone(),
            is_focussable: self.is_focussable,
            in_html_document: self.in_html_document,
            style_attribute: self.style_attribute.clone(),
            special_data: self.special_data.clone(),
            background_images: self.background_images.clone(),
            mask_images: self.mask_images.clone(),
            content_images: self.content_images.clone(),
            inline_layout_data: self.inline_layout_data.clone(),
            list_item_data: self.list_item_data.clone(),
            template_contents: self.template_contents,
            // The shadow tree is not element content. `deep_clone_node` copies a
            // clonable one
            // (<https://dom.spec.whatwg.org/#concept-node-clone>).
            shadow_root: None,
            // Cloning copies dirty value, checkedness, and selectedness
            // (<https://html.spec.whatwg.org/multipage/input.html#input-element-cloning-steps>).
            form_state: self.form_state.clone(),
            // A clone is a new custom element, which its definition upgrades on
            // its own (<https://dom.spec.whatwg.org/#concept-node-clone>).
            custom_element: None,
            // A clone in the same document keeps its registry
            // (<https://dom.spec.whatwg.org/#clone-a-single-node>).
            custom_element_registry: self.custom_element_registry,

            // Runtime state: reset to defaults.
            presentational_hints: OnceLock::new(),
            stylo_element_data: Default::default(),
            selector_flags: AtomicSelectorFlags::default(),
            guard: self.guard.clone(),
            element_state: self.element_state - ElementState::DEFINED
                | initially_defined(
                    &self.name,
                    !self.element_state.contains(ElementState::DEFINED),
                ),
            has_snapshot: false,
            snapshot_handled: AtomicBool::new(false),
            dirty_descendants: AtomicBool::new(true),
            damaged_descendants: AtomicBool::new(true),
            may_have_animations: AtomicBool::new(false),
            before: None,
            after: None,
            detailed_layout_info: taffy::DetailedLayoutInfo::None,
            display_constructed_as: StyloDisplay::Block,
            layout_data: None,
            transform: None,
            // Table structure is a layout product, not element content: a
            // clone is laid out again.
            table_root: None,
        }
    }
}

#[derive(Copy, Clone, Default)]
#[non_exhaustive]
pub enum SpecialElementType {
    Stylesheet,
    Image,
    Canvas,
    TextInput,
    CheckboxInput,
    #[cfg(feature = "file-input")]
    FileInput,
    #[default]
    None,
}

/// Heterogeneous data that depends on the element's type.
#[derive(Default)]
pub enum SpecialElementData {
    /// A sub-document such an \<iframe\> or \<web-view\> element
    SubDocument(Box<dyn Document>),
    /// A custom widget
    #[cfg(feature = "custom-widget")]
    CustomWidget(CustomWidgetData),
    /// A stylesheet
    Stylesheet(DocumentStyleSheet),
    /// An \<img\> element's image data
    Image(Box<ImageData>),
    /// A \<canvas\> element's custom paint source
    Canvas(CanvasData),
    /// Parley text editor (text inputs)
    TextInput(TextInputData),
    /// A checkbox or radio input's widget. Its checked state is the control
    /// slot, not a copy
    CheckboxInput,
    /// The nodes `assign()` gave a \<slot\>
    /// (<https://html.spec.whatwg.org/multipage/scripting.html#manually-assigned-nodes>)
    Slot(Vec<NodeId>),
    /// Selected files
    #[cfg(feature = "file-input")]
    FileInput(FileData),
    /// No data (for nodes that don't need any node-specific data)
    #[default]
    None,
}

impl Clone for SpecialElementData {
    fn clone(&self) -> Self {
        match self {
            Self::SubDocument(_) => Self::None, // TODO
            #[cfg(feature = "custom-widget")]
            Self::CustomWidget(_) => Self::None, // TODO
            Self::Stylesheet(data) => Self::Stylesheet(data.clone()),
            Self::Image(data) => Self::Image(data.clone()),
            Self::Canvas(data) => Self::Canvas(data.clone()),
            Self::TextInput(data) => Self::TextInput(data.clone()),
            Self::CheckboxInput => Self::CheckboxInput,
            Self::Slot(_) => Self::None,
            #[cfg(feature = "file-input")]
            Self::FileInput(data) => Self::FileInput(data.clone()),
            Self::None => Self::None,
        }
    }
}

impl SpecialElementData {
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}

impl ElementData {
    pub fn new(name: QualName, attrs: Vec<Attribute>) -> Self {
        let id_attr_atom = attrs
            .iter()
            .find(|attr| attr.name.expanded() == nsname!("id"))
            .map(|attr| attr.value.as_ref())
            .map(|value: &str| Atom::from(value));
        let classes = attrs
            .iter()
            .find(|attr| attr.name.expanded() == nsname!("class"))
            .map(|attr| parse_classes(&attr.value))
            .unwrap_or_default();

        let is = attrs
            .iter()
            .any(|attr| attr.name.ns == ns!() && attr.name.local.as_str() == "is");
        let defined = initially_defined(&name, is);
        let mut data = ElementData {
            name,
            id: id_attr_atom,
            classes,
            attrs: Attributes::new(attrs),
            is_focussable: false,
            in_html_document: true,
            style_attribute: Default::default(),
            presentational_hints: OnceLock::new(),
            inline_layout_data: None,
            list_item_data: None,
            special_data: SpecialElementData::None,
            template_contents: None,
            shadow_root: None,
            form_state: FormControlState::default(),
            custom_element: None,
            custom_element_registry: CustomElementRegistry::Global,
            background_images: ThinVec::new(),
            mask_images: ThinVec::new(),
            content_images: ThinVec::new(),

            stylo_element_data: Default::default(),
            selector_flags: AtomicSelectorFlags::default(),
            guard: None,
            element_state: defined,
            has_snapshot: false,
            snapshot_handled: AtomicBool::new(false),
            dirty_descendants: AtomicBool::new(true),
            damaged_descendants: AtomicBool::new(true),
            may_have_animations: AtomicBool::new(false),
            before: None,
            after: None,
            detailed_layout_info: taffy::DetailedLayoutInfo::None,
            display_constructed_as: StyloDisplay::Block,
            layout_data: None,
            transform: None,
            table_root: None,
        };
        // The control slots start from the attributes: a created element's
        // current value, checkedness, and selectedness are the attribute's
        // (<https://html.spec.whatwg.org/multipage/input.html#concept-fe-value>,
        // <https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-selectedness>).
        // Parsers build elements with their attributes in one step instead of
        // going through `set_attribute`, so this is the only place they see
        // them.
        data.seed_from_attributes();

        // The element state needs to be modified if the element can be disabled.
        // Focusability reads these bits, so they are seeded before it is
        // computed.
        if data.can_be_disabled() {
            data.element_state
                .insert(match data.has_attr(local_name!("disabled")) {
                    true => ElementState::DISABLED,
                    false => ElementState::ENABLED,
                });
        }

        data.flush_is_focussable();
        data.flush_link_state();
        data.flush_required_state();

        // `:required`, `:optional`, `:read-write`, and `:read-only` follow the
        // attributes the element was built with, including the `disabled` bit
        // just set
        // (<https://html.spec.whatwg.org/multipage/semantics-other.html#selector-required>).
        data.sync_form_selector_state();

        // A newly built control has no child text yet.
        data.sync_placeholder_shown(true);
        data.flush_open_state();

        data
    }

    pub fn attrs(&self) -> &[Attribute] {
        &self.attrs
    }

    pub fn attr(&self, name: impl PartialEq<LocalName>) -> Option<&str> {
        // An attribute with a local name is the no-namespace attribute: a
        // namespaced attribute (such as `xlink:href`) is a different attribute
        // and never stands in for it
        // (<https://dom.spec.whatwg.org/#concept-attribute-list>).
        let attr = self
            .attrs
            .iter()
            .find(|attr| attr.name.ns == markup5ever::ns!() && name == attr.name.local)?;
        Some(&attr.value)
    }

    /// The element's `crossorigin` CORS settings state. An absent attribute is
    /// the `No CORS` state; a present one that names no keyword takes the
    /// invalid value default
    /// (<https://html.spec.whatwg.org/multipage/urls-and-fetching.html#cors-settings-attributes>).
    pub fn cors_setting(&self) -> Option<blitz_traits::net::CorsSetting> {
        self.attr(local_name!("crossorigin"))
            .map(blitz_traits::net::CorsSetting::parse)
    }

    /// The element's `referrerpolicy` state, sampled when a request is
    /// created. A present value that names no keyword is the same state as an
    /// absent one, so it never changes a request
    /// (<https://html.spec.whatwg.org/multipage/urls-and-fetching.html#referrer-policy-attribute>).
    pub fn referrer_policy(&self) -> Option<blitz_traits::net::ReferrerPolicy> {
        self.attr(local_name!("referrerpolicy"))
            .and_then(blitz_traits::net::ReferrerPolicy::parse)
    }

    pub fn attr_parsed<T: FromStr>(&self, name: impl PartialEq<LocalName>) -> Option<T> {
        let attr = self.attrs.iter().find(|attr| name == attr.name.local)?;
        attr.value.parse::<T>().ok()
    }

    /// Detects the presence of the attribute, treating *any* value as truthy.
    pub fn has_attr(&self, name: impl PartialEq<LocalName>) -> bool {
        self.attrs
            .iter()
            .any(|attr| attr.name.ns == markup5ever::ns!() && name == attr.name.local)
    }

    /// The `href` of an SVG element such as `<image>` or `<use>`. As in SVG 2,
    /// an unprefixed `href` takes precedence over `xlink:href`.
    pub fn svg_href(&self) -> Option<&str> {
        let href = |name: ExpandedName<'_>| {
            self.attrs
                .iter()
                .find(|attr| attr.name.expanded() == name)
                .map(|attr| &*attr.value)
        };
        href(nsname!("href")).or_else(|| href(nsname!(xlink:"href")))
    }

    pub(crate) fn flush_required_state(&mut self) {
        if !matches!(
            self.name.expanded(),
            nsname!(html:"input") | nsname!(html:"select") | nsname!(html:"textarea")
        ) {
            return;
        }

        let mut required = self.attrs.get(&crate::qual_name!("required")).is_some();
        if required
            && self.name.local == local_name!("input")
            && let Some(ty) = self.attrs.get(&crate::qual_name!("type"))
        {
            required = ![
                "hidden", "range", "color", "submit", "image", "reset", "button",
            ]
            .iter()
            .any(|name| ty.value.eq_ignore_ascii_case(name));
        }

        self.element_state.set(ElementState::REQUIRED, required);
        self.element_state.set(ElementState::OPTIONAL_, !required);
    }

    pub fn can_be_disabled(&self) -> bool {
        // The elements that `:disabled` and `:enabled` can match: an HTML
        // element in this list, so an SVG element that happens to share a
        // local name has no disabled state
        // (<https://html.spec.whatwg.org/multipage/semantics-other.html#selector-disabled>).
        self.name.ns == ns!(html)
            && (self.is_form_associated_custom()
                || local_names!(
                    "button", "input", "select", "textarea", "optgroup", "option", "fieldset"
                )
                .contains(&self.name.local))
    }

    /// Whether this is a form-associated custom element
    /// (<https://html.spec.whatwg.org/multipage/custom-elements.html#form-associated-custom-element>).
    pub fn is_form_associated_custom(&self) -> bool {
        self.custom_element
            .as_ref()
            .is_some_and(|custom| custom.form_associated)
    }

    /// Whether this element is a link (an `<a>` or `<area>` element with an `href` attribute)
    pub fn is_link(&self) -> bool {
        (self.name.local == local_name!("a") || self.name.local == local_name!("area"))
            && self.has_attr(local_name!("href"))
    }

    /// Whether the `required` attribute applies to this element: a `select`, a
    /// `textarea`, or an `input` whose type is in a state that supports it.
    ///
    /// The states that do not support it are the ones the input type table
    /// marks "does not apply", and an unknown or missing keyword is the Text
    /// state, which does
    /// (<https://html.spec.whatwg.org/multipage/input.html#attr-input-required>).
    fn supports_required(&self) -> bool {
        match self.name.local.as_ref() {
            "select" | "textarea" => true,
            "input" => !matches!(
                self.input_type_keyword().as_str(),
                "hidden" | "range" | "color" | "button" | "submit" | "reset" | "image"
            ),
            _ => false,
        }
    }

    /// Whether the `readonly` attribute applies to this element, which is the
    /// same test `:read-write` uses for its form-control half: a `textarea`, or
    /// an `input` in one of the text-like states
    /// (<https://html.spec.whatwg.org/multipage/semantics-other.html#selector-read-write>).
    fn supports_readonly(&self) -> bool {
        match self.name.local.as_ref() {
            "textarea" => true,
            "input" => matches!(
                self.input_type_keyword().as_str(),
                "text"
                    | "search"
                    | "url"
                    | "tel"
                    | "email"
                    | "password"
                    | "date"
                    | "month"
                    | "week"
                    | "time"
                    | "datetime-local"
                    | "number"
            ),
            _ => false,
        }
    }

    /// The `type` attribute's keyword, ASCII-lowercased and trimmed, with a
    /// missing attribute reading as `text`. An unknown keyword is also the
    /// Text state, but keeping the raw keyword lets the required/readonly
    /// tables see it as unknown rather than as text
    /// (<https://html.spec.whatwg.org/multipage/input.html#attr-input-type>).
    pub(crate) fn input_type_keyword(&self) -> String {
        self.attr(local_name!("type"))
            .unwrap_or("text")
            .trim()
            .to_ascii_lowercase()
    }

    /// Whether this element is an editing host: a `contenteditable` attribute
    /// in the true or plaintext-only state
    /// (<https://html.spec.whatwg.org/multipage/interaction.html#editing-host>).
    fn is_editing_host(&self) -> bool {
        self.attr(local_name!("contenteditable"))
            .is_some_and(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "" | "true" | "plaintext-only"
                )
            })
    }

    /// Keep the form pseudo-class bits that style sharing keys on aligned with
    /// the element's attributes: `:required`, `:optional`, `:read-write`, and
    /// `:read-only`.
    ///
    /// `:required` matches a control that can be required and carries the
    /// attribute, `:optional` a control that can be required without it, and
    /// `:read-write` a mutable text control or an editing host. `:read-only`
    /// matches everything that is not `:read-write`.
    ///
    /// <https://html.spec.whatwg.org/multipage/semantics-other.html#selector-required>
    /// <https://html.spec.whatwg.org/multipage/semantics-other.html#selector-read-write>
    pub fn sync_form_selector_state(&mut self) {
        let required_applies = self.supports_required();
        let required = required_applies && self.has_attr(local_name!("required"));
        self.element_state.set(ElementState::REQUIRED, required);
        self.element_state
            .set(ElementState::OPTIONAL_, required_applies && !required);
        // A disabled control is not mutable, and neither is one that carries
        // the `readonly` attribute
        // (<https://html.spec.whatwg.org/multipage/semantics-other.html#selector-read-write>).
        let mutable = !self.element_state.contains(ElementState::DISABLED)
            && !self.has_attr(local_name!("readonly"));
        let read_write = (self.supports_readonly() && mutable) || self.is_editing_host();
        self.element_state.set(ElementState::READWRITE, read_write);
        self.element_state.set(ElementState::READONLY, !read_write);
    }

    /// Keep [`ElementState::PLACEHOLDER_SHOWN`] aligned with whether this
    /// control is showing its placeholder.
    ///
    /// An `input` or `textarea` shows it when its placeholder attribute is
    /// non-empty and its live value is empty. Once a text editor exists, that
    /// value is `editor.raw_text()` (the HTML value concept). Before the
    /// editor exists, an input falls back to the value attribute and a
    /// textarea falls back to `fallback_value_empty` (its child text).
    ///
    /// <https://drafts.csswg.org/selectors/#placeholder-shown-pseudo>
    /// <https://html.spec.whatwg.org/multipage/input.html#the-placeholder-attribute>
    /// <https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#concept-fe-value>
    pub fn sync_placeholder_shown(&mut self, fallback_value_empty: bool) {
        let shown = self.placeholder_is_shown(fallback_value_empty);
        self.element_state
            .set(ElementState::PLACEHOLDER_SHOWN, shown);
    }

    fn placeholder_is_shown(&self, fallback_value_empty: bool) -> bool {
        let placeholder = self.attr(local_name!("placeholder")).unwrap_or("");
        if placeholder.is_empty() {
            return false;
        }
        // The editor is the live value once layout has built one. A dirty
        // value replaces the attribute or descendant text before that
        // (<https://html.spec.whatwg.org/multipage/input.html#concept-fe-dirty>,
        // <https://html.spec.whatwg.org/multipage/form-elements.html#the-textarea-element>).
        let empty = if let Some(input) = self.text_input_data() {
            input.editor.raw_text().is_empty()
        } else {
            match self.name.local.as_ref() {
                "textarea" if self.form_state.dirty_value() => self.form_state.value().is_empty(),
                "textarea" => fallback_value_empty,
                "input" => self.form_state.value().is_empty(),
                _ => return false,
            }
        };
        match self.name.local.as_ref() {
            "textarea" => empty,
            "input" => self.is_text_field() && empty,
            _ => false,
        }
    }

    /// The current checkedness
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-input-checked>).
    pub fn checkedness(&self) -> bool {
        self.form_state.checkedness()
    }

    /// The current selectedness
    /// (<https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-selectedness>).
    pub fn selectedness(&self) -> bool {
        self.form_state.selectedness()
    }

    /// Whether the checkedness state applies: an input in the Checkbox or
    /// Radio Button state. The `type` keyword is ASCII case-insensitive
    /// (<https://html.spec.whatwg.org/multipage/input.html#attr-input-type>).
    fn checkedness_applies(&self) -> bool {
        self.name.local == local_name!("input")
            && self.attr(local_name!("type")).is_some_and(|kind| {
                kind.eq_ignore_ascii_case("checkbox") || kind.eq_ignore_ascii_case("radio")
            })
    }

    /// Stores the current value and applies `dirtiness` to the dirty value
    /// flag. The value IDL setter and user edits set it; the type-change step
    /// that reloads the default clears it; a sanitized rewrite keeps it
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-fe-value>).
    pub fn store_value(&mut self, value: String, dirtiness: Dirtiness) {
        self.form_state.value = value;
        dirtiness.apply(&mut self.form_state.dirty_value);
        let empty = self.form_state.value().is_empty();
        self.sync_placeholder_shown(empty);
    }

    /// Stores the current checkedness and applies `dirtiness` to the dirty
    /// checkedness flag. A user interaction and the `checked` IDL setter set
    /// it; the legacy activation of a radio's group members leaves their
    /// flags alone. `:checked` and the widget state follow only where the
    /// checkedness state applies
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-input-checked-dirty>).
    pub fn store_checkedness(&mut self, checked: bool, dirtiness: Dirtiness) {
        self.form_state.checkedness = checked;
        dirtiness.apply(&mut self.form_state.dirty_checkedness);
        self.sync_checked_state();
    }

    /// Stores the current selectedness and applies `dirtiness` to the option
    /// dirtiness flag. Script setters set it; the selectedness setting
    /// algorithm and the `Option()` constructor keep it; the select reset
    /// clears it. Options match `:checked` from the same slot
    /// (<https://html.spec.whatwg.org/multipage/form-elements.html#concept-option-dirtiness>).
    pub fn store_selectedness(&mut self, selected: bool, dirtiness: Dirtiness) {
        self.form_state.selectedness = selected;
        dirtiness.apply(&mut self.form_state.dirty_selectedness);
        self.sync_checked_state();
    }

    /// The indeterminate IDL flag. It is not a content attribute
    /// (<https://html.spec.whatwg.org/multipage/input.html#dom-input-indeterminate>).
    pub fn store_indeterminate(&mut self, indeterminate: bool) {
        self.form_state.indeterminate = indeterminate;
        self.element_state
            .set(ElementState::INDETERMINATE, indeterminate);
    }

    /// Seeds every control slot from the element's attributes, and derives
    /// `:checked` from them. Creation and the reset algorithm share it
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-fe-value>,
    /// <https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#concept-form-reset-control>).
    fn seed_from_attributes(&mut self) {
        self.form_state = FormControlState::default();
        if self.name.local == local_name!("input") {
            if let Some(value) = self.attr(local_name!("value")) {
                self.form_state.value = value.to_owned();
            }
            self.form_state.checkedness = self.has_attr(local_name!("checked"));
        } else if self.name.local == local_name!("option") {
            self.form_state.selectedness = self.has_attr(local_name!("selected"));
        }
        self.sync_checked_state();
    }

    /// Derives `:checked` from the slots: an option from its selectedness, an
    /// input from its checkedness only in the Checkbox and Radio Button
    /// states (<https://drafts.csswg.org/selectors/#checked-pseudo>,
    /// <https://html.spec.whatwg.org/multipage/input.html#attr-input-type>).
    pub(crate) fn sync_checked_state(&mut self) {
        let checked = match self.name.local.as_ref() {
            "input" => self.checkedness_applies() && self.form_state.checkedness(),
            "option" => self.form_state.selectedness(),
            _ => false,
        };
        self.element_state.set(ElementState::CHECKED, checked);
    }

    /// Drops dirty flags so the content attribute and descendant text are
    /// current again
    /// (<https://html.spec.whatwg.org/multipage/form-control-infrastructure.html#reset-the-form-owner>).
    pub fn reset_control_state(&mut self, textarea_text_empty: bool) {
        self.seed_from_attributes();
        self.element_state.set(ElementState::INDETERMINATE, false);
        self.sync_placeholder_shown(textarea_text_empty);
    }

    /// Applies a cloned control's live state and refreshes the selector bits.
    /// Unlike [`reset_control_state`](Self::reset_control_state), the dirty
    /// flags survive so a later `setAttribute` cannot override the clone
    /// (<https://html.spec.whatwg.org/multipage/input.html#input-element-cloning-steps>).
    pub fn adopt_cloned_state(&mut self, state: FormControlState) {
        self.form_state = state;
        self.sync_checked_state();
        self.element_state
            .set(ElementState::INDETERMINATE, self.form_state.indeterminate());
    }

    /// Whether this is an `input` in a state that edits text in a field. A missing or unknown
    /// type is the Text state.
    ///
    /// <https://html.spec.whatwg.org/multipage/input.html#attr-input-type>
    pub fn is_text_field(&self) -> bool {
        self.name.local == local_name!("input")
            && !matches!(
                self.input_type_keyword().as_str(),
                "hidden"
                    | "checkbox"
                    | "radio"
                    | "file"
                    | "submit"
                    | "image"
                    | "reset"
                    | "button"
                    | "color"
                    | "range"
                    | "date"
                    | "month"
                    | "week"
                    | "time"
                    | "datetime-local"
            )
    }

    /// Sync the visitedness bits of `element_state` with the element's link-ness.
    /// Blitz does not track browsing history, so all links are unvisited.
    ///
    /// Stylo's snapshot invalidation (`ElementWrapper::is_link`) determines link-ness
    /// from these state bits, so they must be kept accurate for `:link`/`:any-link`
    /// selectors to be correctly invalidated. Must be called whenever the `href`
    /// attribute is added or removed.
    pub fn flush_link_state(&mut self) {
        self.element_state
            .remove(ElementState::VISITED_OR_UNVISITED);
        if self.is_link() {
            self.element_state.insert(ElementState::UNVISITED);
        }
    }

    pub fn flush_open_state(&mut self) {
        let is_open = matches!(
            self.name.local,
            local_name!("details") | local_name!("dialog")
        ) && self.has_attr(local_name!("open"));
        self.element_state.set(ElementState::OPEN, is_open);
    }

    pub fn is_html_img(&self) -> bool {
        self.name.expanded() == nsname!(html:"img")
    }

    /// Whether this is an `<object>` that represents its image rather than its
    /// children, which makes it a replaced element
    /// (<https://html.spec.whatwg.org/multipage/rendering.html#embedded-content-rendering-rules>).
    pub fn represents_object_image(&self) -> bool {
        self.name.expanded() == nsname!(html:"object") && self.image_data().is_some()
    }

    pub fn image_data(&self) -> Option<&ImageData> {
        match &self.special_data {
            SpecialElementData::Image(data) => Some(&**data),
            _ => None,
        }
    }

    pub fn image_data_mut(&mut self) -> Option<&mut ImageData> {
        match self.special_data {
            SpecialElementData::Image(ref mut data) => Some(&mut **data),
            _ => None,
        }
    }

    pub fn raster_image_data(&self) -> Option<&RasterImageData> {
        match self.image_data()? {
            ImageData::Raster(data) => Some(data),
            _ => None,
        }
    }

    pub fn raster_image_data_mut(&mut self) -> Option<&mut RasterImageData> {
        match self.image_data_mut()? {
            ImageData::Raster(data) => Some(data),
            _ => None,
        }
    }

    pub fn canvas_data(&self) -> Option<&CanvasData> {
        match &self.special_data {
            SpecialElementData::Canvas(data) => Some(data),
            _ => None,
        }
    }

    pub fn sub_doc_data(&self) -> Option<&dyn Document> {
        match &self.special_data {
            SpecialElementData::SubDocument(data) => Some(data.as_ref()),
            _ => None,
        }
    }

    pub fn sub_doc_data_mut(&mut self) -> Option<&mut dyn Document> {
        match &mut self.special_data {
            SpecialElementData::SubDocument(data) => Some(data.as_mut()),
            _ => None,
        }
    }

    #[cfg(feature = "svg")]
    pub fn svg_data(&self) -> Option<&usvg::Tree> {
        match self.image_data()? {
            ImageData::Svg(data) => Some(&data.tree),
            _ => None,
        }
    }

    pub fn text_input_data(&self) -> Option<&TextInputData> {
        match &self.special_data {
            SpecialElementData::TextInput(data) => Some(data),
            _ => None,
        }
    }

    pub fn text_input_data_mut(&mut self) -> Option<&mut TextInputData> {
        match &mut self.special_data {
            SpecialElementData::TextInput(data) => Some(data),
            _ => None,
        }
    }

    #[cfg(feature = "custom-widget")]
    pub fn custom_widget_data(&self) -> Option<&CustomWidgetData> {
        match &self.special_data {
            SpecialElementData::CustomWidget(data) => Some(data),
            _ => None,
        }
    }

    #[cfg(feature = "custom-widget")]
    pub fn custom_widget_data_mut(&mut self) -> Option<&mut CustomWidgetData> {
        match &mut self.special_data {
            SpecialElementData::CustomWidget(data) => Some(data),
            _ => None,
        }
    }

    /// A checkbox or radio input's checkedness, for the widget painter. The
    /// slot is the only copy
    /// (<https://html.spec.whatwg.org/multipage/input.html#concept-input-checked>).
    pub fn checkbox_input_checked(&self) -> Option<bool> {
        matches!(self.special_data, SpecialElementData::CheckboxInput).then(|| self.checkedness())
    }

    // https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
    pub fn is_drop_down_box(&self) -> bool {
        // https://html.spec.whatwg.org/multipage/form-elements.html#dom-select-size
        let display_size = self
            .attr(local_name!("size"))
            .and_then(|size| size.trim().parse::<u32>().ok())
            .unwrap_or(1);
        self.name.local == local_name!("select")
            && !self.has_attr(local_name!("multiple"))
            && display_size <= 1
    }

    /// Where a range control's value lies between its minimum, 0.0, and its
    /// maximum, 1.0, for the widget painter. `None` for every other element
    /// (<https://html.spec.whatwg.org/multipage/input.html#range-state-(type=range)>).
    pub fn range_input_position(&self) -> Option<f64> {
        if self.name.local != local_name!("input") || self.input_type_keyword() != "range" {
            return None;
        }
        let number = |text: &str| {
            text.trim()
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite())
        };
        let minimum = self
            .attr(local_name!("min"))
            .and_then(number)
            .unwrap_or(0.0);
        let maximum = self
            .attr(local_name!("max"))
            .and_then(number)
            .unwrap_or(100.0);
        if maximum <= minimum {
            return Some(0.0);
        }
        let value = number(self.form_state.value()).unwrap_or(minimum + (maximum - minimum) / 2.0);
        Some(((value - minimum) / (maximum - minimum)).clamp(0.0, 1.0))
    }

    #[cfg(feature = "file-input")]
    pub fn file_data(&self) -> Option<&FileData> {
        match &self.special_data {
            SpecialElementData::FileInput(data) => Some(data),
            _ => None,
        }
    }

    #[cfg(feature = "file-input")]
    pub fn file_data_mut(&mut self) -> Option<&mut FileData> {
        match &mut self.special_data {
            SpecialElementData::FileInput(data) => Some(data),
            _ => None,
        }
    }

    pub fn flush_is_focussable(&mut self) {
        // The disabled state is the `actually_disabled` answer, not the
        // presence of the attribute: `disabled` on a `div` is inert markup, and
        // a control inside a disabled `fieldset` is disabled without one
        // (<https://html.spec.whatwg.org/multipage/interaction.html#focusable-area>).
        let disabled = self.element_state.contains(ElementState::DISABLED);
        let tabindex: Option<i32> = self.attr_parsed(local_name!("tabindex"));
        let contains_sub_document: bool = self.sub_doc_data().is_some();

        self.is_focussable = contains_sub_document
            || (!disabled
                && match tabindex {
                    Some(index) => index >= 0,
                    None => {
                        // Some focusable HTML elements have a default tabindex value of 0 set under the hood by the user agent.
                        // These elements are:
                        //   - <a> or <area> with href attribute
                        //   - <button>, <frame>, <iframe>, <input>, <object>, <select>, <textarea>, and SVG <a> element
                        //   - <summary> element that provides summary for a <details> element.

                        if [local_name!("a"), local_name!("area")].contains(&self.name.local) {
                            self.attr(local_name!("href")).is_some()
                        } else {
                            const DEFAULT_FOCUSSABLE_ELEMENTS: [LocalName; 7] = [
                                local_name!("button"),
                                local_name!("input"),
                                local_name!("select"),
                                local_name!("textarea"),
                                local_name!("frame"),
                                local_name!("iframe"),
                                local_name!("summary"),
                            ];
                            DEFAULT_FOCUSSABLE_ELEMENTS.contains(&self.name.local)
                        }
                    }
                })
    }

    pub fn flush_style_attribute(
        &mut self,
        guard: &SharedRwLock,
        url_extra_data: &UrlExtraData,
        quirks_mode: QuirksMode,
    ) {
        let style = self
            .attrs
            .iter()
            .find(|attr| attr.name.expanded() == nsname!("style"));
        self.style_attribute = style.map(|attr| {
            ServoArc::new(guard.wrap(parse_style_attribute(
                &attr.value,
                url_extra_data,
                None,
                quirks_mode,
                CssRuleType::Style,
            )))
        });
    }

    pub fn set_style_property(
        &mut self,
        name: &str,
        value: &str,
        guard: &SharedRwLock,
        url_extra_data: UrlExtraData,
        quirks_mode: QuirksMode,
    ) -> bool {
        self.set_style_property_with_importance(
            name,
            value,
            false,
            guard,
            url_extra_data,
            quirks_mode,
        )
    }

    /// [`Self::set_style_property`] with an explicit priority, for the CSSOM
    /// `setProperty(name, value, "important")` path
    /// (<https://drafts.csswg.org/cssom/#dom-cssstyledeclaration-setproperty>).
    pub fn set_style_property_with_importance(
        &mut self,
        name: &str,
        value: &str,
        important: bool,
        guard: &SharedRwLock,
        url_extra_data: UrlExtraData,
        quirks_mode: QuirksMode,
    ) -> bool {
        let mut context = author_parser_context(&url_extra_data, CssRuleType::Style, quirks_mode);

        let Ok(property_id) = PropertyId::parse(name, &context) else {
            #[cfg(feature = "tracing")]
            tracing::warn!(property = name, "Unsupported property");
            return false;
        };
        let mut source_property_declaration = SourcePropertyDeclaration::default();
        let mut parser = Parser::new(value);
        let Ok(_) = PropertyDeclaration::parse_into(
            &mut source_property_declaration,
            property_id.clone(),
            &mut context,
            &mut parser,
        ) else {
            #[cfg(feature = "tracing")]
            tracing::warn!(property = name, value, "Invalid property value");
            return false;
        };

        let importance = if important {
            Importance::Important
        } else {
            Importance::Normal
        };
        // CSSOM's "set a CSS declaration value" replaces the existing
        // declaration together with its priority, so a later non-important
        // value clears an `!important` one. Parsing a block keeps the
        // important declaration instead, which is what
        // `PropertyDeclarationBlock::push` assumes
        // (<https://drafts.csswg.org/cssom/#set-a-css-declaration>).
        let block = self.mutable_style_attribute(guard);
        let mut write_guard = guard.write();
        let block = block.write_with(&mut write_guard);
        while let Some(index) = block.first_declaration_to_remove(&property_id) {
            block.remove_property(&property_id, index);
        }
        block.extend(source_property_declaration.drain(), importance);

        true
    }

    // Copy-on-write: once Stylo has put this block in the rule tree it may be
    // shared with other elements' styles (mirrors Gecko's
    // nsDOMCSSDeclaration::EnsureBlockMutable).
    fn mutable_style_attribute(
        &mut self,
        guard: &SharedRwLock,
    ) -> &ServoArc<Locked<PropertyDeclarationBlock>> {
        let cloned = match &self.style_attribute {
            None => Some(PropertyDeclarationBlock::new()),
            Some(arc) => {
                let read = guard.read();
                let block = arc.read_with(&read);
                block
                    .immutable
                    .load(std::sync::atomic::Ordering::Relaxed)
                    .then(|| block.clone())
            }
        };
        if let Some(block) = cloned {
            self.style_attribute = Some(ServoArc::new(guard.wrap(block)));
        }
        self.style_attribute.as_ref().unwrap()
    }

    pub fn remove_style_property(
        &mut self,
        name: &str,
        guard: &SharedRwLock,
        url_extra_data: UrlExtraData,
        quirks_mode: QuirksMode,
    ) -> bool {
        let context = author_parser_context(&url_extra_data, CssRuleType::Style, quirks_mode);
        let Ok(property_id) = PropertyId::parse(name, &context) else {
            #[cfg(feature = "tracing")]
            tracing::warn!(property = name, "Unsupported property");
            return false;
        };

        if self.style_attribute.is_none() {
            return false;
        }
        let style = self.mutable_style_attribute(guard);
        let mut guard = guard.write();
        let style = style.write_with(&mut guard);
        if let Some(index) = style.first_declaration_to_remove(&property_id) {
            style.remove_property(&property_id, index);
            return true;
        }

        false
    }

    pub fn set_sub_document(&mut self, sub_document: Box<dyn Document>) {
        self.special_data = SpecialElementData::SubDocument(sub_document);
    }

    pub fn remove_sub_document(&mut self) {
        self.special_data = SpecialElementData::None;
    }

    #[cfg(feature = "custom-widget")]
    pub fn set_custom_widget(&mut self, mut widget: Box<dyn crate::Widget>) {
        use crate::node::custom_widget::CustomWidgetData;
        for attr in self.attrs.iter() {
            widget.attribute_changed(&attr.name.local, None, Some(&attr.value));
        }
        self.special_data = SpecialElementData::CustomWidget(CustomWidgetData::new(widget));
    }

    #[cfg(feature = "custom-widget")]
    pub fn remove_custom_widget(&mut self) -> Vec<anyrender::ResourceId> {
        let resource_ids = self
            .custom_widget_data_mut()
            .map(|widget_data| widget_data.take_resource_ids())
            .unwrap_or_default();
        self.special_data = SpecialElementData::None;
        resource_ids
    }

    pub fn take_inline_layout(&mut self) -> Option<Box<TextLayout>> {
        std::mem::take(&mut self.inline_layout_data)
    }

    pub(crate) fn is_button(&self) -> bool {
        self.name.local == local_name!("button") || self.is_button_input()
    }

    pub(crate) fn is_button_input(&self) -> bool {
        self.name.local == local_name!("input")
            && (matches!(self.attr(local_name!("type")), Some("button" | "submit"))
                || self.is_reset_button())
    }

    pub fn is_submit_button(&self) -> bool {
        match self.name.local {
            local_name!("button") => match self.attr(local_name!("type")) {
                Some(ty) => ty == "submit",
                None => {
                    !self.has_attr(LocalName::from("command"))
                        && !self.has_attr(LocalName::from("commandfor"))
                }
            },
            local_name!("input") => self.attr(local_name!("type")).is_some_and(|ty| {
                ty.eq_ignore_ascii_case("submit") || ty.eq_ignore_ascii_case("image")
            }),
            _ => false,
        }
    }

    pub fn is_reset_button(&self) -> bool {
        matches!(
            self.name.local,
            local_name!("button") | local_name!("input")
        ) && self
            .attr(local_name!("type"))
            .is_some_and(|ty| ty.eq_ignore_ascii_case("reset"))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RasterImageData {
    /// The width of the image
    pub width: u32,
    /// The height of the image
    pub height: u32,
    /// The raw image data in RGBA8 format
    pub data: Blob<u8>,
}
impl RasterImageData {
    pub fn new(width: u32, height: u32, data: Arc<Vec<u8>>) -> Self {
        Self {
            width,
            height,
            data: Blob::new(data),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ImageData {
    Raster(RasterImageData),
    #[cfg(feature = "svg")]
    Svg(SvgImageData),
    None,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Ok,
    Error,
    Loading,
}

#[derive(Debug, Clone)]
pub struct ImageResourceData {
    /// The url of the background image
    pub url: ServoArc<Url>,
    /// The loading status of the background image
    pub status: Status,
    /// The image data
    pub image: ImageData,
}

impl ImageResourceData {
    pub fn new(url: ServoArc<Url>) -> Self {
        Self {
            url,
            status: Status::Loading,
            image: ImageData::None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct CanvasData {
    pub custom_paint_source_id: u64,
}

impl std::fmt::Debug for SpecialElementData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpecialElementData::SubDocument(_) => f.write_str("NodeSpecificData::SubDocument"),
            #[cfg(feature = "custom-widget")]
            SpecialElementData::CustomWidget(_) => f.write_str("NodeSpecificData::CustomWidget"),
            SpecialElementData::Stylesheet(_) => f.write_str("NodeSpecificData::Stylesheet"),
            SpecialElementData::Image(data) => match **data {
                ImageData::Raster(_) => f.write_str("NodeSpecificData::Image(Raster)"),
                #[cfg(feature = "svg")]
                ImageData::Svg(_) => f.write_str("NodeSpecificData::Image(Svg)"),
                ImageData::None => f.write_str("NodeSpecificData::Image(None)"),
            },
            SpecialElementData::Canvas(_) => f.write_str("NodeSpecificData::Canvas"),
            SpecialElementData::TextInput(_) => f.write_str("NodeSpecificData::TextInput"),
            SpecialElementData::CheckboxInput => f.write_str("NodeSpecificData::CheckboxInput"),
            SpecialElementData::Slot(_) => f.write_str("NodeSpecificData::Slot"),
            #[cfg(feature = "file-input")]
            SpecialElementData::FileInput(_) => f.write_str("NodeSpecificData::FileInput"),
            SpecialElementData::None => f.write_str("NodeSpecificData::None"),
        }
    }
}

#[derive(Clone)]
pub struct ListItemLayout {
    pub marker: Marker,
    pub position: ListItemLayoutPosition,
    /// Offset (in physical CSS px) of the unrounded content box origin from the rounded one in
    /// `final_layout`. Paint draws text from the unrounded origin so that it keeps its sub-pixel
    /// position while box edges stay snapped. Set by the layout rounding pass.
    pub content_box_subpixel_offset: taffy::Point<f32>,
}

//We seperate chars from strings in order to optimise rendering - ie not needing to
//construct a whole parley layout for simple char markers
#[derive(Debug, PartialEq, Clone)]
pub enum Marker {
    Char(char),
    String(String),
}

//Value depends on list-style-position, determining whether a seperate layout is created for it
#[derive(Clone)]
pub enum ListItemLayoutPosition {
    Inside,
    Outside(Box<parley::Layout<TextBrush>>),
}

impl std::fmt::Debug for ListItemLayout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ListItemLayout - marker {:?}", self.marker)
    }
}

#[cfg(feature = "file-input")]
mod file_data {
    use std::ops::{Deref, DerefMut};
    use std::path::PathBuf;

    #[derive(Clone, Debug)]
    pub struct FileData(pub Vec<PathBuf>);
    impl Deref for FileData {
        type Target = Vec<PathBuf>;

        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl DerefMut for FileData {
        fn deref_mut(&mut self) -> &mut Self::Target {
            &mut self.0
        }
    }
    impl From<Vec<PathBuf>> for FileData {
        fn from(files: Vec<PathBuf>) -> Self {
            Self(files)
        }
    }
}
#[cfg(feature = "file-input")]
pub use file_data::FileData;

#[cfg(test)]
mod tests {
    use super::{Attribute, Dirtiness, ElementData, TextInputData};
    use crate::qual_name;
    use parley::{FontContext, LayoutContext};

    fn input(kind: &str, checked: bool) -> ElementData {
        let mut attrs = vec![Attribute {
            name: qual_name!("type"),
            value: kind.into(),
        }];
        if checked {
            attrs.push(Attribute {
                name: qual_name!("checked"),
                value: "".into(),
            });
        }
        ElementData::new(qual_name!("input"), attrs)
    }

    #[test]
    fn checkedness_follows_the_attribute_in_every_state() {
        let text = input("text", true);
        assert!(text.form_state.checkedness());
        assert!(
            !text.element_state.contains(super::ElementState::CHECKED),
            "a text input never matches :checked"
        );

        let checkbox = input("CHECKBOX", true);
        assert!(checkbox.form_state.checkedness());
        assert!(
            checkbox
                .element_state
                .contains(super::ElementState::CHECKED),
            "the type keyword is case-insensitive"
        );
    }

    #[test]
    fn reset_reseeds_checkedness_and_value_from_the_attributes() {
        let mut checkbox = input("checkbox", true);
        checkbox.store_value("edited".to_owned(), Dirtiness::Set);
        checkbox.store_checkedness(false, Dirtiness::Set);

        checkbox.reset_control_state(false);
        assert!(checkbox.checkedness());
        assert!(!checkbox.form_state.dirty_checkedness());
        assert!(!checkbox.form_state.dirty_value());
        assert_eq!(checkbox.form_state.value(), "");
    }

    #[test]
    fn setters_apply_dirtiness_per_write() {
        let mut control = input("checkbox", false);
        control.store_value("first".to_owned(), Dirtiness::Set);
        assert!(control.form_state.dirty_value());
        control.store_value("second".to_owned(), Dirtiness::Keep);
        assert!(control.form_state.dirty_value());
        control.store_value("third".to_owned(), Dirtiness::Clear);
        assert!(!control.form_state.dirty_value());

        control.store_checkedness(true, Dirtiness::Set);
        assert!(control.form_state.dirty_checkedness());
        control.store_checkedness(false, Dirtiness::Keep);
        assert!(control.form_state.dirty_checkedness());
        control.store_checkedness(false, Dirtiness::Clear);
        assert!(!control.form_state.dirty_checkedness());

        control.store_selectedness(true, Dirtiness::Keep);
        assert!(!control.form_state.dirty_selectedness());
        control.store_selectedness(true, Dirtiness::Set);
        assert!(control.form_state.dirty_selectedness());
    }

    /// Build a [`TextInputData`] with the given text laid out at scale 1.0.
    fn make_input(is_multiline: bool, text: &str) -> TextInputData {
        let mut font_ctx = FontContext::new();
        let mut layout_ctx = LayoutContext::new();
        let mut data = TextInputData::new(is_multiline);
        data.editor.set_scale(1.0);
        data.editor.set_text(text);
        data.editor
            .driver(&mut font_ctx, &mut layout_ctx)
            .refresh_layout();
        data
    }

    #[test]
    fn short_text_does_not_scroll() {
        let mut data = make_input(false, "hi");
        // A wide content box that comfortably fits the text.
        data.clamp_scroll_offset(1000.0, 100.0);
        assert_eq!(data.scroll_offset, 0.0);
    }

    #[test]
    fn single_line_scrolls_to_follow_caret() {
        let text = "the quick brown fox jumps over the lazy dog repeatedly and at length";
        let mut data = make_input(false, text);
        let content_box_width = 40.0;
        let content_box_height = 20.0;

        // Caret at the end of a string that overflows a narrow input should scroll right.
        data.editor
            .driver(&mut FontContext::new(), &mut LayoutContext::new())
            .move_to_text_end();
        data.clamp_scroll_offset(content_box_width, content_box_height);

        let layout_width = data.editor.try_layout().unwrap().full_width();
        if layout_width > content_box_width {
            assert!(
                data.scroll_offset > 0.0,
                "expected horizontal scroll for overflowing single-line input"
            );
            // The caret must be within the visible region after scrolling.
            let caret = data.editor.cursor_geometry(1.5).unwrap();
            assert!(caret.x1 as f32 <= data.scroll_offset + content_box_width + 0.5);
            assert!(caret.x0 as f32 >= data.scroll_offset - 0.5);
        }

        // Moving the caret back to the start should reset the scroll offset.
        data.editor
            .driver(&mut FontContext::new(), &mut LayoutContext::new())
            .move_to_text_start();
        data.clamp_scroll_offset(content_box_width, content_box_height);
        assert_eq!(data.scroll_offset, 0.0);
    }

    #[test]
    fn multiline_scrolls_vertically_not_horizontally() {
        let text = (0..40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut data = make_input(true, &text);
        // Constrain the width so wrapping is well-defined.
        data.editor.set_width(Some(200.0));
        data.editor
            .driver(&mut FontContext::new(), &mut LayoutContext::new())
            .refresh_layout();

        let content_box_width = 200.0;
        let content_box_height = 30.0;

        data.editor
            .driver(&mut FontContext::new(), &mut LayoutContext::new())
            .move_to_text_end();
        data.clamp_scroll_offset(content_box_width, content_box_height);

        let layout_height = data.editor.try_layout().unwrap().height();
        if layout_height > content_box_height {
            assert!(
                data.scroll_offset > 0.0,
                "expected vertical scroll for overflowing multi-line input"
            );
        }
    }

    #[test]
    fn scroll_by_clamps_and_bubbles() {
        let text = (0..40)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut data = make_input(true, &text);
        data.editor.set_width(Some(200.0));
        data.editor
            .driver(&mut FontContext::new(), &mut LayoutContext::new())
            .refresh_layout();

        let content_box_width = 200.0;
        let content_box_height = 30.0;
        let max = data.max_scroll_offset(content_box_width, content_box_height);
        assert!(max > 0.0, "test text should overflow the content box");

        // Scrolling up (positive delta decreases offset) while already at the top is a no-op and
        // the whole delta bubbles.
        assert_eq!(data.scroll_offset, 0.0);
        let bubbled = data.scroll_by(15.0, content_box_width, content_box_height);
        assert_eq!(data.scroll_offset, 0.0);
        assert_eq!(bubbled, 15.0);

        // Scrolling down moves the offset and consumes the delta.
        let bubbled = data.scroll_by(-10.0, content_box_width, content_box_height);
        assert_eq!(data.scroll_offset, 10.0);
        assert_eq!(bubbled, 0.0);

        // Scrolling past the end clamps to the maximum and bubbles the remainder. Starting at
        // offset 10 with max headroom of `max - 10`, a delta of `-(max + 100)` consumes
        // `max - 10` and bubbles the rest (`-110`).
        let bubbled = data.scroll_by(-(max + 100.0), content_box_width, content_box_height);
        assert_eq!(data.scroll_offset, max);
        assert!((bubbled - (-110.0)).abs() < 1e-3);
    }

    #[test]
    fn single_line_does_not_scroll_when_text_fits() {
        let mut data = make_input(false, "hi");
        // Wide content box; nothing to scroll, so all delta bubbles.
        let bubbled = data.scroll_by(-50.0, 1000.0, 100.0);
        assert_eq!(data.scroll_offset, 0.0);
        assert_eq!(bubbled, -50.0);
    }
}
