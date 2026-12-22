use markup5ever::{QualName, ns};

/// Whether an element with this name can host a shadow tree
/// (<https://dom.spec.whatwg.org/#valid-shadow-host-name>).
pub fn is_valid_shadow_host(name: &QualName) -> bool {
    let local = name.local.as_str();
    if name.ns != ns!(html) {
        return false;
    }
    matches!(
        local,
        "article"
            | "aside"
            | "blockquote"
            | "body"
            | "div"
            | "footer"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "main"
            | "nav"
            | "p"
            | "section"
            | "span"
    ) || valid_custom_element_name(local)
}

// https://html.spec.whatwg.org/multipage/custom-elements.html#prod-pcenchar
fn is_pcen_char(ch: char) -> bool {
    matches!(ch, '-' | '.' | '0'..='9' | '_' | 'a'..='z' | '\u{00B7}')
        || ('\u{00C0}'..='\u{00D6}').contains(&ch)
        || ('\u{00D8}'..='\u{00F6}').contains(&ch)
        || ('\u{00F8}'..='\u{037D}').contains(&ch)
        || ('\u{037F}'..='\u{1FFF}').contains(&ch)
        || ('\u{200C}'..='\u{200D}').contains(&ch)
        || ('\u{203F}'..='\u{2040}').contains(&ch)
        || ('\u{2070}'..='\u{218F}').contains(&ch)
        || ('\u{2C00}'..='\u{2FEF}').contains(&ch)
        || ('\u{3001}'..='\u{D7FF}').contains(&ch)
        || ('\u{F900}'..='\u{FDCF}').contains(&ch)
        || ('\u{FDF0}'..='\u{FFFD}').contains(&ch)
        || ('\u{10000}'..='\u{EFFFF}').contains(&ch)
}

fn valid_custom_element_name(local: &str) -> bool {
    const FORBIDDEN: &[&str] = &[
        "annotation-xml",
        "color-profile",
        "font-face",
        "font-face-src",
        "font-face-uri",
        "font-face-format",
        "font-face-name",
        "missing-glyph",
    ];
    if FORBIDDEN.contains(&local) {
        return false;
    }
    // https://html.spec.whatwg.org/multipage/custom-elements.html#valid-custom-element-name
    let mut chars = local.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    let mut hyphen = false;
    for ch in chars {
        if ch == '-' {
            hyphen = true;
        }
        if !is_pcen_char(ch) {
            return false;
        }
    }
    hyphen
}
