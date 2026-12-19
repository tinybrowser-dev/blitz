//! SVG image data and CSS intrinsic sizing for SVG.

use std::sync::Arc;

use usvg::roxmltree;

/// Dimensions declared on the root `<svg>` element, before any resolution.
///
/// Unlike [`usvg::Tree::size`], which always produces a concrete size, this
/// preserves what the SVG actually declared: absent attributes are `None` and
/// percentage lengths are kept unresolved.
#[derive(Debug, Clone, Copy, Default)]
pub struct SvgIntrinsicDimensions {
    /// The root `width` attribute, if declared. Percentages are unresolved.
    pub width: Option<svgtypes::Length>,
    /// The root `height` attribute, if declared. Percentages are unresolved.
    pub height: Option<svgtypes::Length>,
    /// The root `viewBox`, if declared and valid.
    pub view_box: Option<usvg::NonZeroRect>,
    /// The root `preserveAspectRatio` (default `xMidYMid meet`).
    pub preserve_aspect_ratio: svgtypes::AspectRatio,
    /// Whether the root declared a `viewBox` with a zero width or height,
    /// which disables rendering of the element per the SVG spec.
    pub degenerate_view_box: bool,
}

impl SvgIntrinsicDimensions {
    /// Extract the `width`/`height`/`viewBox` attributes declared on the root
    /// element of an already-parsed SVG document, with absent attributes as
    /// `None` and percentages unresolved. [`usvg::Tree`] does not preserve
    /// these (it always resolves to a concrete size), so they are read from
    /// the XML document here.
    pub fn from_xmltree(doc: &roxmltree::Document) -> Self {
        let root = doc.root_element();

        let parse_length = |name: &str| -> Option<svgtypes::Length> {
            root.attribute(name)?.parse::<svgtypes::Length>().ok()
        };
        // Parsed manually rather than via `svgtypes::ViewBox`, which rejects
        // zero sizes: a zero `viewBox` width/height is distinguished from an
        // invalid `viewBox` as it disables rendering of the element.
        let view_box_dims = root.attribute("viewBox").and_then(|s| {
            let mut numbers = svgtypes::NumberListParser::from(s);
            let x = numbers.next()?.ok()? as f32;
            let y = numbers.next()?.ok()? as f32;
            let w = numbers.next()?.ok()? as f32;
            let h = numbers.next()?.ok()? as f32;
            (numbers.next().is_none() && w.is_finite() && h.is_finite() && w >= 0.0 && h >= 0.0)
                .then_some((x, y, w, h))
        });
        let view_box =
            view_box_dims.and_then(|(x, y, w, h)| usvg::NonZeroRect::from_xywh(x, y, w, h));
        let degenerate_view_box = view_box_dims.is_some_and(|(_, _, w, h)| w == 0.0 || h == 0.0);
        let preserve_aspect_ratio = root
            .attribute("preserveAspectRatio")
            .and_then(|s| s.parse().ok())
            .unwrap_or_default();

        Self {
            width: parse_length("width"),
            height: parse_length("height"),
            view_box,
            preserve_aspect_ratio,
            degenerate_view_box,
        }
    }

    /// Whether an absolute `width` or `height` is zero. Percentage lengths stay
    /// unresolved, so they are not zero-sized here.
    pub fn is_zero_sized(&self) -> bool {
        use svgtypes::LengthUnit;
        let zero = |length: Option<svgtypes::Length>| {
            length.is_some_and(|length| length.unit != LengthUnit::Percent && length.number == 0.0)
        };
        zero(self.width) || zero(self.height)
    }
}

/// A parsed SVG image.
///
/// usvg always resolves the root `<svg>` to a concrete [`usvg::Tree::size`],
/// falling back to the `viewBox` size when `width`/`height` are absent or given
/// as percentages. For CSS sizing purposes, however, such an SVG has *no*
/// intrinsic width/height (only an intrinsic aspect ratio). The accessors on
/// this type resolve the CSS intrinsic dimensions from the declared root
/// attributes, which are captured at parse time.
#[derive(Debug, Clone)]
pub struct SvgImageData {
    /// The parsed SVG tree.
    pub tree: Arc<usvg::Tree>,
    /// The dimensions declared on the root `<svg>` element.
    pub intrinsic_dimensions: SvgIntrinsicDimensions,
}

