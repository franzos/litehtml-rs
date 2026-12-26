//! Pixel buffer rendering backend using `tiny-skia` for drawing and
//! `cosmic-text` for font shaping and glyph rasterization.
//!
//! Gated behind the `pixbuf` feature flag.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::io::Cursor;
use std::panic::catch_unwind;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, OnceLock};

use cosmic_text::fontdb::{Database, FaceInfo, Query, Source, ID};
use cosmic_text::skrifa::{FontRef, MetadataProvider, Tag};
use cosmic_text::{
    Attrs, AttrsOwned, Buffer, CacheKey, Fallback, Family, Font, FontSystem, Metrics,
    PhysicalGlyph, Placement, PlatformFallback, Shaping, Stretch, Style, SwashCache, SwashContent,
    SwashImage, Weight,
};
use image::{imageops, DynamicImage, ImageBuffer, ImageDecoder, ImageReader, Limits, Rgba};
use log::debug;
use swash::text::Codepoint;
use tiny_skia::{
    ColorU8, FillRule, FilterQuality, GradientStop, IntRect, IntSize, Mask, Paint, Path,
    PathBuilder, Pattern, Pixmap, PixmapRef, Point, PremultipliedColorU8, Rect, Shader, SpreadMode,
    Stroke, StrokeDash, Transform,
};
use unicode_script::Script;

use crate::{
    BackgroundLayer, BackgroundRepeat, BorderRadiuses, BorderStyle, Borders, Color, ColorPoint,
    ConicGradient, DecorationThickness, DocumentContainer, DrawContext, FontDescription,
    FontHandle, FontMetrics, FontStyle, LinearGradient, ListMarker, ListStyleType, MediaFeatures,
    MediaType, Position, RadialGradient, Size, TextDecorationLine, TextTransform,
};

const MAX_IMAGE_SIDE: u32 = 16_384;
const MAX_IMAGE_BYTES: u64 = 256 * 1024 * 1024;
/// Decoded size of all images in a container.
const MAX_TOTAL_IMAGE_BYTES: u64 = 512 * 1024 * 1024;

/// tiny-skia compares every stop for each pixel, so gradients with more are painted by `color_at`.
const MAX_SHADER_STOPS: usize = 64;

/// tiny-skia paints pixmaps with a longer side in tiles.
const MAX_TILE_SIDE: u32 = 8191;

/// How many times backgrounds that aren't an opaque color can cover the document, or 1 million
/// pixels if it's smaller, per `Document::draw`. Once it's reached, no more of them are painted.
const MAX_BACKGROUND_COVERS: u64 = 16;

/// Font sizes are limited to this many logical pixels, in layout and drawing.
const MAX_FONT_SIZE: f32 = 2000.0;

/// For the shaped texts of a thread, and again for its glyph images. When full, they start over.
const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Counted for each cached text and image in addition to its data.
const CACHE_ENTRY_BYTES: usize = 256;

/// Names of a CSS family list that are looked up for each font.
const MAX_FAMILIES: usize = 100;

/// Installed families that stand in for the generic ones, in order of preference.
const GENERIC_FAMILIES: [(&str, &[&str]); 5] = [
    (
        "serif",
        &[
            "DejaVu Serif",
            "Noto Serif",
            "Liberation Serif",
            "Times New Roman",
            "Times",
        ],
    ),
    (
        "sans-serif",
        &[
            "Open Sans",
            "Noto Sans",
            "DejaVu Sans",
            "Liberation Sans",
            "Arial",
            "Helvetica",
        ],
    ),
    (
        "monospace",
        &[
            "Noto Sans Mono",
            "DejaVu Sans Mono",
            "Liberation Mono",
            "Consolas",
            "Menlo",
            "Courier New",
        ],
    ),
    ("cursive", &["Comic Sans MS", "Apple Chancery"]),
    ("fantasy", &["Impact", "Papyrus"]),
];

static INSTALLED: LazyLock<Fonts> = LazyLock::new(|| {
    let (locale, db) = FontSystem::new().into_locale_and_db();
    Fonts::new(locale, map_files(&db))
});

thread_local! {
    static FONT_LIBRARY: Rc<RefCell<FontLibrary>> =
        Rc::new(RefCell::new(FontLibrary::new(&INSTALLED)));
    /// Counts up to `max_background_pixels`.
    static BACKGROUND_PIXELS: Cell<u64> = const { Cell::new(0) };
    /// Counts up to `max_background_pixels` too. Past it, rounded clips are square.
    static ROUNDED_CLIP_PIXELS: Cell<u64> = const { Cell::new(0) };
}

pub(crate) fn start_draw() {
    BACKGROUND_PIXELS.set(0);
    ROUNDED_CLIP_PIXELS.set(0);
}

/// Keep the font files mapped, since cosmic-text reads most of them for each new weight.
fn map_files(db: &Database) -> Database {
    let mut mapped = Database::new();
    let faces: Vec<_> = db.faces().collect();
    let same_file = |a: &&FaceInfo, b: &&FaceInfo| match (&a.source, &b.source) {
        (Source::File(a), Source::File(b)) => a == b,
        _ => false,
    };
    // One database per file, because sharing a file goes through all faces of its database.
    for faces in faces.chunk_by(same_file) {
        let mut file = Database::new();
        let ids: Vec<_> = faces
            .iter()
            .map(|face| file.push_face_info((*face).clone()))
            .collect();
        // SAFETY: font files aren't changed in place. cosmic-text relies on the same.
        unsafe {
            file.make_shared_face_data(ids[0]);
        }
        for face in file.faces() {
            mapped.push_face_info(face.clone());
        }
    }
    mapped
}

struct Fonts {
    locale: String,
    db: Database,
    coverage: OnceLock<Coverage>,
}

/// The characters of all fonts.
struct Coverage {
    /// One bit per code point.
    chars: Vec<u64>,
    /// The families to try for a script. Each has characters that the ones before it lack.
    scripts: HashMap<Script, Vec<&'static str>>,
    /// The same for characters that aren't of a certain script.
    common: Vec<&'static str>,
    /// All families of `scripts` and `common`.
    families: Vec<&'static str>,
}

impl Fonts {
    fn new(locale: String, db: Database) -> Self {
        Self {
            locale,
            db,
            coverage: OnceLock::new(),
        }
    }

    fn coverage(&'static self) -> &'static Coverage {
        self.coverage.get_or_init(|| self.scan())
    }

    fn scan(&'static self) -> Coverage {
        let common = PlatformFallback.common_fallback();
        let forbidden = PlatformFallback.forbidden_fallback();
        let family = |face: &'static FaceInfo| face.families[0].0.as_str();
        let mut faces: Vec<_> = self.db.faces().collect();
        faces.retain(|face| !forbidden.contains(&family(face)));
        // In the order in which cosmic-text tries them for regular text.
        faces.sort_by_cached_key(|face| {
            let position = common.iter().position(|name| *name == family(face));
            (
                position.unwrap_or(common.len()),
                !face.post_script_name.contains("Emoji"),
                face.weight.0.abs_diff(Weight::NORMAL.0),
                face.stretch != Stretch::Normal,
                face.style != Style::Normal,
                face.id,
            )
        });

        let mut chars = vec![0; 0x11_0000 / 64];
        let mut scripts: HashMap<_, Vec<_>> = HashMap::new();
        for face in &faces {
            self.db.with_face_data(face.id, |data, index| {
                let font = FontRef::from_index(data, index).ok()?;
                for (code, _) in font.charmap().mappings() {
                    let Some(c) = char::from_u32(code) else {
                        continue;
                    };
                    let bits: &mut u64 = &mut chars[code as usize / 64];
                    let bit = 1 << (code % 64);
                    if *bits & bit != 0 {
                        continue;
                    }
                    *bits |= bit;
                    let script = Script::from(c);
                    let families = scripts
                        .entry(script)
                        .or_insert_with(|| self.preferred_families(script));
                    if families.last() != Some(&family(face)) {
                        families.push(family(face));
                    }
                }
                Some(())
            });
        }
        // cosmic-text only asks for the families of other scripts.
        let common = [
            Script::Common,
            Script::Inherited,
            Script::Latin,
            Script::Unknown,
        ];
        let in_order = |mut used: HashSet<&'static str>| {
            let names = faces.iter().map(|face| family(face));
            names.filter(|name| used.remove(name)).collect()
        };
        let of_common = common.iter().filter_map(|script| scripts.get(script));
        Coverage {
            common: in_order(of_common.flatten().copied().collect()),
            families: in_order(scripts.values().flatten().copied().collect()),
            chars,
            scripts,
        }
    }

    fn preferred_families(&self, script: Script) -> Vec<&'static str> {
        let mut families = PlatformFallback
            .script_fallback(script, &self.locale)
            .to_vec();
        families.retain(|name| self.db.faces().any(|face| face.families[0].0 == *name));
        families
    }
}

impl Coverage {
    fn has(&self, c: char) -> bool {
        self.chars[c as usize / 64] & 1 << (c as usize % 64) != 0
    }

    /// Whether a font has `c` or everything that cosmic-text can put it together from.
    fn can_draw(&self, c: char) -> bool {
        let parts = c.decompose();
        self.has(c)
            || !parts.chars().is_empty() && parts.chars().iter().all(|part| self.has(*part))
            || c == '\u{2011}' && self.has('\u{2010}')
    }
}

/// Characters that need no glyph.
fn is_invisible(c: char) -> bool {
    match c {
        '\u{1680}' => false,
        // The default ignorable ones, as defined by cosmic-text's shaper.
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{feff}' => true,
        '\u{17b4}'..='\u{17b5}' | '\u{180b}'..='\u{180e}' => true,
        '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' => true,
        '\u{fe00}'..='\u{fe0f}' | '\u{fff0}'..='\u{fff8}' => true,
        '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}' => true,
        _ => c.is_whitespace(),
    }
}

/// Names a font for every script. By itself, cosmic-text tries most of them one by one.
impl Fallback for &'static Fonts {
    fn common_fallback(&self) -> &[&'static str] {
        &self.coverage().common
    }

    fn forbidden_fallback(&self) -> &[&'static str] {
        PlatformFallback.forbidden_fallback()
    }

    fn script_fallback(&self, script: Script, _locale: &str) -> &[&'static str] {
        let families = self.coverage().scripts.get(&script);
        families.map_or(&[], Vec::as_slice)
    }
}

/// Smallest and largest weight of a variable font.
fn weight_axis(db: &Database, id: ID) -> Option<(f32, f32)> {
    db.with_face_data(id, |data, index| {
        let axes = FontRef::from_index(data, index).ok()?.axes();
        let axis = axes.get_by_tag(Tag::new(b"wght"))?;
        Some((axis.min_value(), axis.max_value()))
    })?
}

/// The installed fonts, shared by all containers of a thread.
struct FontLibrary {
    fonts: &'static Fonts,
    system: FontSystem,
    /// Weights and styles for which `system` has a face of every fallback family. While there are
    /// none, it doesn't use the fallback of `fonts`, which needs a scan.
    fallback_faces: HashSet<(Weight, Style)>,
    /// Lowercase family names, including the generic ones, to installed families.
    families: HashMap<String, String>,
    texts: HashMap<FontKey, HashMap<String, Rc<ShapedText>>>,
    text_bytes: usize,
    swash: SwashCache,
    images: HashMap<CacheKey, Option<Rc<SwashImage>>>,
    image_bytes: usize,
}

/// Face, weight, style and the bits of the size, which decide how a text is shaped.
type FontKey = (ID, Weight, Style, u32);

struct ShapedText {
    width: f32,
    glyphs: Vec<ShapedGlyph>,
}

struct ShapedGlyph {
    line_top: f32,
    x: f32,
    width: f32,
    physical: PhysicalGlyph,
}

impl FontLibrary {
    fn new(fonts: &'static Fonts) -> Self {
        let (locale, db) = (fonts.locale.clone(), fonts.db.clone());
        let system = FontSystem::new_with_locale_and_db(locale, db);
        let mut families = HashMap::new();
        for (name, _) in system.db().faces().flat_map(|face| &face.families) {
            families
                .entry(name.to_lowercase())
                .or_insert_with(|| name.clone());
        }
        for (generic, candidates) in GENERIC_FAMILIES {
            let installed = candidates
                .iter()
                .find_map(|name| families.get(&name.to_lowercase()));
            if let Some(name) = installed.cloned() {
                families.insert(generic.to_string(), name);
            }
        }
        // The last resort of `resolve`.
        if !families.contains_key("sans-serif") {
            let any = system
                .db()
                .faces()
                .map(|face| {
                    let emoji = face.post_script_name.contains("Emoji");
                    (emoji, face.monospaced, &face.families[0].0)
                })
                .min();
            if let Some((_, _, name)) = any {
                families.insert("sans-serif".to_string(), name.clone());
            }
        }
        Self {
            fonts,
            system,
            fallback_faces: HashSet::new(),
            families,
            texts: HashMap::new(),
            text_bytes: 0,
            swash: SwashCache::new(),
            images: HashMap::new(),
            image_bytes: 0,
        }
    }

    /// Pick the installed face closest to a CSS family list, weight and style.
    fn resolve(
        &mut self,
        family_list: &str,
        weight: u16,
        style: Style,
    ) -> Option<(AttrsOwned, Arc<Font>)> {
        let family = family_list
            .split(',')
            .take(MAX_FAMILIES)
            .chain(["sans-serif"])
            .find_map(|name| self.families.get(&name.trim().to_lowercase()))?;
        let closest = self.fonts.db.query(&Query {
            families: &[Family::Name(family)],
            weight: Weight(weight),
            stretch: Stretch::Normal,
            style,
        });
        closest
            .and_then(|id| self.load(id, weight, style))
            .or_else(|| {
                // Font files can disappear while the process runs.
                let mut ids = self.fonts.db.faces().map(|face| face.id);
                ids.find_map(|id| self.load(id, weight, style))
            })
    }

    fn load(&mut self, id: ID, weight: u16, style: Style) -> Option<(AttrsOwned, Arc<Font>)> {
        let db = &self.fonts.db;
        let face = db.face(id)?;
        let weight = match weight_axis(db, id) {
            // In steps of 100, because cosmic-text goes through all fonts once per weight.
            Some((min, max)) => {
                let weight = (f32::from(weight) / 100.0).round() * 100.0;
                Weight(weight.max(min).min(max) as u16)
            }
            None => face.weight,
        };
        let attrs = Attrs::new()
            .family(Family::Name(&face.families[0].0))
            .weight(weight)
            .stretch(face.stretch)
            .style(style);
        let attrs = AttrsOwned::new(&attrs);
        Some((attrs, self.system.get_font(id, weight)?))
    }

    /// Shape `text` as one line of unlimited width, or return `None` if nothing can be drawn.
    fn shape(&mut self, text: &str, font: &FontData) -> Option<Rc<ShapedText>> {
        let (attrs, face) = font.face.as_ref()?;
        let key = (*face, attrs.weight, attrs.style, font.size.to_bits());
        if let Some(shaped) = self.texts.get(&key).and_then(|texts| texts.get(text)) {
            return Some(Rc::clone(shaped));
        }

        let line_height = font.size * 1.2;
        let mut buffer = Buffer::new_empty(Metrics::new(font.size, line_height));
        buffer.set_size(None, Some(line_height));
        let drawn = self.prepare(text, *face, attrs);
        buffer.set_text(&drawn, &attrs.as_attrs(), Shaping::Advanced, None);
        buffer.shape_until_scroll(&mut self.system, false);
        let glyphs = buffer.layout_runs().flat_map(|run| {
            run.glyphs.iter().map(move |glyph| ShapedGlyph {
                line_top: run.line_top,
                x: glyph.x,
                width: glyph.w,
                physical: glyph.physical((0.0, 0.0), 1.0),
            })
        });
        let shaped = Rc::new(ShapedText {
            width: buffer.layout_runs().map(|run| run.line_w).sum(),
            glyphs: glyphs.collect(),
        });

        let bytes = CACHE_ENTRY_BYTES + text.len() + size_of_val(shaped.glyphs.as_slice());
        if self.text_bytes + bytes > MAX_CACHE_BYTES {
            self.texts.clear();
            self.text_bytes = 0;
        }
        if bytes <= MAX_CACHE_BYTES {
            self.text_bytes += bytes;
            let texts = self.texts.entry(key).or_default();
            texts.insert(text.to_string(), Rc::clone(&shaped));
        }
        Some(shaped)
    }

    /// Replace what can't be drawn, because cosmic-text would try all fonts for it.
    fn prepare(&mut self, text: &str, face: ID, attrs: &AttrsOwned) -> String {
        let Some(font) = self.system.get_font(face, attrs.weight) else {
            return text.to_string();
        };
        let charmap = font.as_swash().charmap();
        let mut needs_fallback = false;
        let mut previous = None;
        let replace = |c: char| {
            let base = previous.replace(c);
            match c {
                '\t' | '\n' | '\r' => c,
                '\u{2028}' | '\u{2029}' => '\u{200b}',
                _ if c.is_control() => '\u{200b}',
                _ if charmap.map(c) != 0 || is_invisible(c) => c,
                _ => {
                    needs_fallback = true;
                    let coverage = self.fonts.coverage();
                    let composed = base.and_then(|base| char::compose(base, c));
                    if coverage.can_draw(c) || composed.is_some_and(|c| coverage.can_draw(c)) {
                        c
                    } else {
                        char::REPLACEMENT_CHARACTER
                    }
                }
            }
        };
        let text = text.chars().map(replace).collect();
        let key = (attrs.weight, attrs.style);
        if needs_fallback && !self.fallback_faces.contains(&key) {
            if self.fallback_faces.is_empty() {
                let (locale, db) = (self.fonts.locale.clone(), self.fonts.db.clone());
                self.system =
                    FontSystem::new_with_locale_and_db_and_fallback(locale, db, self.fonts);
            }
            self.fallback_faces.insert(key);
            self.add_fallback_faces(attrs.weight, attrs.style);
        }
        text
    }

    /// cosmic-text skips fallback families without the weight, so add their closest face as such.
    fn add_fallback_faces(&mut self, weight: Weight, style: Style) {
        let db = self.system.db_mut();
        for family in &self.fonts.coverage().families {
            let closest = db.query(&Query {
                families: &[Family::Name(family)],
                weight,
                stretch: Stretch::Normal,
                style,
            });
            let Some(face) = closest.and_then(|id| db.face(id)) else {
                continue;
            };
            let has_weight = |(min, max)| (min..=max).contains(&f32::from(weight.0));
            if face.weight != weight && !weight_axis(db, face.id).is_some_and(has_weight) {
                let mut face = face.clone();
                face.weight = weight;
                db.push_face_info(face);
            }
        }
    }

    /// Width of `text` in physical pixels, an estimate if no font is installed.
    fn measure(&mut self, text: &str, font: &FontData) -> f32 {
        match self.shape(text, font) {
            Some(shaped) => shaped.width,
            None => text.chars().count() as f32 * font.size * 0.6,
        }
    }

    fn glyph_image(&mut self, key: CacheKey) -> Option<Rc<SwashImage>> {
        if let Some(image) = self.images.get(&key) {
            return image.clone();
        }
        let image = self.swash.get_image_uncached(&mut self.system, key);
        let image = image.map(Rc::new);
        let bytes = CACHE_ENTRY_BYTES + image.as_ref().map_or(0, |image| image.data.len());
        if self.image_bytes + bytes > MAX_CACHE_BYTES {
            self.images.clear();
            self.image_bytes = 0;
        }
        if bytes <= MAX_CACHE_BYTES {
            self.image_bytes += bytes;
            self.images.insert(key, image.clone());
        }
        image
    }
}

