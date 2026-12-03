//! Font matching for deferred `@font-face` sources.
//!
//! A face downloads only when some rendered text needs it, and which face a
//! run needs is decided by the CSS Fonts 4 matching algorithm: within a
//! family the set of faces is narrowed by `font-width`, then `font-style`,
//! then `font-weight`, and the surviving face is the one the run uses
//! (<https://drafts.csswg.org/css-fonts-4/#font-matching-algorithm>).
//! `unicode-range` takes no part in that narrowing; it says whether the
//! selected face supports a codepoint, which the caller checks.

use style::font_face::{ComputedFontStyleRange, ComputedFontWeightRange, ComputedFontWidthRange};
use style::values::computed::font::{FontStyle, FontWeight, FontWidth};

/// The computed `@font-face` descriptors that font matching compares.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FaceDescriptors {
    /// The `font-style` descriptor range. `normal` is the zero-degree range.
    pub(crate) style: ComputedFontStyleRange,
    /// The `font-weight` descriptor range.
    pub(crate) weight: ComputedFontWeightRange,
    /// The `font-width` descriptor range (`font-stretch` is its legacy alias).
    pub(crate) width: ComputedFontWidthRange,
}

impl FaceDescriptors {
    /// Reads the descriptors matching compares. An absent descriptor takes
    /// its initial value, `normal`: weight 400 and width 100%
    /// (<https://drafts.csswg.org/css-fonts-4/#font-property-descriptors>).
    pub(crate) fn from_descriptors(descriptors: &style::font_face::Descriptors) -> Self {
        Self {
            style: descriptors
                .font_style
                .as_ref()
                .and_then(|range| range.compute())
                .unwrap_or(ComputedFontStyleRange(FontStyle::NORMAL, FontStyle::NORMAL)),
            weight: descriptors
                .font_weight
                .as_ref()
                .and_then(|range| range.compute())
                .unwrap_or(ComputedFontWeightRange(
                    FontWeight::NORMAL,
                    FontWeight::NORMAL,
                )),
            width: descriptors
                .font_width
                .as_ref()
                .and_then(|range| range.compute())
                .unwrap_or(ComputedFontWidthRange(FontWidth::NORMAL, FontWidth::NORMAL)),
        }
    }
}

/// The computed font properties of one run of text.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct UsedFace {
    pub(crate) style: FontStyle,
    pub(crate) weight: FontWeight,
    pub(crate) width: FontWidth,
}

/// The faces of one family a run with `used` selects. Indices are positions
/// in `faces`.
///
/// More than one index is returned only when the descriptors tie or the
/// narrowing reaches the spec's "user agent chooses the remaining face" step;
/// every returned face is a face the run may use.
pub(crate) fn matching_faces(faces: &[FaceDescriptors], used: UsedFace) -> Vec<usize> {
    let all: Vec<usize> = (0..faces.len()).collect();
    let by_width = narrow_width(faces, &all, width_percent(used.width));
    let by_style = narrow_style(faces, &by_width, style_shape(used.style));
    narrow_weight(faces, &by_style, used.weight.value())
}

/// `font-width` as a percentage, where `normal` is 100.
fn width_percent(width: FontWidth) -> f32 {
    width.to_percentage().0 * 100.0
}

/// A computed `font-style` mapped onto the axes matching compares: `italic`
/// is a flag, and every other value is an oblique angle range in degrees
/// (<https://drafts.csswg.org/css-fonts-4/#font-style-descriptor>).
#[derive(Clone, Copy, Debug)]
struct StyleShape {
    italic: bool,
    min: f32,
    max: f32,
}

fn style_shape(style: FontStyle) -> StyleShape {
    if style == FontStyle::ITALIC {
        return StyleShape {
            italic: true,
            min: 0.0,
            max: 0.0,
        };
    }
    let degrees = style.oblique_degrees();
    StyleShape {
        italic: false,
        min: degrees,
        max: degrees,
    }
}

fn descriptor_style(range: &ComputedFontStyleRange) -> StyleShape {
    if range.0 == FontStyle::ITALIC {
        return StyleShape {
            italic: true,
            min: 0.0,
            max: 0.0,
        };
    }
    StyleShape {
        italic: false,
        min: range.0.oblique_degrees(),
        max: range.1.oblique_degrees(),
    }
}