/// Why an SVG image could not be converted.
#[derive(Debug)]
pub enum SvgError {
    /// usvg rejected the document.
    Usvg(usvg::Error),
    /// A `clip-path` or `mask` reference chain returns to itself.
    ReferenceCycle {
        /// The attribute that names the cycle.
        attribute: &'static str,
    },
}

impl From<usvg::Error> for SvgError {
    fn from(error: usvg::Error) -> Self {
        Self::Usvg(error)
    }
}

impl std::fmt::Display for SvgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Usvg(error) => error.fmt(f),
            Self::ReferenceCycle { attribute } => {
                write!(f, "the {attribute} reference chain returns to itself")
            }
        }
    }
}

impl SvgImageData {
    /// Parse an SVG image from raw data, capturing both the rendered
    /// [`usvg::Tree`] and the declared root dimensions from a single XML
    /// parse.
    ///
    /// Like [`usvg::Tree::from_data`], gzip-compressed data (SVGZ) is
    /// decompressed first.
    ///
    /// # Errors
    ///
    /// The data is not an SVG document usvg can convert, or a `clip-path` or
    /// `mask` reference chain returns to itself ([`SvgError::ReferenceCycle`]).
    pub fn from_data(
        data: &[u8],
        options: &usvg::Options,
        resolvers: &usvg::Resolvers,
    ) -> Result<Self, SvgError> {
        // Gzip magic bytes, matching the SVGZ detection in `usvg::Tree::from_data`.
        let decompressed;
        let data = if data.starts_with(&[0x1f, 0x8b]) {
            decompressed = usvg::decompress_svgz(data)?;
            decompressed.as_slice()
        } else {
            data
        };

        let text = std::str::from_utf8(data).map_err(|_| usvg::Error::NotAnUtf8Str)?;
        let xml_options = roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        let doc = roxmltree::Document::parse_with_options(text, xml_options)
            .map_err(usvg::Error::ParsingFailed)?;
        // usvg follows a `clip-path` or `mask` reference while converting the
        // element it names, and records only finished conversions, so a cycle
        // recurses until the process overflows its stack and dies. A clip path
        // that cannot be resolved is invalid, and an empty clipping path
        // completely clips away the element that named it
        // (<https://drafts.csswg.org/css-masking-1/#ClipPathElement>), so the
        // image is rejected here instead: it paints nothing.
        if let Some(attribute) = reference_cycle(&doc) {
            return Err(SvgError::ReferenceCycle { attribute });
        }
        let intrinsic_dimensions = SvgIntrinsicDimensions::from_xmltree(&doc);
        let tree = match usvg::Tree::from_xmltree(&doc, options, resolvers) {
            Ok(tree) => tree,
            // usvg rejects a zero width or height, but an SVG image with a
            // zero dimension is valid and paints nothing. Keep a placeholder
            // tree so callers can still read the declared intrinsic size
            // (<https://svgwg.org/svg2-draft/coords.html#IntrinsicSizing>).
            Err(_) if intrinsic_dimensions.is_zero_sized() => usvg::Tree::from_str(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"/>",
                options,
                resolvers,
            )?,
            Err(error) => return Err(error.into()),
        };
        Ok(Self {
            tree: Arc::new(tree),
            intrinsic_dimensions,
        })
    }

    /// The intrinsic width in CSS px, present only when the root `<svg>`
    /// declared an absolute (non-percentage) `width`.
    pub fn intrinsic_width(&self) -> Option<f32> {
        use svgtypes::LengthUnit;
        self.intrinsic_dimensions
            .width
            .filter(|len| len.unit != LengthUnit::Percent)
            .map(|len| match len.unit {
                LengthUnit::None | LengthUnit::Px => len.number as f32,
                _ => self.tree.size().width(),
            })
    }

    /// The intrinsic height in CSS px, present only when the root `<svg>`
    /// declared an absolute (non-percentage) `height`.
    pub fn intrinsic_height(&self) -> Option<f32> {
        use svgtypes::LengthUnit;
        self.intrinsic_dimensions
            .height
            .filter(|len| len.unit != LengthUnit::Percent)
            .map(|len| match len.unit {
                LengthUnit::None | LengthUnit::Px => len.number as f32,
                _ => self.tree.size().height(),
            })
    }

