//! General-purpose HTML utilities.
//!
//! Provides encoding detection, HTML sanitization, data URI decoding,
//! image URI resolution, legacy attribute preprocessing, and a convenience
//! pipeline for preparing HTML for rendering.

use std::borrow::Cow;
use std::collections::HashSet;

use base64::alphabet;
use base64::engine::{DecodePaddingMode, Engine, GeneralPurpose, GeneralPurposeConfig};
use encoding_rs::Encoding;

/// Callback type for resolving a URI string to raw bytes.
pub type ByteResolver<'a> = Option<&'a dyn Fn(&str) -> Option<Vec<u8>>>;

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

/// Elements whose content is plain text up to their end tag, as in gumbo.
const RAW_TEXT_ELEMENTS: &[&str] = &[
    "script", "style", "title", "textarea", "iframe", "xmp", "noembed", "noframes",
];

/// Position of the first byte at or after `from` that matches, or the end of the input.
fn find(html: &str, from: usize, matches: impl Fn(u8) -> bool) -> usize {
    let bytes = &html.as_bytes()[from..];
    from + bytes
        .iter()
        .position(|&b| matches(b))
        .unwrap_or(bytes.len())
}

struct Attr<'a> {
    name: &'a str,
    /// The source text without quotes, character references not decoded.
    value: &'a str,
    start: usize,
    end: usize,
}

/// Attributes from `pos` to the end of the tag.
#[derive(Clone)]
struct Attrs<'a> {
    html: &'a str,
    pos: usize,
    /// Whether the closing `>` was reached.
    complete: bool,
}

impl<'a> Iterator for Attrs<'a> {
    type Item = Attr<'a>;

    fn next(&mut self) -> Option<Attr<'a>> {
        let html = self.html;
        let at = |pos: usize| html.as_bytes().get(pos).copied();
        let skip_space = |pos| find(html, pos, |b| !b.is_ascii_whitespace());

        let start = find(html, self.pos, |b| !b.is_ascii_whitespace() && b != b'/');
        self.complete = at(start) == Some(b'>');
        if self.complete || start == html.len() {
            self.pos = start + usize::from(self.complete);
            return None;
        }

        // The first character belongs to the name even if it is `=`.
        let name_end = find(html, start + 1, |b| {
            b.is_ascii_whitespace() || matches!(b, b'/' | b'>' | b'=')
        });
        let equals = skip_space(name_end);
        let (value, end) = if at(equals) == Some(b'=') {
            let open = skip_space(equals + 1);
            match at(open) {
                Some(quote @ (b'"' | b'\'')) => {
                    let close = find(html, open + 1, |b| b == quote);
                    (&html[open + 1..close], html.len().min(close + 1))
                }
                _ => {
                    let end = find(html, open, |b| b.is_ascii_whitespace() || b == b'>');
                    (&html[open..end], end)
                }
            }
        } else {
            ("", name_end)
        };
        self.pos = end;
        Some(Attr {
            name: &html[start..name_end],
            value,
            start,
            end,
        })
    }
}

/// A start or end tag. Comments, doctypes and other declarations have an empty name.
struct Tag<'a> {
    name: &'a str,
    is_end: bool,
    /// False if the input ends inside the tag; the HTML parser then ignores it.
    complete: bool,
    start: usize,
    end: usize,
    attrs: Attrs<'a>,
}

impl<'a> Tag<'a> {
    fn is(&self, name: &str) -> bool {
        self.name.eq_ignore_ascii_case(name)
    }

    fn is_start_of(&self, name: &str) -> bool {
        self.is(name) && self.complete && !self.is_end
    }

    /// Value of the first attribute called `name`; the HTML parser ignores duplicates.
    fn attr(&self, name: &str) -> Option<&'a str> {
        let mut attrs = self.attrs.clone();
        attrs
            .find(|a| a.name.eq_ignore_ascii_case(name))
            .map(|a| a.value)
    }

    /// Append the source from the end of the tag name on, without the attributes `drop` selects.
    fn push_attrs(&self, out: &mut String, drop: impl Fn(&str) -> bool) {
        let html = self.attrs.html;
        let mut copied = self.attrs.pos;
        for attr in self.attrs.clone() {
            // Once its neighbour is gone, `="x"` would become the value of the one before.
            if attr.name.starts_with('=') || drop(attr.name) {
                out.push_str(&html[copied..attr.start]);
                copied = attr.end;
            }
        }
        out.push_str(&html[copied..self.end]);
    }
}

/// Scans the tags of a document following the HTML tokenization rules.
struct Tags<'a> {
    html: &'a str,
    /// Where the next search starts: behind the last tag and its raw text.
    pos: usize,
    /// Raw text elements without an end tag in the rest of the input.
    unclosed: Vec<&'static str>,
}

impl<'a> Tags<'a> {
    fn new(html: &'a str) -> Self {
        Self {
            html,
            pos: 0,
            unclosed: Vec::new(),
        }
    }

    /// Start of the end tag for `name`, or the end of the input.
    fn raw_text_end(&mut self, name: &'static str) -> usize {
        if self.unclosed.contains(&name) {
            return self.html.len();
        }
        let end = if name == "script" {
            script_end(self.html, self.pos)
        } else {
            self.html[self.pos..]
                .match_indices("</")
                .map(|(i, _)| self.pos + i)
                .find(|start| has_tag_name(self.html, start + 2, name))
        };
        end.unwrap_or_else(|| {
            self.unclosed.push(name);
            self.html.len()
        })
    }
}

impl<'a> Iterator for Tags<'a> {
    type Item = Tag<'a>;

