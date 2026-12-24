//! An implementation for Html5ever's sink trait, allowing us to parse HTML into a DOM.
//!
//! Note: the XML path (`XmlTreeSink`) resolves only against the `tinybrowser-dev/html5ever`
//! fork, wired in by tinybrowser's `[patch.crates-io]`. A standalone build of
//! this fork against registry `xml5ever` (which has no `XmlTreeSink`) fails;
//! build and test it through the tinybrowser workspace.

use html5ever::ParseOpts;
use html5ever::tokenizer::{Tokenizer, TokenizerOpts};
use html5ever::tree_builder::{TreeBuilder, TreeBuilderOpts};
use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};

use blitz_dom::node::Attribute;
use blitz_dom::{
    CustomElementRegistry, DocumentMutator, HtmlParserProvider, NodeData, NodeId, ShadowRootInit,
    is_valid_custom_element_name, local_name, ns,
};
use html5ever::{
    QualName,
    tendril::{StrTendril, TendrilSink},
    tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink},
};
use xml5ever::tree_builder::XmlTreeSink;

/// Convert an html5ever Attribute which uses tendril for its value to a blitz Attribute
/// which uses String.
fn html5ever_to_blitz_attr(attr: html5ever::Attribute) -> Attribute {
    Attribute {
        name: attr.name,
        value: attr.value.to_string(),
    }
}

#[derive(Copy, Clone, Default, Debug)]
pub struct HtmlProvider;

impl HtmlParserProvider for HtmlProvider {
    fn parse_inner_html<'m2, 'doc2>(
        &self,
        mutr: &'m2 mut DocumentMutator<'doc2>,
        element_id: NodeId,
        html: &str,
    ) {
        DocumentHtmlParser::parse_inner_html_into_mutator(mutr, element_id, html);
    }

    fn parse_document(
        &self,
        html: &str,
        config: blitz_dom::DocumentConfig,
    ) -> Box<dyn blitz_dom::Document> {
        Box::new(crate::HtmlDocument::from_markup(html, config))
    }
}

