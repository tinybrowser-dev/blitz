use blitz_traits::node_id::NodeId;
use selectors::context::QuirksMode;
use std::sync::atomic::Ordering as Ao;
use std::{
    collections::HashSet,
    io::Cursor,
    sync::{Arc, Mutex, atomic::AtomicUsize, mpsc::Sender},
};
use style::{
    font_face::{FontFaceRule, FontFaceSourceFormat, FontFaceSourceFormatKeyword, Source},
    media_queries::MediaList,
    servo_arc::Arc as ServoArc,
    shared_lock::SharedRwLock,
    shared_lock::{Locked, SharedRwLockReadGuard},
    stylesheets::{
        DocumentStyleSheet, ImportRule, Origin, Stylesheet,
        StylesheetLoader as ServoStylesheetLoader,
        import_rule::{ImportLayer, ImportSheet, ImportSupportsCondition},
    },
    values::{CssUrl, SourceLocation},
};

use blitz_traits::net::{AbortSignal, Bytes, NetHandler, NetProvider, Request, RequestKind};
use blitz_traits::shell::ShellProvider;

use parley::FontContext;
use url::Url;

use crate::text::FaceDescriptors;
pub use crate::text::FontFaceOverrides;
use crate::{document::DocumentEvent, util::ImageType};

/// Upper bound on one decoded image.
/// Chromium scales an image to its painted size before decoding; Blitz decodes
/// at the intrinsic size and keeps every pixel, so an untrusted response can
/// otherwise reserve hundreds of megabytes. 128 MiB still admits a
/// 24-megapixel photo (96 MiB of RGBA) and refuses only the extremes
/// (<https://html.spec.whatwg.org/multipage/images.html#img-decoding-process>).
const MAX_DECODED_IMAGE_BYTES: u64 = 128 * 1024 * 1024;

pub(crate) fn stamped_request(url: Url, signal: Option<&AbortSignal>) -> Request {
    let mut req = Request::get(url);
    if let Some(sig) = signal {
        req = req.signal(sig.clone());
    }
    req
}

/// One `@font-face` rule the document owns.
///
/// The rule stays here after its source list starts: font matching needs every
/// face of a family to know which one a computed `(font-style, font-weight,
/// font-width)` selects, so a started or failed rule remains a candidate for
/// later text
/// (<https://drafts.csswg.org/css-fonts-4/#font-matching-algorithm>).
#[derive(Clone)]
pub(crate) struct FontFaceRecord {
    /// The rule, its source index, and the CSSOM address it reports at.
    pub(crate) key: FontFaceLoadKey,
    /// The owner node whose response carries its CORS/referrer state.
    pub(crate) node_id: Option<NodeId>,
    /// The `font-family` descriptor, lowercased for case-insensitive matching
    /// against computed `font-family` values
    /// (<https://drafts.csswg.org/css-fonts-4/#font-family-desc>).
    pub(crate) family: String,
    /// The `unicode-range` descriptor. `None` means the initial range, which
    /// covers every codepoint.
    pub(crate) unicode_range: Option<Vec<cssparser::UnicodeRange>>,
    /// The descriptors font matching compares.
    pub(crate) descriptors: crate::font_face_match::FaceDescriptors,
    /// Whether the rule's source list started loading. A deferred face starts
    /// once, when a rendered run first selects it
    /// (<https://drafts.csswg.org/css-fonts-4/#font-face-rule-processing>).
    pub(crate) started: bool,
    /// The source list settled as an error. The rule is then not a face of the
    /// family for matching
    /// (<https://drafts.csswg.org/css-fonts-4/#font-face-rule-processing>).
    pub(crate) failed: bool,
}

impl FontFaceRecord {
    /// Whether `codepoints` contains a character the rule's `unicode-range`
    /// covers (<https://drafts.csswg.org/css-fonts-4/#unicode-range-desc>).
    pub(crate) fn covers_any(&self, codepoints: &HashSet<char>) -> bool {
        let Some(ranges) = &self.unicode_range else {
            return true;
        };
        codepoints.iter().any(|codepoint| {
            let codepoint = *codepoint as u32;
            ranges
                .iter()
                .any(|range| codepoint >= range.start && codepoint <= range.end)
        })
    }
}

pub(crate) fn stylesheet_request(mut request: Request) -> Request {
    // Fetch's default Accept value for a request with the "style" destination.
    request
        .headers
        .insert("accept", "text/css,*/*;q=0.1".parse().unwrap());
    request
}

#[derive(Clone, Debug)]
pub enum Resource {
    Image(ImageType, u32, u32, Arc<Vec<u8>>),
    #[cfg(feature = "svg")]
    Svg(ImageType, crate::node::SvgImageData),
    Css(DocumentStyleSheet),
    /// Stylesheet loaded for an `@import` rule, to be attached to the rule on the document thread
    ImportedCss(ServoArc<Locked<ImportRule>>, ServoArc<Stylesheet>),
    Font(Bytes, FontFaceOverrides),
    /// HTML fetched for an `<iframe>` element's `src`
    DocumentSrc(String),
    None,
}

pub(crate) struct ResourceHandler<T: Send + Sync + 'static> {
    doc_id: usize,
    request_id: usize,
    request_url: Url,
    node_id: Option<NodeId>,
    tx: Sender<DocumentEvent>,
    shell_provider: Arc<dyn ShellProvider>,
    data: T,
}

