//! CSSOM stylesheet access (`document.styleSheets`, `CSSStyleSheet`,
//! `CSSRuleList`, `CSSRule` and friends) backed by stylo's stylesheet objects.
//!
//! Stylesheets are identified by the `NodeId` of their owner node (`<style>` or
//! `<link>`), and rules by a *path* of indices from the stylesheet's top-level
//! rule list down through nested rule lists (`@media`, `@supports`, nested
//! style rules, `@keyframes`, ...). An empty path denotes the stylesheet's own
//! top-level rule list.

use cssparser::Parser;
use selectors::matching::QuirksMode;
use selectors::parser::{ParseRelative, SelectorList};
use style::font_face::FontFaceRule;
use style::invalidation::stylesheets::RuleChangeKind;
use style::parser::ParserContext;
use style::properties::font_face::DescriptorId as FontFaceDescriptorId;
use style::properties::{
    Importance, PropertyDeclarationBlock, PropertyId, SourcePropertyDeclaration,
    parse_one_declaration_into,
};
use style::selector_parser::SelectorParser;
use style::servo_arc::Arc as ServoArc;
use style::shared_lock::{Locked, SharedRwLockReadGuard, ToCssWithGuard};
use style::stylesheets::import_rule::ImportSheet;
use style::stylesheets::keyframes_rule::{Keyframe, KeyframeSelectors, KeyframesRule};
use style::stylesheets::{
    AllowImportRules, CssRule, CssRuleRef, CssRuleType, CssRuleTypes, CssRules, DocumentStyleSheet,
    Origin, OriginSet, RulesMutateError, Stylesheet, StylesheetContents, StylesheetInDocument,
    UrlExtraData,
};
use style::values::KeyframesName;
use style_traits::{CssStringWriter, ParsingMode, ToCss};
// For `SelectorList::to_css_string`
use cssparser::ToCss as _;

use blitz_traits::node_id::NodeId;

use crate::BaseDocument;
use crate::net::StylesheetLoader;

/// One engine stylesheet CSSOM can address, including after it leaves the
/// document cascade
/// (<https://drafts.csswg.org/cssom/#remove-a-css-style-sheet>).
pub(crate) struct CssomSheetRecord {
    pub sheet: DocumentStyleSheet,
    pub origin_clean: bool,
    pub live: bool,
    /// Shadow roots whose `AuthorStyles` currently include this sheet (either
    /// owned by a `<style>`/`<link>` inside the shadow tree or adopted via
    /// `ShadowRoot.adoptedStyleSheets`).
    pub shadow_roots: Vec<NodeId>,
    /// The element that owns this sheet, or `None` for a sheet reached only
    /// through an `@import` rule or created by the `CSSStyleSheet` constructor
    /// (<https://drafts.csswg.org/cssom/#dom-stylesheet-ownernode>).
    pub owner: Option<NodeId>,
    /// Whether the sheet was created by the `CSSStyleSheet` constructor. A
    /// constructable sheet has no owner, keeps its rules free-standing, and
    /// never loads an `@import`
    /// (<https://drafts.csswg.org/cssom/#dom-cssstylesheet-cssstylesheet>).
    pub constructable: bool,
    /// Whether script has a `CSSStyleSheet` for this sheet. An owner's
    /// replaced or removed sheet must outlive its owner only when script can
    /// still reach it
    /// (<https://drafts.csswg.org/cssom/#remove-a-css-style-sheet>).
    pub held_by_script: bool,
}

/// Errors from CSSOM mutation operations, mirroring the `DOMException` names
/// which the corresponding JavaScript APIs throw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CssomError {
    /// The owner node has no associated stylesheet, or the rule path does not
    /// resolve to a rule (list).
    NotFound,
    /// `SyntaxError`
    Syntax,
    /// `IndexSizeError`
    IndexSize,
    /// `HierarchyRequestError`
    HierarchyRequest,
    /// `InvalidStateError`
    InvalidState,
    /// `NotSupportedError`
    NotSupported,
}

impl CssomError {
    /// The `DOMException` name corresponding to this error
    pub fn dom_exception_name(self) -> &'static str {
        match self {
            Self::NotFound => "NotFoundError",
            Self::Syntax => "SyntaxError",
            Self::IndexSize => "IndexSizeError",
            Self::HierarchyRequest => "HierarchyRequestError",
            Self::InvalidState => "InvalidStateError",
            Self::NotSupported => "NotSupportedError",
        }
    }
}

impl From<RulesMutateError> for CssomError {
    fn from(err: RulesMutateError) -> Self {
        match err {
            RulesMutateError::Syntax => Self::Syntax,
            RulesMutateError::IndexSize => Self::IndexSize,
            RulesMutateError::HierarchyRequest => Self::HierarchyRequest,
            RulesMutateError::InvalidState => Self::InvalidState,
        }
    }
}

/// A snapshot of the CSSOM-visible attributes of a rule
#[derive(Debug, Clone)]
pub struct CssRuleInfo {
    /// The name of the CSSOM interface for the rule (e.g. `"CSSStyleRule"`)
    pub interface: &'static str,
    /// The legacy `CSSRule.type` constant (0 for rules without one)
    pub rule_type: u16,
    /// `CSSRule.cssText`
    pub css_text: String,
    /// Whether the rule has a child rule list (`cssRules`)
    pub has_child_rules: bool,
    /// Whether the rule has a `style` declaration block
    pub has_style: bool,
    /// Additional interface-specific string attributes (e.g. `selectorText`)
    pub attributes: Vec<(&'static str, String)>,
}

/// A rule list that CSSOM rule paths can index into
#[derive(Clone)]
enum RuleList {
    Css(ServoArc<Locked<CssRules>>),
    Keyframes(ServoArc<Locked<KeyframesRule>>),
}

/// A rule resolved from a CSSOM rule path
#[derive(Clone)]
enum RuleHandle {
    Rule(CssRule),
    Keyframe(ServoArc<Locked<Keyframe>>),
}

/// The declarations of a rule (`CSSRule.style`)
enum DeclarationTarget {
    Block {
        block: ServoArc<Locked<PropertyDeclarationBlock>>,
        rule_type: CssRuleType,
    },
    FontFace(ServoArc<Locked<FontFaceRule>>),
}

fn child_rule_list(rule: &CssRule, guard: &SharedRwLockReadGuard) -> Option<RuleList> {
    let rules = match rule {
        CssRule::Style(r) => r.read_with(guard).rules.clone()?,
        CssRule::Media(r) => r.rules.clone(),
        CssRule::Supports(r) => r.rules.clone(),
        CssRule::Container(r) => r.rules.clone(),
        CssRule::Page(r) => r.read_with(guard).rules.clone(),
        CssRule::Document(r) => r.rules.clone(),
        CssRule::LayerBlock(r) => r.rules.clone(),
        CssRule::Scope(r) => r.rules.clone(),
        CssRule::StartingStyle(r) => r.rules.clone(),
        CssRule::Keyframes(r) => return Some(RuleList::Keyframes(r.clone())),
        _ => return None,
    };
    Some(RuleList::Css(rules))
}

fn declaration_target(
    handle: &RuleHandle,
    guard: &SharedRwLockReadGuard,
) -> Option<DeclarationTarget> {
    let (block, rule_type) = match handle {
        RuleHandle::Keyframe(k) => (k.read_with(guard).block.clone(), CssRuleType::Keyframe),
        RuleHandle::Rule(rule) => match rule {
            CssRule::Style(r) => (r.read_with(guard).block.clone(), CssRuleType::Style),
            CssRule::Page(r) => (r.read_with(guard).block.clone(), CssRuleType::Page),
            CssRule::Margin(r) => (r.block.clone(), CssRuleType::Margin),
            CssRule::NestedDeclarations(r) => (
                r.read_with(guard).block.clone(),
                CssRuleType::NestedDeclarations,
            ),
            CssRule::PositionTry(r) => (r.read_with(guard).block.clone(), CssRuleType::PositionTry),
            CssRule::FontFace(r) => return Some(DeclarationTarget::FontFace(r.clone())),
            _ => return None,
        },
    };
    Some(DeclarationTarget::Block { block, rule_type })
}

fn css_rule_interface(rule: &CssRule) -> &'static str {
    match rule {
        CssRule::Style(_) => "CSSStyleRule",
        CssRule::Namespace(_) => "CSSNamespaceRule",
        CssRule::Import(_) => "CSSImportRule",
        CssRule::Media(_) => "CSSMediaRule",
        CssRule::CustomMedia(_) => "CSSCustomMediaRule",
        CssRule::Container(_) => "CSSContainerRule",
        CssRule::FontFace(_) => "CSSFontFaceRule",
        CssRule::FontFeatureValues(_) => "CSSFontFeatureValuesRule",
        CssRule::FontPaletteValues(_) => "CSSFontPaletteValuesRule",
        CssRule::CounterStyle(_) => "CSSCounterStyleRule",
        CssRule::Keyframes(_) => "CSSKeyframesRule",
        CssRule::Margin(_) => "CSSMarginRule",
        CssRule::Supports(_) => "CSSSupportsRule",
        CssRule::Page(_) => "CSSPageRule",
        CssRule::Property(_) => "CSSPropertyRule",
        CssRule::Document(_) => "CSSMozDocumentRule",
        CssRule::LayerBlock(_) => "CSSLayerBlockRule",
        CssRule::LayerStatement(_) => "CSSLayerStatementRule",
        CssRule::Scope(_) => "CSSScopeRule",
        CssRule::StartingStyle(_) => "CSSStartingStyleRule",
        CssRule::AppearanceBase(_) => "CSSAppearanceBaseRule",
        CssRule::PositionTry(_) => "CSSPositionTryRule",
        CssRule::NestedDeclarations(_) => "CSSNestedDeclarations",
        CssRule::ViewTransition(_) => "CSSViewTransitionRule",
    }
}