/// Zero means that no text is drawn.
fn limit_font_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(0.0, MAX_FONT_SIZE)
    } else {
        0.0
    }
}

/// Internal font data associated with a font handle. Sizes and offsets are in
/// physical pixels, `metrics` in logical ones.
struct FontData {
    /// `None` if the size isn't above zero or no font is installed.
    face: Option<(AttrsOwned, ID)>,
    size: f32,
    metrics: FontMetrics,
    decoration: Decoration,
}

/// Text decoration lines. Offsets go down from the baseline to the top of the line.
struct Decoration {
    lines: TextDecorationLine,
    color: Color,
    thickness: f32,
    underline: f32,
    line_through: f32,
}

/// A decoded image, followed by smaller versions that are each half the size of the one before.
struct ScaledImage {
    levels: Vec<Pixmap>,
}

impl ScaledImage {
    fn size(&self) -> Size {
        Size {
            width: self.levels[0].width() as f32,
            height: self.levels[0].height() as f32,
        }
    }

    fn bytes(&self) -> u64 {
        self.levels[0].data().len() as u64
    }

    /// The smallest version with at least `width` x `height` pixels.
    fn level(&mut self, width: f32, height: f32) -> PixmapRef<'_> {
        let mut index = 0;
        loop {
            let level = &self.levels[index];
            let half = |side: u32| side.div_ceil(2);
            let (w, h) = (half(level.width()), half(level.height()));
            let is_smaller = w < level.width() || h < level.height();
            if !is_smaller || (w as f32) < width || (h as f32) < height {
                break;
            }
            index += 1;
            if index == self.levels.len() {
                let Some(smaller) = shrink(level, w, h) else {
                    index -= 1;
                    break;
                };
                self.levels.push(smaller);
            }
        }
        self.levels[index].as_ref()
    }
}

/// Where the pixmap is in the document.
#[derive(Clone, Copy)]
struct View {
    scale: f32,
    /// The document's pixel in the top left corner, a whole number.
    x: f32,
    y: f32,
    /// Size of the whole document in physical pixels.
    full: (u32, u32),
}

impl View {
    /// From logical document coordinates to the pixmap.
    fn transform(self) -> Transform {
        Transform::from_row(self.scale, 0.0, 0.0, self.scale, -self.x, -self.y)
    }

    /// The same from physical ones. Applied last, so that a part rounds like the whole document.
    fn offset(self) -> Transform {
        Transform::from_translate(-self.x, -self.y)
    }

    /// `pos` in the pixmap, or `None` if it's empty or not finite.
    fn rect(self, pos: Position) -> Option<Rect> {
        physical_rect(pos, self.scale)?
            .transform(self.offset())
            .filter(|rect| !rect.is_empty())
    }

    /// Whether tiny-skia paints the whole document in tiles.
    fn is_tiled(self) -> bool {
        self.full.0.max(self.full.1) > MAX_TILE_SIDE
    }

    /// Limits the work of a draw. The same for a part, or it could miss what the whole one shows.
    fn max_background_pixels(self) -> u64 {
        let pixels = u64::from(self.full.0) * u64::from(self.full.1);
        MAX_BACKGROUND_COVERS * pixels.max(1_000_000)
    }

    /// Paint `rect`, in logical coordinates, with a solid color.
    fn fill_rect(self, pixmap: &mut Pixmap, rect: Rect, paint: &Paint, mask: Option<&Mask>) {
        if let Some(rect) = rect.transform(self.transform()) {
            fill_rect(
                pixmap,
                rect,
                paint,
                self.scale != 1.0 || self.is_tiled(),
                Transform::identity(),
                mask,
            );
        }
    }

    /// Stroke `path`, in logical coordinates.
    fn stroke_path(
        self,
        pixmap: &mut Pixmap,
        path: &Path,
        paint: &Paint,
        stroke: &Stroke,
        mask: Option<&Mask>,
    ) {
        let transform = self.transform();
        let size = (pixmap.width(), pixmap.height());
        // tiny-skia paints strokes of up to one pixel as hairlines.
        if size == self.full || stroke.width * self.scale > 1.0 {
            return pixmap.stroke_path(path, paint, stroke, transform, mask);
        }
        let bounds = path.bounds().transform(transform);
        let bounds = bounds.and_then(|bounds| bounds.outset(2.0, 2.0));
        let Some(area) = bounds.and_then(|bounds| visible_pixels(pixmap, bounds)) else {
            return;
        };
        if area.x() > 0 && area.y() > 0 && size.0.min(size.1) > 2 {
            return pixmap.stroke_path(path, paint, stroke, transform, mask);
        }

        // It moves hairlines left of or above a pixmap into its first pixels, and skips them if
        // the pixmap has less than three. So paint with the pixels around `area`.
        let room = |start: i32, origin: f32| (start as u32 + origin as u32).min(2);
        let (left, top) = (room(area.x(), self.x), room(area.y(), self.y));
        let (width, height) = (left + area.width() + 2, top + area.height() + 2);
        let (Some(mut image), Some(mut image_mask)) =
            (Pixmap::new(width, height), Mask::new(width, height))
        else {
            return;
        };
        // The bytes of each row in `pixmap` and `image`.
        let rows = |bytes: u32| {
            (0..area.height()).map(move |row| {
                let start = (area.y() as u32 + row) as usize * size.0 as usize + area.x() as usize;
                let image_start = (top + row) as usize * width as usize + left as usize;
                let range = |start| {
                    let start = start * bytes as usize;
                    start..start + (area.width() * bytes) as usize
                };
                (range(start), range(image_start))
            })
        };
        for (row, image_row) in rows(4) {
            image.data_mut()[image_row].copy_from_slice(&pixmap.data()[row]);
        }
        if let Some(mask) = mask {
            for (row, image_row) in rows(1) {
                image_mask.data_mut()[image_row].copy_from_slice(&mask.data()[row]);
            }
        }
        let (x, y) = (left as i32 - area.x(), top as i32 - area.y());
        let transform = transform.post_translate(x as f32, y as f32);
        let image_mask = mask.map(|_| &image_mask);
        image.stroke_path(path, paint, stroke, transform, image_mask);
        for (row, image_row) in rows(4) {
            pixmap.data_mut()[row].copy_from_slice(&image.data()[image_row]);
        }
    }
}

/// The overflow clips around the element that is being drawn.
#[derive(Default)]
struct Clips {
    stack: Vec<(Position, BorderRadiuses)>,
    /// As large as the pixmap, zero outside of `mask_area`.
    mask: Option<Mask>,
    mask_area: Option<IntRect>,
    /// `mask` can be used for every draw call until `stack` changes.
    is_complete: bool,
}

impl Clips {
    /// Call `draw`, which paints inside of `bounds`, with a mask if the clips cut something off.
    /// `bounds` is in pixels of the pixmap, `smooth` means that `draw` paints partly covered ones.
    fn paint(
        &mut self,
        pixmap: &mut Pixmap,
        view: View,
        bounds: Rect,
        smooth: bool,
        draw: impl FnOnce(&mut Pixmap, Option<&Mask>),
    ) {
        if self.stack.is_empty() {
            // Hairlines are wider than `bounds`.
            let reach = bounds.outset(1.0, 1.0);
            if reach.is_some_and(|reach| visible_pixels(pixmap, reach).is_some()) {
                draw(pixmap, None);
            }
            return;
        }
        let Some(area) = visible_pixels(pixmap, bounds).map(|area| area.to_rect()) else {
            return;
        };
        let Some(visible) = self.intersect(area, view, |_| true) else {
            return;
        };
        if !self.is_complete {
            let is_rounded = self.stack.iter().any(|(_, radii)| has_radii(radii));
            self.is_complete = is_rounded && self.fill_rounded_mask(pixmap, view).is_some();
        }
        if self.is_complete {
            draw(pixmap, self.mask.as_ref());
        // tiny-skia rounds partly covered pixels in another way without a mask.
        } else if visible == area && !smooth {
            draw(pixmap, None);
        } else if self.fill_mask(pixmap, visible, visible, &[]).is_some() {
            draw(pixmap, self.mask.as_ref());
        }
    }

    /// Cut `rect` down to the clips whose radii match, or return `None` if nothing is left.
    fn intersect(
        &self,
        rect: Rect,
        view: View,
        matches: impl Fn(&BorderRadiuses) -> bool,
    ) -> Option<Rect> {
        let mut clips = self.stack.iter().filter(|(_, radii)| matches(radii));
        clips.try_fold(rect, |rect, (pos, _)| {
            rect.intersect(&view.rect(*pos)?)
                .filter(|rect| !rect.is_empty())
        })
    }

    /// Fill the mask with all clips, or return `None` if the budget for rounded ones is spent.
    fn fill_rounded_mask(&mut self, pixmap: &Pixmap, view: View) -> Option<()> {
        let canvas = canvas(pixmap)?;
        let square = self.intersect(canvas, view, |radii| !has_radii(radii))?;
        let rounded = self.stack.iter().filter(|(_, radii)| has_radii(radii));
        let area = self.intersect(canvas, view, |_| true)?;

        // The setup of a path takes as long as some 1,000 pixels.
        let cost = (pixel_count(area.round_out()?) + 1_000) * rounded.clone().count() as u64;
        let filled = ROUNDED_CLIP_PIXELS.get() + cost;
        if filled > view.max_background_pixels() {
            return None;
        }
        ROUNDED_CLIP_PIXELS.set(filled);
        let scale = view.scale;
        let paths = rounded
            .map(|(pos, radii)| {
                build_rounded_rect_path(
                    pos.x * scale,
                    pos.y * scale,
                    pos.width * scale,
                    pos.height * scale,
                    &BorderRadiuses {
                        top_left_x: radii.top_left_x * scale,
                        top_left_y: radii.top_left_y * scale,
                        top_right_x: radii.top_right_x * scale,
                        top_right_y: radii.top_right_y * scale,
                        bottom_right_x: radii.bottom_right_x * scale,
                        bottom_right_y: radii.bottom_right_y * scale,
                        bottom_left_x: radii.bottom_left_x * scale,
                        bottom_left_y: radii.bottom_left_y * scale,
                    },
                )?
                .transform(view.offset())
            })
            .collect::<Option<Vec<_>>>()?;
        self.fill_mask(pixmap, area, square, &paths)
    }

    /// Fill the mask with the intersection of `rect` and `paths` inside of `area`.
    fn fill_mask(&mut self, pixmap: &Pixmap, area: Rect, rect: Rect, paths: &[Path]) -> Option<()> {
        let area = area.round_out()?;
        let mut part = Mask::new(area.width(), area.height())?;
        let transform = Transform::from_translate(-area.x() as f32, -area.y() as f32);
        let rect = PathBuilder::from_rect(rect);
        part.fill_path(&rect, FillRule::Winding, true, transform);
        for path in paths {
            part.intersect_path(path, FillRule::Winding, true, transform);
        }

        let (width, height) = (pixmap.width(), pixmap.height());
        let rows = |area: IntRect| {
            let start = area.y() as usize * width as usize + area.x() as usize;
            let starts = (start..).step_by(width as usize);
            let rows = starts.take(area.height() as usize);
            rows.map(move |start| start..start + area.width() as usize)
        };
        let mask = match self.mask.take() {
            Some(mut mask) if (mask.width(), mask.height()) == (width, height) => {
                for row in self.mask_area.into_iter().flat_map(rows) {
                    mask.data_mut()[row].fill(0);
                }
                mask
            }
            _ => Mask::new(width, height)?,
        };
        let mask = self.mask.insert(mask);
        for (row, pixels) in rows(area).zip(part.data().chunks(area.width() as usize)) {
            mask.data_mut()[row].copy_from_slice(pixels);
        }
        self.mask_area = Some(area);
        Some(())
    }
}

/// A pixel buffer rendering backend that implements [`DocumentContainer`].
///
/// Uses `tiny-skia` for 2D drawing primitives and `cosmic-text` for text
/// shaping, layout, and glyph rasterization. All rendering happens on the
/// CPU into an in-memory RGBA pixel buffer.
pub struct PixbufContainer {
    pixmap: Pixmap,
    // RefCell because `text_width` takes `&self` but cosmic-text needs `&mut`
    font_library: Rc<RefCell<FontLibrary>>,
    fonts: Rc<RefCell<HashMap<usize, FontData>>>,
    next_font_id: usize,
    clips: Clips,
    images: HashMap<String, ScaledImage>,
    /// Decoded size of `images`.
    image_bytes: u64,
    pending_images: Vec<(String, bool)>,
    /// URLs that have already been handed off for fetching. Prevents the same
    /// URL from being re-added to `pending_images` across document rebuilds.
    requested_images: HashSet<String>,
    viewport: Position,
    base_url: String,
    caption: String,
    scale_factor: f32,
    /// The document's pixel in the top left corner of `pixmap`.
    origin: (u32, u32),
    ignore_overflow_clips: bool,
    last_anchor_click: Option<String>,
    current_cursor: String,
}

impl PixbufContainer {
    /// Create a new pixel buffer container with the given dimensions.
    ///
    /// Initializes a transparent pixmap. The first container of a process loads
    /// the list of system fonts, so fonts installed later aren't seen.
    pub fn new(width: u32, height: u32) -> Self {
        Self::new_with_scale(width, height, 1.0)
    }

    /// Create a new pixel buffer container with the given logical dimensions
    /// and a display scale factor for HiDPI rendering.
    ///
    /// The internal pixmap is allocated at physical dimensions
    /// (`width * scale_factor`, `height * scale_factor`), while the viewport
    /// stores the logical size. At scale 1.0 this behaves identically to `new()`.
    pub fn new_with_scale(width: u32, height: u32, scale_factor: f32) -> Self {
        let viewport = Position {
            x: 0.0,
            y: 0.0,
            width: width as f32,
            height: height as f32,
        };
        let (phys_w, phys_h) = physical_size(viewport, scale_factor);
        Self {
            pixmap: new_pixmap(phys_w, phys_h),
            font_library: FONT_LIBRARY.with(Rc::clone),
            fonts: Rc::new(RefCell::new(HashMap::new())),
            next_font_id: 1,
            clips: Clips::default(),
            images: HashMap::new(),
            image_bytes: 0,
            pending_images: Vec::new(),
            requested_images: HashSet::new(),
            viewport,
            base_url: String::new(),
            caption: String::new(),
            scale_factor,
            origin: (0, 0),
            ignore_overflow_clips: false,
            last_anchor_click: None,
            current_cursor: String::new(),
        }
    }

    /// Get the rendered pixel data as premultiplied RGBA bytes.
    pub fn pixels(&self) -> &[u8] {
        self.pixmap.data()
    }

    /// Get the pixmap width in physical pixels.
    pub fn width(&self) -> u32 {
        self.pixmap.width()
    }

    /// Get the pixmap height in physical pixels.
    pub fn height(&self) -> u32 {
        self.pixmap.height()
    }

    /// Load an image from raw bytes, decoded with the `image` crate.
    ///
    /// The decoded pixels are stored internally and referenced by `url` during
    /// subsequent draw calls. Images that fail to decode, are wider or taller
    /// than 16,384 px, or need more than 256 MiB as RGBA are skipped. So are images
    /// that would take the container past 512 MiB. Loading a `url` again replaces
    /// its image.
    pub fn load_image_data(&mut self, url: &str, data: &[u8]) {
        let replaced = self.images.get(url).map_or(0, ScaledImage::bytes);
        let others = self.image_bytes - replaced;
        let limit = MAX_IMAGE_BYTES.min(MAX_TOTAL_IMAGE_BYTES - others);
        // The `image` crate can panic on malformed input.
        let error = match catch_unwind(|| decode_image(data, limit)) {
            Ok(Ok(pixmap)) => {
                let image = ScaledImage {
                    levels: vec![pixmap],
                };
                self.image_bytes = others + image.bytes();
                self.images.insert(url.to_string(), image);
                return;
            }
            Ok(Err(e)) => e.to_string(),
            Err(_) => "decoder panicked".to_string(),
        };
        // Truncated, because `url` can be a `data:` URL.
        debug!("skipped image {url:.100}: {error}");
    }

    /// Draw selection highlight rectangles as a semi-transparent overlay.
    ///
    /// Call this **after** `doc.draw()` to render the selection on top.
    pub fn draw_selection_rects(&mut self, rects: &[crate::Position]) {
        let highlight = tiny_skia::Color::from_rgba8(100, 150, 255, 80);
        let paint = Paint {
            shader: Shader::SolidColor(highlight),
            anti_alias: false,
            ..Paint::default()
        };
        let view = self.view();
        for rect in rects {
            if let (Some(r), Some(bounds)) = (
                Rect::from_xywh(rect.x, rect.y, rect.width, rect.height),
                view.rect(*rect),
            ) {
                self.clips
                    .paint(&mut self.pixmap, view, bounds, false, |pixmap, mask| {
                        view.fill_rect(pixmap, r, &paint, mask);
                    });
            }
        }
    }

    /// Get the current display scale factor.
    pub fn scale_factor(&self) -> f32 {
        self.scale_factor
    }

    /// When enabled, CSS overflow clips (`set_clip`/`del_clip`) are ignored
    /// during drawing. This allows a full-document render where no content
    /// is clipped by `overflow: hidden` or `overflow: auto` containers.
    pub fn set_ignore_overflow_clips(&mut self, ignore: bool) {
        self.ignore_overflow_clips = ignore;
    }

    /// Take the last anchor click URL, if any.
    ///
    /// Returns `Some(url)` when `on_anchor_click` was triggered by litehtml
    /// (via `Document::on_lbutton_up`), clearing the stored value.
    pub fn take_anchor_click(&mut self) -> Option<String> {
        self.last_anchor_click.take()
    }

    /// Drain and return image URLs discovered during layout that haven't been
    /// loaded yet. The consumer is responsible for fetching the data and calling
    /// `load_image_data` with the result.
    pub fn take_pending_images(&mut self) -> Vec<(String, bool)> {
        std::mem::take(&mut self.pending_images)
    }

    /// Forget all pending, requested and loaded images. Call on navigation so
    /// the new page's images are discovered fresh, and before loading any of them.
    pub fn clear_pending_images(&mut self) {
        self.images.clear();
        self.image_bytes = 0;
        self.pending_images.clear();
        self.requested_images.clear();
    }

    /// Get the current CSS cursor value set by litehtml (e.g. `"pointer"`, `"default"`).
    pub fn cursor(&self) -> &str {
        &self.current_cursor
    }

