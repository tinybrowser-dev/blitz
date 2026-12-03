#![allow(clippy::collapsible_if)]

mod html_document;
mod html_sink;

pub use html_document::HtmlDocument;
pub use html_sink::streaming_tokenizer;
pub use html_sink::{BorrowedMutator, DocMutator, DocumentHtmlParser, HtmlProvider};