impl<T: Send + Sync + 'static> ResourceHandler<T> {
    pub(crate) fn new(
        tx: Sender<DocumentEvent>,
        doc_id: usize,
        node_id: Option<NodeId>,
        request_url: Url,
        shell_provider: Arc<dyn ShellProvider>,
        data: T,
    ) -> Self {
        static REQUEST_ID_COUNTER: AtomicUsize = AtomicUsize::new(0);
        Self {
            request_id: REQUEST_ID_COUNTER.fetch_add(1, Ao::Relaxed),
            doc_id,
            request_url,
            node_id,
            tx,
            shell_provider,
            data,
        }
    }

    pub(crate) fn boxed(
        tx: Sender<DocumentEvent>,
        doc_id: usize,
        node_id: Option<NodeId>,
        request_url: Url,
        shell_provider: Arc<dyn ShellProvider>,
        data: T,
    ) -> Box<dyn NetHandler>
    where
        ResourceHandler<T>: NetHandler,
    {
        Box::new(Self::new(
            tx,
            doc_id,
            node_id,
            request_url,
            shell_provider,
            data,
        )) as _
    }

    pub(crate) fn request_id(&self) -> usize {
        self.request_id
    }

    /// Hands one resource result to the document. `resolved_url` is the URL
    /// the bytes came from, which a redirect can change; an image instead
    /// names the key it was filed under, because the key also carries the
    /// element's CORS state
    /// (<https://html.spec.whatwg.org/multipage/urls-and-fetching.html#cors-settings-attributes>).
    /// `origin_clean` is the response taint an image request settles with;
    /// other resources carry `false` and ignore it. `font_face` names the
    /// `@font-face` rule and source a font response settled, so the document
    /// can advance the rule's source list on failure
    /// (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
    fn respond(
        &self,
        resolved_url: Option<String>,
        image_key: Option<crate::document::ImageKey>,
        origin_clean: bool,
        font_face: Option<crate::net::FontFaceLoadKey>,
        result: Result<Resource, String>,
    ) {
        self.send(ResourceLoadResponse {
            request_id: self.request_id,
            node_id: self.node_id,
            request_url: self.request_url.to_string(),
            resolved_url,
            image_key,
            object_generation: None,
            origin_clean,
            font_face,
            result,
        });
    }

    fn send(&self, response: ResourceLoadResponse) {
        let _ = self.tx.send(DocumentEvent::ResourceLoad(response));
        self.shell_provider.request_redraw();
    }
}

#[allow(unused)]
pub struct ResourceLoadResponse {
    pub request_id: usize,
    pub node_id: Option<NodeId>,
    pub request_url: String,
    pub resolved_url: Option<String>,
    /// The `(url, crossorigin)` key an image request was filed under.
    pub image_key: Option<crate::document::ImageKey>,
    /// The `<object>` request this response settles, for the node `node_id`.
    pub object_generation: Option<u64>,
    /// Whether the response is origin-clean, so an image request that settles
    /// with it carries the taint into canvas
    /// (<https://html.spec.whatwg.org/multipage/canvas.html#the-image-argument>).
    pub origin_clean: bool,
    /// The `@font-face` rule and source index a font response belongs to.
    pub font_face: Option<crate::net::FontFaceLoadKey>,
    pub result: Result<Resource, String>,
}

pub struct StylesheetHandler {
    pub guard: SharedRwLock,
    pub net_provider: Arc<dyn NetProvider>,
    pub abort_signal: Option<AbortSignal>,
}

impl NetHandler for ResourceHandler<StylesheetHandler> {
    fn error(self: Box<Self>, url: String, error: String) {
        self.respond(Some(url), None, false, None, Err(error));
    }

    fn bytes(self: Box<Self>, resolved_url: String, bytes: Bytes) {
        let sheet = Stylesheet::from_bytes(
            &bytes,
            self.request_url.clone().into(),
            None,
            None,
            Origin::Author,
            ServoArc::new(self.data.guard.wrap(MediaList::empty())),
            self.data.guard.clone(),
            Some(&StylesheetLoader {
                tx: self.tx.clone(),
                doc_id: self.doc_id,
                net_provider: self.data.net_provider.clone(),
                shell_provider: self.shell_provider.clone(),
                abort_signal: self.data.abort_signal.clone(),
                import_depth: 0,
                sheet_url: Some(self.request_url.clone()),
            }),
            None, // error_reporter
            QuirksMode::NoQuirks,
        );

        self.respond(
            Some(resolved_url),
            None,
            false,
            None,
            Ok(Resource::Css(DocumentStyleSheet(ServoArc::new(sheet)))),
        );
    }
}

/// Maximum depth of nested `@import` rules. Imports nested deeper than this
/// are refused, preventing unbounded recursion (e.g. a stylesheet whose
/// resolved `@import` URL yields another stylesheet importing in turn, with
/// the URL growing geometrically at each level).
const MAX_IMPORT_DEPTH: usize = 16;