    fn next(&mut self) -> Option<Tag<'a>> {
        let html = self.html;
        loop {
            let start = self.pos + html[self.pos..].find('<')?;
            let is_end = html[start..].starts_with("</");
            let name_start = start + 1 + usize::from(is_end);
            let first = html.as_bytes().get(name_start).copied();
            let (name_end, end) = if first.is_some_and(|b| b.is_ascii_alphabetic()) {
                let name_end = find(html, name_start, |b| {
                    b.is_ascii_whitespace() || matches!(b, b'/' | b'>')
                });
                let mut attrs = Attrs {
                    html,
                    pos: name_end,
                    complete: false,
                };
                attrs.by_ref().for_each(drop);
                (name_end, attrs.complete.then_some(attrs.pos))
            } else if first.is_some_and(|b| is_end || matches!(b, b'!' | b'?')) {
                (name_start, declaration_end(html, start))
            } else {
                self.pos = start + 1;
                continue;
            };

            self.pos = end.unwrap_or(html.len());
            let tag = Tag {
                name: &html[name_start..name_end],
                is_end,
                complete: end.is_some(),
                start,
                end: self.pos,
                attrs: Attrs {
                    html: &html[..self.pos],
                    pos: name_end,
                    complete: false,
                },
            };
            if let Some(name) = RAW_TEXT_ELEMENTS.iter().find(|n| tag.is_start_of(n)) {
                self.pos = self.raw_text_end(name);
            }
            return Some(tag);
        }
    }
}

/// Whether the tag name at `pos` is `name`, followed by a character that ends a tag name.
fn has_tag_name(html: &str, pos: usize, name: &str) -> bool {
    let bytes = &html.as_bytes()[pos..];
    bytes
        .split_at_checked(name.len())
        .is_some_and(|(start, rest)| {
            start.eq_ignore_ascii_case(name.as_bytes())
                && rest
                    .first()
                    .is_some_and(|b| b.is_ascii_whitespace() || matches!(b, b'/' | b'>'))
        })
}

/// Start of the end tag for the script content at `pos`. Behind `<!--`, a nested
/// `<script>` and its end tag belong to the content (the "double escaped" states).
fn script_end(html: &str, mut pos: usize) -> Option<usize> {
    let (mut escaped, mut nested) = (false, false);
    loop {
        pos = find(html, pos, |b| matches!(b, b'<' | b'-'));
        let rest = html.as_bytes().get(pos..).filter(|rest| !rest.is_empty())?;
        if rest.starts_with(b"</") && has_tag_name(html, pos + 2, "script") {
            if !nested {
                return Some(pos);
            }
            nested = false;
        } else if escaped && rest.starts_with(b"-->") {
            (escaped, nested) = (false, false);
        } else if escaped && rest[0] == b'<' && has_tag_name(html, pos + 1, "script") {
            nested = true;
        } else if rest.starts_with(b"<!--") {
            escaped = true;
        }
        pos += 1;
    }
}

/// End of the comment, doctype or other declaration at `start`.
fn declaration_end(html: &str, start: usize) -> Option<usize> {
    if !html[start..].starts_with("<!--") {
        return html[start..].find('>').map(|n| start + n + 1);
    }
    // `<!-->` is a complete comment, `<!--!>` isn't.
    let mut pos = start + 2;
    loop {
        pos += html[pos..].find("--")?;
        let rest = &html[pos + 2..];
        if rest.starts_with('>') {
            return Some(pos + 3);
        }
        if rest.starts_with("!>") && pos >= start + 4 {
            return Some(pos + 4);
        }
        pos += 1;
    }
}

/// Named references for U+00A0 to U+00FF; HTML accepts all of them without a semicolon.
const LATIN1_REFERENCES: [&str; 96] = [
    "nbsp", "iexcl", "cent", "pound", "curren", "yen", "brvbar", "sect", "uml", "copy", "ordf",
    "laquo", "not", "shy", "reg", "macr", "deg", "plusmn", "sup2", "sup3", "acute", "micro",
    "para", "middot", "cedil", "sup1", "ordm", "raquo", "frac14", "frac12", "frac34", "iquest",
    "Agrave", "Aacute", "Acirc", "Atilde", "Auml", "Aring", "AElig", "Ccedil", "Egrave", "Eacute",
    "Ecirc", "Euml", "Igrave", "Iacute", "Icirc", "Iuml", "ETH", "Ntilde", "Ograve", "Oacute",
    "Ocirc", "Otilde", "Ouml", "times", "Oslash", "Ugrave", "Uacute", "Ucirc", "Uuml", "Yacute",
    "THORN", "szlig", "agrave", "aacute", "acirc", "atilde", "auml", "aring", "aelig", "ccedil",
    "egrave", "eacute", "ecirc", "euml", "igrave", "iacute", "icirc", "iuml", "eth", "ntilde",
    "ograve", "oacute", "ocirc", "otilde", "ouml", "divide", "oslash", "ugrave", "uacute", "ucirc",
    "uuml", "yacute", "thorn", "yuml",
];

/// Decode the character reference behind a `&`. Returns the character and the length of the reference.
fn char_reference(text: &str) -> Option<(char, usize)> {
    if let Some(number) = text.strip_prefix('#') {
        let (digits, radix) = match number.strip_prefix(['x', 'X']) {
            Some(hex) => (hex, 16),
            None => (number, 10),
        };
        let len = find(digits, 0, |b| !char::from(b).is_digit(radix));
        if len == 0 {
            return None;
        }
        // Wraps on overflow like gumbo, or an attribute reads differently in the engine.
        let code = digits[..len]
            .chars()
            .filter_map(|c| c.to_digit(radix))
            .fold(0u32, |n, d| n.wrapping_mul(radix).wrapping_add(d));
        let c = match code {
            // HTML reads these as Windows-1252 bytes.
            0x80..=0x9F => encoding_rs::WINDOWS_1252
                .decode_without_bom_handling(&[code as u8])
                .0
                .chars()
                .next(),
            _ => char::from_u32(code).filter(|&c| c != '\0'),
        };
        let end = text.len() - digits.len() + len;
        let semicolon = text[end..].starts_with(';');
        return Some((c.unwrap_or('\u{FFFD}'), end + usize::from(semicolon)));
    }

    let len = find(text, 0, |b| !b.is_ascii_alphanumeric());
    let next = text[len..].chars().next();
    let c = match &text[..len] {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "COPY" => '\u{A9}',
        "REG" => '\u{AE}',
        "apos" if next == Some(';') => '\'',
        name => {
            let index = LATIN1_REFERENCES.iter().position(|&n| n == name)?;
            char::from(0xA0 + index as u8)
        }
    };
    match next {
        Some(';') => Some((c, len + 1)),
        Some('=') => None,
        _ => Some((c, len)),
    }
}

