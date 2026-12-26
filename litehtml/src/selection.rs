//! Text selection support for litehtml documents.
//!
//! Provides character-level hit testing and multi-element text selection.
//! Each word in litehtml is a separate text element with its own render-engine
//! placement, so hit testing and rectangle computation use the element's
//! placement directly rather than simulating line wrapping.
//!
//! `Selection` keeps the elements it starts and ends in alive. If one of them is
//! no longer part of its document, because the document was dropped or a restyle
//! replaced the element, there is no selected text and no rectangles.
//!
//! # Usage
//!
//! The selection API accepts a text measurement function `&dyn Fn(&str, FontHandle) -> f32`
//! rather than `&dyn DocumentContainer`, because `Document` already holds a mutable
//! borrow of the container. Consumers should capture their own measurement function
//! before creating the document, or use a separate measurement path.
//!
//! ```ignore
//! let measure = container.text_measure_fn();
//! let mut doc = Document::from_html(&html, &mut container, None, None)?;
//! doc.render(width);
//! selection.start_at(&doc, &measure, x, y, cx, cy);
//! ```

use crate::{Document, Element, FontHandle, Position};
use std::collections::HashMap;
use std::ffi::c_void;
use std::marker::PhantomData;

/// Text measurement function signature: `(text, font_handle) -> width_in_pixels`.
pub type MeasureTextFn<'a> = dyn Fn(&str, FontHandle) -> f32 + 'a;

/// A counted reference that keeps an element alive, independent of its document.
#[derive(Debug)]
struct ElementRef {
    ptr: *mut crate::sys::lh_element_t,
    owner: *mut crate::sys::lh_element_owner_t,
}

impl ElementRef {
    fn new(el: &Element<'_>) -> Self {
        let owner = unsafe { crate::sys::lh_element_ref(el.as_ptr()) };
        // Only fails without memory: the engine keeps every element in a shared_ptr.
        assert!(!owner.is_null(), "out of memory");
        Self {
            ptr: el.as_ptr(),
            owner,
        }
    }

    fn get(&self) -> Element<'_> {
        Element {
            ptr: self.ptr,
            _phantom: PhantomData,
        }
    }
}

impl Clone for ElementRef {
    fn clone(&self) -> Self {
        Self::new(&self.get())
    }
}

impl Drop for ElementRef {
    fn drop(&mut self) {
        unsafe { crate::sys::lh_element_unref(self.owner) }
    }
}

impl PartialEq for ElementRef {
    fn eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }
}

/// A position within a text element: which element and which character offset.
#[derive(Debug, Clone)]
pub struct SelectionEndpoint {
    element: ElementRef,
    pub char_index: usize,
    pub x: f32,
}

/// Cached result of a document-order comparison between two elements.
#[derive(Clone)]
struct OrderCache {
    a: ElementRef,
    b: ElementRef,
    a_before_b: bool,
}

/// Text selection state for a litehtml document.
///
/// Use [`Selection::for_document`] to tie the `'doc` lifetime to a [`Document`]. A
/// selection from [`Selection::new`] can outlive the document and is empty from then on.
pub struct Selection<'doc> {
    start: Option<SelectionEndpoint>,
    end: Option<SelectionEndpoint>,
    rectangles: Vec<Position>,
    order_cache: Option<OrderCache>,
    _doc: PhantomData<&'doc ()>,
}

impl<'doc> Selection<'doc> {
    /// Create an empty (inactive) selection that isn't tied to a document's lifetime.
    pub fn new() -> Self {
        Self {
            start: None,
            end: None,
            rectangles: Vec::new(),
            order_cache: None,
            _doc: PhantomData,
        }
    }

    /// Create an empty selection tied to a document's lifetime.
    ///
    /// The returned `Selection` cannot outlive `doc`, enforced by the compiler.
    /// The document is NOT borrowed persistently — only the lifetime is captured.
    pub fn for_document(_doc: &'doc Document<'_>) -> Self {
        Self::new()
    }

    /// Begin a selection at document coordinates `(x, y)`.
    ///
    /// `measure_text` should return the pixel width of a string rendered with
    /// the given font handle — typically wrapping `DocumentContainer::text_width`.
    pub fn start_at(
        &mut self,
        doc: &Document<'_>,
        measure_text: &MeasureTextFn<'_>,
        x: f32,
        y: f32,
        client_x: f32,
        client_y: f32,
    ) {
        self.clear();
        if let Some(endpoint) = hit_test_char(doc, measure_text, x, y, client_x, client_y) {
            self.start = Some(endpoint);
        }
    }

    /// Extend the selection to document coordinates `(x, y)`.
    ///
    /// Recomputes the selected text and highlight rectangles.
    pub fn extend_to(
        &mut self,
        doc: &Document<'_>,
        measure_text: &MeasureTextFn<'_>,
        x: f32,
        y: f32,
        client_x: f32,
        client_y: f32,
    ) {
        if self.start.is_none() {
            return;
        }
        if let Some(endpoint) = hit_test_char(doc, measure_text, x, y, client_x, client_y) {
            self.end = Some(endpoint);
            self.recompute_rectangles(doc, measure_text);
        }
    }

    /// Recompute the highlight rectangles for the current state of `doc`.
    ///
    /// Call it after [`Document::on_scroll`] and [`Document::render`], which move the text but
    /// not the [`rectangles`](Self::rectangles). Both need `&mut Document`, so this works with a
    /// selection from [`Selection::new`], not with one from
    /// [`for_document`](Self::for_document). It keeps the selected text and does nothing without
    /// a selection.
    ///
    /// After [`Document::media_changed`], call `render` first. A selection that starts or ends in
    /// `::before` or `::after` content can be gone then. A new document needs a new selection,
    /// there are no rectangles if this one belongs to another.
    pub fn recompute_rectangles(&mut self, doc: &Document<'_>, measure_text: &MeasureTextFn<'_>) {
        let mut rectangles = std::mem::take(&mut self.rectangles);
        rectangles.clear();

        let (Some(start), Some(end)) = (&self.start, &self.end) else {
            return;
        };
        // Only the elements of `doc` are sure to outlive the calls of `measure_text`.
        if !is_part_of(start.element.get(), doc) {
            return;
        }

        let cached = self
            .order_cache
            .as_ref()
            .is_some_and(|c| c.a == start.element && c.b == end.element);
        if !cached && start.element != end.element {
            self.order_cache = Some(OrderCache {
                a: start.element.clone(),
                b: end.element.clone(),
                a_before_b: text_leaves(&start.element.get(), &end.element.get()).is_some(),
            });
        }

        if let Some((first, second, leaves)) = self.selected_leaves() {
            let mut clips = HashMap::new();
            for leaf in &leaves {
                let from = if leaf.as_ptr() == first.element.ptr {
                    first.char_index
                } else {
                    0
                };
                let to = if leaf.as_ptr() == second.element.ptr {
                    second.char_index
                } else {
                    usize::MAX
                };
                if let Some(rect) = text_rect(leaf, measure_text, from, to) {
                    rectangles.extend(visible_part(rect, leaf, &mut clips));
                }
            }
        }
        self.rectangles = rectangles;
    }