#[derive(Clone)]
pub(crate) struct StylesheetLoader {
    pub(crate) tx: Sender<DocumentEvent>,
    pub(crate) doc_id: usize,
    pub(crate) net_provider: Arc<dyn NetProvider>,
    pub(crate) shell_provider: Arc<dyn ShellProvider>,
    pub(crate) abort_signal: Option<AbortSignal>,
    /// Depth of `@import` nesting for the stylesheet this loader is parsing
    /// (0 for a top-level stylesheet)
    pub(crate) import_depth: usize,
    /// Location of the stylesheet this loader is parsing, if it has one. A
    /// nested sheet's request uses it as its referrer
    /// (<https://w3c.github.io/webappsec-referrer-policy/#integration-with-css>).
    pub(crate) sheet_url: Option<Url>,
}
impl ServoStylesheetLoader for StylesheetLoader {
    fn request_stylesheet(
        &self,
        url: CssUrl,
        location: SourceLocation,
        lock: &SharedRwLock,
        media: ServoArc<Locked<MediaList>>,
        supports: Option<ImportSupportsCondition>,
        layer: ImportLayer,
    ) -> ServoArc<Locked<ImportRule>> {
        // A refused import installs nothing: one nested too deep, one whose
        // condition is unsupported, and one whose URL does not resolve. An
        // empty `url()` names no sheet, so resolving it against the base URL
        // and fetching that would request the document itself
        // (<https://drafts.csswg.org/css-values-4/#url-empty>).
        let Some(import_url) = url.url().cloned().filter(|_| {
            self.import_depth < MAX_IMPORT_DEPTH && supports.as_ref().is_none_or(|s| s.enabled)
        }) else {
            return ServoArc::new(lock.wrap(ImportRule {
                url,
                stylesheet: ImportSheet::new_refused(),
                supports,
                layer,
                source_location: location,
            }));
        };

        let import = ImportRule {
            url,
            stylesheet: ImportSheet::new_pending(),
            supports,
            layer,
            source_location: location,
        };

        let import = ServoArc::new(lock.wrap(import));
        self.net_provider.fetch(
            self.doc_id,
            stylesheet_request(
                stamped_request(import_url.as_ref().clone(), self.abort_signal.as_ref())
                    .kind(RequestKind::Stylesheet)
                    .style_sheet(self.sheet_url.clone()),
            ),
            ResourceHandler::boxed(
                self.tx.clone(),
                self.doc_id,
                None, // node_id
                import_url.as_ref().clone(),
                self.shell_provider.clone(),
                NestedStylesheetHandler {
                    loader: StylesheetLoader {
                        import_depth: self.import_depth + 1,
                        ..self.clone()
                    },
                    lock: lock.clone(),
                    media,
                    import_rule: import.clone(),
                },
            ),
        );

        import
    }
}

struct NestedStylesheetHandler {
    loader: StylesheetLoader,
    lock: SharedRwLock,
    media: ServoArc<Locked<MediaList>>,
    import_rule: ServoArc<Locked<ImportRule>>,
}

impl NetHandler for ResourceHandler<NestedStylesheetHandler> {
    fn bytes(self: Box<Self>, resolved_url: String, bytes: Bytes) {
        let loader = StylesheetLoader {
            // The sheet being parsed is the one this URL names: any `@import`
            // inside it uses this URL as its referrer, not the importing
            // sheet's
            // (<https://w3c.github.io/webappsec-referrer-policy/#integration-with-css>).
            sheet_url: Some(self.request_url.clone()),
            ..self.data.loader.clone()
        };
        let sheet = ServoArc::new(Stylesheet::from_bytes(
            &bytes,
            self.request_url.clone().into(),
            None,
            None,
            Origin::Author,
            self.data.media.clone(),
            self.data.lock.clone(),
            Some(&loader),
            None, // error_reporter
            QuirksMode::NoQuirks,
        ));

        // The fonts the sheet names are fetched when the document installs
        // it, so the rule's source list is owned where the load outcomes are
        // processed (<https://drafts.csswg.org/css-fonts-4/#font-face-rule-processing>).

        let import_rule = self.data.import_rule.clone();
        self.respond(
            Some(resolved_url),
            None,
            false,
            None,
            Ok(Resource::ImportedCss(import_rule, sheet)),
        )
    }
}

/// One in-flight `@font-face` fetch: the rule the source list came from, the
/// index of the source being fetched, and the parse hints that source gave.
/// The document thread uses the rule to advance the source list when this
/// source fails, and the CSSOM address to report the outcome where script can
/// find the rule
/// (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
#[derive(Clone)]
pub struct FontFaceLoadKey {
    pub id: crate::font_face_events::FontFaceId,
    pub rule: ServoArc<Locked<FontFaceRule>>,
    /// The URL the fetch was made from, so the next source's request carries
    /// the same referrer the first one did
    /// (<https://w3c.github.io/webappsec-referrer-policy/#integration-with-css>).
    pub sheet_url: Option<Url>,
    pub source_index: usize,
    pub cssom_sheet: u64,
}

