//! Where boxes are drawn in client coordinates: their layout positions, scroll offsets and fixed
//! positioning, then the transforms of the box and its ancestors.

use blitz_traits::node_id::NodeId;
use kurbo::{Affine, Point, Rect, Vec2};
use smallvec::{SmallVec, smallvec};
use taffy::ResolveOrZero as _;

use crate::document::snap_to_layout_unit;
use crate::layout::resolve_calc_value;
use crate::{BaseDocument, BoundingRect, Node};

/// The corners of a rectangle of a box where it is drawn: top left, top right, bottom right and
/// bottom left, before any transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientQuad(pub [Point; 4]);

impl ClientQuad {
    /// The smallest upright rectangle which holds the quad.
    pub fn bounding_rect(&self) -> BoundingRect {
        let [a, b, c, d] = self.0;
        let bounds = Rect::from_points(a, b).union_pt(c).union_pt(d);
        BoundingRect {
            x: snap_to_layout_unit(bounds.x0),
            y: snap_to_layout_unit(bounds.y0),
            width: snap_to_layout_unit(bounds.width()),
            height: snap_to_layout_unit(bounds.height()),
        }
    }
}

/// The four areas of the CSS box model, for each box of a node.
/// <https://drafts.csswg.org/css-box-4/#box-model>
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoxArea {
    /// The margin box
    Margin,
    /// The border box
    Border,
    /// The padding box
    Padding,
    /// The content box
    Content,
}

/// Where the boxes of one node go: from their own coordinates to client coordinates.
#[derive(Clone, Copy)]
struct ClientMapping {
    /// The node's border box origin in the untransformed document
    origin: Vec2,
    transform: Option<Affine>,
    scroll: Vec2,
}

impl ClientMapping {
    fn quad(&self, rect: Rect) -> ClientQuad {
        let rect = rect + self.origin;
        match self.transform {
            None => ClientQuad(snapped_corners(rect - self.scroll)),
            Some(transform) => ClientQuad(
                snapped_corners(rect).map(|corner| transform * corner - self.scroll),
            ),
        }
    }

    /// From coordinates in the node's border box to client coordinates.
    fn matrix(&self) -> Affine {
        Affine::translate(-self.scroll)
            * self.transform.unwrap_or_default()
            * Affine::translate(self.origin)
    }
}

/// The corners of a layout rectangle, whose position and size are in layout units before any
/// transform, so that a quad and the bounding rect of the same box agree.
fn snapped_corners(rect: Rect) -> [Point; 4] {
    let (x0, y0) = (snap_to_layout_unit(rect.x0), snap_to_layout_unit(rect.y0));
    let x1 = x0 + snap_to_layout_unit(rect.width());
    let y1 = y0 + snap_to_layout_unit(rect.height());
    [
        Point::new(x0, y0),
        Point::new(x1, y0),
        Point::new(x1, y1),
        Point::new(x0, y1),
    ]
}

impl BaseDocument {
    /// `node_id`'s document-relative position and unrounded (sub-pixel) layout in physical
    /// coordinates, without transforms, for CSSOM geometry.
    pub(crate) fn physical_unrounded_geometry(
        &self,
        node_id: NodeId,
    ) -> (crate::util::Point<f32>, taffy::Layout) {
        let (position, layout, _) = self.chain_geometry(node_id);
        (position, layout)
    }

    /// The matrix for the transforms of `node_id` and of those of its ancestors which are below
    /// `stop`, in the coordinates of the untransformed document. `None` when none of them has one.
    /// <https://drafts.csswg.org/css-transforms-1/#transform-rendering>
    pub(crate) fn ancestor_transform(
        &self,
        node_id: NodeId,
        stop: Option<NodeId>,
    ) -> Option<Affine> {
        let scale = self.viewport.scale_f64();
        let mut matrix: Option<Affine> = None;
        let mut current = Some(node_id);
        while let Some(id) = current.filter(|&id| Some(id) != stop) {
            let Some(node) = self.nodes.get(id) else {
                break;
            };
            if let Some(transform) = node.transform().as_deref() {
                // Stored in device pixels
                let [a, b, c, d, e, f] = transform.as_coeffs();
                let transform = Affine::new([a, b, c, d, e / scale, f / scale]);
                let (position, _) = self.physical_unrounded_geometry(id);
                let origin = Vec2::new(position.x.into(), position.y.into());
                let about_box = Affine::translate(origin) * transform * Affine::translate(-origin);
                matrix = Some(about_box * matrix.unwrap_or_default());
            }
            current = node.containing_block();
        }
        matrix
    }

    fn client_mapping(&self, node: &Node, transformed: bool) -> ClientMapping {
        let (position, _, has_transform) = self.chain_geometry(node.id);
        let scroll = self.client_scroll_offset(node);
        ClientMapping {
            origin: Vec2::new(position.x.into(), position.y.into()),
            transform: (transformed && has_transform)
                .then(|| self.ancestor_transform(node.id, None))
                .flatten(),
            scroll: Vec2::new(scroll.x, scroll.y),
        }
    }