    /// Resize the pixmap, clearing all existing content.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.resize_with_scale(width, height, self.scale_factor);
    }

    /// Resize the pixmap with a new scale factor, clearing all existing content.
    pub fn resize_with_scale(&mut self, width: u32, height: u32, scale_factor: f32) {
        self.scale_factor = scale_factor;
        self.viewport.width = width as f32;
        self.viewport.height = height as f32;
        self.set_paint_area(0, 0, u32::MAX, u32::MAX);
    }

    /// Paint only a part of the document. [`resize`](Self::resize) and
    /// [`resize_with_scale`](Self::resize_with_scale) return to the whole document.
    ///
    /// The area is in physical pixels from the top left corner of the document. For
    /// [`Document::redraw_boxes`](crate::Document::redraw_boxes), multiply by the scale factor
    /// and round outwards.
    ///
    /// - The area is cut to the size given to `new` or `resize`, so it never takes more memory
    ///   than the whole document. An empty area leaves a single pixel and frees the rest.
    /// - [`pixels`](Self::pixels), [`width`](Self::width) and [`height`](Self::height) describe
    ///   the cut area.
    /// - The old pixels and overflow clips are dropped. The new pixels are transparent.
    /// - Layout, viewport, media features, fonts and image sizes don't change. The positions
    ///   for [`Document::draw`](crate::Document::draw) and
    ///   [`draw_selection_rects`](Self::draw_selection_rects) are still those in the document.
    /// - A clip for `Document::draw` has to contain the area in whole document pixels, from
    ///   `floor(left / scale)` to `ceil(right / scale)`, and the same for top and bottom.
    ///   Otherwise the page background can end before the edge of the area. A `border-radius` of
    ///   the `html` element rounds the corners of the clip. Elements outside of the clip aren't
    ///   drawn, not even a letter or dot that sticks out of its box into the area.
    /// - The limit for backgrounds and rounded clips is that of the whole document. So a small
    ///   area can take as long as a full draw, and it can show more if the whole document
    ///   exceeds the limit.
    /// - The pixels are those of a render of the whole document. Only gradients, scaled images
    ///   and pixels at the edge of the area can be rounded differently, and so can the smooth
    ///   edges of round corners, dots and circles that the area cuts through.
    pub fn set_paint_area(&mut self, x: u32, y: u32, width: u32, height: u32) {
        let (full_width, full_height) = physical_size(self.viewport, self.scale_factor);
        self.origin = (x.min(full_width), y.min(full_height));
        self.pixmap = new_pixmap(
            width.min(full_width - self.origin.0),
            height.min(full_height - self.origin.1),
        );
        self.clips = Clips::default();
    }

    fn view(&self) -> View {
        View {
            scale: self.scale_factor,
            x: self.origin.0 as f32,
            y: self.origin.1 as f32,
            full: physical_size(self.viewport, self.scale_factor),
        }
    }

    /// Create a `Paint` with a solid color.
    fn solid_paint(color: Color) -> Paint<'static> {
        Paint {
            shader: Shader::SolidColor(tiny_skia::Color::from_rgba8(
                color.r, color.g, color.b, color.a,
            )),
            anti_alias: true,
            ..Paint::default()
        }
    }

    /// Paint a gradient with `shader`, or per pixel with the offsets from `offset_at`.
    fn fill_gradient(
        &mut self,
        layer: &BackgroundLayer,
        points: &[ColorPoint],
        shader: impl FnOnce(Vec<GradientStop>, Transform) -> Option<Shader<'static>>,
        offset_at: impl Fn(f32, f32) -> f32,
    ) {
        let (first, last) = match points {
            [] => return,
            [point] => return self.draw_solid_fill(DrawContext::default(), layer, point.color),
            [first, .., last] => (first.offset, last.offset),
        };
        let view = self.view();
        let s = view.scale;
        let origin = layer.origin_box();
        // Measured with 10,000 stops.
        let cost = if points.len() > MAX_SHADER_STOPS {
            3
        } else {
            1
        };
        let (Some(rect), Some(tile)) = (
            claim_pixels(&self.pixmap, layer, view, cost),
            view.rect(origin),
        ) else {
            return;
        };

        let repeats = rect.intersect(&tile) != Some(rect);
        if !repeats && points.len() <= MAX_SHADER_STOPS && first >= 0.0 && last <= 1.0 {
            if let Some(shader) = shader(color_points_to_stops(points), view.transform()) {
                fill_layer(&mut self.pixmap, &mut self.clips, layer, view, shader);
            }
            return;
        }

        let Some(area) = visible_pixels(&self.pixmap, rect) else {
            return;
        };
        let Some(mut image) = Pixmap::new(area.width(), area.height()) else {
            return;
        };
        let (left, top) = (area.x() as f32, area.y() as f32);
        // The center of a pixel's painted part can be in another tile than the pixel's own.
        let center =
            |pixel: f32, from: f32, to: f32| (pixel.max(from) + (pixel + 1.0).min(to)) / 2.0;
        let in_tile = |position: f32, start: f32, length: f32| {
            start + (position / s - start).rem_euclid(length)
        };
        let columns: Vec<f32> = (0..area.width())
            .map(|x| center(left + x as f32, rect.left(), rect.right()))
            .map(|x| in_tile(x + view.x, origin.x, origin.width))
            .collect();
        let rows = image.pixels_mut().chunks_exact_mut(columns.len());
        for (row, y) in rows.zip(0u32..) {
            let y = center(top + y as f32, rect.top(), rect.bottom());
            let y = in_tile(y + view.y, origin.y, origin.height);
            for (pixel, x) in row.iter_mut().zip(&columns) {
                *pixel = color_at(points, offset_at(*x, y));
            }
        }
        let shader = pixel_shader(image.as_ref(), left, top);
        fill_layer(&mut self.pixmap, &mut self.clips, layer, view, shader);
    }

    /// Return a closure that measures text width for a given font handle.
    ///
    /// The closure captures shared references to the fonts and the font map,
    /// so it can be used independently of `&self` (e.g. passed into litehtml
    /// callbacks).
    pub fn text_measure_fn(&self) -> impl Fn(&str, FontHandle) -> f32 {
        let fonts = Rc::clone(&self.fonts);
        let font_library = Rc::clone(&self.font_library);
        let scale_factor = self.scale_factor;
        move |text: &str, font: FontHandle| -> f32 {
            let fonts_ref = fonts.borrow();
            let Some(font_data) = fonts_ref.get(&font.0) else {
                return text.len() as f32 * 8.0;
            };
            font_library.borrow_mut().measure(text, font_data) / scale_factor
        }
    }
}

/// Decode an image into premultiplied RGBA of at most `max_bytes`.
fn decode_image(data: &[u8], max_bytes: u64) -> Result<Pixmap, Box<dyn Error>> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIDE);
    limits.max_image_height = Some(MAX_IMAGE_SIDE);
    let mut reader = ImageReader::new(Cursor::new(data)).with_guessed_format()?;
    reader.limits(limits);
    let decoder = reader.into_decoder()?;

    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) * 4 > max_bytes {
        return Err(format!("{w}x{h} is too large").into());
    }

    let mut rgba = DynamicImage::from_decoder(decoder)?.into_rgba8();
    for pixel in rgba.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let premultiply = |c: u8| ((u32::from(c) * u32::from(a) + 127) / 255) as u8;
        pixel.0 = [premultiply(r), premultiply(g), premultiply(b), a];
    }

    IntSize::from_wh(w, h)
        .and_then(|size| Pixmap::from_vec(rgba.into_raw(), size))
        .ok_or_else(|| "image is empty".into())
}

/// Average the pixels of `pixmap` into a smaller one.
fn shrink(pixmap: &Pixmap, width: u32, height: u32) -> Option<Pixmap> {
    let view =
        ImageBuffer::<Rgba<u8>, _>::from_raw(pixmap.width(), pixmap.height(), pixmap.data())?;
    let smaller = imageops::thumbnail(&view, width, height);
    Pixmap::from_vec(smaller.into_raw(), IntSize::from_wh(width, height)?)
}

fn new_pixmap(width: u32, height: u32) -> Pixmap {
    Pixmap::new(width.max(1), height.max(1)).expect("failed to create pixmap")
}

fn physical_size(viewport: Position, scale: f32) -> (u32, u32) {
    let physical = |side: f32| ((side * scale).ceil() as u32).max(1);
    (physical(viewport.width), physical(viewport.height))
}

/// `pos` in physical pixels of the document, or `None` if it's empty or not finite.
fn physical_rect(pos: Position, scale: f32) -> Option<Rect> {
    Rect::from_xywh(
        pos.x * scale,
        pos.y * scale,
        pos.width * scale,
        pos.height * scale,
    )
    .filter(|rect| !rect.is_empty())
}

/// The part of the clip box that `background-repeat` covers, in pixels of the pixmap.
fn painted_rect(layer: &BackgroundLayer, view: View) -> Option<Rect> {
    let clip = view.rect(layer.clip_box())?;
    let repeat = layer.repeat();
    if repeat == BackgroundRepeat::Repeat {
        return Some(clip);
    }
    let tile = view.rect(layer.origin_box())?;
    let columns = match repeat {
        BackgroundRepeat::RepeatX => clip,
        _ => tile,
    };
    let rows = match repeat {
        BackgroundRepeat::RepeatY => clip,
        _ => tile,
    };
    Rect::from_ltrb(columns.left(), rows.top(), columns.right(), rows.bottom())?
        .intersect(&clip)
        .filter(|rect| !rect.is_empty())
}

/// Outline of the clip box in the pixmap, or `None` if its corners are square.
fn rounded_clip_path(layer: &BackgroundLayer, view: View) -> Option<tiny_skia::Path> {
    let scale = view.scale;
    let (border, clip, radii) = (layer.border_box(), layer.clip_box(), layer.border_radius());
    let left = clip.x - border.x;
    let top = clip.y - border.y;
    let right = border.x + border.width - clip.x - clip.width;
    let bottom = border.y + border.height - clip.y - clip.height;
    let corner = |rx: f32, ry: f32, dx: f32, dy: f32| {
        let (rx, ry) = (rx - dx.max(0.0), ry - dy.max(0.0));
        if rx > 0.0 && ry > 0.0 {
            (rx * scale, ry * scale)
        } else {
            (0.0, 0.0)
        }
    };
    let (top_left_x, top_left_y) = corner(radii.top_left_x, radii.top_left_y, left, top);
    let (top_right_x, top_right_y) = corner(radii.top_right_x, radii.top_right_y, right, top);
    let (bottom_right_x, bottom_right_y) =
        corner(radii.bottom_right_x, radii.bottom_right_y, right, bottom);
    let (bottom_left_x, bottom_left_y) =
        corner(radii.bottom_left_x, radii.bottom_left_y, left, bottom);
    if top_left_x + top_right_x + bottom_right_x + bottom_left_x <= 0.0 {
        return None;
    }
    build_rounded_rect_path(
        clip.x * scale,
        clip.y * scale,
        clip.width * scale,
        clip.height * scale,
        &BorderRadiuses {
            top_left_x,
            top_left_y,
            top_right_x,
            top_right_y,
            bottom_right_x,
            bottom_right_y,
            bottom_left_x,
            bottom_left_y,
        },
    )?
    .transform(view.offset())
}

fn canvas(pixmap: &Pixmap) -> Option<Rect> {
    Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32)
}

/// The whole pixels of `pixmap` that `rect` touches.
fn visible_pixels(pixmap: &Pixmap, rect: Rect) -> Option<IntRect> {
    rect.intersect(&canvas(pixmap)?)
        .filter(|rect| !rect.is_empty())?
        .round_out()
}

fn pixel_count(area: IntRect) -> u64 {
    u64::from(area.width()) * u64::from(area.height())
}

/// The area to paint of a layer, or `None` if it's not visible or the draw's budget is spent.
fn claim_pixels(pixmap: &Pixmap, layer: &BackgroundLayer, view: View, cost: u64) -> Option<Rect> {
    let rect = painted_rect(layer, view)?;
    let pixels = pixel_count(visible_pixels(pixmap, rect)?);
    let painted = BACKGROUND_PIXELS.get();
    BACKGROUND_PIXELS.set(painted + pixels * cost);
    (painted < view.max_background_pixels()).then_some(rect)
}

/// tiny-skia rounds partly covered pixels of a rect in another way when it's painted as a path.
fn fill_rect(
    pixmap: &mut Pixmap,
    rect: Rect,
    paint: &Paint,
    as_path: bool,
    transform: Transform,
    mask: Option<&Mask>,
) {
    if as_path {
        let path = PathBuilder::from_rect(rect);
        pixmap.fill_path(&path, paint, FillRule::Winding, transform, mask);
    } else {
        pixmap.fill_rect(rect, paint, transform, mask);
    }
}

/// Paint the area of a background layer. `shader` works in pixels of the pixmap.
fn fill_layer(
    pixmap: &mut Pixmap,
    clips: &mut Clips,
    layer: &BackgroundLayer,
    view: View,
    shader: Shader,
) {
    let Some(rect) = painted_rect(layer, view) else {
        return;
    };
    let mut paint = Paint {
        shader,
        ..Paint::default()
    };
    let Some(path) = rounded_clip_path(layer, view) else {
        let smooth = rect.round_out().map(|pixels| pixels.to_rect()) != Some(rect);
        clips.paint(pixmap, view, rect, smooth, |pixmap, mask| {
            fill_rect(
                pixmap,
                rect,
                &paint,
                view.is_tiled(),
                Transform::identity(),
                mask,
            );
        });
        return;
    };

    // Transparent outside of `rect`, which can be smaller than the rounded box.
    let mut part = None;
    if rect != path.bounds() {
        let Some(area) = visible_pixels(pixmap, path.bounds()) else {
            return;
        };
        let (x, y) = (area.x() as f32, area.y() as f32);
        let Some(mut image) = Pixmap::new(area.width(), area.height()) else {
            return;
        };
        // In the whole document, `x` and `y` are only zero for a box in its corner.
        let (left, top) = (path.bounds().left() + view.x, path.bounds().top() + view.y);
        let as_path = left >= 1.0 || top >= 1.0;
        let transform = Transform::from_translate(-x, -y);
        fill_rect(&mut image, rect, &paint, as_path, transform, None);
        paint.shader = pixel_shader(part.insert(image).as_ref(), x, y);
    }
    clips.paint(pixmap, view, rect, true, |pixmap, mask| {
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::identity(),
            mask,
        );
    });
}

/// A shader that places `image` at a whole pixel, without scaling.
fn pixel_shader(image: PixmapRef<'_>, x: f32, y: f32) -> Shader<'_> {
    Pattern::new(
        image,
        SpreadMode::Pad,
        FilterQuality::Nearest,
        1.0,
        Transform::from_translate(x, y),
    )
}

/// Scale and offset that map `texels` onto `length` pixels from `start`.
fn image_axis(start: f32, length: f32, texels: u32, wraps_wrongly: bool) -> (f32, f32) {
    let texels = texels as f32;
    // Within half a texel of an edge, a repeating shader blends in the opposite one.
    if wraps_wrongly && texels > 1.0 && length > texels {
        let scale = (length - 1.0) / (texels - 1.0);
        (scale, start + 0.5 - 0.5 * scale)
    } else {
        (length / texels, start)
    }
}

/// The color of a gradient at `offset`. The points are in ascending order, at least one.
fn color_at(points: &[ColorPoint], offset: f32) -> PremultipliedColorU8 {
    let next = points.partition_point(|point| point.offset <= offset);
    let from = points[next.saturating_sub(1)];
    let to = points[next.min(points.len() - 1)];
    let mix = if to.offset > from.offset {
        ((offset - from.offset) / (to.offset - from.offset)).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let channel = |from: u8, to: u8| {
        let (from, to) = (f32::from(from), f32::from(to));
        (from + (to - from) * mix + 0.5) as u8
    };
    ColorU8::from_rgba(
        channel(from.color.r, to.color.r),
        channel(from.color.g, to.color.g),
        channel(from.color.b, to.color.b),
        channel(from.color.a, to.color.a),
    )
    .premultiply()
}

fn has_radii(radii: &BorderRadiuses) -> bool {
    radii.top_left_x > 0.0
        || radii.top_left_y > 0.0
        || radii.top_right_x > 0.0
        || radii.top_right_y > 0.0
        || radii.bottom_right_x > 0.0
        || radii.bottom_right_y > 0.0
        || radii.bottom_left_x > 0.0
        || radii.bottom_left_y > 0.0
}

/// Build a rounded rectangle path. Falls back to a plain rect if all radii
/// are zero.
fn build_rounded_rect_path(
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radii: &BorderRadiuses,
) -> Option<tiny_skia::Path> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }

    if !has_radii(radii) {
        return Rect::from_xywh(x, y, w, h).map(PathBuilder::from_rect);
    }

    // https://www.w3.org/TR/css-backgrounds-3/#corner-overlap
    let factor = (w / (radii.top_left_x + radii.top_right_x))
        .min(w / (radii.bottom_left_x + radii.bottom_right_x))
        .min(h / (radii.top_left_y + radii.bottom_left_y))
        .min(h / (radii.top_right_y + radii.bottom_right_y))
        .min(1.0);

    let tl_x = radii.top_left_x * factor;
    let tl_y = radii.top_left_y * factor;
    let tr_x = radii.top_right_x * factor;
    let tr_y = radii.top_right_y * factor;
    let br_x = radii.bottom_right_x * factor;
    let br_y = radii.bottom_right_y * factor;
    let bl_x = radii.bottom_left_x * factor;
    let bl_y = radii.bottom_left_y * factor;

    // Magic number for approximating a quarter circle with a cubic bezier
    const K: f32 = 0.552_284_8;

    let mut pb = PathBuilder::new();

    // Start at top-left, after the TL corner
    pb.move_to(x + tl_x, y);

    // Top edge -> top-right corner
    pb.line_to(x + w - tr_x, y);
    if tr_x > 0.0 || tr_y > 0.0 {
        pb.cubic_to(
            x + w - tr_x * (1.0 - K),
            y,
            x + w,
            y + tr_y * (1.0 - K),
            x + w,
            y + tr_y,
        );
    }

    // Right edge -> bottom-right corner
    pb.line_to(x + w, y + h - br_y);
    if br_x > 0.0 || br_y > 0.0 {
        pb.cubic_to(
            x + w,
            y + h - br_y * (1.0 - K),
            x + w - br_x * (1.0 - K),
            y + h,
            x + w - br_x,
            y + h,
        );
    }

    // Bottom edge -> bottom-left corner
    pb.line_to(x + bl_x, y + h);
    if bl_x > 0.0 || bl_y > 0.0 {
        pb.cubic_to(
            x + bl_x * (1.0 - K),
            y + h,
            x,
            y + h - bl_y * (1.0 - K),
            x,
            y + h - bl_y,
        );
    }

    // Left edge -> top-left corner
    pb.line_to(x, y + tl_y);
    if tl_x > 0.0 || tl_y > 0.0 {
        pb.cubic_to(
            x,
            y + tl_y * (1.0 - K),
            x + tl_x * (1.0 - K),
            y,
            x + tl_x,
            y,
        );
    }

    pb.close();
    pb.finish()
}

/// Convert a litehtml color + offset pair to tiny-skia gradient stops.
fn color_points_to_stops(points: &[ColorPoint]) -> Vec<GradientStop> {
    points
        .iter()
        .map(|cp| {
            let pos = cp.offset.clamp(0.0, 1.0);
            let color =
                tiny_skia::Color::from_rgba8(cp.color.r, cp.color.g, cp.color.b, cp.color.a);
            GradientStop::new(pos, color)
        })
        .collect()
}