struct FontFaceHandler {
    key: FontFaceLoadKey,
    format: FontFaceSourceFormatKeyword,
    overrides: FontFaceOverrides,
}
impl NetHandler for ResourceHandler<FontFaceHandler> {
    fn bytes(mut self: Box<Self>, resolved_url: String, bytes: Bytes) {
        let result = self.data.parse(bytes);
        self.respond(
            Some(resolved_url),
            None,
            false,
            Some(self.data.key.clone()),
            result,
        )
    }
    fn error(self: Box<Self>, url: String, error: String) {
        self.respond(
            Some(url),
            None,
            false,
            Some(self.data.key.clone()),
            Err(error),
        )
    }
}
impl FontFaceHandler {
    fn parse(&mut self, bytes: Bytes) -> Result<Resource, String> {
        if self.format == FontFaceSourceFormatKeyword::None && bytes.len() >= 4 {
            self.format = match &bytes.as_ref()[0..4] {
                // WOFF (v1) files begin with 0x774F4646 ('wOFF' in ascii)
                // See: <https://w3c.github.io/woff/woff1/spec/Overview.html#WOFFHeader>
                #[cfg(feature = "woff")]
                b"wOFF" => FontFaceSourceFormatKeyword::Woff,
                // WOFF2 files begin with 0x774F4632 ('wOF2' in ascii)
                // See: <https://w3c.github.io/woff/woff2/#woff20Header>
                #[cfg(feature = "woff")]
                b"wOF2" => FontFaceSourceFormatKeyword::Woff2,
                // Opentype fonts with CFF data begin with 0x4F54544F ('OTTO' in ascii)
                // See: <https://learn.microsoft.com/en-us/typography/opentype/spec/otff#organization-of-an-opentype-font>
                b"OTTO" => FontFaceSourceFormatKeyword::Opentype,
                // Opentype fonts truetype outlines begin with 0x00010000
                // See: <https://learn.microsoft.com/en-us/typography/opentype/spec/otff#organization-of-an-opentype-font>
                &[0x00, 0x01, 0x00, 0x00] => FontFaceSourceFormatKeyword::Truetype,
                // Truetype fonts begin with 0x74727565 ('true' in ascii)
                // See: <https://developer.apple.com/fonts/TrueType-Reference-Manual/RM06/Chap6.html#ScalerTypeNote>
                b"true" => FontFaceSourceFormatKeyword::Truetype,
                _ => FontFaceSourceFormatKeyword::None,
            }
        }

        // Satisfy rustc's mutability linting with woff feature both enabled/disabled
        #[cfg(feature = "woff")]
        let mut bytes = bytes;

        match self.format {
            #[cfg(feature = "woff")]
            FontFaceSourceFormatKeyword::Woff => {
                #[cfg(feature = "tracing")]
                tracing::info!("Decompressing woff1 font");

                // Use wuff crate to decompress font
                match wuff::decompress_woff1(&bytes) {
                    Ok(decompressed) => bytes = Bytes::from(decompressed),
                    Err(error) => {
                        // A compressed source whose bytes do not decompress
                        // is a failed source, not a font that keeps its
                        // compressed bytes as data
                        // (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
                        return Err(format!("woff1 decompression failed: {error}"));
                    }
                }
            }
            #[cfg(feature = "woff")]
            FontFaceSourceFormatKeyword::Woff2 => {
                #[cfg(feature = "tracing")]
                tracing::info!("Decompressing woff2 font");

                // Use wuff crate to decompress font
                match wuff::decompress_woff2(&bytes) {
                    Ok(decompressed) => bytes = Bytes::from(decompressed),
                    Err(error) => {
                        return Err(format!("woff2 decompression failed: {error}"));
                    }
                }
            }
            FontFaceSourceFormatKeyword::None => {
                // Bytes that carry no known font magic register no face, so
                // the source failed and the list moves on
                // (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
                return Err("no supported font signature found".to_string());
            }
            _ => {}
        }

        Ok(Resource::Font(bytes, std::mem::take(&mut self.overrides)))
    }
}

/// One `@font-face` source at an index in the rule's list that can start a
/// fetch. A `local()` family is not here: fontique offers no way to make a
/// family the collection already holds become the source of another family
/// name, so a `local()` entry is a failed source and the walk falls through
/// to the next entry (the gap is recorded in the embedder's
/// `docs/upstream.md`; <https://drafts.csswg.org/css-fonts-4/#src-desc>).
pub(crate) enum FontFaceSourceEntry {
    Url(Url, FontFaceSourceFormatKeyword),
}

/// Reads `rule`'s `src` list at `index`, or `None` when that entry cannot
/// name a font: an unsupported format, an unresolvable url, or no entry at
/// that index. The document thread skips `None` entries and moves the index
/// forward (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
pub(crate) fn font_face_source(
    rule: &ServoArc<Locked<FontFaceRule>>,
    guard: &SharedRwLockReadGuard,
    index: usize,
) -> Option<FontFaceSourceEntry> {
    let descriptor = &rule.read_with(guard).descriptors;
    let source = descriptor.src.as_ref()?.0.get(index)?;
    let url_source = match source {
        Source::Local(_) => return None,
        Source::Url(url_source) => url_source,
    };
    // A relative url with no base url to resolve against
    // yields None; skip the source instead of panicking
    let url = url_source.url.url()?;

    let format = match &url_source.format_hint {
        Some(FontFaceSourceFormat::Keyword(keyword)) => *keyword,
        Some(FontFaceSourceFormat::String(string)) => font_format_from_string(string),
        None => font_format_from_extension(url),
    };

    let supported = match format {
        FontFaceSourceFormatKeyword::None
        | FontFaceSourceFormatKeyword::Collection
        | FontFaceSourceFormatKeyword::Opentype
        | FontFaceSourceFormatKeyword::Truetype => true,
        FontFaceSourceFormatKeyword::Woff | FontFaceSourceFormatKeyword::Woff2 => {
            cfg!(feature = "woff")
        }
        FontFaceSourceFormatKeyword::EmbeddedOpentype
        | FontFaceSourceFormatKeyword::Svg
        | FontFaceSourceFormatKeyword::Unknown => false,
    };
    if !supported {
        #[cfg(feature = "tracing")]
        tracing::warn!("Skipping unsupported font of type {:?}", format);
        return None;
    }

    Some(FontFaceSourceEntry::Url(url.as_ref().clone(), format))
}