    /// The area of each box of `node_id`, in the coordinates of the first box's border box for
    /// a box of its own, and of the inline root's content for a non-atomic inline element or a
    /// text node. Returns the node whose coordinates these are too.
    fn box_rects(&self, node_id: NodeId, area: BoxArea) -> Option<(&Node, SmallVec<[Rect; 1]>)> {
        let node = self.get_node(node_id)?;

        // A text node has no box model: every area of it is the box of its text
        if let Some(text) = node.text_data() {
            let inline_root = node.text_inline_root()?;
            let fragments = node.text_fragment_boxes(0..text.content.len());
            return Some((inline_root, fragments.into_iter().map(local_rect).collect()));
        }

        // Only non-atomic inline elements lack their own layout box: they are
        // flattened into the containing inline root's text layout as style spans.
        if let Some(fragments) = node.inline_fragment_boxes() {
            let inline_root = node.inline_root_ancestor()?;
            let fragments: Vec<_> = fragments.map(local_rect).collect();
            let count = fragments.len();
            let [border, padding, margin] = match area {
                BoxArea::Border => [NO_EDGES; 3],
                _ => inline_box_edges(node, inline_root),
            };
            let rects = fragments.into_iter().enumerate().map(|(index, rect)| {
                // https://drafts.csswg.org/css-break-3/#break-decoration — the sides where the box is split have no margin, border or padding
                let first = index == 0;
                let last = index + 1 == count;
                let side = |width: f64, present: bool| if present { width } else { 0.0 };
                inset(
                    rect,
                    area,
                    &border,
                    &padding,
                    &taffy::Rect {
                        left: side(margin.left, first),
                        right: side(margin.right, last),
                        top: margin.top,
                        bottom: margin.bottom,
                    },
                    (first, last),
                )
            });
            return Some((inline_root, rects.collect()));
        }

        let (_, layout) = self.physical_unrounded_geometry(node_id);
        // A table with captions is its wrapper box, which holds the caption
        // boxes above and below the grid
        // (<https://drafts.csswg.org/css-tables-3/#table-wrapper-box>).
        let rect = match node.table_wrapper() {
            Some((grid_offset, size)) => Rect::from_origin_size(
                (-f64::from(grid_offset.x), -f64::from(grid_offset.y)),
                (size.width.into(), size.height.into()),
            ),
            None => Rect::from_origin_size(
                Point::ZERO,
                (layout.size.width.into(), layout.size.height.into()),
            ),
        };
        let rect = inset(
            rect,
            area,
            &layout.border.map(|width| f64::from(width)),
            &layout.padding.map(|width| f64::from(width)),
            &layout.margin.map(|width| f64::from(width)),
            (true, true),
        );
        Some((node, smallvec![rect]))
    }

    fn boxes(
        &self,
        node_id: NodeId,
        area: BoxArea,
        transformed: bool,
    ) -> SmallVec<[ClientQuad; 1]> {
        let Some((node, rects)) = self.box_rects(node_id, area) else {
            return SmallVec::new();
        };
        let mut mapping = self.client_mapping(node, transformed);
        if node.id != node_id {
            // Fragments are in the inline root's scrolled content
            let scroll = node.scroll_offset();
            mapping.origin -= Vec2::new(scroll.x, scroll.y);
        }
        rects.into_iter().map(|rect| mapping.quad(rect)).collect()
    }

    /// The quads of one area of each box of `node_id`, in client coordinates and with the
    /// transforms of the node and its ancestors applied: one for a box of its own, and one per
    /// line box for a non-atomic inline element.
    /// <https://drafts.csswg.org/cssom-view/#dom-element-getclientrects>
    pub fn node_client_quads(&self, node_id: NodeId, area: BoxArea) -> Vec<ClientQuad> {
        self.boxes(node_id, area, true).into_vec()
    }

    /// The bounding rects of the border boxes of `node_id` (CSSOM `getClientRects()`).
    pub fn node_client_rects(&self, node_id: NodeId) -> Vec<BoundingRect> {
        self.boxes(node_id, BoxArea::Border, true)
            .iter()
            .map(ClientQuad::bounding_rect)
            .collect()
    }

    /// The union of [`node_client_rects`](Self::node_client_rects).
    pub fn get_client_bounding_rect(&self, node_id: NodeId) -> Option<BoundingRect> {
        self.node_client_rects(node_id)
            .into_iter()
            .reduce(BoundingRect::union)
    }

    /// [`get_client_bounding_rect`](Self::get_client_bounding_rect) without any transform, for
    /// the measurements CSSOM View and Resize Observer take from layout alone.
    pub fn get_layout_bounding_rect(&self, node_id: NodeId) -> Option<BoundingRect> {
        self.boxes(node_id, BoxArea::Border, false)
            .iter()
            .map(ClientQuad::bounding_rect)
            .reduce(BoundingRect::union)
    }

