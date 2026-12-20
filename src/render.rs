//! Software rendering, text shaping, and headless image export.

use std::cell::RefCell;
use std::error::Error;
use std::path::Path;
use std::sync::Arc;

use cosmic_text::{
    Attrs, Buffer, Family, FontSystem, Metrics, Shaping, Style, SwashCache, Weight, Wrap,
};
use tiny_skia::{
    BlendMode, Color as SkColor, FilterQuality, GradientStop, LinearGradient, Mask, Paint,
    PathBuilder, Pixmap, PixmapPaint, PixmapRef, Point, SpreadMode, Stroke, Transform,
};

use crate::layout::{Rect, Size};
use crate::style::{build_rounded_rect_path, ResolvedStyle, State};
use crate::tk::{cursor_boundary, floor_char_boundary};

mod data;
use crate::widgets::{CanvasItemKind, Kind, Theme};
use crate::{Color, RtkError, Tk, Var};

mod inputs;

/// Shaping-cache key: text, size bits, family, weight, italic.
type TextKey = (String, u32, Option<String>, u16, bool);

/// Upper bound on cached shaped strings; the cache is cleared when exceeded.
const TEXT_CACHE_LIMIT: usize = 2048;
/// Upper bound on cached font-face snap results (keyed by family name).
const SNAP_CACHE_LIMIT: usize = 1024;
/// Upper bound on cached text measurements.
const MEASURE_CACHE_LIMIT: usize = 65_536;

/// Maximum number of premultiplied canvas-image buffers kept between frames.
const PREMUL_CACHE_LIMIT: usize = 16;

/// Reusable full-surface clip mask, cleared and refilled for each clipped draw.
pub(super) struct ClipMaskScratch {
    mask: Option<Mask>,
    width: u32,
    height: u32,
}

impl ClipMaskScratch {
    pub(super) const fn new() -> Self {
        Self {
            mask: None,
            width: 0,
            height: 0,
        }
    }

    /// Returns a mask covering `clip` (device px) sized to `width`×`height`.
    pub(super) fn clip(&mut self, width: u32, height: u32, clip: Rect) -> Option<&Mask> {
        if self.mask.is_none() || self.width != width || self.height != height {
            self.mask = Mask::new(width, height);
            self.width = width;
            self.height = height;
        }
        let mask = self.mask.as_mut()?;
        mask.clear();
        let r = tiny_skia::Rect::from_xywh(clip.x, clip.y, clip.width, clip.height)?;
        mask.fill_path(
            &PathBuilder::from_rect(r),
            tiny_skia::FillRule::Winding,
            false,
            Transform::identity(),
        );
        self.mask.as_ref()
    }
}

/// Shared arguments for input-widget painters, kept together so those
/// functions stay under clippy's argument cap after adding a reusable mask.
pub(super) struct InputPaint<'a> {
    pub logical: Rect,
    pub clip: Rect,
    pub scale: f32,
    pub resolved: &'a ResolvedStyle,
    pub masks: &'a mut ClipMaskScratch,
}

/// Identity of a source RGBA buffer used to look up a premultiplied copy.
///
/// `Slot` is for canvas image items and Image widgets (invalidated by
/// `content_rev`, `WidgetId.gen`, and a per-`Tk` id). `Hash` is a leftover
/// test path that also memcmps the source bytes so a 64-bit FNV collision
/// cannot return the wrong pixels.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PremulKey {
    Slot {
        tk: u64,
        widget: u32,
        gen: u32,
        index: u32,
        rev: u64,
        w: u32,
        h: u32,
    },
    #[cfg(test)]
    Hash {
        hash: u64,
        len: usize,
        w: u32,
        h: u32,
    },
}

#[cfg(test)]
fn hash_rgba(src: &[u8]) -> u64 {
    const OFFSET: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;
    let mut h = OFFSET;
    let mut chunks = src.chunks_exact(8);
    for chunk in &mut chunks {
        h ^= u64::from_le_bytes(chunk.try_into().unwrap());
        h = h.wrapping_mul(PRIME);
    }
    for &b in chunks.remainder() {
        h ^= u64::from(b);
        h = h.wrapping_mul(PRIME);
    }
    h
}

fn premultiply_rgba(src: &[u8]) -> Arc<[u8]> {
    let mut out = Vec::with_capacity(src.len());
    for chunk in src.chunks_exact(4) {
        let a = u32::from(chunk[3]);
        out.extend_from_slice(&[
            (u32::from(chunk[0]) * a / 255) as u8,
            (u32::from(chunk[1]) * a / 255) as u8,
            (u32::from(chunk[2]) * a / 255) as u8,
            chunk[3],
        ]);
    }
    out.into()
}

struct PremulEntry {
    key: PremulKey,
    premul: Arc<[u8]>,
    /// Source bytes, stored for `PremulKey::Hash` so a hash hit is memcmp'd.
    #[cfg(test)]
    src: Option<Arc<[u8]>>,
}

struct PremulCache {
    entries: Vec<PremulEntry>,
}

thread_local! {
    static PREMUL_CACHE: RefCell<PremulCache> = const { RefCell::new(PremulCache { entries: Vec::new() }) };
    static SUB_PIXMAP: RefCell<Vec<Pixmap>> = const { RefCell::new(Vec::new()) };
    static CLIP_MASKS: RefCell<ClipMaskScratch> = const { RefCell::new(ClipMaskScratch::new()) };
}

fn cached_premul(src: &[u8], key: PremulKey) -> Arc<[u8]> {
    PREMUL_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(pos) = cache.entries.iter().position(|e| e.key == key) {
            #[cfg(test)]
            let src_ok = match key {
                PremulKey::Slot { .. } => true,
                PremulKey::Hash { .. } => cache.entries[pos]
                    .src
                    .as_deref()
                    .is_some_and(|stored| stored == src),
            };
            #[cfg(not(test))]
            let src_ok = true;
            if src_ok {
                // P2: LRU. Move the hit to the back so recurring images are
                // not evicted by the FIFO order when the working set exceeds
                // the limit slightly.
                if pos + 1 != cache.entries.len() {
                    let entry = cache.entries.remove(pos);
                    cache.entries.push(entry);
                }
                return Arc::clone(&cache.entries[cache.entries.len() - 1].premul);
            }
            cache.entries.remove(pos);
        }
        let data = premultiply_rgba(src);
        #[cfg(test)]
        let src_arc = match key {
            PremulKey::Slot { .. } => None,
            PremulKey::Hash { .. } => Some(Arc::from(src)),
        };
        if cache.entries.len() >= PREMUL_CACHE_LIMIT {
            cache.entries.remove(0);
        }
        cache.entries.push(PremulEntry {
            key,
            premul: Arc::clone(&data),
            #[cfg(test)]
            src: src_arc,
        });
        data
    })
}

#[cfg(test)]
fn cached_premul_hashed(src: &[u8], w: u32, h: u32) -> Arc<[u8]> {
    cached_premul(
        src,
        PremulKey::Hash {
            hash: hash_rgba(src),
            len: src.len(),
            w,
            h,
        },
    )
}

/// Drops premul-cache entries tagged with a destroyed widget `(tk, index, gen)`.
pub(crate) fn purge_premul_cache(tk: u64, index: u32, gen: u32) {
    PREMUL_CACHE.with(|cache| {
        cache.borrow_mut().entries.retain(|e| {
            !matches!(
                e.key,
                PremulKey::Slot {
                    tk: t,
                    widget,
                    gen: g,
                    ..
                } if t == tk && widget == index && g == gen
            )
        });
    });
}

/// Drops every Slot entry belonging to a `Tk` instance (used from `Drop`).
///
/// Uses `try_with` and ignores `AccessError` so a host that stores `Tk` in
/// its own `thread_local` does not panic if this runs during thread teardown
/// after `PREMUL_CACHE` has already been destroyed.
pub(crate) fn purge_premul_tk(tk: u64) {
    let _ = PREMUL_CACHE.try_with(|cache| {
        cache
            .borrow_mut()
            .entries
            .retain(|e| !matches!(e.key, PremulKey::Slot { tk: t, .. } if t == tk));
    });
}

/// Drops Slot entries for one canvas/image item, used when `content_rev` wraps.
pub(crate) fn purge_premul_slot(tk: u64, index: u32, gen: u32, item: u32) {
    PREMUL_CACHE.with(|cache| {
        cache.borrow_mut().entries.retain(|e| {
            !matches!(
                e.key,
                PremulKey::Slot {
                    tk: t,
                    widget,
                    gen: g,
                    index: i,
                    ..
                } if t == tk && widget == index && g == gen && i == item
            )
        });
    });
}

/// Number of scratch pixmaps of different sizes kept for reuse.
const SUB_PIXMAP_POOL: usize = 4;

/// Runs `f` with a reusable widget-sized scratch pixmap of exactly `w`×`h`.
///
/// P5: a small pool keeps recently used sizes, so frames that alternate
/// between differently sized canvases, charts or images reuse a buffer
/// instead of reallocating. (A single larger buffer cannot stand in for a
/// smaller one because tiny-skia pixmaps are tightly packed by row.)
fn with_sub_pixmap<R>(w: u32, h: u32, f: impl FnOnce(&mut Pixmap) -> R) -> Option<R> {
    SUB_PIXMAP.with(|slot| {
        let mut pool = slot.borrow_mut();
        let mut pixmap = match pool.iter().position(|p| p.width() == w && p.height() == h) {
            Some(i) => pool.swap_remove(i),
            None => Pixmap::new(w, h)?,
        };
        drop(pool);
        let result = f(&mut pixmap);
        let mut pool = slot.borrow_mut();
        if pool.len() >= SUB_PIXMAP_POOL {
            pool.remove(0);
        }
        pool.push(pixmap);
        Some(result)
    })
}

/// Visible lines of `text` starting at `start_row`, each with its byte offset.
fn visible_text_lines(text: &str, start_row: usize, vis_rows: usize) -> Vec<(usize, &str)> {
    if vis_rows == 0 {
        return Vec::new();
    }
    let mut row = 0usize;
    let mut start = 0usize;
    let mut out = Vec::with_capacity(vis_rows);
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            if row >= start_row {
                out.push((start, &text[start..i]));
                if out.len() == vis_rows {
                    return out;
                }
            }
            row += 1;
            start = i + 1;
        }
    }
    if row >= start_row && out.len() < vis_rows {
        out.push((start, &text[start..]));
    }
    out
}

/// P3: snapshot of one canvas slot, used to detect whether the cached
/// display list is still valid. Compared exactly, so no hash collisions.
struct CanvasSlotSnap {
    seq: u64,
    content_rev: u64,
    item: Option<CanvasItemKind>,
}

/// P3: cached, sorted, view-translated display list of one canvas.
struct CanvasListEntry {
    tk: u64,
    widget: u32,
    gen: u32,
    view: (u32, u32),
    slots: Vec<CanvasSlotSnap>,
    cmds: Vec<PaintCmd>,
}

/// Maximum number of canvases whose display lists are cached per thread.
const CANVAS_LIST_CACHE_LIMIT: usize = 16;

thread_local! {
    static CANVAS_LISTS: RefCell<Vec<CanvasListEntry>> = const { RefCell::new(Vec::new()) };
}

fn canvas_snapshot_matches(
    snap: &[CanvasSlotSnap],
    items: &[crate::widgets::CanvasItemSlot],
) -> bool {
    snap.len() == items.len()
        && snap.iter().zip(items).all(|(s, slot)| {
            s.seq == slot.seq && s.content_rev == slot.content_rev && s.item == slot.item
        })
}

/// A canvas/chart/image draw command. Image pixels are a cached premultiplied buffer
/// so a frame does not deep-clone or re-premultiply the source `Vec<u8>`.
#[derive(Clone)]
enum PaintCmd {
    Other(CanvasItemKind),
    Image {
        x: f32,
        y: f32,
        iw: f32,
        ih: f32,
        src_w: u32,
        src_h: u32,
        premul: Arc<[u8]>,
        smooth: bool,
    },
}

fn paint_cmd_from_kind(item: CanvasItemKind) -> PaintCmd {
    match item {
        CanvasItemKind::Image {
            x,
            y,
            w,
            h,
            src_w,
            src_h,
            rgba,
            smooth,
        } => PaintCmd::Image {
            x,
            y,
            iw: w,
            ih: h,
            src_w,
            src_h,
            // This leftover path has no content_rev (Chart does not emit
            // Image items). Premultiply without the Hash cache so a source
            // Arc is not stored; live Image/Canvas paint uses PremulKey::Slot.
            premul: premultiply_rgba(&rgba),
            smooth,
        },
        other => PaintCmd::Other(other),
    }
}

fn paint_cmds_from_kinds(items: Vec<CanvasItemKind>) -> Vec<PaintCmd> {
    items.into_iter().map(paint_cmd_from_kind).collect()
}

/// Fills `only` (logical px) in device space, or the whole pixmap when `only` is `None`.
/// Uses `BlendMode::Source` so a partial fill replaces stale scratch pixels.
fn fill_background(pixmap: &mut Pixmap, only: Option<Rect>, scale: f32, color: Color) {
    let bg = tiny_skia::Color::from_rgba8(color.r, color.g, color.b, color.a);
    if let Some(only) = only {
        let x0 = (only.x * scale).floor();
        let y0 = (only.y * scale).floor();
        let x1 = ((only.x + only.width) * scale).ceil();
        let y1 = ((only.y + only.height) * scale).ceil();
        let w = pixmap.width() as f32;
        let h = pixmap.height() as f32;
        let x0 = x0.clamp(0.0, w);
        let y0 = y0.clamp(0.0, h);
        let x1 = x1.clamp(0.0, w);
        let y1 = y1.clamp(0.0, h);
        if x1 > x0 && y1 > y0 {
            if let Some(rect) = tiny_skia::Rect::from_ltrb(x0, y0, x1, y1) {
                let mut paint = Paint::default();
                paint.set_color(bg);
                paint.anti_alias = false;
                paint.blend_mode = BlendMode::Source;
                pixmap.fill_rect(rect, &paint, Transform::identity(), None);
            }
        }
        return;
    }
    pixmap.fill(bg);
}

/// Hashes the parts of a [`TextKey`] without allocating an owned key.
fn text_key_hash(
    text: &str,
    size_bits: u32,
    family: Option<&str>,
    weight: u16,
    italic: bool,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    size_bits.hash(&mut hasher);
    family.hash(&mut hasher);
    weight.hash(&mut hasher);
    italic.hash(&mut hasher);
    hasher.finish()
}