/// The `@font-face` descriptors parley registers the rule's bytes under.
/// `None` when the rule declares no family to alias the bytes as.
pub(crate) fn font_face_overrides(
    rule: &ServoArc<Locked<FontFaceRule>>,
    guard: &SharedRwLockReadGuard,
) -> Option<FontFaceOverrides> {
    let descriptor = &rule.read_with(guard).descriptors;
    let family = descriptor.font_family.as_ref()?;
    Some(FontFaceOverrides {
        family_name: Some(family.name.to_string()),
        descriptors: FaceDescriptors::from_rule(descriptor),
    })
}

/// Starts the fetch of one `@font-face` source. The response names `key`, so
/// the document thread can advance the rule's source list when it fails
/// (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
#[allow(clippy::too_many_arguments)]
pub(crate) fn fetch_font_face_source(
    key: FontFaceLoadKey,
    url: Url,
    format: FontFaceSourceFormatKeyword,
    overrides: FontFaceOverrides,
    tx: Sender<DocumentEvent>,
    doc_id: usize,
    node_id: Option<NodeId>,
    network_provider: &Arc<dyn NetProvider>,
    shell_provider: &Arc<dyn ShellProvider>,
    abort_signal: Option<&AbortSignal>,
) {
    network_provider.fetch(
        doc_id,
        stamped_request(url.clone(), abort_signal)
            .kind(RequestKind::Font)
            .style_sheet(key.sheet_url.clone()),
        ResourceHandler::boxed(
            tx,
            doc_id,
            node_id,
            url,
            shell_provider.clone(),
            FontFaceHandler {
                key,
                format,
                overrides,
            },
        ),
    );
}

/// Map a `format("...")` string hint to a format. Besides the keywords, this
/// accepts the legacy `-variations` strings and the `ttf`/`otf` extensions.
fn font_format_from_string(format: &str) -> FontFaceSourceFormatKeyword {
    const FORMATS: &[(&str, FontFaceSourceFormatKeyword)] = &[
        ("collection", FontFaceSourceFormatKeyword::Collection),
        (
            "embedded-opentype",
            FontFaceSourceFormatKeyword::EmbeddedOpentype,
        ),
        ("opentype", FontFaceSourceFormatKeyword::Opentype),
        ("opentype-variations", FontFaceSourceFormatKeyword::Opentype),
        ("otf", FontFaceSourceFormatKeyword::Opentype),
        ("svg", FontFaceSourceFormatKeyword::Svg),
        ("truetype", FontFaceSourceFormatKeyword::Truetype),
        ("truetype-variations", FontFaceSourceFormatKeyword::Truetype),
        ("ttf", FontFaceSourceFormatKeyword::Truetype),
        ("woff", FontFaceSourceFormatKeyword::Woff),
        ("woff-variations", FontFaceSourceFormatKeyword::Woff),
        ("woff2", FontFaceSourceFormatKeyword::Woff2),
        ("woff2-variations", FontFaceSourceFormatKeyword::Woff2),
    ];
    FORMATS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(format))
        .map_or(FontFaceSourceFormatKeyword::Unknown, |(_, format)| *format)
}

/// Guess a font's format from the file extension of its url's path. Urls
/// with no known extension, such as `data:` urls, get
/// `FontFaceSourceFormatKeyword::None` and are sniffed from their bytes once
/// fetched.
fn font_format_from_extension(url: &Url) -> FontFaceSourceFormatKeyword {
    const EXTENSIONS: &[(&str, FontFaceSourceFormatKeyword)] = &[
        ("eot", FontFaceSourceFormatKeyword::EmbeddedOpentype),
        ("otf", FontFaceSourceFormatKeyword::Opentype),
        ("svg", FontFaceSourceFormatKeyword::Svg),
        ("ttc", FontFaceSourceFormatKeyword::Collection),
        ("ttf", FontFaceSourceFormatKeyword::Truetype),
        ("woff", FontFaceSourceFormatKeyword::Woff),
        ("woff2", FontFaceSourceFormatKeyword::Woff2),
    ];
    if url.cannot_be_a_base() {
        return FontFaceSourceFormatKeyword::None;
    }
    let file_name = url.path().rsplit('/').next().unwrap_or_default();
    let Some((_, extension)) = file_name.rsplit_once('.') else {
        return FontFaceSourceFormatKeyword::None;
    };
    EXTENSIONS
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(extension))
        .map_or(FontFaceSourceFormatKeyword::None, |(_, format)| *format)
}

/// Handles HTML fetched for an `<iframe>` element's `src`
pub(crate) struct DocumentSrcHandler;

impl NetHandler for ResourceHandler<DocumentSrcHandler> {
    fn bytes(self: Box<Self>, resolved_url: String, bytes: Bytes) {
        let html = String::from_utf8_lossy(&bytes).into_owned();
        self.respond(
            Some(resolved_url),
            None,
            false,
            None,
            Ok(Resource::DocumentSrc(html)),
        );
    }
}

pub struct ImageHandler {
    kind: ImageType,
    target: ImageTarget,
    /// The document's font context, which SVG text uses
    #[cfg_attr(not(feature = "svg"), allow(dead_code))]
    font_ctx: Arc<Mutex<FontContext>>,
}
#[derive(Clone)]
enum ImageTarget {
    /// The key the request was filed under, which `pending_images` is keyed
    /// by. The provider hands back the post-redirect URL, so applying the
    /// decoded image under it would never match the request.
    Shared(crate::document::ImageKey),
    /// An `<object>` request belongs to one node and is not in the list of
    /// available images.
    Object { generation: u64 },
}