    /// The matrix from coordinates in the border box of the first box of `node_id` to client
    /// coordinates.
    pub fn node_client_matrix(&self, node_id: NodeId) -> Option<Affine> {
        let (node, rects) = self.box_rects(node_id, BoxArea::Border)?;
        let mapping = self.client_mapping(node, true);
        if node.id == node_id {
            return Some(mapping.matrix());
        }
        let scroll = node.scroll_offset();
        let first = rects.first()?;
        Some(mapping.matrix() * Affine::translate((first.x0 - scroll.x, first.y0 - scroll.y)))
    }

    /// The point of the border box of the first box of `node_id` which is drawn at the client
    /// point `point`. `None` if the node has no box, or a transform flattens it.
    pub fn client_to_local(&self, node_id: NodeId, point: Point) -> Option<Point> {
        let local = self.node_client_matrix(node_id)?.inverse() * point;
        local.is_finite().then_some(local)
    }

    /// The viewport-relative rects of the part of the text node `node_id` between the byte
    /// offsets `source` of its text (CSSOM `Range.getClientRects()` semantics).
    pub fn text_client_rects(
        &self,
        node_id: NodeId,
        source: std::ops::Range<usize>,
    ) -> Vec<BoundingRect> {
        let Some(node) = self.get_node(node_id) else {
            return Vec::new();
        };
        let Some(inline_root) = node.text_inline_root() else {
            return Vec::new();
        };
        self.inline_boxes_to_client(inline_root, node.text_fragment_boxes(source).into_iter())
            .collect()
    }

    /// Maps boxes relative to the border box of `inline_root` to client rects.
    fn inline_boxes_to_client<'a>(
        &self,
        inline_root: &Node,
        boxes: impl Iterator<Item = taffy::Rect<f32>> + 'a,
    ) -> impl Iterator<Item = BoundingRect> + 'a {
        let mut mapping = self.client_mapping(inline_root, true);
        let scroll = inline_root.scroll_offset();
        mapping.origin -= Vec2::new(scroll.x, scroll.y);
        boxes.map(move |rect| mapping.quad(local_rect(rect)).bounding_rect())
    }

    /// The bounding rect, in the untransformed document's coordinates, of `rect` there, drawn
    /// with the transforms of `node_id` and of its ancestors below `stop`.
    pub(crate) fn transformed_below(
        &self,
        node_id: NodeId,
        stop: Option<NodeId>,
        rect: Rect,
    ) -> Rect {
        self.ancestor_transform(node_id, stop)
            .map_or(rect, |transform| transform.transform_rect_bbox(rect))
    }
}

const NO_EDGES: taffy::Rect<f64> = taffy::Rect {
    left: 0.0,
    right: 0.0,
    top: 0.0,
    bottom: 0.0,
};

/// The border, padding and margin widths of a non-atomic inline element, which has no layout box
/// to hold them. Percentages are of the width of its inline root.
fn inline_box_edges(node: &Node, inline_root: &Node) -> [taffy::Rect<f64>; 3] {
    let Some(styles) = node.primary_styles() else {
        return [NO_EDGES; 3];
    };
    let style = stylo_taffy::to_taffy_style(&styles);
    let width = Some(inline_root.final_layout().content_box_width());
    [
        style.border.resolve_or_zero(width, resolve_calc_value),
        style.padding.resolve_or_zero(width, resolve_calc_value),
        style.margin.resolve_or_zero(width, resolve_calc_value),
    ]
    .map(|edges| edges.map(f64::from))
}

fn local_rect(rect: taffy::Rect<f32>) -> Rect {
    Rect::new(
        rect.left.into(),
        rect.top.into(),
        rect.right.into(),
        rect.bottom.into(),
    )
}

/// The `area` of the box whose border box is `rect`. `sides` says whether the box has its left
/// and right sides.
fn inset(
    rect: Rect,
    area: BoxArea,
    border: &taffy::Rect<f64>,
    padding: &taffy::Rect<f64>,
    margin: &taffy::Rect<f64>,
    sides: (bool, bool),
) -> Rect {
    let horizontal = |value: f64, present: bool| if present { value } else { 0.0 };
    let (left, top, right, bottom) = match area {
        BoxArea::Margin => (-margin.left, -margin.top, -margin.right, -margin.bottom),
        BoxArea::Border => return rect,
        BoxArea::Padding => (
            horizontal(border.left, sides.0),
            border.top,
            horizontal(border.right, sides.1),
            border.bottom,
        ),
        BoxArea::Content => (
            horizontal(border.left + padding.left, sides.0),
            border.top + padding.top,
            horizontal(border.right + padding.right, sides.1),
            border.bottom + padding.bottom,
        ),
    };
    Rect::new(
        rect.x0 + left,
        rect.y0 + top,
        (rect.x1 - right).max(rect.x0 + left),
        (rect.y1 - bottom).max(rect.y0 + top),
    )
}