/// Narrow by the `font-width` descriptor
/// (<https://drafts.csswg.org/css-fonts-4/#font-width-matching>).
fn narrow_width(faces: &[FaceDescriptors], candidates: &[usize], target: f32) -> Vec<usize> {
    let bounds = |index: usize| {
        (
            width_percent(faces[index].width.0),
            width_percent(faces[index].width.1),
        )
    };
    let containing: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|&index| {
            let (min, max) = bounds(index);
            min <= target && target <= max
        })
        .collect();
    if !containing.is_empty() {
        return containing;
    }
    // No face supports the value. Widths below the target are checked in
    // descending order when the target is at most 100%, and above the target
    // in ascending order otherwise; the other side follows
    // (<https://drafts.csswg.org/css-fonts-4/#font-width-matching>).
    let point = |index: usize| {
        let (min, max) = bounds(index);
        target.clamp(min, max)
    };
    let chosen = if target <= 100.0 {
        candidates
            .iter()
            .map(|&index| point(index))
            .filter(|value| *value < target)
            .max_by(f32::total_cmp)
            .or_else(|| {
                candidates
                    .iter()
                    .map(|&index| point(index))
                    .filter(|value| *value > target)
                    .min_by(f32::total_cmp)
            })
    } else {
        candidates
            .iter()
            .map(|&index| point(index))
            .filter(|value| *value > target)
            .min_by(f32::total_cmp)
            .or_else(|| {
                candidates
                    .iter()
                    .map(|&index| point(index))
                    .filter(|value| *value < target)
                    .max_by(f32::total_cmp)
            })
    };
    let Some(chosen) = chosen else {
        return candidates.to_vec();
    };
    candidates
        .iter()
        .copied()
        .filter(|&index| {
            let (min, max) = bounds(index);
            min <= chosen && chosen <= max
        })
        .collect()
}

/// Narrow by the `font-style` descriptor
/// (<https://drafts.csswg.org/css-fonts-4/#font-style-matching>).
fn narrow_style(faces: &[FaceDescriptors], candidates: &[usize], target: StyleShape) -> Vec<usize> {
    let keys: Vec<(u8, f32)> = candidates
        .iter()
        .map(|&index| style_key(descriptor_style(&faces[index].style), target))
        .collect();
    let Some(best) = keys
        .iter()
        .copied()
        .min_by(|left, right| left.0.cmp(&right.0).then(left.1.total_cmp(&right.1)))
    else {
        return Vec::new();
    };
    candidates
        .iter()
        .zip(keys)
        .filter(|(_, key)| *key == best)
        .map(|(index, _)| *index)
        .collect()
}

/// The spec's style search as a sort key: the lowest `(step, distance)` wins.
/// Steps follow the order each `font-style` case lists them in
/// (<https://drafts.csswg.org/css-fonts-4/#font-style-matching>).
fn style_key(face: StyleShape, target: StyleShape) -> (u8, f32) {
    if target.italic {
        if face.italic {
            return (0, 0.0);
        }
        // Oblique angles at or above 11deg are preferred over lower ones, and
        // lower ones over negative angles.
        if face.max >= 11.0 {
            (1, face.min.max(11.0))
        } else if face.max >= 0.0 {
            (2, -face.max)
        } else {
            (3, -face.max)
        }
    } else if face.italic {
        // An italic face is consulted after non-negative oblique faces, and
        // before negative oblique faces for a normal request.
        if target.min == 0.0 {
            (2, 0.0)
        } else {
            (3, 0.0)
        }
    } else if face.min <= target.min && target.min <= face.max {
        (0, 0.0)
    } else if face.min == 0.0 && face.max == 0.0 {
        // `normal` is the zero-degree oblique. A non-zero request consults it
        // only after italic faces
        // (<https://drafts.csswg.org/css-fonts-4/#font-style-matching>).
        (4, 0.0)
    } else if target.min > 0.0 {
        if target.min >= 11.0 {
            if face.min > target.min {
                (1, face.min - target.min)
            } else if face.max >= 0.0 {
                (2, target.min - face.max)
            } else {
                (4, -face.max)
            }
        } else if face.max >= 0.0 && face.max < target.min {
            (1, target.min - face.max)
        } else if face.min > target.min {
            (2, face.min - target.min)
        } else {
            (4, -face.max)
        }
    } else if target.min < 0.0 {
        // A negative oblique request mirrors the positive order in the
        // opposite direction.
        if face.max < target.min {
            (1, target.min - face.max)
        } else if face.min <= 0.0 {
            (2, face.min - target.min)
        } else {
            (4, face.min)
        }
    } else if face.min > 0.0 {
        // `normal` checks non-negative oblique values in ascending order,
        // then italic, then negative oblique values in descending order.
        (1, face.min)
    } else {
        (3, -face.max)
    }
}