impl DocumentContainer for PixbufContainer {
    fn create_font(&mut self, descr: &FontDescription) -> (FontHandle, FontMetrics) {
        let s = self.scale_factor;
        let size = limit_font_size(descr.size());
        let weight = descr.weight().clamp(1, 1000) as u16;
        let style = match descr.style() {
            FontStyle::Italic => Style::Italic,
            FontStyle::Normal => Style::Normal,
        };

        let mut library = self.font_library.borrow_mut();
        let resolved = (size * s > 0.0)
            .then(|| library.resolve(descr.family(), weight, style))
            .flatten();
        let (face, font) = resolved
            .map(|(attrs, font)| ((attrs, font.id()), font))
            .unzip();

        let font = font.as_deref().map(Font::metrics);
        // Font units to logical pixels.
        let unit = font.map_or(0.0, |m| size / f32::from(m.units_per_em.max(1)));
        let x_height = font.and_then(|m| m.x_height).filter(|h| *h > 0.0);
        let underline = font.and_then(|m| m.underline).unwrap_or_default();
        let strikeout = font.and_then(|m| m.strikeout).unwrap_or_default();
        let thickness = match descr.decoration_thickness() {
            DecorationThickness::Length(length) => length,
            _ => underline.thickness * unit,
        };
        let thickness = (thickness * s).round().max(1.0);
        let line_through = (strikeout.thickness / 2.0 - strikeout.offset) * unit * s;

        let height = (size * 1.2).ceil();
        // A whole number, so that text of any size rounds to the same baseline.
        let descent = (size * 0.2).ceil();
        let mut font_data = FontData {
            face,
            size: size * s,
            metrics: FontMetrics {
                font_size: size,
                height,
                ascent: height - descent,
                descent,
                x_height: x_height.map_or(size * 0.5, |h| h * unit),
                ch_width: size * 0.6,
                draw_spaces: true,
                sub_shift: size * 0.3,
                super_shift: size * 0.4,
            },
            decoration: Decoration {
                lines: descr.decoration_line(),
                color: descr.decoration_color(),
                thickness,
                underline: -underline.offset * unit * s,
                line_through: line_through - thickness / 2.0,
            },
        };
        if font_data.face.is_some() {
            font_data.metrics.ch_width = library.measure("0", &font_data) / s;
        }
        let metrics = font_data.metrics;

        let id = self.next_font_id;
        self.next_font_id += 1;
        self.fonts.borrow_mut().insert(id, font_data);
        (FontHandle(id), metrics)
    }

    fn delete_font(&mut self, font: FontHandle) {
        self.fonts.borrow_mut().remove(&font.0);
    }

    fn text_width(&self, text: &str, font: FontHandle) -> f32 {
        self.text_measure_fn()(text, font)
    }

    fn draw_text(
        &mut self,
        _hdc: DrawContext,
        text: &str,
        font: FontHandle,
        color: Color,
        pos: Position,
    ) {
        let fonts = self.fonts.borrow();
        let Some(font_data) = fonts.get(&font.0) else {
            return;
        };

        let mut library = self.font_library.borrow_mut();
        let Some(shaped) = library.shape(text, font_data) else {
            return;
        };

        // Scale logical positions from litehtml to physical pixel coords
        let view = self.view();
        let s = view.scale;
        let x = (pos.x * s).round();
        let baseline = ((pos.y + font_data.metrics.ascent) * s).round();

        let decoration = &font_data.decoration;
        let line_paint = Self::solid_paint(decoration.color);
        let line_end = ((pos.x + pos.width) * s).round();
        let draw_line = |pixmap: &mut Pixmap, clips: &mut Clips, line, y: f32| {
            if decoration.lines.contains(line) && line_end > x {
                let (left, top) = (x - view.x, y.round() - view.y);
                if let Some(rect) = Rect::from_xywh(left, top, line_end - x, decoration.thickness) {
                    clips.paint(pixmap, view, rect, false, |pixmap, mask| {
                        pixmap.fill_rect(rect, &line_paint, Transform::identity(), mask);
                    });
                }
            }
        };
        let (pixmap, clips) = (&mut self.pixmap, &mut self.clips);
        let underline = baseline + decoration.underline;
        draw_line(pixmap, clips, TextDecorationLine::UNDERLINE, underline);
        draw_line(pixmap, clips, TextDecorationLine::OVERLINE, pos.y * s);

        // Ink further away from a glyph's origin than this isn't expected.
        let reach = font_data.size * 4.0;
        let right = view.x + pixmap.width() as f32;
        let bottom = view.y + pixmap.height() as f32;
        for glyph in &shaped.glyphs {
            let glyph_y = baseline + glyph.line_top;
            let glyph_x = x + glyph.x;
            if glyph_y + reach < view.y
                || glyph_y - reach > bottom
                || glyph_x + glyph.width + reach < view.x
                || glyph_x - reach > right
            {
                continue;
            }
            if let Some(image) = library.glyph_image(glyph.physical.cache_key) {
                let left = x as i32 - view.x as i32 + glyph.physical.x + image.placement.left;
                let top = glyph_y as i32 - view.y as i32 + glyph.physical.y - image.placement.top;
                draw_glyph(pixmap, clips, view, &image, left, top, color);
            }
        }

        let line_through = baseline + decoration.line_through;
        let line = TextDecorationLine::LINE_THROUGH;
        draw_line(pixmap, clips, line, line_through);
    }

    fn draw_list_marker(&mut self, _hdc: DrawContext, marker: &ListMarker) {
        let marker_type = marker.marker_type();

        // Numbered markers delegate to draw_text
        match marker_type {
            ListStyleType::None => return,
            ListStyleType::Circle | ListStyleType::Disc | ListStyleType::Square => {}
            _ => {
                let idx = marker.index();
                let text = format!("{}.", idx);
                let font_id = marker.font();
                let color = marker.color();
                let pos = marker.pos();
                self.draw_text(DrawContext::default(), &text, font_id, color, pos);
                return;
            }
        }

        let view = self.view();
        let s = view.scale;
        let pos = marker.pos();
        let paint = Self::solid_paint(marker.color());
        let transform = view.transform();
        // The stroke of a circle is centered on the edge of its box.
        let Some(bounds) = view.rect(pos).and_then(|rect| rect.outset(s, s)) else {
            return;
        };

        self.clips
            .paint(&mut self.pixmap, view, bounds, true, |pixmap, mask| {
                if marker_type == ListStyleType::Square {
                    if let Some(rect) = Rect::from_xywh(pos.x, pos.y, pos.width, pos.height) {
                        view.fill_rect(pixmap, rect, &paint, mask);
                    }
                    return;
                }
                let cx = pos.x + pos.width / 2.0;
                let cy = pos.y + pos.height / 2.0;
                let r = pos.width.min(pos.height) / 2.0;
                let Some(path) = build_circle_path(cx, cy, r) else {
                    return;
                };
                if marker_type == ListStyleType::Disc {
                    pixmap.fill_path(&path, &paint, FillRule::Winding, transform, mask);
                } else {
                    let stroke = Stroke {
                        width: 1.0,
                        ..Stroke::default()
                    };
                    view.stroke_path(pixmap, &path, &paint, &stroke, mask);
                }
            });
    }

    fn load_image(&mut self, src: &str, _baseurl: &str, redraw_on_ready: bool) {
        if src.is_empty() || self.images.contains_key(src) || self.requested_images.contains(src) {
            return;
        }
        self.requested_images.insert(src.to_string());
        self.pending_images.push((src.to_string(), redraw_on_ready));
    }

    fn get_image_size(&self, src: &str, _baseurl: &str) -> Size {
        self.images
            .get(src)
            .map_or_else(Size::default, ScaledImage::size)
    }

    fn draw_image(
        &mut self,
        _hdc: DrawContext,
        layer: &BackgroundLayer,
        url: &str,
        _base_url: &str,
    ) {
        let view = self.view();
        let Some(image) = self.images.get_mut(url) else {
            return;
        };
        let origin = layer.origin_box();
        let (Some(rect), Some(tile), Some(moved_tile)) = (
            claim_pixels(&self.pixmap, layer, view, 1),
            // Not moved, because rounding the height of a repeated tile adds up.
            physical_rect(origin, view.scale),
            view.rect(origin),
        ) else {
            return;
        };
        let one_column = moved_tile.left() <= rect.left() && moved_tile.right() >= rect.right();
        let one_row = moved_tile.top() <= rect.top() && moved_tile.bottom() >= rect.bottom();
        let one_tile = one_column && one_row;
        let image = image.level(tile.width(), tile.height());
        let (scale_x, x) = image_axis(
            tile.x(),
            tile.width(),
            image.width(),
            one_column && !one_tile,
        );
        let (scale_y, y) = image_axis(
            tile.y(),
            tile.height(),
            image.height(),
            one_row && !one_tile,
        );
        let shader = Pattern::new(
            image,
            if one_tile {
                SpreadMode::Pad
            } else {
                SpreadMode::Repeat
            },
            FilterQuality::Bilinear,
            1.0,
            Transform::from_row(scale_x, 0.0, 0.0, scale_y, x - view.x, y - view.y),
        );
        fill_layer(&mut self.pixmap, &mut self.clips, layer, view, shader);
    }

    fn draw_solid_fill(&mut self, _hdc: DrawContext, layer: &BackgroundLayer, color: Color) {
        let view = self.view();
        if color.a == 0 || color.a < 255 && claim_pixels(&self.pixmap, layer, view, 1).is_none() {
            return;
        }
        fill_layer(
            &mut self.pixmap,
            &mut self.clips,
            layer,
            view,
            Shader::SolidColor(tiny_skia::Color::from_rgba8(
                color.r, color.g, color.b, color.a,
            )),
        );
    }

    fn draw_linear_gradient(
        &mut self,
        _hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &LinearGradient,
    ) {
        let start = gradient.start();
        let end = gradient.end();
        let (dx, dy) = (end.x - start.x, end.y - start.y);
        let square = dx * dx + dy * dy;
        self.fill_gradient(
            layer,
            &gradient.color_points(),
            |stops, transform| {
                let start = Point::from_xy(start.x, start.y);
                let end = Point::from_xy(end.x, end.y);
                tiny_skia::LinearGradient::new(start, end, stops, SpreadMode::Pad, transform)
            },
            |x, y| ((x - start.x) * dx + (y - start.y) * dy) / square,
        );
    }

    fn draw_radial_gradient(
        &mut self,
        _hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &RadialGradient,
    ) {
        let center = gradient.position();
        let radius = gradient.radius();
        let (rx, ry) = (radius.x.max(0.001), radius.y.max(0.001));
        self.fill_gradient(
            layer,
            &gradient.color_points(),
            |stops, transform| {
                // A circle around the origin, stretched into the ellipse.
                let ellipse = Transform::from_row(1.0, 0.0, 0.0, ry / rx, center.x, center.y);
                tiny_skia::RadialGradient::new(
                    Point::zero(),
                    0.0,
                    Point::zero(),
                    rx,
                    stops,
                    SpreadMode::Pad,
                    transform.pre_concat(ellipse),
                )
            },
            |x, y| ((x - center.x) / rx).hypot((y - center.y) / ry),
        );
    }

    fn draw_conic_gradient(
        &mut self,
        _hdc: DrawContext,
        layer: &BackgroundLayer,
        gradient: &ConicGradient,
    ) {
        // Conic gradients are not natively supported by tiny-skia.
        // Fill with the first color stop as a fallback.
        let points = gradient.color_points();
        if let Some(cp) = points.first() {
            self.draw_solid_fill(DrawContext::default(), layer, cp.color);
        }
    }

    fn draw_borders(
        &mut self,
        _hdc: DrawContext,
        borders: &Borders,
        draw_pos: Position,
        _root: bool,
    ) {
        let view = self.view();
        let Position {
            x,
            y,
            width: w,
            height: h,
        } = draw_pos;
        let Borders {
            top,
            bottom,
            left,
            right,
            ..
        } = borders;

        for (border, x, y, w, h, horizontal) in [
            (top, x, y, w, top.width, true),
            (bottom, x, y + h - bottom.width, w, bottom.width, true),
            (left, x, y, left.width, h, false),
            (right, x + w - right.width, y, right.width, h, false),
        ] {
            // Round dots reach past the ends of the line.
            let reach = border.width * view.scale;
            let bounds = Rect::from_xywh(x, y, w, h).and_then(|rect| {
                let rect = rect.transform(view.transform())?;
                rect.outset(reach, reach)
            });
            let Some(bounds) = bounds else {
                continue;
            };
            self.clips
                .paint(&mut self.pixmap, view, bounds, true, |pixmap, mask| {
                    draw_border_side(pixmap, mask, border, x, y, w, h, horizontal, view);
                });
        }
    }

    fn set_caption(&mut self, caption: &str) {
        self.caption = caption.to_string();
    }

    fn set_base_url(&mut self, base_url: &str) {
        self.base_url = base_url.to_string();
    }

    fn on_anchor_click(&mut self, url: &str) {
        self.last_anchor_click = Some(url.to_string());
    }

    fn set_cursor(&mut self, cursor: &str) {
        self.current_cursor = cursor.to_string();
    }

    fn set_clip(&mut self, pos: Position, radius: BorderRadiuses) {
        if self.ignore_overflow_clips {
            return;
        }
        self.clips.stack.push((pos, radius));
        self.clips.is_complete = false;
    }

    fn del_clip(&mut self) {
        if self.ignore_overflow_clips {
            return;
        }
        self.clips.stack.pop();
        self.clips.is_complete = false;
    }

    fn get_viewport(&self) -> Position {
        self.viewport
    }

    fn get_media_features(&self) -> MediaFeatures {
        MediaFeatures {
            media_type: MediaType::Screen,
            width: self.viewport.width,
            height: self.viewport.height,
            device_width: self.viewport.width,
            device_height: self.viewport.height,
            color: 8,
            color_index: 0,
            monochrome: 0,
            resolution: 96.0 * self.scale_factor,
        }
    }

    fn transform_text(&self, text: &str, tt: TextTransform) -> String {
        match tt {
            TextTransform::Uppercase => text.to_uppercase(),
            TextTransform::Lowercase => text.to_lowercase(),
            TextTransform::Capitalize => {
                let mut result = String::with_capacity(text.len());
                let mut capitalize_next = true;
                for ch in text.chars() {
                    if capitalize_next && ch.is_alphabetic() {
                        for upper in ch.to_uppercase() {
                            result.push(upper);
                        }
                        capitalize_next = false;
                    } else {
                        result.push(ch);
                        if ch.is_whitespace() {
                            capitalize_next = true;
                        }
                    }
                }
                result
            }
            TextTransform::None => text.to_string(),
        }
    }
}

/// Blend a glyph image onto the pixmap. `color` applies to glyphs without colors of their own.
fn draw_glyph(
    pixmap: &mut Pixmap,
    clips: &mut Clips,
    view: View,
    image: &SwashImage,
    left: i32,
    top: i32,
    color: Color,
) {
    let bytes = match image.content {
        SwashContent::Mask => 1,
        SwashContent::Color => 4,
        // Never requested by cosmic-text.
        SwashContent::SubpixelMask => return,
    };
    let visible = |start: i32, len: u32, limit: u32| {
        let len = len as i32;
        (-start).clamp(0, len) as usize..(limit as i32 - start).clamp(0, len) as usize
    };
    let pixmap_width = pixmap.width();
    let columns = visible(left, image.placement.width, pixmap_width);
    let rows = visible(top, image.placement.height, pixmap.height());
    if columns.is_empty() || rows.is_empty() {
        return;
    }

    let Placement { width, height, .. } = image.placement;
    let Some(bounds) = IntRect::from_xywh(left, top, width, height) else {
        return;
    };
    let row_len = width as usize * bytes;
    clips.paint(pixmap, view, bounds.to_rect(), false, |pixmap, mask| {
        for y in rows {
            let row = &image.data[y * row_len..][..row_len];
            for x in columns.clone() {
                let (r, g, b, a) = match row[x * bytes..][..bytes] {
                    [alpha] => {
                        let a = (u32::from(alpha) * u32::from(color.a) + 127) / 255;
                        (color.r, color.g, color.b, a as u8)
                    }
                    [r, g, b, a] => (r, g, b, a),
                    _ => return,
                };
                blend_pixel(
                    pixmap.data_mut(),
                    pixmap_width,
                    (left + x as i32) as u32,
                    (top + y as i32) as u32,
                    r,
                    g,
                    b,
                    a,
                    mask,
                );
            }
        }
    });
}

/// Blend a single pixel onto the pixmap data using source-over compositing.
///
/// The pixmap stores premultiplied RGBA, so we convert accordingly.
#[allow(clippy::too_many_arguments)]
fn blend_pixel(
    data: &mut [u8],
    width: u32,
    x: u32,
    y: u32,
    r: u8,
    g: u8,
    b: u8,
    a: u8,
    mask: Option<&tiny_skia::Mask>,
) {
    if a == 0 {
        return;
    }

    // Apply clip mask
    let pixel_offset = y as usize * width as usize + x as usize;
    let effective_a = if let Some(mask) = mask {
        let mask_data = mask.data();
        if pixel_offset >= mask_data.len() {
            return;
        }
        let mask_val = mask_data[pixel_offset];
        if mask_val == 0 {
            return;
        }
        ((a as u32 * mask_val as u32 + 127) / 255) as u8
    } else {
        a
    };

    if effective_a == 0 {
        return;
    }

    let idx = pixel_offset * 4;
    if idx + 3 >= data.len() {
        return;
    }

    // Source in premultiplied alpha
    let sa = effective_a as u32;
    let sr = (r as u32 * sa + 127) / 255;
    let sg = (g as u32 * sa + 127) / 255;
    let sb = (b as u32 * sa + 127) / 255;

    // Destination (already premultiplied)
    let dr = data[idx] as u32;
    let dg = data[idx + 1] as u32;
    let db = data[idx + 2] as u32;
    let da = data[idx + 3] as u32;

    // Source-over: out = src + dst * (1 - src_alpha)
    let inv_sa = 255 - sa;
    data[idx] = (sr + (dr * inv_sa + 127) / 255).min(255) as u8;
    data[idx + 1] = (sg + (dg * inv_sa + 127) / 255).min(255) as u8;
    data[idx + 2] = (sb + (db * inv_sa + 127) / 255).min(255) as u8;
    data[idx + 3] = (sa + (da * inv_sa + 127) / 255).min(255) as u8;
}

/// Draw a single border side (top, bottom, left, or right).
#[allow(clippy::too_many_arguments)]
fn draw_border_side(
    pixmap: &mut tiny_skia::Pixmap,
    mask: Option<&tiny_skia::Mask>,
    border: &crate::Border,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    horizontal: bool,
    view: View,
) {
    if border.width <= 0.0 || matches!(border.style, BorderStyle::None | BorderStyle::Hidden) {
        return;
    }

    let paint = Paint {
        shader: Shader::SolidColor(tiny_skia::Color::from_rgba8(
            border.color.r,
            border.color.g,
            border.color.b,
            border.color.a,
        )),
        anti_alias: true,
        ..Paint::default()
    };

    match border.style {
        BorderStyle::Solid
        | BorderStyle::Double
        | BorderStyle::Groove
        | BorderStyle::Ridge
        | BorderStyle::Inset
        | BorderStyle::Outset => {
            if let Some(rect) = Rect::from_xywh(x, y, w.max(0.001), h.max(0.001)) {
                view.fill_rect(pixmap, rect, &paint, mask);
            }
        }
        BorderStyle::Dashed => {
            let mut pb = PathBuilder::new();
            if horizontal {
                let mid_y = y + h / 2.0;
                pb.move_to(x, mid_y);
                pb.line_to(x + w, mid_y);
            } else {
                let mid_x = x + w / 2.0;
                pb.move_to(mid_x, y);
                pb.line_to(mid_x, y + h);
            }
            if let Some(path) = pb.finish() {
                let dash_len = border.width * 3.0;
                let stroke = Stroke {
                    width: border.width,
                    dash: StrokeDash::new(vec![dash_len, dash_len], 0.0),
                    ..Stroke::default()
                };
                view.stroke_path(pixmap, &path, &paint, &stroke, mask);
            }
        }
        BorderStyle::Dotted => {
            let mut pb = PathBuilder::new();
            if horizontal {
                let mid_y = y + h / 2.0;
                pb.move_to(x, mid_y);
                pb.line_to(x + w, mid_y);
            } else {
                let mid_x = x + w / 2.0;
                pb.move_to(mid_x, y);
                pb.line_to(mid_x, y + h);
            }
            if let Some(path) = pb.finish() {
                let dot = border.width;
                let stroke = Stroke {
                    width: border.width,
                    line_cap: tiny_skia::LineCap::Round,
                    dash: StrokeDash::new(vec![0.001, dot * 2.0], 0.0),
                    ..Stroke::default()
                };
                view.stroke_path(pixmap, &path, &paint, &stroke, mask);
            }
        }
        BorderStyle::None | BorderStyle::Hidden => {}
    }
}