/// True when a stored [`TextKey`] equals the borrowed parts (guards against hash collisions).
fn text_key_matches(
    key: &TextKey,
    text: &str,
    size_bits: u32,
    family: Option<&str>,
    weight: u16,
    italic: bool,
) -> bool {
    key.0 == text
        && key.1 == size_bits
        && key.2.as_deref() == family
        && key.3 == weight
        && key.4 == italic
}

/// Font system, glyph cache and shaping/measurement caches used for all text drawing.
pub(crate) struct TextEngine {
    fonts: FontSystem,
    cache: SwashCache,
    /// Shaped buffers reused across frames so unchanged text is not reshaped.
    shaped: std::collections::HashMap<u64, (TextKey, Buffer)>,
    /// Measured sizes; much smaller than buffers, so it can hold many more entries.
    measured: std::collections::HashMap<u64, (TextKey, Size)>,
    /// Which family became the default sans-serif (bundled Noto Sans normally).
    default_font: crate::fonts::DefaultFont,
    /// (family, weight, italic) requests mapped to a face the family really has.
    snapped: std::collections::HashMap<(Option<String>, u16, bool), (u16, bool)>,
}

impl TextEngine {
    /// Loads system fonts plus the bundled Noto Sans and picks the default sans-serif.
    pub fn new() -> Self {
        let mut fonts = FontSystem::new();
        let default_font = crate::fonts::install(fonts.db_mut(), &crate::fonts::BUNDLED_FACES);
        Self {
            default_font,
            fonts,
            cache: SwashCache::new(),
            shaped: std::collections::HashMap::new(),
            measured: std::collections::HashMap::new(),
            snapped: std::collections::HashMap::new(),
        }
    }

    /// The family used for the default sans-serif.
    pub fn default_font(&self) -> &crate::fonts::DefaultFont {
        &self.default_font
    }

    /// Returns a cached shaped buffer, shaping and caching it on a miss.
    #[allow(dead_code)]
    fn shaped(
        &mut self,
        text: &str,
        size: f32,
        family_name: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> Option<&Buffer> {
        let hash = self.ensure_shaped(text, size, family_name, weight, italic)?;
        self.shaped.get(&hash).map(|(_, buffer)| buffer)
    }

    /// Makes sure a shaped buffer for the text is cached and returns its cache slot.
    /// Cache hits do not allocate.
    fn ensure_shaped(
        &mut self,
        text: &str,
        size: f32,
        family_name: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> Option<u64> {
        let bits = size.to_bits();
        let hash = text_key_hash(text, bits, family_name, weight, italic);
        let hit = self
            .shaped
            .get(&hash)
            .is_some_and(|(key, _)| text_key_matches(key, text, bits, family_name, weight, italic));
        if !hit {
            let buffer = self.buffer(text, size, family_name, weight, italic)?;
            if self.shaped.len() >= TEXT_CACHE_LIMIT {
                self.shaped.clear();
            }
            let key: TextKey = (
                text.to_owned(),
                bits,
                family_name.map(str::to_owned),
                weight,
                italic,
            );
            self.shaped.insert(hash, (key, buffer));
        }
        Some(hash)
    }

    /// Reports whether any font faces are loaded in the font database.
    fn has_fonts(&self) -> bool {
        self.fonts.db().faces().next().is_some()
    }

    /// Builds a shaped text buffer for the given style, returning None for missing fonts or invalid sizes.
    fn buffer(
        &mut self,
        text: &str,
        size: f32,
        family_name: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> Option<Buffer> {
        if !self.has_fonts() || !size.is_finite() || size <= 0.0 {
            return None;
        }
        let mut buffer = Buffer::new(&mut self.fonts, Metrics::new(size, size * 1.3));
        buffer.set_size(&mut self.fonts, None, None);
        buffer.set_wrap(&mut self.fonts, Wrap::None);

        let family = match family_name {
            Some(name) if name.eq_ignore_ascii_case("monospace") => Family::Monospace,
            Some(name) => Family::Name(name),
            None => Family::SansSerif,
        };
        // Ask only for a face the family has; see `fonts::snap_to_family_face`.
        let db = self.fonts.db();
        // L3: the snap cache is keyed by user-supplied family names, so bound it.
        let snap_key = (family_name.map(str::to_owned), weight, italic);
        let (weight, italic) = match self.snapped.get(&snap_key) {
            Some(&hit) => hit,
            None => {
                let snapped = crate::fonts::snap_to_family_face(db, family, weight, italic);
                if self.snapped.len() >= SNAP_CACHE_LIMIT {
                    self.snapped.clear();
                }
                self.snapped.insert(snap_key, snapped);
                snapped
            }
        };
        let mut attrs = Attrs::new().family(family).weight(Weight(weight));
        if italic {
            attrs = attrs.style(Style::Italic);
        }

        buffer.set_text(&mut self.fonts, text, attrs, Shaping::Advanced);
        buffer.shape_until_scroll(&mut self.fonts, false);
        Some(buffer)
    }

    /// Measures styled text, caching results by text, size, family, weight, and italic.
    pub fn measure_styled(
        &mut self,
        text: &str,
        size: f32,
        family: Option<&str>,
        weight: u16,
        italic: bool,
    ) -> Size {
        let bits = size.to_bits();
        let hash = text_key_hash(text, bits, family, weight, italic);
        if let Some((key, cached)) = self.measured.get(&hash) {
            if text_key_matches(key, text, bits, family, weight, italic) {
                return *cached;
            }
        }
        let width = if let Some(buffer) = self.buffer(text, size, family, weight, italic) {
            buffer
                .layout_runs()
                .map(|run| run.line_w)
                .fold(0.0_f32, f32::max)
        } else {
            text.split('\n')
                .map(|line| line.chars().count())
                .max()
                .unwrap_or(0) as f32
                * size
                * 0.6
        };
        let result = Size::new(width, text.split('\n').count() as f32 * size * 1.3);
        if self.measured.len() >= MEASURE_CACHE_LIMIT {
            self.measured.clear();
        }
        let key: TextKey = (
            text.to_owned(),
            bits,
            family.map(str::to_owned),
            weight,
            italic,
        );
        self.measured.insert(hash, (key, result));
        result
    }

    /// Measures plain text at the given size using default weight and no family.
    pub fn measure(&mut self, text: &str, size: f32) -> Size {
        self.measure_styled(text, size, None, 400, false)
    }

    /// Draws styled text into `pixmap` at `origin` (device px), clipped to `clip`.
    /// Exposed to the child `inputs` module for ring/switch/progress labels.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_styled_pub(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        appearance: (f32, Color),
        family: Option<&str>,
        weight: u16,
        italic: bool,
        origin: (f32, f32),
        clip: Rect,
        opacity: f32,
    ) {
        self.draw_styled(
            pixmap, text, appearance, family, weight, italic, origin, clip, opacity,
        );
    }

    /// Draws styled text into the pixmap at the origin, clipped and with the given opacity.
    #[allow(clippy::too_many_arguments)]
    fn draw_styled(
        &mut self,
        pixmap: &mut Pixmap,
        text: &str,
        appearance: (f32, Color),
        family: Option<&str>,
        weight: u16,
        italic: bool,
        origin: (f32, f32),
        clip: Rect,
        opacity: f32,
    ) {
        let (size, color) = appearance;
        if clip.width <= 0.0 || clip.height <= 0.0 {
            return;
        }
        let origin = (
            origin.0.round().clamp(-1.0e7, 1.0e7),
            origin.1.round().clamp(-1.0e7, 1.0e7),
        );
        let effective_alpha = (color.a as f32 * opacity).round().clamp(0.0, 255.0) as u8;
        let draw_color = cosmic_text::Color::rgba(color.r, color.g, color.b, effective_alpha);
        let Some(hash) = self.ensure_shaped(text, size, family, weight, italic) else {
            return;
        };
        let Some((_, buffer)) = self.shaped.get(&hash) else {
            return;
        };
        // Integer clip bounds in device pixels.
        let (width, height) = (pixmap.width() as i32, pixmap.height() as i32);
        let x0 = (clip.x.floor() as i32).clamp(0, width);
        let y0 = (clip.y.floor() as i32).clamp(0, height);
        let x1 = ((clip.x + clip.width).ceil() as i32).clamp(0, width);
        let y1 = ((clip.y + clip.height).ceil() as i32).clamp(0, height);
        let data = pixmap.data_mut();
        buffer.draw(
            &mut self.fonts,
            &mut self.cache,
            draw_color,
            |x, y, w, h, c| {
                let left = origin.0 as i32 + x;
                let top = origin.1 as i32 + y;
                for py in top.max(y0)..(top + h as i32).min(y1) {
                    for px in left.max(x0)..(left + w as i32).min(x1) {
                        blend_pixel(data, (py * width + px) as usize, c);
                    }
                }
            },
        );
    }
}

/// Alpha multiplier applied to indicator colours of disabled widgets.
const DISABLED_ALPHA: f32 = 0.38;

/// Maximum height of a combobox dropdown popup, in logical px.
pub(crate) const COMBO_POPUP_MAX_H: f32 = 240.0;

/// Returns how many dropdown rows fit inside the popup's maximum height.
///
/// `item_h` is the row height in logical px (see the combobox drawing code);
/// the result is at least 1 so a single row is always addressable.
pub(crate) fn combo_popup_rows_visible(item_h: f32) -> usize {
    if !item_h.is_finite() || item_h <= 0.0 {
        return 1;
    }
    ((COMBO_POPUP_MAX_H / item_h).floor() as usize).max(1)
}

/// Returns the index of the first dropdown row to draw for `rows` total rows.
///
/// The popup scrolls just enough to keep the keyboard-highlighted row visible:
/// when the highlight is at or past the last visible row the window starts at
/// `highlight + 1 - rows_visible`. Without a highlight the list starts at 0.
pub(crate) fn combo_popup_first_row(
    highlight: Option<usize>,
    rows: usize,
    rows_visible: usize,
) -> usize {
    let rows_visible = rows_visible.max(1);
    let Some(highlight) = highlight else { return 0 };
    if highlight < rows_visible {
        return 0;
    }
    let first = highlight + 1 - rows_visible;
    first.min(rows.saturating_sub(1))
}

/// Returns `c` with its alpha channel multiplied by `f` (clamped to `[0, 1]`).
fn with_alpha(c: Color, f: f32) -> Color {
    let a = (c.a as f32 * f.clamp(0.0, 1.0)).round().clamp(0.0, 255.0) as u8;
    Color::rgba(c.r, c.g, c.b, a)
}

/// Returns `(bg, fg)` for a text selection, dimming the highlight when the
/// widget is not focused.
fn selection_colors(palette: &crate::style::Palette, focused: bool) -> (Color, Color) {
    if focused {
        (palette.selection_bg, palette.selection_fg)
    } else {
        let dim = crate::style::blend(palette.selection_bg, palette.field_bg, 0.5);
        (dim, palette.fg)
    }
}

/// Source-over blend of a straight-alpha colour onto a premultiplied RGBA8 pixel.
fn blend_pixel(data: &mut [u8], index: usize, color: cosmic_text::Color) {
    let alpha = u32::from(color.a());
    if alpha == 0 {
        return;
    }
    let Some(pixel) = data.get_mut(index * 4..index * 4 + 4) else {
        return;
    };
    let inverse = 255 - alpha;
    let source = [color.r(), color.g(), color.b()];
    for (channel, value) in pixel.iter_mut().take(3).zip(source) {
        let premultiplied = u32::from(value) * alpha / 255;
        *channel = (premultiplied + u32::from(*channel) * inverse / 255).min(255) as u8;
    }
    pixel[3] = (alpha + u32::from(pixel[3]) * inverse / 255).min(255) as u8;
}

/// Fills the intersection of rect and clip with a solid color.
pub(super) fn fill(pixmap: &mut Pixmap, rect: Rect, clip: Rect, color: Color) {
    let rect = rect.intersection(clip);
    if rect.width <= 0.0 || rect.height <= 0.0 {
        return;
    }
    if let Some(rect) = tiny_skia::Rect::from_xywh(rect.x, rect.y, rect.width, rect.height) {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.r, color.g, color.b, color.a);
        paint.anti_alias = false;
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

/// Draws a rectangular outline using separate top and bottom colors, clamped to half the rect size.
pub(super) fn outline(
    pixmap: &mut Pixmap,
    rect: Rect,
    clip: Rect,
    width: f32,
    colors: (Color, Color),
) {
    let width = width.min(rect.width / 2.0).min(rect.height / 2.0);
    let (top, bottom) = colors;
    fill(
        pixmap,
        Rect::new(rect.x, rect.y, rect.width, width),
        clip,
        top,
    );
    fill(
        pixmap,
        Rect::new(rect.x, rect.y, width, rect.height),
        clip,
        top,
    );
    fill(
        pixmap,
        Rect::new(rect.x, rect.y + rect.height - width, rect.width, width),
        clip,
        bottom,
    );
    fill(
        pixmap,
        Rect::new(rect.x + rect.width - width, rect.y, width, rect.height),
        clip,
        bottom,
    );
}

/// Fills a circle approximated with cubic Béziers, clipped to the given rectangle.
fn fill_circle(
    pixmap: &mut Pixmap,
    cx: f32,
    cy: f32,
    r: f32,
    clip: Rect,
    color: Color,
    masks: &mut ClipMaskScratch,
) {
    let mut pb = PathBuilder::new();
    let d = r * 0.552_284_8;
    pb.move_to(cx, cy - r);
    pb.cubic_to(cx + d, cy - r, cx + r, cy - d, cx + r, cy);
    pb.cubic_to(cx + r, cy + d, cx + d, cy + r, cx, cy + r);
    pb.cubic_to(cx - d, cy + r, cx - r, cy + d, cx - r, cy);
    pb.cubic_to(cx - r, cy - d, cx - d, cy - r, cx, cy - r);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.r, color.g, color.b, color.a);
        paint.anti_alias = true;
        if tiny_skia::Rect::from_xywh(clip.x, clip.y, clip.width, clip.height).is_some() {
            // Fast path: when the circle plus an anti-aliasing margin lies fully inside the
            // clip, the mask would be fully opaque over every touched pixel, so skip
            // allocating and rasterising a full-surface mask.
            if clip.x <= (cx - r).floor() - 1.0
                && clip.y <= (cy - r).floor() - 1.0
                && clip.x + clip.width >= (cx + r).ceil() + 1.0
                && clip.y + clip.height >= (cy + r).ceil() + 1.0
            {
                pixmap.fill_path(
                    &path,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    Transform::identity(),
                    None,
                );
                return;
            }
            let mask = masks.clip(pixmap.width(), pixmap.height(), clip);
            pixmap.fill_path(
                &path,
                &paint,
                tiny_skia::FillRule::Winding,
                Transform::identity(),
                mask,
            );
        }
    }
}

/// B6: draws a compound (button/label) image whose pixels are logical-pixel
/// sized, so it is scaled by the DPI `scale`, clipped to the widget clip and
/// faded by the widget opacity. `at` is the device-pixel top-left corner.
#[allow(clippy::too_many_arguments)]
fn draw_compound_image(
    pixmap: &mut Pixmap,
    img: PixmapRef<'_>,
    at: (f32, f32),
    scale: f32,
    clip: Rect,
    opacity: f32,
    masks: &mut ClipMaskScratch,
) {
    let (x, y) = at;
    let dw = img.width() as f32 * scale;
    let dh = img.height() as f32 * scale;
    if !(dw > 0.0 && dh > 0.0) {
        return;
    }
    let bounds = Rect::new(x, y, dw, dh);
    if clip.intersection(bounds).width <= 0.0 || clip.intersection(bounds).height <= 0.0 {
        return;
    }
    let paint = PixmapPaint {
        opacity: opacity.clamp(0.0, 1.0),
        quality: if (scale - 1.0).abs() < 1e-3 {
            FilterQuality::Nearest
        } else {
            FilterQuality::Bilinear
        },
        ..PixmapPaint::default()
    };
    let ts = Transform::from_row(scale, 0.0, 0.0, scale, x, y);
    let covered = clip.x <= bounds.x - 1.0
        && clip.y <= bounds.y - 1.0
        && clip.x + clip.width >= bounds.x + bounds.width + 1.0
        && clip.y + clip.height >= bounds.y + bounds.height + 1.0;
    if covered {
        pixmap.draw_pixmap(0, 0, img, &paint, ts, None);
    } else if let Some(m) = masks.clip(pixmap.width(), pixmap.height(), clip) {
        pixmap.draw_pixmap(0, 0, img, &paint, ts, Some(m));
    }
}

/// Renders a styled widget background: drop shadow, rounded rect, linear gradient, border.
#[allow(clippy::too_many_arguments)]
fn render_styled_box(
    pixmap: &mut Pixmap,
    rect: Rect,
    clip: Rect,
    scale: f32,
    style: &ResolvedStyle,
    bg_override: Option<Color>,
    border_override: Option<Color>,
    masks: &mut ClipMaskScratch,
) {
    let rect_scaled = rect.scaled(scale);
    let clip_scaled = clip.scaled(scale);
    let int_clip = rect_scaled.intersection(clip_scaled);
    if int_clip.width <= 0.0 || int_clip.height <= 0.0 {
        return;
    }

    // B2: backgrounds, gradients, borders and shadows must not paint outside
    // an ancestor clip (ScrollArea viewport, parent content box). `clip` is
    // the widget rect intersected with the ancestor clip, so an edge where
    // `clip` cuts into `rect` is an ancestor-clip edge; edges where they
    // coincide are the widget's own edges, and shadows/borders may extend
    // past those. Build the ancestor clip from the cut edges only.
    const EPS: f32 = 0.01;
    let big = 1.0e6;
    let left_cut = clip_scaled.x > rect_scaled.x + EPS;
    let top_cut = clip_scaled.y > rect_scaled.y + EPS;
    let right_cut = clip_scaled.x + clip_scaled.width < rect_scaled.x + rect_scaled.width - EPS;
    let bottom_cut = clip_scaled.y + clip_scaled.height < rect_scaled.y + rect_scaled.height - EPS;
    let ancestor_clip = if left_cut || top_cut || right_cut || bottom_cut {
        let x0 = if left_cut { clip_scaled.x } else { -big };
        let y0 = if top_cut { clip_scaled.y } else { -big };
        let x1 = if right_cut {
            clip_scaled.x + clip_scaled.width
        } else {
            big
        };
        let y1 = if bottom_cut {
            clip_scaled.y + clip_scaled.height
        } else {
            big
        };
        Some(Rect::new(x0, y0, x1 - x0, y1 - y0))
    } else {
        None
    };
    let mask: Option<&Mask> = match ancestor_clip {
        Some(ac) => match masks.clip(pixmap.width(), pixmap.height(), ac) {
            Some(m) => Some(m),
            None => return,
        },
        None => None,
    };

    let radius_scaled = style.radius * scale;
    let opacity = style.opacity.clamp(0.0, 1.0);

    // 1. Drop shadow (draw offset expanding low-alpha rounded rects)
    if let Some(shadow) = style.shadow {
        if shadow.color.a > 0 {
            let blur_steps = 4;
            let max_blur = (shadow.blur * scale).max(1.0);
            for step in 1..=blur_steps {
                let factor = step as f32 / blur_steps as f32;
                let spread = factor * max_blur * 0.5;
                let alpha =
                    ((shadow.color.a as f32 / blur_steps as f32) * 0.8 * opacity).round() as u8;
                if alpha == 0 {
                    continue;
                }
                let shadow_rect = Rect::new(
                    rect_scaled.x + shadow.dx * scale - spread,
                    rect_scaled.y + shadow.dy * scale - spread,
                    rect_scaled.width + 2.0 * spread,
                    rect_scaled.height + 2.0 * spread,
                );
                if let Some(shadow_path) =
                    build_rounded_rect_path(shadow_rect, radius_scaled + spread)
                {
                    let mut paint = Paint::default();
                    paint.set_color_rgba8(shadow.color.r, shadow.color.g, shadow.color.b, alpha);
                    paint.anti_alias = true;
                    pixmap.fill_path(
                        &shadow_path,
                        &paint,
                        tiny_skia::FillRule::Winding,
                        Transform::identity(),
                        mask,
                    );
                }
            }
        }
    }

    // 2. Widget background (solid color or linear gradient)
    if let Some(path) = build_rounded_rect_path(rect_scaled, radius_scaled) {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };

        if let Some(grad) = &style.gradient {
            let angle_rad = grad.angle_deg.to_radians();
            let cx = rect_scaled.x + rect_scaled.width / 2.0;
            let cy = rect_scaled.y + rect_scaled.height / 2.0;
            // B8: CSS Images gradient-line length, |w*sin a| + |h*cos a|,
            // so the first and last stops land on the box corners.
            let half_len = (rect_scaled.width * angle_rad.sin().abs()
                + rect_scaled.height * angle_rad.cos().abs())
                / 2.0;
            let dx = angle_rad.sin() * half_len;
            let dy = -angle_rad.cos() * half_len;
            let start = Point::from_xy(cx - dx, cy - dy);
            let end = Point::from_xy(cx + dx, cy + dy);
            let stops: Vec<GradientStop> = grad
                .stops
                .iter()
                .map(|(pos, col)| {
                    let a = (col.a as f32 * opacity).round().clamp(0.0, 255.0) as u8;
                    GradientStop::new(*pos, SkColor::from_rgba8(col.r, col.g, col.b, a))
                })
                .collect();

            if let Some(shader) =
                LinearGradient::new(start, end, stops, SpreadMode::Pad, Transform::identity())
            {
                paint.shader = shader;
                pixmap.fill_path(
                    &path,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    Transform::identity(),
                    mask,
                );
            }
        } else {
            let bg = bg_override.unwrap_or(style.bg);
            let effective_alpha = (bg.a as f32 * opacity).round().clamp(0.0, 255.0) as u8;
            if effective_alpha > 0 {
                paint.set_color_rgba8(bg.r, bg.g, bg.b, effective_alpha);
                pixmap.fill_path(
                    &path,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    Transform::identity(),
                    mask,
                );
            }
        }

        // 3. Border
        let border_w = style.border_width * scale;
        if border_w > 0.0 {
            let border_c = border_override.unwrap_or(style.border_color);
            let effective_border_a = (border_c.a as f32 * opacity).round().clamp(0.0, 255.0) as u8;
            if effective_border_a > 0 {
                let mut stroke_paint = Paint::default();
                stroke_paint.set_color_rgba8(
                    border_c.r,
                    border_c.g,
                    border_c.b,
                    effective_border_a,
                );
                stroke_paint.anti_alias = true;
                let stroke = Stroke {
                    width: border_w,
                    ..Stroke::default()
                };
                pixmap.stroke_path(&path, &stroke_paint, &stroke, Transform::identity(), mask);
            }
        }
    }
}

