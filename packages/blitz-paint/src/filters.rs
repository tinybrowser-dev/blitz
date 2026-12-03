use blitz_dom::util::ToColorColor as _;
use style::color::AbsoluteColor;
pub(crate) use style::computed_values::filter::single_value::T as StyloFilter;

use anyrender::filters::{Filter, FilterEffect};
use kurbo::Rect;

pub(crate) fn convert_filters(filters: &[StyloFilter], bounds: Rect) -> Option<Filter> {
    // https://drafts.fxtf.org/filter-effects-1/#filter-function-list
    // An identity filter function changes nothing, so a list made only of
    // them paints no effect and must not force an isolation layer.
    if filters.iter().all(filter_is_noop) {
        return None;
    }

    Some(Filter::linear_list(
        filters
            .iter()
            .filter(|filter| !filter_is_noop(filter))
            .filter_map(convert_single_filter),
        bounds,
    ))
}

fn filter_is_noop(filter: &StyloFilter) -> bool {
    match filter {
        StyloFilter::Blur(radius) => radius.px() == 0.0,
        StyloFilter::Brightness(amount) => amount.0 == 1.0,
        StyloFilter::Contrast(amount) => amount.0 == 1.0,
        StyloFilter::Grayscale(amount) => amount.0 == 0.0,
        StyloFilter::HueRotate(angle) => angle.radians() == 0.0,
        StyloFilter::Invert(amount) => amount.0 == 0.0,
        StyloFilter::Opacity(amount) => amount.0 == 1.0,
        StyloFilter::Saturate(amount) => amount.0 == 1.0,
        StyloFilter::Sepia(amount) => amount.0 == 0.0,
        StyloFilter::DropShadow(_) => false,
        StyloFilter::Url(_) => true,
    }
}

pub(crate) fn convert_single_filter(filter: &StyloFilter) -> Option<FilterEffect> {
    Some(match filter {
        StyloFilter::Blur(radius) => FilterEffect::blur(radius.px()),
        StyloFilter::Brightness(amount) => FilterEffect::brightness(amount.0),
        StyloFilter::Contrast(amount) => FilterEffect::contrast(amount.0),
        StyloFilter::Grayscale(amount) => FilterEffect::grayscale(amount.0),
        StyloFilter::HueRotate(angle) => FilterEffect::hue_rotate(angle.radians()),
        StyloFilter::Invert(amount) => FilterEffect::invert(amount.0),
        StyloFilter::Opacity(amount) => FilterEffect::opacity(amount.0),
        StyloFilter::Saturate(amount) => FilterEffect::saturate(amount.0),
        StyloFilter::Sepia(amount) => FilterEffect::sepia(amount.0),
        StyloFilter::DropShadow(shadow) => FilterEffect::drop_shadow(
            shadow.horizontal.px(),
            shadow.vertical.px(),
            shadow.blur.px(),
            // TODO: pass in correct currentColor
            shadow
                .color
                .resolve_to_absolute(&AbsoluteColor::BLACK)
                .as_color_color(),
        ),
        StyloFilter::Url(_) => return None,
    })
}

#[cfg(test)]
mod tests {
    use style::values::generics::{NonNegative, ZeroToOne};

    use super::*;

    #[test]
    fn an_identity_filter_list_paints_no_layer() {
        let filters = [
            StyloFilter::Opacity(ZeroToOne(1.0)),
            StyloFilter::Brightness(NonNegative(1.0)),
            StyloFilter::Blur(NonNegative(style::values::computed::Length::new(0.0))),
        ];

        assert!(convert_filters(&filters, Rect::ZERO).is_none());
    }

    #[test]
    fn a_non_identity_filter_list_still_paints_a_layer() {
        let filters = [StyloFilter::Opacity(ZeroToOne(0.5))];

        assert!(convert_filters(&filters, Rect::ZERO).is_some());
    }
}