/// A borrow of the document mutator that a parser can hand operations to.
///
/// A streaming parser outlives the `&mut DocumentMutator` it starts with, so
/// the sink never stores that borrow itself; it stores a handle which opens
/// the mutator only for the duration of one tree-builder callback.
pub trait DocMutator {
    fn with_mutator<R>(&self, f: impl FnOnce(&mut DocumentMutator<'_>) -> R) -> R;

    fn with_document<R>(&self, f: impl FnOnce(&blitz_dom::BaseDocument) -> R) -> R {
        self.with_mutator(|mutr| f(mutr.doc))
    }

    // https://github.com/servo/html5ever/blob/main/markup5ever/interface/tree_builder.rs — `TreeSink::elem_name` returns a borrow tied to `&self`, so a handle whose names live behind a `RefCell` stages the name and lends it for the call.
    fn with_elem_name(&self, id: NodeId) -> Ref<'_, QualName>;

    // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
    fn on_node_inserted(&self, _node: NodeId) {}

    /// Run the constructor of the custom element a token creates and give it the
    /// token's attributes
    /// (<https://html.spec.whatwg.org/multipage/parsing.html#create-an-element-for-the-token>).
    /// Without a definition the parser creates the element itself.
    fn construct_custom_element(
        &self,
        _name: &QualName,
        _attrs: &[Attribute],
        _registry: CustomElementRegistry,
    ) -> Option<NodeId> {
        None
    }

    /// The tree builder gave `node` a parent
    /// (<https://dom.spec.whatwg.org/#queue-a-tree-mutation-record>).
    fn on_child_added(&self, _node: NodeId) {}

    /// The tree builder is about to take `node` from its parent.
    fn on_child_removing(&self, _node: NodeId) {}

    /// The tree builder moved every child of `old_parent` to the end of
    /// `new_parent`, one after the other.
    fn on_children_moved(&self, _old_parent: NodeId, _new_parent: NodeId, _children: &[NodeId]) {}

    /// The tree builder popped an `option` element off the stack of open elements
    /// (<https://html.spec.whatwg.org/multipage/form-elements.html#the-option-element>, "children parsed steps").
    fn on_option_parsed(&self, _option: NodeId) {}

    // https://html.spec.whatwg.org/multipage/parsing.html#the-input-stream
    fn set_current_line(&self, _line_number: u64) {}
}

pub struct BorrowedMutator<'m, 'doc> {
    mutator: RefCell<&'m mut DocumentMutator<'doc>>,
}

impl<'m, 'doc> BorrowedMutator<'m, 'doc> {
    pub fn new(mutr: &'m mut DocumentMutator<'doc>) -> Self {
        Self {
            mutator: RefCell::new(mutr),
        }
    }
}

impl DocMutator for BorrowedMutator<'_, '_> {
    fn with_mutator<R>(&self, f: impl FnOnce(&mut DocumentMutator<'_>) -> R) -> R {
        f(&mut *self.mutator.borrow_mut())
    }

    fn with_document<R>(&self, f: impl FnOnce(&blitz_dom::BaseDocument) -> R) -> R {
        f(self.mutator.borrow().doc)
    }

    fn with_elem_name(&self, id: NodeId) -> Ref<'_, QualName> {
        Ref::map(self.mutator.borrow(), |mutr| {
            mutr.element_name(id)
                .expect("TreeSink::elem_name called on a node which is not an element!")
        })
    }
}

pub struct DocumentHtmlParser<H: DocMutator> {
    document_mutator: H,

    /// Errors that occurred during parsing.
    pub errors: RefCell<Vec<Cow<'static, str>>>,

    /// The document's quirks mode.
    pub quirks_mode: Cell<QuirksMode>,
    pub is_xml: bool,

    /// The registry the root of a parsed fragment gets
    /// (<https://html.spec.whatwg.org/multipage/parsing.html#parsing-html-fragments>).
    /// A document parser uses the document's own.
    fragment_registry: Option<CustomElementRegistry>,
}

impl<'m, 'doc> DocumentHtmlParser<BorrowedMutator<'m, 'doc>> {
    #[track_caller]
    pub fn new(
        mutr: &'m mut DocumentMutator<'doc>,
    ) -> DocumentHtmlParser<BorrowedMutator<'m, 'doc>> {
        DocumentHtmlParser::from_handle(BorrowedMutator::new(mutr))
    }
}

/// Detects documents without an XML or DOCTYPE declaration whose root `<html>` element
/// declares the XHTML namespace (e.g. `<html xmlns="http://www.w3.org/1999/xhtml">`)
fn root_element_has_xhtml_namespace(html: &str) -> bool {
    let rest = html.trim_start_matches('\u{feff}').trim_start();
    let Some(rest) = rest.strip_prefix("<html") else {
        return false;
    };
    let Some(tag_end) = rest.find('>') else {
        return false;
    };
    rest[..tag_end].contains("xmlns=\"http://www.w3.org/1999/xhtml\"")
        || rest[..tag_end].contains("xmlns='http://www.w3.org/1999/xhtml'")
}

fn parser_quirks(mode: blitz_dom::StyleQuirksMode) -> QuirksMode {
    match mode {
        blitz_dom::StyleQuirksMode::Quirks => QuirksMode::Quirks,
        blitz_dom::StyleQuirksMode::LimitedQuirks => QuirksMode::LimitedQuirks,
        blitz_dom::StyleQuirksMode::NoQuirks => QuirksMode::NoQuirks,
    }
}

fn style_quirks(mode: QuirksMode) -> blitz_dom::StyleQuirksMode {
    match mode {
        QuirksMode::Quirks => blitz_dom::StyleQuirksMode::Quirks,
        QuirksMode::LimitedQuirks => blitz_dom::StyleQuirksMode::LimitedQuirks,
        QuirksMode::NoQuirks => blitz_dom::StyleQuirksMode::NoQuirks,
    }
}

impl<H: DocMutator> DocumentHtmlParser<H> {
    pub fn from_handle(mutator: H) -> DocumentHtmlParser<H> {
        DocumentHtmlParser {
            document_mutator: mutator,
            errors: RefCell::new(Vec::new()),
            quirks_mode: Cell::new(QuirksMode::NoQuirks),
            is_xml: false,
            fragment_registry: None,
        }
    }

    /// The parent the tree builder is about to insert an element into
    /// (<https://html.spec.whatwg.org/multipage/parsing.html#appropriate-place-for-inserting-a-node>).
    fn intended_parent(&self, (node, fallback): (&NodeId, Option<&NodeId>)) -> NodeId {
        match fallback {
            None => *node,
            Some(fallback) => self
                .document_mutator
                .with_document(|doc| doc.get_node(*node).and_then(|node| node.parent))
                .unwrap_or(*fallback),
        }
    }

    /// The registry an element created for a token gets
    /// (<https://html.spec.whatwg.org/multipage/parsing.html#create-an-element-for-the-token>).
    fn registry_for_token(
        &self,
        name: &QualName,
        attrs: &[html5ever::Attribute],
        intended_parent: NodeId,
    ) -> CustomElementRegistry {
        let keeps_null = name.ns == ns!(html)
            && attrs.iter().any(|attr| {
                attr.name.ns == ns!() && attr.name.local.as_str() == "customelementregistry"
            });
        if keeps_null {
            return CustomElementRegistry::KeptNull;
        }
        self.document_mutator.with_document(|doc| {
            if let Some(registry) = self.fragment_registry
                && intended_parent == doc.root_node().id
            {
                return registry.inherited();
            }
            doc.look_up_custom_element_registry(intended_parent)
                .inherited()
        })
    }

    /// Whether the parser may insert `child` into `parent`. A script or a custom
    /// element reaction can move the open elements, so the insertion could give a
    /// node two parents or make it its own ancestor
    /// (<https://html.spec.whatwg.org/multipage/parsing.html#insert-an-element-at-the-adjusted-insertion-location>).
    fn can_insert(&self, mutr: &DocumentMutator<'_>, parent: NodeId, child: NodeId) -> bool {
        let Some(node) = mutr.doc.get_node(child) else {
            return false;
        };
        let Some(element) = node.data.downcast_element() else {
            return true;
        };
        if node.parent.is_some() {
            return false;
        }
        // https://html.spec.whatwg.org/multipage/parsing.html#parsing-html-fragments — the root of a fragment goes into a document of its own; here it is a temporary child of the live one.
        if self.fragment_registry.is_none()
            && parent == mutr.doc.root_node().id
            && mutr.child_ids(parent).iter().any(|&id| {
                mutr.doc
                    .get_node(id)
                    .is_some_and(|node| node.data.downcast_element().is_some())
            })
        {
            return false;
        }
        if node.children.is_empty()
            && element.shadow_root.is_none()
            && element.template_contents.is_none()
        {
            return true;
        }
        // https://dom.spec.whatwg.org/#concept-tree-host-including-inclusive-ancestor
        let mut ancestor = Some(parent);
        while let Some(id) = ancestor {
            if id == child {
                return false;
            }
            ancestor = mutr.doc.get_node(id).and_then(|node| match &node.data {
                NodeData::ShadowRoot { host, .. } => Some(*host),
                NodeData::Fragment { host } => *host,
                _ => node.parent,
            });
        }
        true
    }

    /// Whether the document already has a document element child.
    fn document_has_element(&self) -> bool {
        self.document_mutator.with_document(|doc| {
            let root = doc.root_node().id;
            doc.get_node(root).is_some_and(|node| {
                node.children.iter().any(|child| {
                    doc.get_node(*child)
                        .is_some_and(|node| node.data.downcast_element().is_some())
                })
            })
        })
    }

    /// Whether the document already has a doctype child: DOM permits at most
    /// one (<https://dom.spec.whatwg.org/#concept-node-ensure-pre-insert-validity>).
    fn document_has_doctype(&self) -> bool {
        self.document_mutator.with_document(|doc| {
            let root = doc.root_node().id;
            doc.get_node(root).is_some_and(|node| {
                node.children.iter().any(|child| {
                    doc.get_node(*child).is_some_and(|node| {
                        matches!(node.data, blitz_dom::NodeData::Doctype { .. })
                    })
                })
            })
        })
    }
}

impl DocumentHtmlParser<BorrowedMutator<'_, '_>> {
    /// Parse the input as HTML, without sniffing for XML/XHTML.
    ///
    /// Always uses the HTML parser regardless of DOCTYPE, `<?xml` prefix, or root
    /// `xmlns`. For XML (XHTML) documents use
    /// [`parse_xml_into_mutator`](Self::parse_xml_into_mutator), or use
    /// [`parse_markup_into_mutator`](Self::parse_markup_into_mutator) to sniff the
    /// content and choose between HTML and XML parsing automatically.
    pub fn parse_into_mutator<'a, 'd>(mutr: &'a mut DocumentMutator<'d>, html: &str) {
        let quirks_mode = parser_quirks(mutr.doc.quirks_mode());
        let scripting_enabled = mutr.doc.scripting_enabled();
        let mut sink = DocumentHtmlParser::new(mutr);
        sink.is_xml = false;
        let opts = ParseOpts {
            tokenizer: TokenizerOpts::default(),
            tree_builder: TreeBuilderOpts {
                exact_errors: false,
                // <https://html.spec.whatwg.org/multipage/scripting.html#the-noscript-element>
                scripting_enabled,
                iframe_srcdoc: false,
                // The doctype is a real document child; the sink keeps it.
                drop_doctype: false,
                quirks_mode,
            },
        };
        html5ever::parse_document(sink, opts)
            .from_utf8()
            .read_from(&mut html.as_bytes())
            .unwrap();
    }

    /// Parse the input as XML (XHTML), regardless of its content.
    ///
    /// Callers which know the document is XHTML from out-of-band information (a
    /// `Content-Type` header or an `.xht`/`.xhtml` file extension) should use this
    /// method rather than [`parse_markup_into_mutator`](Self::parse_markup_into_mutator),
    /// as content sniffing cannot detect all XHTML documents (e.g. ones with a plain
    /// `<!DOCTYPE html>` doctype).
    pub fn parse_xml_into_mutator<'a, 'd>(mutr: &'a mut DocumentMutator<'d>, xml: &str) {
        let mut sink = DocumentHtmlParser::new(mutr);
        sink.is_xml = true;
        xml5ever::driver::parse_document_expanding_entities(sink, Default::default(), xml);
    }

    /// Parse the input as HTML or XML (XHTML), sniffing the content to decide which
    /// parser to use.
    ///
    /// Callers which know the document type from out-of-band information should use
    /// [`parse_into_mutator`](Self::parse_into_mutator) or
    /// [`parse_xml_into_mutator`](Self::parse_xml_into_mutator) instead.
    pub fn parse_markup_into_mutator<'a, 'd>(mutr: &'a mut DocumentMutator<'d>, markup: &str) {
        let is_xhtml_doc = markup.starts_with("<?xml")
            || markup.starts_with("<!DOCTYPE") && {
                let first_line = markup.lines().next().unwrap();
                first_line.contains("XHTML") || first_line.contains("xhtml")
            }
            || root_element_has_xhtml_namespace(markup);

        if is_xhtml_doc {
            Self::parse_xml_into_mutator(mutr, markup);
        } else {
            Self::parse_into_mutator(mutr, markup);
        }
    }

    pub fn parse_inner_html_into_mutator<'a, 'd>(
        mutr: &'a mut DocumentMutator<'d>,
        element_id: NodeId,
        html: &str,
    ) {
        let quirks_mode = parser_quirks(mutr.doc.quirks_mode());
        let scripting_enabled = mutr.doc.scripting_enabled();
        let registry = mutr.doc.look_up_custom_element_registry(element_id);
        let mut sink = DocumentHtmlParser::new(mutr);
        sink.fragment_registry = Some(registry);

        let opts = ParseOpts {
            tokenizer: TokenizerOpts::default(),
            tree_builder: TreeBuilderOpts {
                exact_errors: false,
                // <https://html.spec.whatwg.org/multipage/scripting.html#the-noscript-element>
                scripting_enabled,
                iframe_srcdoc: false,
                drop_doctype: true,
                quirks_mode,
            },
        };
        html5ever::driver::parse_fragment_for_element(
            sink,
            opts,
            element_id,
            scripting_enabled,
            None,
        )
        .from_utf8()
        .read_from(&mut html.as_bytes())
        .unwrap();

        // html5ever creates a new fragment root node under the document node and parses the nodes into that fragment root.
        // So here we move the children of the fragment root to element_id and then drop the fragment root.
        // A template context receives its children in its template contents
        // instead: fragment parsing never opens the context element, so the
        // template modes have no open template to route into
        // (<https://html.spec.whatwg.org/multipage/parsing.html#parsing-html-fragments>).
        let document_id = mutr.doc.root_node().id;
        let fragment_root_id = mutr.last_child_id(document_id).unwrap();
        let child_ids = mutr.child_ids(fragment_root_id);
        let destination = {
            if mutr.is_template_element(element_id) {
                mutr.template_contents(element_id)
            } else {
                element_id
            }
        };
        mutr.append_children(destination, &child_ids);
        mutr.remove_and_drop_node(fragment_root_id);
    }
}

/// Create the streaming tokenizer/tree-builder pair for a document handle.
pub fn streaming_tokenizer<H: DocMutator + 'static>(
    handle: H,
    opts: ParseOpts,
) -> Tokenizer<TreeBuilder<NodeId, DocumentHtmlParser<H>>> {
    let sink = DocumentHtmlParser::from_handle(handle);
    let tree_builder = TreeBuilder::new(sink, opts.tree_builder);
    Tokenizer::new(tree_builder, opts.tokenizer)
}

impl<H: DocMutator> TreeSink for DocumentHtmlParser<H> {
    type Output = ();

