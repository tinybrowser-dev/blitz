use super::ElementCx;
use crate::color::{Color, ToColorColor as _};
use anyrender::{AntiAliasing, PaintScene};
use blitz_dom::CopyStyleGetters;
use blitz_dom::local_name;
use kurbo::{Affine, BezPath, Cap, Circle, Join, Point, Rect, Stroke};
use peniko::Fill;
use style::computed_values::direction::T as Direction;
use style::values::specified::box_::Appearance;

impl ElementCx<'_, '_> {
    pub(super) fn draw_input(&self, scene: &mut impl PaintScene) {
        if self.element.name.local != local_name!("input")
            || self.style.get_box().appearance == Appearance::None
        {
            return;
        }
        if let Some(position) = self.element.range_input_position() {
            self.draw_range(scene, position);
            return;
        }
        let Some(checked) = self.element.checkbox_input_checked() else {
            return;
        };

        let type_attr = self.node.attr(local_name!("type"));
        // The widget is a square in the middle of the box.
        let border_box = self.frame.border_box;
        let side = border_box.width().min(border_box.height());
        let square = Rect::from_center_size(border_box.center(), (side, side));
        let scale = side / 16.0;

        match type_attr {
            Some(kind) if kind.eq_ignore_ascii_case("checkbox") => {
                let transform = self.transform * Affine::translate(square.origin().to_vec2());
                draw_checkbox(scene, checked, side, transform, self.accent_color(), scale);
            }
            Some(kind) if kind.eq_ignore_ascii_case("radio") => {
                draw_radio_button(
                    scene,
                    checked,
                    square.center(),
                    self.transform,
                    self.accent_color(),
                    scale,
                );
            }
            _ => {}
        }
    }

    // The arrow goes in the 16px a drop-down box reserves past its labels.
    // https://html.spec.whatwg.org/multipage/rendering.html#the-select-element-2
    pub(super) fn draw_drop_down_arrow(&self, scene: &mut impl PaintScene) {
        if !self.element.is_drop_down_box() || self.style.get_box().appearance == Appearance::None {
            return;
        }
        let content_box = self.frame.content_box();
        let pixel = self.scale * f64::from(self.style.effective_zoom.value());
        let reversed = self.style.clone_direction() == Direction::Rtl;
        let inline_end = |start: f64, end: f64| {
            if reversed {
                start + 8.0 * pixel
            } else {
                end - 8.0 * pixel
            }
        };
        let center = if self.style.writing_mode.is_vertical() {
            Point::new(
                content_box.center().x,
                inline_end(content_box.y0, content_box.y1),
            )
        } else {
            Point::new(
                inline_end(content_box.x0, content_box.x1),
                content_box.center().y,
            )
        };

        let mut path = BezPath::new();
        path.move_to(center + (-3.5 * pixel, -2.0 * pixel));
        path.line_to(center + (0.0, 1.5 * pixel));
        path.line_to(center + (3.5 * pixel, -2.0 * pixel));
        scene.stroke(
            &Stroke::new(1.5 * pixel),
            self.transform,
            self.accent_color(),
            None,
            &path,
            AntiAliasing::Enabled,
        );
    }

    // https://html.spec.whatwg.org/multipage/rendering.html#the-input-element-as-a-range-control
    fn draw_range(&self, scene: &mut impl PaintScene, position: f64) {
        let content_box = self.frame.content_box();
        // One CSS pixel, in the coordinates of the frame.
        let pixel = self.scale * f64::from(self.style.effective_zoom.value());
        let vertical = self.style.writing_mode.is_vertical();
        let (length, cross) = if vertical {
            (content_box.height(), content_box.width())
        } else {
            (content_box.width(), content_box.height())
        };
        let thumb = (16.0 * pixel).min(cross).min(length);
        if thumb <= 0.0 {
            return;
        }
        // The thumb's center travels the track, half a thumb in from each end.
        let reversed = self.style.clone_direction() == Direction::Rtl;
        let fraction = if reversed { 1.0 - position } else { position };
        let along = thumb / 2.0 + fraction * (length - thumb);
        let middle = cross / 2.0;
        let track = (4.0 * pixel).min(cross);
        let point = |along: f64, across: f64| {
            if vertical {
                Point::new(content_box.x0 + across, content_box.y0 + along)
            } else {
                Point::new(content_box.x0 + along, content_box.y0 + across)
            }
        };
        let segment = |from: f64, to: f64| {
            Rect::from_points(
                point(from, middle - track / 2.0),
                point(to, middle + track / 2.0),
            )
            .to_rounded_rect(track / 2.0)
        };
        let filled_from = if reversed { length } else { 0.0 };

        let color = self.accent_color();
        for (shape, color) in [
            (segment(0.0, length), Color::from_rgba8(209, 209, 209, 255)),
            (segment(filled_from, along), color),
        ] {
            scene.fill(
                Fill::NonZero,
                self.transform,
                color,
                None,
                &shape,
                AntiAliasing::Enabled,
            );
        }
        scene.fill(
            Fill::NonZero,
            self.transform,
            color,
            None,
            &Circle::new(point(along, middle), thumb / 2.0),
            AntiAliasing::Enabled,
        );
    }

