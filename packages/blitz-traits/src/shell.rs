//! Abstraction over windowing / operating system ("shell") functionality

use cursor_icon::CursorIcon;

/// Type representing an error performing a clipboard operation
// TODO: fill out with meaningful errors
pub struct ClipboardError;

/// Abstraction over windowing / operating system ("shell") functionality that allows a Blitz document
/// to access that functionality without depending on a specific shell environment.
pub trait ShellProvider: Send + Sync + 'static {
    fn request_redraw(&self) {}
    fn set_cursor(&self, icon: Option<CursorIcon>) {
        let _ = icon;
    }
    fn set_window_title(&self, title: String) {
        let _ = title;
    }
    fn set_ime_enabled(&self, is_enabled: bool) {
        let _ = is_enabled;
    }
    fn set_ime_cursor_area(&self, x: f32, y: f32, width: f32, height: f32) {
        let _ = x;
        let _ = y;
        let _ = width;
        let _ = height;
    }
    /// Request clipboard text, delivered asynchronously to the document as a `UiEvent`.
    /// The text is applied to whichever text input is focused when it arrives.
    fn request_clipboard_text(&self) -> Result<(), ClipboardError> {
        Err(ClipboardError)
    }
    fn set_clipboard_text(&self, text: String) -> Result<(), ClipboardError> {
        let _ = text;
        Err(ClipboardError)
    }
    fn open_file_dialog(
        &self,
        multiple: bool,
        filter: Option<FileDialogFilter>,
    ) -> Vec<std::path::PathBuf> {
        let _ = multiple;
        let _ = filter;
        vec![]
    }

    // Window chrome controls, for documents that draw their own titlebar
    // (e.g. a frameless window with an HTML titlebar).
    fn request_window_close(&self) {}
    fn set_window_minimized(&self, minimized: bool) {
        let _ = minimized;
    }
    fn set_window_maximized(&self, maximized: bool) {
        let _ = maximized;
    }
    fn is_window_maximized(&self) -> bool {
        false
    }
    fn set_window_decorations(&self, decorations: bool) {
        let _ = decorations;
    }
    /// Begin an interactive user-driven move of the window (call from a
    /// mousedown handler on a drag region)
    fn drag_window(&self) {}

    /// Open developer tools inspecting the document with the given id
    fn open_devtools(&self, doc_id: usize) {
        let _ = doc_id;
    }
}

pub struct DummyShellProvider;
impl ShellProvider for DummyShellProvider {}

/// The system color scheme (light and dark mode)
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub enum ColorScheme {
    #[default]
    Light,
    Dark,
}

/// User preference for `prefers-reduced-motion`.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReducedMotionPreference {
    #[default]
    NoPreference,
    Reduce,
}

/// User preference for `prefers-contrast`.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContrastPreference {
    #[default]
    NoPreference,
    More,
    Less,
    Custom,
}

/// User preference for `prefers-reduced-transparency`.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReducedTransparencyPreference {
    #[default]
    NoPreference,
    Reduce,
}

/// The accuracy of the pointing device that `pointer` and `any-pointer` report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerAccuracy {
    None,
    Coarse,
    Fine,
}

/// Overrides for one pointer/hover feature pair. `None` keeps the platform default.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerOverrides {
    pub accuracy: Option<PointerAccuracy>,
    pub can_hover: Option<bool>,
}

/// Media-feature preferences supplied by the host or emulation layer.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaOverrides {
    pub prefers_contrast: ContrastPreference,
    pub prefers_reduced_motion: ReducedMotionPreference,
    pub prefers_reduced_transparency: ReducedTransparencyPreference,
    /// `pointer` and `hover`
    pub primary_pointer: PointerOverrides,
    /// `any-pointer` and `any-hover`
    pub all_pointers: PointerOverrides,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Viewport {
    pub color_scheme: ColorScheme,
    pub media_overrides: MediaOverrides,
    pub window_size: (u32, u32),
    /// The CSS-pixel size when the host keeps it independently of the rounded
    /// device-pixel size. Browsers emulate a CSS viewport and rasterize it at
    /// the device scale factor, so `window_size / scale` can drift when either
    /// factor is fractional.
    pub layout_size: Option<(f32, f32)>,
    pub hidpi_scale: f32,
    pub zoom: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            window_size: (0, 0),
            layout_size: None,
            hidpi_scale: 1.0,
            zoom: 1.0,
            color_scheme: ColorScheme::Light,
            media_overrides: MediaOverrides::default(),
        }
    }
}

impl Viewport {
    pub fn new(
        physical_width: u32,
        physical_height: u32,
        scale_factor: f32,
        color_scheme: ColorScheme,
    ) -> Self {
        Self {
            window_size: (physical_width, physical_height),
            layout_size: None,
            hidpi_scale: scale_factor,
            zoom: 1.0,
            color_scheme,
            media_overrides: MediaOverrides::default(),
        }
    }

    /// Sets the CSS-pixel viewport size independently of `window_size`.
    #[must_use]
    pub fn with_layout_size(mut self, width: f32, height: f32) -> Self {
        self.layout_size = Some((width, height));
        self
    }

    /// Sets the media-feature preferences used for `@media` and `matchMedia`.
    #[must_use]
    pub fn with_media_overrides(mut self, media_overrides: MediaOverrides) -> Self {
        self.media_overrides = media_overrides;
        self
    }

    /// Total scaling, computed as `hidpi_scale_factor * zoom`
    pub fn scale(&self) -> f32 {
        self.hidpi_scale * self.zoom
    }
    /// Same as [`scale`](Self::scale) but `f64` instead of `f32`
    pub fn scale_f64(&self) -> f64 {
        self.scale() as f64
    }

    /// The viewport size in CSS pixels.
    pub fn logical_size(&self) -> (f32, f32) {
        if let Some(size) = self.layout_size {
            return size;
        }
        let scale = self.scale();
        (
            self.window_size.0 as f32 / scale,
            self.window_size.1 as f32 / scale,
        )
    }

    /// Set hidpi scale factor
    pub fn set_hidpi_scale(&mut self, scale: f32) {
        self.hidpi_scale = scale;
    }

    /// Get document zoom level
    pub fn zoom(&self) -> f32 {
        self.zoom
    }

    /// Set document zoom level (`1.0` is unzoomed)
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom;
    }

    pub fn zoom_by(&mut self, zoom: f32) {
        self.zoom += zoom;
    }

    pub fn zoom_mut(&mut self) -> &mut f32 {
        &mut self.zoom
    }
}

/// Filter provided by the dom for an file picker
pub struct FileDialogFilter {
    pub name: String,
    pub extensions: Vec<String>,
}