    /// The aspect ratio of the root `<svg>`'s `viewBox`, if it declares one.
    pub fn viewbox_aspect_ratio(&self) -> Option<f32> {
        self.intrinsic_dimensions
            .view_box
            .map(|view_box| view_box.width() / view_box.height())
    }

    /// The transform from the rendered tree (in [`usvg::Tree::size`] units) to a
    /// viewport of the given size, applying the root `viewBox` and
    /// `preserveAspectRatio`. Without a `viewBox` the tree is stretched to fill it.
    pub fn viewport_transform(&self, width: f32, height: f32) -> usvg::Transform {
        let size = self.tree.size();
        let stretch = usvg::Transform::from_scale(width / size.width(), height / size.height());
        let Some(view_box) = self.intrinsic_dimensions.view_box else {
            return stretch;
        };
        let aspect = self.intrinsic_dimensions.preserve_aspect_ratio;
        // usvg has already mapped the `viewBox` onto `Tree::size`, so undo that first.
        let view_box_to_tree = view_box_transform(view_box, aspect, size.width(), size.height());
        match view_box_to_tree.invert() {
            Some(tree_to_view_box) => {
                view_box_transform(view_box, aspect, width, height).pre_concat(tree_to_view_box)
            }
            None => stretch,
        }
    }

    /// The root `width` attribute resolved against a containing block width:
    /// percentages resolve against the containing block (`None` if it is
    /// indefinite) and an absent attribute is `None`.
    ///
    /// This is only appropriate for an inline `<svg>` element, where the
    /// attributes behave as presentation attributes. SVG used as an image
    /// (e.g. `<img src>` or a background) must use [`Self::intrinsic_width`],
    /// as its intrinsic dimensions are context-free per CSS.
    pub fn resolved_width(&self, container_width: Option<f32>) -> Option<f32> {
        use svgtypes::LengthUnit;
        match self.intrinsic_dimensions.width {
            Some(len) if len.unit != LengthUnit::Percent => Some(self.tree.size().width()),
            Some(len) => container_width.map(|cw| cw * (len.number as f32) / 100.0),
            None => None,
        }
    }

    /// The root `height` attribute resolved against a containing block height.
    /// See [`Self::resolved_width`].
    pub fn resolved_height(&self, container_height: Option<f32>) -> Option<f32> {
        use svgtypes::LengthUnit;
        match self.intrinsic_dimensions.height {
            Some(len) if len.unit != LengthUnit::Percent => Some(self.tree.size().height()),
            Some(len) => container_height.map(|ch| ch * (len.number as f32) / 100.0),
            None => None,
        }
    }

    /// The intrinsic aspect ratio of the SVG: the ratio of its declared
    /// `width`/`height` when both are absolute lengths, otherwise the
    /// `viewBox` ratio, otherwise the ratio of the resolved
    /// [`usvg::Tree::size`] (which is always non-zero).
    pub fn aspect_ratio(&self) -> f32 {
        match (self.intrinsic_width(), self.intrinsic_height()) {
            (Some(w), Some(h)) => w / h,
            _ => self.viewbox_aspect_ratio().unwrap_or_else(|| {
                let size = self.tree.size();
                size.width() / size.height()
            }),
        }
    }

    /// The intrinsic dimensions of the SVG resolved per CSS replaced element
    /// sizing: a missing dimension is computed from the declared one and the
    /// intrinsic aspect ratio; if neither is declared, the resolved
    /// [`usvg::Tree::size`] is used as a fallback.
    pub fn intrinsic_size(&self) -> (f32, f32) {
        let aspect_ratio = self.aspect_ratio();
        match (self.intrinsic_width(), self.intrinsic_height()) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => (w, w / aspect_ratio),
            (None, Some(h)) => (h * aspect_ratio, h),
            (None, None) => {
                // No intrinsic dimensions. If there is an intrinsic aspect ratio, apply
                // the CSS default sizing algorithm: contain within the default object
                // size of 300x150. Otherwise fall back to the resolved tree size.
                if self.viewbox_aspect_ratio().is_some() {
                    let scale = (300.0 / aspect_ratio).min(150.0);
                    (scale * aspect_ratio, scale)
                } else {
                    let size = self.tree.size();
                    (size.width(), size.height())
                }
            }
        }
    }
}