    // TODO this should be coming from css accent-color, which stylo only has for Gecko
    fn accent_color(&self) -> Color {
        if self.node.attr(local_name!("disabled")).is_some() {
            Color::from_rgba8(209, 209, 209, 255)
        } else {
            self.style.clone_color().as_srgb_color()
        }
    }
}

fn draw_checkbox(
    scene: &mut impl PaintScene,
    checked: bool,
    side: f64,
    transform: Affine,
    accent_color: Color,
    scale: f64,
) {
    let frame = Rect::new(0.0, 0.0, side, side).to_rounded_rect(scale * 2.0);
    if checked {
        scene.fill(
            Fill::NonZero,
            transform,
            accent_color,
            None,
            &frame,
            AntiAliasing::Enabled,
        );
        //Tick code derived from masonry
        let mut path = BezPath::new();
        path.move_to((3.0, 8.5));
        path.line_to((6.5, 12.0));
        path.line_to((13.0, 4.0));

        path.apply_affine(Affine::scale(scale));

        let style = Stroke {
            width: 2.0 * scale,
            join: Join::Round,
            miter_limit: 10.0,
            start_cap: Cap::Round,
            end_cap: Cap::Round,
            dash_pattern: Default::default(),
            dash_offset: 0.0,
        };

        scene.stroke(
            &style,
            transform,
            Color::WHITE,
            None,
            &path,
            AntiAliasing::Enabled,
        );
    } else {
        // The one pixel outline stays inside the box.
        let outline = Rect::new(0.5, 0.5, side - 0.5, side - 0.5).to_rounded_rect(scale * 2.0);
        scene.fill(
            Fill::NonZero,
            transform,
            Color::WHITE,
            None,
            &outline,
            AntiAliasing::Enabled,
        );
        scene.stroke(
            &Stroke::default(),
            transform,
            accent_color,
            None,
            &outline,
            AntiAliasing::Enabled,
        );
    }
}

fn draw_radio_button(
    scene: &mut impl PaintScene,
    checked: bool,
    center: Point,
    transform: Affine,
    accent_color: Color,
    scale: f64,
) {
    let outer_ring = Circle::new(center, 8.0 * scale);
    let gap = Circle::new(center, 6.5 * scale);
    let inner_circle = Circle::new(center, 4.0 * scale);
    if checked {
        scene.fill(
            Fill::NonZero,
            transform,
            accent_color,
            None,
            &outer_ring,
            AntiAliasing::Enabled,
        );
        scene.fill(
            Fill::NonZero,
            transform,
            Color::WHITE,
            None,
            &gap,
            AntiAliasing::Enabled,
        );
        scene.fill(
            Fill::NonZero,
            transform,
            accent_color,
            None,
            &inner_circle,
            AntiAliasing::Enabled,
        );
    } else {
        const GRAY: Color = color::palette::css::GRAY;
        scene.fill(
            Fill::NonZero,
            transform,
            GRAY,
            None,
            &outer_ring,
            AntiAliasing::Enabled,
        );
        scene.fill(
            Fill::NonZero,
            transform,
            Color::WHITE,
            None,
            &gap,
            AntiAliasing::Enabled,
        );
    }
}