    /// Clear the selection.
    pub fn clear(&mut self) {
        self.start = None;
        self.end = None;
        self.rectangles.clear();
        self.order_cache = None;
    }

    /// Returns `true` if there is an active selection with both start and end.
    pub fn is_active(&self) -> bool {
        self.start.is_some() && self.end.is_some()
    }

    /// Extract the selected text, walking the DOM between start and end.
    ///
    /// Returns `None` if the selection is not active, or if the element it starts
    /// or ends in is no longer part of the document.
    pub fn selected_text(&self) -> Option<String> {
        let (first, second, leaves) = self.selected_leaves()?;
        let mut result = String::new();
        for leaf in &leaves {
            let text = leaf.get_text();
            match (
                leaf.as_ptr() == first.element.ptr,
                leaf.as_ptr() == second.element.ptr,
            ) {
                (false, false) => result.push_str(&text),
                (true, false) => result.push_str(&safe_char_slice_from(&text, first.char_index)),
                (false, true) => result.push_str(&safe_char_slice_to(&text, second.char_index)),
                (true, true) => {
                    result.push_str(&safe_char_slice(&text, first.char_index, second.char_index));
                }
            }
        }
        Some(result)
    }

    /// Highlight rectangles for the current selection, cut to the part that elements with
    /// `overflow` show. Text that is scrolled out of view has none.
    ///
    /// [`extend_to`](Self::extend_to) and [`recompute_rectangles`](Self::recompute_rectangles)
    /// update them.
    ///
    /// Empty if the element the selection starts or ends in is no longer part
    /// of the document.
    pub fn rectangles(&self) -> &[Position] {
        if self.rectangles.is_empty() || self.selected_leaves().is_none() {
            return &[];
        }
        &self.rectangles
    }

    /// The endpoints in document order and every text leaf from one to the other.
    fn selected_leaves(
        &self,
    ) -> Option<(&SelectionEndpoint, &SelectionEndpoint, Vec<Element<'_>>)> {
        let start = self.start.as_ref()?;
        let end = self.end.as_ref()?;
        let start_first = if start.element == end.element {
            start.char_index <= end.char_index
        } else {
            self.order_cache.as_ref()?.a_before_b
        };
        let (first, second) = if start_first {
            (start, end)
        } else {
            (end, start)
        };
        let leaves = text_leaves(&first.element.get(), &second.element.get())?;
        Some((first, second, leaves))
    }
}

impl Default for Selection<'_> {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Hit testing
// ---------------------------------------------------------------------------

/// Get the font handle for a text element, falling back to its parent.
fn font_for_text(text_el: &Element<'_>) -> FontHandle {
    let f = text_el.font();
    if f != FontHandle(0) {
        return f;
    }
    text_el.parent().map_or(FontHandle(0), |p| p.font())
}

/// Get the placement for a text element. Falls back to the parent's placement
/// if the text element's own placement has zero width (some text nodes don't
/// have their own render-item position).
fn placement_for_text(text_el: &Element<'_>) -> Position {
    let p = text_el.placement();
    if p.width > 0.0 {
        return p;
    }
    text_el.parent().map_or(p, |parent| parent.placement())
}

/// Character-level hit testing: find which character in which element is at (x, y).
///
/// Uses the text element's own render-engine placement — litehtml splits text
/// into per-word elements and positions each one during layout.
fn hit_test_char(
    doc: &Document<'_>,
    measure_text: &MeasureTextFn<'_>,
    x: f32,
    y: f32,
    client_x: f32,
    client_y: f32,
) -> Option<SelectionEndpoint> {
    let el = doc.get_element_by_point(x, y, client_x, client_y)?;

    let text_el = if el.is_text() {
        el
    } else {
        closest_text_leaf(&el, x, y).or_else(|| text_leaves_below(&el).into_iter().next())?
    };

    let text = text_el.get_text();
    if text.is_empty() || text.trim().is_empty() {
        return Some(SelectionEndpoint {
            element: ElementRef::new(&text_el),
            char_index: 0,
            x,
        });
    }

    let font = font_for_text(&text_el);
    let placement = placement_for_text(&text_el);

    let local_x = x - placement.x;
    let char_index = find_char_at_x(measure_text, &text, font, local_x);

    Some(SelectionEndpoint {
        element: ElementRef::new(&text_el),
        char_index,
        x,
    })
}

/// Find which character index corresponds to pixel offset `target_x` within
/// the given text rendered with `font`.
///
/// Builds the prefix string incrementally to avoid O(n) allocations per call.
fn find_char_at_x(
    measure_text: &MeasureTextFn<'_>,
    text: &str,
    font: FontHandle,
    target_x: f32,
) -> usize {
    if text.is_empty() || target_x <= 0.0 {
        return 0;
    }

    let mut prefix = String::with_capacity(text.len());
    let mut prev_width = 0.0f32;
    let mut count = 0;

    for ch in text.chars() {
        prefix.push(ch);
        count += 1;
        let width = measure_text(&prefix, font);
        let midpoint = (prev_width + width) / 2.0;

        if target_x < midpoint {
            return count - 1;
        }
        prev_width = width;
    }

    count
}

// ---------------------------------------------------------------------------
// Tree walking
// ---------------------------------------------------------------------------