impl ImageHandler {
    pub fn new(
        kind: ImageType,
        key: crate::document::ImageKey,
        font_ctx: Arc<Mutex<FontContext>>,
    ) -> Self {
        Self {
            kind,
            target: ImageTarget::Shared(key),
            font_ctx,
        }
    }

    pub(crate) fn for_object(generation: u64, font_ctx: Arc<Mutex<FontContext>>) -> Self {
        Self {
            kind: ImageType::Image,
            target: ImageTarget::Object { generation },
            font_ctx,
        }
    }
}

impl NetHandler for ResourceHandler<ImageHandler> {
    fn error(self: Box<Self>, url: String, error: String) {
        self.respond_image(url, false, Err(error));
    }

    /// A provider that only reports bytes cannot say how the response was
    /// tainted, so the delivery is marked tainted: canvas must not read pixels
    /// from a request whose origin-cleanliness is unknown
    /// (<https://html.spec.whatwg.org/multipage/canvas.html#the-image-argument>).
    /// A provider that knows the taint calls [`NetHandler::response`].
    fn bytes(self: Box<Self>, resolved_url: String, bytes: Bytes) {
        self.response(
            resolved_url,
            bytes,
            blitz_traits::net::ResponseInfo {
                origin_clean: false,
            },
        );
    }

    fn response(
        self: Box<Self>,
        resolved_url: String,
        bytes: Bytes,
        info: blitz_traits::net::ResponseInfo,
    ) {
        let result = self.data.parse(bytes);
        self.respond_image(resolved_url, info.origin_clean, result);
    }
}

impl ResourceHandler<ImageHandler> {
    fn respond_image(
        &self,
        resolved_url: String,
        origin_clean: bool,
        result: Result<Resource, String>,
    ) {
        match &self.data.target {
            ImageTarget::Shared(key) => self.respond(
                Some(resolved_url),
                Some(key.clone()),
                origin_clean,
                None,
                result,
            ),
            ImageTarget::Object { generation } => self.send(ResourceLoadResponse {
                request_id: self.request_id,
                node_id: self.node_id,
                request_url: self.request_url.to_string(),
                resolved_url: Some(resolved_url),
                image_key: None,
                object_generation: Some(*generation),
                origin_clean,
                font_face: None,
                result,
            }),
        }
    }
}