/// Build a circle path approximated with cubic beziers.
fn build_circle_path(cx: f32, cy: f32, r: f32) -> Option<tiny_skia::Path> {
    if r <= 0.0 {
        return None;
    }

    const K: f32 = 0.552_284_8;
    let mut pb = PathBuilder::new();

    pb.move_to(cx + r, cy);
    pb.cubic_to(cx + r, cy + r * K, cx + r * K, cy + r, cx, cy + r);
    pb.cubic_to(cx - r * K, cy + r, cx - r, cy + r * K, cx - r, cy);
    pb.cubic_to(cx - r, cy - r * K, cx - r * K, cy - r, cx, cy - r);
    pb.cubic_to(cx + r * K, cy - r, cx + r, cy - r * K, cx + r, cy);
    pb.close();
    pb.finish()
}

/// Render HTML to an RGBA pixel buffer.
///
/// This is a convenience function that creates a container, parses the HTML,
/// lays it out, and draws it, returning the raw pixel data.
pub fn render_to_rgba(html: &str, width: u32, height: u32) -> Vec<u8> {
    let mut container = PixbufContainer::new(width, height);
    if let Ok(mut doc) = crate::Document::from_html(html, &mut container, None, None) {
        let _ = doc.render(width as f32);
        doc.draw(
            crate::DrawContext::default(),
            0.0,
            0.0,
            Some(Position {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
            }),
        );
    }
    container.pixels().to_vec()
}

