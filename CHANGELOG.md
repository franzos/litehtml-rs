## [0.2.9] - 2026-12-26

### Added
- `Selection::recompute_rectangles` updates the rectangles after `on_scroll` or another `render`

### Changed
- `Selection::rectangles` leaves out text that `overflow` hides
- `Document::redraw_boxes` leaves out boxes inside the box of an element around them

### Fixed
- Elements that become positioned on hover or press disappeared until the next `render`
- `Document::redraw_boxes` missed descendants below the children of a hovered element
- `Document::redraw_boxes` missed the new place of elements whose `display` or `position` changes on hover
- Content with a `z-index` in positioned table cells, rows and captions wasn't drawn
- Inline elements with `position: relative` moved with every further `render`

## [0.2.8] - 2026-12-25

### Added
- `Document::on_scroll` scrolls elements with `overflow: auto` or `overflow: scroll`
- `Document::redraw_boxes` returns the areas that the last mouse or scroll event changed
- `PixbufContainer::set_paint_area` paints a part of the document
- Limits for selector matching, floats and `z-index` values, see the README

### Changed
- `::before` and `::after` elements don't count as children for `:first-child` and similar selectors
- Tables with `overflow: hidden` clip their rows to rounded corners
- Elements past the first 500 different `z-index` values of a stacking context aren't drawn

### Fixed
- Hostile selectors, counters, lists, tables and floats froze the process
- Endless `::before` and `::after` elements overflowed the stack
- Crash when content is appended to a page with certain tables
- `*::before` and `*::after` styles, and attributes such as `bgcolor`, `width` and `<font color>`, got lost after a hover or a media change
- `Element::placement` was empty for flex containers and wrong in tables with a caption
- A top caption as high as the table's top border overlapped the rows
- `PixbufContainer` kept its clip mask after `resize`

## [0.2.7] - 2026-12-24

### Added
- Fixed limits for hostile input; content past them is left out
- CI builds on Windows and macOS, tests on the minimum Rust versions

### Changed
- litehtml v0.10, cosmic-text 0.19, tiny-skia 0.12
- Minimum Rust is 1.89 for `litehtml`, 1.85 for `litehtml-sys`
- Text widths, fonts and baselines change; pages without a font use serif
- Images and gradients follow their CSS size and `background-repeat`
- `clear_pending_images` also drops loaded images
- `url_fetcher` only receives `http` and `https` URLs
- `PreparedHtml::images` URIs have character references decoded
- `EMAIL_MASTER_CSS` includes the engine's default stylesheet
- `preprocess_attrs` no longer adds `data-cellpadding`
- Default `pt_to_px` no longer rounds
- `litehtml-sys`: opaque handle types are no longer `Copy` or `Clone`

### Fixed
- Crashes, endless loops and excessive memory use on hostile HTML, CSS and images
- `Selection` read freed memory after a restyle or a dropped document
- Bold text fell back to monospace, list numbers sat too low (#1)
- Build with Visual Studio 2022 (#2)
- `add_stylesheet` failed to link and ignored `@media`
- Links had no underline
- Arabic and Hebrew text was invisible

## [0.2.6] - 2026-07-01

### Added
- OpenSSF Scorecard workflow and README badge
- `SECURITY.md` with private vulnerability reporting
- `renovate.json` for dependency updates

### Changed
- Workflow actions pinned to SHAs; least-privilege permissions
- Bumped `rustls-webpki`, `anyhow`, `memmap2` to clear advisories

## [0.2.5] - 2026-05-25

### Fixed
- Nested table cells no longer inherit `text-align` from a parent `<td align>`; default master.css now resets table alignment to match browsers

## [0.2.4] - 2026-03-12

### Added
- Exception guards (`try/catch`) on all C++ FFI boundary functions
- Compile-time layout assertions (`static_assert`) for reinterpret_cast'd C++ types
- Tests for text selection module
- macOS support: platform-conditional C++ stdlib linkage (`c++` on macOS, `stdc++` on Linux)
- Text selection support in `browse` example
- `FontHandle` and `DrawContext` newtypes replacing bare `usize` in the API
- Type-safe enums: `FontStyle`, `ListStyleType`, `BackgroundAttachment`, `BackgroundRepeat`, `TextAlign`, `TextDecorationLine`, `TextEmphasisPosition`
- Default implementations for optional `DocumentContainer` methods (`load_image`, `get_image_size`, `draw_image`, `draw_solid_fill`, `draw_*_gradient`)
- `Document::with_container_mut()` for safely mutating container state between document operations

### Changed
- `DocumentContainer` trait: only `create_font`, `delete_font`, `text_width`, `draw_text`, `get_viewport`, and `get_media_features` are required; all other methods now have defaults
- Pre-generated bindgen output; consumers no longer need `libclang` installed (regenerate with `--features buildtime-bindgen`)

### Fixed
- Potential UB from C++ exceptions unwinding into Rust across FFI boundary
- List marker drawing mapped to wrong CSS types (disc/circle/square)

## [0.2.3] - 2026-02-19

### Added
- `browse` example: fetch and render live web pages by URL with scrolling
- `import_css` now returns an updated base URL for correct resolution of relative references within stylesheets

### Fixed
- CSS `url()` references in external stylesheets resolved against the wrong base URL

## [0.2.2] - 2026-02-19

### Added
- CSS selector queries on elements via `select_one()` and `css_escape_ident()`
- Pending image tracking: `take_pending_images()` collects URLs discovered during layout
- Anchor click and cursor state now exposed via `take_anchor_click()` and `cursor()`

## [0.2.1] - 2026-02-18

### Added
- `set_ignore_overflow_clips()` method for full-document rendering without CSS overflow clipping

### Changed
- Clip mask caching for improved rendering performance

### Fixed
- Potential panic in `draw_list_marker()` with unknown marker types

## [0.2.0] - 2026-02-16

### Changed
- Move away from Email focus, to general-purpose HTML

## [0.1.2] - 2026-02-16

### Added
- Support text selection
- Support for HiDPI rendering
 
## [0.1.1] - 2026-02-16

### Added
- Complete bindings for `font_description` and `gradient_base`

### Changed
- Better public interface and API improvements

### Fixed
- Text wrapping
- `pos.width` inversion and `skip_until_close_tag` allocation

## [0.1.0] - 2026-02-15

### Added
- Initial release
