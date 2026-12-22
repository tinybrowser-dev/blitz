//! A slotted element generates its boxes inside the shadow tree, under its
//! slot (<https://drafts.csswg.org/css-scoping-1/#flat-tree>), so its damage
//! must reach the shadow-tree boxes around the slot.
//!
//! Regression test (WPT `css/css-contain/content-visibility/content-visibility-028.html`):
//! a slotted block with mixed inline and block content is hidden with
//! `display: none` (freeing its anonymous block) and shown again. Damage used
//! to propagate along the light tree only, so the shadow-tree block that is the
//! slotted element's layout parent stayed clean, the paint tree pass skipped the
//! subtree, and the slotted element kept painting a freed anonymous block:
//! `invalid SlotMap key used` in `blitz-paint`.

use anyrender::render_to_buffer;
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{DocumentConfig, ShadowRootInit, qual_name};
use blitz_html::{HtmlDocument, HtmlProvider};
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};
use std::sync::Arc;

const HTML: &str = r#"<html><body style="margin:0">
    <div id="host">
        <div id="slotted">
            Some text before a block.
            <div style="width:50px; height:50px; background:green;"></div>
        </div>
    </div>
</body></html>"#;

fn paint(doc: &mut HtmlDocument) {
    render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| paint_scene(scene, doc, 1.0, 200, 200, 0, 0),
        200,
        200,
    );
}

#[test]
fn slotted_box_shown_again_paints_its_new_anonymous_block() {
    let mut doc = HtmlDocument::from_html(
        HTML,
        DocumentConfig {
            viewport: Some(Viewport::new(200, 200, 1.0, ColorScheme::Light)),
            html_parser_provider: Some(Arc::new(HtmlProvider) as _),
            ..Default::default()
        },
    );
    doc.resolve_at_time_origin();
    let host = doc.query_selector("#host").unwrap().expect("#host");
    let slotted = doc.query_selector("#slotted").unwrap().expect("#slotted");

    {
        let mut mutator = doc.mutate();
        let shadow = mutator.attach_shadow_root(host, ShadowRootInit::default());
        let container = mutator.create_element(qual_name!("div", html), vec![]);
        let slot = mutator.create_element(qual_name!("slot", html), vec![]);
        mutator.append_children(shadow, &[container]);
        mutator.append_children(container, &[slot]);
    }
    doc.resolve_at_time_origin();
    paint(&mut doc);

    doc.mutate().set_style_property(slotted, "display", "none");
    doc.resolve_at_time_origin();
    paint(&mut doc);

    doc.mutate().remove_style_property(slotted, "display");
    doc.resolve_at_time_origin();
    paint(&mut doc);

    let node = doc.get_node(slotted).unwrap();
    assert_eq!(
        *node.paint_children.borrow(),
        *node.layout_children.borrow(),
        "the slotted block's paint children must be rebuilt from its new layout children"
    );
}