/// Decode an attribute value into the string litehtml sees.
fn decode_attr(value: &str) -> Cow<'_, str> {
    if !value.contains(['&', '\r']) {
        return Cow::Borrowed(value);
    }
    let value = value.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::with_capacity(value.len());
    let mut rest = value.as_str();
    while let Some((text, after)) = rest.split_once('&') {
        let (c, len) = char_reference(after).unwrap_or(('&', 0));
        out.push_str(text);
        out.push(c);
        rest = &after[len..];
    }
    out.push_str(rest);
    Cow::Owned(out)
}

// ---------------------------------------------------------------------------
// Encoding detection & conversion
// ---------------------------------------------------------------------------

/// Decode HTML bytes into a UTF-8 string.
///
/// Tries to detect encoding from BOM or `<meta>` charset declarations.
/// Falls back to UTF-8, then Windows-1252 (the most common legacy encoding).
/// NUL characters become U+FFFD.
pub fn decode_html(bytes: &[u8]) -> String {
    let encoding = Encoding::for_bom(bytes)
        .map(|(encoding, _)| encoding)
        .or_else(|| detect_meta_charset(bytes));
    let text = match (encoding, std::str::from_utf8(bytes)) {
        (Some(encoding), _) => encoding.decode(bytes).0,
        (None, Ok(text)) => Cow::Borrowed(text),
        (None, Err(_)) => encoding_rs::WINDOWS_1252.decode(bytes).0,
    };
    text.replace('\0', "\u{FFFD}")
}

/// Look for a `<meta>` charset declaration in the first 4096 bytes.
fn detect_meta_charset(bytes: &[u8]) -> Option<&'static Encoding> {
    let prefix = &bytes[..bytes.len().min(4096)];
    let (html, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(prefix);
    let encoding = Tags::new(&html)
        .filter(|tag| tag.is_start_of("meta"))
        .find_map(|tag| {
            if let Some(label) = tag.attr("charset") {
                return Encoding::for_label(label.as_bytes());
            }
            tag.attr("http-equiv")
                .filter(|value| value.eq_ignore_ascii_case("content-type"))?;
            content_type_charset(tag.attr("content")?)
        })?;
    // The tag was readable as ASCII, so a UTF-16 label is wrong.
    Some(match encoding.name() {
        "UTF-16LE" | "UTF-16BE" => encoding_rs::UTF_8,
        "x-user-defined" => encoding_rs::WINDOWS_1252,
        _ => encoding,
    })
}

fn content_type_charset(content: &str) -> Option<&'static Encoding> {
    let content = content.to_ascii_lowercase();
    let value = content
        .split("charset")
        .skip(1)
        .find_map(|rest| rest.trim_ascii_start().strip_prefix('='))?
        .trim_ascii_start();
    let label = match value.strip_prefix(['"', '\'']) {
        Some(quoted) => quoted.split_once(&value[..1])?.0,
        None => &value[..find(value, 0, |b| b.is_ascii_whitespace() || b == b';')],
    };
    Encoding::for_label(label.as_bytes())
}

// ---------------------------------------------------------------------------
// HTML sanitization
// ---------------------------------------------------------------------------

/// Elements to strip entirely (tag + contents).
const STRIP_ELEMENTS: &[&str] = &[
    "script", "iframe", "object", "embed", "form", "input", "textarea", "select", "button",
];

/// Remove active content from HTML before litehtml renders it.
///
/// Removes `<script>`, `<iframe>`, `<object>`, `<embed>`, `<form>` and form controls,
/// event handler attributes (`on*`), and `<link rel="stylesheet">` elements.
/// An element without an end tag loses only its tag, except `<script>`.
/// Preserves all other HTML structure.
///
/// This is not an XSS sanitizer: `javascript:` URLs, CSS and SVG, among others, pass through.
/// Run a dedicated sanitizer on HTML that a browser will display.
pub fn sanitize_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut copied = 0;
    // Stripped elements without an end tag so far: index in STRIP_ELEMENTS, output length before.
    let mut open: Vec<(usize, usize)> = Vec::new();
    let mut open_count = [0usize; STRIP_ELEMENTS.len()];
    // The HTML parser reads the content of raw text elements as markup in some places.
    let mut reads_raw_text = false;

    let mut tags = Tags::new(html);
    while let Some(tag) = tags.next() {
        out.push_str(&html[copied..tag.start]);
        copied = tag.end;

        let element = STRIP_ELEMENTS.iter().position(|name| tag.is(name));
        reads_raw_text |= ["svg", "math", "template", "frameset"]
            .iter()
            .any(|name| tag.is(name));
        let raw_text = &html[tag.end..tags.pos];
        let hides_markup = reads_raw_text && find_markup(raw_text).is_some();
        // CDATA is text inside SVG and MathML, and a comment elsewhere.
        let ambiguous =
            html[tag.start..].starts_with("<![CDATA[") || hides_markup && !tag.is("style");
        let is_stylesheet = tag.is("link")
            && tag.attr("rel").is_some_and(|rel| {
                decode_attr(rel)
                    .split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("stylesheet"))
            });

        if element.is_none() && tag.complete && !ambiguous && !is_stylesheet {
            if tag.name.is_empty() {
                out.push_str(&html[tag.start..tag.end]);
            } else {
                out.push_str(&html[tag.start..tag.attrs.pos]);
                tag.push_attrs(&mut out, is_event_handler);
            }
            if hides_markup {
                push_escaped_css(&mut out, raw_text);
                copied = tags.pos;
            }
            continue;
        }

        // A `<` before the removed tag would open a new tag with the text behind it.
        if out.ends_with('<') {
            out.pop();
            out.push_str("&lt;");
        }
        match element {
            None if ambiguous => copied = tags.pos,
            None => {}
            Some(element) if tag.is_end => {
                while open_count[element] > 0 {
                    let Some((closed, len)) = open.pop() else {
                        break;
                    };
                    open_count[closed] -= 1;
                    if closed == element {
                        out.truncate(len);
                        break;
                    }
                }
            }
            Some(_) if tag.is("input") || tag.is("embed") => {}
            Some(_) if tags.pos == html.len() => {
                if tag.is("script") {
                    return out;
                }
                tags.pos = tag.end;
            }
            Some(element) => {
                open.push((element, out.len()));
                open_count[element] += 1;
            }
        }
    }

    out.push_str(&html[copied..]);
    out
}