/// Join the CSS serializations of `items` with `", "`
fn comma_separated<'a, T: ToCss + 'a>(items: impl IntoIterator<Item = &'a T>) -> String {
    let mut css = CssStringWriter::new();
    for (i, item) in items.into_iter().enumerate() {
        if i > 0 {
            css.push_str(", ");
        }
        let _ = item.to_css(&mut style_traits::CssWriter::new(&mut css));
    }
    css
}

fn rule_attributes(rule: &CssRule, guard: &SharedRwLockReadGuard) -> Vec<(&'static str, String)> {
    match rule {
        CssRule::Style(r) => {
            vec![("selectorText", r.read_with(guard).selectors.to_css_string())]
        }
        CssRule::Namespace(r) => vec![
            ("namespaceURI", r.url.to_string()),
            (
                "prefix",
                r.prefix.as_ref().map(|p| p.to_string()).unwrap_or_default(),
            ),
        ],
        CssRule::Import(r) => {
            let r = r.read_with(guard);
            vec![
                ("href", r.url.as_str().to_string()),
                (
                    "media",
                    r.stylesheet
                        .media(guard)
                        .map(|m| m.to_css_string())
                        .unwrap_or_default(),
                ),
                (
                    "supportsText",
                    r.supports
                        .as_ref()
                        .map(|supports| supports.condition.to_css_string())
                        .unwrap_or_default(),
                ),
            ]
        }
        CssRule::Media(r) => {
            let media = r.media_queries.read_with(guard).to_css_string();
            vec![("conditionText", media.clone()), ("media", media)]
        }
        CssRule::Supports(r) => vec![("conditionText", r.condition.to_css_string())],
        CssRule::Container(r) => vec![("conditionText", r.conditions.to_css_string())],
        CssRule::Page(r) => vec![("selectorText", r.read_with(guard).selectors.to_css_string())],
        CssRule::Keyframes(r) => vec![
            // `name` is the raw keyframes name: CSSOM quotes it only when it
            // serializes the rule, never in the attribute
            // (<https://drafts.csswg.org/css-animations-1/#dom-csskeyframesrule-name>).
            ("name", r.read_with(guard).name.as_atom().to_string()),
        ],
        CssRule::LayerBlock(r) => vec![(
            "name",
            r.name
                .as_ref()
                .map(|n| n.to_css_string())
                .unwrap_or_default(),
        )],
        CssRule::LayerStatement(r) => vec![("nameList", comma_separated(r.names.iter()))],
        CssRule::Property(r) => {
            let mut attrs = vec![("name", r.name.to_css_string())];
            for (attr, id) in [
                ("syntax", style::properties::property::DescriptorId::Syntax),
                (
                    "inherits",
                    style::properties::property::DescriptorId::Inherits,
                ),
                (
                    "initialValue",
                    style::properties::property::DescriptorId::InitialValue,
                ),
            ] {
                let mut css = CssStringWriter::new();
                let _ = r.descriptors.get(id, &mut css);
                attrs.push((attr, css));
            }
            attrs
        }
        CssRule::CounterStyle(r) => vec![("name", r.read_with(guard).name().to_css_string())],
        CssRule::FontFeatureValues(r) => {
            vec![("fontFamily", comma_separated(r.family_names.iter()))]
        }
        CssRule::FontPaletteValues(r) => vec![
            ("name", r.name.to_css_string()),
            ("fontFamily", comma_separated(r.family_names.iter())),
            (
                "basePalette",
                r.base_palette
                    .as_ref()
                    .map(|b| b.to_css_string())
                    .unwrap_or_default(),
            ),
            ("overrideColors", comma_separated(r.override_colors.iter())),
        ],
        CssRule::Margin(r) => vec![("name", format!("{:?}", r.rule_type))],
        CssRule::PositionTry(r) => vec![("name", r.read_with(guard).name.to_css_string())],
        _ => Vec::new(),
    }
}

impl BaseDocument {
    /// The owner nodes (`<style>` / `<link>` elements) of the document's author
    /// stylesheets (`document.styleSheets`), in tree order.
    ///
    /// Node id is not document order: `moveBefore` keeps the id and changes
    /// position. This matches the order `add_stylesheet_for_node` inserts
    /// into the stylist
    /// (<https://drafts.csswg.org/cssom/#concept-document-or-shadow-root-css-style-sheets>).
    pub fn stylesheet_owner_nodes(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.stylesheet_owners_in_tree_order().into_iter()
    }

    pub(crate) fn stylesheet_owners_in_tree_order(&self) -> Vec<NodeId> {
        let mut owners: Vec<NodeId> = self.nodes_to_stylesheet.keys().copied().collect();
        owners.sort_by(|left, right| {
            if self.precedes_in_tree_order(*left, *right) {
                std::cmp::Ordering::Less
            } else if self.precedes_in_tree_order(*right, *left) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });
        owners
    }