    // we use the ID of the nodes in the tree as the handle
    type Handle = NodeId;

    // https://github.com/servo/html5ever/blob/main/markup5ever/interface/tree_builder.rs — `ElemName` must deref to `QualName`; the mutator handle lends it for the length of the callback.
    type ElemName<'a>
        = Ref<'a, QualName>
    where
        Self: 'a;

    fn finish(self) -> Self::Output {
        #[cfg(feature = "tracing")]
        for error in self.errors.borrow().iter() {
            tracing::error!("{error}");
        }
    }

    fn parse_error(&self, msg: Cow<'static, str>) {
        self.errors.borrow_mut().push(msg.clone());
        // Only XML documents drain into `parsererror`: HTML fragment parses
        // (`innerHTML`) share a live document whose error store must not grow
        // across parses.
        if self.is_xml {
            self.document_mutator
                .with_mutator(|mutr| mutr.doc.push_parse_error(msg.into_owned()));
        }
    }

    fn set_current_line(&self, line_number: u64) {
        self.document_mutator.set_current_line(line_number);
    }

    fn get_document(&self) -> Self::Handle {
        self.document_mutator
            .with_document(|doc| doc.root_node().id)
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        self.document_mutator.with_elem_name(*target)
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<html5ever::Attribute>,
        _flags: ElementFlags,
    ) -> Self::Handle {
        let attrs = attrs.into_iter().map(html5ever_to_blitz_attr).collect();
        let element = self
            .document_mutator
            .with_mutator(|mutr| mutr.create_element(name, attrs));
        // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
        self.document_mutator.on_node_inserted(element);
        element
    }