fn is_event_handler(name: &str) -> bool {
    let name = name.as_bytes();
    name.len() > 2 && name[..2].eq_ignore_ascii_case(b"on") && name[2].is_ascii_alphabetic()
}

/// Position of the first `<` that opens a tag, comment or other declaration.
fn find_markup(text: &str) -> Option<usize> {
    text.as_bytes().windows(2).position(|w| {
        w[0] == b'<' && (w[1].is_ascii_alphabetic() || matches!(w[1], b'/' | b'!' | b'?'))
    })
}

/// Append a stylesheet so that it contains no markup, whichever way the parser reads it.
fn push_escaped_css(out: &mut String, css: &str) {
    let css = css.replace("<!--", "");
    let mut rest = css.as_str();
    while let Some(pos) = find_markup(rest) {
        out.push_str(&rest[..pos]);
        out.push_str("\\3c ");
        rest = &rest[pos + 1..];
    }
    out.push_str(rest);
}

// ---------------------------------------------------------------------------
// data: URI parsing
// ---------------------------------------------------------------------------

/// Base64 as in the WHATWG "forgiving-base64 decode", after padding is removed.
const FORGIVING_BASE64: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::RequireNone),
);

/// The part of `uri` behind `scheme`, which is matched case-insensitively.
fn strip_scheme<'a>(uri: &'a str, scheme: &str) -> Option<&'a str> {
    let (start, rest) = uri.split_at_checked(scheme.len())?;
    start.eq_ignore_ascii_case(scheme).then_some(rest)
}

fn trim_uri(uri: &str) -> &str {
    uri.trim_matches(|c| c <= ' ')
}

/// Decode a `data:` URI into raw bytes.
///
/// Supports `data:[<mediatype>][;base64],<data>` format, following the WHATWG
/// rules: tabs, newlines and a `#fragment` are dropped, base64 padding is optional.
/// Returns `None` for invalid or non-data URIs.
pub fn decode_data_uri(uri: &str) -> Option<Vec<u8>> {
    let mut rest = strip_scheme(trim_uri(uri), "data:")?.to_owned();
    rest.truncate(find(&rest, 0, |b| b == b'#'));
    rest.retain(|c| !matches!(c, '\t' | '\n' | '\r'));
    let (header, data) = rest.split_once(',')?;
    let mut data = percent_decode(data);

    let header = header.trim_ascii().to_ascii_lowercase();
    let is_base64 = header
        .strip_suffix("base64")
        .is_some_and(|header| header.trim_end_matches(' ').ends_with(';'));
    if !is_base64 {
        return Some(data);
    }
    data.retain(|b| !b.is_ascii_whitespace());
    if data.len().is_multiple_of(4) {
        let padding = data.iter().rev().take(2).take_while(|&&b| b == b'=');
        data.truncate(data.len() - padding.count());
    }
    FORGIVING_BASE64.decode(data).ok()
}

fn percent_decode(input: &str) -> Vec<u8> {
    let mut result = Vec::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                result.push(hi << 4 | lo);
                i += 3;
                continue;
            }
        }
        result.push(bytes[i]);
        i += 1;
    }
    result
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Image URI resolution
// ---------------------------------------------------------------------------

/// Type alias for a closure that resolves `cid:` URIs to raw bytes.
pub type CidResolver = Box<dyn Fn(&str) -> Option<Vec<u8>>>;

/// Resolve an image URI to raw bytes.
///
/// - `data:` URIs are decoded inline.
/// - `cid:` URIs are percent-decoded and passed to the optional `cid_resolver`.
/// - `http:` and `https:` URLs are passed to the optional `url_fetcher`.
/// - Everything else returns `None`, as do remote URLs when no fetcher is given.
pub fn resolve_image_uri(
    uri: &str,
    cid_resolver: ByteResolver<'_>,
    url_fetcher: ByteResolver<'_>,
) -> Option<Vec<u8>> {
    let uri = trim_uri(uri);
    if let Some(cid) = strip_scheme(uri, "cid:") {
        cid_resolver?(&String::from_utf8_lossy(&percent_decode(cid)))
    } else if strip_scheme(uri, "http:").is_some() || strip_scheme(uri, "https:").is_some() {
        url_fetcher?(uri)
    } else {
        decode_data_uri(uri)
    }
}

// ---------------------------------------------------------------------------
// Legacy attribute preprocessing
// ---------------------------------------------------------------------------