/// Render HTML to an RGBA pixel buffer at a given scale factor.
///
/// `width` and `height` are logical dimensions. The returned buffer has
/// physical dimensions (`width * scale_factor`, `height * scale_factor`).
pub fn render_to_rgba_scaled(html: &str, width: u32, height: u32, scale_factor: f32) -> Vec<u8> {
    let mut container = PixbufContainer::new_with_scale(width, height, scale_factor);
    if let Ok(mut doc) = crate::Document::from_html(html, &mut container, None, None) {
        let _ = doc.render(width as f32);
        doc.draw(
            crate::DrawContext::default(),
            0.0,
            0.0,
            Some(Position {
                x: 0.0,
                y: 0.0,
                width: width as f32,
                height: height as f32,
            }),
        );
    }
    container.pixels().to_vec()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    /// A GIF with a 1x1 frame on a canvas of the given size.
    fn gif(width: u16, height: u16) -> Vec<u8> {
        let mut gif = b"GIF89a".to_vec();
        gif.extend(width.to_le_bytes());
        gif.extend(height.to_le_bytes());
        gif.extend(b"\x80\0\0\xff\xff\xff\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;");
        gif
    }

    #[test]
    fn test_load_image_data_limits_dimensions() {
        let mut c = PixbufContainer::new(10, 10);
        let mut width = |w, h| {
            let url = format!("{w}x{h}");
            c.load_image_data(&url, &gif(w, h));
            c.get_image_size(&url, "").width
        };
        assert_eq!(width(3, 2), 3.0);
        assert_eq!(width(16_384, 1), 16_384.0);
        assert_eq!(width(16_385, 1), 0.0);
        assert_eq!(width(1, 16_385), 0.0);
        assert_eq!(width(9_000, 9_000), 0.0);
        assert_eq!(width(0, 0), 0.0);
    }

    fn png(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 4]) -> Vec<u8> {
        let mut png = Cursor::new(Vec::new());
        image::RgbaImage::from_fn(width, height, |x, y| Rgba(pixel(x, y)))
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        png.into_inner()
    }

    #[test]
    fn test_load_image_data_premultiplies_alpha() {
        let pixmap = decode_image(&png(1, 1, |_, _| [255, 100, 0, 128]), 4).unwrap();
        assert_eq!(pixmap.data(), [128, 50, 0, 128]);
    }

    #[test]
    fn test_total_image_size() {
        let mut c = PixbufContainer::new(10, 10);
        c.load_image_data("a", &gif(3, 2));
        assert_eq!(c.image_bytes, 24);
        // As if other images took up all but 40 bytes.
        c.image_bytes = MAX_TOTAL_IMAGE_BYTES - 40;
        c.load_image_data("b", &gif(11, 1));
        assert_eq!(c.get_image_size("b", "").width, 0.0);
        // The replaced image makes room for 24 bytes more.
        c.load_image_data("a", &gif(17, 1));
        assert_eq!(c.get_image_size("a", "").width, 3.0);
        c.load_image_data("a", &gif(16, 1));
        assert_eq!(c.get_image_size("a", "").width, 16.0);
        assert_eq!(c.image_bytes, MAX_TOTAL_IMAGE_BYTES);
        c.clear_pending_images();
        assert_eq!(c.image_bytes, 0);
    }

    #[test]
    fn test_navigation_forgets_images() {
        let mut c = PixbufContainer::new(100, 50);
        let page = "<img src=logo.png>";
        draw(&mut c, page, |_| ());
        assert_eq!(c.take_pending_images().len(), 1);
        c.load_image_data("logo.png", &gif(3, 2));
        draw(&mut c, page, |_| ());
        assert!(c.take_pending_images().is_empty());

        c.clear_pending_images();
        assert_eq!(c.get_image_size("logo.png", "").width, 0.0);
        draw(&mut c, page, |_| ());
        assert_eq!(c.take_pending_images()[0].0, "logo.png");
    }

    fn font_library(db: Database) -> FontLibrary {
        let fonts = Fonts::new("en-US".to_string(), db);
        FontLibrary::new(Box::leak(Box::new(fonts)))
    }

    /// Path and family of an installed variable font that covers regular and bold Latin text,
    /// and that fontdb reports as regular only.
    fn variable_font() -> Option<(PathBuf, String)> {
        FONT_LIBRARY.with(|library| {
            let library = library.borrow();
            let db = library.system.db();
            let covers = |data: &[u8], index: u32| {
                let font = FontRef::from_index(data, index).ok()?;
                let axis = font.axes().get_by_tag(Tag::new(b"wght"))?;
                let latin = "illicitM".chars().all(|c| font.charmap().map(c).is_some());
                Some(latin && axis.min_value() <= 400.0 && axis.max_value() >= 700.0)
            };
            let found = db
                .faces()
                .filter(|face| face.weight == Weight::NORMAL && face.style == Style::Normal)
                .filter(|face| face.index == 0 && !face.monospaced)
                .find_map(|face| match &face.source {
                    Source::SharedFile(path, _) if db.with_face_data(face.id, covers)?? => {
                        Some((path.clone(), face.families[0].0.clone()))
                    }
                    _ => None,
                });
            found
        })
    }

    fn fonts_installed() -> bool {
        let installed = FONT_LIBRARY.with(|library| !library.borrow().system.db().is_empty());
        if !installed {
            eprintln!("skipped: no font is installed");
        }
        installed
    }

    /// Render and call `check` with the pixels and the fonts of the document.
    fn draw(c: &mut PixbufContainer, html: &str, check: impl FnOnce(&HashMap<usize, FontData>)) {
        let fonts = Rc::clone(&c.fonts);
        let width = c.viewport.width;
        let mut doc = crate::Document::from_html(html, c, None, None).unwrap();
        let _ = doc.render(width);
        doc.draw(DrawContext::default(), 0.0, 0.0, None);
        check(&fonts.borrow());
    }

    fn render(html: &str, scale: f32) -> PixbufContainer {
        let mut c = PixbufContainer::new_with_scale(400, 120, scale);
        draw(&mut c, &format!("<body style='margin:0'>{html}"), |_| ());
        c
    }

    const RED: [u8; 4] = [255, 0, 0, 255];
    const GREEN: [u8; 4] = [0, 255, 0, 255];
    const BLUE: [u8; 4] = [0, 0, 255, 255];
    const WHITE: [u8; 4] = [255, 255, 255, 255];
    const NONE: [u8; 4] = [0; 4];

    /// Red, green, blue and white quarters.
    fn quarters(size: u32) -> Vec<u8> {
        png(size, size, |x, y| match (x < size / 2, y < size / 2) {
            (true, true) => RED,
            (false, true) => GREEN,
            (true, false) => BLUE,
            (false, false) => WHITE,
        })
    }

    fn render_with_image(html: &str, scale: f32, image: &[u8]) -> PixbufContainer {
        let mut c = PixbufContainer::new_with_scale(400, 120, scale);
        c.load_image_data("i", image);
        draw(&mut c, &format!("<body style='margin:0'>{html}"), |_| ());
        c
    }

    /// The pixel at a logical position.
    fn pixel(c: &PixbufContainer, x: f32, y: f32) -> [u8; 4] {
        let x = (x * c.scale_factor) as usize;
        let y = (y * c.scale_factor) as usize;
        let start = (y * c.width() as usize + x) * 4;
        c.pixels()[start..start + 4].try_into().unwrap()
    }

    fn assert_near(actual: [u8; 4], expected: [u8; 4], tolerance: u8, context: &str) {
        let near = actual
            .iter()
            .zip(expected)
            .all(|(a, e)| a.abs_diff(e) <= tolerance);
        assert!(near, "{actual:?}, expected {expected:?}: {context}");
    }

    /// Bounds of everything painted, in logical pixels: left, top, right, bottom.
    fn painted(c: &PixbufContainer) -> Option<[f32; 4]> {
        let [left, top, right, bottom] = bounds(c, |p| p[3] > 0)?;
        Some([left, top, right + 1, bottom + 1].map(|edge| edge as f32 / c.scale_factor))
    }

    #[test]
    fn test_image_size() {
        for scale in [1.0, 2.0] {
            for size in [10.0, 40.0, 100.0] {
                let c = render_with_image(
                    &format!("<img src=i width={size} style='margin-left:50px'>"),
                    scale,
                    &quarters(40),
                );
                let context = format!("size {size} scale {scale}");
                assert_eq!(
                    painted(&c),
                    Some([50.0, 0.0, 50.0 + size, size]),
                    "{context}"
                );
                let at = |x: f32, y: f32| pixel(&c, 50.0 + size * x, size * y);
                assert_eq!(at(0.2, 0.2), RED, "{context}");
                assert_eq!(at(0.8, 0.2), GREEN, "{context}");
                assert_eq!(at(0.2, 0.8), BLUE, "{context}");
                assert_eq!(at(0.8, 0.8), WHITE, "{context}");
            }
        }
    }

    #[test]
    fn test_image_at_its_own_size_is_exact() {
        let data = png(40, 20, |x, y| [(x * 6) as u8, (y * 12) as u8, 9, 255]);
        for scale in [1.0, 2.0] {
            let html = format!("<img src=i width={}>", 40.0 / scale);
            let c = render_with_image(&html, scale, &data);
            let expected = decode_image(&data, u64::MAX).unwrap();
            let rows = c.pixels().chunks(c.width() as usize * 4);
            for (row, expected) in rows.zip(expected.data().chunks(160)) {
                assert_eq!(&row[..160], expected);
            }
        }
    }

    #[test]
    fn test_scaled_down_image_averages_its_pixels() {
        let data = png(500, 500, |x, y| {
            if (x + y) % 2 == 0 {
                WHITE
            } else {
                [0, 0, 0, 255]
            }
        });
        for scale in [1.0, 2.0] {
            for size in [20, 31, 100] {
                let c = render_with_image(&format!("<img src=i width={size}>"), scale, &data);
                for x in 0..size {
                    let gray = pixel(&c, x as f32, 10.0);
                    assert_near(gray, [128, 128, 128, 255], 12, &format!("size {size}"));
                }
            }
        }
    }

    #[test]
    fn test_background_repeat() {
        let render = |css: &str, scale| {
            let html =
                format!("<div style='width:100px;height:60px;background:url(i);{css}'></div>");
            render_with_image(&html, scale, &quarters(20))
        };
        for scale in [1.0, 2.0] {
            for (repeat, area) in [
                ("repeat", [0.0, 0.0, 100.0, 60.0]),
                ("repeat-x", [0.0, 10.0, 100.0, 30.0]),
                ("repeat-y", [30.0, 0.0, 50.0, 60.0]),
                ("no-repeat", [30.0, 10.0, 50.0, 30.0]),
            ] {
                let css = format!("background-position:30px 10px;background-repeat:{repeat}");
                let c = render(&css, scale);
                assert_eq!(painted(&c), Some(area), "{repeat} scale {scale}");
                for x in (0..100).step_by(5) {
                    for y in (0..60).step_by(5) {
                        let (x, y) = (x as f32 + 2.0, y as f32 + 2.0);
                        let inside = x > area[0] && x < area[2] && y > area[1] && y < area[3];
                        let expected = match ((x + 10.0) % 20.0 < 10.0, (y + 10.0) % 20.0 < 10.0) {
                            _ if !inside => NONE,
                            (true, true) => RED,
                            (false, true) => GREEN,
                            (true, false) => BLUE,
                            (false, false) => WHITE,
                        };
                        assert_eq!(pixel(&c, x, y), expected, "{repeat} {x},{y} scale {scale}");
                    }
                }
            }

            let c = render("background-size:50px 60px", scale);
            assert_eq!(pixel(&c, 60.0, 10.0), RED);
            assert_eq!(pixel(&c, 90.0, 50.0), WHITE);
        }
    }

    #[test]
    fn test_repeated_image_does_not_blend_opposite_edges() {
        let data = png(2, 20, |_, y| if y < 10 { RED } else { BLUE });
        let c = render_with_image(
            "<div style='height:20px;background:url(i) repeat-x'></div>",
            2.0,
            &data,
        );
        for x in [0.0, 100.0, 399.0] {
            assert_near(pixel(&c, x, 0.0), RED, 1, "top");
            assert_near(pixel(&c, x, 19.5), BLUE, 1, "bottom");
        }

        let data = png(20, 20, |x, _| if x < 10 { RED } else { BLUE });
        for scale in [1.0, 2.0] {
            for css in [
                "width:40px;height:40px;background-size:100% 100%",
                "width:40px;height:40px;background-size:100% 10px",
                "width:20px;height:20px",
            ] {
                let html = format!("<div style='background:url(i);{css}'></div>");
                let c = render_with_image(&html, scale, &data);
                let right = painted(&c).unwrap()[2] - 0.5;
                for y in [0.0, 9.5, 15.0] {
                    assert_near(pixel(&c, 0.0, y), RED, 1, css);
                    assert_near(pixel(&c, right, y), BLUE, 1, css);
                }
            }
        }
    }

    #[test]
    fn test_gradient_at_a_partly_covered_edge() {
        // 52.5 physical pixels.
        let html = "<div style='width:35px;height:20px;\
                    background:linear-gradient(to right,red,blue 200%)'></div>";
        let c = render(html, 1.5);
        assert_near(pixel(&c, 34.9, 5.0), [64, 0, 64, 128], 2, "right edge");
        assert_near(pixel(&c, 34.0, 5.0), [131, 0, 124, 255], 2, "next to it");
    }

    #[test]
    fn test_overlapping_corners() {
        for scale in [1.0, 2.0] {
            // Radius, and the x of the first pixel painted in the top and the bottom row.
            for (radius, top, bottom) in [
                ("999px", 7.0..10.0, 7.0..10.0),
                ("20px 0 0 0", 14.0..20.0, 0.0..0.5),
                ("40px 0 0 0", 14.0..20.0, 0.0..0.5),
                ("30px 0 0 10px", 9.0..15.0, 3.0..5.0),
            ] {
                let style = format!("width:100px;height:20px;border-radius:{radius}");
                for html in [
                    format!("<div style='{style};background:red'></div>"),
                    format!(
                        "<div style='{style};overflow:hidden'>\
                         <div style='height:20px;background:red'></div></div>"
                    ),
                ] {
                    let c = render(&html, scale);
                    let first = |y: f32| {
                        let columns = (0..200).map(|x| x as f32 / 2.0);
                        columns
                            .into_iter()
                            .find(|x| pixel(&c, *x, y)[3] > 128)
                            .unwrap()
                    };
                    let rows = (first(0.0), first(19.5));
                    assert!(
                        top.contains(&rows.0) && bottom.contains(&rows.1),
                        "{rows:?} {radius} scale {scale}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_nested_clips() {
        let clip =
            |css: &str, inner: &str| format!("<div style='overflow:hidden;{css}'>{inner}</div>");
        let red = "<div style='height:200px;background:red'></div>";
        for scale in [1.0, 1.5, 2.0] {
            let inner = clip("margin:-10px 0 0 30px;width:200px;height:40px", red);
            let last = clip("margin-top:10px;width:20px;height:20px", red);
            let html = clip("width:100px;height:20px", &inner) + &last;
            let c = render(&html, scale);
            for (x, y, expected) in [
                (29.0, 5.0, NONE),
                (30.0, 5.0, RED),
                (99.0, 19.0, RED),
                (100.0, 5.0, NONE),
                (50.0, 20.0, NONE),
                (50.0, 35.0, NONE),
                (0.0, 30.0, RED),
                (19.0, 49.0, RED),
                (20.0, 35.0, NONE),
                (0.0, 50.0, NONE),
            ] {
                assert_eq!(pixel(&c, x, y), expected, "{x},{y} scale {scale}");
            }
        }
        let half = clip("width:10.5px;height:10.5px", red);
        let c = render(&clip("width:10.5px;height:50px", &half), 1.0);
        assert_near(pixel(&c, 10.0, 5.0), [128, 0, 0, 128], 1, "right edge");
        assert_near(pixel(&c, 5.0, 10.0), [128, 0, 0, 128], 1, "bottom edge");
        assert_eq!(pixel(&c, 11.0, 5.0), NONE);
    }

    #[test]
    fn test_table_overflow() {
        let table = |css: &str, rows: &str| {
            format!(
                "<table cellspacing=0 style='width:100px;border-radius:20px;\
                 overflow:hidden;{css}'>{rows}</table>"
            )
        };
        let row = "<tr><td style='padding:0;background:red'><div style='height:50px'></div>";
        let caption = |side: &str| {
            let caption = "<caption style='height:20px;background:lime;caption-side:";
            format!("{caption}{side}'></caption>{row}")
        };
        for scale in [1.0, 1.5, 2.0] {
            let check = |name: &str, html: &str, expected: &[(f32, f32, [u8; 4])]| {
                let c = render(html, scale);
                for (x, y, color) in expected {
                    assert_eq!(pixel(&c, *x, *y), *color, "{name} {x},{y} scale {scale}");
                }
            };
            let square = [(1.0, 1.0, RED), (98.0, 48.0, RED)];
            let rounded = [
                (1.0, 1.0, NONE),
                (98.0, 1.0, NONE),
                (1.0, 48.0, NONE),
                (98.0, 48.0, NONE),
                (50.0, 1.0, RED),
                (1.0, 25.0, RED),
                (50.0, 49.0, RED),
            ];
            check("corners", &table("", row), &rounded);
            check("visible", &table("overflow:visible", row), &square);
            check(
                "collapsed",
                &table("border-collapse:collapse", row),
                &square,
            );
            check(
                "between the rows and the border",
                &table("border:10px solid blue;padding:5px", row),
                &[(9.0, 40.0, BLUE), (12.0, 40.0, NONE), (16.0, 16.0, RED)],
            );
            check(
                "caption on top",
                &table("", &caption("top")),
                &[
                    (1.0, 1.0, GREEN),
                    (1.0, 19.0, GREEN),
                    (1.0, 21.0, NONE),
                    (50.0, 21.0, RED),
                    (1.0, 68.0, NONE),
                ],
            );
            check(
                "caption at the bottom",
                &table("", &caption("bottom")),
                &[
                    (1.0, 1.0, NONE),
                    (1.0, 48.0, NONE),
                    (50.0, 48.0, RED),
                    (1.0, 51.0, GREEN),
                    (1.0, 68.0, GREEN),
                ],
            );
            check(
                "content past the table",
                &(table(
                    "",
                    "<tr><td style='padding:0'><div style='position:relative;left:50px;width:100px;height:50px;\
                     background:red'></div>",
                ) + "<div style='width:9px;height:9px;background:blue'></div>"),
                &[(60.0, 25.0, RED), (101.0, 25.0, NONE), (1.0, 51.0, BLUE)],
            );
        }
        let html = format!("<div style='height:9.4px'></div>{}", table("", row));
        let c = render(&html, 1.0);
        assert_eq!(pixel(&c, 50.0, 9.0), RED);
    }

    #[test]
    fn test_attributes_survive_a_restyle() {
        let html = "<style>.page{background:blue}table{height:90px}table:hover{color:#c00}</style>\
            <body style='margin:0'><table width=300 height=20 bgcolor=#eee border=2 cellspacing=4 cellpadding=5>\
            <tr height=40 bgcolor=yellow align=right valign=bottom>\
            <td width=120 bgcolor=lime align=center valign=top><font color=red size=5 face=monospace>one</font>\
            <td width=20 height=30 bgcolor=lime class=page style='width:90px'>two<td background=i>three\
            <tr><td colspan=3><div align=center>four</div><p align=right>five</p><img src=i width=30 height=10>\
            </table>";
        let load = |html: &str, moves: &[(f32, f32)]| {
            let mut c = PixbufContainer::new(400, 300);
            c.load_image_data("i", &quarters(20));
            let mut doc = crate::Document::from_html(html, &mut c, None, None).unwrap();
            let _ = doc.render(400.0);
            for (x, y) in moves {
                assert!(doc.on_mouse_over(*x, *y, *x, *y));
                let _ = doc.render(400.0);
            }
            doc.draw(DrawContext::default(), 0.0, 0.0, None);
            drop(doc);
            c
        };
        let plain = load(html, &[]);
        let hovered = load(&html.replace("table:hover", "table"), &[]);
        assert_eq!(pixel(&plain, 10.0, 12.0), GREEN);
        assert_eq!(pixel(&plain, 135.0, 12.0), BLUE);
        let (over, out) = ((10.0, 12.0), (390.0, 290.0));
        for (moves, expected) in [
            (&[over][..], &hovered),
            (&[over, out], &plain),
            (&[over, out, over], &hovered),
        ] {
            let c = load(html, moves);
            let same = c.pixels() == expected.pixels();
            assert!(same, "after {} moves", moves.len());
        }
    }

    #[test]
    fn test_table_caption_height() {
        let html = "<style>caption{height:20px;background:lime}table:hover caption{height:0}\
                    table{overflow:hidden;width:100px}td{padding:0;background:red}div{height:50px}\
                    </style><body style='margin:0'><table cellspacing=0><caption></caption>\
                    <tr><td><div></div></table>";
        let border = html.replace("table{", "table{border-top:20px solid blue;");
        let mut c = PixbufContainer::new(400, 120);
        draw(&mut c, &border, |_| ());
        for (y, color) in [(19.0, GREEN), (41.0, RED), (89.0, RED), (91.0, NONE)] {
            assert_eq!(pixel(&c, 50.0, y), color, "{y}");
        }

        let mut c = PixbufContainer::new(400, 120);
        let mut doc = crate::Document::from_html(html, &mut c, None, None).unwrap();
        let _ = doc.render(400.0);
        assert!(doc.on_mouse_over(9.0, 40.0, 9.0, 40.0));
        let _ = doc.render(400.0);
        doc.draw(DrawContext::default(), 0.0, 0.0, None);
        drop(doc);
        for (y, color) in [(1.0, RED), (49.0, RED), (51.0, NONE)] {
            assert_eq!(pixel(&c, 50.0, y), color, "{y}");
        }
    }

    #[test]
    fn test_restyle_changes_the_stacking() {
        let style =
            "<style>body{margin:0}p,div,td{margin:0;padding:0}p{height:40px;background:lime}\
                     i{display:block;height:20px;margin-top:-20px;background:red}";
        let page = "<p></p><i></i>";
        let nested = "<div><p></p></div><i></i>";
        let layers: String = (0..600)
            .map(|i| format!("<b style='position:relative;z-index:{}'></b>", 700 - i))
            .collect();
        let absolute = "<b style='position:absolute'></b>";
        for (css, html, before, after) in [
            ("p:hover{position:relative}", page, RED, GREEN),
            ("p:active{position:relative;z-index:2}", page, RED, GREEN),
            ("p:hover{position:absolute;width:100%}", page, RED, GREEN),
            (
                "p{position:relative}p:hover{position:static}",
                page,
                GREEN,
                RED,
            ),
            (
                "p,i{position:relative}p{z-index:1}p:hover{z-index:0}",
                page,
                GREEN,
                RED,
            ),
            (
                "p,i{position:relative;z-index:1}p{z-index:2}div:hover{position:relative}",
                nested,
                GREEN,
                RED,
            ),
            (
                "div{position:relative}div:hover{position:static}p{position:relative;z-index:2}",
                nested,
                GREEN,
                GREEN,
            ),
            (
                "p:hover{position:relative}",
                "<table cellspacing=0><tr><td><p>x</p><i></i></table>",
                RED,
                GREEN,
            ),
            (
                "p{position:relative;z-index:900}body:hover{color:red}",
                &format!("<p></p><i></i>{layers}{absolute}"),
                RED,
                RED,
            ),
        ] {
            let mut c = PixbufContainer::new(100, 100);
            draw(&mut c, &format!("{style}{css}</style>{html}"), |_| ());
            assert_eq!(pixel(&c, 1.0, 30.0), before, "{css}");

            let mut c = PixbufContainer::new(100, 100);
            let html = format!("{style}{css}</style>{html}");
            let mut doc = crate::Document::from_html(&html, &mut c, None, None).unwrap();
            let _ = doc.render(100.0);
            assert!(doc.on_lbutton_down(1.0, 5.0, 1.0, 5.0), "{css}");
            assert!(!doc.on_mouse_over(2.0, 5.0, 2.0, 5.0), "{css}");
            doc.draw(DrawContext::default(), 0.0, 0.0, None);
            drop(doc);
            assert_eq!(pixel(&c, 1.0, 30.0), after, "{css}");
        }
    }

    #[test]
    fn test_layers_in_positioned_table_parts() {
        let style = "<style>body{margin:0}td,caption{padding:0;background:red}\
                     b{display:block;height:20px;position:relative;z-index:1;background:lime}\
                     caption b{z-index:2}";
        let body = "<table cellspacing=0 width=100><caption><b></b></caption>\
                    <tbody><tr><td><b></b></table>";
        let inner = body.replace("<b></b></table>", &format!("{body}</table>"));
        for part in ["td", "tr", "tbody", "caption", "td,tr,caption"] {
            for html in [body, &inner] {
                for (rule, layer) in [("", 0), (":hover", 0), (":hover", 1), (":hover", -2)] {
                    let part = part.replace(',', &format!("{rule},"));
                    let css = format!("{part}{rule}{{position:relative;z-index:{layer}}}");
                    let html = format!("{style}{css}</style>{html}");
                    let mut c = PixbufContainer::new(100, 100);
                    let mut doc = crate::Document::from_html(&html, &mut c, None, None).unwrap();
                    let _ = doc.render(100.0);
                    let height = doc.height();
                    doc.on_mouse_over(5.0, height - 5.0, 5.0, height - 5.0);
                    doc.on_mouse_over(5.0, 5.0, 5.0, 5.0);
                    doc.on_mouse_over(5.0, height - 5.0, 5.0, height - 5.0);
                    doc.draw(DrawContext::default(), 0.0, 0.0, None);
                    drop(doc);
                    for y in (5..height as u32).step_by(20) {
                        assert_eq!(pixel(&c, 50.0, y as f32), GREEN, "{y} {css}");
                    }
                }
            }
        }
    }

    #[test]
    fn test_redraw_boxes_cover_all_changes() {
        let pane = "<div style='width:80px;height:50px;overflow:auto;border:3px solid;padding:5px'>\
                    <p>one<p>two<p style='position:relative;left:9px'>three\
                    <i style='float:left'>four</i><i style='position:fixed;left:200px'>five</i></div>";
        let link = "<div>one <a href=x>two <b>three</b></a></div>";
        let row = "<table><caption>x</caption><tr><td>one<td>two</table>";
        let body = "<style>tbody:hover{color:red}</style>\
                    <table><tr><td><a href=x>one</a><td>two</table>";
        let display = |display: &str| {
            format!(
                "<style>b{{border:3px solid;padding:4px}}b:hover{{display:{display}}}</style>\
                 <br><div>one <b>two</b></div>"
            )
        };
        let menu = "<style>i{visibility:hidden}b:hover i{visibility:visible}</style>\
                    <b>one<i><s><u style='position:absolute;left:99px'>two</u></s></i></b>";
        let style = "<style>p{margin:3px;background:lime}a:hover,tr:hover{background:red}</style>";
        for (html, dy, x, y) in [
            (pane, 7.0, 20.0, 20.0),
            (pane, 100.0, 20.0, 20.0),
            (link, 0.0, 40.0, 8.0),
            (row, 0.0, 9.0, 35.0),
            (body, 0.0, 9.0, 12.0),
            (menu, 0.0, 9.0, 8.0),
            (&display("inline-block"), 0.0, 45.0, 28.0),
            (&display("block;position:fixed;top:0"), 0.0, 45.0, 28.0),
        ] {
            for scale in [1.0, 1.25, 2.0] {
                let html = format!("<body style='margin:0'>{style}{html}");
                let mut before = PixbufContainer::new_with_scale(400, 120, scale);
                draw(&mut before, &html, |_| ());
                let mut after = PixbufContainer::new_with_scale(400, 120, scale);
                let mut doc = crate::Document::from_html(&html, &mut after, None, None).unwrap();
                let _ = doc.render(400.0);
                doc.on_mouse_over(x, y, x, y);
                if dy != 0.0 {
                    assert!(doc.on_scroll(0.0, dy, x, y, x, y).y > 0.0);
                }
                let boxes = doc.redraw_boxes();
                doc.draw(DrawContext::default(), 0.0, 0.0, None);
                drop(doc);

                let width = after.width() as usize;
                let pixels = before.pixels().chunks(4).zip(after.pixels().chunks(4));
                let changed: Vec<_> = pixels
                    .enumerate()
                    .filter(|(_, (before, after))| before != after)
                    .map(|(i, _)| ((i % width) as f32, (i / width) as f32))
                    .collect();
                assert!(!changed.is_empty(), "{html}");
                for (x, y) in changed {
                    let inside = boxes.iter().any(|b| {
                        x >= ((b.x - 1.0) * scale).floor()
                            && y >= ((b.y - 1.0) * scale).floor()
                            && x < ((b.x + b.width + 1.0) * scale).ceil()
                            && y < ((b.y + b.height + 1.0) * scale).ceil()
                    });
                    assert!(inside, "{x},{y} scale {scale} {boxes:?} {html}");
                }
            }
        }
    }

    #[test]
    fn test_resize_frees_the_clip_mask() {
        if !fonts_installed() {
            return;
        }
        let clip = "<div style='overflow:hidden;border-radius:9px'>x</div>";
        let mut c = render(clip, 1.0);
        assert!(c.clips.mask.is_some());
        c.resize(1, 1);
        assert!(c.clips.mask.is_none());
    }

    #[test]
    fn test_rounded_clip_budget() {
        let html = "<body style='margin:0'><div style='overflow:hidden;border-radius:20px;\
                    height:40px;width:40px'><div style='overflow:hidden;width:30px'>\
                    <div style='height:99px;background:red'></div></div></div>";
        for (spent, corner) in [(0, NONE), (u64::MAX / 2, RED)] {
            let mut c = PixbufContainer::new(400, 120);
            let mut doc = crate::Document::from_html(html, &mut c, None, None).unwrap();
            let _ = doc.render(400.0);
            ROUNDED_CLIP_PIXELS.set(spent);
            unsafe {
                crate::sys::lh_document_draw(doc.raw, 0, 0.0, 0.0, std::ptr::null());
            }
            drop(doc);
            assert_eq!(pixel(&c, 1.0, 1.0), corner);
            assert_eq!(pixel(&c, 1.0, 20.0), RED);
            assert_eq!(pixel(&c, 30.0, 20.0), NONE);
            assert_eq!(pixel(&c, 20.0, 40.0), NONE);
        }
    }

    #[test]
    fn test_background_budget() {
        let mut c = PixbufContainer::new(400, 120);
        c.load_image_data("i", &quarters(20));
        let mut html = "<style>p{margin:0;height:10px}</style><body style='margin:0'>".to_string();
        for background in [
            "linear-gradient(red,red)",
            "url(i)",
            "rgba(255,0,0,.5)",
            "red",
        ] {
            html += &format!("<p style='background:{background}'>");
        }
        let mut doc = crate::Document::from_html(&html, &mut c, None, None).unwrap();
        let _ = doc.render(400.0);
        for _ in 0..2 {
            doc.draw(DrawContext::default(), 0.0, 0.0, None);
            assert_eq!(BACKGROUND_PIXELS.get(), 3 * 4_000);
        }
        drop(doc);
        c.resize(400, 120);
        let max_background_pixels = c.view().max_background_pixels();

        let mut doc = crate::Document::from_html(&html, &mut c, None, None).unwrap();
        let _ = doc.render(400.0);
        // Spent after the first paragraph.
        BACKGROUND_PIXELS.set(max_background_pixels - 4_000);
        unsafe {
            crate::sys::lh_document_draw(doc.raw, 0, 0.0, 0.0, std::ptr::null());
        }
        drop(doc);
        let colors = [5.0, 15.0, 25.0, 35.0].map(|y| pixel(&c, 5.0, y));
        assert_eq!(colors, [RED, NONE, NONE, RED]);
    }

    #[test]
    fn test_background_clip() {
        for scale in [1.0, 2.0] {
            for background in [
                "url(i)",
                "linear-gradient(red,blue)",
                "red",
                "conic-gradient(red,blue)",
            ] {
                for (clip, [left, top, right, bottom]) in [
                    ("border-box", [0.0, 0.0, 100.0, 60.0]),
                    ("padding-box", [10.0, 10.0, 90.0, 50.0]),
                    ("content-box", [15.0, 15.0, 85.0, 45.0]),
                ] {
                    let render = |css: &str| {
                        let html = format!(
                            "<div style='width:70px;height:30px;padding:5px;\
                             border:10px solid transparent;{css};\
                             background:{background};background-clip:{clip}'></div>"
                        );
                        render_with_image(&html, scale, &quarters(20))
                    };
                    let context = format!("{background} {clip} scale {scale}");
                    let area = Some([left, top, right, bottom]);
                    assert_eq!(painted(&render("")), area, "{context}");

                    let c = render("border-radius:20px");
                    assert_eq!(painted(&c), area, "{context}");
                    assert_eq!(pixel(&c, left + 0.5, top + 0.5), NONE, "{context}");
                    let radius = 20.0 - left;
                    let on_curve = radius * (1.0 - std::f32::consts::FRAC_1_SQRT_2);
                    let inside = pixel(&c, left + on_curve + 1.0, top + on_curve + 1.0);
                    assert_eq!(inside[3], 255, "{context}");
                }
            }
        }
    }

    #[test]
    fn test_empty_clip_box() {
        for scale in [1.0, 2.0] {
            for background in ["url(i)", "linear-gradient(red,blue)", "red"] {
                let html = format!(
                    "<div style='width:0;height:0;padding:20px;\
                     background:{background};background-clip:content-box'></div>"
                );
                let c = render_with_image(&html, scale, &quarters(20));
                assert_eq!(painted(&c), None, "{background}");
            }
        }
    }

    #[test]
    fn test_rounded_image_smaller_than_its_box() {
        let html = "<div style='width:80px;height:80px;border-radius:40px;\
                    background:url(i) no-repeat'></div>";
        for scale in [1.0, 2.0] {
            let c = render_with_image(html, scale, &quarters(50));
            assert_eq!(pixel(&c, 2.0, 2.0), NONE);
            assert_eq!(pixel(&c, 20.0, 20.0), RED);
            assert_eq!(pixel(&c, 45.0, 45.0), WHITE);
            assert_eq!(pixel(&c, 55.0, 40.0), NONE);
        }
    }

    #[test]
    fn test_linear_gradient_geometry() {
        for scale in [1.0, 2.0] {
            // Position of the gradient's ends, and the declarations after it.
            for (left, right, css) in [
                (100.0, 200.0, ""),
                (110.0, 190.0, "border:10px solid transparent"),
                (
                    100.0,
                    200.0,
                    "border:10px solid transparent;background-origin:border-box",
                ),
                (
                    120.0,
                    180.0,
                    "border:10px solid transparent;padding:10px;background-origin:content-box",
                ),
                (
                    100.0,
                    125.0,
                    "background-size:25px;background-repeat:no-repeat",
                ),
            ] {
                let html = format!(
                    "<div style='margin-left:100px;width:100px;height:60px;box-sizing:border-box;\
                     background:linear-gradient(to right,red,blue);{css}'></div>"
                );
                let c = render(&html, scale);
                let context = format!("{css} scale {scale}");
                assert_near(pixel(&c, left, 30.0), RED, 6, &context);
                let middle = pixel(&c, (left + right) / 2.0, 30.0);
                assert_near(middle, [128, 0, 128, 255], 6, &context);
                assert_near(pixel(&c, right - 0.5, 30.0), BLUE, 6, &context);
            }
        }
    }

    #[test]
    fn test_gradient_repeats_outside_its_box() {
        let html = "<div style='width:100px;height:20px;\
                    background:linear-gradient(to right,red,blue);background-size:50px 10px'></div>";
        for scale in [1.0, 2.0] {
            let c = render(html, scale);
            assert_eq!(painted(&c), Some([0.0, 0.0, 100.0, 20.0]));
            for (x, expected) in [(0.0, RED), (49.5, BLUE), (50.0, RED), (99.5, BLUE)] {
                assert_near(
                    pixel(&c, x, 15.0),
                    expected,
                    6,
                    &format!("{x} scale {scale}"),
                );
            }
        }
    }

    #[test]
    fn test_radial_gradient_geometry() {
        for scale in [1.0, 2.0] {
            // The radii around 100,60.
            for (shape, rx, ry) in [
                ("circle 40px", 40.0, 40.0),
                ("closest-side", 100.0, 60.0),
                ("80px 20px", 80.0, 20.0),
                ("20px 50px", 20.0, 50.0),
            ] {
                let html = format!(
                    "<div style='width:200px;height:120px;\
                     background:radial-gradient({shape},red,blue)'></div>"
                );
                let c = render(&html, scale);
                let context = format!("{shape} scale {scale}");
                assert_near(pixel(&c, 100.0, 60.0), RED, 12, &context);
                for (x, y) in [(rx, 0.0), (0.0, ry), (-rx, 0.0), (0.0, -ry)] {
                    let half = pixel(&c, 100.0 + x / 2.0, 60.0 + y / 2.0);
                    assert_near(half, [128, 0, 128, 255], 14, &context);
                    let end = pixel(&c, 100.0 + x * 0.98, 60.0 + y * 0.98);
                    assert_near(end, BLUE, 16, &context);
                }
            }
        }
    }

    #[test]
    fn test_color_stop_positions() {
        for (stops, colors) in [
            ("red 20%,lime,blue 80%", [RED, RED, GREEN, BLUE, BLUE]),
            ("red,lime 0,lime", [GREEN; 5]),
            ("red 50%,blue 10%", [RED, RED, BLUE, BLUE, BLUE]),
            ("red,red 200%,blue", [RED; 5]),
            ("red -100%,red 0,blue 0", [BLUE; 5]),
        ] {
            let html = format!(
                "<div style='width:200px;height:20px;\
                 background:linear-gradient(to right,{stops})'></div>"
            );
            let c = render(&html, 1.0);
            for (x, expected) in [0.0, 39.0, 100.0, 161.0, 199.0].into_iter().zip(colors) {
                assert_near(pixel(&c, x, 10.0), expected, 6, &format!("{stops} at {x}"));
            }
        }
        let html = "<div style='width:200px;height:20px;\
                    background:linear-gradient(to right,red,blue 200%)'></div>";
        assert_near(
            pixel(&render(html, 1.0), 199.0, 10.0),
            [128, 0, 128, 255],
            6,
            "past the end",
        );
        let html = html.replace("red,blue 200%", "red -100%,blue");
        let start = pixel(&render(&html, 1.0), 0.0, 10.0);
        assert_near(start, [128, 0, 128, 255], 2, "before the start");
    }

    #[test]
    fn test_radial_gradient_repeats_past_its_radius() {
        for scale in [1.0, 2.0] {
            for (shape, rx, ry) in [("circle 20px", 20.0, 20.0), ("20px 10px", 20.0, 10.0)] {
                let html = format!(
                    "<div style='width:200px;height:120px;\
                     background:repeating-radial-gradient({shape},red,blue)'></div>"
                );
                let c = render(&html, scale);
                for i in 0..3 {
                    let i = i as f32;
                    let context = format!("{shape} ring {i} scale {scale}");
                    let middle = [128, 0, 128, 255];
                    let right = pixel(&c, 100.0 + rx * (i + 0.5), 60.0);
                    assert_near(right, middle, 12, &context);
                    let up = pixel(&c, 100.0, 60.0 - ry * (i + 0.5));
                    assert_near(up, middle, 20, &context);
                }
            }
        }
    }

    #[test]
    fn test_many_stops_look_like_few() {
        for scale in [1.0, 2.0] {
            for gradient in [
                "linear-gradient(33deg",
                "radial-gradient(70px 40px at 30% 60%",
            ] {
                let render = |first: &str| {
                    let colors = "rgba(255,200,0,.2) 0,lime 30%,lime 60%,blue 60%,red";
                    let html = format!(
                        "<div style='width:300px;height:100px;border-radius:30px;\
                         background:{gradient},{first}{colors})'></div>"
                    );
                    render(&html, scale)
                };
                let few = render("");
                let many = render(&"rgba(255,200,0,.2) 0,".repeat(MAX_SHADER_STOPS));
                let pixels = few.pixels().iter().zip(many.pixels());
                let different = pixels.filter(|(a, b)| a.abs_diff(**b) > 2).count();
                // The hard stop can fall on the other side of a pixel's center.
                assert!(different < 40, "{different} {gradient} scale {scale}");
                assert_ne!(ink(&few), 0);
            }
        }
    }

    /// Bounds of the pixels for which `matches` holds: left, top, right, bottom.
    fn bounds(c: &PixbufContainer, matches: fn(&[u8]) -> bool) -> Option<[usize; 4]> {
        let width = c.width() as usize;
        let mut bounds: Option<[usize; 4]> = None;
        for (i, _) in c
            .pixels()
            .as_chunks::<4>()
            .0
            .iter()
            .enumerate()
            .filter(|(_, p)| matches(*p))
        {
            let (x, y) = (i % width, i / width);
            let [l, t, r, b] = bounds.unwrap_or([x, y, x, y]);
            bounds = Some([l.min(x), t.min(y), r.max(x), b.max(y)]);
        }
        bounds
    }

    fn red(p: &[u8]) -> bool {
        p[0] > 128 && p[2] == 0
    }

    fn blue(p: &[u8]) -> bool {
        p[2] > 128 && p[0] == 0
    }

    fn ink(c: &PixbufContainer) -> u32 {
        c.pixels()
            .iter()
            .skip(3)
            .step_by(4)
            .map(|a| u32::from(*a))
            .sum()
    }

    #[test]
    fn test_variable_font_bold() {
        let Some((path, family)) = variable_font() else {
            return;
        };
        let mut db = Database::new();
        db.load_font_file(path).unwrap();
        let library = Rc::new(RefCell::new(font_library(db)));
        let weight = |requested| {
            let (attrs, _) = library
                .borrow_mut()
                .resolve("Missing, serif", requested, Style::Normal)
                .unwrap();
            assert_eq!(attrs.family_owned.as_family(), Family::Name(&family));
            attrs.weight.0
        };
        assert_eq!(weight(400), 400);
        assert_eq!(weight(700), 700);
        assert!(weight(1000) >= 700);

        let measure = |html: &str| {
            let mut c = PixbufContainer::new(400, 120);
            c.font_library = Rc::clone(&library);
            draw(&mut c, html, |_| ());
            let [left, _, right, _] = bounds(&c, |p| p[3] > 0).unwrap();
            (ink(&c), right - left)
        };
        let (regular, _) = measure("illicit");
        let (bold, narrow) = measure("<b>illicit");
        let (_, wide) = measure("<b>MMMMMMM");
        assert!(bold * 10 > regular * 12, "{regular} {bold}");
        assert!(narrow * 2 < wide, "{narrow} {wide}");
    }

    #[test]
    fn test_static_font_keeps_its_weight() {
        let regular = FONT_LIBRARY.with(|library| {
            let library = library.borrow();
            let db = library.system.db();
            let faces = db.faces().filter(|face| face.weight == Weight::NORMAL);
            let mut fonts = faces.filter_map(|face| match &face.source {
                Source::SharedFile(path, _) => {
                    Some((path.clone(), db.with_face_data(face.id, is_variable)?))
                }
                _ => None,
            });
            fonts.find(|(_, variable)| !variable)
        });
        let Some((path, _)) = regular else { return };
        let mut db = Database::new();
        db.load_font_file(path).unwrap();
        let faces: Vec<_> = db.faces().map(|face| face.weight).collect();

        let mut library = font_library(db);
        let (attrs, _) = library.resolve("serif", 700, Style::Normal).unwrap();
        assert!(
            faces.contains(&attrs.weight),
            "{faces:?} {:?}",
            attrs.weight
        );
    }

    fn is_variable(data: &[u8], index: u32) -> bool {
        FontRef::from_index(data, index).is_ok_and(|font| !font.axes().is_empty())
    }

    #[test]
    fn test_text_looks_the_same_from_the_caches() {
        let html = "one <b>two <i>three</i></b> \u{65e5}\u{672c} \u{1f600} one two";
        let library = Rc::new(RefCell::new(FontLibrary::new(&INSTALLED)));
        let render = || {
            let mut c = PixbufContainer::new(400, 120);
            c.font_library = Rc::clone(&library);
            draw(&mut c, html, |_| ());
            c.pixels().to_vec()
        };
        let first = render();
        assert!(render() == first);
    }

    #[test]
    fn test_cache_limits() {
        if !fonts_installed() {
            return;
        }
        let mut c = PixbufContainer::new(400, 120);
        let library = Rc::new(RefCell::new(FontLibrary::new(&INSTALLED)));
        c.font_library = Rc::clone(&library);
        draw(&mut c, "<b style='font-size:300px'>x</b>", |fonts| {
            let font = fonts.values().find(|font| font.size == 300.0).unwrap();
            let mut library = library.borrow_mut();
            for n in 0..300 {
                let text = format!("{n}").repeat(200);
                let shaped = library.shape(&text, font).unwrap();
                let texts = library.texts.values().flat_map(HashMap::values);
                let glyphs: usize = texts.map(|text| text.glyphs.len()).sum();
                assert!(glyphs * size_of::<ShapedGlyph>() <= library.text_bytes);
                assert!(library.text_bytes <= MAX_CACHE_BYTES);
                for glyph in &shaped.glyphs[..3] {
                    // As if it was another size.
                    let mut key = glyph.physical.cache_key;
                    key.font_size_bits += n;
                    library.glyph_image(key);
                }
                let images = library.images.values().flatten();
                let bytes: usize = images.map(|image| image.data.len()).sum();
                assert!(bytes <= library.image_bytes && library.image_bytes <= MAX_CACHE_BYTES);
            }
            assert!(library.images.len() < 600, "never cleared");
        });
    }

    /// Family, glyph and position of each glyph of a sans-serif text.
    fn glyphs(library: &mut FontLibrary, weight: u16, text: &str) -> Vec<(String, u16, f32)> {
        let (attrs, font) = library
            .resolve("sans-serif", weight, Style::Normal)
            .unwrap();
        let font = FontData {
            face: Some((attrs, font.id())),
            size: 16.0,
            metrics: FontMetrics::default(),
            decoration: Decoration {
                lines: TextDecorationLine::default(),
                color: Color::default(),
                thickness: 0.0,
                underline: 0.0,
                line_through: 0.0,
            },
        };
        let shaped = library.shape(text, &font).unwrap();
        let glyphs = shaped.glyphs.iter().map(|glyph| {
            let key = glyph.physical.cache_key;
            let face = library.system.db().face(key.font_id).unwrap();
            (face.families[0].0.clone(), key.glyph_id, glyph.x)
        });
        glyphs.collect()
    }

    #[test]
    fn test_fallback_family_is_the_same_for_all_weights() {
        if !fonts_installed() {
            return;
        }
        for c in ['\u{65e5}', '\u{5d0}', '\u{e01}', '\u{3b1}', '\u{2603}'] {
            let mut db = INSTALLED.db.clone();
            let covers = |face: &&FaceInfo| {
                let has = |data: &[u8], index| {
                    FontRef::from_index(data, index)
                        .is_ok_and(|font| font.charmap().map(c).is_some())
                };
                INSTALLED.db.with_face_data(face.id, has) == Some(true)
            };
            let sans = &FontLibrary::new(&INSTALLED).families["sans-serif"];
            let covering: Vec<_> = INSTALLED.db.faces().filter(covers).collect();
            let regular = |face: &&&FaceInfo| {
                face.weight == Weight::NORMAL
                    && face.style == Style::Normal
                    && weight_axis(&INSTALLED.db, face.id).is_none()
                    && face.families[0].0 != *sans
            };
            let bold =
                |face: &&&FaceInfo| face.weight == Weight::BOLD && face.families[0].0 != *sans;
            // One family with a regular face only, and a bold face of another one.
            let Some(first) = covering.iter().find(regular) else {
                continue;
            };
            let other = |face: &&&FaceInfo| bold(face) && face.families != first.families;
            let Some(second) = covering.iter().find(other) else {
                continue;
            };
            let kept = |face: &FaceInfo| {
                let family = &face.families[0].0;
                face.id == first.id
                    || face.id == second.id
                    || family == sans && !covering.iter().any(|other| other.families[0].0 == *sans)
            };
            for face in INSTALLED.db.faces().filter(|face| !kept(face)) {
                db.remove_face(face.id);
            }
            if db.len() < 3 {
                continue;
            }
            let mut library = font_library(db);
            let regular = glyphs(&mut library, 400, &c.to_string());
            for weight in [600, 700, 900] {
                let glyphs = glyphs(&mut library, weight, &c.to_string());
                assert_eq!(glyphs[0].0, regular[0].0, "{c:?} {weight}");
                assert_ne!(glyphs[0].1, 0, "{c:?} {weight}");
            }
        }
    }

    #[test]
    fn test_characters_without_a_font() {
        if !fonts_installed() {
            return;
        }
        let mut library = FontLibrary::new(&INSTALLED);
        for n in 0..10 {
            for (before, after) in [("AVA", "To"), ("\u{645}\u{631}", "\u{62d}\u{628}")] {
                // Private use, unassigned.
                for c in ['\u{10fff0}', '\u{8fff0}'] {
                    let actual = glyphs(&mut library, 400, &format!("{n}{before}{c}{after}"));
                    let same = format!("{n}{before}\u{fffd}{after}");
                    assert_eq!(actual, glyphs(&mut library, 400, &same), "{n}{before}{c}");
                }
            }
        }
        let missing = glyphs(&mut library, 400, "a\t\u{1}\u{200d}\u{fe0f}\u{ad}b");
        assert!(missing.iter().all(|glyph| glyph.1 != 0), "{missing:?}");
    }

    #[test]
    fn test_coverage_of_composed_characters() {
        let mut chars = vec![0; 0x11_0000 / 64];
        for c in "eo\u{301}\u{328}\u{304}\u{2010}\u{f1}".chars() {
            chars[c as usize / 64] |= 1 << (c as usize % 64);
        }
        let coverage = Coverage {
            chars,
            scripts: HashMap::new(),
            common: Vec::new(),
            families: Vec::new(),
        };
        for (c, expected) in [
            ('e', true),
            ('\u{e9}', true),
            ('\u{1ed}', true),
            ('\u{f1}', true),
            ('\u{2011}', true),
            ('\u{fa}', false),
            ('x', false),
            ('\u{ac00}', false),
            ('\u{1d2c0}', false),
        ] {
            assert_eq!(coverage.can_draw(c), expected, "{c:?}");
        }
    }

    #[test]
    fn test_missing_font_file() {
        let files = FONT_LIBRARY.with(|library| {
            let library = library.borrow();
            let faces = library.system.db().faces().filter_map(|face| {
                let Source::SharedFile(path, _) = &face.source else {
                    return None;
                };
                Some((path.clone(), face.families[0].0.clone()))
            });
            faces.collect::<Vec<_>>()
        });
        let Some((removed, family)) = files.first() else {
            return;
        };
        let Some((kept, _)) = files.iter().find(|(_, other)| other != family) else {
            return;
        };

        let copy = std::env::temp_dir().join(format!("litehtml-font-{}", std::process::id()));
        std::fs::copy(removed, &copy).unwrap();
        let mut db = Database::new();
        db.load_font_file(&copy).unwrap();
        db.load_font_file(kept).unwrap();
        std::fs::remove_file(&copy).unwrap();
        let mut library = font_library(db);
        let (attrs, _) = library.resolve(family, 400, Style::Normal).unwrap();
        assert_ne!(attrs.family_owned.as_family(), Family::Name(family));
    }

    #[test]
    fn test_generic_families() {
        FONT_LIBRARY.with(|library| {
            let mut library = library.borrow_mut();
            let mut family = |list: &str| {
                let (attrs, _) = library.resolve(list, 400, Style::Normal)?;
                Some(attrs.family_owned)
            };
            let sans = family("sans-serif");
            assert_eq!(family("Missing Font, SANS-SERIF, serif"), sans);
            assert_eq!(family("Missing Font"), sans);
            assert_eq!(family(""), sans);
            let mono = family("Missing Font,monospace");
            assert_eq!(mono, family("monospace"));

            for (generic, candidates) in GENERIC_FAMILIES {
                let db = library.system.db();
                let installed = |name: &&str| {
                    db.faces()
                        .any(|face| face.families.iter().any(|(family, _)| family == name))
                };
                if let Some(expected) = candidates.iter().copied().find(|name| installed(name)) {
                    assert_eq!(library.families[generic], expected);
                }
            }
        });
    }

    #[test]
    fn test_no_fonts_installed() {
        let mut c = PixbufContainer::new(200, 100);
        c.font_library = Rc::new(RefCell::new(font_library(Database::new())));
        let measure = c.text_measure_fn();
        draw(&mut c, "<ol><li>one <u>two</u></ol>", |fonts| {
            assert!(!fonts.is_empty());
            for id in fonts.keys() {
                assert!(measure("text", FontHandle(*id)) > 0.0);
            }
        });
        assert_eq!(ink(&c), 0);
    }

    #[test]
    fn test_font_size_limit() {
        assert_eq!(limit_font_size(16.0), 16.0);
        let mut c = PixbufContainer::new_with_scale(50, 50, 0.0);
        draw(&mut c, "x", |fonts| assert!(!fonts.is_empty()));
        assert_eq!(limit_font_size(60_000.0), MAX_FONT_SIZE);
        for size in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert_eq!(limit_font_size(size), 0.0);
        }

        let mut c = PixbufContainer::new_with_scale(50, 50, 2.0);
        draw(&mut c, "<p style=font-size:60000px>x", |fonts| {
            let largest = fonts.values().map(|font| font.size).fold(0.0, f32::max);
            assert_eq!(largest, MAX_FONT_SIZE * 2.0);
        });
    }

    #[test]
    fn test_font_metrics() {
        let metrics = |scale| {
            let mut c = PixbufContainer::new_with_scale(50, 50, scale);
            let mut all = Vec::new();
            let html = "<a style=font-size:9px>x<a style=font-size:16px>x<a style=font-size:31px>x";
            draw(&mut c, html, |fonts| {
                all = fonts.values().map(|font| font.metrics).collect();
            });
            all.sort_by(|a, b| a.font_size.total_cmp(&b.font_size));
            all
        };
        for m in metrics(1.0) {
            assert_eq!(m.height, (m.font_size * 1.2).ceil());
            assert_eq!(m.ascent, m.height - m.descent);
            assert_eq!(m.descent.fract(), 0.0);
            assert!(m.x_height > m.font_size * 0.3 && m.x_height < m.font_size * 0.8);
        }
        for (one, two) in metrics(1.0).iter().zip(metrics(2.0)) {
            assert!((one.x_height - two.x_height).abs() < 0.01);
            assert!((one.ch_width - two.ch_width).abs() < 0.01);
        }
    }

    #[test]
    fn test_shared_baseline() {
        if !fonts_installed() {
            return;
        }
        for scale in [1.0, 1.5, 2.0] {
            for size in 9..32 {
                let line = render(
                    &format!(
                        "<div style='color:red;font-size:{size}px'>H\
                         <span style='color:blue;font-size:16px'>H</span></div>"
                    ),
                    scale,
                );
                let marker = render(
                    &format!(
                        "<ol style='color:red;font-size:{size}px'>\
                         <li><span style='color:blue'>1.</span></ol>"
                    ),
                    scale,
                );
                for c in [line, marker] {
                    let [red, blue] = [red, blue].map(|color| bounds(&c, color).unwrap()[3]);
                    assert_eq!(red, blue, "size {size} scale {scale}");
                }
            }
        }
    }

    #[test]
    fn test_text_decoration() {
        if !fonts_installed() {
            return;
        }
        let lines = |line: &str| {
            let style = format!("font-size:40px;text-decoration:{line} red");
            let c = render(&format!("<span style='{style}'>one two x</span>"), 1.0);
            let text = bounds(&c, |p| p[3] > 0).unwrap();
            let line = bounds(&c, red).unwrap();
            let row = line[1] * 400;
            for x in line[0]..=line[2] {
                assert!(red(&c.pixels()[(row + x) * 4..][..4]), "gap at {x}");
            }
            // The ink of a letter can reach past its advance width.
            assert!(line[0] <= text[0] + 1 && line[2] + 2 >= text[2]);
            (line[1], line[3] - line[1] + 1)
        };
        // The baseline is at 40, the x-height around 20.
        assert!((41..46).contains(&lines("underline").0));
        assert_eq!(lines("overline").0, 0);
        assert!((25..35).contains(&lines("line-through").0));
        for style in ["double", "dotted", "dashed", "wavy"] {
            assert_eq!(lines(&format!("underline {style}")), lines("underline"));
        }
        assert_eq!(lines("underline 7px").1, 7);
        assert_eq!(lines("underline 10%").1, 4);
        assert_eq!(lines("underline 0.2em").1, 8);
        for length in ["0.25rem", "3pt", "1mm", "0.2ex", "0.2ch", "1vw"] {
            assert_eq!(lines(&format!("underline {length}")).1, 4, "{length}");
        }
        assert_eq!(lines("underline 0.01px").1, 1);
    }

    #[test]
    fn test_decorations_have_no_gaps_or_overlaps() {
        for scale in [1.0, 1.5, 2.0] {
            for size in 9..30 {
                let html = format!(
                    "<p style='margin:0;width:350px;text-align:justify;font-size:{size}px'>\
                     <u style='color:transparent;text-decoration-color:rgba(255,0,0,.5)'>{}",
                    "several lines <span>of</span> words ".repeat(5)
                );
                let c = render(&html, scale);
                let mut alphas: Vec<u8> = c.pixels().iter().skip(3).step_by(4).copied().collect();
                let rows = alphas.chunks(c.width() as usize);
                let mut lines = 0;
                for row in rows.filter(|row| row.iter().any(|a| *a > 0)) {
                    let end = row.iter().rposition(|a| *a > 0).unwrap();
                    assert!(
                        row[..=end].iter().all(|a| *a > 0),
                        "size {size} scale {scale}"
                    );
                    lines += usize::from(end + 1 == (350.0 * scale) as usize);
                }
                assert!(lines > 0 || !fonts_installed());
                alphas.retain(|a| *a > 0);
                alphas.dedup();
                assert!(alphas.len() <= 1, "{alphas:?} size {size} scale {scale}");
            }
        }
    }

    #[test]
    fn test_list_marker_has_no_decoration() {
        for list in ["decimal", "upper-roman", "disc"] {
            let markers = ["none", "line-through", "underline overline 5px"].map(|line| {
                let item = format!("<li style='list-style:{list};text-decoration:{line}'>done");
                let c = render(
                    &format!("<ol style='margin:0;padding-left:40px'>{item}"),
                    1.0,
                );
                let rows = c.pixels().chunks(400 * 4);
                rows.flat_map(|row| &row[..39 * 4])
                    .copied()
                    .collect::<Vec<_>>()
            });
            assert!(markers[0].iter().any(|p| *p > 0) || !fonts_installed());
            assert!(
                markers[1] == markers[0] && markers[2] == markers[0],
                "{list}"
            );
        }
    }

    #[test]
    fn test_right_to_left_text() {
        if !fonts_installed() {
            return;
        }
        // The mark makes the line right-to-left, and every font has the letters.
        let c = render("\u{200f}abc<span style='color:red'>H</span>", 1.0);
        let text = bounds(&c, |p| p[3] > 128 && p[0] == 0).unwrap();
        assert!(text[2] <= bounds(&c, red).unwrap()[0]);
    }

    #[test]
    fn test_glyphs_are_clipped_to_the_pixmap() {
        let html = "<body style='margin:-9px'><nobr style='font-size:60px'>Wide \u{1f600}";
        let mut small = PixbufContainer::new(70, 40);
        let mut large = PixbufContainer::new(400, 400);
        draw(&mut small, html, |_| ());
        draw(&mut large, html, |_| ());
        let large_rows = large.pixels().as_chunks::<1600>().0;
        for (small, large) in small.pixels().as_chunks::<280>().0.iter().zip(large_rows) {
            assert_eq!(small, &large[..280]);
        }
    }

    #[test]
    fn test_containers_share_fonts() {
        let mut first = PixbufContainer::new(200, 50);
        let mut second = PixbufContainer::new(200, 50);
        assert!(Rc::ptr_eq(&first.font_library, &second.font_library));

        let measure = first.text_measure_fn();
        let mut one = crate::Document::from_html("one", &mut first, None, None).unwrap();
        let mut two = crate::Document::from_html("two", &mut second, None, None).unwrap();
        let _ = one.render(200.0);
        let _ = two.render(200.0);
        let width = measure("text", FontHandle(1));
        assert!(width > 0.0 && width != 32.0);
        drop(one);
        drop(first);
        // The document deleted its fonts, so the width is a guess.
        assert_eq!(measure("text", FontHandle(1)), 32.0);
        let _ = two.render(100.0);
    }

    #[test]
    fn test_scale_does_not_change_units() {
        let c = PixbufContainer::new_with_scale(300, 200, 2.0);
        let media = c.get_media_features();
        assert_eq!((media.device_width, media.device_height), (300.0, 200.0));
        assert!((c.pt_to_px(11.0) - 14.667).abs() < 0.001);
    }

    /// Draw a page of 400 px width, or the part of it from `left`, `top` to `right`, `bottom`,
    /// without a clip or with one that is `clip` px larger on each side.
    fn draw_area(
        html: &str,
        height: u32,
        scale: f32,
        area: Option<[u32; 4]>,
        clip: Option<f32>,
    ) -> PixbufContainer {
        let mut c = PixbufContainer::new_with_scale(400, height, scale);
        let data = png(20, 20, |x, y| [(x * 12) as u8, (y * 12) as u8, 90, 255]);
        c.load_image_data("i", &data);
        if let Some([left, top, right, bottom]) = area {
            c.set_paint_area(left, top, right - left, bottom - top);
        }
        let html = format!("<body style='margin:0;font-size:13px'>{html}");
        let mut doc = crate::Document::from_html(&html, &mut c, None, None).unwrap();
        let _ = doc.render(400.0);
        let y = height as f32 - 80.0;
        let moved = doc.on_scroll(0.0, 13.0, 50.0, y, 50.0, y);
        assert_eq!(moved.y > 0.0, html.contains("overflow:auto"));
        let [left, top, right, bottom] = area.map_or([0.0, 0.0, 400.0, height as f32], |area| {
            let [left, top, right, bottom] = area.map(|edge| edge as f32 / scale);
            [left.floor(), top.floor(), right.ceil(), bottom.ceil()]
        });
        let clip = clip.map(|margin| Position {
            x: left - margin,
            y: top - margin,
            width: right - left + 2.0 * margin,
            height: bottom - top + 2.0 * margin,
        });
        doc.draw(DrawContext::default(), 0.0, 0.0, clip);
        drop(doc);
        let selected = |x, y, width, height| Position {
            x,
            y,
            width,
            height,
        };
        c.draw_selection_rects(&[selected(30.5, 25.3, 60.0, 9.5)]);
        c
    }

    /// Compare a render of `area` with the same pixels of the whole page.
    fn assert_is_crop(
        part: &PixbufContainer,
        whole: &PixbufContainer,
        area: [u32; 4],
        tolerance: impl Fn([u8; 4], [u8; 4]) -> u8,
        context: &str,
    ) {
        let [left, top, right, bottom] = area.map(|edge| edge as usize);
        let width = whole.width() as usize;
        let (right, bottom) = (right.min(width), bottom.min(whole.height() as usize));
        assert_eq!(part.width() as usize, right - left);
        assert_eq!(part.height() as usize, bottom - top);
        let crop = whole.pixels().chunks(width * 4).skip(top);
        for (row, expected) in part.pixels().chunks((right - left) * 4).zip(crop) {
            let expected = &expected[left * 4..right * 4];
            if row == expected {
                continue;
            }
            for (actual, expected) in row.chunks(4).zip(expected.chunks(4)) {
                let [actual, expected] = [actual, expected].map(|p| p.try_into().unwrap());
                assert_near(actual, expected, tolerance(actual, expected), context);
            }
        }
    }

    /// Compare parts of a page with the whole. `cases` have the number of levels to be off at most.
    fn assert_parts_are_crops(pages: &[(f32, u32)], clip: f32, cases: &[(u8, String)]) {
        for &(scale, offset) in pages {
            for (tolerance, html) in cases {
                let html = match offset {
                    0 => html.clone(),
                    _ => format!("<div style='height:{offset}px'></div>{html}"),
                };
                for clip in [None, Some(clip)] {
                    let whole = draw_area(&html, offset + 120, scale, None, clip);
                    // Logical, with corners either inside or outside.
                    for [left, top, right, bottom] in [
                        [0, 0, 400, 120],
                        [0, 1, 90, 45],
                        [35, 0, 120, 47],
                        [41, 33, 77, 46],
                        [67, 31, 401, 130],
                        [299, 100, 999, 999],
                    ] {
                        let physical = |edge: u32| (edge as f32 * scale) as u32;
                        let area = [left, top + offset, right, bottom + offset].map(physical);
                        let part = draw_area(&html, offset + 120, scale, Some(area), clip);
                        let context = format!("{area:?} scale {scale} clip {clip:?} {html}");
                        assert_is_crop(&part, &whole, area, |_, _| *tolerance, &context);
                    }
                }
            }
        }
    }

    /// Scale, and height of the empty space at the top.
    const SMALL_PAGES: &[(f32, u32)] = &[(1.0, 0), (1.1, 0), (1.25, 0), (2.0, 0)];
    /// tiny-skia works in tiles here.
    const LARGE_PAGES: &[(f32, u32)] = &[(1.0, 8300), (1.1, 8300)];

    fn overflow_hidden(css: &str, inner: &str) -> String {
        format!("<div style='overflow:hidden;{css}'>{inner}</div>")
    }

    const ROUNDED: &str = "margin:9.7px;width:150.3px;height:60.4px;border-radius:12px";

    #[test]
    fn test_part_of_a_document_is_a_crop() {
        let fill = "<div style='height:200px;background:red'></div>";
        let boxed = |css: &str| {
            format!("<div style='margin:9.7px;width:150.3px;height:60.4px;{css}'></div>")
        };
        let inner = overflow_hidden(
            "margin:15.3px;width:90px;height:25px;border-radius:7px 0 3px",
            fill,
        );
        let cases = [
            (0, overflow_hidden(ROUNDED, fill)),
            (0, overflow_hidden(ROUNDED, &inner)),
            (0, overflow_hidden("margin:-9px;width:150.3px;height:70.3px;border-radius:6px", fill)),
            (0, boxed("border:3px solid rgba(255,0,0,.5);border-left:5.5px dashed blue")),
            (0, boxed("border:1px dashed;border-bottom:4px double lime")),
            (0, boxed("border:2.3px solid;border-radius:12px;background:rgba(0,0,255,.6)")),
            (0, boxed("background:blue")),
            (0, "<ul style='margin:4px -8px;line-height:24px'><li><li><ul><li><ul><li></ul></ul></ul>".into()),
            (0, boxed("background:url(i) 7px 3px")),
            (0, boxed("background:url(i) -7px 3px;border-radius:9px")),
            (1, boxed("background:url(i) 7px 3px/33px 17px")),
            (1, boxed("background:url(i) 7px 3px/33px 17px no-repeat;border-radius:9px")),
            (1, "<img src=i width=130 height=71 style='margin:9.3px'>".into()),
            (2, boxed("background:linear-gradient(33deg,red,blue 40%,lime)")),
            (2, boxed("background:linear-gradient(red,blue) 5px 5px/40px 21px")),
            (2, boxed("background:linear-gradient(red,red) 9px 9px/67px 21px no-repeat;border-radius:9px")),
            (2, boxed("background:radial-gradient(red,blue 40%,lime 120%);border-radius:9px")),
            (2, boxed("background:conic-gradient(red,blue)")),
        ];
        assert_parts_are_crops(SMALL_PAGES, 0.0, &cases);
        assert_parts_are_crops(LARGE_PAGES, 0.0, &cases);
    }

    #[test]
    fn test_part_of_the_page_background_is_a_crop() {
        let page = |css: &str| format!("<style>html{{height:120px;{css}}}</style>");
        assert_parts_are_crops(
            SMALL_PAGES,
            0.0,
            &[
                (0, page("background:rgba(0,99,0,.5)")),
                (0, page("background:url(i)")),
                (
                    2,
                    page("background:linear-gradient(33deg,red,blue);height:100%"),
                ),
            ],
        );

        // litehtml puts the corners of the page at those of the clip.
        let html = page("background:red;border-radius:9px");
        let part = |clip| draw_area(&html, 120, 1.0, Some([100, 30, 140, 70]), clip);
        assert_eq!(pixel(&part(None), 0.0, 0.0), RED);
        assert_eq!(pixel(&part(Some(0.0)), 0.0, 0.0), NONE);
        assert_eq!(pixel(&part(Some(0.0)), 20.0, 20.0), RED);
    }

    #[test]
    fn test_part_of_a_text_is_a_crop() {
        if !fonts_installed() {
            return;
        }
        let text = "<b>Some</b> text, <u>WAVE</u> <s>fi</s> <i>and</i> <small>more</small> ";
        let cases = [
            (0, text.repeat(9)),
            (0, overflow_hidden(&format!("{ROUNDED};color:rgba(9,9,99,.5)"), &text.repeat(5))),
            (0, "<ol style='margin:4px -8px;line-height:24px'><li>one<li>two</ol>".into()),
            (0, format!("<div style='{ROUNDED};overflow:auto;background:#eee'>{}</div>", text.repeat(9))),
            (0, "<table border=1 style='overflow:hidden;border-radius:9px;margin:3px 9px;width:150px'><caption>x</caption>\
                 <tr><td style='background:red'>one<td>two<tr><td>three<td>four</table>".into()),
            (0, "<div style='height:900px;background:#dfd'>x</div><div style='position:fixed;left:9.7px;\
                 bottom:40.3px;width:150px;height:60px;border-radius:9px;background:blue'>fixed</div>".into()),
        ];
        // Letters can stick out of their box, and litehtml only compares that with the clip.
        assert_parts_are_crops(SMALL_PAGES, 20.0, &cases);
        assert_parts_are_crops(LARGE_PAGES, 20.0, &cases);
    }

    #[test]
    fn test_part_next_to_a_hairline() {
        let boxed = |border: &str| {
            format!(
                "<div style='position:absolute;left:40px;top:30px;width:17px;height:13px;\
                 border:{border}'></div>"
            )
        };
        let circle = "<ul style='margin:21px 9px'><li style='list-style:circle'></ul>";
        for html in [
            boxed("1px dashed"),
            boxed("1px dotted"),
            boxed(".4px dashed"),
            boxed(".4px dotted red"),
            circle.to_string(),
        ] {
            for scale in [0.8, 1.0] {
                let whole = render(&html, scale);
                let [left, top, right, bottom] = bounds(&whole, |p| p[3] > 0)
                    .unwrap()
                    .map(|edge| edge as u32);
                let tolerance = |a: [u8; 4], b: [u8; 4]| match (a[3], b[3]) {
                    (0 | 255, 0 | 255) => 0,
                    _ if html == circle => 96,
                    _ => 0,
                };
                let mut areas = Vec::new();
                for size in [1, 2, 9] {
                    areas.extend((left - 3..right + 4).map(|x| [x, top, x + size, bottom + 1]));
                    areas.extend((left - 3..right + 4).map(|x| [x, top + 2, x + size, top + 4]));
                    areas.extend((top - 3..bottom + 4).map(|y| [left, y, right + 1, y + size]));
                }
                for area in areas {
                    let mut c = PixbufContainer::new_with_scale(400, 120, scale);
                    let [left, top, right, bottom] = area;
                    c.set_paint_area(left, top, right - left, bottom - top);
                    draw(&mut c, &format!("<body style='margin:0'>{html}"), |_| ());
                    let context = format!("{area:?} scale {scale} {html}");
                    assert_is_crop(&c, &whole, area, tolerance, &context);
                }
            }
        }
    }

    #[test]
    fn test_part_far_from_the_start_of_a_background() {
        let area = [3, 29_950, 19, 29_970];
        for background in [
            "url(i)",
            "url(i) 3px 5px/13px 7px",
            "linear-gradient(red,blue) 0 0/9px 13px",
            "radial-gradient(red,blue) 0 0/9px 13px",
        ] {
            for scale in [1.1, 1.25] {
                let render = |area: Option<[u32; 4]>| {
                    let mut c = PixbufContainer::new_with_scale(16, 30_000, scale);
                    c.load_image_data("i", &quarters(8));
                    if let Some([left, top, right, bottom]) = area {
                        c.set_paint_area(left, top, right - left, bottom - top);
                    }
                    let html = format!(
                        "<body style='margin:0'><div style='height:30000px;\
                         background:{background}'></div>"
                    );
                    draw(&mut c, &html, |_| ());
                    c
                };
                let context = format!("scale {scale} {background}");
                assert_is_crop(&render(Some(area)), &render(None), area, |_, _| 2, &context);
            }
        }
    }

    #[test]
    fn test_part_that_cuts_curves() {
        let fill = "<div style='height:200px;background:red'></div>";
        let circle = "width:100px;height:100px;border-radius:50px";
        for html in [
            format!("<div style='{circle};overflow:hidden'>{fill}</div>"),
            format!("<div style='{circle};background:red'></div>"),
        ] {
            for scale in [1.0, 1.25, 2.0] {
                let whole = render(&html, scale);
                for area in [[13, 7, 60, 31], [71, 1, 83, 90], [5, 61, 300, 99]] {
                    let mut c = PixbufContainer::new_with_scale(400, 120, scale);
                    let [left, top, right, bottom] = area;
                    c.set_paint_area(left, top, right - left, bottom - top);
                    draw(&mut c, &format!("<body style='margin:0'>{html}"), |_| ());
                    let tolerance = |a: [u8; 4], b: [u8; 4]| match (a[3], b[3]) {
                        (0 | 255, 0 | 255) => 0,
                        _ => 96,
                    };
                    let context = format!("{area:?} scale {scale} {html}");
                    assert_is_crop(&c, &whole, area, tolerance, &context);
                }
            }
        }
    }

    #[test]
    fn test_paint_area_stays_in_the_document() {
        let mut c = PixbufContainer::new_with_scale(400, 121, 1.5);
        let budget = c.view().max_background_pixels();
        c.set_clip(c.viewport, BorderRadiuses::default());
        for (area, size) in [
            ([0, 0, 600, 182], (600, 182)),
            ([599, 181, 9, 9], (1, 1)),
            ([590, 7, u32::MAX, 3], (10, 3)),
            ([5, 7, 3, u32::MAX], (3, 175)),
            ([5, 7, 0, 0], (1, 1)),
            ([600, 182, 9, 9], (1, 1)),
            ([u32::MAX, 0, 9, u32::MAX], (1, 182)),
            ([u32::MAX; 4], (1, 1)),
        ] {
            let [x, y, width, height] = area;
            c.pixmap.fill(tiny_skia::Color::BLACK);
            c.set_paint_area(x, y, width, height);
            assert_eq!((c.width(), c.height()), size, "{area:?}");
            assert!(c.pixels().iter().all(|p| *p == 0));
            assert!(c.clips.stack.is_empty());
            assert_eq!(c.view().max_background_pixels(), budget);
            let viewport = c.get_viewport();
            assert_eq!((viewport.width, viewport.height), (400.0, 121.0));
            draw(&mut c, "<p style='background:red'>text", |_| ());
        }
        c.resize(400, 121);
        assert_eq!((c.width(), c.height(), c.origin), (600, 182, (0, 0)));
    }
}