    fn create_element_for_token(
        &self,
        name: QualName,
        attrs: Vec<html5ever::Attribute>,
        _flags: ElementFlags,
        intended_parent: (&Self::Handle, Option<&Self::Handle>),
    ) -> Self::Handle {
        let registry =
            self.registry_for_token(&name, &attrs, self.intended_parent(intended_parent));
        let attrs: Vec<_> = attrs.into_iter().map(html5ever_to_blitz_attr).collect();
        let constructed = if self.fragment_registry.is_none()
            && name.ns == ns!(html)
            && is_valid_custom_element_name(&name.local)
        {
            self.document_mutator
                .construct_custom_element(&name, &attrs, registry)
        } else {
            None
        };
        let element = constructed.unwrap_or_else(|| {
            self.document_mutator.with_mutator(|mutr| {
                let element = mutr.create_element(name, attrs);
                mutr.set_custom_element_registry(element, registry);
                element
            })
        });
        // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
        self.document_mutator.on_node_inserted(element);
        element
    }

    fn create_comment(&self, text: StrTendril) -> Self::Handle {
        self.document_mutator
            .with_mutator(|mutr| mutr.create_comment_node(&text))
    }

    fn create_pi(&self, target: StrTendril, data: StrTendril) -> Self::Handle {
        // The XML declaration looks like a PI to the tokenizer but is not
        // a node. It only occurs before the document element, so a later
        // `<?xml?>` (malformed input with a reserved target) stays a real
        // PI (<https://www.w3.org/TR/xml/#sec-prolog-dtd>). `[Xx][Mm][Ll]`
        // targets are reserved (<https://www.w3.org/TR/xml#sec-pi>), so any
        // case variant before the root is prolog, not a node. Returns the
        // document as a sentinel (never appended: it is the root, not a
        // child) instead of allocating a node just to drop it.
        if target.eq_ignore_ascii_case("xml") && !self.document_has_element() {
            return self.get_document();
        }
        self.document_mutator
            .with_mutator(|mutr| mutr.create_processing_instruction_node(&target, &data))
    }