impl ImageHandler {
    fn parse(&self, bytes: Bytes) -> Result<Resource, String> {
        // One decoded image is capped at the canvas bitmap budget, so a
        // response whose declared dimensions would need a larger pixel buffer
        // is refused before the decoder allocates it
        // (<https://html.spec.whatwg.org/multipage/images.html#img-decoding-process>).
        let mut reader = image::ImageReader::new(Cursor::new(&bytes))
            .with_guessed_format()
            .expect("IO errors impossible with Cursor");
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(MAX_DECODED_IMAGE_BYTES);
        reader.limits(limits);
        let image_err = match reader.decode() {
            Ok(image) => {
                let width = image.width();
                let height = image.height();
                let raw_rgba8_data = image.into_rgba8().into_raw();
                return Ok(Resource::Image(
                    self.kind,
                    width,
                    height,
                    Arc::new(raw_rgba8_data),
                ));
            }
            Err(e) => e.to_string(),
        };

        #[cfg(feature = "svg")]
        let svg_err = {
            use crate::util::parse_svg;
            match parse_svg(&bytes, &self.font_ctx, None) {
                Ok(svg) => return Ok(Resource::Svg(self.kind, svg)),
                Err(e) => e.to_string(),
            }
        };
        #[cfg(not(feature = "svg"))]
        let svg_err = "svg feature disabled";

        Err(format!(
            "Could not parse image ({} bytes): image-crate error: {image_err}; svg fallback error: {svg_err}",
            bytes.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use style::stylesheets::{AllowImportRules, CssRule, StylesheetInDocument, UrlExtraData};

    /// The source the walk resolves at `index` for each `@font-face` rule in
    /// `css`, spelled for assertion: a url as its url and format, a
    /// `local()` family as `local(name)`, and an unusable source as `None`.
    fn sources_at(css: &str, index: usize) -> Vec<Option<(String, FontFaceSourceFormatKeyword)>> {
        let lock = SharedRwLock::new();
        let base_url = Url::parse("https://example.com/css/style.css").unwrap();
        let sheet = Stylesheet::from_str(
            css,
            UrlExtraData(ServoArc::new(base_url)),
            Origin::Author,
            ServoArc::new(lock.wrap(MediaList::empty())),
            lock.clone(),
            None,
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::No,
        );
        let guard = lock.read();
        sheet
            .contents(&guard)
            .rules(&guard)
            .iter()
            .filter_map(|rule| match rule {
                CssRule::FontFace(font_face) => Some(font_face.clone()),
                _ => None,
            })
            .map(|rule| match font_face_source(&rule, &guard, index) {
                Some(FontFaceSourceEntry::Url(url, format)) => Some((url.to_string(), format)),
                None => None,
            })
            .collect()
    }

    const GLYPHICONS: &str = "@font-face {
        font-family: 'Glyphicons Halflings';
        src: url('../fonts/glyphicons-halflings-regular.eot');
        src: url('../fonts/glyphicons-halflings-regular.eot?#iefix') format('embedded-opentype'),
            url('../fonts/glyphicons-halflings-regular.woff2') format('woff2'),
            url('../fonts/glyphicons-halflings-regular.woff') format('woff'),
            url('../fonts/glyphicons-halflings-regular.ttf') format('truetype'),
            url('../fonts/glyphicons-halflings-regular.svg#glyphicons_halflingsregular') format('svg');
    }";

    /// Counts the requests it is asked to make, and makes none.
    #[derive(Default)]
    struct CountingNetProvider(AtomicUsize);
    impl NetProvider for CountingNetProvider {
        fn fetch(&self, _doc_id: usize, _request: Request, _handler: Box<dyn NetHandler>) {
            self.0.fetch_add(1, Ao::SeqCst);
        }
    }

    #[test]
    fn linked_and_imported_stylesheets_advertise_css() {
        use crate::{Attribute, BaseDocument, DocumentConfig, qual_name};
        use std::sync::Mutex;

        #[derive(Default)]
        struct RecordingNetProvider(Mutex<Vec<Request>>);

        impl NetProvider for RecordingNetProvider {
            fn fetch(&self, _doc_id: usize, request: Request, _handler: Box<dyn NetHandler>) {
                self.0.lock().unwrap().push(request);
            }
        }

        let net = Arc::new(RecordingNetProvider::default());
        let mut doc = BaseDocument::new(DocumentConfig {
            base_url: Some("https://example.com/".into()),
            net_provider: Some(net.clone()),
            ..Default::default()
        });
        let root = doc.root_node().id;
        {
            let mut mutator = doc.mutate();
            let html = mutator.create_element(qual_name!("html", html), vec![]);
            let link = mutator.create_element(
                qual_name!("link", html),
                vec![
                    Attribute {
                        name: qual_name!("rel"),
                        value: "stylesheet".into(),
                    },
                    Attribute {
                        name: qual_name!("href"),
                        value: "linked.css".into(),
                    },
                ],
            );
            mutator.append_children(root, &[html]);
            mutator.append_children(html, &[link]);
        }
        doc.make_stylesheet(r#"@import "imported.css";"#, Origin::Author);

        let requests = net.0.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, path) in requests.iter().zip(["/linked.css", "/imported.css"]) {
            assert_eq!(request.url.path(), path);
            assert_eq!(
                request
                    .headers
                    .get("accept")
                    .map(|value| value.to_str().unwrap()),
                Some("text/css,*/*;q=0.1"),
            );
        }
    }

    /// Only a changed value is an appropriate time to fetch the sheet again
    /// (<https://html.spec.whatwg.org/multipage/links.html#link-type-stylesheet>).
    #[test]
    fn a_link_refetches_only_when_its_attribute_changes() {
        use crate::{BaseDocument, DocumentConfig, QualName, qual_name};

        let net = Arc::new(CountingNetProvider::default());
        let mut doc = BaseDocument::new(DocumentConfig {
            base_url: Some("https://example.com/".into()),
            net_provider: Some(net.clone()),
            ..Default::default()
        });
        let root = doc.root_node().id;
        let mut mutator = doc.mutate();
        let link = mutator.create_element(qual_name!("link", html), vec![]);
        mutator.append_children(root, &[link]);
        mutator.set_attribute(link, qual_name!("rel"), "stylesheet");
        let mut fetches = |name: QualName, value: &str| {
            mutator.set_attribute(link, name, value);
            net.0.load(Ao::SeqCst)
        };
        assert_eq!(fetches(qual_name!("href"), "a.css"), 1);
        assert_eq!(fetches(qual_name!("href"), "a.css"), 1);
        assert_eq!(fetches(qual_name!("rel"), "stylesheet"), 1);
        assert_eq!(fetches(qual_name!("href"), "b.css"), 2);
    }

    #[test]
    fn import_with_unparsable_url_is_refused() {
        // `http://[::1` does not parse, so the rule has no resolved URL.
        let net = Arc::new(CountingNetProvider::default());
        let (tx, _rx) = std::sync::mpsc::channel();
        let loader = StylesheetLoader {
            tx,
            doc_id: 0,
            net_provider: net.clone(),
            shell_provider: Arc::new(blitz_traits::shell::DummyShellProvider),
            abort_signal: None,
            import_depth: 0,
            sheet_url: None,
        };
        let lock = SharedRwLock::new();
        let base_url = Url::parse("https://example.com/style.css").unwrap();
        Stylesheet::from_str(
            r#"@import url("http://[::1"); @import "ok.css";"#,
            UrlExtraData(ServoArc::new(base_url)),
            Origin::Author,
            ServoArc::new(lock.wrap(MediaList::empty())),
            lock.clone(),
            Some(&loader),
            None,
            QuirksMode::NoQuirks,
            AllowImportRules::Yes,
        );
        assert_eq!(
            net.0.load(Ao::SeqCst),
            1,
            "only the valid import is fetched"
        );
    }

    #[test]
    fn bootstrap_glyphicons_skip_eot_source() {
        // The second `src` declaration wins; its first entry names an
        // embedded-opentype url, which cannot start a fetch. The walk moves
        // to the first source that can
        // (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
        assert_eq!(
            sources_at(GLYPHICONS, 0),
            [None],
            "the eot?#iefix source is unsupported"
        );
        if cfg!(feature = "woff") {
            assert_eq!(
                sources_at(GLYPHICONS, 1),
                [Some((
                    "https://example.com/fonts/glyphicons-halflings-regular.woff2".to_string(),
                    FontFaceSourceFormatKeyword::Woff2,
                ))]
            );
        } else {
            assert_eq!(sources_at(GLYPHICONS, 1), [None], "woff2 needs the feature");
            assert_eq!(sources_at(GLYPHICONS, 2), [None], "woff needs the feature");
            assert_eq!(
                sources_at(GLYPHICONS, 3),
                [Some((
                    "https://example.com/fonts/glyphicons-halflings-regular.ttf".to_string(),
                    FontFaceSourceFormatKeyword::Truetype,
                ))]
            );
        }
    }

    #[test]
    fn format_strings_map_to_formats() {
        use FontFaceSourceFormatKeyword as Kw;
        for (string, format) in [
            ("collection", Kw::Collection),
            ("embedded-opentype", Kw::EmbeddedOpentype),
            ("opentype", Kw::Opentype),
            ("OpenType", Kw::Opentype),
            ("opentype-variations", Kw::Opentype),
            ("otf", Kw::Opentype),
            ("svg", Kw::Svg),
            ("truetype", Kw::Truetype),
            ("truetype-variations", Kw::Truetype),
            ("ttf", Kw::Truetype),
            ("woff", Kw::Woff),
            ("woff-variations", Kw::Woff),
            ("woff2", Kw::Woff2),
            ("woff2-variations", Kw::Woff2),
            ("x-unknown", Kw::Unknown),
        ] {
            assert_eq!(font_format_from_string(string), format, "{string}");
        }
    }

    #[test]
    fn extension_ignores_query_and_fragment() {
        use FontFaceSourceFormatKeyword as Kw;
        for (url, format) in [
            ("https://example.com/a.eot?#iefix", Kw::EmbeddedOpentype),
            ("https://example.com/a.svg#font", Kw::Svg),
            ("https://example.com/a.TTF?v=4.7.0", Kw::Truetype),
            ("https://example.com/a.otf", Kw::Opentype),
            ("https://example.com/a.woff2?v=1#x", Kw::Woff2),
            ("https://example.com/fonts.v2/font", Kw::None),
            ("https://example.com/font?name=a.ttf", Kw::None),
            ("data:font/ttf;base64,AAEAAA.ttf", Kw::None),
        ] {
            let url = Url::parse(url).unwrap();
            assert_eq!(font_format_from_extension(&url), format, "{url}");
        }
    }

    #[test]
    fn unsupported_sources_are_skipped() {
        use FontFaceSourceFormatKeyword as Kw;
        let css = "@font-face { font-family: a; src: url(a.ttf) format('x-unknown'), url(a.otf); }
            @font-face { font-family: b; src: url(b.svg#b), url(b.eot), url(b.ttf?v=1#x); }
            @font-face { font-family: c; src: url(c.eot) format(embedded-opentype); }
            @font-face { font-family: d; src: url(d.eot) format(truetype); }";
        assert_eq!(
            sources_at(css, 0),
            [
                None,
                None,
                None,
                Some(("https://example.com/css/d.eot".to_string(), Kw::Truetype)),
            ],
            "only rule d's first source can start a fetch"
        );
        assert_eq!(
            sources_at(css, 1),
            [
                Some(("https://example.com/css/a.otf".to_string(), Kw::Opentype)),
                None,
                None,
                None,
            ],
        );
        assert_eq!(
            sources_at(css, 2),
            [
                None,
                Some((
                    "https://example.com/css/b.ttf?v=1#x".to_string(),
                    Kw::Truetype
                )),
                None,
                None,
            ],
        );
    }

    #[test]
    fn a_local_source_is_a_failed_source() {
        // fontique cannot make a family the collection already holds become
        // the source of another family name, so a local() entry cannot start
        // a fetch (<https://drafts.csswg.org/css-fonts-4/#src-desc>).
        assert_eq!(
            sources_at(
                "@font-face { font-family: x; src: url(a.ttf), local(My Face), url(b.ttf) }",
                1
            ),
            [None],
        );
    }

    /// A GIF that declares an 8192×8192 logical screen but carries one pixel in
    /// its first frame: a full decode would need a 256 MiB RGBA buffer. The
    /// decode budget refuses it before that buffer exists
    /// (<https://html.spec.whatwg.org/multipage/images.html#img-decoding-process>).
    #[test]
    fn an_image_over_the_decode_budget_is_refused() {
        let mut gif = Vec::new();
        gif.extend_from_slice(b"GIF89a");
        // Logical screen 8192×8192 (256 MiB of RGBA), global colour table of
        // two entries.
        gif.extend_from_slice(&[0x00, 0x20, 0x00, 0x20, 0x80, 0x00, 0x00]);
        gif.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        // One 1×1 image frame, then the trailer.
        gif.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0]);
        gif.extend_from_slice(&[0x02, 0x02, 0x44, 0x01, 0x00, 0x3B]);

        let handler = ImageHandler::new(
            ImageType::Image,
            crate::document::ImageKey {
                url: Url::parse("https://example.test/a.gif").unwrap(),
                crossorigin: None,
            },
            Arc::new(Mutex::new(FontContext::new())),
        );
        let result = handler.parse(Bytes::from(gif));
        assert!(
            result.is_err(),
            "a 256 MiB frame must be refused, not decoded"
        );
    }
}