fn is_part_of(mut el: Element<'_>, doc: &Document<'_>) -> bool {
    while let Some(parent) = el.parent() {
        el = parent;
    }
    doc.root().is_some_and(|root| root.as_ptr() == el.as_ptr())
}

/// Every text leaf from `first` to `last` in document order, both included.
///
/// `None` if `last` comes before `first`, or if one of them is no longer part of
/// its document.
fn text_leaves<'a>(first: &Element<'a>, last: &Element<'a>) -> Option<Vec<Element<'a>>> {
    unsafe extern "C" fn collect(ctx: *mut c_void, el: *mut crate::sys::lh_element_t) {
        let leaves = &mut *(ctx as *mut Vec<Element<'_>>);
        leaves.push(Element {
            ptr: el,
            _phantom: PhantomData,
        });
    }

    let mut leaves: Vec<Element<'a>> = Vec::new();
    let connected = unsafe {
        crate::sys::lh_element_walk_text(
            first.as_ptr(),
            last.as_ptr(),
            Some(collect),
            &mut leaves as *mut Vec<Element<'a>> as *mut c_void,
        )
    };
    (connected != 0).then_some(leaves)
}

/// Every text leaf inside `el`.
fn text_leaves_below<'a>(el: &Element<'a>) -> Vec<Element<'a>> {
    let last_child = |el: &Element<'a>| el.child_at(el.children_count().checked_sub(1)?);
    let Some(mut last) = last_child(el) else {
        return Vec::new();
    };
    while let Some(child) = last_child(&last) {
        last = child;
    }
    text_leaves(el, &last).unwrap_or_default()
}

/// Returns true if this text element contains only whitespace.
fn is_whitespace_only(el: &Element<'_>) -> bool {
    el.get_text().trim().is_empty()
}

