//! Email-specific defaults for HTML rendering.
//!
//! Provides an email user-agent stylesheet and a convenience pipeline
//! that wraps [`crate::html::prepare_html`] with email-specific defaults.

use crate::html::{self, ByteResolver};

// ---------------------------------------------------------------------------
// Email user-agent stylesheet
// ---------------------------------------------------------------------------

/// User-agent stylesheet for email: the default stylesheet of
/// [`Document::from_html`](crate::Document::from_html), followed by email rules.
///
/// Pass it as `master_css`.
pub const EMAIL_MASTER_CSS: &str = include_str!("email.css");

// ---------------------------------------------------------------------------
// Email preprocessing pipeline
// ---------------------------------------------------------------------------

/// Convenience wrapper around [`html::prepare_html`] for email content.
///
/// Identical to `prepare_html` but returns [`PreparedEmail`] for clarity
/// in email-specific codebases.
pub fn prepare_email_html(
    raw: &[u8],
    cid_resolver: ByteResolver<'_>,
    url_fetcher: ByteResolver<'_>,
) -> PreparedEmail {
    let prepared = html::prepare_html(raw, cid_resolver, url_fetcher);
    PreparedEmail {
        html: prepared.html,
        images: prepared.images,
    }
}

/// Preprocessed email ready for rendering.
///
/// Wraps [`html::PreparedHtml`] with an email-specific name.
#[derive(Debug, Clone)]
pub struct PreparedEmail {
    /// Sanitized, UTF-8 HTML with image URIs intact.
    pub html: String,
    /// Resolved images, see [`html::PreparedHtml::images`].
    pub images: Vec<(String, Vec<u8>)>,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_css_is_valid() {
        assert!(EMAIL_MASTER_CSS.contains("margin: 0"));
        assert!(EMAIL_MASTER_CSS.contains("word-wrap: break-word"));
        assert!(EMAIL_MASTER_CSS.contains("max-width: 100%"));
        assert!(EMAIL_MASTER_CSS.contains("border-collapse"));
    }

    #[test]
    fn master_css_starts_with_engine_default() {
        let header = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../litehtml-sys/vendor/litehtml/include/litehtml/master_css.h"
        );
        // The published crate doesn't contain the engine sources.
        let Ok(header) = std::fs::read_to_string(header) else {
            return;
        };
        let (_, css) = header.split_once("R\"##(").unwrap();
        let (css, _) = css.split_once(")##\"").unwrap();
        let expected = format!("{css} table {{ text-align: left; }}");
        let mut actual = EMAIL_MASTER_CSS.split_whitespace();
        for word in expected.split_whitespace() {
            assert_eq!(actual.next(), Some(word));
        }
    }

    #[test]
    fn prepare_email_end_to_end() {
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

        let prepared = prepare_email_html(html, Some(&resolver), None);

        assert!(!prepared.html.contains("script"));
        assert!(prepared.html.contains("<p>Hello</p>"));
        assert_eq!(prepared.images.len(), 2);
    }
}