impl Tk {
    /// Renders the whole scene at `width`×`height` into a fresh pixmap.
    ///
    /// Always performs a full render; the output is identical to the internal
    /// scene painter with no damage restriction.
    ///
    /// The snapshot is a full render of the current scene, so it also becomes
    /// the retained frame returned by [`Tk::frame`] and clears the pending
    /// redraw state. (Previously the redraw flags were cleared without
    /// refreshing the retained frame, so the next [`Tk::render_frame`] could
    /// report no damage and keep showing a stale frame.)
    pub fn render_to_pixmap(&mut self, width: u32, height: u32) -> Result<Pixmap, RtkError> {
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 16_777_216 {
            return Err(RtkError::InvalidImageSize);
        }
        self.sim_resize(width, height);
        let mut pixmap = Pixmap::new(width, height).ok_or(RtkError::InvalidImageSize)?;
        self.paint_scene(&mut pixmap, None);
        // Only adopt the snapshot as the retained frame when it has the
        // retained frame's size (or there is none yet); a differently sized
        // snapshot leaves the retained frame and the pending redraws alone,
        // so the next render_frame repaints at the window size.
        let same_size = self
            .frame
            .as_ref()
            .is_none_or(|f| f.width() == width && f.height() == height);
        if same_size {
            self.frame = Some(pixmap.clone());
            self.dirty = false;
            self.partial_dirty = false;
            self.damage.clear();
            self.coalesced = false;
        }
        Ok(pixmap)
    }

    /// Paints the scene into `pixmap`.
    ///
    /// When `only` is `Some(r)` (logical px) widgets whose clip does not
    /// intersect `r` are skipped and only that region is cleared; overlays
    /// (combobox dropdown, tooltip) are only drawn in full mode.
    pub(crate) fn paint_scene(&mut self, pixmap: &mut Pixmap, only: Option<Rect>) {
        CLIP_MASKS.with(|slot| {
            self.paint_scene_inner(pixmap, only, &mut slot.borrow_mut());
        });
    }

