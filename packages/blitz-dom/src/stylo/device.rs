//! Management of the Stylo [`Device`]: constructing it from shell state and
//! coalescing changes to it (viewport resizes, zoom, color-scheme and media
//! type changes) so that the stylist device is updated at most once per
//! [`resolve`](crate::BaseDocument::resolve_frame), no matter how many changes
//! occurred since the last resolve.

use std::hash::BuildHasher;
use std::sync::{Arc, Mutex};

use bitflags::bitflags;
use blitz_traits::shell::{
    ColorScheme, ContrastPreference, PointerAccuracy, PointerOverrides, ReducedMotionPreference,
    ReducedTransparencyPreference, Viewport,
};
use parley::FontContext;
use selectors::matching::QuirksMode;
use style::device::Device;
use style::device::servo::MediaData;
use style::media_queries::MediaType;
use style::properties::ComputedValues;
use style::properties::style_structs::Font;
use style::queries::values::{
    PrefersColorScheme, PrefersContrast, PrefersReducedMotion, PrefersReducedTransparency,
};
use style::servo::media_features::PointerCapabilities;

use crate::text::parley::document::BlitzFontMetricsProvider;

bitflags! {
    /// The set of changes to the [`Device`] that have accumulated since the
    /// stylist device was last rebuilt. Only the *latest* values matter (they
    /// live on [`BaseDocument`](crate::BaseDocument)); these flags record
    /// which kinds of change occurred so that the flush can do the right
    /// amount of invalidation work.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub(crate) struct DeviceChanges: u8 {
        /// The CSS pixel viewport size changed (window resize, zoom, or hidpi
        /// scale change).
        const VIEWPORT_SIZE = 0b0000_0001;
        /// The total scale factor (hidpi scale * zoom) changed. Requires
        /// invalidating cached inline layouts (text is shaped at a specific
        /// scale), recomputing every node's transform and scrollable overflow
        /// (kept in device pixels) and a redraw.
        const SCALE = 0b0000_0010;
        /// The preferred color scheme changed.
        const COLOR_SCHEME = 0b0000_0100;
        /// The media type (e.g. screen/print) changed.
        const MEDIA_TYPE = 0b0000_1000;
        /// One or more media-feature overrides changed.
        const MEDIA_FEATURES = 0b0001_0000;
    }
}

impl DeviceChanges {
    /// Compute the [`DeviceChanges`] implied by moving from viewport `old` to
    /// viewport `new`.
    pub(crate) fn from_viewports(old: &Viewport, new: &Viewport) -> Self {
        let mut changes = Self::empty();
        if old.logical_size() != new.logical_size() {
            changes |= Self::VIEWPORT_SIZE;
        }
        if old.scale_f64() != new.scale_f64() {
            changes |= Self::SCALE;
        }
        if old.color_scheme != new.color_scheme {
            changes |= Self::COLOR_SCHEME;
        }
        if old.media_overrides != new.media_overrides {
            changes |= Self::MEDIA_FEATURES;
        }
        changes
    }
}

pub(crate) fn make_device(
    viewport: &Viewport,
    media_type: MediaType,
    font_ctx: Arc<Mutex<FontContext>>,
) -> Device {
    Device::new(
        ComputedValues::initial_values_with_font_override(Font::initial_values()),
        Box::new(BlitzFontMetricsProvider { font_ctx }),
        "Submit Query".into(),
        document_random_hasher_key(),
        make_media_data(viewport, media_type),
    )
}

/// A random per-document key for hashing the inputs of CSS `random()` functions, so that
/// their values differ between documents.
fn document_random_hasher_key() -> (u64, u64) {
    let state = std::collections::hash_map::RandomState::new();
    (state.hash_one(0u8), state.hash_one(1u8))
}