    fn append(&self, parent_id: &Self::Handle, child: NodeOrText<Self::Handle>) {
        // https://html.spec.whatwg.org/multipage/semantics.html#the-style-element — the `_parsing` mutations defer `<style>` recording to `pop`, so streaming text chunks do not reparse partial CSS.
        let inserted = self.document_mutator.with_mutator(|mutr| {
            let document = mutr.doc.root_node().id;
            match child {
                NodeOrText::AppendNode(id) => {
                    if id == document || !self.can_insert(mutr, *parent_id, id) {
                        return None;
                    }
                    mutr.append_children_parsing(*parent_id, &[id]);
                    Some(id)
                }
                // If content to append is text, first attempt to append it to the last child of parent.
                // Else create a new text node and append it to the parent
                NodeOrText::AppendText(text) => {
                    let last_child_id = mutr.last_child_id(*parent_id);
                    let has_appended = if let Some(id) = last_child_id {
                        mutr.append_text_to_node_parsing(id, &text).is_ok()
                    } else {
                        false
                    };
                    if has_appended {
                        None
                    } else {
                        let new_child_id = mutr.create_text_node(&text);
                        mutr.append_children_parsing(*parent_id, &[new_child_id]);
                        Some(new_child_id)
                    }
                }
            }
        });
        if let Some(id) = inserted {
            // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
            self.document_mutator.on_node_inserted(id);
            self.document_mutator.on_child_added(id);
        }
    }