/// Map a `viewBox` onto a viewport of the given size per `preserveAspectRatio`.
fn view_box_transform(
    view_box: usvg::NonZeroRect,
    aspect: svgtypes::AspectRatio,
    width: f32,
    height: f32,
) -> usvg::Transform {
    use svgtypes::Align;

    let sx = width / view_box.width();
    let sy = height / view_box.height();
    let (sx, sy) = if aspect.align == Align::None {
        (sx, sy)
    } else if aspect.slice {
        (sx.max(sy), sx.max(sy))
    } else {
        (sx.min(sy), sx.min(sy))
    };
    let (align_x, align_y) = match aspect.align {
        Align::None | Align::XMinYMin => (0.0, 0.0),
        Align::XMidYMin => (0.5, 0.0),
        Align::XMaxYMin => (1.0, 0.0),
        Align::XMinYMid => (0.0, 0.5),
        Align::XMidYMid => (0.5, 0.5),
        Align::XMaxYMid => (1.0, 0.5),
        Align::XMinYMax => (0.0, 1.0),
        Align::XMidYMax => (0.5, 1.0),
        Align::XMaxYMax => (1.0, 1.0),
    };
    let tx = (width - view_box.width() * sx) * align_x - view_box.x() * sx;
    let ty = (height - view_box.height() * sy) * align_y - view_box.y() * sy;
    usvg::Transform::from_row(sx, 0.0, 0.0, sy, tx, ty)
}

/// The attribute whose reference chain returns to itself, if any.
///
/// usvg 0.48 converts a `<clipPath>` or `<mask>` by walking the elements it
/// contains, converting every `clip-path`/`mask` they name, and caching only
/// the conversions that finish. A chain that comes back to an element still
/// being converted therefore recurses without bound and overflows the stack.
/// The spec has no rendering for such a reference: the clip path it names is
/// invalid, and an empty clipping path completely clips away the element that
/// applied it (<https://drafts.csswg.org/css-masking-1/#ClipPathElement>).
fn reference_cycle(doc: &roxmltree::Document<'_>) -> Option<&'static str> {
    [("clipPath", "clip-path"), ("mask", "mask")]
        .into_iter()
        .find(|(element, attribute)| has_reference_cycle(doc, element, attribute))
        .map(|(_, attribute)| attribute)
}

/// Whether any `<element>` reaches itself through its own `attribute` chains.
///
/// An element's `attribute` is resolved while the nearest enclosing
/// `<element>` is converted, so the graph has one node per `<element>` and one
/// edge per reference its subtree holds.
fn has_reference_cycle(doc: &roxmltree::Document<'_>, element: &str, attribute: &str) -> bool {
    use std::collections::HashMap;

    let containers: HashMap<&str, roxmltree::NodeId> = doc
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == element)
        .filter_map(|node| node.attribute("id").map(|id| (id, node.id())))
        .collect();
    if containers.is_empty() {
        return false;
    }
    let mut edges: HashMap<roxmltree::NodeId, Vec<roxmltree::NodeId>> = HashMap::new();
    for node in doc.descendants().filter(roxmltree::Node::is_element) {
        let target = node
            .attribute(attribute)
            .and_then(reference_id)
            .and_then(|id| containers.get(id));
        let Some(&target) = target else {
            continue;
        };
        // `ancestors` starts at the node itself, so an element that names a
        // reference from inside its own subtree is its own owner.
        let owner = node
            .ancestors()
            .find(|ancestor| {
                ancestor.is_element()
                    && ancestor.tag_name().name() == element
                    && ancestor.attribute("id").is_some()
            })
            .map(|ancestor| ancestor.id());
        if let Some(owner) = owner {
            edges.entry(owner).or_default().push(target);
        }
    }

    // 1 while a node is on the current path, 2 once its subtree is known
    // acyclic. Iterative so a deep chain cannot overflow this stack too.
    let mut state: HashMap<roxmltree::NodeId, u8> = HashMap::new();
    for &start in containers.values() {
        if state.get(&start) == Some(&2) {
            continue;
        }
        state.insert(start, 1);
        let mut stack = vec![(start, 0_usize)];
        while let Some((node, edge)) = stack.last_mut() {
            let targets = edges.get(node).map_or(&[][..], Vec::as_slice);
            let Some(&target) = targets.get(*edge) else {
                state.insert(*node, 2);
                stack.pop();
                continue;
            };
            *edge += 1;
            match state.get(&target) {
                Some(1) => return true,
                Some(2) => {}
                _ => {
                    state.insert(target, 1);
                    stack.push((target, 0));
                }
            }
        }
    }
    false
}