    /// The owner nodes (`<style>` / `<link>` elements) of `shadow_root`'s
    /// author stylesheets (`shadowRoot.styleSheets`), in tree order.
    pub fn shadow_stylesheet_owner_nodes(&self, shadow_root: NodeId) -> Vec<NodeId> {
        let mut owners: Vec<NodeId> = self
            .shadow_nodes_to_stylesheet
            .iter()
            .filter_map(|(owner, (sr, _))| (*sr == shadow_root).then_some(*owner))
            .collect();
        owners.sort_by(|left, right| {
            if self.precedes_in_tree_order(*left, *right) {
                std::cmp::Ordering::Less
            } else if self.precedes_in_tree_order(*right, *left) {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });
        owners
    }

    /// Whether `node_id` currently owns a stylesheet
    pub fn node_has_stylesheet(&self, node_id: NodeId) -> bool {
        self.nodes_to_stylesheet.contains_key(&node_id)
            || self.shadow_nodes_to_stylesheet.contains_key(&node_id)
    }

    /// A counter which changes whenever the set of stylesheets (or the
    /// stylesheet object owned by some node) changes. CSSOM wrappers use it to
    /// detect that rule data cached on the script side is stale.
    pub fn stylesheet_generation(&self) -> u64 {
        self.stylesheet_generation
    }

    /// The live CSSOM sheet id for `node_id`, if it currently owns a sheet.
    pub fn node_cssom_sheet_id(&self, node_id: NodeId) -> Option<u64> {
        self.node_cssom_sheet.get(&node_id).copied()
    }

    /// The live CSSOM sheet id for `node_id`, marked as held by script so the
    /// sheet stays addressable after `node_id` replaces or drops it
    /// (<https://drafts.csswg.org/cssom/#associated-css-style-sheet>).
    pub fn hold_node_cssom_sheet_for_script(&mut self, node_id: NodeId) -> Option<u64> {
        let id = self.node_cssom_sheet.get(&node_id).copied()?;
        if let Some(record) = self.cssom_sheets.get_mut(&id) {
            record.held_by_script = true;
        }
        Some(id)
    }

    /// `Some(flag)` when `sheet_id` still names a sheet. `None` when it does not.
    pub fn cssom_sheet_origin_clean(&self, sheet_id: u64) -> Option<bool> {
        self.cssom_sheets
            .get(&sheet_id)
            .map(|record| record.origin_clean)
    }

    fn cssom_sheet(&self, sheet_id: u64) -> Option<&DocumentStyleSheet> {
        self.cssom_sheets.get(&sheet_id).map(|record| &record.sheet)
    }

    /// Whether the stylesheet owned by `node_id` has been disabled through the
    /// CSSOM (`CSSStyleSheet.disabled` / `HTMLStyleElement.disabled` /
    /// `HTMLLinkElement.disabled`). `false` if the node owns no stylesheet.
    pub fn stylesheet_disabled(&self, node_id: NodeId) -> bool {
        self.nodes_to_stylesheet
            .get(&node_id)
            .or_else(|| self.shadow_nodes_to_stylesheet.get(&node_id).map(|(_, s)| s))
            .is_some_and(|sheet| sheet.0.disabled())
    }

    /// Set the disabled flag of the stylesheet owned by `node_id`. A disabled
    /// stylesheet stays associated with its owner node but its rules no longer
    /// apply to the document.
    ///
    /// Returns `false` if the node owns no stylesheet.
    pub fn set_stylesheet_disabled(&mut self, node_id: NodeId, disabled: bool) -> bool {
        if let Some((shadow_id, sheet)) = self.shadow_nodes_to_stylesheet.get(&node_id) {
            let shadow_id = *shadow_id;
            if sheet.0.set_disabled(disabled) {
                if let Some(crate::node::NodeData::ShadowRoot { author_styles, .. }) =
                    self.nodes.get_mut(shadow_id).map(|node| &mut node.data)
                {
                    author_styles.0.stylesheets.force_dirty();
                }
                self.mark_shadow_tree_dirty(shadow_id);
            }
            return true;
        }
        let Some(sheet) = self.nodes_to_stylesheet.get(&node_id) else {
            return false;
        };
        if sheet.0.set_disabled(disabled) {
            self.stylist
                .force_stylesheet_origins_dirty(OriginSet::all());
            self.has_changes = true;
        }
        true
    }

    fn dirty_sheet_shadows(&mut self, sheet_id: u64) {
        let Some(shadow_roots) = self
            .cssom_sheets
            .get(&sheet_id)
            .map(|record| record.shadow_roots.clone())
        else {
            return;
        };
        for shadow_id in shadow_roots {
            if let Some(crate::node::NodeData::ShadowRoot { author_styles, .. }) =
                self.nodes.get_mut(shadow_id).map(|node| &mut node.data)
            {
                author_styles.0.stylesheets.force_dirty();
            }
            self.mark_shadow_tree_dirty(shadow_id);
        }
    }

    fn stylesheet_loader(&self) -> StylesheetLoader {
        StylesheetLoader {
            tx: self.tx.clone(),
            doc_id: self.id(),
            net_provider: self.net_provider.clone(),
            shell_provider: self.shell_provider.clone(),
            abort_signal: self.abort_signal.clone(),
            import_depth: 0,
            // A rule inserted through the CSSOM has no sheet location to
            // refer with, so its subresource requests use the document's
            // referrer and policy.
            sheet_url: None,
        }
    }

    /// Resolve `path` to the rule it denotes. The rule's ancestors (outermost
    /// first) are passed to `on_ancestor` as they are traversed.
    fn resolve_rule(
        sheet: &DocumentStyleSheet,
        guard: &SharedRwLockReadGuard,
        path: &[usize],
        on_ancestor: impl FnMut(&CssRule),
    ) -> Option<RuleHandle> {
        let (index, parent_path) = path.split_last()?;
        let list = Self::resolve_rule_list(sheet, guard, parent_path, on_ancestor)?;
        Some(match list {
            RuleList::Css(rules) => RuleHandle::Rule(rules.read_with(guard).0.get(*index)?.clone()),
            RuleList::Keyframes(keyframes) => {
                RuleHandle::Keyframe(keyframes.read_with(guard).keyframes.get(*index)?.clone())
            }
        })
    }

    /// Resolve `path` to the rule list owned by the rule it denotes (or the
    /// stylesheet's top-level rule list for an empty path). The ancestor rules
    /// of that list (outermost first, including the rule at `path` itself) are
    /// passed to `on_ancestor` as they are traversed.
    fn resolve_rule_list(
        sheet: &DocumentStyleSheet,
        guard: &SharedRwLockReadGuard,
        path: &[usize],
        mut on_ancestor: impl FnMut(&CssRule),
    ) -> Option<RuleList> {
        let mut list = RuleList::Css(sheet.contents(guard).rules.clone());
        for &index in path {
            let RuleList::Css(rules) = &list else {
                return None;
            };
            let rules = rules.read_with(guard);
            let rule = rules.0.get(index)?;
            let child_list = child_rule_list(rule, guard)?;
            on_ancestor(rule);
            list = child_list;
        }
        Some(list)
    }

    /// [`Self::resolve_rule_list`], also collecting the ancestor rules
    fn resolve_rule_list_with_ancestors(
        sheet: &DocumentStyleSheet,
        guard: &SharedRwLockReadGuard,
        path: &[usize],
    ) -> Option<(Vec<CssRule>, RuleList)> {
        let mut ancestors = Vec::with_capacity(path.len());
        let list =
            Self::resolve_rule_list(sheet, guard, path, |rule| ancestors.push(rule.clone()))?;
        Some((ancestors, list))
    }

    /// The number of rules in the rule list at `path` (`CSSRuleList.length`)
    pub fn stylesheet_rule_count(&self, node_id: NodeId, path: &[usize]) -> Option<usize> {
        self.cssom_rule_count(self.node_cssom_sheet.get(&node_id).copied()?, path)
    }

    /// [`Self::stylesheet_rule_count`] for a CSSOM sheet id, including a sheet
    /// that has left the document.
    pub fn cssom_rule_count(&self, sheet_id: u64, path: &[usize]) -> Option<usize> {
        let sheet = self.cssom_sheet(sheet_id)?;
        let guard = self.guard.read();
        let list = Self::resolve_rule_list(sheet, &guard, path, |_| {})?;
        Some(match list {
            RuleList::Css(rules) => rules.read_with(&guard).0.len(),
            RuleList::Keyframes(keyframes) => keyframes.read_with(&guard).keyframes.len(),
        })
    }

    /// The CSSOM sheet id for the sheet an `@import` rule imports, or `None`
    /// when the rule at `path` is not an import with a loaded sheet. The
    /// record has no owner node, so `CSSStyleSheet.ownerNode` is null while
    /// `parentStyleSheet` and `ownerRule` point at the importing sheet and
    /// rule
    /// (<https://drafts.csswg.org/cssom/#dom-cssimportrule-stylesheet>).
    /// The record [`Self::register_imported_cssom_sheet`] already made for
    /// the imported sheet answers first, so the `@font-face` outcomes the
    /// walk reported under it stay findable at the id script sees.
    pub fn cssom_import_sheet(&mut self, sheet_id: u64, path: &[usize]) -> Option<u64> {
        let record = self.cssom_sheets.get(&sheet_id)?;
        let sheet = record.sheet.clone();
        let origin_clean = record.origin_clean;
        let imported = {
            let guard = self.guard.read();
            let handle = Self::resolve_rule(&sheet, &guard, path, |_| {})?;
            let RuleHandle::Rule(CssRule::Import(import)) = handle else {
                return None;
            };
            match &import.read_with(&guard).stylesheet {
                ImportSheet::Sheet(imported) => DocumentStyleSheet(imported.clone()),
                // A pending import has no sheet yet, and a refused one never
                // gets one
                // (<https://drafts.csswg.org/cssom/#dom-cssimportrule-stylesheet>).
                ImportSheet::Pending | ImportSheet::Refused => return None,
            }
        };
        if let Some(existing) = self
            .imported_cssom_sheets
            .iter()
            .find(|(registered, _)| ServoArc::ptr_eq(registered, &imported.0))
        {
            return Some(existing.1);
        }
        Some(self.register_imported_cssom_sheet(&imported, origin_clean))
    }

    /// The CSSOM id for an `@import`-loaded sheet, registering it under a
    /// fresh id on first use. The record has no owner node. `load_resource`
    /// registers when the import installs the sheet, so the `@font-face` walk
    /// reports its rules at the id script later gets from
    /// `CSSImportRule.styleSheet`; the second call answers that same record.
    /// Sheets are keyed by identity because one import rule keeps one sheet.
    pub fn register_imported_cssom_sheet(
        &mut self,
        sheet: &DocumentStyleSheet,
        origin_clean: bool,
    ) -> u64 {
        if let Some((_, id)) = self
            .imported_cssom_sheets
            .iter()
            .find(|(registered, _)| ServoArc::ptr_eq(registered, &sheet.0))
        {
            return *id;
        }
        let id = self.next_cssom_sheet;
        self.next_cssom_sheet = self.next_cssom_sheet.saturating_add(1);
        self.cssom_sheets.insert(
            id,
            CssomSheetRecord {
                sheet: sheet.clone(),
                origin_clean,
                live: true,
                shadow_roots: Vec::new(),
                owner: None,
                constructable: false,
                held_by_script: false,
            },
        );
        self.imported_cssom_sheets.push((sheet.0.clone(), id));
        id
    }

    /// Parses `text` as a media query list. An invalid list parses to the
    /// queries it does contain, as the CSSOM `mediaText` setter requires
    /// (<https://drafts.csswg.org/cssom/#dom-medialist-mediatext>).
    fn parse_media_list(&self, text: &str) -> style::media_queries::MediaList {
        let url_data = self.url.url_extra_data();
        let mut context = ParserContext::new(
            Origin::Author,
            &url_data,
            None,
            ParsingMode::DEFAULT,
            QuirksMode::NoQuirks,
            Default::default(),
            None,
            None,
            Default::default(),
        );
        let mut parser = Parser::new(text);
        style::media_queries::MediaList::parse(&mut context, &mut parser)
    }

    /// Parsed contents for a constructable sheet. Relative references resolve
    /// against `base_url`, or the document base URL when the constructor gave
    /// none
    /// (<https://drafts.csswg.org/cssom/#dom-cssstylesheetinit-baseurl>).
    fn make_constructable_contents(
        &self,
        css: &str,
        base_url: Option<&url::Url>,
    ) -> ServoArc<StylesheetContents> {
        let url_data = match base_url {
            Some(url) => UrlExtraData(ServoArc::new(url.clone())),
            None => self.url.url_extra_data(),
        };
        StylesheetContents::from_str(
            css,
            url_data,
            Origin::Author,
            &self.guard,
            Some(&self.stylesheet_loader()),
            None,
            self.quirks_mode(),
            // A constructable sheet never loads an `@import`: `replaceSync`
            // drops one and `insertRule` reports a syntax error
            // (<https://wicg.github.io/construct-stylesheets/#dom-cssstylesheet-replacesync>).
            AllowImportRules::No,
            None,
        )
    }

    /// A stylesheet built from `css` for a constructable sheet.
    fn make_constructable_stylesheet(
        &self,
        css: &str,
        media: ServoArc<style::shared_lock::Locked<style::media_queries::MediaList>>,
        base_url: Option<&url::Url>,
    ) -> DocumentStyleSheet {
        let url_data = match base_url {
            Some(url) => UrlExtraData(ServoArc::new(url.clone())),
            None => self.url.url_extra_data(),
        };
        let data = Stylesheet::from_str(
            css,
            url_data,
            Origin::Author,
            media,
            self.guard.clone(),
            Some(&self.stylesheet_loader()),
            None,
            self.quirks_mode(),
            // A constructable sheet never loads an `@import`: `replaceSync`
            // drops one and `insertRule` reports a syntax error
            // (<https://wicg.github.io/construct-stylesheets/#dom-cssstylesheet-replacesync>).
            AllowImportRules::No,
        );
        DocumentStyleSheet(ServoArc::new(data))
    }

    /// Creates a constructable sheet holding `css` and registers a CSSOM record
    /// for it with no owner node, returning the sheet's CSSOM id
    /// (<https://drafts.csswg.org/cssom/#dom-cssstylesheet-cssstylesheet>).
    pub fn create_constructable_sheet(
        &mut self,
        css: &str,
        media_text: &str,
        base_url: Option<&url::Url>,
    ) -> u64 {
        let media = ServoArc::new(self.guard.wrap(self.parse_media_list(media_text)));
        let sheet = self.make_constructable_stylesheet(css, media, base_url);
        let id = self.next_cssom_sheet;
        self.next_cssom_sheet = self.next_cssom_sheet.saturating_add(1);
        self.cssom_sheets.insert(
            id,
            CssomSheetRecord {
                sheet,
                // A sheet the constructor built carries only script-supplied
                // CSS, so it is origin-clean
                // (<https://drafts.csswg.org/cssom/#concept-css-style-sheet-origin-clean-flag>).
                origin_clean: true,
                live: false,
                shadow_roots: Vec::new(),
                owner: None,
                constructable: true,
                held_by_script: true,
            },
        );
        id
    }

    /// Replaces the rules of constructable sheet `sheet_id` with those parsed
    /// from `css`, keeping the sheet's identity, media list, disabled flag and
    /// cascade position. `false` when the id names no constructable sheet
    /// (<https://drafts.csswg.org/cssom/#dom-cssstylesheet-replacesync>).
    pub fn cssom_replace_sheet(
        &mut self,
        sheet_id: u64,
        css: &str,
        base_url: Option<&url::Url>,
    ) -> bool {
        let Some(record) = self.cssom_sheets.get(&sheet_id) else {
            return false;
        };
        if !record.constructable {
            return false;
        }
        let sheet = record.sheet.clone();
        let live = record.live;
        let contents = self.make_constructable_contents(css, base_url);
        {
            // Only the contents are replaced, so an adopted sheet keeps its
            // place in the cascade
            // (<https://wicg.github.io/construct-stylesheets/#dom-cssstylesheet-replacesync>).
            let mut guard = self.guard.write();
            *sheet.0.contents.write_with(&mut guard) = contents;
        }
        self.forget_sheet_font_faces(sheet_id);
        if let Some(record) = self.cssom_sheets.get_mut(&sheet_id) {
            record.origin_clean = true;
        }
        if live {
            // Replacing every rule cannot be described as one rule change, so
            // the whole origin is collected again
            // (<https://drafts.csswg.org/cssom/#dom-cssstylesheet-replacesync>).
            self.stylist
                .force_stylesheet_origins_dirty(OriginSet::all());
            self.has_changes = true;
        }
        self.dirty_sheet_shadows(sheet_id);
        true
    }

    /// The document's adopted stylesheets, in cascade order
    /// (<https://drafts.csswg.org/cssom/#dom-document-adoptedstylesheets>).
    pub fn adopted_stylesheets(&self) -> &[DocumentStyleSheet] {
        &self.adopted_stylesheets
    }

    /// Replaces the document's adopted stylesheet list with the CSSOM sheets
    /// named by `ids`. Every id must name a constructable sheet; `false` and no
    /// change otherwise
    /// (<https://drafts.csswg.org/cssom/#dom-document-adoptedstylesheets>).
    pub fn set_adopted_stylesheets(&mut self, ids: &[u64]) -> bool {
        let mut sheets = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(record) = self.cssom_sheets.get(id) else {
                return false;
            };
            if !record.constructable {
                return false;
            }
            sheets.push(record.sheet.clone());
        }
        let old = std::mem::take(&mut self.adopted_stylesheets);
        {
            let guard = self.guard.read();
            for sheet in &old {
                self.stylist.remove_stylesheet(sheet.clone(), &guard);
            }
            // Adopted sheets apply after every document sheet, in list order
            // (<https://drafts.csswg.org/cssom/#extensions-to-the-document-or-shadow-root-interface>).
            for sheet in &sheets {
                self.stylist.append_stylesheet(sheet.clone(), &guard);
            }
        }
        self.adopted_stylesheets = sheets;
        // An adopted sheet has to notify the stylist of rule edits; one that
        // left the list no longer applies
        let adopted = self.adopted_stylesheets.clone();
        for record in self.cssom_sheets.values_mut() {
            if record.constructable {
                record.live = adopted.contains(&record.sheet);
            }
        }
        self.has_changes = true;
        true
    }