    fn paint_scene_inner(
        &mut self,
        pixmap: &mut Pixmap,
        only: Option<Rect>,
        masks: &mut ClipMaskScratch,
    ) {
        let pixmap: &mut Pixmap = pixmap;
        let width = pixmap.width();
        let height = pixmap.height();
        let root_style = self.resolved_style(self.root());
        let default_bg = root_style
            .as_ref()
            .map(|s| s.bg)
            .unwrap_or(match self.theme {
                Theme::Dark => Color::rgb(32, 32, 32),
                Theme::HighContrast => Color::rgb(0, 0, 0),
                _ => Color::BG,
            });
        let scale = self.scale_factor;
        fill_background(pixmap, only, scale, default_bg);

        let high_contrast = self.theme == Theme::HighContrast;
        let dark_mode = self.theme == Theme::Dark;

        // Walk by index so the paint order is not cloned every frame.
        let mut paint_index = 0;
        while let Some(id) = self.paint_order.get(paint_index).copied() {
            paint_index += 1;
            let Some(node) = self.node(id) else { continue };
            let (kind, logical, logical_clip) = (node.kind, node.rect, node.clip);
            if let Some(only) = only {
                // B9: a drop shadow is painted outside the widget clip's box
                // (offset by dx/dy and spread by up to blur/2), so a damage
                // rect that only touches a neighbour's shadow must still
                // repaint that neighbour instead of erasing its shadow.
                let mut area = logical_clip;
                if let Some(shadow) = self.resolved_style(id).and_then(|st| st.shadow) {
                    if shadow.color.a > 0 {
                        let reach =
                            shadow.blur.max(1.0) / 2.0 + shadow.dx.abs().max(shadow.dy.abs()) + 1.0;
                        let x0 = area.x.min(logical.x - reach);
                        let y0 = area.y.min(logical.y - reach);
                        let x1 = (area.x + area.width).max(logical.x + logical.width + reach);
                        let y1 = (area.y + area.height).max(logical.y + logical.height + reach);
                        area = Rect::new(x0, y0, x1 - x0, y1 - y0);
                    }
                }
                let hit = area.intersection(only);
                if hit.width <= 0.0 || hit.height <= 0.0 {
                    continue;
                }
            }
            let (cursor, old_scroll, check) = (node.cursor, node.scroll_x, node.check);
            let disabled = node.disabled;
            let image_id = node.image;

            let resolved = self.resolved_style(id).unwrap_or_default();
            let rect = logical.scaled(scale);
            let clip = logical_clip.scaled(scale);
            if clip.width <= 0.0 || clip.height <= 0.0 {
                continue;
            }

            // Interpolated colors if animating transition
            let (draw_bg, draw_fg, draw_border) = if let Some(trans) = &node.transition {
                (
                    trans.current_bg(),
                    trans.current_fg(),
                    trans.current_border(),
                )
            } else {
                (resolved.bg, resolved.fg, resolved.border_color)
            };

            // Render background, rounded corners, gradient, drop shadow, and border
            if kind != Kind::Radiobutton && kind != Kind::Checkbutton {
                render_styled_box(
                    pixmap,
                    logical,
                    logical_clip,
                    scale,
                    &resolved,
                    Some(draw_bg),
                    Some(draw_border),
                    masks,
                );
            }

            // High contrast or focused focus ring
            if self.focused == Some(id) && kind.focusable() && !disabled {
                let focus_color = self.style_engine.tokens().palette.focus;
                let ring_w = if high_contrast {
                    3.0 * scale
                } else {
                    2.0 * scale
                };
                if resolved.radius > 0.0 && !high_contrast {
                    if let Some(path) = build_rounded_rect_path(
                        rect.inset(2.0 * scale, 2.0 * scale),
                        (resolved.radius - 2.0).max(0.0) * scale,
                    ) {
                        let mut p = Paint::default();
                        p.set_color_rgba8(
                            focus_color.r,
                            focus_color.g,
                            focus_color.b,
                            focus_color.a,
                        );
                        p.anti_alias = true;
                        let stroke = Stroke {
                            width: ring_w,
                            ..Stroke::default()
                        };
                        pixmap.stroke_path(&path, &p, &stroke, Transform::identity(), None);
                    }
                } else {
                    outline(
                        pixmap,
                        rect.inset(2.0 * scale, 2.0 * scale),
                        clip,
                        ring_w,
                        (focus_color, focus_color),
                    );
                }
            }

            if kind == Kind::Frame {
                continue;
            }

            match kind {
                Kind::Scale => {
                    let track = logical.inset(12.0, 0.0);
                    let y = logical.y + logical.height / 2.0;
                    let track_color = resolved.border_color;
                    fill(
                        pixmap,
                        Rect::new(track.x, y - 2.0, track.width, 4.0).scaled(scale),
                        clip,
                        track_color,
                    );
                    let x = track.x + track.width * self.scale_fraction(id);
                    let thumb_rect = Rect::new(x - 5.0, y - 9.0, 10.0, 18.0);
                    let thumb_color = resolved.fg;
                    fill(pixmap, thumb_rect.scaled(scale), clip, thumb_color);
                }
                Kind::ProgressBar => {
                    inputs::draw_progress_bar(self, pixmap, id, logical, clip, scale, &resolved);
                }
                Kind::ProgressRing => {
                    inputs::draw_ring(
                        self,
                        pixmap,
                        id,
                        InputPaint {
                            logical,
                            clip,
                            scale,
                            resolved: &resolved,
                            masks,
                        },
                    );
                }
                Kind::Switch => {
                    inputs::draw_switch(
                        self,
                        pixmap,
                        id,
                        InputPaint {
                            logical,
                            clip,
                            scale,
                            resolved: &resolved,
                            masks,
                        },
                    );
                }
                Kind::Slider => {
                    inputs::draw_slider(
                        self,
                        pixmap,
                        id,
                        InputPaint {
                            logical,
                            clip,
                            scale,
                            resolved: &resolved,
                            masks,
                        },
                    );
                }
                Kind::DoubleSpinbox => {
                    inputs::draw_dspin(self, pixmap, id, logical, clip, scale, &resolved);
                }
                Kind::Text => {
                    let inner = logical.inset(4.0, 4.0);
                    let line_h = (resolved.font_size * 1.3 + 4.0).max(16.0);
                    let start_row = node.text_scroll_row;
                    let vis_rows = node.text_dimensions.1;
                    let text_cursor = node.cursor;
                    let preedit = self.ime_preedit().and_then(|(pid, s, _)| {
                        if pid == id {
                            Some(s.to_owned())
                        } else {
                            None
                        }
                    });
                    let selection = if preedit.is_some() {
                        None
                    } else {
                        self.selection_of(id)
                    };
                    let focused = self.focused == Some(id);
                    let (sel_bg, sel_fg) =
                        selection_colors(&self.style_engine.tokens().palette, focused);

                    // Own only the visible window and the caret-line prefix so the
                    // full document is not cloned on every paint.
                    let caret = floor_char_boundary(&node.text, text_cursor);
                    let before = node.text.get(..caret).unwrap_or_default();
                    let cur_line = before.matches('\n').count();
                    let caret_line_start = before.rfind('\n').map_or(0, |i| i + 1);
                    let col_str = before
                        .get(caret_line_start..)
                        .unwrap_or_default()
                        .to_owned();
                    let mut visible_lines: Vec<(usize, String)> =
                        visible_text_lines(&node.text, start_row, vis_rows)
                            .into_iter()
                            .map(|(off, line)| (off, line.to_owned()))
                            .collect();
                    if let Some(p) = preedit.as_ref() {
                        if cur_line >= start_row {
                            let vis_idx = cur_line - start_row;
                            if vis_idx < visible_lines.len() {
                                let start = visible_lines[vis_idx].0;
                                let col = floor_char_boundary(
                                    &visible_lines[vis_idx].1,
                                    caret.saturating_sub(start),
                                );
                                let line = &visible_lines[vis_idx].1;
                                let mut spliced = String::with_capacity(line.len() + p.len());
                                spliced.push_str(&line[..col]);
                                spliced.push_str(p);
                                spliced.push_str(&line[col..]);
                                visible_lines[vis_idx].1 = spliced;
                            }
                        }
                    }

                    let text_clip = clip.intersection(inner.scaled(scale));

                    // Selection highlight per visible line.
                    if let Some((sel_start, sel_end)) = selection {
                        for (row, (line_start, line)) in visible_lines.iter().enumerate() {
                            let line_end = line_start + line.len();
                            let seg_start = sel_start.max(*line_start);
                            let seg_end = sel_end.min(line_end);
                            if seg_start >= seg_end {
                                continue;
                            }
                            let x0 = self
                                .measure_with(&line[..seg_start - *line_start], &resolved)
                                .width;
                            let x1 = self
                                .measure_with(&line[..seg_end - *line_start], &resolved)
                                .width;
                            let row_y = inner.y + row as f32 * line_h;
                            let sel_rect = Rect::new(
                                inner.x + x0,
                                row_y + 2.0,
                                (x1 - x0).max(1.0),
                                line_h - 2.0,
                            );
                            fill(pixmap, sel_rect.scaled(scale), text_clip, sel_bg);
                        }
                    }

                    for (row, (_line_start, line)) in visible_lines.iter().enumerate() {
                        let row_y = inner.y + row as f32 * line_h;
                        let origin = (inner.x * scale, (row_y + 2.0) * scale);
                        self.text_engine.draw_styled(
                            pixmap,
                            line,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            origin,
                            text_clip,
                            resolved.opacity,
                        );
                    }
                    if let Some(p) = &preedit {
                        if cur_line >= start_row && cur_line < start_row + vis_rows {
                            let col_w = self.measure_with(&col_str, &resolved).width;
                            let preedit_w = self.measure_with(p, &resolved).width;
                            let row_y = inner.y + (cur_line - start_row) as f32 * line_h;
                            fill(
                                pixmap,
                                Rect::new(
                                    inner.x + col_w,
                                    row_y + 2.0 + resolved.font_size * 1.3,
                                    preedit_w.max(1.0),
                                    1.0,
                                )
                                .scaled(scale),
                                text_clip,
                                draw_fg,
                            );
                        }
                    }

                    // Redraw selected glyphs in the selection foreground.
                    if let Some((sel_start, sel_end)) = selection {
                        for (row, (line_start, line)) in visible_lines.iter().enumerate() {
                            let line_end = line_start + line.len();
                            let seg_start = sel_start.max(*line_start);
                            let seg_end = sel_end.min(line_end);
                            if seg_start >= seg_end {
                                continue;
                            }
                            let x0 = self
                                .measure_with(&line[..seg_start - *line_start], &resolved)
                                .width;
                            let row_y = inner.y + row as f32 * line_h;
                            let seg_text = &line[seg_start - *line_start..seg_end - *line_start];
                            self.text_engine.draw_styled(
                                pixmap,
                                seg_text,
                                (resolved.font_size * scale, sel_fg),
                                resolved.font_family.as_deref(),
                                resolved.font_weight,
                                resolved.italic,
                                ((inner.x + x0) * scale, (row_y + 2.0) * scale),
                                text_clip,
                                resolved.opacity,
                            );
                        }
                    }

                    if self.focused == Some(id)
                        && !disabled
                        && cur_line >= start_row
                        && cur_line < start_row + vis_rows
                    {
                        let caret_x = self.measure_with(&col_str, &resolved).width;
                        let row_y = inner.y + (cur_line - start_row) as f32 * line_h;
                        fill(
                            pixmap,
                            Rect::new(inner.x + caret_x, row_y + 2.0, 1.5, line_h - 2.0)
                                .scaled(scale),
                            text_clip,
                            draw_fg,
                        );
                    }
                }
                Kind::Combobox => {
                    let inner = Rect::new(
                        logical.x,
                        logical.y,
                        (logical.width - 24.0).max(0.0),
                        logical.height,
                    );
                    let editable = node.combo_editable;
                    let cur_str = if editable {
                        node.text.clone()
                    } else {
                        self.combobox_get(id).map(|(_, s)| s).unwrap_or_default()
                    };
                    let origin = (
                        (inner.x + 6.0) * scale,
                        (inner.y + (inner.height - resolved.font_size * 1.3) / 2.0) * scale,
                    );
                    let text_clip = clip.intersection(inner.scaled(scale));
                    if editable {
                        let text: &str = cur_str.as_str();
                        let cursor = cursor_boundary(text, node.cursor);
                        let old_scroll_x = node.scroll_x;
                        let caret = self
                            .measure_with(text.get(..cursor).unwrap_or_default(), &resolved)
                            .width;
                        // Text is drawn at `inner.x - scroll + 6.0` and clipped to
                        // `inner`, so reserve 6 px on each side plus 1 px for the
                        // caret; otherwise the caret at the end of overflowing text
                        // would land outside the clip and disappear.
                        let available = (inner.width - 13.0).max(0.0);
                        let mut scroll = old_scroll_x.max(0.0);
                        if caret < scroll {
                            scroll = caret;
                        } else if caret > scroll + available {
                            scroll = caret - available;
                        }
                        let total = self.measure_with(text, &resolved).width;
                        scroll = scroll.min((total - available).max(0.0));
                        if let Some(node) = self.node_mut(id) {
                            node.scroll_x = scroll;
                            node.cursor = cursor;
                        }
                        let text_origin = ((inner.x - scroll + 6.0) * scale, origin.1);
                        let selection = self.selection_of(id);
                        if let Some((sel_start, sel_end)) = selection {
                            let focused = self.focused == Some(id);
                            let (sel_bg, _) =
                                selection_colors(&self.style_engine.tokens().palette, focused);
                            let x0 = self
                                .measure_with(text.get(..sel_start).unwrap_or_default(), &resolved)
                                .width;
                            let x1 = self
                                .measure_with(text.get(..sel_end).unwrap_or_default(), &resolved)
                                .width;
                            let sel_rect = Rect::new(
                                inner.x - scroll + 6.0 + x0,
                                inner.y,
                                (x1 - x0).max(1.0),
                                inner.height,
                            );
                            fill(pixmap, sel_rect.scaled(scale), text_clip, sel_bg);
                        }
                        self.text_engine.draw_styled(
                            pixmap,
                            text,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            text_origin,
                            text_clip,
                            resolved.opacity,
                        );
                        if let Some((sel_start, sel_end)) = selection {
                            let focused = self.focused == Some(id);
                            let (_, sel_fg) =
                                selection_colors(&self.style_engine.tokens().palette, focused);
                            let x0 = self
                                .measure_with(text.get(..sel_start).unwrap_or_default(), &resolved)
                                .width;
                            let sel_text = text.get(sel_start..sel_end).unwrap_or_default();
                            self.text_engine.draw_styled(
                                pixmap,
                                sel_text,
                                (resolved.font_size * scale, sel_fg),
                                resolved.font_family.as_deref(),
                                resolved.font_weight,
                                resolved.italic,
                                ((inner.x - scroll + 6.0 + x0) * scale, origin.1),
                                text_clip,
                                resolved.opacity,
                            );
                        }
                        if self.focused == Some(id) && !disabled {
                            fill(
                                pixmap,
                                Rect::new(
                                    inner.x - scroll + 6.0 + caret,
                                    inner.y,
                                    1.0,
                                    inner.height,
                                )
                                .scaled(scale),
                                text_clip,
                                draw_fg,
                            );
                        }
                    } else {
                        self.text_engine.draw_styled(
                            pixmap,
                            &cur_str,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            origin,
                            text_clip,
                            resolved.opacity,
                        );
                    }

                    let arrow_rect = Rect::new(
                        logical.x + logical.width - 22.0,
                        logical.y,
                        22.0,
                        logical.height,
                    )
                    .scaled(scale);
                    let arrow_text = "▼";
                    let am = self.measure(arrow_text, 10.0);
                    self.text_engine.draw_styled(
                        pixmap,
                        arrow_text,
                        (10.0 * scale, draw_fg),
                        None,
                        400,
                        false,
                        (
                            arrow_rect.x + (arrow_rect.width - am.width * scale) / 2.0,
                            arrow_rect.y + (arrow_rect.height - am.height * scale) / 2.0,
                        ),
                        clip,
                        resolved.opacity,
                    );
                }
                Kind::Menubar => {
                    let titles = node.menubar_titles.clone();
                    let mut cur_x = logical.x;
                    let active = self.menus.active_bar == Some(id);
                    let open_menu = self.menus.open.first().map(|o| o.menu);
                    let sel_bg = self.style_engine.tokens().palette.select_bg;
                    for (title, menu) in titles.iter() {
                        let tw = self.measure_with(title, &resolved).width + 24.0;
                        let tab = Rect::new(cur_x, logical.y, tw, logical.height);
                        if active && open_menu == Some(*menu) {
                            fill(pixmap, tab.scaled(scale), clip, sel_bg);
                        }
                        let origin = (
                            (cur_x + 12.0) * scale,
                            (logical.y + (logical.height - resolved.font_size * 1.3) / 2.0) * scale,
                        );
                        self.text_engine.draw_styled(
                            pixmap,
                            title,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            origin,
                            clip.intersection(tab.scaled(scale)),
                            resolved.opacity,
                        );
                        cur_x += tw;
                    }
                }
                Kind::Table => {
                    data::draw_table(self, pixmap, id, logical, logical_clip, scale, &resolved);
                }
                Kind::TreeView => {
                    data::draw_tree(self, pixmap, id, logical, logical_clip, scale, &resolved);
                }
                Kind::Notebook => {
                    let strip_h = 32.0;
                    let mut cur_x = logical.x;
                    let sel = node.notebook_selected;
                    let accent = self.style_engine.tokens().palette.accent;
                    fill(
                        pixmap,
                        Rect::new(logical.x, logical.y + strip_h - 1.0, logical.width, 1.0)
                            .scaled(scale),
                        clip,
                        resolved.border_color,
                    );

                    let pages = node.notebook_pages.clone();
                    for (idx, (_, title)) in pages.iter().enumerate() {
                        let tm = self.measure_with(title, &resolved);
                        let tab_w = tm.width + 24.0;
                        let tab_rect = Rect::new(cur_x, logical.y, tab_w, strip_h);
                        let is_selected = idx == sel;

                        if is_selected {
                            fill(
                                pixmap,
                                tab_rect.scaled(scale),
                                clip,
                                crate::style::blend(resolved.bg, accent, 0.15),
                            );
                            fill(
                                pixmap,
                                Rect::new(cur_x, logical.y + strip_h - 2.5, tab_w, 2.5)
                                    .scaled(scale),
                                clip,
                                accent,
                            );
                        }

                        let origin = (
                            (cur_x + 12.0) * scale,
                            (logical.y + (strip_h - tm.height) / 2.0) * scale,
                        );
                        self.text_engine.draw_styled(
                            pixmap,
                            title,
                            (
                                resolved.font_size * scale,
                                if is_selected { accent } else { draw_fg },
                            ),
                            resolved.font_family.as_deref(),
                            if is_selected {
                                700
                            } else {
                                resolved.font_weight
                            },
                            false,
                            origin,
                            clip.intersection(tab_rect.scaled(scale)),
                            resolved.opacity,
                        );
                        cur_x += tab_w;
                    }
                }
                Kind::Entry => {
                    let inner = logical.inset(6.0, 5.0);
                    let text = self.widget_text(id).unwrap_or_default();
                    let cursor = cursor_boundary(&text, cursor);
                    let caret = self
                        .measure_with(text.get(..cursor).unwrap_or_default(), &resolved)
                        .width;
                    let available = (inner.width - 1.0).max(0.0);
                    let mut scroll = old_scroll.max(0.0);
                    if caret < scroll {
                        scroll = caret;
                    } else if caret > scroll + available {
                        scroll = caret - available;
                    }
                    let total = self.measure_with(&text, &resolved).width;
                    scroll = scroll.min((total - available).max(0.0));
                    if let Some(node) = self.node_mut(id) {
                        node.scroll_x = scroll;
                        node.cursor = cursor;
                    }
                    let origin = (
                        (inner.x - scroll) * scale,
                        (logical.y + (logical.height - resolved.font_size * 1.3) / 2.0) * scale,
                    );
                    let text_clip = clip.intersection(inner.scaled(scale));
                    let preedit = self.ime_preedit().and_then(|(pid, s, _)| {
                        if pid == id {
                            Some(s.to_owned())
                        } else {
                            None
                        }
                    });
                    if let Some(preedit) = preedit {
                        let before = text.get(..cursor).unwrap_or_default();
                        let after = text.get(cursor..).unwrap_or_default();
                        let before_w = self.measure_with(before, &resolved).width;
                        let preedit_w = self.measure_with(&preedit, &resolved).width;
                        self.text_engine.draw_styled(
                            pixmap,
                            before,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            origin,
                            text_clip,
                            resolved.opacity,
                        );
                        self.text_engine.draw_styled(
                            pixmap,
                            &preedit,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            ((inner.x - scroll + before_w) * scale, origin.1),
                            text_clip,
                            resolved.opacity,
                        );
                        self.text_engine.draw_styled(
                            pixmap,
                            after,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            ((inner.x - scroll + before_w + preedit_w) * scale, origin.1),
                            text_clip,
                            resolved.opacity,
                        );
                        let underline_y = (logical.y
                            + (logical.height + resolved.font_size * 1.3) / 2.0)
                            .min(logical.y + logical.height - 1.0);
                        fill(
                            pixmap,
                            Rect::new(
                                inner.x - scroll + before_w,
                                underline_y,
                                preedit_w.max(1.0),
                                1.0,
                            )
                            .scaled(scale),
                            text_clip,
                            draw_fg,
                        );
                    } else {
                        // Selection highlight behind the glyphs.
                        let selection = self.selection_of(id);
                        if let Some((sel_start, sel_end)) = selection {
                            let focused = self.focused == Some(id);
                            let (sel_bg, _) =
                                selection_colors(&self.style_engine.tokens().palette, focused);
                            let x0 = self
                                .measure_with(text.get(..sel_start).unwrap_or_default(), &resolved)
                                .width;
                            let x1 = self
                                .measure_with(text.get(..sel_end).unwrap_or_default(), &resolved)
                                .width;
                            let sel_rect = Rect::new(
                                inner.x - scroll + x0,
                                inner.y,
                                (x1 - x0).max(1.0),
                                inner.height,
                            );
                            fill(pixmap, sel_rect.scaled(scale), text_clip, sel_bg);
                        }
                        self.text_engine.draw_styled(
                            pixmap,
                            &text,
                            (resolved.font_size * scale, draw_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            origin,
                            text_clip,
                            resolved.opacity,
                        );
                        // Redraw the selected glyphs in the selection foreground.
                        if let Some((sel_start, sel_end)) = selection {
                            let focused = self.focused == Some(id);
                            let (_, sel_fg) =
                                selection_colors(&self.style_engine.tokens().palette, focused);
                            let x0 = self
                                .measure_with(text.get(..sel_start).unwrap_or_default(), &resolved)
                                .width;
                            let sel_text = text.get(sel_start..sel_end).unwrap_or_default();
                            self.text_engine.draw_styled(
                                pixmap,
                                sel_text,
                                (resolved.font_size * scale, sel_fg),
                                resolved.font_family.as_deref(),
                                resolved.font_weight,
                                resolved.italic,
                                ((inner.x - scroll + x0) * scale, origin.1),
                                text_clip,
                                resolved.opacity,
                            );
                        }
                    }
                    if self.focused == Some(id) && !disabled {
                        fill(
                            pixmap,
                            Rect::new(inner.x - scroll + caret, inner.y, 1.0, inner.height)
                                .scaled(scale),
                            text_clip,
                            draw_fg,
                        );
                    }
                }
                Kind::Spinbox => {
                    let inner = Rect::new(
                        logical.x,
                        logical.y,
                        (logical.width - 20.0).max(0.0),
                        logical.height,
                    );
                    let text = format!(
                        "{}",
                        node.scale.and_then(|v| v.get(self)).unwrap_or(node.range.0)
                    );
                    let origin = (
                        (inner.x + 6.0) * scale,
                        (inner.y + (inner.height - resolved.font_size * 1.3) / 2.0) * scale,
                    );
                    let text_clip = clip.intersection(inner.scaled(scale));
                    self.text_engine.draw_styled(
                        pixmap,
                        &text,
                        (resolved.font_size * scale, draw_fg),
                        resolved.font_family.as_deref(),
                        resolved.font_weight,
                        resolved.italic,
                        origin,
                        text_clip,
                        resolved.opacity,
                    );
                    // Buttons on the right
                    let btn_rect = Rect::new(
                        logical.x + logical.width - 20.0,
                        logical.y,
                        20.0,
                        logical.height,
                    )
                    .scaled(scale);
                    fill(
                        pixmap,
                        btn_rect,
                        clip,
                        if dark_mode {
                            Color::rgb(55, 55, 55)
                        } else {
                            Color::BG
                        },
                    );
                    outline(
                        pixmap,
                        btn_rect,
                        clip,
                        scale,
                        (resolved.border_color, resolved.border_color),
                    );
                    let half_h = btn_rect.height / 2.0;
                    fill(
                        pixmap,
                        Rect::new(btn_rect.x, btn_rect.y + half_h, btn_rect.width, scale),
                        clip,
                        resolved.border_color,
                    );
                    let up_text = "▲";
                    let dn_text = "▼";
                    let up_m = self.measure(up_text, 8.0);
                    let dn_m = self.measure(dn_text, 8.0);
                    self.text_engine.draw_styled(
                        pixmap,
                        up_text,
                        (8.0 * scale, draw_fg),
                        None,
                        400,
                        false,
                        (
                            btn_rect.x + (btn_rect.width - up_m.width * scale) / 2.0,
                            btn_rect.y + (half_h - up_m.height * scale) / 2.0,
                        ),
                        clip,
                        resolved.opacity,
                    );
                    self.text_engine.draw_styled(
                        pixmap,
                        dn_text,
                        (8.0 * scale, draw_fg),
                        None,
                        400,
                        false,
                        (
                            btn_rect.x + (btn_rect.width - dn_m.width * scale) / 2.0,
                            btn_rect.y + half_h + (half_h - dn_m.height * scale) / 2.0,
                        ),
                        clip,
                        resolved.opacity,
                    );
                }
                Kind::Listbox => {
                    let line_h = (resolved.font_size * 1.3 + 4.0).max(16.0);
                    let start = node.list_scroll;
                    let count = node.list_height;
                    // Clone only the visible rows, not the whole list.
                    let items: Vec<String> = node
                        .list_items
                        .iter()
                        .skip(start)
                        .take(count)
                        .cloned()
                        .collect();
                    let sel = node.list_selection;
                    let sel_bg = self.style_engine.tokens().palette.select_bg;
                    let sel_fg = self.style_engine.tokens().palette.select_fg;
                    for i in 0..count {
                        let item_idx = start + i;
                        let Some(item_text) = items.get(i) else { break };
                        let row_rect = Rect::new(
                            logical.x + 2.0,
                            logical.y + 2.0 + (i as f32) * line_h,
                            logical.width - 4.0,
                            line_h,
                        );
                        let is_selected = sel == Some(item_idx);
                        if is_selected {
                            fill(pixmap, row_rect.scaled(scale), clip, sel_bg);
                        }
                        let item_fg = if is_selected { sel_fg } else { draw_fg };
                        let origin = (
                            (row_rect.x + 4.0) * scale,
                            (row_rect.y + (row_rect.height - resolved.font_size * 1.3) / 2.0)
                                * scale,
                        );
                        self.text_engine.draw_styled(
                            pixmap,
                            item_text,
                            (resolved.font_size * scale, item_fg),
                            resolved.font_family.as_deref(),
                            resolved.font_weight,
                            resolved.italic,
                            origin,
                            clip.intersection(row_rect.scaled(scale)),
                            resolved.opacity,
                        );
                    }
                }
                Kind::Scrollbar => {
                    let horizontal = node.inputs.as_ref().is_some_and(|s| s.scrollbar_horizontal);
                    if horizontal {
                        let target_info = node
                            .scroll_target
                            .and_then(|tid| self.scroll_metrics_x(tid));
                        if let Some((total, visible, scroll)) = target_info {
                            let track_w = logical.width.max(0.0);
                            let ratio = if total > 0.0 { visible / total } else { 1.0 };
                            let thumb_w = (track_w * ratio).max(16.0).min(track_w);
                            let avail = track_w - thumb_w;
                            let max_scroll = total - visible;
                            let thumb_x = if max_scroll > 0.0 {
                                avail * (scroll / max_scroll).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let thumb_rect = Rect::new(
                                logical.x + thumb_x,
                                logical.y + 1.0,
                                thumb_w,
                                (logical.height - 2.0).max(0.0),
                            )
                            .scaled(scale);
                            let thumb_color = resolved.fg;
                            fill(pixmap, thumb_rect, clip, thumb_color);
                        }
                    } else {
                        let target_info =
                            node.scroll_target.and_then(|tid| self.scroll_metrics(tid));
                        if let Some((total, visible, scroll)) = target_info {
                            let track_h = logical.height.max(0.0);
                            let ratio = if total > 0.0 { visible / total } else { 1.0 };
                            let thumb_h = (track_h * ratio).max(16.0).min(track_h);
                            let avail = track_h - thumb_h;
                            let max_scroll = total - visible;
                            let thumb_y = if max_scroll > 0.0 {
                                avail * (scroll / max_scroll).clamp(0.0, 1.0)
                            } else {
                                0.0
                            };
                            let thumb_rect = Rect::new(
                                logical.x + 1.0,
                                logical.y + thumb_y,
                                (logical.width - 2.0).max(0.0),
                                thumb_h,
                            )
                            .scaled(scale);
                            let thumb_color = resolved.fg;
                            fill(pixmap, thumb_rect, clip, thumb_color);
                        }
                    }
                }
                Kind::Radiobutton => {
                    let circle_cx = (logical.x + 12.0) * scale;
                    let circle_cy = (logical.y + logical.height / 2.0) * scale;
                    let circle_r = 6.0 * scale;
                    let palette = self.style_engine.tokens().palette;
                    let dim = if disabled { DISABLED_ALPHA } else { 1.0 };
                    let inner_bg = with_alpha(palette.field_bg, dim);
                    fill_circle(
                        pixmap, circle_cx, circle_cy, circle_r, clip, inner_bg, masks,
                    );
                    let mut pb = PathBuilder::new();
                    let d = circle_r * 0.552_284_8;
                    pb.move_to(circle_cx, circle_cy - circle_r);
                    pb.cubic_to(
                        circle_cx + d,
                        circle_cy - circle_r,
                        circle_cx + circle_r,
                        circle_cy - d,
                        circle_cx + circle_r,
                        circle_cy,
                    );
                    pb.cubic_to(
                        circle_cx + circle_r,
                        circle_cy + d,
                        circle_cx + d,
                        circle_cy + circle_r,
                        circle_cx,
                        circle_cy + circle_r,
                    );
                    pb.cubic_to(
                        circle_cx - d,
                        circle_cy + circle_r,
                        circle_cx - circle_r,
                        circle_cy + d,
                        circle_cx - circle_r,
                        circle_cy,
                    );
                    pb.cubic_to(
                        circle_cx - circle_r,
                        circle_cy - d,
                        circle_cx - d,
                        circle_cy - circle_r,
                        circle_cx,
                        circle_cy - circle_r,
                    );
                    pb.close();
                    if let Some(path) = pb.finish() {
                        let mut paint = Paint::default();
                        let border_c = with_alpha(palette.muted, dim);
                        paint.set_color_rgba8(border_c.r, border_c.g, border_c.b, border_c.a);
                        paint.anti_alias = true;
                        let sw = if high_contrast { 2.0 * scale } else { scale };
                        pixmap.stroke_path(
                            &path,
                            &paint,
                            &Stroke {
                                width: sw,
                                ..Stroke::default()
                            },
                            Transform::identity(),
                            None,
                        );
                    }
                    let is_selected =
                        node.radio_var.and_then(|v| v.get(self)) == Some(node.radio_value);
                    if is_selected {
                        let dot_color = with_alpha(palette.accent, dim);
                        fill_circle(
                            pixmap,
                            circle_cx,
                            circle_cy,
                            3.5 * scale,
                            clip,
                            dot_color,
                            masks,
                        );
                    }
                    let text = node.text.clone();
                    let measured = self.measure_with(&text, &resolved);
                    let origin = (
                        (logical.x + 24.0) * scale,
                        (logical.y + (logical.height - measured.height) / 2.0) * scale,
                    );
                    self.text_engine.draw_styled(
                        pixmap,
                        &text,
                        (resolved.font_size * scale, draw_fg),
                        resolved.font_family.as_deref(),
                        resolved.font_weight,
                        resolved.italic,
                        origin,
                        clip,
                        resolved.opacity,
                    );
                }
                Kind::Canvas | Kind::Chart | Kind::Image => {
                    let w = rect.width.round() as u32;
                    let h = rect.height.round() as u32;
                    if w > 0 && h > 0 {
                        let palette = self.style_engine.tokens().palette;
                        let sub_bg = if kind == Kind::Chart {
                            palette.surface
                        } else if kind == Kind::Image {
                            palette.bg
                        } else {
                            draw_bg
                        };
                        let draw_list: Vec<PaintCmd> = if kind == Kind::Chart {
                            paint_cmds_from_kinds(match node.chart.as_deref() {
                                Some(state) => crate::chart::build_items(
                                    state,
                                    logical.width,
                                    logical.height,
                                    &palette,
                                    resolved.font_size,
                                ),
                                None => Vec::new(),
                            })
                        } else if kind == Kind::Image {
                            // Chart build_items emits paths/text only (no CanvasItemKind::Image).
                            // Image widgets use a revision-keyed cache and a borrowed source
                            // buffer so a quiet frame does not clone or hash the pixels.
                            match node.image_data.as_deref().and_then(|data| {
                                crate::image::paint_spec(data, logical.width, logical.height, scale)
                                    .map(|spec| (data.content_rev, spec))
                            }) {
                                Some((rev, spec)) => vec![PaintCmd::Image {
                                    x: spec.x,
                                    y: spec.y,
                                    iw: spec.w,
                                    ih: spec.h,
                                    src_w: spec.src_w,
                                    src_h: spec.src_h,
                                    premul: cached_premul(
                                        spec.rgba.as_slice(),
                                        PremulKey::Slot {
                                            tk: self.tk_id,
                                            widget: id.index,
                                            gen: id.gen,
                                            index: 0,
                                            rev,
                                            w: spec.src_w,
                                            h: spec.src_h,
                                        },
                                    ),
                                    smooth: spec.smooth,
                                }],
                                None => Vec::new(),
                            }
                        } else {
                            Vec::new()
                        };
                        // P3: reuse the cached canvas display list when neither the
                        // items nor the view changed since the last paint.
                        let cached_canvas = kind == Kind::Canvas;
                        if cached_canvas {
                            let (vx, vy) = node.view;
                            let view = (vx.to_bits(), vy.to_bits());
                            let hit = CANVAS_LISTS.with(|c| {
                                c.borrow().iter().any(|e| {
                                    e.tk == self.tk_id
                                        && e.widget == id.index
                                        && e.gen == id.gen
                                        && e.view == view
                                        && canvas_snapshot_matches(&e.slots, &node.canvas_items)
                                })
                            });
                            if !hit {
                                let mut idxs: Vec<usize> = (0..node.canvas_items.len())
                                    .filter(|&i| node.canvas_items[i].item.is_some())
                                    .collect();
                                idxs.sort_by_key(|&i| node.canvas_items[i].seq);
                                let mut cmds = Vec::with_capacity(idxs.len());
                                for i in idxs {
                                    let Some(item) = node.canvas_items[i].item.as_ref() else {
                                        continue;
                                    };
                                    match item {
                                        CanvasItemKind::Image {
                                            x,
                                            y,
                                            w: iw,
                                            h: ih,
                                            src_w,
                                            src_h,
                                            rgba,
                                            smooth,
                                        } => {
                                            cmds.push(PaintCmd::Image {
                                                x: *x - vx,
                                                y: *y - vy,
                                                iw: *iw,
                                                ih: *ih,
                                                src_w: *src_w,
                                                src_h: *src_h,
                                                premul: cached_premul(
                                                    rgba,
                                                    PremulKey::Slot {
                                                        tk: self.tk_id,
                                                        widget: id.index,
                                                        gen: id.gen,
                                                        index: i as u32,
                                                        rev: node.canvas_items[i].content_rev,
                                                        w: *src_w,
                                                        h: *src_h,
                                                    },
                                                ),
                                                smooth: *smooth,
                                            });
                                        }
                                        other => {
                                            let mut item = other.clone();
                                            if vx != 0.0 || vy != 0.0 {
                                                item.translate(-vx, -vy);
                                            }
                                            cmds.push(PaintCmd::Other(item));
                                        }
                                    }
                                }
                                let slots = node
                                    .canvas_items
                                    .iter()
                                    .map(|slot| CanvasSlotSnap {
                                        seq: slot.seq,
                                        content_rev: slot.content_rev,
                                        item: slot.item.clone(),
                                    })
                                    .collect();
                                CANVAS_LISTS.with(|c| {
                                    let mut c = c.borrow_mut();
                                    c.retain(|e| {
                                        !(e.tk == self.tk_id
                                            && e.widget == id.index
                                            && e.gen == id.gen)
                                    });
                                    if c.len() >= CANVAS_LIST_CACHE_LIMIT {
                                        c.remove(0);
                                    }
                                    c.push(CanvasListEntry {
                                        tk: self.tk_id,
                                        widget: id.index,
                                        gen: id.gen,
                                        view,
                                        slots,
                                        cmds,
                                    });
                                });
                            }
                        }
                        let canvas_key = (self.tk_id, id.index, id.gen);
                        // Move the cached list out while painting, then put it back.
                        let canvas_cmds: Vec<PaintCmd> = if cached_canvas {
                            CANVAS_LISTS.with(|lists| {
                                let mut lists = lists.borrow_mut();
                                lists
                                    .iter_mut()
                                    .find(|e| (e.tk, e.widget, e.gen) == canvas_key)
                                    .map(|e| std::mem::take(&mut e.cmds))
                                    .unwrap_or_default()
                            })
                        } else {
                            draw_list
                        };
                        let _ = with_sub_pixmap(w, h, |sub| {
                            sub.fill(tiny_skia::Color::from_rgba8(
                                sub_bg.r, sub_bg.g, sub_bg.b, sub_bg.a,
                            ));
                            for item in canvas_cmds.iter().cloned() {
                                match item {
                                    PaintCmd::Image {
                                        x,
                                        y,
                                        iw,
                                        ih,
                                        src_w,
                                        src_h,
                                        premul,
                                        smooth,
                                    } => {
                                        if let Some(src) =
                                            PixmapRef::from_bytes(&premul, src_w, src_h)
                                        {
                                            let sx = (iw * scale) / src_w as f32;
                                            let sy = (ih * scale) / src_h as f32;
                                            let ts = Transform::from_row(
                                                sx,
                                                0.0,
                                                0.0,
                                                sy,
                                                x * scale,
                                                y * scale,
                                            );
                                            let paint = PixmapPaint {
                                                quality: if smooth {
                                                    FilterQuality::Bilinear
                                                } else {
                                                    FilterQuality::Nearest
                                                },
                                                ..PixmapPaint::default()
                                            };
                                            sub.draw_pixmap(0, 0, src, &paint, ts, None);
                                        }
                                    }
                                    PaintCmd::Other(item) => match item {
                                        CanvasItemKind::Rect {
                                            x0,
                                            y0,
                                            x1,
                                            y1,
                                            color,
                                        } => {
                                            let min_x = x0.min(x1) * scale;
                                            let max_x = x0.max(x1) * scale;
                                            let min_y = y0.min(y1) * scale;
                                            let max_y = y0.max(y1) * scale;
                                            fill(
                                                &mut *sub,
                                                Rect::new(
                                                    min_x,
                                                    min_y,
                                                    max_x - min_x,
                                                    max_y - min_y,
                                                ),
                                                Rect::new(0.0, 0.0, w as f32, h as f32),
                                                color,
                                            );
                                        }
                                        CanvasItemKind::Oval {
                                            x0,
                                            y0,
                                            x1,
                                            y1,
                                            color,
                                        } => {
                                            let min_x = x0.min(x1) * scale;
                                            let max_x = x0.max(x1) * scale;
                                            let min_y = y0.min(y1) * scale;
                                            let max_y = y0.max(y1) * scale;
                                            let cx = (min_x + max_x) / 2.0;
                                            let cy = (min_y + max_y) / 2.0;
                                            let rx = (max_x - min_x) / 2.0;
                                            let ry = (max_y - min_y) / 2.0;
                                            let mut pb = PathBuilder::new();
                                            let dx = rx * 0.552_284_8;
                                            let dy = ry * 0.552_284_8;
                                            pb.move_to(cx, cy - ry);
                                            pb.cubic_to(
                                                cx + dx,
                                                cy - ry,
                                                cx + rx,
                                                cy - dy,
                                                cx + rx,
                                                cy,
                                            );
                                            pb.cubic_to(
                                                cx + rx,
                                                cy + dy,
                                                cx + dx,
                                                cy + ry,
                                                cx,
                                                cy + ry,
                                            );
                                            pb.cubic_to(
                                                cx - dx,
                                                cy + ry,
                                                cx - rx,
                                                cy + dy,
                                                cx - rx,
                                                cy,
                                            );
                                            pb.cubic_to(
                                                cx - rx,
                                                cy - dy,
                                                cx - dx,
                                                cy - ry,
                                                cx,
                                                cy - ry,
                                            );
                                            pb.close();
                                            if let Some(path) = pb.finish() {
                                                let mut paint = Paint {
                                                    anti_alias: true,
                                                    ..Paint::default()
                                                };
                                                paint.set_color_rgba8(
                                                    color.r, color.g, color.b, color.a,
                                                );
                                                sub.fill_path(
                                                    &path,
                                                    &paint,
                                                    tiny_skia::FillRule::Winding,
                                                    Transform::identity(),
                                                    None,
                                                );
                                            }
                                        }
                                        CanvasItemKind::Line {
                                            x0,
                                            y0,
                                            x1,
                                            y1,
                                            color,
                                        } => {
                                            let mut pb = PathBuilder::new();
                                            pb.move_to(x0 * scale, y0 * scale);
                                            pb.line_to(x1 * scale, y1 * scale);
                                            if let Some(path) = pb.finish() {
                                                let mut paint = Paint::default();
                                                paint.set_color_rgba8(
                                                    color.r, color.g, color.b, color.a,
                                                );
                                                paint.anti_alias = true;
                                                let stroke = Stroke {
                                                    width: 1.5 * scale,
                                                    ..Stroke::default()
                                                };
                                                sub.stroke_path(
                                                    &path,
                                                    &paint,
                                                    &stroke,
                                                    Transform::identity(),
                                                    None,
                                                );
                                            }
                                        }
                                        CanvasItemKind::RoundRect {
                                            x0,
                                            y0,
                                            x1,
                                            y1,
                                            radius,
                                            fill: f,
                                            outline,
                                        } => {
                                            let r = Rect::new(
                                                x0.min(x1) * scale,
                                                y0.min(y1) * scale,
                                                (x1 - x0).abs() * scale,
                                                (y1 - y0).abs() * scale,
                                            );
                                            if let Some(path) =
                                                build_rounded_rect_path(r, radius * scale)
                                            {
                                                let mut paint = Paint {
                                                    anti_alias: true,
                                                    ..Paint::default()
                                                };
                                                if let Some(c) = f {
                                                    paint.set_color_rgba8(c.r, c.g, c.b, c.a);
                                                    sub.fill_path(
                                                        &path,
                                                        &paint,
                                                        tiny_skia::FillRule::Winding,
                                                        Transform::identity(),
                                                        None,
                                                    );
                                                }
                                                if let Some((c, width)) = outline {
                                                    paint.set_color_rgba8(c.r, c.g, c.b, c.a);
                                                    let stroke = Stroke {
                                                        width: width * scale,
                                                        ..Stroke::default()
                                                    };
                                                    sub.stroke_path(
                                                        &path,
                                                        &paint,
                                                        &stroke,
                                                        Transform::identity(),
                                                        None,
                                                    );
                                                }
                                            }
                                        }
                                        CanvasItemKind::Path {
                                            points,
                                            color,
                                            width,
                                            filled,
                                        } => {
                                            let mut pb = PathBuilder::new();
                                            for (i, (x, y)) in points.iter().enumerate() {
                                                if i == 0 {
                                                    pb.move_to(x * scale, y * scale)
                                                } else {
                                                    pb.line_to(x * scale, y * scale)
                                                }
                                            }
                                            if filled {
                                                pb.close();
                                            }
                                            if let Some(path) = pb.finish() {
                                                let mut paint = Paint::default();
                                                paint.set_color_rgba8(
                                                    color.r, color.g, color.b, color.a,
                                                );
                                                paint.anti_alias = true;
                                                if filled {
                                                    sub.fill_path(
                                                        &path,
                                                        &paint,
                                                        tiny_skia::FillRule::Winding,
                                                        Transform::identity(),
                                                        None,
                                                    );
                                                } else {
                                                    let stroke = Stroke {
                                                        width: width * scale,
                                                        line_cap: tiny_skia::LineCap::Round,
                                                        line_join: tiny_skia::LineJoin::Round,
                                                        ..Stroke::default()
                                                    };
                                                    sub.stroke_path(
                                                        &path,
                                                        &paint,
                                                        &stroke,
                                                        Transform::identity(),
                                                        None,
                                                    );
                                                }
                                            }
                                        }
                                        CanvasItemKind::Ring {
                                            x0,
                                            y0,
                                            x1,
                                            y1,
                                            color,
                                            width,
                                        } => {
                                            if let Some(r) = tiny_skia::Rect::from_ltrb(
                                                x0.min(x1) * scale,
                                                y0.min(y1) * scale,
                                                x0.max(x1) * scale,
                                                y0.max(y1) * scale,
                                            ) {
                                                if let Some(path) = PathBuilder::from_oval(r) {
                                                    let mut paint = Paint::default();
                                                    paint.set_color_rgba8(
                                                        color.r, color.g, color.b, color.a,
                                                    );
                                                    paint.anti_alias = true;
                                                    let stroke = Stroke {
                                                        width: width * scale,
                                                        ..Stroke::default()
                                                    };
                                                    sub.stroke_path(
                                                        &path,
                                                        &paint,
                                                        &stroke,
                                                        Transform::identity(),
                                                        None,
                                                    );
                                                }
                                            }
                                        }
                                        CanvasItemKind::TextEx {
                                            x,
                                            y,
                                            text,
                                            color,
                                            size,
                                            weight,
                                        } => {
                                            self.text_engine.draw_styled(
                                                &mut *sub,
                                                &text,
                                                (size * scale, color),
                                                resolved.font_family.as_deref(),
                                                weight,
                                                false,
                                                (x * scale, y * scale),
                                                Rect::new(0.0, 0.0, w as f32, h as f32),
                                                resolved.opacity,
                                            );
                                        }
                                        CanvasItemKind::Text { x, y, text, color } => {
                                            self.text_engine.draw_styled(
                                                &mut *sub,
                                                &text,
                                                (resolved.font_size * scale, color),
                                                resolved.font_family.as_deref(),
                                                resolved.font_weight,
                                                resolved.italic,
                                                (x * scale, y * scale),
                                                Rect::new(0.0, 0.0, w as f32, h as f32),
                                                resolved.opacity,
                                            );
                                        }
                                        // Images are turned into PaintCmd::Image before this
                                        // match; the arm exists only for exhaustiveness.
                                        CanvasItemKind::Image { .. } => {}
                                    },
                                }
                            }
                            let int_clip = clip.intersection(rect);
                            if tiny_skia::Rect::from_xywh(
                                int_clip.x,
                                int_clip.y,
                                int_clip.width,
                                int_clip.height,
                            )
                            .is_some()
                            {
                                // When every blitted pixel lies inside the clip the mask would be
                                // fully opaque there; skip the full-surface mask allocation.
                                let (blit_x, blit_y) =
                                    (rect.x.round() as i32, rect.y.round() as i32);
                                let covered = int_clip.x <= blit_x as f32
                                    && int_clip.y <= blit_y as f32
                                    && int_clip.x + int_clip.width
                                        >= (i64::from(blit_x) + i64::from(w)) as f32
                                    && int_clip.y + int_clip.height
                                        >= (i64::from(blit_y) + i64::from(h)) as f32;
                                if covered {
                                    pixmap.draw_pixmap(
                                        blit_x,
                                        blit_y,
                                        sub.as_ref(),
                                        &tiny_skia::PixmapPaint {
                                            // B7: honour the widget opacity.
                                            opacity: resolved.opacity.clamp(0.0, 1.0),
                                            ..tiny_skia::PixmapPaint::default()
                                        },
                                        Transform::identity(),
                                        None,
                                    );
                                } else if let Some(m) =
                                    masks.clip(pixmap.width(), pixmap.height(), int_clip)
                                {
                                    pixmap.draw_pixmap(
                                        blit_x,
                                        blit_y,
                                        sub.as_ref(),
                                        &tiny_skia::PixmapPaint {
                                            // B7: honour the widget opacity.
                                            opacity: resolved.opacity.clamp(0.0, 1.0),
                                            ..tiny_skia::PixmapPaint::default()
                                        },
                                        Transform::identity(),
                                        Some(m),
                                    );
                                }
                            }
                        });
                        if cached_canvas {
                            CANVAS_LISTS.with(|lists| {
                                let mut lists = lists.borrow_mut();
                                if let Some(e) = lists
                                    .iter_mut()
                                    .find(|e| (e.tk, e.widget, e.gen) == canvas_key)
                                {
                                    e.cmds = canvas_cmds;
                                }
                            });
                        }
                    }
                }
                _ => {
                    // Copy before measuring: measure_with needs &mut self.
                    let compound = node.compound;
                    let is_sidebar_btn = node.named_style.as_deref() == Some("Sidebar.TButton");
                    let text = self.widget_text(id).unwrap_or_default();
                    let measured = self.measure_with(&text, &resolved);
                    let state = self.widget_state(id);
                    let pressed = state.contains(State::PRESSED);
                    let shift = if pressed { 1.0 } else { 0.0 };
                    let mut text_rect = logical;

                    if kind == Kind::Checkbutton {
                        let square = Rect::new(
                            logical.x + 7.0,
                            logical.y + (logical.height - 14.0) / 2.0,
                            14.0,
                            14.0,
                        )
                        .within(logical);
                        let palette = self.style_engine.tokens().palette;
                        let dim = if disabled { DISABLED_ALPHA } else { 1.0 };
                        let check_bg = with_alpha(palette.field_bg, dim);
                        let check_border = with_alpha(palette.muted, dim);
                        fill(pixmap, square.scaled(scale), clip, check_bg);
                        outline(
                            pixmap,
                            square.scaled(scale),
                            clip,
                            if high_contrast { 2.0 * scale } else { scale },
                            (check_border, check_border),
                        );
                        if self.checkbutton_is_mixed(id) {
                            let dash_c = with_alpha(palette.accent, dim);
                            let dash = Rect::new(
                                square.x + 3.0,
                                square.y + (square.height - 3.0) / 2.0,
                                (square.width - 6.0).max(0.0),
                                3.0,
                            );
                            fill(pixmap, dash.scaled(scale), clip, dash_c);
                        } else if check.and_then(|var| var.get(self)).unwrap_or(false) {
                            let fill_c = with_alpha(palette.accent, dim);
                            fill(pixmap, square.inset(3.0, 3.0).scaled(scale), clip, fill_c);
                        }
                        text_rect = Rect::new(
                            logical.x + 28.0,
                            logical.y,
                            (logical.width - 28.0).max(0.0),
                            logical.height,
                        )
                        .within(logical);
                    }

                    let img_size = image_id
                        .and_then(|img| self.images.get(&img))
                        .map(|p| (p.width() as f32, p.height() as f32));

                    match (img_size, text.is_empty(), compound) {
                        (Some((iw, ih)), false, crate::widgets::Compound::Left) => {
                            let gap = 8.0;
                            let total_w = iw + gap + measured.width;
                            let start_x = if is_sidebar_btn {
                                text_rect.x + resolved.padding.left + shift
                            } else {
                                text_rect.x + (text_rect.width - total_w) / 2.0 + shift
                            };
                            if let Some(img_pixmap) = image_id.and_then(|i| self.images.get(&i)) {
                                let ix = start_x * scale;
                                let iy =
                                    (text_rect.y + (text_rect.height - ih) / 2.0 + shift) * scale;
                                draw_compound_image(
                                    pixmap,
                                    img_pixmap.as_ref(),
                                    (ix.round(), iy.round()),
                                    scale,
                                    clip,
                                    resolved.opacity,
                                    masks,
                                );
                            }
                            let tx = start_x + iw + gap;
                            let ty =
                                text_rect.y + (text_rect.height - measured.height) / 2.0 + shift;
                            self.text_engine.draw_styled(
                                pixmap,
                                &text,
                                (resolved.font_size * scale, draw_fg),
                                resolved.font_family.as_deref(),
                                resolved.font_weight,
                                resolved.italic,
                                (tx * scale, ty * scale),
                                clip.intersection(text_rect.scaled(scale)),
                                resolved.opacity,
                            );
                        }
                        (Some((iw, ih)), false, crate::widgets::Compound::Top) => {
                            let gap = 6.0;
                            let total_h = ih + gap + measured.height;
                            let start_y = text_rect.y + (text_rect.height - total_h) / 2.0 + shift;
                            if let Some(img_pixmap) = image_id.and_then(|i| self.images.get(&i)) {
                                let ix =
                                    (text_rect.x + (text_rect.width - iw) / 2.0 + shift) * scale;
                                let iy = start_y * scale;
                                draw_compound_image(
                                    pixmap,
                                    img_pixmap.as_ref(),
                                    (ix.round(), iy.round()),
                                    scale,
                                    clip,
                                    resolved.opacity,
                                    masks,
                                );
                            }
                            let tx = text_rect.x + (text_rect.width - measured.width) / 2.0 + shift;
                            let ty = start_y + ih + gap;
                            self.text_engine.draw_styled(
                                pixmap,
                                &text,
                                (resolved.font_size * scale, draw_fg),
                                resolved.font_family.as_deref(),
                                resolved.font_weight,
                                resolved.italic,
                                (tx * scale, ty * scale),
                                clip.intersection(text_rect.scaled(scale)),
                                resolved.opacity,
                            );
                        }
                        (Some((iw, ih)), _, crate::widgets::Compound::ImageOnly)
                        | (Some((iw, ih)), true, _) => {
                            if let Some(img_pixmap) = image_id.and_then(|i| self.images.get(&i)) {
                                let ix =
                                    (text_rect.x + (text_rect.width - iw) / 2.0 + shift) * scale;
                                let iy =
                                    (text_rect.y + (text_rect.height - ih) / 2.0 + shift) * scale;
                                draw_compound_image(
                                    pixmap,
                                    img_pixmap.as_ref(),
                                    (ix.round(), iy.round()),
                                    scale,
                                    clip,
                                    resolved.opacity,
                                    masks,
                                );
                            }
                        }
                        _ => {
                            let origin_x = if is_sidebar_btn {
                                text_rect.x + resolved.padding.left + shift
                            } else {
                                text_rect.x + (text_rect.width - measured.width) / 2.0 + shift
                            };
                            let origin = (
                                origin_x * scale,
                                (text_rect.y + (text_rect.height - measured.height) / 2.0 + shift)
                                    * scale,
                            );
                            self.text_engine.draw_styled(
                                pixmap,
                                &text,
                                (resolved.font_size * scale, draw_fg),
                                resolved.font_family.as_deref(),
                                resolved.font_weight,
                                resolved.italic,
                                origin,
                                clip.intersection(text_rect.inset(4.0, 2.0).scaled(scale)),
                                resolved.opacity,
                            );
                        }
                    }
                }
            }
        }

        // ===================================================================
        // Final overlay pass: open Combobox dropdown and active Tooltip
        // ===================================================================

        if only.is_some() {
            // Partial redraws never include overlays; they are refused upstream.
            return;
        }

        if let Some(combo_id) = self.open_combobox {
            let rows = self.combo_rows(combo_id);
            if let Some(cnode) = self
                .node(combo_id)
                .map(|n| {
                    (
                        n.rect,
                        n.combo_values.clone(),
                        n.combo_var,
                        n.combo_editable,
                        n.combo_highlight,
                    )
                })
                .filter(|snap| !(snap.3 && rows.is_empty()))
            {
                // (An editable combobox with no matching rows draws no popup.)
                // Owned snapshot so drawing can borrow self mutably.
                struct Snap {
                    rect: Rect,
                    combo_values: Vec<String>,
                    combo_var: Option<Var<i64>>,
                    editable: bool,
                    highlight: Option<usize>,
                }
                let cnode = Snap {
                    rect: cnode.0,
                    combo_values: cnode.1,
                    combo_var: cnode.2,
                    editable: cnode.3,
                    highlight: cnode.4,
                };
                let _ = &cnode;
                let resolved = self.resolved_style(combo_id).unwrap_or_default();
                let item_h = (resolved.font_size * 1.3 + 8.0).max(20.0);
                let drop_h = (rows.len() as f32 * item_h).min(240.0).max(item_h);
                let drop_rect = Rect::new(
                    cnode.rect.x,
                    cnode.rect.y + cnode.rect.height,
                    cnode.rect.width,
                    drop_h,
                );
                let drop_clip = Rect::new(0.0, 0.0, width as f32, height as f32);

                // High contrast uses its black field colour so the white row text stays readable.
                let bg_col = if high_contrast {
                    self.style_engine.tokens().palette.field_bg
                } else if dark_mode {
                    Color::rgb(40, 40, 40)
                } else {
                    Color::WHITE
                };
                fill(pixmap, drop_rect.scaled(scale), drop_clip, bg_col);
                outline(
                    pixmap,
                    drop_rect.scaled(scale),
                    drop_clip,
                    scale,
                    (resolved.border_color, resolved.border_color),
                );

                let sel_idx = cnode.combo_var.and_then(|v| v.get(self)).unwrap_or(0);
                let (px, py) = self.pointer;
                // When the list is taller than the capped popup, the last (partial) row must
                // not paint past the popup box or over its border.
                let rows_clip = if rows.len() as f32 * item_h > drop_h {
                    drop_clip.intersection(drop_rect.inset(1.0, 1.0).scaled(scale))
                } else {
                    drop_clip
                };

                // Scroll the popup so the keyboard-highlighted row is always
                // visible; the same offset is used by hit testing so clicks pick
                // the drawn row.
                let first = combo_popup_first_row(
                    cnode.highlight,
                    rows.len(),
                    combo_popup_rows_visible(item_h),
                );
                for (pos, &idx) in rows.iter().enumerate().skip(first) {
                    let Some(val) = cnode.combo_values.get(idx) else {
                        continue;
                    };
                    // `pos` indexes `rows`; the drawn slot is relative to the
                    // first visible row so a scrolled popup stays inside its box.
                    let slot = (pos - first) as f32;
                    let row_rect = Rect::new(
                        drop_rect.x + 1.0,
                        drop_rect.y + 1.0 + slot * item_h,
                        drop_rect.width - 2.0,
                        item_h,
                    );
                    if row_rect.y >= drop_rect.y + drop_rect.height - 1.0 {
                        // Remaining rows would fall outside the popup box.
                        break;
                    }
                    let is_hovered = row_rect.contains(px, py);
                    let is_sel = if cnode.editable {
                        cnode.highlight == Some(pos)
                    } else {
                        idx as i64 == sel_idx
                    };
                    // In editable mode a keyboard highlight wins over hover so
                    // only one row looks active.
                    let hover_active = is_hovered && !(cnode.editable && cnode.highlight.is_some());

                    if hover_active || is_sel {
                        let hl = if hover_active && high_contrast {
                            self.style_engine.tokens().palette.selection_bg
                        } else if hover_active {
                            if dark_mode {
                                Color::rgb(60, 60, 60)
                            } else {
                                Color::rgb(230, 230, 230)
                            }
                        } else {
                            self.style_engine.tokens().palette.select_bg
                        };
                        fill(pixmap, row_rect.scaled(scale), rows_clip, hl);
                    }

                    let fg_col = if (is_sel && !hover_active) || (hover_active && high_contrast) {
                        self.style_engine.tokens().palette.select_fg
                    } else {
                        resolved.fg
                    };

                    let origin = (
                        (row_rect.x + 8.0) * scale,
                        (row_rect.y + (item_h - resolved.font_size * 1.3) / 2.0) * scale,
                    );
                    self.text_engine.draw_styled(
                        pixmap,
                        val,
                        (resolved.font_size * scale, fg_col),
                        resolved.font_family.as_deref(),
                        resolved.font_weight,
                        false,
                        origin,
                        rows_clip.intersection(row_rect.scaled(scale)),
                        1.0,
                    );
                }
            }
        }

        data::draw_toast_overlay(self, pixmap, scale);
        data::draw_menu_overlay(self, pixmap, scale);

        if self.tooltip_visible {
            if let Some(text) = self.active_tooltip() {
                let m = self.measure(&text, 12.0);
                let tip_w = m.width + 12.0;
                let tip_h = m.height + 8.0;
                let tip_x = (self.pointer.0 + 12.0)
                    .clamp(2.0, ((width as f32 / scale) - tip_w - 2.0).max(2.0));
                let tip_y = (self.pointer.1 + 16.0)
                    .clamp(2.0, ((height as f32 / scale) - tip_h - 2.0).max(2.0));
                let tip_rect = Rect::new(tip_x, tip_y, tip_w, tip_h);
                let tip_clip = Rect::new(0.0, 0.0, width as f32, height as f32);

                fill(
                    pixmap,
                    tip_rect.scaled(scale),
                    tip_clip,
                    Color::rgb(45, 45, 45),
                );
                outline(
                    pixmap,
                    tip_rect.scaled(scale),
                    tip_clip,
                    scale,
                    (Color::rgb(100, 100, 100), Color::rgb(100, 100, 100)),
                );
                self.text_engine.draw_styled(
                    pixmap,
                    &text,
                    (12.0 * scale, Color::rgb(240, 240, 240)),
                    None,
                    400,
                    false,
                    ((tip_x + 6.0) * scale, (tip_y + 4.0) * scale),
                    tip_clip,
                    1.0,
                );
            }
        }
    }

    /// Renders the scene at `width`×`height` and writes it to `path` as a PNG.
    ///
    /// Returns an error when the size is invalid or the file cannot be written.
    pub fn save_png(
        &mut self,
        path: impl AsRef<Path>,
        width: u32,
        height: u32,
    ) -> Result<(), Box<dyn Error>> {
        self.render_to_pixmap(width, height)?.save_png(path)?;
        Ok(())
    }
}

#[cfg(test)]
mod premul_and_mask_tests {
    use super::*;

    fn mask_buf(
        scratch: &mut ClipMaskScratch,
        w: u32,
        h: u32,
        clip: Rect,
    ) -> (*const u8, usize, u32, u32) {
        let m = scratch.clip(w, h, clip).expect("clip mask");
        (m.data().as_ptr(), m.data().len(), m.width(), m.height())
    }

    #[test]
    fn clip_mask_reuses_allocation() {
        let mut scratch = ClipMaskScratch::new();
        let (ptr1, len1, w1, h1) = mask_buf(&mut scratch, 64, 64, Rect::new(2.0, 2.0, 20.0, 20.0));
        let (ptr2, len2, w2, h2) = mask_buf(&mut scratch, 64, 64, Rect::new(4.0, 4.0, 10.0, 10.0));
        assert_eq!(ptr1, ptr2, "same w×h must reuse the clip-mask data buffer");
        assert_eq!((len1, w1, h1), (len2, w2, h2));
        assert_eq!((w1, h1, len1), (64, 64, 64 * 64));

        let (ptr3, len3, w3, h3) = mask_buf(&mut scratch, 128, 96, Rect::new(4.0, 4.0, 10.0, 10.0));
        assert_eq!((w3, h3, len3), (128, 96, 128 * 96));
        assert_ne!(
            len3, len1,
            "a different mask size must allocate a differently sized buffer"
        );
        let (ptr4, len4, w4, h4) = mask_buf(&mut scratch, 128, 96, Rect::new(2.0, 2.0, 20.0, 20.0));
        assert_eq!(ptr3, ptr4, "the resized mask buffer must be reused");
        assert_eq!((len3, w3, h3), (len4, w4, h4));
    }

    #[test]
    fn hashed_premul_cache_hits_for_distinct_vecs_with_identical_bytes() {
        let mut v1 = vec![0u8; 4 * 8 * 8];
        for (i, b) in v1.iter_mut().enumerate() {
            *b = ((i * 37 + 13) & 0xff) as u8;
        }
        let v2 = v1.clone();
        assert_ne!(v1.as_ptr(), v2.as_ptr());

        let arc1 = cached_premul_hashed(&v1, 8, 8);
        let arc2 = cached_premul_hashed(&v2, 8, 8);
        assert!(
            Arc::ptr_eq(&arc1, &arc2),
            "identical pixel bytes in distinct Vecs must hit the hashed premul cache"
        );
    }

    #[test]
    fn hashed_premul_cache_misses_when_only_interior_byte_changes() {
        let mut green_center = vec![0u8; 16 * 16 * 4];
        for px in green_center.chunks_exact_mut(4) {
            px.copy_from_slice(&[200, 20, 20, 255]);
        }
        let mid = (8 * 16 + 8) * 4;
        green_center[mid..mid + 4].copy_from_slice(&[20, 200, 20, 255]);

        let mut blue_center = green_center.clone();
        blue_center[mid..mid + 4].copy_from_slice(&[20, 20, 200, 255]);

        assert_eq!(&green_center[..8], &blue_center[..8]);
        assert_eq!(
            &green_center[green_center.len() - 8..],
            &blue_center[blue_center.len() - 8..]
        );

        let arc_green = cached_premul_hashed(&green_center, 16, 16);
        let arc_blue = cached_premul_hashed(&blue_center, 16, 16);

        assert!(
            !Arc::ptr_eq(&arc_green, &arc_blue),
            "an interior-only change must miss the hashed premul cache"
        );
        assert_eq!(&arc_green[mid..mid + 4], &[20, 200, 20, 255]);
        assert_eq!(&arc_blue[mid..mid + 4], &[20, 20, 200, 255]);
    }

    #[test]
    fn slot_premul_cache_misses_on_rev_bump_and_returns_updated_pixels() {
        let mut buf = vec![0u8; 4 * 4 * 4];
        for px in buf.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 220, 10, 255]);
        }
        let key_r1 = PremulKey::Slot {
            tk: 1,
            widget: 42,
            gen: 1,
            index: 0,
            rev: 1,
            w: 4,
            h: 4,
        };
        let arc1 = cached_premul(&buf, key_r1);
        let arc1_hit = cached_premul(&buf, key_r1);
        assert!(Arc::ptr_eq(&arc1, &arc1_hit));
        assert_eq!(&arc1[0..4], &[10, 220, 10, 255]);

