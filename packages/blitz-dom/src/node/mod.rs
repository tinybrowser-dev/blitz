#![allow(clippy::module_inception)]

mod attributes;
#[cfg(feature = "custom-widget")]
mod custom_widget;
mod element;
mod node;
pub(crate) mod scrollbar;
mod serialize;
mod stylo_data;
#[cfg(feature = "svg")]
mod svg;
mod text;

pub(crate) use crate::text::parley::{
    EmptyInline, InlineLayoutBox, InlineLayoutBoxKind, RelativeInline,
};
pub use crate::text::parley::{INLINE_BOX_CHAR, TextBrush, TextLayout, TextOffsetMap};
pub use attributes::{Attribute, Attributes};
#[cfg(feature = "custom-widget")]
pub use custom_widget::{
    ComputedStyles, CustomWidgetData, CustomWidgetStatus, ProxyRenderContext, Widget,
};
pub(crate) use element::parse_classes;
pub use element::{
    CanvasData, CustomElementRegistry, CustomElementState, Dirtiness, DocumentData, ElementData,
    FormControlState, ImageData, ImageResourceData, LayoutData, ListItemLayout,
    ListItemLayoutPosition, Marker, RasterImageData, SpecialElementData, SpecialElementType,
    Status,
};
pub use node::*;
pub use parley_web::Affinity;
pub use scrollbar::{ScrollbarColor, ScrollbarRef, ScrollbarWidth};
pub use stylo_data::ComputedStyleRef;
#[cfg(feature = "svg")]
pub use svg::{SvgError, SvgImageData, SvgIntrinsicDimensions};
pub use text::{GeneratedTextInputEvent, TextInputData};