/// Convert deprecated HTML4 attributes to inline CSS.
///
/// Handles `<body bgcolor="...">`, which becomes an inline `background-color` style.
pub fn preprocess_attrs(html: &str) -> String {
    let Some(body) = Tags::new(html).find(|tag| tag.is_start_of("body")) else {
        return html.to_owned();
    };
    let color = body.attr("bgcolor").unwrap_or("").trim();
    if color.is_empty() {
        return html.to_owned();
    }

    let style = body.attr("style").unwrap_or("");
    let style = format!("background-color: {color}; {style}").replace('"', "&quot;");
    let mut out = String::with_capacity(html.len() + style.len());
    out.push_str(&html[..body.attrs.pos]);
    out.push_str(" style=\"");
    out.push_str(style.trim_end());
    out.push('"');
    body.push_attrs(&mut out, |name| {
        name.eq_ignore_ascii_case("bgcolor") || name.eq_ignore_ascii_case("style")
    });
    out.push_str(&html[body.end..]);
    out
}

// ---------------------------------------------------------------------------
// HTML preprocessing pipeline
// ---------------------------------------------------------------------------

/// Preprocessed HTML ready for rendering.
///
/// When a `url_fetcher` is provided to [`prepare_html`], remote image URIs
/// (e.g. `https://`) are also resolved and included in [`images`](Self::images).
/// Without a fetcher, only `data:` and `cid:` images are resolved (no external
/// fetching by default).
#[derive(Debug, Clone)]
pub struct PreparedHtml {
    /// Sanitized, UTF-8 HTML with image URIs intact.
    pub html: String,
    /// Resolved images: `(uri, decoded_bytes)`, each URI once. The URI is the `src`
    /// with character references decoded, as litehtml passes it to `load_image`.
    pub images: Vec<(String, Vec<u8>)>,
}