    // Note: The tree builder promises we won't have a text node after the insertion point.
    // https://github.com/servo/html5ever/blob/main/rcdom/lib.rs#L338
    fn append_before_sibling(&self, sibling_id: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        // https://html.spec.whatwg.org/multipage/semantics.html#the-style-element — the `_parsing` mutations defer `<style>` recording to `pop`, so streaming text chunks do not reparse partial CSS.
        let inserted = self.document_mutator.with_mutator(|mutr| {
            let document = mutr.doc.root_node().id;
            match new_node {
                NodeOrText::AppendNode(id) => {
                    let parent = mutr.parent_id(*sibling_id)?;
                    if id == document || !self.can_insert(mutr, parent, id) {
                        return None;
                    }
                    mutr.insert_nodes_before_parsing(*sibling_id, &[id]);
                    Some(id)
                }
                // If content to append is text, first attempt to append it to the node before sibling_node
                // Else create a new text node and insert it before sibling_node
                NodeOrText::AppendText(text) => {
                    let previous_sibling_id = mutr.previous_sibling_id(*sibling_id);
                    let has_appended = if let Some(id) = previous_sibling_id {
                        mutr.append_text_to_node_parsing(id, &text).is_ok()
                    } else {
                        false
                    };
                    if has_appended {
                        None
                    } else {
                        let new_child_id = mutr.create_text_node(&text);
                        mutr.insert_nodes_before_parsing(*sibling_id, &[new_child_id]);
                        Some(new_child_id)
                    }
                }
            }
        });
        if let Some(id) = inserted {
            // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes
            self.document_mutator.on_node_inserted(id);
            self.document_mutator.on_child_added(id);
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        if self.document_mutator.with_document(|doc| {
            doc.get_node(*element)
                .is_some_and(|node| node.parent.is_some())
        }) {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        // The doctype is a real child of the document
        // (<https://html.spec.whatwg.org/multipage/parsing.html#the-initial-insertion-mode>).
        // DOM permits at most one doctype child: the parser calls once, but
        // guard so a second never lands in the tree
        // (<https://dom.spec.whatwg.org/#concept-node-ensure-pre-insert-validity>).
        if self.document_has_doctype() {
            debug_assert!(false, "second doctype ignored");
            return;
        }
        let doctype = self.document_mutator.with_mutator(|mutr| {
            let document = mutr.doc.root_node().id;
            let doctype = mutr.create_doctype_node(&name, &public_id, &system_id);
            mutr.append_children(document, &[doctype]);
            doctype
        });
        self.document_mutator.on_child_added(doctype);
    }

    // https://html.spec.whatwg.org/multipage/semantics.html#the-style-element — "Update a style block" when the `<style>` element is popped off the stack of open elements (also at EOF, when html5ever drains that stack).
    fn pop(&self, elem: &Self::Handle) {
        let (is_style, is_option) = self.document_mutator.with_document(|doc| {
            doc.get_node(*elem)
                .filter(|node| node.flags.is_in_document())
                .and_then(|node| node.data.downcast_element())
                .map_or((false, false), |element| {
                    (
                        element.name.local == local_name!("style"),
                        element.name.ns == ns!(html) && element.name.local == local_name!("option"),
                    )
                })
        });
        if is_style {
            self.document_mutator
                .with_mutator(|mutr| mutr.record_style_node(*elem));
        }
        if is_option {
            self.document_mutator.on_option_parsed(*elem);
        }
    }

    // https://html.spec.whatwg.org/multipage/form-elements.html#the-option-element — html5ever reports an `</option>` end tag here instead of through `pop`.
    fn maybe_clone_an_option_into_selectedcontent(&self, option: &Self::Handle) {
        self.document_mutator.on_option_parsed(*option);
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        // Parse a template element's children into its (detached, inert)
        // "template contents" fragment node rather than into the element itself
        self.document_mutator
            .with_mutator(|mutr| mutr.template_contents(*target))
    }

    // https://dom.spec.whatwg.org/#document-allow-declarative-shadow-roots
    fn allow_declarative_shadow_roots(&self, _intended_parent: &Self::Handle) -> bool {
        self.document_mutator
            .with_document(|doc| doc.allow_declarative_shadow_roots())
    }

    // https://html.spec.whatwg.org/multipage/parsing.html#parsing-main-inhead — a "template" start tag with a shadowrootmode.
    fn attach_declarative_shadow(
        &self,
        host: &Self::Handle,
        template: &Self::Handle,
        attrs: &[html5ever::Attribute],
    ) -> bool {
        let value = |name: &str| {
            attrs
                .iter()
                .find(|attr| attr.name.local.as_str() == name)
                .map(|attr| &*attr.value)
        };
        let custom_element_registry = if value("shadowrootcustomelementregistry").is_some() {
            CustomElementRegistry::KeptNull
        } else {
            self.document_mutator.with_document(|doc| {
                // https://html.spec.whatwg.org/multipage/scripting.html#template-contents — the contents belong to an inert document, whose registry is null.
                if doc.is_in_template_contents(*host) {
                    CustomElementRegistry::Null
                } else {
                    doc.custom_element_registry()
                }
            })
        };
        let init = ShadowRootInit {
            closed: value("shadowrootmode").is_some_and(|mode| mode.eq_ignore_ascii_case("closed")),
            delegates_focus: value("shadowrootdelegatesfocus").is_some(),
            serializable: value("shadowrootserializable").is_some(),
            clonable: value("shadowrootclonable").is_some(),
            manual_slot_assignment: value("shadowrootslotassignment")
                .is_some_and(|mode| mode.eq_ignore_ascii_case("manual")),
            declarative: true,
            custom_element_registry,
        };
        self.document_mutator
            .with_mutator(|mutr| mutr.attach_declarative_shadow_root(*host, *template, init))
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.quirks_mode.set(mode);
        // A caller-supplied mode stays. Otherwise the parser's decision
        // becomes the stylist's mode
        // (<https://html.spec.whatwg.org/multipage/parsing.html#the-initial-insertion-mode>).
        self.document_mutator
            .with_mutator(|mutr| mutr.doc.set_quirks_mode(style_quirks(mode)));
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<html5ever::Attribute>) {
        let attrs = attrs.into_iter().map(html5ever_to_blitz_attr).collect();
        self.document_mutator
            .with_mutator(|mutr| mutr.add_attrs_if_missing(*target, attrs));
        // https://html.spec.whatwg.org/multipage/parsing.html#creating-and-inserting-nodes — an implicitly created `<html>`/`<body>` gains its attributes after insertion.
        self.document_mutator.on_node_inserted(*target);
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        self.document_mutator.on_child_removing(*target);
        self.document_mutator
            .with_mutator(|mutr| mutr.remove_node(*target));
    }

    fn reparent_children(&self, old_parent_id: &Self::Handle, new_parent_id: &Self::Handle) {
        let children = self.document_mutator.with_mutator(|mutr| {
            let children = mutr.child_ids(*old_parent_id);
            mutr.reparent_children(*old_parent_id, *new_parent_id);
            children
        });
        self.document_mutator
            .on_children_moved(*old_parent_id, *new_parent_id, &children);
    }
}

impl<H: DocMutator> XmlTreeSink for DocumentHtmlParser<H> {
    fn create_cdata_section(&self, contents: StrTendril) -> Self::Handle {
        self.document_mutator
            .with_mutator(|mutr| mutr.create_cdata_section_node(&contents))
    }
}

#[test]
fn parses_some_html() {
    use blitz_dom::{BaseDocument, DocumentConfig};

    let html = "<!DOCTYPE html><html><body><h1>hello world</h1></body></html>";
    let mut doc = BaseDocument::new(DocumentConfig::default());
    let mut mutr = doc.mutate();
    let sink = DocumentHtmlParser::new(&mut mutr);

    html5ever::parse_document(sink, Default::default())
        .from_utf8()
        .read_from(&mut html.as_bytes())
        .unwrap();

    drop(mutr);
    doc.print_tree()

    // Now our tree should have some nodes in it
}