/// <https://drafts.csswg.org/mediaqueries-5/#pointer>
fn pointer_capabilities(overrides: PointerOverrides) -> PointerCapabilities {
    let mut capabilities = PointerCapabilities::default();
    if let Some(accuracy) = overrides.accuracy {
        capabilities.remove(PointerCapabilities::COARSE | PointerCapabilities::FINE);
        capabilities.insert(match accuracy {
            PointerAccuracy::None => PointerCapabilities::empty(),
            PointerAccuracy::Coarse => PointerCapabilities::COARSE,
            PointerAccuracy::Fine => PointerCapabilities::FINE,
        });
    }
    if let Some(can_hover) = overrides.can_hover {
        capabilities.set(PointerCapabilities::HOVER, can_hover);
    }
    capabilities
}

/// The [`MediaData`] (the media-query-visible state of the [`Device`]) for the given viewport
/// and media type.
pub(crate) fn make_media_data(viewport: &Viewport, media_type: MediaType) -> MediaData {
    let (width, height) = viewport.logical_size();
    let viewport_size = euclid::Size2D::new(width, height);
    let device_pixel_ratio = euclid::Scale::new(viewport.scale());
    MediaData {
        media_type,
        viewport_size,
        device_size: viewport_size * device_pixel_ratio,
        device_pixel_ratio,
        quirks_mode: QuirksMode::NoQuirks,
        prefers_color_scheme: match viewport.color_scheme {
            ColorScheme::Light => PrefersColorScheme::Light,
            ColorScheme::Dark => PrefersColorScheme::Dark,
        },
        prefers_contrast: match viewport.media_overrides.prefers_contrast {
            ContrastPreference::NoPreference => PrefersContrast::NoPreference,
            ContrastPreference::More => PrefersContrast::More,
            ContrastPreference::Less => PrefersContrast::Less,
            ContrastPreference::Custom => PrefersContrast::Custom,
        },
        prefers_reduced_motion: match viewport.media_overrides.prefers_reduced_motion {
            ReducedMotionPreference::NoPreference => PrefersReducedMotion::NoPreference,
            ReducedMotionPreference::Reduce => PrefersReducedMotion::Reduce,
        },
        prefers_reduced_transparency: match viewport.media_overrides.prefers_reduced_transparency {
            ReducedTransparencyPreference::NoPreference => PrefersReducedTransparency::NoPreference,
            ReducedTransparencyPreference::Reduce => PrefersReducedTransparency::Reduce,
        },
        primary_pointer_capabilities: pointer_capabilities(
            viewport.media_overrides.primary_pointer,
        ),
        all_pointer_capabilities: pointer_capabilities(viewport.media_overrides.all_pointers),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blitz_traits::shell::MediaOverrides;

    #[test]
    fn media_overrides_drive_device_changes_and_media_data() {
        let base = Viewport::new(800, 600, 1.0, ColorScheme::Light);
        let overrides = MediaOverrides {
            prefers_contrast: ContrastPreference::More,
            prefers_reduced_motion: ReducedMotionPreference::Reduce,
            prefers_reduced_transparency: ReducedTransparencyPreference::Reduce,
            primary_pointer: PointerOverrides {
                accuracy: Some(PointerAccuracy::Coarse),
                can_hover: Some(false),
            },
            all_pointers: PointerOverrides {
                accuracy: Some(PointerAccuracy::Fine),
                can_hover: None,
            },
        };
        let next = base.clone().with_media_overrides(overrides);

        let changes = DeviceChanges::from_viewports(&base, &next);
        assert!(changes.contains(DeviceChanges::MEDIA_FEATURES));
        assert!(!changes.contains(DeviceChanges::VIEWPORT_SIZE));
        assert!(!changes.contains(DeviceChanges::COLOR_SCHEME));

        let data = make_media_data(&next, MediaType::screen());
        assert_eq!(data.prefers_contrast, PrefersContrast::More);
        assert_eq!(data.prefers_reduced_motion, PrefersReducedMotion::Reduce);
        assert_eq!(
            data.prefers_reduced_transparency,
            PrefersReducedTransparency::Reduce
        );
        assert_eq!(
            data.primary_pointer_capabilities,
            PointerCapabilities::COARSE
        );
        assert!(
            data.all_pointer_capabilities
                .contains(PointerCapabilities::FINE)
        );
        assert!(
            !data
                .all_pointer_capabilities
                .contains(PointerCapabilities::COARSE)
        );
    }
}