/// Full HTML preprocessing pipeline: decode encoding, sanitize HTML,
/// preprocess legacy attributes, extract and resolve images.
///
/// When `url_fetcher` is provided, remote image URIs (http/https) are also
/// fetched and included in the returned [`PreparedHtml::images`].
/// Without a fetcher, remote URIs are skipped (no external fetching by default).
pub fn prepare_html(
    raw: &[u8],
    cid_resolver: ByteResolver<'_>,
    url_fetcher: ByteResolver<'_>,
) -> PreparedHtml {
    let html = sanitize_html(&preprocess_attrs(&decode_html(raw)));

    let mut images = Vec::new();
    let mut seen = HashSet::new();
    for tag in Tags::new(&html).filter(|tag| tag.is_start_of("img")) {
        let Some(uri) = tag.attr("src").map(decode_attr) else {
            continue;
        };
        if seen.contains(&uri) {
            continue;
        }
        if let Some(bytes) = resolve_image_uri(&uri, cid_resolver, url_fetcher) {
            images.push((uri.to_string(), bytes));
        }
        seen.insert(uri);
    }
    drop(seen);

    PreparedHtml { html, images }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Encoding detection --

    #[test]
    fn decode_html_utf8() {
        let html = "<p>Hello world</p>";
        assert_eq!(decode_html(html.as_bytes()), html);
    }

    #[test]
    fn decode_html_utf8_with_bom() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"<p>BOM</p>");
        let result = decode_html(&bytes);
        assert!(result.contains("<p>BOM</p>"));
    }

    #[test]
    fn decode_html_latin1() {
        // 0xE9 = 'e' with acute accent in ISO-8859-1 / Windows-1252
        let bytes = b"<p>caf\xe9</p>".to_vec();
        let result = decode_html(&bytes);
        assert!(result.contains("cafe\u{0301}") || result.contains("caf\u{00e9}"));
    }

    #[test]
    fn decode_html_with_meta_charset() {
        let html = b"<html><head><meta charset=\"iso-8859-1\"></head><body>caf\xe9</body></html>";
        let result = decode_html(html);
        assert!(result.contains("caf\u{00e9}"));
    }

    #[test]
    fn decode_html_with_content_type_meta() {
        let html = b"<html><head><meta http-equiv=\"Content-Type\" content=\"text/html; charset=windows-1252\"></head><body>\x93quote\x94</body></html>";
        let result = decode_html(html);
        // Windows-1252 0x93/0x94 are left/right double quotes
        assert!(result.contains('\u{201c}') || result.contains('\u{201d}'));
    }

    #[test]
    fn decode_html_page() {
        let html = b"<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Test</title></head><body><h1>Hello</h1></body></html>";
        let result = decode_html(html);
        assert!(result.contains("<h1>Hello</h1>"));
        assert!(result.contains("<!DOCTYPE html>"));
    }

    #[test]
    fn decode_html_charset_labels() {
        let decode = |head: &str, body: &[u8]| {
            let html = decode_html(&[head.as_bytes(), body].concat());
            html[head.len()..].to_owned()
        };
        // Only a <meta> tag counts.
        assert_eq!(decode("<p>charset=koi8-r</p>", b"\xe9"), "\u{e9}");
        assert_eq!(decode("<!-- <meta charset=koi8-r> -->", b"\xe9"), "\u{e9}");
        assert_eq!(decode("<meta content='charset=koi8-r'>", b"\xe9"), "\u{e9}");
        assert_eq!(decode("<meta charset=koi8-r>", b"\xe9"), "\u{418}");
        let pragma = "<META content='charset; charset = \"koi8-r\"' HTTP-EQUIV=content-type>";
        assert_eq!(decode(pragma, b"\xe9"), "\u{418}");

        assert_eq!(decode("<meta charset=utf-16>", b"\xc3\xa9"), "\u{e9}");
        assert_eq!(decode("<meta charset=x-user-defined>", b"\x93"), "\u{201c}");
        assert_eq!(decode("", b"a\0b"), "a\u{FFFD}b");
    }

    // -- Sanitization --

    #[test]
    fn sanitize_strips_script() {
        let html = "<p>Hello</p><script>alert('xss')</script><p>World</p>";
        let result = sanitize_html(html);
        assert!(!result.contains("script"));
        assert!(!result.contains("alert"));
        assert!(result.contains("<p>Hello</p>"));
        assert!(result.contains("<p>World</p>"));
    }

    #[test]
    fn sanitize_strips_iframe() {
        let html = "<div><iframe src=\"evil.com\"></iframe></div>";
        let result = sanitize_html(html);
        assert!(!result.contains("iframe"));
        assert!(result.contains("<div>"));
    }

    #[test]
    fn sanitize_strips_event_handlers() {
        let html = "<img src=\"cat.jpg\" onerror=\"alert(1)\" alt=\"cat\">";
        let result = sanitize_html(html);
        assert!(!result.contains("onerror"));
        assert!(result.contains("src=\"cat.jpg\""));
        assert!(result.contains("alt=\"cat\""));
    }

    #[test]
    fn sanitize_strips_onclick() {
        let html = "<a href=\"#\" onclick=\"doStuff()\">Click</a>";
        let result = sanitize_html(html);
        assert!(!result.contains("onclick"));
        assert!(result.contains("href=\"#\""));
        assert!(result.contains("Click"));
    }

    #[test]
    fn sanitize_strips_stylesheet_link() {
        let html = "<link rel=\"stylesheet\" href=\"track.css\"><p>Content</p>";
        let result = sanitize_html(html);
        assert!(!result.contains("link"));
        assert!(!result.contains("track.css"));
        assert!(result.contains("<p>Content</p>"));
    }

    #[test]
    fn sanitize_preserves_normal_html() {
        let html = "<div class=\"wrapper\"><h1>Title</h1><p style=\"color: red\">Text</p></div>";
        let result = sanitize_html(html);
        assert_eq!(result, html);
    }

    #[test]
    fn sanitize_strips_form_elements() {
        let html =
            "<form action=\"/submit\"><input type=\"text\"><button>Go</button></form><p>After</p>";
        let result = sanitize_html(html);
        assert!(!result.contains("form"));
        assert!(!result.contains("input"));
        assert!(!result.contains("button"));
        assert!(result.contains("<p>After</p>"));
    }

    #[test]
    fn sanitize_strips_object_embed() {
        let html = "<object data=\"flash.swf\"></object><embed src=\"plugin.swf\">";
        let result = sanitize_html(html);
        assert!(!result.contains("object"));
        assert!(!result.contains("embed"));
    }

    #[test]
    fn sanitize_blog_post() {
        let html = r#"<article><h1>My Post</h1><p>Some text with <a href="/about">a link</a>.</p><script>track()</script><img src="photo.jpg" onerror="alert(1)"></article>"#;
        let result = sanitize_html(html);
        assert!(result.contains("<article>"));
        assert!(result.contains("<h1>My Post</h1>"));
        assert!(result.contains("<a href=\"/about\">a link</a>"));
        assert!(!result.contains("script"));
        assert!(!result.contains("track()"));
        assert!(!result.contains("onerror"));
        assert!(result.contains("src=\"photo.jpg\""));
    }

    #[test]
    fn sanitize_follows_html_tokenization() {
        for (html, expected) in [
            // Void and unclosed elements lose only their tag.
            ("<p>a</p><input><p>b</p>", "<p>a</p><p>b</p>"),
            ("<embed src=x>a<form>b<button>c", "abc"),
            ("<iframe>a<b onclick=x>c", "a<b >c"),
            ("a<script>b<p>c", "a"),
            ("<form><button>a</form>b</button>c", "bc"),
            ("<object><object>a</object>b</object>c", "c"),
            // Non-ASCII text next to tag and attribute names.
            ("<script>\u{65e5}\u{672c}</script><p>x</p>", "<p>x</p>"),
            (
                "<p \u{65e5}\u{672c}=1 onclick=x>x",
                "<p \u{65e5}\u{672c}=1 >x",
            ),
            // Attribute separators.
            ("<svg/onload=alert(1)>", "<svg/>"),
            ("<img src=x/onerror=1>", "<img src=x/onerror=1>"),
            (
                "<p\nonclick=x\tONFOO = 'y>'title=\"on>\"onx>",
                "<p\n\ttitle=\"on>\">",
            ),
            (
                "<a title onclick=x =\"><b title=\"><i onclick=y>\">",
                "<a title  ><b title=\"><i onclick=y>\">",
            ),
            // A quote outside of a value doesn't quote.
            ("<p \" onclick=x>\"<b onclick=y>", "<p \" >\"<b >"),
            ("<p>\"<b onclick=y>", "<p>\"<b >"),
            // Comments and declarations.
            ("<!-- a --!><b onclick=x>", "<!-- a --!><b >"),
            ("<!--><b onclick=x>-->", "<!--><b >-->"),
            ("<!--!><script>--><b>", "<!--!><script>--><b>"),
            (
                "<!DOCTYPE html><?x <b>?></ x><p>",
                "<!DOCTYPE html><?x <b>?></ x><p>",
            ),
            // Raw text.
            (
                "<style><!--</style><b onclick=x>",
                "<style><!--</style><b >",
            ),
            (
                "<title><script></title ><script>x</script/>y",
                "<title><script></title >y",
            ),
            ("<script>'</scripts>'</SCRIPT\n>y", "y"),
            (
                "<xmp><a title='</xmp><b onclick=x>'>",
                "<xmp><a title='</xmp><b >'>",
            ),
            (
                "<svg><style><a title='</style><b onclick=x>'>",
                "<svg><style>\\3c a title='</style><b >'>",
            ),
            (
                "<svg><title><a title='</title><b onclick=x>'>",
                "<svg></title><b >'>",
            ),
            (
                "<template><col><style></template><link rel=stylesheet href=x></style>",
                "<template><col><style>\\3c /template>\\3c link rel=stylesheet href=x></style>",
            ),
            (
                "<frameset><style><frame onload=x></style>",
                "<frameset><style>\\3c frame onload=x></style>",
            ),
            (
                "<svg></svg><style><!-- p{margin:0} --></style>",
                "<svg></svg><style> p{margin:0} --></style>",
            ),
            (
                "<svg><style><<!--!--</style>",
                "<svg><style>\\3c !--</style>",
            ),
            // Scripts that contain script tags.
            ("a<script><!-- '<script x></script>' --></script>b", "ab"),
            ("a<script><!-- <script> --> </script>b", "ab"),
            ("a<script><!--></script>b", "ab"),
            ("a<script> <script></script>b", "ab"),
            ("a<script><!--<scripts></script>b", "ab"),
            (
                "<svg><![CDATA[><a title=']]><b onclick=x>'>",
                "<svg><a title=']]><b onclick=x>'>",
            ),
            // Removal doesn't create new tags.
            ("<<script></script>img onerror=x>", "&lt;img onerror=x>"),
            ("<scr<script>x</script>ipt>", "<scr<script>xipt>"),
            // Input that ends inside a tag.
            ("a<b onclick=x", "a"),
            ("a < b <", "a < b <"),
            ("<script>a</script b", ""),
            // Stylesheet links.
            ("<link href=x rel='Preload StyleSheet'>", ""),
            ("<link/rel=style&#115;heet>", ""),
            ("<link rel=style&#4294967411;heet>", ""),
            (
                "<link title='rel=stylesheet' rel=icon>",
                "<link title='rel=stylesheet' rel=icon>",
            ),
        ] {
            assert_eq!(sanitize_html(html), expected, "{html}");
        }
    }

    // -- data: URI --

    #[test]
    fn decode_data_uri_base64() {
        let uri = "data:image/png;base64,iVBORw0KGgo=";
        let result = decode_data_uri(uri).unwrap();
        assert!(!result.is_empty());
    }

    #[test]
    fn decode_data_uri_plain_text() {
        let uri = "data:text/plain,Hello%20World";
        let result = decode_data_uri(uri).unwrap();
        assert_eq!(result, b"Hello World");
    }

    #[test]
    fn decode_data_uri_plain_no_encoding() {
        let uri = "data:,bare%20data";
        let result = decode_data_uri(uri).unwrap();
        assert_eq!(result, b"bare data");
    }

    #[test]
    fn decode_data_uri_invalid() {
        assert!(decode_data_uri("https://example.com").is_none());
        assert!(decode_data_uri("data:no-comma-here").is_none());
    }

    #[test]
    fn decode_data_uri_invalid_base64() {
        // Completely invalid base64 that can't be recovered
        let uri = "data:image/png;base64,!!!not-valid!!!";
        assert!(decode_data_uri(uri).is_none());
    }

    #[test]
    fn decode_data_uri_svg() {
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"><circle r=\"10\"/></svg>";
        let uri = format!("data:image/svg+xml,{}", svg.replace(' ', "%20"));
        let result = decode_data_uri(&uri).unwrap();
        let decoded = std::str::from_utf8(&result).unwrap();
        assert!(decoded.contains("<svg"));
        assert!(decoded.contains("<circle"));
    }

    #[test]
    fn decode_data_uri_whatwg_rules() {
        for (uri, expected) in [
            (" DATA:text/plain;BASE64,aGk=\n", Some("hi")),
            ("data:; base64 ,aGk", Some("hi")),
            ("data:;base64,a%47%6B%3D", Some("hi")),
            ("data:;base64,a G\r\nl=", Some("hi")),
            ("data:;base64,aGk=#frag", Some("hi")),
            ("data:base64,aGk=", Some("aGk=")),
            ("data:,a\nb%4", Some("ab%4")),
            ("data:;base64,aGk==", None),
            ("data:;base64,aGkhI", None),
        ] {
            assert_eq!(
                decode_data_uri(uri).as_deref(),
                expected.map(str::as_bytes),
                "{uri}"
            );
        }
    }

    // -- resolve_image_uri --

    #[test]
    fn resolve_data_uri() {
        let uri = "data:text/plain,hello";
        let result = resolve_image_uri(uri, None, None).unwrap();
        assert_eq!(result, b"hello");
    }

    #[test]
    fn resolve_cid_uri() {
        let resolver = |cid: &str| -> Option<Vec<u8>> {
            if cid == "image001@example.com" {
                Some(vec![0x89, 0x50, 0x4E, 0x47])
            } else {
                None
            }
        };
        let result = resolve_image_uri("cid:image001@example.com", Some(&resolver), None).unwrap();
        assert_eq!(result, vec![0x89, 0x50, 0x4E, 0x47]);
    }

    #[test]
    fn resolve_cid_without_resolver() {
        assert!(resolve_image_uri("cid:something", None, None).is_none());
    }

    #[test]
    fn resolve_remote_url_returns_none() {
        assert!(resolve_image_uri("https://example.com/image.png", None, None).is_none());
        assert!(resolve_image_uri("http://example.com/track.gif", None, None).is_none());
    }

    #[test]
    fn resolve_remote_url_with_fetcher() {
        let fetcher = |url: &str| -> Option<Vec<u8>> {
            if url == "https://example.com/logo.png" {
                Some(vec![0x89, 0x50, 0x4E, 0x47])
            } else {
                None
            }
        };
        let result = resolve_image_uri("https://example.com/logo.png", None, Some(&fetcher));
        assert_eq!(result.unwrap(), vec![0x89, 0x50, 0x4E, 0x47]);

        // Unknown URL still returns None
        let result = resolve_image_uri("https://other.com/img.jpg", None, Some(&fetcher));
        assert!(result.is_none());
    }

    #[test]
    fn resolve_remote_url_without_fetcher() {
        assert!(resolve_image_uri("https://example.com/image.png", None, None).is_none());
        assert!(resolve_image_uri("http://example.com/track.gif", None, None).is_none());
        assert!(resolve_image_uri("//cdn.example.com/img.jpg", None, None).is_none());
    }

    #[test]
    fn resolve_by_scheme() {
        let echo = |uri: &str| Some(uri.as_bytes().to_vec());
        let resolve = |uri| {
            let bytes = resolve_image_uri(uri, Some(&echo), Some(&echo))?;
            Some(String::from_utf8(bytes).unwrap())
        };
        assert_eq!(resolve("CID:foo%25bar%40x").unwrap(), "foo%bar@x");
        assert_eq!(resolve(" HTTPS://x/a%20b ").unwrap(), "HTTPS://x/a%20b");
        for uri in ["file:///etc/passwd", "//x/a.png", "a.png", "ftp://x", ""] {
            assert_eq!(resolve(uri), None);
        }
    }

    // -- Legacy attribute preprocessing --

    #[test]
    fn preprocess_body_bgcolor_quoted() {
        let html = r##"<body bgcolor="#ff0000"><p>Red</p></body>"##;
        let result = preprocess_attrs(html);
        assert!(!result.contains("bgcolor"));
        assert!(result.contains("background-color: #ff0000;"));
    }

    #[test]
    fn preprocess_body_bgcolor_named() {
        let html = r#"<body bgcolor="white"><p>White</p></body>"#;
        let result = preprocess_attrs(html);
        assert!(result.contains("background-color: white;"));
    }

    #[test]
    fn preprocess_body_bgcolor_attributes() {
        for (html, expected) in [
            (
                "<body bgcolor=red STYLE='font-family:\"A\"' class=c>",
                "<body style=\"background-color: red; font-family:&quot;A&quot;\"   class=c>",
            ),
            (
                "<!-- <body bgcolor=red> --><body title='bgcolor=x>' bgcolor = red>",
                "<!-- <body bgcolor=red> --><body style=\"background-color: red;\" title='bgcolor=x>' >",
            ),
            ("<body bgcolor=\"red>", "<body bgcolor=\"red>"),
            ("<body data-bgcolor=red>", "<body data-bgcolor=red>"),
            (
                "<table title=\"a>b\" cellpadding=\"5\" cellpadding=\"6\">",
                "<table title=\"a>b\" cellpadding=\"5\" cellpadding=\"6\">",
            ),
        ] {
            assert_eq!(preprocess_attrs(html), expected);
        }
    }

    #[test]
    fn preprocess_no_body_bgcolor_noop() {
        let html = "<body><p>No bgcolor</p></body>";
        let result = preprocess_attrs(html);
        assert_eq!(result, html);
    }

    // -- prepare_html --

    #[test]
    fn prepare_html_end_to_end() {
        let html = b"<html><body><p>Hello</p><script>bad()</script>\
            <img src=\"data:text/plain,pixel\"><img src=\"cid:att1\">\
            <img src=\"https://remote.com/track.gif\"></body></html>";

        let resolver = |cid: &str| -> Option<Vec<u8>> {
            if cid == "att1" {
                Some(vec![1, 2, 3])
            } else {
                None
            }
        };

        let prepared = prepare_html(html, Some(&resolver), None);

        // Script removed
        assert!(!prepared.html.contains("script"));
        assert!(!prepared.html.contains("bad()"));

        // Normal content preserved
        assert!(prepared.html.contains("<p>Hello</p>"));

        // data: and cid: images resolved
        assert_eq!(prepared.images.len(), 2);
        assert_eq!(prepared.images[0].0, "data:text/plain,pixel");
        assert_eq!(prepared.images[0].1, b"pixel");
        assert_eq!(prepared.images[1].0, "cid:att1");
        assert_eq!(prepared.images[1].1, vec![1, 2, 3]);
    }

    #[test]
    fn prepare_html_with_encoding() {
        // Windows-1252 encoded with meta charset
        let html =
            b"<html><head><meta charset=\"windows-1252\"></head><body>\x93Hello\x94</body></html>"
                .to_vec();
        let prepared = prepare_html(&html, None, None);
        assert!(prepared.html.contains('\u{201c}'));
        assert!(prepared.html.contains('\u{201d}'));
    }

    #[test]
    fn prepare_html_images() {
        let html = "<img src=http://x/a><p>src=http://x/b</p><a href=1 data-src=http://x/c src=http://x/d>\
            <!-- <img src=http://x/e> --><title><img src=http://x/f></title><img src=http://x/a>\
            <img alt='src=http://x/g' src=/h><IMG SRC='http://x/i?a=1&amp;b=2' src=http://x/j>";
        let calls = std::cell::RefCell::new(Vec::new());
        let fetch = |url: &str| {
            calls.borrow_mut().push(url.to_owned());
            url.ends_with('a').then(|| vec![1])
        };
        let prepared = prepare_html(html.as_bytes(), None, Some(&fetch));
        assert_eq!(prepared.images, [("http://x/a".to_owned(), vec![1])]);
        assert_eq!(*calls.borrow(), ["http://x/a", "http://x/i?a=1&b=2"]);
    }

    #[cfg(feature = "pixbuf")]
    #[test]
    fn image_uris_match_what_the_engine_asks_for() {
        use crate::pixbuf::PixbufContainer;

        let latin1: String = LATIN1_REFERENCES
            .iter()
            .map(|name| format!("&{name};&{name}_&{name}=&{name}x"))
            .collect();
        let html = format!(
            "<img src='http://x/{latin1}'>\
             <img src='http://x/?a&amp;b&AMP&lt;&GT;&quot&apos;&apos&copy=1&COPY&REG;&copyright&'>\
             <img src='http://x/&#38;&#x41&#X42;&#0;&#128;&#129;&#xD800;&#99999999999;&#4294967411;&#&#x;&#zz'>\
             <img src='http://x/a\r\nb\rc'><img src=\" http://x/é \">"
        );
        let prepared = prepare_html(html.as_bytes(), None, Some(&|_: &str| Some(Vec::new())));
        let mut container = PixbufContainer::new(10, 10);
        drop(crate::Document::from_html(&prepared.html, &mut container, None, None).unwrap());
        let ours: Vec<String> = prepared.images.into_iter().map(|image| image.0).collect();
        let engine = container.take_pending_images();
        let engine: Vec<String> = engine.into_iter().map(|image| image.0).collect();
        assert_eq!(ours.len(), 5);
        assert_eq!(ours, engine);
    }
}
