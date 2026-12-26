# litehtml-rs

[![crates.io](https://img.shields.io/crates/v/litehtml.svg)](https://crates.io/crates/litehtml)
[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/franzos/litehtml-rs/badge)](https://scorecard.dev/viewer/?uri=github.com/franzos/litehtml-rs)

Rust bindings for [litehtml](https://github.com/litehtml/litehtml) -- a lightweight HTML/CSS rendering engine. It handles email HTML and simple, content-focused websites well (think [bettermotherfuckingwebsite.com](http://bettermotherfuckingwebsite.com/)), but modern JS-heavy sites with megabytes of CSS will be slow or render incorrectly.

## Crates

| Crate | Description |
|-------|-------------|
| `litehtml-sys` | Raw FFI bindings via a C wrapper (litehtml is C++) |
| `litehtml` | Safe Rust API with `DocumentContainer` trait |

## Features

The `litehtml` crate has these feature flags:

- **`vendored`** (default) -- compile litehtml from bundled source. Disable to link against a system-installed litehtml (set `LITEHTML_DIR` or ensure headers/lib are on the search path). A system litehtml doesn't have the fixes in `litehtml-sys/patches`, so don't use it for untrusted HTML.
- **`pixbuf`** -- CPU-based pixel buffer backend using `tiny-skia` and `cosmic-text`. Gives you `PixbufContainer` and `render_to_rgba()`.
- **`html`** -- General-purpose HTML utilities: encoding detection, sanitization, `data:`/`cid:` URI resolution, legacy attribute preprocessing, and a `prepare_html` pipeline.
- **`email`** -- Email-specific defaults on top of `html`: `EMAIL_MASTER_CSS` and a `prepare_email_html` convenience wrapper.

![Example rendering](assets/example.png)

## Usage

```rust
use litehtml::{Document, DrawContext};
use litehtml::pixbuf::{PixbufContainer, render_to_rgba};

// Quick render to RGBA pixel buffer
let pixels = render_to_rgba("<p>Hello world</p>", 600, 400);

// Or use the full API for more control
let mut container = PixbufContainer::new(600, 400);
let master_css = litehtml::email::EMAIL_MASTER_CSS;

if let Ok(mut doc) = Document::from_html(html, &mut container, Some(master_css), None) {
    doc.render(600.0);
    doc.draw(DrawContext::default(), 0.0, 0.0, None);
}

let pixels = container.pixels(); // premultiplied RGBA
```

## Building

Requires a C++17 compiler. Bindgen output is pre-generated; `clang` is only needed if you enable the `buildtime-bindgen` feature in `litehtml-sys`.

With direnv (GUIX -- see `.envrc`):

```bash
direnv allow
cargo test --workspace --features 'litehtml/pixbuf,litehtml/html'
```

Without direnv:

```bash
# Ubuntu/Debian
sudo apt-get install libclang-dev
cargo test --workspace --all-features

# GUIX (manual)
guix shell -m manifest.scm -- sh -c \
  "CC=gcc LIBCLANG_PATH=$(dirname $(find $(guix build clang-toolchain) -name 'libclang.so' | head -1)) \
  cargo test --workspace --all-features"
```

## Examples

### render -- local HTML files

Sample HTML files are in `examples/`. To view them in a window:

```bash
cargo run --example render --features pixbuf -p litehtml -- examples/article.html
cargo run --example render --features pixbuf -p litehtml -- examples/email.html 600
```

Scroll with mouse wheel, arrow keys, Page Up/Down, Home/End. Click and drag to select text. Escape to close. Optional second argument sets the viewport width (default 800).

### browse -- live web pages

Fetches a URL, loads external CSS and images, and renders the page:

```bash
cargo run --example browse --features pixbuf -p litehtml -- https://example.com
cargo run --example browse --features pixbuf -p litehtml -- https://example.com 1024
cargo run --example browse --features pixbuf -p litehtml -- https://example.com 1920 --height 1080 --fullscreen
```

Uses `ureq` for HTTP and `url` for URL resolution. The example wraps `PixbufContainer` with a `BrowseContainer` that overrides `import_css` to fetch external stylesheets, `set_base_url` to track `<base>` tag changes, and the image methods to store images by their full URL. CSS and image URLs are resolved against their source context (e.g. a stylesheet's URL), not just the page URL. A browser User-Agent is sent to avoid being served degraded content. Images are fetched between render passes until layout stabilizes.


## HTML preprocessing

The `html` feature provides a full preprocessing pipeline for rendering HTML:

```rust
use litehtml::html::{prepare_html, sanitize_html, decode_html};

let prepared = prepare_html(raw_bytes, Some(&cid_resolver), None);
// prepared.html -- sanitized UTF-8 HTML
// prepared.images -- resolved data:/cid: images
```

This handles encoding detection (UTF-8, Windows-1252, ISO-8859-1), strips dangerous elements (`<script>`, `<iframe>`, event handlers), resolves inline images, and preprocesses the legacy `bgcolor` attribute on `<body>`.

`sanitize_html` removes active content before litehtml renders the page. It's not an XSS sanitizer; if a browser will display the output, run a dedicated one on it.

Remote image fetching is off by default. Pass a `url_fetcher` closure as the third argument to opt in with your own HTTP client. It's only called for `http:` and `https:` URLs, not for relative ones.

## Email rendering

The `email` feature adds email-specific defaults on top of `html`:

```rust
use litehtml::email::{prepare_email_html, EMAIL_MASTER_CSS};

let prepared = prepare_email_html(raw_bytes, Some(&cid_resolver), None);
```

`EMAIL_MASTER_CSS` is litehtml's default stylesheet plus email rules (body reset, responsive images, table normalization, MSO workarounds). Pass it to `Document::from_html` as `master_css`, which replaces the default.

## Integration guide

When building on `PixbufContainer`, there are a few things litehtml expects you to handle yourself. The `browse` example demonstrates all of these patterns -- see `litehtml/examples/browse.rs`.

### Untrusted input

Parsing, styles, layout and drawing have fixed limits, so that a small hostile page can't take the process down or keep it busy for minutes. Past a limit, the rest of the content is left out. Past a selector limit, the remaining elements keep the styles they already have:

| What | Limit |
|------|-------|
| Open elements (nesting) | 512 |
| Parsed nodes | 1 million |
| Table cells per document | 1 million |
| Stylesheet imports per document | 256 |
| Selector matching steps per stylesheet | 1.1 billion |
| Selector matching steps per mouse event | 160 million |
| Layout and float placement steps per `render()` | 10 million |
| Different `z-index` values per stacking context | 500 |
| Font size | 2000 px |
| Image | 16,384 px per side, 256 MiB decoded |
| All images in a `PixbufContainer` | 512 MiB decoded |

Memory still grows with the size of the input, so limit that yourself; see [SECURITY.md](SECURITY.md). The page height comes from the content too, so clamp it before you allocate a buffer for it. The examples stop at 32,768 px.

### Render lifecycle

litehtml separates parsing, layout, and drawing. A typical flow:

```
from_html()  →  render()  →  [fetch images]  →  render()  →  draw()
   parse          layout       your HTTP          re-layout     rasterize
   + CSS import                                   (sizes changed)
```

1. **`from_html()`** parses HTML, calls `import_css` for each `<link rel="stylesheet">` and `load_image` for each image. CSS fetching is synchronous -- return the CSS content directly.
2. **`render(width)`** runs layout. Images aren't loaded yet, so elements get zero-sized placeholders.
3. **Fetch images** yourself, then call `load_image_data()` to hand the decoded bytes back.
4. **`render()` again** -- now that image dimensions are known, layout shifts to accommodate them. New images may be discovered after re-layout (e.g. in previously collapsed containers), so loop until `take_pending_images()` returns empty.
5. **`draw()`** rasterizes into the pixel buffer.

### CSS loading

Override `import_css` on your container to fetch external stylesheets. The method takes `&self`, so use `RefCell` for any mutable state (cache, HTTP client).

The `baseurl` parameter is the URL context for resolution -- for a `<link>` or `<style>` in the page it's empty, so use the page URL; for an `@import` within a CSS file it's that stylesheet's URL. Cache by resolved URL to avoid re-fetching across `from_html()` calls.

Return `(css_text, Some(resolved_url))` so litehtml uses the resolved URL as the base for relative references (`url(...)`, nested `@import`) inside the stylesheet.

```rust
fn import_css(&self, url: &str, baseurl: &str) -> (String, Option<String>) {
    let resolved = resolve_against(url, baseurl);
    if let Some(cached) = self.css_cache.borrow().get(resolved.as_str()) {
        return (cached.clone(), Some(resolved.to_string()));
    }
    let css = fetch(&resolved);  // your HTTP client
    self.css_cache.borrow_mut().insert(resolved.to_string(), css.clone());
    (css, Some(resolved.to_string()))
}
```

### Image loading

litehtml discovers images while parsing and notifies you via `load_image()`. The default `PixbufContainer` queues these URLs internally.

The `baseurl` parameter matters here too -- images referenced in external stylesheets (e.g. `background: url(...)`) should resolve against that stylesheet's URL, not the page URL. `PixbufContainer` stores images by their `src` alone, so `url(bg.png)` in two stylesheets shows the same picture. Pass it the full URL in all three image methods:

```rust
fn load_image(&mut self, src: &str, baseurl: &str, redraw_on_ready: bool) {
    let url = self.resolve_against(src, baseurl);
    self.inner.load_image(&url, "", redraw_on_ready);
}
fn get_image_size(&self, src: &str, baseurl: &str) -> Size {
    self.inner.get_image_size(&self.resolve_against(src, baseurl), "")
}
fn draw_image(&mut self, hdc: DrawContext, layer: &BackgroundLayer, src: &str, baseurl: &str) {
    let url = self.resolve_against(src, baseurl);
    self.inner.draw_image(hdc, layer, &url, "");
}

// After each render() pass, drain and fetch pending images
for (url, _redraw_on_ready) in container.inner.take_pending_images() {
    if let Some(data) = fetch_bytes(&url) {
        container.inner.load_image_data(&url, &data);
    }
}
// Re-render to incorporate image sizes into layout
```

Call `clear_pending_images()` when you navigate, before you load anything for the new page. It also drops the images of the old one.

The `redraw_on_ready` flag indicates whether the image only needs a redraw (decorative, size already known from HTML attributes) or a full re-render (size affects layout). In a GUI, you can use this to decide between a cheap repaint vs. a full layout pass.

### URL resolution

Relative URLs appear in several callbacks (`import_css`, `load_image`, `on_anchor_click`). The first two receive a `baseurl` parameter with the URL of the stylesheet the reference is in. Always resolve against the provided `baseurl`, falling back to the page's base URL only when `baseurl` is empty.

Track the page's base URL via `set_base_url` (called when a `<base>` tag is encountered). Protocol-relative URLs (`//cdn.example.com/...`) and `data:` URIs are handled automatically by standard URL parsers.

### Anchor clicks

After calling `doc.on_lbutton_up()`, check `container.take_anchor_click()`. If it returns a URL, resolve it against the base URL and navigate. For same-page anchors (fragment-only URLs like `#section`), use `doc.root().select_one()` to find the target element and scroll to its position.

### Scrolling and partial repaint

`doc.on_scroll()` scrolls the element with `overflow: auto` or `overflow: scroll` at the pointer. It returns the distance moved. If that's 0, scroll the page, which litehtml leaves to you.

After `on_scroll()` and every mouse event, `doc.redraw_boxes()` returns the areas that changed, for example the link that got a `:hover` style. `set_paint_area()` limits `PixbufContainer` to a part of the document, so a hover doesn't need a full draw:

```rust
use std::cell::RefCell;

use litehtml::pixbuf::PixbufContainer;
use litehtml::{Document, DrawContext, Position};

/// Paints the rows that the last event changed. Returns the first one, in physical pixels.
fn repaint(doc: &mut Document, pixbuf: &RefCell<PixbufContainer>) -> Option<u32> {
    let boxes = doc.redraw_boxes();
    let top = boxes.iter().map(|b| b.y).reduce(f32::min)? - 1.0;
    let bottom = boxes.iter().map(|b| b.y + b.height).reduce(f32::max)? + 1.0;

    let mut pixels = pixbuf.borrow_mut();
    let scale = pixels.scale_factor();
    let first = (top.max(0.0) * scale).floor();
    let rows = (bottom * scale).ceil() - first;
    pixels.set_paint_area(0, first as u32, u32::MAX, rows as u32);

    // Larger than the area, because letters can stick out of their boxes.
    let y = (first / scale).floor() - 20.0;
    let clip = Position {
        x: 0.0,
        y,
        width: (pixels.width() as f32 / scale).ceil(),
        height: (bottom + 20.0).ceil() - y,
    };
    drop(pixels);
    doc.draw(DrawContext::default(), 0.0, 0.0, Some(clip));
    Some(first as u32)
}
```

Then replace these rows of your image with `pixels()`. Whole rows, because list markers and long words are drawn next to the boxes.

A `Document` borrows its container, so this needs one that shares its `PixbufContainer`: a type with an `Rc<RefCell<PixbufContainer>>` that passes on every method of `DocumentContainer`.

The `rectangles()` of a `Selection` don't move with the text. Call its `recompute_rectangles()` after `on_scroll()` and `render()`.

The scroll offsets and hover styles belong to the `Document`. They survive another `render()`, but not a new `from_html()`. The layout doesn't change until the next `render()`.

### Pixel data

`container.pixels()` returns premultiplied RGBA. To composite against a white background for display:

```rust
// out = src_premul + white * (1 - src_alpha)
let r = src_r + (255 * (255 - a) + 127) / 255;
```

If your framework expects straight alpha (e.g. iced's `image::Handle::from_rgba`), unpremultiply instead.

### HiDPI

Use `new_with_scale(width, height, scale)` and `resize_with_scale()`. Logical dimensions go to litehtml; the internal pixmap is allocated at physical resolution. Mouse coordinates from the windowing system are typically in physical pixels -- divide by the scale factor before passing to litehtml.
