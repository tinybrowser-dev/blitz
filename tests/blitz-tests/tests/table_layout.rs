//! Table layout: `<col>` widths in the automatic algorithm and the boxes of
//! rows and row groups.

use blitz_test_harness::Harness;

/// The border-box width of the node matching `selector`.
fn width(harness: &Harness, selector: &str) -> f32 {
    harness
        .base()
        .get_node(harness.node(selector))
        .expect(selector)
        .final_layout()
        .size
        .width
}

// https://www.w3.org/TR/CSS21/tables.html#auto-table-layout
#[test]
fn col_width_is_a_minimum_in_automatic_table_layout() {
    let harness = Harness::from_html(
        r#"<html><body style="margin:0">
            <table style="width:300px; border-spacing:0">
                <col width="1">
                <col>
                <tr>
                    <td id="narrow" style="padding:0"><div style="width:50px;height:10px"></div></td>
                    <td id="wide" style="padding:0">x</td>
                </tr>
            </table>
        </body></html>"#,
    );

    // The column still grows to fit its widest cell, and the free column takes
    // the remaining table width.
    assert_eq!(width(&harness, "#narrow"), 50.0);
    assert_eq!(width(&harness, "#wide"), 250.0);
}

// https://www.w3.org/TR/CSS21/tables.html#fixed-table-layout
#[test]
fn col_width_is_the_track_size_in_fixed_table_layout() {
    let harness = Harness::from_html(
        r#"<html><body style="margin:0">
            <table style="width:300px; border-spacing:0; table-layout:fixed">
                <col width="100">
                <col>
                <tr>
                    <td id="first" style="padding:0"><div style="width:50px;height:10px"></div></td>
                    <td id="rest" style="padding:0">x</td>
                </tr>
            </table>
        </body></html>"#,
    );

    assert_eq!(width(&harness, "#first"), 100.0);
    assert_eq!(width(&harness, "#rest"), 200.0);
}

// https://drafts.csswg.org/css-display/#layout-specific-display
#[test]
fn replaced_box_with_layout_internal_display_is_inline() {
    let harness = Harness::from_html(
        r#"<html><body style="margin:0">
            <div style="display:table; width:400px; border-spacing:0">
                <div style="display:table-row"><div style="display:table-cell; padding:0">x</div></div>
                <img id="img" style="display:table-row; width:32px; height:32px">
                <input id="input" style="display:table-row; width:50px; box-sizing:border-box; border:0; padding:0; margin:0">
            </div>
        </body></html>"#,
    );
    let base = harness.base();
    let width = |selector: &str| {
        base.get_client_bounding_rect(harness.node(selector))
            .unwrap_or_else(|| panic!("{selector} has no rect"))
            .width
    };

    // The replaced box is handled as inline, so it is wrapped in an anonymous cell
    // instead of becoming a table row that spans the table's columns.
    assert_eq!(width("#img"), 32.0);
    assert_eq!(width("#input"), 50.0);
}

// https://html.spec.whatwg.org/multipage/rendering.html#button-layout
#[test]
fn button_with_layout_internal_display_is_a_flow_root() {
    let harness = Harness::from_html(
        r#"<html><body style="margin:0">
            <div style="width:400px">
                <button id="button" style="display:table-row; margin:0; padding:0; border:0; height:20px">x</button><span id="after-button">a</span>
                <input id="input" type="button" value="x" style="display:table-row; margin:0; padding:0; border:0; height:20px"><span id="after-input">a</span>
            </div>
        </body></html>"#,
    );
    let base = harness.base();
    let rect = |selector: &str| {
        base.get_client_bounding_rect(harness.node(selector))
            .unwrap_or_else(|| panic!("{selector} has no rect"))
    };

    // A flow root is block-level, so the following inline content starts below it
    // instead of sharing its line.
    let shares_line = |button: &str, after: &str| {
        let button = rect(button);
        rect(after).y < button.y + button.height
    };
    assert!(!shares_line("#button", "#after-button"));
    assert!(!shares_line("#input", "#after-input"));
}

// https://drafts.csswg.org/css-tables-3/#table-row
#[test]
fn table_rows_and_row_groups_have_boxes() {
    let harness = Harness::from_html(
        r#"<html><body style="margin:0">
            <table style="width:200px; border-spacing:0">
                <tbody id="group">
                    <tr id="row1">
                        <td id="a" style="padding:0"><div style="width:10px;height:30px"></div></td>
                        <td style="padding:0">b</td>
                    </tr>
                    <tr id="row2">
                        <td id="c" style="padding:0"><div style="width:10px;height:20px"></div></td>
                        <td style="padding:0">d</td>
                    </tr>
                </tbody>
            </table>
        </body></html>"#,
    );
    let base = harness.base();
    let rect = |selector: &str| {
        base.get_client_bounding_rect(harness.node(selector))
            .unwrap_or_else(|| panic!("{selector} has no rect"))
    };

    let a = rect("#a");
    let c = rect("#c");
    let row1 = rect("#row1");
    let row2 = rect("#row2");
    let group = rect("#group");

    // A row spans the table's columns and its own track.
    assert_eq!((row1.x, row1.y), (a.x, a.y));
    assert_eq!((row1.width, row1.height), (200.0, a.height));
    assert_eq!((row2.y, row2.height), (c.y, c.height));

    // A row group spans all of its rows.
    assert_eq!((group.x, group.y), (row1.x, row1.y));
    assert_eq!(
        (group.width, group.height),
        (200.0, row1.height + row2.height)
    );
}