        for px in buf.chunks_exact_mut(4) {
            px.copy_from_slice(&[10, 10, 230, 255]);
        }
        let key_r2 = PremulKey::Slot {
            tk: 1,
            widget: 42,
            gen: 1,
            index: 0,
            rev: 2,
            w: 4,
            h: 4,
        };
        let arc2 = cached_premul(&buf, key_r2);
        assert!(!Arc::ptr_eq(&arc1, &arc2));
        assert_eq!(&arc2[0..4], &[10, 10, 230, 255]);
    }

    #[test]
    fn slot_premul_cache_misses_on_gen_change() {
        let green = [20u8, 200, 20, 255];
        let blue = [20u8, 20, 200, 255];
        let k_gen1 = PremulKey::Slot {
            tk: 1,
            widget: 42,
            gen: 1,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let k_gen2 = PremulKey::Slot {
            tk: 1,
            widget: 42,
            gen: 2,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let p1 = cached_premul(&green, k_gen1);
        let p2 = cached_premul(&blue, k_gen2);
        assert!(!Arc::ptr_eq(&p1, &p2));
        assert_eq!(&p1[0..4], &[20, 200, 20, 255]);
        assert_eq!(&p2[0..4], &[20, 20, 200, 255]);
    }

    #[test]
    fn purge_premul_cache_drops_only_matching_widget_and_gen() {
        let px_a = [10u8, 20, 30, 255];
        let px_b = [40u8, 50, 60, 255];
        let px_c = [70u8, 80, 90, 255];
        let px_new = [200u8, 210, 220, 255];
        let k_target = PremulKey::Slot {
            tk: 1,
            widget: 7,
            gen: 3,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let k_other_gen = PremulKey::Slot {
            tk: 1,
            widget: 7,
            gen: 4,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let k_other_widget = PremulKey::Slot {
            tk: 1,
            widget: 8,
            gen: 3,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let t0 = cached_premul(&px_a, k_target);
        let og = cached_premul(&px_b, k_other_gen);
        let ow = cached_premul(&px_c, k_other_widget);
        purge_premul_cache(1, 7, 3);
        let t0_after = cached_premul(&px_new, k_target);
        assert!(!Arc::ptr_eq(&t0, &t0_after));
        assert_eq!(&t0_after[0..4], &px_new);
        let og_after = cached_premul(&px_new, k_other_gen);
        let ow_after = cached_premul(&px_new, k_other_widget);
        assert!(Arc::ptr_eq(&og, &og_after));
        assert!(Arc::ptr_eq(&ow, &ow_after));
    }

    #[test]
    fn hash_hit_memcmp_rejects_colliding_key_with_different_bytes() {
        let src1 = [10u8, 20, 30, 255];
        let src2 = [99u8, 88, 77, 255];
        let colliding = PremulKey::Hash {
            hash: 0xdead_beef,
            len: 4,
            w: 1,
            h: 1,
        };
        let p1 = cached_premul(&src1, colliding);
        assert_eq!(&p1[0..4], &src1);
        let p2 = cached_premul(&src2, colliding);
        assert!(!Arc::ptr_eq(&p1, &p2));
        assert_eq!(&p2[0..4], &src2);
        let p2_hit = cached_premul(&src2, colliding);
        assert!(Arc::ptr_eq(&p2, &p2_hit));
    }

    #[test]
    fn slot_premul_cache_misses_on_tk_id() {
        let green = [20u8, 200, 20, 255];
        let blue = [20u8, 20, 200, 255];
        let k_a = PremulKey::Slot {
            tk: 10,
            widget: 1,
            gen: 0,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let k_b = PremulKey::Slot {
            tk: 11,
            widget: 1,
            gen: 0,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let p1 = cached_premul(&green, k_a);
        let p2 = cached_premul(&blue, k_b);
        assert!(!Arc::ptr_eq(&p1, &p2));
        assert_eq!(&p1[0..4], &[20, 200, 20, 255]);
        assert_eq!(&p2[0..4], &[20, 20, 200, 255]);
    }

    #[test]
    fn purge_premul_tk_drops_only_that_tk() {
        let px_a = [10u8, 20, 30, 255];
        let px_b = [40u8, 50, 60, 255];
        let px_new = [200u8, 210, 220, 255];
        let k_a = PremulKey::Slot {
            tk: 10,
            widget: 1,
            gen: 0,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let k_b = PremulKey::Slot {
            tk: 11,
            widget: 1,
            gen: 0,
            index: 0,
            rev: 1,
            w: 1,
            h: 1,
        };
        let a0 = cached_premul(&px_a, k_a);
        let b0 = cached_premul(&px_b, k_b);
        purge_premul_tk(10);
        let a1 = cached_premul(&px_new, k_a);
        let b1 = cached_premul(&px_new, k_b);
        assert!(!Arc::ptr_eq(&a0, &a1));
        assert_eq!(&a1[0..4], &px_new);
        assert!(Arc::ptr_eq(&b0, &b1));
    }

    #[test]
    fn purge_premul_slot_drops_only_that_item() {
        let px_a = [10u8, 20, 30, 255];
        let px_b = [40u8, 50, 60, 255];
        let px_new = [200u8, 210, 220, 255];
        let k_item = PremulKey::Slot {
            tk: 1,
            widget: 7,
            gen: 3,
            index: 2,
            rev: u64::MAX,
            w: 1,
            h: 1,
        };
        let k_other = PremulKey::Slot {
            tk: 1,
            widget: 7,
            gen: 3,
            index: 3,
            rev: u64::MAX,
            w: 1,
            h: 1,
        };
        let a0 = cached_premul(&px_a, k_item);
        let b0 = cached_premul(&px_b, k_other);
        purge_premul_slot(1, 7, 3, 2);
        let a1 = cached_premul(&px_new, k_item);
        let b1 = cached_premul(&px_new, k_other);
        assert!(!Arc::ptr_eq(&a0, &a1));
        assert_eq!(&a1[0..4], &px_new);
        assert!(Arc::ptr_eq(&b0, &b1));
    }
    fn slot(index: u32) -> PremulKey {
        PremulKey::Slot {
            tk: 900,
            widget: 7,
            gen: 1,
            index,
            rev: 1,
            w: 2,
            h: 2,
        }
    }

    /// P2: the premul cache is LRU, so a recurring image survives while the
    /// working set is slightly larger than the limit.
    #[test]
    fn p2_premul_cache_is_lru() {
        PREMUL_CACHE.with(|c| c.borrow_mut().entries.clear());
        let buf = vec![200u8; 2 * 2 * 4];
        let first = cached_premul(&buf, slot(0));
        for i in 1..PREMUL_CACHE_LIMIT as u32 {
            cached_premul(&buf, slot(i));
        }
        // Touch the oldest entry, then insert one more.
        let again = cached_premul(&buf, slot(0));
        assert!(Arc::ptr_eq(&first, &again));
        cached_premul(&buf, slot(PREMUL_CACHE_LIMIT as u32));
        let still = cached_premul(&buf, slot(0));
        assert!(
            Arc::ptr_eq(&first, &still),
            "recently used entry was evicted (FIFO instead of LRU)"
        );
        // The least recently used entry (index 1) is the one evicted.
        let keys: Vec<u32> = PREMUL_CACHE.with(|c| {
            c.borrow()
                .entries
                .iter()
                .filter_map(|e| match e.key {
                    PremulKey::Slot { tk: 900, index, .. } => Some(index),
                    _ => None,
                })
                .collect()
        });
        assert!(
            !keys.contains(&1),
            "LRU entry should have been evicted: {keys:?}"
        );
    }

    /// P5: alternating between two scratch sizes reuses both buffers.
    #[test]
    fn p5_sub_pixmap_pool_reuses_alternating_sizes() {
        SUB_PIXMAP.with(|s| s.borrow_mut().clear());
        let ptr = |w, h| with_sub_pixmap(w, h, |p| p.data().as_ptr() as usize).unwrap();
        let a1 = ptr(40, 30);
        let b1 = ptr(70, 20);
        let a2 = ptr(40, 30);
        let b2 = ptr(70, 20);
        assert_eq!(
            a1, a2,
            "40x30 scratch reallocated after a differently sized use"
        );
        assert_eq!(
            b1, b2,
            "70x20 scratch reallocated after a differently sized use"
        );
    }

    /// L3: the font-face snap cache stays bounded with many family names.
    #[test]
    fn l3_snap_cache_is_bounded() {
        let mut engine = TextEngine::new();
        for i in 0..(SNAP_CACHE_LIMIT + 50) {
            let family = format!("Wpa Family {i}");
            let _ = engine.measure_styled("abc", 12.0, Some(&family), 400, false);
        }
        assert!(
            engine.snapped.len() <= SNAP_CACHE_LIMIT,
            "snap cache grew to {}",
            engine.snapped.len()
        );
    }
}
