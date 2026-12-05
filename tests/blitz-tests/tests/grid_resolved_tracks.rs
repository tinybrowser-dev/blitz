//! `getComputedStyle` on a grid container reports the used track sizes, in
//! the resolved value format of `grid-template-rows`/`grid-template-columns`
//! (<https://drafts.csswg.org/css-grid-1/#resolved-track-list>).

use blitz_test_harness::Harness;

#[test]
fn resolved_grid_template_tracks_are_used_sizes() {
    let harness = Harness::from_html(
        r#"<html><body style="margin:0">
            <div id="grid" style="display:grid; width:300px; height:100px; grid-template-columns: 90px 1fr; grid-template-rows: 40px 1fr;">
                <div>a</div><div>b</div>
            </div>
        </body></html>"#,
    );
    let node = harness.node("#grid");
    let base = harness.base();
    assert_eq!(
        base.resolved_style_value(node, "grid-template-columns"),
        "90px 210px"
    );
    assert_eq!(
        base.resolved_style_value(node, "grid-template-rows"),
        "40px 60px"
    );
}