    /// Replaces `shadow_root`'s adopted stylesheet list with the constructable
    /// CSSOM sheets named by `ids`
    /// (<https://drafts.csswg.org/cssom/#extensions-to-the-document-or-shadow-root-interface>).
    pub fn set_shadow_adopted_stylesheets(&mut self, shadow_root: NodeId, ids: &[u64]) -> bool {
        if !matches!(
            self.nodes.get(shadow_root).map(|node| &node.data),
            Some(crate::node::NodeData::ShadowRoot { .. })
        ) {
            return false;
        }
        let mut sheets = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(record) = self.cssom_sheets.get(id) else {
                return false;
            };
            if !record.constructable {
                return false;
            }
            sheets.push(record.sheet.clone());
        }
        if let Some(crate::node::NodeData::ShadowRoot {
            author_styles,
            adopted_stylesheets,
            ..
        }) = self.nodes.get_mut(shadow_root).map(|node| &mut node.data)
        {
            let old = std::mem::take(adopted_stylesheets);
            let guard = self.guard.read();
            for sheet in &old {
                author_styles.0.stylesheets.remove_stylesheet(
                    None,
                    author_styles.0.data.custom_media_map(),
                    sheet.clone(),
                    &guard,
                );
            }
            for sheet in &sheets {
                author_styles
                    .0
                    .stylesheets
                    .append_stylesheet(sheet.clone(), &guard);
            }
            author_styles.0.stylesheets.force_dirty();
            *adopted_stylesheets = sheets.clone();
        }
        for record in self.cssom_sheets.values_mut() {
            if record.constructable {
                record.shadow_roots.retain(|id| *id != shadow_root);
                if sheets.contains(&record.sheet) {
                    record.shadow_roots.push(shadow_root);
                }
            }
        }
        self.mark_shadow_tree_dirty(shadow_root);
        true
    }

    /// The CSSOM ids of the document's adopted stylesheets, in cascade order.
    pub fn adopted_stylesheet_ids(&self) -> Vec<u64> {
        self.adopted_stylesheets
            .iter()
            .filter_map(|sheet| {
                self.cssom_sheets
                    .iter()
                    .find(|(_, record)| &record.sheet == sheet)
                    .map(|(id, _)| *id)
            })
            .collect()
    }

    /// The media query list text of CSSOM sheet `sheet_id`
    /// (`StyleSheet.media.mediaText`). `None` when the id names no sheet.
    pub fn cssom_sheet_media_text(&self, sheet_id: u64) -> Option<String> {
        let record = self.cssom_sheets.get(&sheet_id)?;
        let guard = self.guard.read();
        Some(record.sheet.media(&guard)?.to_css_string())
    }

    /// Replaces the media query list of CSSOM sheet `sheet_id`. `false` when
    /// the id names no sheet
    /// (<https://drafts.csswg.org/cssom/#dom-medialist-mediatext>).
    pub fn set_cssom_sheet_media_text(&mut self, sheet_id: u64, text: &str) -> bool {
        let Some(record) = self.cssom_sheets.get(&sheet_id) else {
            return false;
        };
        let media = record.sheet.0.media.clone();
        let live = record.live;
        let list = self.parse_media_list(text);
        {
            let mut guard = self.guard.write();
            *media.write_with(&mut guard) = list;
        }
        if live {
            self.stylist
                .force_stylesheet_origins_dirty(OriginSet::all());
            self.has_changes = true;
        }
        self.dirty_sheet_shadows(sheet_id);
        true
    }

    /// Whether CSSOM sheet `sheet_id` is disabled
    /// (`StyleSheet.disabled`). `None` when the id names no sheet.
    pub fn cssom_sheet_disabled(&self, sheet_id: u64) -> Option<bool> {
        self.cssom_sheets
            .get(&sheet_id)
            .map(|record| record.sheet.0.disabled())
    }

    /// Sets the disabled flag of CSSOM sheet `sheet_id`. A disabled sheet stays
    /// associated with its owner but its rules no longer apply
    /// (<https://drafts.csswg.org/cssom/#dom-stylesheet-disabled>).
    pub fn set_cssom_sheet_disabled(&mut self, sheet_id: u64, disabled: bool) -> bool {
        let Some(record) = self.cssom_sheets.get(&sheet_id) else {
            return false;
        };
        if record.sheet.0.set_disabled(disabled) {
            self.stylist
                .force_stylesheet_origins_dirty(OriginSet::all());
            self.has_changes = true;
            self.dirty_sheet_shadows(sheet_id);
        }
        true
    }

    /// The number of longhand properties a computed style reports
    /// (`CSSStyleDeclaration.length` on a computed style): every longhand the
    /// engine supports has an entry in the block
    /// (<https://drafts.csswg.org/cssom/#dom-cssstyledeclaration-length>).
    pub fn computed_style_longhand_count() -> usize {
        <style::properties::LonghandId as style::properties::IndexedId>::COUNT
    }

    /// The CSSOM-visible attributes of the rule at `path`
    pub fn stylesheet_rule_info(&self, node_id: NodeId, path: &[usize]) -> Option<CssRuleInfo> {
        self.cssom_rule_info(self.node_cssom_sheet.get(&node_id).copied()?, path)
    }

    /// [`Self::stylesheet_rule_info`] for a CSSOM sheet id.
    pub fn cssom_rule_info(&self, sheet_id: u64, path: &[usize]) -> Option<CssRuleInfo> {
        let sheet = self.cssom_sheet(sheet_id)?;
        let guard = self.guard.read();
        let handle = Self::resolve_rule(sheet, &guard, path, |_| {})?;
        let mut css_text = CssStringWriter::new();
        let has_style = declaration_target(&handle, &guard).is_some();
        Some(match handle {
            RuleHandle::Rule(rule) => {
                let _ = rule.to_css(&guard, &mut css_text);
                CssRuleInfo {
                    interface: css_rule_interface(&rule),
                    rule_type: rule.rule_type() as u16,
                    css_text,
                    has_child_rules: child_rule_list(&rule, &guard).is_some(),
                    has_style,
                    attributes: rule_attributes(&rule, &guard),
                }
            }
            RuleHandle::Keyframe(keyframe) => {
                let keyframe = keyframe.read_with(&guard);
                let _ = keyframe.to_css(&guard, &mut css_text);
                CssRuleInfo {
                    interface: "CSSKeyframeRule",
                    rule_type: CssRuleType::Keyframe as u16,
                    css_text,
                    has_child_rules: false,
                    has_style,
                    attributes: vec![("keyText", keyframe.selector.to_css_string())],
                }
            }
        })
    }

    /// The CSS connection identity of the `@font-face` rule at `path`, or
    /// `None` when the rule there is another kind. The identity follows the
    /// rule object, so CSSOM insertion and deletion before it do not change
    /// it
    /// (<https://drafts.csswg.org/css-font-loading/#font-face-css-connection>).
    pub fn cssom_font_face_id(
        &mut self,
        sheet_id: u64,
        path: &[usize],
    ) -> Option<crate::font_face_events::FontFaceId> {
        let record = self.cssom_sheets.get(&sheet_id)?;
        let rule = {
            let guard = self.guard.read();
            let handle = Self::resolve_rule(&record.sheet, &guard, path, |_| {})?;
            let RuleHandle::Rule(CssRule::FontFace(rule)) = handle else {
                return None;
            };
            rule
        };
        Some(self.font_face_id(&rule, sheet_id))
    }

    /// Insert a rule parsed from `rule` at `index` in the rule list at `path`
    /// (`CSSStyleSheet.insertRule` / `CSSGroupingRule.insertRule` /
    /// `CSSKeyframesRule.appendRule`). Returns the index of the inserted rule.
    pub fn stylesheet_insert_rule(
        &mut self,
        node_id: NodeId,
        path: &[usize],
        rule: &str,
        index: usize,
    ) -> Result<usize, CssomError> {
        let sheet_id = self
            .node_cssom_sheet
            .get(&node_id)
            .copied()
            .ok_or(CssomError::NotFound)?;
        self.cssom_insert_rule(sheet_id, path, rule, index)
    }

    /// [`Self::stylesheet_insert_rule`] for a CSSOM sheet id. A detached sheet
    /// still accepts the edit and does not notify the document stylist.
    pub fn cssom_insert_rule(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        rule: &str,
        index: usize,
    ) -> Result<usize, CssomError> {
        let (sheet, live, owner, constructable) = {
            let record = self
                .cssom_sheets
                .get(&sheet_id)
                .ok_or(CssomError::NotFound)?;
            (
                record.sheet.clone(),
                record.live,
                record.owner,
                record.constructable,
            )
        };
        let loader = self.stylesheet_loader();
        let lock = &self.guard;

        let (ancestors, list) = {
            let guard = lock.read();
            Self::resolve_rule_list_with_ancestors(&sheet, &guard, path)
                .ok_or(CssomError::NotFound)?
        };

        let (new_rule, index) = match &list {
            RuleList::Css(rules) => {
                let new_rule = {
                    let guard = lock.read();
                    let contents = sheet.contents(&guard);
                    let containing_rule_types =
                        ancestors
                            .iter()
                            .fold(CssRuleTypes::default(), |types, rule| {
                                CssRuleTypes::from_bits(types.bits() | rule.rule_type().bit())
                            });
                    let parse_relative_rule_type = ancestors.last().map(|rule| rule.rule_type());
                    rules.read_with(&guard).parse_rule_for_insert(
                        lock,
                        rule,
                        contents,
                        index,
                        containing_rule_types,
                        parse_relative_rule_type,
                        Some(&loader),
                        // A constructable sheet never loads an `@import`; the
                        // parse fails so `insertRule` reports a syntax error
                        // (<https://wicg.github.io/construct-stylesheets/#dom-cssstylesheet-replacesync>).
                        if constructable {
                            AllowImportRules::No
                        } else {
                            AllowImportRules::Yes
                        },
                    )?
                };
                {
                    let mut guard = lock.write();
                    rules
                        .write_with(&mut guard)
                        .0
                        .insert(index, new_rule.clone());
                }
                (new_rule, index)
            }
            RuleList::Keyframes(keyframes) => {
                let keyframe = {
                    let guard = lock.read();
                    let contents = sheet.contents(&guard);
                    Keyframe::parse(rule, contents, lock).map_err(|_| CssomError::Syntax)?
                };
                let index = {
                    let mut guard = lock.write();
                    let keyframes = &mut keyframes.write_with(&mut guard).keyframes;
                    keyframes.push(keyframe);
                    keyframes.len() - 1
                };
                (CssRule::Keyframes(keyframes.clone()), index)
            }
        };

        let guard = lock.read();
        // The owning sheet's location is not reachable from a rule list here,
        // so the document's own referrer and policy apply to a font this
        // CSSOM insertion introduces. `insertRule` on a linked sheet is the
        // uncovered case. The load starts after the guard: its source walk
        // takes its own read.
        let inserted_font_face = if live {
            match &new_rule {
                CssRule::FontFace(rule) => Some(rule.clone()),
                _ => None,
            }
        } else {
            None
        };
        let (change_kind, ancestors) = match &list {
            RuleList::Css(_) => (RuleChangeKind::Insertion, ancestors.as_slice()),
            // The keyframes rule itself changed; its ancestors exclude it
            RuleList::Keyframes(_) => (
                RuleChangeKind::Generic,
                &ancestors[..ancestors.len().saturating_sub(1)],
            ),
        };
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist
                .rule_changed(&sheet, &new_rule, &guard, change_kind, &ancestor_refs);
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        if let Some(rule) = inserted_font_face {
            self.load_font_face_rule(&rule, None, owner, sheet_id);
        }
        Ok(index)
    }

    /// Remove the rule at `index` from the rule list at `path`
    /// (`CSSStyleSheet.deleteRule` / `CSSGroupingRule.deleteRule` /
    /// `CSSKeyframesRule.deleteRule`).
    pub fn stylesheet_delete_rule(
        &mut self,
        node_id: NodeId,
        path: &[usize],
        index: usize,
    ) -> Result<(), CssomError> {
        let sheet_id = self
            .node_cssom_sheet
            .get(&node_id)
            .copied()
            .ok_or(CssomError::NotFound)?;
        self.cssom_delete_rule(sheet_id, path, index)
    }

    /// [`Self::stylesheet_delete_rule`] for a CSSOM sheet id.
    pub fn cssom_delete_rule(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        index: usize,
    ) -> Result<(), CssomError> {
        let (sheet, live) = {
            let record = self
                .cssom_sheets
                .get(&sheet_id)
                .ok_or(CssomError::NotFound)?;
            (record.sheet.clone(), record.live)
        };
        let lock = &self.guard;

        let (ancestors, list) = {
            let guard = lock.read();
            Self::resolve_rule_list_with_ancestors(&sheet, &guard, path)
                .ok_or(CssomError::NotFound)?
        };

        let (removed_rule, change_kind, ancestors) = match &list {
            RuleList::Css(rules) => {
                let mut guard = lock.write();
                let rules = rules.write_with(&mut guard);
                let removed = rules.0.get(index).cloned().ok_or(CssomError::IndexSize)?;
                rules.remove_rule(index)?;
                (removed, RuleChangeKind::Removal, ancestors.as_slice())
            }
            RuleList::Keyframes(keyframes) => {
                let mut guard = lock.write();
                let list = &mut keyframes.write_with(&mut guard).keyframes;
                if index >= list.len() {
                    return Err(CssomError::IndexSize);
                }
                list.remove(index);
                (
                    CssRule::Keyframes(keyframes.clone()),
                    RuleChangeKind::Generic,
                    &ancestors[..ancestors.len().saturating_sub(1)],
                )
            }
        };

        let guard = lock.read();
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist
                .rule_changed(&sheet, &removed_rule, &guard, change_kind, &ancestor_refs);
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        Ok(())
    }

    /// The declarations of the rule at `path`, for read-only access
    fn rule_declaration_target(
        &self,
        sheet_id: u64,
        path: &[usize],
        guard: &SharedRwLockReadGuard,
    ) -> Option<DeclarationTarget> {
        let sheet = self.cssom_sheet(sheet_id)?;
        let handle = Self::resolve_rule(sheet, guard, path, |_| {})?;
        declaration_target(&handle, guard)
    }

    /// The declarations of the rule at `path`, along with what is needed to
    /// notify the stylist after mutating them: the stylesheet, the rule to
    /// report as changed and its ancestors.
    fn rule_declaration_target_mut(
        &self,
        sheet_id: u64,
        path: &[usize],
    ) -> Option<(
        DocumentStyleSheet,
        Vec<CssRule>,
        CssRule,
        DeclarationTarget,
        bool,
    )> {
        let record = self.cssom_sheets.get(&sheet_id)?;
        let live = record.live;
        let sheet = record.sheet.clone();
        let guard = self.guard.read();
        let mut ancestors = Vec::with_capacity(path.len());
        let handle = Self::resolve_rule(&sheet, &guard, path, |rule| ancestors.push(rule.clone()))?;
        let target = declaration_target(&handle, &guard)?;
        // For keyframes, the rule to report as changed is the owning
        // `@keyframes` rule
        let (changed_rule, ancestors) = match handle {
            RuleHandle::Rule(rule) => (rule, ancestors),
            RuleHandle::Keyframe(_) => {
                let mut ancestors = ancestors;
                let rule = ancestors.pop()?;
                (rule, ancestors)
            }
        };
        Some((sheet, ancestors, changed_rule, target, live))
    }

    /// The serialized declarations of the rule at `path` (`CSSRule.style.cssText`)
    pub fn stylesheet_rule_style_css_text(
        &self,
        node_id: NodeId,
        path: &[usize],
    ) -> Option<String> {
        self.cssom_rule_style_css_text(self.node_cssom_sheet.get(&node_id).copied()?, path)
    }

    pub fn cssom_rule_style_css_text(&self, sheet_id: u64, path: &[usize]) -> Option<String> {
        let guard = self.guard.read();
        let target = self.rule_declaration_target(sheet_id, path, &guard)?;
        let mut css = CssStringWriter::new();
        match target {
            DeclarationTarget::Block { block, .. } => {
                let _ = block.read_with(&guard).to_css(&mut css);
            }
            DeclarationTarget::FontFace(rule) => {
                let _ = rule
                    .read_with(&guard)
                    .descriptors
                    .to_css(&mut style_traits::CssWriter::new(&mut css));
                // `Descriptors::to_css` emits a trailing space after each declaration
                let trimmed = css.trim_end().len();
                css.truncate(trimmed);
            }
        }
        Some(css)
    }

    /// The names of the declarations of the rule at `path`, in order
    /// (`CSSRule.style.length` / `.item()`)
    pub fn stylesheet_rule_style_property_names(
        &self,
        node_id: NodeId,
        path: &[usize],
    ) -> Option<Vec<String>> {
        self.cssom_rule_style_property_names(self.node_cssom_sheet.get(&node_id).copied()?, path)
    }

    pub fn cssom_rule_style_property_names(
        &self,
        sheet_id: u64,
        path: &[usize],
    ) -> Option<Vec<String>> {
        let guard = self.guard.read();
        let target = self.rule_declaration_target(sheet_id, path, &guard)?;
        Some(match target {
            DeclarationTarget::Block { block, .. } => block
                .read_with(&guard)
                .declarations()
                .iter()
                .map(|decl| decl.id().name().into_owned())
                .collect(),
            DeclarationTarget::FontFace(rule) => {
                let descriptors = &rule.read_with(&guard).descriptors;
                (0..descriptors.len())
                    .filter_map(|i| descriptors.at(i))
                    .map(|id| id.name().to_string())
                    .collect()
            }
        })
    }

    /// The serialized value of `property` in the declarations of the rule at
    /// `path`, and whether it is `!important`
    /// (`CSSRule.style.getPropertyValue()` / `.getPropertyPriority()`).
    /// Returns an empty string for unset or unknown properties.
    pub fn stylesheet_rule_style_get_property(
        &self,
        node_id: NodeId,
        path: &[usize],
        property: &str,
    ) -> Option<(String, bool)> {
        self.cssom_rule_style_get_property(
            self.node_cssom_sheet.get(&node_id).copied()?,
            path,
            property,
        )
    }

    pub fn cssom_rule_style_get_property(
        &self,
        sheet_id: u64,
        path: &[usize],
        property: &str,
    ) -> Option<(String, bool)> {
        let guard = self.guard.read();
        let target = self.rule_declaration_target(sheet_id, path, &guard)?;
        let mut css = CssStringWriter::new();
        let important = match target {
            DeclarationTarget::Block { block, .. } => {
                let Ok(property_id) = PropertyId::parse_enabled_for_all_content(property) else {
                    return Some((String::new(), false));
                };
                let block = block.read_with(&guard);
                let _ = block.property_value_to_css(&property_id, &mut css);
                block.property_priority(&property_id).important()
            }
            DeclarationTarget::FontFace(rule) => {
                let Ok(id) = FontFaceDescriptorId::from_ident(property) else {
                    return Some((String::new(), false));
                };
                let _ = rule.read_with(&guard).descriptors.get(id, &mut css);
                false
            }
        };
        Some((css, important))
    }

    /// Set `property` to `value` in the declarations of the rule at `path`
    /// (`CSSRule.style.setProperty()`). Invalid declarations are ignored, per
    /// CSSOM. An empty `value` removes the property.
    pub fn stylesheet_rule_style_set_property(
        &mut self,
        node_id: NodeId,
        path: &[usize],
        property: &str,
        value: &str,
        important: bool,
    ) -> Result<(), CssomError> {
        let sheet_id = self
            .node_cssom_sheet
            .get(&node_id)
            .copied()
            .ok_or(CssomError::NotFound)?;
        self.cssom_rule_style_set_property(sheet_id, path, property, value, important)
    }

    pub fn cssom_rule_style_set_property(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        property: &str,
        value: &str,
        important: bool,
    ) -> Result<(), CssomError> {
        if value.trim().is_empty() {
            self.cssom_rule_style_remove_property(sheet_id, path, property)?;
            return Ok(());
        }
        let (sheet, ancestors, rule, target, live) = self
            .rule_declaration_target_mut(sheet_id, path)
            .ok_or(CssomError::NotFound)?;
        let url_data = self.url.url_extra_data();
        let lock = &self.guard;

        let change_kind = match target {
            DeclarationTarget::Block { block, rule_type } => {
                let Ok(property_id) = PropertyId::parse_enabled_for_all_content(property) else {
                    return Ok(());
                };
                let mut source = SourcePropertyDeclaration::default();
                if parse_one_declaration_into(
                    &mut source,
                    property_id,
                    value,
                    Origin::Author,
                    &url_data,
                    None,
                    ParsingMode::DEFAULT,
                    QuirksMode::NoQuirks,
                    rule_type,
                )
                .is_err()
                {
                    return Ok(());
                }
                let importance = if important {
                    Importance::Important
                } else {
                    Importance::Normal
                };
                let mut guard = lock.write();
                block
                    .write_with(&mut guard)
                    .extend(source.drain(), importance);
                match rule_type {
                    CssRuleType::PositionTry => RuleChangeKind::PositionTryDeclarations,
                    _ => RuleChangeKind::StyleRuleDeclarations,
                }
            }
            DeclarationTarget::FontFace(font_face) => {
                let Ok(id) = FontFaceDescriptorId::from_ident(property) else {
                    return Ok(());
                };
                let context = ParserContext::new(
                    Origin::Author,
                    &url_data,
                    Some(CssRuleType::FontFace),
                    ParsingMode::DEFAULT,
                    QuirksMode::NoQuirks,
                    Default::default(),
                    None,
                    None,
                    Default::default(),
                );
                let mut parser = Parser::new(value);
                let mut guard = lock.write();
                let descriptors = &mut font_face.write_with(&mut guard).descriptors;
                if descriptors.set(id, &context, &mut parser).is_err() {
                    return Ok(());
                }
                RuleChangeKind::Generic
            }
        };

        let guard = lock.read();
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist
                .rule_changed(&sheet, &rule, &guard, change_kind, &ancestor_refs);
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        Ok(())
    }

    /// Remove `property` from the declarations of the rule at `path`
    /// (`CSSRule.style.removeProperty()`). Returns the removed property's
    /// previous serialized value.
    pub fn stylesheet_rule_style_remove_property(
        &mut self,
        node_id: NodeId,
        path: &[usize],
        property: &str,
    ) -> Result<String, CssomError> {
        let sheet_id = self
            .node_cssom_sheet
            .get(&node_id)
            .copied()
            .ok_or(CssomError::NotFound)?;
        self.cssom_rule_style_remove_property(sheet_id, path, property)
    }

    pub fn cssom_rule_style_remove_property(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        property: &str,
    ) -> Result<String, CssomError> {
        let (sheet, ancestors, rule, target, live) = self
            .rule_declaration_target_mut(sheet_id, path)
            .ok_or(CssomError::NotFound)?;
        let lock = &self.guard;
        let mut removed_value = CssStringWriter::new();

        let change_kind = match target {
            DeclarationTarget::Block { block, rule_type } => {
                let Ok(property_id) = PropertyId::parse_enabled_for_all_content(property) else {
                    return Ok(removed_value);
                };
                let mut guard = lock.write();
                let block = block.write_with(&mut guard);
                let _ = block.property_value_to_css(&property_id, &mut removed_value);
                let Some(first_declaration) = block.first_declaration_to_remove(&property_id)
                else {
                    return Ok(removed_value);
                };
                block.remove_property(&property_id, first_declaration);
                match rule_type {
                    CssRuleType::PositionTry => RuleChangeKind::PositionTryDeclarations,
                    _ => RuleChangeKind::StyleRuleDeclarations,
                }
            }
            DeclarationTarget::FontFace(font_face) => {
                let Ok(id) = FontFaceDescriptorId::from_ident(property) else {
                    return Ok(removed_value);
                };
                let mut guard = lock.write();
                let descriptors = &mut font_face.write_with(&mut guard).descriptors;
                let _ = descriptors.get(id, &mut removed_value);
                if !descriptors.remove(id) {
                    return Ok(removed_value);
                }
                RuleChangeKind::Generic
            }
        };

        let guard = lock.read();
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist
                .rule_changed(&sheet, &rule, &guard, change_kind, &ancestor_refs);
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        Ok(removed_value)
    }

    /// Replace the selectors of the style rule at `path` with those parsed
    /// from `selectors` (`CSSStyleRule.selectorText` setter). Per CSSOM, an
    /// invalid selector list leaves the rule unchanged (without throwing).
    pub fn stylesheet_rule_set_selector_text(
        &mut self,
        node_id: NodeId,
        path: &[usize],
        selectors: &str,
    ) -> Result<(), CssomError> {
        let id = self
            .node_cssom_sheet
            .get(&node_id)
            .copied()
            .ok_or(CssomError::NotFound)?;
        let (sheet, live) = {
            let record = self.cssom_sheets.get(&id).ok_or(CssomError::NotFound)?;
            (record.sheet.clone(), record.live)
        };
        let lock = &self.guard;

        let (ancestors, style_rule) = {
            let guard = lock.read();
            let mut ancestors = Vec::with_capacity(path.len());
            let handle =
                Self::resolve_rule(&sheet, &guard, path, |rule| ancestors.push(rule.clone()))
                    .ok_or(CssomError::NotFound)?;
            let RuleHandle::Rule(CssRule::Style(style_rule)) = handle else {
                return Err(CssomError::NotSupported);
            };
            (ancestors, style_rule)
        };

        // Nested style rules take relative selectors (`> .a`), resolved
        // against the innermost enclosing style rule or `@scope`, mirroring
        // stylo's `NestingContext`.
        let parse_relative = ancestors
            .iter()
            .rev()
            .find_map(|rule| match rule.rule_type() {
                CssRuleType::Style => Some(ParseRelative::ForNesting),
                CssRuleType::Scope => Some(ParseRelative::ForScope),
                _ => None,
            })
            .unwrap_or(ParseRelative::No);

        let new_selectors = {
            let guard = lock.read();
            let contents = sheet.contents(&guard);
            let selector_parser = SelectorParser {
                stylesheet_origin: contents.origin,
                namespaces: &contents.namespaces,
                url_data: &contents.url_data,
                for_supports_rule: false,
            };
            let mut parser = Parser::new(selectors);
            let Ok(new_selectors) =
                SelectorList::parse(&selector_parser, &mut parser, parse_relative)
            else {
                return Ok(());
            };
            new_selectors
        };

        {
            let mut guard = lock.write();
            style_rule.write_with(&mut guard).selectors = new_selectors;
        }

        let guard = lock.read();
        if live {
            let rule = CssRule::Style(style_rule);
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist.rule_changed(
                &sheet,
                &rule,
                &guard,
                RuleChangeKind::Generic,
                &ancestor_refs,
            );
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(id);
        Ok(())
    }

    /// Renames a `@keyframes` rule (`CSSKeyframesRule.name` setter). The value
    /// is stored as written; serialization quotes it when it is not a valid
    /// `<custom-ident>`.
    ///
    /// <https://drafts.csswg.org/css-animations-1/#dom-csskeyframesrule-name>
    pub fn cssom_rule_set_name(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        name: &str,
    ) -> Result<(), CssomError> {
        let record = self
            .cssom_sheets
            .get(&sheet_id)
            .ok_or(CssomError::NotFound)?;
        let live = record.live;
        let sheet = record.sheet.clone();
        let lock = &self.guard;
        let (ancestors, rule) = {
            let guard = lock.read();
            let mut ancestors = Vec::with_capacity(path.len());
            let handle =
                Self::resolve_rule(&sheet, &guard, path, |rule| ancestors.push(rule.clone()))
                    .ok_or(CssomError::NotFound)?;
            let RuleHandle::Rule(rule @ CssRule::Keyframes(_)) = handle else {
                return Err(CssomError::NotSupported);
            };
            (ancestors, rule)
        };
        let CssRule::Keyframes(keyframes) = &rule else {
            return Err(CssomError::NotSupported);
        };
        {
            let mut guard = lock.write();
            keyframes.write_with(&mut guard).name = KeyframesName::from_ident(name);
        }
        let guard = lock.read();
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist.rule_changed(
                &sheet,
                &rule,
                &guard,
                RuleChangeKind::Generic,
                &ancestor_refs,
            );
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        Ok(())
    }

    /// The index of the last keyframe whose selector list parses as `select`
    /// and matches, or `None` (`CSSKeyframesRule.findRule`)
    /// (<https://drafts.csswg.org/css-animations-1/#dom-csskeyframesrule-findrule>).
    pub fn cssom_find_keyframe(
        &self,
        sheet_id: u64,
        path: &[usize],
        select: &str,
    ) -> Option<usize> {
        let sheet = self.cssom_sheet(sheet_id)?;
        let guard = self.guard.read();
        let handle = Self::resolve_rule(sheet, &guard, path, |_| {})?;
        let RuleHandle::Rule(CssRule::Keyframes(keyframes)) = handle else {
            return None;
        };
        keyframes.read_with(&guard).find_rule(&guard, select)
    }

    /// Replaces a keyframe's selector list (`CSSKeyframeRule.keyText`
    /// setter). An unparsable selector list is a `SyntaxError` for the caller,
    /// so the returned error is `CssomError::Syntax`.
    ///
    /// <https://drafts.csswg.org/css-animations-1/#dom-csskeyframerule-keytext>
    pub fn cssom_rule_set_key_text(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        text: &str,
    ) -> Result<(), CssomError> {
        let record = self
            .cssom_sheets
            .get(&sheet_id)
            .ok_or(CssomError::NotFound)?;
        let live = record.live;
        let sheet = record.sheet.clone();
        let lock = &self.guard;
        let (ancestors, changed_rule, keyframe) = {
            let guard = lock.read();
            let mut ancestors = Vec::with_capacity(path.len());
            let handle =
                Self::resolve_rule(&sheet, &guard, path, |rule| ancestors.push(rule.clone()))
                    .ok_or(CssomError::NotFound)?;
            let RuleHandle::Keyframe(keyframe) = handle else {
                return Err(CssomError::NotSupported);
            };
            // The owning `@keyframes` rule is the rule to report as changed.
            let changed_rule = ancestors.pop().ok_or(CssomError::NotFound)?;
            (ancestors, changed_rule, keyframe)
        };
        let selectors = Parser::new(text)
            .parse_entirely(KeyframeSelectors::parse)
            .map_err(|_| CssomError::Syntax)?;
        {
            let mut guard = lock.write();
            keyframe.write_with(&mut guard).selector = selectors;
        }
        let guard = lock.read();
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist.rule_changed(
                &sheet,
                &changed_rule,
                &guard,
                RuleChangeKind::Generic,
                &ancestor_refs,
            );
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        Ok(())
    }

    /// Replaces the media query list of a `@media` or `@import` rule
    /// (`MediaList.mediaText` setter reached through the rule's
    /// `[SameObject]` `media` attribute).
    ///
    /// <https://drafts.csswg.org/cssom/#dom-medialist-mediatext>
    pub fn cssom_rule_set_media(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        text: &str,
    ) -> Result<(), CssomError> {
        let record = self
            .cssom_sheets
            .get(&sheet_id)
            .ok_or(CssomError::NotFound)?;
        let live = record.live;
        let sheet = record.sheet.clone();
        let lock = &self.guard;
        let (ancestors, rule, media) = {
            let guard = lock.read();
            let mut ancestors = Vec::with_capacity(path.len());
            let handle =
                Self::resolve_rule(&sheet, &guard, path, |rule| ancestors.push(rule.clone()))
                    .ok_or(CssomError::NotFound)?;
            let RuleHandle::Rule(rule) = handle else {
                return Err(CssomError::NotSupported);
            };
            let media = match &rule {
                CssRule::Media(media_rule) => Some(media_rule.media_queries.clone()),
                CssRule::Import(import_rule) => match &import_rule.read_with(&guard).stylesheet {
                    ImportSheet::Sheet(imported) => Some(imported.media.clone()),
                    ImportSheet::Pending | ImportSheet::Refused => None,
                },
                _ => return Err(CssomError::NotSupported),
            };
            (ancestors, rule, media)
        };
        let Some(media) = media else {
            return Err(CssomError::NotSupported);
        };
        let list = {
            let url_data = self.url.url_extra_data();
            let mut context = ParserContext::new(
                Origin::Author,
                &url_data,
                None,
                ParsingMode::DEFAULT,
                QuirksMode::NoQuirks,
                Default::default(),
                None,
                None,
                Default::default(),
            );
            let mut parser = Parser::new(text);
            style::media_queries::MediaList::parse(&mut context, &mut parser)
        };
        {
            let mut guard = lock.write();
            *media.write_with(&mut guard) = list;
        }
        let guard = lock.read();
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            self.stylist.rule_changed(
                &sheet,
                &rule,
                &guard,
                RuleChangeKind::Generic,
                &ancestor_refs,
            );
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        Ok(())
    }

    /// Replace the declarations of the rule at `path` with those parsed from
    /// `css` (`CSSRule.style.cssText` setter).
    pub fn stylesheet_rule_style_set_css_text(
        &mut self,
        node_id: NodeId,
        path: &[usize],
        css: &str,
    ) -> Result<(), CssomError> {
        let sheet_id = self
            .node_cssom_sheet
            .get(&node_id)
            .copied()
            .ok_or(CssomError::NotFound)?;
        self.cssom_rule_style_set_css_text(sheet_id, path, css)
    }

    /// [`Self::stylesheet_rule_style_set_css_text`] for a CSSOM sheet id, so a
    /// constructable sheet (which no element owns) can replace a rule's
    /// declarations.
    pub fn cssom_rule_style_set_css_text(
        &mut self,
        sheet_id: u64,
        path: &[usize],
        css: &str,
    ) -> Result<(), CssomError> {
        let (sheet, ancestors, rule, target, live) = self
            .rule_declaration_target_mut(sheet_id, path)
            .ok_or(CssomError::NotFound)?;
        let DeclarationTarget::Block { block, rule_type } = target else {
            return Err(CssomError::NotSupported);
        };
        let new_block = style::properties::declaration_block::parse_style_attribute(
            css,
            &self.url.url_extra_data(),
            None,
            QuirksMode::NoQuirks,
            rule_type,
        );
        let lock = &self.guard;
        {
            let mut guard = lock.write();
            *block.write_with(&mut guard) = new_block;
        }
        let guard = lock.read();
        if live {
            let ancestor_refs: Vec<CssRuleRef> = ancestors.iter().map(CssRuleRef::from).collect();
            let change_kind = match rule_type {
                CssRuleType::PositionTry => RuleChangeKind::PositionTryDeclarations,
                _ => RuleChangeKind::StyleRuleDeclarations,
            };
            self.stylist
                .rule_changed(&sheet, &rule, &guard, change_kind, &ancestor_refs);
            self.has_changes = true;
        }
        drop(guard);
        self.dirty_sheet_shadows(sheet_id);
        Ok(())
    }
}