/// Narrow by the `font-weight` descriptor
/// (<https://drafts.csswg.org/css-fonts-4/#font-weight-matching>).
fn narrow_weight(faces: &[FaceDescriptors], candidates: &[usize], target: f32) -> Vec<usize> {
    let bounds = |index: usize| (faces[index].weight.0.value(), faces[index].weight.1.value());
    let containing: Vec<usize> = candidates
        .iter()
        .copied()
        .filter(|&index| {
            let (min, max) = bounds(index);
            min <= target && target <= max
        })
        .collect();
    if !containing.is_empty() {
        return containing;
    }
    let point = |index: usize| {
        let (min, max) = bounds(index);
        target.clamp(min, max)
    };
    let points = || candidates.iter().map(|&index| point(index));
    let chosen = if (400.0..=500.0).contains(&target) {
        points()
            .filter(|value| *value >= target && *value <= 500.0)
            .min_by(f32::total_cmp)
            .or_else(|| {
                points()
                    .filter(|value| *value < target)
                    .max_by(f32::total_cmp)
            })
            .or_else(|| {
                points()
                    .filter(|value| *value > 500.0)
                    .min_by(f32::total_cmp)
            })
    } else if target < 400.0 {
        points()
            .filter(|value| *value <= target)
            .max_by(f32::total_cmp)
            .or_else(|| {
                points()
                    .filter(|value| *value > target)
                    .min_by(f32::total_cmp)
            })
    } else {
        points()
            .filter(|value| *value >= target)
            .min_by(f32::total_cmp)
            .or_else(|| {
                points()
                    .filter(|value| *value < target)
                    .max_by(f32::total_cmp)
            })
    };
    let Some(chosen) = chosen else {
        return candidates.to_vec();
    };
    candidates
        .iter()
        .copied()
        .filter(|&index| {
            let (min, max) = bounds(index);
            min <= chosen && chosen <= max
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn face(weight: f32, style: FontStyle) -> FaceDescriptors {
        FaceDescriptors {
            style: ComputedFontStyleRange(style, style),
            weight: ComputedFontWeightRange(
                FontWeight::from_float(weight),
                FontWeight::from_float(weight),
            ),
            width: ComputedFontWidthRange(FontWidth::NORMAL, FontWidth::NORMAL),
        }
    }

    fn used(weight: f32, style: FontStyle) -> UsedFace {
        UsedFace {
            style,
            weight: FontWeight::from_float(weight),
            width: FontWidth::NORMAL,
        }
    }

    #[test]
    fn exact_weight_selects_only_that_face() {
        let faces = [
            face(100.0, FontStyle::NORMAL),
            face(200.0, FontStyle::NORMAL),
            face(300.0, FontStyle::NORMAL),
        ];
        assert_eq!(
            matching_faces(&faces, used(300.0, FontStyle::NORMAL)),
            vec![2]
        );
    }

    #[test]
    fn missing_weight_follows_the_spec_search_order() {
        let faces = [
            face(400.0, FontStyle::NORMAL),
            face(700.0, FontStyle::NORMAL),
        ];
        // Above 500 the search goes up first.
        assert_eq!(
            matching_faces(&faces, used(600.0, FontStyle::NORMAL)),
            vec![1]
        );
        // Between 400 and 500 the search reaches 500 before going down, and a
        // family with nothing in that band falls back to the nearest lighter
        // face.
        assert_eq!(
            matching_faces(&faces, used(450.0, FontStyle::NORMAL)),
            vec![0]
        );
        // Below 400 the search goes down first, then up.
        assert_eq!(
            matching_faces(&faces, used(300.0, FontStyle::NORMAL)),
            vec![0]
        );
    }

    #[test]
    fn italic_text_selects_an_italic_face_only() {
        let faces = [
            face(400.0, FontStyle::NORMAL),
            face(400.0, FontStyle::ITALIC),
        ];
        assert_eq!(
            matching_faces(&faces, used(400.0, FontStyle::NORMAL)),
            vec![0]
        );
        assert_eq!(
            matching_faces(&faces, used(400.0, FontStyle::ITALIC)),
            vec![1]
        );
    }

    #[test]
    fn an_oblique_request_prefers_oblique_then_italic() {
        let faces = [
            face(400.0, FontStyle::NORMAL),
            face(400.0, FontStyle::ITALIC),
        ];
        // Nothing oblique is declared, so the italic face wins over `normal`.
        assert_eq!(
            matching_faces(&faces, used(400.0, FontStyle::oblique(14.0))),
            vec![1]
        );
    }

    #[test]
    fn a_range_descriptor_matches_every_value_inside_it() {
        let faces = [FaceDescriptors {
            style: ComputedFontStyleRange(FontStyle::NORMAL, FontStyle::NORMAL),
            weight: ComputedFontWeightRange(
                FontWeight::from_float(100.0),
                FontWeight::from_float(900.0),
            ),
            width: ComputedFontWidthRange(FontWidth::NORMAL, FontWidth::NORMAL),
        }];
        assert_eq!(
            matching_faces(&faces, used(650.0, FontStyle::NORMAL)),
            vec![0]
        );
    }
}