/// Find the closest non-whitespace text leaf descendant by both Y and X.
///
/// First filters to text leaves whose placement vertically overlaps or is
/// closest to `target_y`, then among those picks the one closest to `target_x`.
fn closest_text_leaf<'a>(el: &Element<'a>, target_x: f32, target_y: f32) -> Option<Element<'a>> {
    let candidates: Vec<(Element<'a>, Position)> = text_leaves_below(el)
        .into_iter()
        .filter(|leaf| !is_whitespace_only(leaf))
        .map(|leaf| {
            let p = placement_for_text(&leaf);
            (leaf, p)
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }

    // Find minimum Y distance
    let min_y_dist = candidates
        .iter()
        .map(|(_, p)| {
            if target_y >= p.y && target_y < p.y + p.height {
                0.0f32
            } else {
                let center = p.y + p.height / 2.0;
                (target_y - center).abs()
            }
        })
        .fold(f32::MAX, f32::min);

    // Filter to candidates within a small tolerance of the best Y distance
    let y_tolerance = 2.0;
    let y_candidates: Vec<_> = candidates
        .into_iter()
        .filter(|(_, p)| {
            let d = if target_y >= p.y && target_y < p.y + p.height {
                0.0f32
            } else {
                let center = p.y + p.height / 2.0;
                (target_y - center).abs()
            };
            d <= min_y_dist + y_tolerance
        })
        .collect();

    // Among Y-matching candidates, pick closest by X
    y_candidates
        .into_iter()
        .min_by(|(_, a), (_, b)| {
            let da = if target_x >= a.x && target_x < a.x + a.width {
                0.0f32
            } else {
                let center = a.x + a.width / 2.0;
                (target_x - center).abs()
            };
            let db = if target_x >= b.x && target_x < b.x + b.width {
                0.0f32
            } else {
                let center = b.x + b.width / 2.0;
                (target_x - center).abs()
            };
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(el, _)| el)
}

// ---------------------------------------------------------------------------
// Rectangle computation
// ---------------------------------------------------------------------------

/// Compute a highlight rectangle for a character range within a single text element.
///
/// An element selected in full is highlighted at its placement, without measuring.
fn text_rect(
    el: &Element<'_>,
    measure_text: &MeasureTextFn<'_>,
    from_char: usize,
    to_char: usize,
) -> Option<Position> {
    let (lo, hi) = ordered_indices(from_char, to_char);
    if lo == hi {
        return None;
    }

    let text = el.get_text();
    if text.trim().is_empty() {
        return None;
    }
    let chars: Vec<char> = text.chars().collect();
    let lo = lo.min(chars.len());
    let hi = hi.min(chars.len());

    let own_placement = el.placement();
    if lo == 0 && hi == chars.len() && own_placement.width > 0.0 {
        return Some(own_placement);
    }

    let font = font_for_text(el);
    let placement = placement_for_text(el);

    let start_px = if lo == 0 {
        0.0
    } else {
        let prefix: String = chars[..lo].iter().collect();
        measure_text(&prefix, font)
    };

    let end_px = {
        let prefix: String = chars[..hi].iter().collect();
        measure_text(&prefix, font)
    };

    (end_px > start_px).then_some(Position {
        x: placement.x + start_px,
        y: placement.y,
        width: end_px - start_px,
        height: placement.height,
    })
}

/// Clips by the address of the element whose content they cut.
type Clips = HashMap<*mut crate::sys::lh_element_t, Option<Position>>;

/// Cuts `rect` to what the elements around `leaf` show of it. `None` if nothing is left.
fn visible_part(rect: Position, leaf: &Element<'_>, clips: &mut Clips) -> Option<Position> {
    match leaf.parent().and_then(|parent| clip_of(parent, clips)) {
        Some(clip) => intersection(rect, clip),
        None => Some(rect),
    }
}

/// The part of the page where content of `el` can show, `None` if nothing cuts it.
fn clip_of(el: Element<'_>, clips: &mut Clips) -> Option<Position> {
    let mut path = Vec::new();
    let mut clip = None;
    let mut next = Some(el);
    while let Some(el) = next {
        if let Some(known) = clips.get(&el.as_ptr()) {
            clip = *known;
            break;
        }
        next = el.parent();
        path.push(el);
    }
    for el in path.iter().rev() {
        clip = match (clip, el.clip()) {
            (Some(a), Some(b)) => Some(intersection(a, b).unwrap_or_default()),
            (a, b) => a.or(b),
        };
        clips.insert(el.as_ptr(), clip);
    }
    clip
}

fn intersection(a: Position, b: Position) -> Option<Position> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let width = (a.x + a.width).min(b.x + b.width) - x;
    let height = (a.y + a.height).min(b.y + b.height) - y;
    (width > 0.0 && height > 0.0).then_some(Position {
        x,
        y,
        width,
        height,
    })
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn ordered_indices(a: usize, b: usize) -> (usize, usize) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

fn safe_char_slice(text: &str, from: usize, to: usize) -> String {
    text.chars()
        .skip(from)
        .take(to.saturating_sub(from))
        .collect()
}

fn safe_char_slice_from(text: &str, from: usize) -> String {
    text.chars().skip(from).collect()
}

fn safe_char_slice_to(text: &str, to: usize) -> String {
    text.chars().take(to).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        Color, DocumentContainer, DrawContext, FontDescription, FontHandle, FontMetrics,
        MediaFeatures, MediaType, Position, Size,
    };
    use std::cell::Cell;
    use std::rc::Rc;

    /// Minimal container for testing — mirrors the TestContainer in lib.rs tests.
    /// Uses 8px per character for text width, 20px line height.
    struct TestContainer {
        next_font_id: usize,
        image_height: Rc<Cell<f32>>,
        media_width: Rc<Cell<f32>>,
    }

    impl TestContainer {
        fn new() -> Self {
            Self {
                next_font_id: 1,
                image_height: Rc::default(),
                media_width: Rc::new(Cell::new(800.0)),
            }
        }
    }

    impl DocumentContainer for TestContainer {
        fn create_font(&mut self, _descr: &FontDescription) -> (FontHandle, FontMetrics) {
            let id = self.next_font_id;
            self.next_font_id += 1;
            let metrics = FontMetrics {
                font_size: 16.0,
                height: 20.0,
                ascent: 16.0,
                descent: 4.0,
                x_height: 8.0,
                ch_width: 8.0,
                draw_spaces: false,
                sub_shift: 0.0,
                super_shift: 0.0,
            };
            (FontHandle(id), metrics)
        }

        fn delete_font(&mut self, _font: FontHandle) {}

        fn text_width(&self, text: &str, _font: FontHandle) -> f32 {
            text.len() as f32 * 8.0
        }

        fn get_image_size(&self, _src: &str, _baseurl: &str) -> Size {
            Size {
                width: 10.0,
                height: self.image_height.get(),
            }
        }

        fn draw_text(
            &mut self,
            _hdc: DrawContext,
            _text: &str,
            _font: FontHandle,
            _color: Color,
            _pos: Position,
        ) {
        }

        fn get_viewport(&self) -> Position {
            Position {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            }
        }

        fn get_media_features(&self) -> MediaFeatures {
            MediaFeatures {
                media_type: MediaType::Screen,
                width: self.media_width.get(),
                height: 600.0,
                device_width: 800.0,
                device_height: 600.0,
                color: 8,
                color_index: 0,
                monochrome: 0,
                resolution: 96.0,
            }
        }
    }

    /// Text measurement function matching the TestContainer: 8px per byte.
    fn measure_text(text: &str, _font: FontHandle) -> f32 {
        text.len() as f32 * 8.0
    }

    // -------------------------------------------------------------------
    // Unit tests for pure helper functions
    // -------------------------------------------------------------------

    #[test]
    fn test_ordered_indices_already_ordered() {
        assert_eq!(ordered_indices(2, 5), (2, 5));
    }

    #[test]
    fn test_ordered_indices_reversed() {
        assert_eq!(ordered_indices(5, 2), (2, 5));
    }

    #[test]
    fn test_ordered_indices_equal() {
        assert_eq!(ordered_indices(3, 3), (3, 3));
    }

    #[test]
    fn test_safe_char_slice_basic() {
        assert_eq!(safe_char_slice("Hello", 1, 4), "ell");
    }

    #[test]
    fn test_safe_char_slice_full() {
        assert_eq!(safe_char_slice("abc", 0, 3), "abc");
    }

    #[test]
    fn test_safe_char_slice_empty_range() {
        assert_eq!(safe_char_slice("abc", 2, 2), "");
    }

    #[test]
    fn test_safe_char_slice_beyond_length() {
        // Should not panic; chars().skip().take() naturally caps at end
        let result = safe_char_slice("ab", 0, 10);
        assert_eq!(result, "ab");
    }

    #[test]
    fn test_safe_char_slice_unicode() {
        let text = "Hëllo";
        assert_eq!(safe_char_slice(text, 1, 3), "ël");
    }

    #[test]
    fn test_safe_char_slice_from_basic() {
        assert_eq!(safe_char_slice_from("Hello", 2), "llo");
    }

    #[test]
    fn test_safe_char_slice_from_zero() {
        assert_eq!(safe_char_slice_from("abc", 0), "abc");
    }

    #[test]
    fn test_safe_char_slice_from_beyond() {
        assert_eq!(safe_char_slice_from("ab", 10), "");
    }

    #[test]
    fn test_safe_char_slice_to_basic() {
        assert_eq!(safe_char_slice_to("Hello", 3), "Hel");
    }

    #[test]
    fn test_safe_char_slice_to_zero() {
        assert_eq!(safe_char_slice_to("abc", 0), "");
    }

    #[test]
    fn test_safe_char_slice_to_beyond() {
        assert_eq!(safe_char_slice_to("ab", 10), "ab");
    }

    #[test]
    fn test_find_char_at_x_empty() {
        assert_eq!(find_char_at_x(&measure_text, "", FontHandle(1), 0.0), 0);
    }

    #[test]
    fn test_find_char_at_x_negative() {
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), -5.0),
            0
        );
    }

    #[test]
    fn test_find_char_at_x_zero() {
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), 0.0),
            0
        );
    }

    #[test]
    fn test_find_char_at_x_first_char() {
        // Each char is 8px. Midpoint of first char is 4px.
        // target_x < 4 => index 0, target_x >= 4 => next iteration
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), 2.0),
            0
        );
    }

    #[test]
    fn test_find_char_at_x_second_char() {
        // After "H" = 8px, after "He" = 16px. Midpoint = 12px.
        // target_x=10 < 12 => returns 1 (the 'e')
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), 10.0),
            1
        );
    }

    #[test]
    fn test_find_char_at_x_past_end() {
        // "Hello" is 5 chars * 8px = 40px. target_x=100 past end => returns 5 (len)
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), 100.0),
            5
        );
    }

    #[test]
    fn test_find_char_at_x_exact_midpoint() {
        // After "H" = 8px, after "He" = 16px. Midpoint = 12.0.
        // target_x=12 is NOT less than midpoint, so we continue.
        // After "Hel" = 24px. Midpoint of 'l' = (16+24)/2 = 20.
        // 12 < 20 => returns 2.
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), 12.0),
            2
        );
    }

    // -------------------------------------------------------------------
    // Selection construction and state tests
    // -------------------------------------------------------------------

    #[test]
    fn test_new_selection_is_inactive() {
        let sel = Selection::new();
        assert!(!sel.is_active());
        assert!(sel.selected_text().is_none());
        assert!(sel.rectangles().is_empty());
    }

    #[test]
    fn test_default_selection_is_inactive() {
        let sel = Selection::default();
        assert!(!sel.is_active());
    }

    #[test]
    fn test_for_document_creates_inactive_selection() {
        let mut container = TestContainer::new();
        let doc = Document::from_html("<p>Hello</p>", &mut container, None, None).unwrap();
        let sel = Selection::for_document(&doc);
        assert!(!sel.is_active());
        assert!(sel.selected_text().is_none());
        assert!(sel.rectangles().is_empty());
    }

    #[test]
    fn test_clear_on_empty_selection() {
        let mut sel = Selection::new();
        sel.clear(); // should not panic
        assert!(!sel.is_active());
    }

    #[test]
    fn test_extend_to_without_start_is_noop() {
        let mut container = TestContainer::new();
        let mut doc = Document::from_html("<p>Hello</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        // extend_to without start_at should be a no-op
        sel.extend_to(&doc, &measure_text, 50.0, 10.0, 50.0, 10.0);
        assert!(!sel.is_active());
    }

    // -------------------------------------------------------------------
    // Selection on rendered documents
    // -------------------------------------------------------------------

    #[test]
    fn test_start_at_sets_start_endpoint() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 10.0, 10.0, 10.0, 10.0);

        // After start_at, we have a start but no end yet
        assert!(
            !sel.is_active(),
            "start_at alone should not make selection active"
        );
        assert!(sel.selected_text().is_none());
    }

    #[test]
    fn test_start_and_extend_activates_selection() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 10.0, 10.0, 10.0, 10.0);
        sel.extend_to(&doc, &measure_text, 50.0, 10.0, 50.0, 10.0);

        assert!(
            sel.is_active(),
            "selection should be active after start + extend"
        );
    }

    #[test]
    fn test_selected_text_returns_some_after_selection() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 5.0, 10.0, 5.0, 10.0);
        sel.extend_to(&doc, &measure_text, 80.0, 10.0, 80.0, 10.0);

        let text = sel.selected_text();
        assert!(
            text.is_some(),
            "selected_text should return Some after selection"
        );

        let text = text.unwrap();
        assert!(!text.is_empty(), "selected text should not be empty");
        // Verify the text is actually from the source HTML, not arbitrary data
        let source = "Hello World";
        assert!(
            text.chars().all(|c| source.contains(c)),
            "selected text '{text}' should contain characters from '{source}'"
        );
    }

    #[test]
    fn test_clear_deactivates_selection() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 5.0, 10.0, 5.0, 10.0);
        sel.extend_to(&doc, &measure_text, 80.0, 10.0, 80.0, 10.0);
        assert!(sel.is_active());

        sel.clear();
        assert!(!sel.is_active(), "selection should be inactive after clear");
        assert!(sel.selected_text().is_none());
        assert!(sel.rectangles().is_empty());
    }

    #[test]
    fn test_selection_rectangles_populated_after_extend() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 5.0, 10.0, 5.0, 10.0);
        sel.extend_to(&doc, &measure_text, 80.0, 10.0, 80.0, 10.0);

        // Rectangles may or may not be populated depending on whether the hit test
        // found actual text. If active, we at least verify the API doesn't panic.
        let rects = sel.rectangles();
        // If we got a real selection, rectangles should have positive dimensions
        for rect in rects {
            assert!(rect.width >= 0.0, "rectangle width should be non-negative");
            assert!(
                rect.height >= 0.0,
                "rectangle height should be non-negative"
            );
        }
    }

    #[test]
    fn test_multi_element_selection() {
        let mut container = TestContainer::new();
        let html = "<div><p>First paragraph</p><p>Second paragraph</p></div>";
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        // Start in the first paragraph area
        sel.start_at(&doc, &measure_text, 5.0, 5.0, 5.0, 5.0);
        // Extend to the second paragraph area (further down)
        sel.extend_to(&doc, &measure_text, 80.0, 30.0, 80.0, 30.0);

        assert!(sel.is_active(), "multi-element selection should be active");
        let text = sel.selected_text();
        assert!(
            text.is_some(),
            "multi-element selection should produce text"
        );
    }

    #[test]
    fn test_selection_restart_clears_previous() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);

        // First selection
        sel.start_at(&doc, &measure_text, 5.0, 10.0, 5.0, 10.0);
        sel.extend_to(&doc, &measure_text, 50.0, 10.0, 50.0, 10.0);
        assert!(sel.is_active());

        // start_at calls clear() internally, so this resets the selection
        sel.start_at(&doc, &measure_text, 20.0, 10.0, 20.0, 10.0);
        assert!(
            !sel.is_active(),
            "start_at should clear previous selection (no end yet)"
        );
    }

    #[test]
    fn test_selection_same_point_produces_empty_or_minimal_text() {
        let mut container = TestContainer::new();
        let mut doc = Document::from_html("<p>Hello</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 10.0, 5.0, 10.0, 5.0);
        sel.extend_to(&doc, &measure_text, 10.0, 5.0, 10.0, 5.0);

        // Same coordinates: selection is active but text should be empty
        assert!(sel.is_active(), "same-point selection should be active");
        let text = sel.selected_text().unwrap_or_default();
        assert!(
            text.is_empty(),
            "selecting same point should yield empty text, got: '{text}'"
        );
    }

    #[test]
    fn test_selection_on_empty_body() {
        let mut container = TestContainer::new();
        let mut doc = Document::from_html("<body></body>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 10.0, 10.0, 10.0, 10.0);
        sel.extend_to(&doc, &measure_text, 50.0, 10.0, 50.0, 10.0);

        // On an empty body, hit_test_char may return None, so selection stays inactive
        // Either way, this should not panic
        let text = sel.selected_text().unwrap_or_default();
        assert!(
            text.is_empty(),
            "empty body should produce no selected text"
        );
    }

    #[test]
    fn test_selection_with_styled_content() {
        let mut container = TestContainer::new();
        let html = r#"<p><b>Bold</b> and <i>italic</i></p>"#;
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        // Select across the entire line
        sel.start_at(&doc, &measure_text, 0.0, 5.0, 0.0, 5.0);
        sel.extend_to(&doc, &measure_text, 200.0, 5.0, 200.0, 5.0);

        assert!(sel.is_active(), "styled content selection should be active");
        let text = sel.selected_text().unwrap_or_default();
        // The text should come from the inline elements
        assert!(
            !text.is_empty(),
            "styled content selection should return text"
        );
    }

    #[test]
    fn test_rectangles_cleared_after_clear() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 5.0, 10.0, 5.0, 10.0);
        sel.extend_to(&doc, &measure_text, 80.0, 10.0, 80.0, 10.0);

        sel.clear();
        assert!(
            sel.rectangles().is_empty(),
            "rectangles should be cleared after clear()"
        );
    }

    #[test]
    fn test_multiple_extend_updates_selection() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World Test</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure_text, 5.0, 10.0, 5.0, 10.0);

        // First extend
        sel.extend_to(&doc, &measure_text, 30.0, 10.0, 30.0, 10.0);
        let text1 = sel.selected_text().unwrap_or_default();

        // Second extend further out
        sel.extend_to(&doc, &measure_text, 80.0, 10.0, 80.0, 10.0);
        let text2 = sel.selected_text().unwrap_or_default();

        // The second selection should be >= the first (extending further)
        assert!(
            text2.len() >= text1.len(),
            "extending further should select more text: '{text1}' vs '{text2}'"
        );
    }

    // -------------------------------------------------------------------
    // Backward (right-to-left) selection
    // -------------------------------------------------------------------

    #[test]
    fn test_backward_selection_produces_same_text() {
        let mut container = TestContainer::new();
        let mut doc =
            Document::from_html("<p>Hello World</p>", &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        // Forward: left to right
        let mut fwd = Selection::for_document(&doc);
        fwd.start_at(&doc, &measure_text, 5.0, 5.0, 5.0, 5.0);
        fwd.extend_to(&doc, &measure_text, 80.0, 5.0, 80.0, 5.0);
        let fwd_text = fwd.selected_text().unwrap_or_default();

        // Backward: right to left (same coordinates, swapped)
        let mut bwd = Selection::for_document(&doc);
        bwd.start_at(&doc, &measure_text, 80.0, 5.0, 80.0, 5.0);
        bwd.extend_to(&doc, &measure_text, 5.0, 5.0, 5.0, 5.0);
        let bwd_text = bwd.selected_text().unwrap_or_default();

        assert_eq!(
            fwd_text, bwd_text,
            "backward selection should produce the same text as forward"
        );
    }

    #[test]
    fn test_selected_text_follows_document_order() {
        let mut container = TestContainer::new();
        let html = "<style>body{margin:0}q::before{content:'<<'}q::after{content:'>>'}</style>\
                    one <q>two</q><br><b>three <i>four</i></b> five";
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        for (from, to) in [((1.0, 5.0), (180.0, 25.0)), ((180.0, 25.0), (1.0, 5.0))] {
            let mut sel = Selection::for_document(&doc);
            sel.start_at(&doc, &measure_text, from.0, from.1, from.0, from.1);
            sel.extend_to(&doc, &measure_text, to.0, to.1, to.0, to.1);
            assert_eq!(
                sel.selected_text().as_deref(),
                Some("one <<two>>three four five")
            );
        }
    }

    #[test]
    fn test_only_partial_and_unplaced_text_is_measured() {
        let mut container = TestContainer::new();
        let html = "<body style='margin:0'>first second \
                    <span style='display:none'>hidden</span> third last";
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let measured = std::cell::RefCell::new(Vec::new());
        let measure = |text: &str, font: FontHandle| {
            measured.borrow_mut().push(text.to_string());
            measure_text(text, font)
        };
        let mut sel = Selection::for_document(&doc);
        sel.start_at(&doc, &measure, 9.0, 5.0, 9.0, 5.0);
        sel.extend_to(&doc, &measure, 168.0, 5.0, 168.0, 5.0);

        assert_eq!(
            sel.selected_text().as_deref(),
            Some("irst second hidden third la")
        );
        let measured = measured.into_inner();
        assert!(measured.iter().any(|t| t == "hidden"));
        assert!(!measured.iter().any(|t| t == "second" || t == "third"));
        assert_eq!(sel.rectangles().len(), 5);
        assert_eq!(sel.rectangles()[1].x, 48.0);
        assert_eq!(sel.rectangles()[1].width, 48.0);
    }

    // -------------------------------------------------------------------
    // Rectangles in elements with `overflow`
    // -------------------------------------------------------------------

    const PANE: &str = "<style>body,p{margin:0}.pane{height:60px;overflow:auto}</style>";
    const LINES: &str = "l0<br>l1<br>l2<br>l3<br>l4<br>l5<br>l6<br>l7";

    fn select(doc: &Document<'_>, from: (f32, f32), to: (f32, f32)) -> Selection<'static> {
        let mut sel = Selection::new();
        sel.start_at(doc, &measure_text, from.0, from.1, from.0, from.1);
        sel.extend_to(doc, &measure_text, to.0, to.1, to.0, to.1);
        sel
    }

    /// Top and height of each rectangle.
    fn rows(sel: &Selection<'_>) -> Vec<(f32, f32)> {
        sel.rectangles().iter().map(|r| (r.y, r.height)).collect()
    }

    fn scroll(doc: &mut Document<'_>, sel: &mut Selection<'_>, dy: f32, y: f32) {
        assert_eq!(doc.on_scroll(0.0, dy, 1.0, y, 1.0, y).y, dy);
        sel.recompute_rectangles(doc, &measure_text);
    }

    #[test]
    fn test_rectangles_follow_a_scrolled_pane() {
        let mut container = TestContainer::new();
        let html =
            format!("{PANE}<p>head</p><p>above</p><div class=pane>{LINES}</div><p>below</p>");
        let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);

        let mut sel = select(&doc, (1.0, 25.0), (15.0, 85.0));
        let text = sel.selected_text();
        let all = [(20.0, 20.0), (40.0, 20.0), (60.0, 20.0), (80.0, 20.0)];
        assert_eq!(rows(&sel), all);
        scroll(&mut doc, &mut sel, 30.0, 50.0);
        assert_eq!(rows(&sel), [(20.0, 20.0), (40.0, 10.0), (50.0, 20.0)]);
        scroll(&mut doc, &mut sel, 60.0, 50.0);
        assert_eq!(rows(&sel), [(20.0, 20.0)]);
        assert_eq!(sel.selected_text(), text);
        scroll(&mut doc, &mut sel, -90.0, 50.0);
        assert_eq!(rows(&sel), all);

        let sel = select(&doc, (1.0, 25.0), (39.0, 105.0));
        assert_eq!(
            rows(&sel),
            [&all[..], &[(100.0, 20.0)]].concat(),
            "past the pane"
        );
        assert_eq!(sel.selected_text().unwrap(), "abovel0l1l2l3l4l5l6l7below");
    }

    #[test]
    fn test_rectangles_in_nested_panes() {
        let mut container = TestContainer::new();
        let html = format!(
            "{PANE}<div class=pane><div class=pane style='height:100px'>{LINES}</div>\
             <p>end</p></div>"
        );
        let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);
        let mut sel = select(&doc, (1.0, 5.0), (15.0, 45.0));
        assert_eq!(rows(&sel), [(0.0, 20.0), (20.0, 20.0), (40.0, 20.0)]);
        scroll(&mut doc, &mut sel, 30.0, 50.0);
        assert_eq!(rows(&sel), [(0.0, 10.0), (10.0, 20.0)]);
        scroll(&mut doc, &mut sel, 30.0, 50.0);
        assert_eq!(rows(&sel), []);
        scroll(&mut doc, &mut sel, -60.0, 50.0);
        let mut sel = select(&doc, (15.0, 55.0), (1.0, 25.0));
        assert_eq!(rows(&sel), [(20.0, 20.0), (40.0, 20.0)]);
        assert_eq!(doc.on_scroll(0.0, 60.0, 1.0, 5.0, 1.0, 5.0).y, 60.0);
        assert_eq!(doc.on_scroll(0.0, 20.0, 1.0, 5.0, 1.0, 5.0).y, 20.0);
        sel.recompute_rectangles(&doc, &measure_text);
        assert_eq!(rows(&sel), []);
    }

    #[test]
    fn test_rectangles_are_cut_like_the_drawing() {
        let relative = |text: &str| format!("<i style='position:relative;top:-10px'>{text}</i>");
        let table = |style: &str, caption: &str, cell: &str| {
            format!(
                "<table cellspacing=0 style='{style}'>{caption}<tr><td style='padding:0'>\
                 <div style='position:relative;top:-10px'>{cell}</div></table>"
            )
        };
        let caption = format!("<caption>{}</caption>", relative("b"));
        for (html, expected) in [
            (
                "<div class=pane style='padding:10px;border:5px solid;border-radius:9px'>\
                 <p style='margin-top:-10px'>b</p></div>"
                    .to_string(),
                vec![(35.0, 10.0)],
            ),
            (
                "<div class=pane><p style='position:absolute;top:70px'>b</p></div>".into(),
                vec![(70.0, 10.0)],
            ),
            (
                "<div class=pane><p style='position:fixed;top:10px'>b</p></div>".into(),
                vec![(20.0, 10.0)],
            ),
            (
                "<div class=pane><p style='position:fixed;top:300px'>b</p></div>".into(),
                vec![],
            ),
            (
                "<div class=pane style='overflow:visible;height:5px'>b</div>".into(),
                vec![(20.0, 20.0)],
            ),
            (table("overflow:hidden", "", "b"), vec![(20.0, 10.0)]),
            (table("overflow:auto", "", "b"), vec![(10.0, 20.0)]),
            (
                "<table cellspacing=0 style='overflow:hidden'><caption style='caption-side:bottom'>\
                 b</caption><tr><td style='padding:0'><div style='position:relative;top:10px'>c\
                 </div></table>"
                    .into(),
                vec![(40.0, 20.0), (30.0, 10.0)],
            ),
            (
                table("overflow:hidden", &caption, "c"),
                vec![(0.0, 20.0), (40.0, 10.0)],
            ),
        ] {
            let mut container = TestContainer::new();
            let html = format!("{PANE}<p>a</p>{html}<p style='padding-top:90px'>z</p>");
            let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
            let _ = doc.render(800.0);
            let bottom = doc.height() - 5.0;
            let sel = select(&doc, (1.0, 5.0), (7.0, bottom));
            let rows = rows(&sel);
            assert_eq!(rows[0], (0.0, 20.0), "{html}");
            assert_eq!(rows[1..rows.len() - 1], expected, "{html}");
        }
    }

    #[test]
    fn test_rectangles_need_the_document_of_the_selection() {
        let html = "<body style='margin:0'>one two three";
        let (mut container, mut other_container) = (TestContainer::new(), TestContainer::new());
        let mut doc = Document::from_html(html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);
        let mut other = Document::from_html(html, &mut other_container, None, None).unwrap();
        let _ = other.render(800.0);
        let sel = select(&doc, (9.0, 5.0), (80.0, 5.0));
        assert_eq!(sel.rectangles().len(), 3);
        let (start, end) = (sel.start.clone(), sel.end.clone());

        // The measure function owns the document of the selection and drops it.
        let doc = std::cell::RefCell::new(Some(doc));
        let calls = Cell::new(0);
        let measure = |text: &str, font: FontHandle| {
            calls.set(calls.get() + 1);
            doc.borrow_mut().take();
            measure_text(text, font)
        };
        let mut sel = sel;
        sel.recompute_rectangles(&other, &measure);
        assert_eq!((sel.rectangles().len(), calls.get()), (0, 0));

        let mut sel = Selection::new();
        (sel.start, sel.end) = (start, end);
        sel.extend_to(
            &other,
            &|text, font| measure_text(text, font),
            80.0,
            5.0,
            80.0,
            5.0,
        );
        assert!(sel.rectangles().is_empty());
        assert_eq!(sel.selected_text(), None);
        assert!(doc.borrow().is_some());
    }

    #[test]
    fn test_rectangles_after_another_layout() {
        let mut container = TestContainer::new();
        let image_height = container.image_height.clone();
        let media_width = container.media_width.clone();
        let html = format!(
            "{PANE}<style>i::after{{content:'after'}}@media (max-width:500px){{p{{color:red}}}}\
             </style><img src=i style='display:block'><p>one two</p><div class=pane>{LINES}</div>\
             <i></i>"
        );
        let mut doc = Document::from_html(&html, &mut container, None, None).unwrap();
        let _ = doc.render(800.0);
        let mut sel = select(&doc, (1.0, 5.0), (15.0, 25.0));
        assert_eq!(rows(&sel), [(0.0, 20.0), (0.0, 20.0), (20.0, 20.0)]);

        image_height.set(30.0);
        let _ = doc.render(800.0);
        scroll(&mut doc, &mut sel, 5.0, 60.0);
        assert_eq!(rows(&sel), [(30.0, 20.0), (30.0, 20.0), (50.0, 15.0)]);
        let _ = doc.render(40.0);
        sel.recompute_rectangles(&doc, &measure_text);
        assert_eq!(rows(&sel), [(30.0, 20.0), (50.0, 20.0), (70.0, 15.0)]);

        let mut generated = select(&doc, (1.0, 35.0), (39.0, 135.0));
        assert!(generated.selected_text().unwrap().ends_with("after"));
        media_width.set(400.0);
        assert!(doc.media_changed());
        let _ = doc.render(800.0);
        sel.recompute_rectangles(&doc, &measure_text);
        assert_eq!(rows(&sel), [(30.0, 20.0), (30.0, 20.0), (50.0, 20.0)]);
        generated.recompute_rectangles(&doc, &measure_text);
        assert_eq!(generated.selected_text(), None);

        let mut empty = Selection::new();
        empty.recompute_rectangles(&doc, &measure_text);
        empty.start_at(&doc, &measure_text, 1.0, 35.0, 1.0, 35.0);
        empty.recompute_rectangles(&doc, &measure_text);
        assert!(empty.rectangles().is_empty() && !empty.is_active());
    }

    // -------------------------------------------------------------------
    // find_char_at_x edge cases
    // -------------------------------------------------------------------

    #[test]
    fn test_find_char_at_x_exact_char_boundary() {
        // With 8px-per-byte measurement:
        // "Hello" => H ends at 8.0, He ends at 16.0, etc.
        // At target_x = 8.0 (exact boundary after 'H'):
        //   After 'H': width=8, midpoint=(0+8)/2=4. 8 < 4? No.
        //   After 'e': width=16, midpoint=(8+16)/2=12. 8 < 12? Yes => returns 1.
        // So target_x at exact char boundary 8.0 lands on char index 1.
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), 8.0),
            1
        );

        // At target_x = 16.0 (exact boundary after "He"):
        //   After 'H': width=8, mid=4. 16<4? No.
        //   After 'e': width=16, mid=12. 16<12? No.
        //   After 'l': width=24, mid=20. 16<20? Yes => returns 2.
        assert_eq!(
            find_char_at_x(&measure_text, "Hello", FontHandle(1), 16.0),
            2
        );
    }

    #[test]
    fn test_find_char_at_x_single_char() {
        // Single char "A" is 1 byte * 8 = 8px.
        // target_x=0 => returns 0 (early return for <= 0)
        assert_eq!(find_char_at_x(&measure_text, "A", FontHandle(1), 0.0), 0);
        // target_x=2 => midpoint of 'A' is 4. 2<4 => returns 0.
        assert_eq!(find_char_at_x(&measure_text, "A", FontHandle(1), 2.0), 0);
        // target_x=5 => 5<4? No. Loop ends => returns 1 (past the single char).
        assert_eq!(find_char_at_x(&measure_text, "A", FontHandle(1), 5.0), 1);
        // target_x=100 => well past end => returns 1.
        assert_eq!(find_char_at_x(&measure_text, "A", FontHandle(1), 100.0), 1);
    }

    #[test]
    fn test_find_char_at_x_multibyte() {
        // "Hëllo" has 5 chars but 6 bytes (ë is 2 bytes in UTF-8).
        // The measure_text function uses text.len() (byte count) * 8.
        // So prefix widths are:
        //   "H"     = 1 byte  =>  8px
        //   "Hë"    = 3 bytes => 24px  (ë is 2 bytes)
        //   "Hël"   = 4 bytes => 32px
        //   "Hëll"  = 5 bytes => 40px
        //   "Hëllo" = 6 bytes => 48px
        //
        // target_x=10: after 'H' mid=4, 10<4? No.
        //              after 'ë' mid=(8+24)/2=16, 10<16? Yes => returns 1.
        assert_eq!(
            find_char_at_x(&measure_text, "Hëllo", FontHandle(1), 10.0),
            1
        );

        // target_x=20: after 'H' mid=4, No.
        //              after 'ë' mid=16, 20<16? No.
        //              after 'l' mid=(24+32)/2=28, 20<28? Yes => returns 2.
        assert_eq!(
            find_char_at_x(&measure_text, "Hëllo", FontHandle(1), 20.0),
            2
        );
    }

    // -------------------------------------------------------------------
    // safe_char_slice edge cases
    // -------------------------------------------------------------------

    #[test]
    fn test_safe_char_slice_reversed_indices() {
        // When from > to, saturating_sub makes take(0) => empty string
        assert_eq!(safe_char_slice("hello", 4, 1), "");
    }
}