/// The `#id` a `url(#id)` attribute value names, if it names one.
fn reference_id(value: &str) -> Option<&str> {
    let url = value.trim_start().strip_prefix("url(")?;
    let inner = &url[..url.find(')')?];
    let target = inner.trim().trim_matches(['"', '\'']).trim();
    target.strip_prefix('#').map(str::trim)
}

#[cfg(test)]
mod tests {
    use super::{SvgError, SvgImageData};

    fn parse(source: &str) -> Result<SvgImageData, SvgError> {
        SvgImageData::from_data(source.as_bytes(), &usvg::Options::default(), &usvg::Resolvers::default())
    }

    /// A `clipPath` chain that returns to its start is rejected, not converted:
    /// usvg recurses on it until the stack overflows.
    #[test]
    fn a_clip_path_cycle_is_rejected() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
            <defs>
                <clipPath id="a"><rect width="1" height="1" clip-path="url(#b)"/></clipPath>
                <clipPath id="b"><rect width="1" height="1" clip-path="url(#a)"/></clipPath>
            </defs>
            <circle r="5" clip-path="url(#a)"/>
        </svg>"#;
        assert!(matches!(
            parse(svg),
            Err(SvgError::ReferenceCycle {
                attribute: "clip-path"
            })
        ));
    }

    /// The WPT case that crashed the in-process runner: a three-element cycle
    /// reached through children, with quotes and spaces around the URL.
    #[test]
    fn a_clip_path_cycle_through_children_is_rejected() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
            <defs>
                <clipPath id="clip0">
                    <rect width="1" height="1" clip-path="url(#clip)"/>
                </clipPath>
                <clipPath id="clip2">
                    <rect width="100" height="100" clip-path="url( '#clip0' )"/>
                </clipPath>
                <clipPath id="clip">
                    <rect width="1" height="1" clip-path="url(#clip2)"/>
                </clipPath>
            </defs>
            <circle r="5" clip-path="url(#clip)"/>
        </svg>"#;
        assert!(matches!(
            parse(svg),
            Err(SvgError::ReferenceCycle {
                attribute: "clip-path"
            })
        ));
    }

    /// The same guard covers `mask`, which usvg converts the same way.
    #[test]
    fn a_mask_cycle_is_rejected() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
            <defs>
                <mask id="m"><rect width="1" height="1" mask="url(#m)"/></mask>
            </defs>
            <circle r="5" mask="url(#m)"/>
        </svg>"#;
        assert!(matches!(
            parse(svg),
            Err(SvgError::ReferenceCycle { attribute: "mask" })
        ));
    }

    /// A nested reference that ends is not a cycle, so a normal SVG still
    /// converts.
    #[test]
    fn a_nested_reference_without_a_cycle_is_accepted() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
            <defs>
                <clipPath id="inner"><rect width="1" height="1"/></clipPath>
                <clipPath id="outer">
                    <rect width="2" height="2" clip-path="url(#inner)"/>
                </clipPath>
            </defs>
            <circle r="5" clip-path="url(#outer)"/>
        </svg>"#;
        assert!(parse(svg).is_ok());
    }

    /// A reference to an id that does not exist is invalid, not recursive: usvg
    /// stops at it.
    #[test]
    fn a_missing_reference_is_not_a_cycle() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10">
            <clipPath id="a"><rect width="1" height="1" clip-path="url(#missing)"/></clipPath>
            <circle r="5" clip-path="url(#a)"/>
        </svg>"#;
        assert!(parse(svg).is_ok());
    }
}
