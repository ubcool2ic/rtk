//! Image widget data model: RGBA and SVG sources, fit modes, and paint-spec
//! generation. The rendering itself happens in `render.rs`; this module only
//! turns the image state into a positioned, borrowed pixel buffer.

use std::sync::Arc;

/// How an image is placed inside its widget rectangle.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ImageFit {
    /// Scale preserving aspect ratio to fit inside the widget, centred (default).
    #[default]
    Contain,
    /// Stretch to fill the whole widget rectangle.
    Fill,
    /// Draw at the image's natural size, centred (no scaling), unless it is
    /// larger than the widget, in which case it is scaled down uniformly to fit.
    Center,
}

/// The pixel source backing an image widget.
pub(crate) enum ImageSource {
    /// Straight-alpha RGBA8 pixels.
    Rgba {
        /// Width in pixels.
        w: u32,
        /// Height in pixels.
        h: u32,
        /// Straight (un-premultiplied) RGBA bytes, length `w * h * 4`.
        rgba: Vec<u8>,
    },
    /// A parsed SVG tree, rasterized on demand at device resolution.
    #[cfg(feature = "svg")]
    Svg(std::sync::Arc<resvg::usvg::Tree>),
}

/// The full state of an image widget: its source and fit mode.
pub(crate) struct ImageData {
    /// Pixel source.
    pub source: ImageSource,
    /// Placement mode inside the widget rectangle.
    pub fit: ImageFit,
    /// Bumped when the pixel source is replaced. Used to key the premul cache
    /// without hashing or cloning the buffer on a quiet paint.
    pub content_rev: u64,
}

impl ImageData {
    /// Natural (intrinsic) size of the image in pixels, at least 1×1.
    pub fn natural_size(&self) -> (u32, u32) {
        match &self.source {
            ImageSource::Rgba { w, h, .. } => ((*w).max(1), (*h).max(1)),
            #[cfg(feature = "svg")]
            ImageSource::Svg(tree) => {
                let size = tree.size();
                (
                    (size.width().ceil() as u32).max(1),
                    (size.height().ceil() as u32).max(1),
                )
            }
        }
    }
}

/// Rasterizes a parsed SVG tree to fit `w`×`h` (aspect preserved, centred),
/// returning straight-alpha RGBA of length `w * h * 4`.
#[cfg(feature = "svg")]
fn render_svg(tree: &resvg::usvg::Tree, w: u32, h: u32) -> Option<Vec<u8>> {
    render_svg_fit(tree, w, h, false)
}

/// Like [`render_svg`], but when `stretch` is true the SVG is scaled
/// non-uniformly so it fills `w`×`h` exactly (for `ImageFit::Fill`).
#[cfg(feature = "svg")]
fn render_svg_fit(tree: &resvg::usvg::Tree, w: u32, h: u32, stretch: bool) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let size = tree.size();
    let (sw, sh) = (size.width(), size.height());
    if sw <= 0.0 || sh <= 0.0 {
        return None;
    }
    let mut pixmap = tiny_skia::Pixmap::new(w, h)?;
    let transform = if stretch {
        // B23: Fill stretches each axis independently, like RGBA Fill.
        tiny_skia::Transform::from_row(w as f32 / sw, 0.0, 0.0, h as f32 / sh, 0.0, 0.0)
    } else {
        let scale = (w as f32 / sw).min(h as f32 / sh);
        let draw_w = sw * scale;
        let draw_h = sh * scale;
        let tx = (w as f32 - draw_w) / 2.0;
        let ty = (h as f32 - draw_h) / 2.0;
        tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, tx, ty)
    };
    resvg::render(tree, transform, &mut pixmap.as_mut());
    // tiny-skia stores premultiplied RGBA; convert to straight alpha.
    let mut out = Vec::with_capacity((w as usize) * (h as usize) * 4);
    for px in pixmap.pixels() {
        let c = px.demultiply();
        out.extend_from_slice(&[c.red(), c.green(), c.blue(), c.alpha()]);
    }
    Some(out)
}

/// Maximum number of cached SVG rasters per thread.
#[cfg(feature = "svg")]
const SVG_CACHE_MAX_ENTRIES: usize = 8;
/// Maximum total bytes of cached SVG rasters per thread.
#[cfg(feature = "svg")]
const SVG_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;

/// One cached SVG raster: (tree identity, width, height, stretched, straight RGBA).
#[cfg(feature = "svg")]
type SvgCacheEntry = (
    std::sync::Weak<resvg::usvg::Tree>,
    u32,
    u32,
    bool,
    Arc<[u8]>,
);

#[cfg(feature = "svg")]
thread_local! {
    /// Small cache of recent SVG rasters so unchanged image widgets are not
    /// re-rasterized on every frame. Holds only weak references to the trees.
    static SVG_CACHE: std::cell::RefCell<Vec<SvgCacheEntry>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Like [`render_svg`], but reuses a previous raster of the same tree at the
/// same size when available.
#[cfg(feature = "svg")]
fn render_svg_cached(
    tree: &std::sync::Arc<resvg::usvg::Tree>,
    w: u32,
    h: u32,
    stretch: bool,
) -> Option<Arc<[u8]>> {
    let key = std::sync::Arc::as_ptr(tree);
    let hit = SVG_CACHE.with(|c| {
        c.borrow()
            .iter()
            .find(|e| {
                e.1 == w && e.2 == h && e.3 == stretch && std::sync::Weak::as_ptr(&e.0) == key
            })
            .map(|e| Arc::clone(&e.4))
    });
    if hit.is_some() {
        return hit;
    }
    let rgba = render_svg_fit(tree, w, h, stretch)?;
    let rgba: Arc<[u8]> = Arc::from(rgba);
    if rgba.len() <= SVG_CACHE_MAX_BYTES {
        SVG_CACHE.with(|c| {
            let mut c = c.borrow_mut();
            // Drop entries whose tree is gone.
            c.retain(|e| e.0.strong_count() > 0);
            let mut total: usize = c.iter().map(|e| e.4.len()).sum();
            while !c.is_empty()
                && (c.len() >= SVG_CACHE_MAX_ENTRIES || total + rgba.len() > SVG_CACHE_MAX_BYTES)
            {
                let old = c.remove(0);
                total -= old.4.len();
            }
            c.push((
                std::sync::Arc::downgrade(tree),
                w,
                h,
                stretch,
                Arc::clone(&rgba),
            ));
        });
    }
    Some(rgba)
}

/// Parses SVG bytes and rasterizes them to fit `w`×`h`, returning straight-alpha
/// RGBA of length `w * h * 4`. Returns `None` for invalid SVG or zero size.
#[cfg(feature = "svg")]
pub fn svg_to_rgba(svg: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    if w == 0 || h == 0 {
        return None;
    }
    let tree = resvg::usvg::Tree::from_data(svg, &resvg::usvg::Options::default()).ok()?;
    render_svg(&tree, w, h)
}

/// Returns `true` when the target size `dw`×`dh` is an integer multiple (at
/// least 2×) of the source size `sw`×`sh` in both directions, within a small
/// tolerance for floating-point rounding.
fn is_integer_upscale(dw: f32, dh: f32, sw: u32, sh: u32) -> bool {
    if sw == 0 || sh == 0 || dw < 1.0 || dh < 1.0 {
        return false;
    }
    let factor_x = dw / sw as f32;
    let factor_y = dh / sh as f32;
    let integer = |f: f32| f >= 2.0 && (f - f.round()).abs() <= 1e-3;
    integer(factor_x) && integer(factor_y)
}

/// Layout and a borrowed (or SVG-raster) pixel buffer for painting an image widget.
pub(crate) struct ImagePaint<'a> {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub src_w: u32,
    pub src_h: u32,
    pub rgba: ImagePixels<'a>,
    pub smooth: bool,
}

/// Pixel buffer for [`ImagePaint`]: a borrowed RGBA source, or a shared SVG raster.
pub(crate) enum ImagePixels<'a> {
    Borrowed(&'a [u8]),
    Shared(Arc<[u8]>),
}

impl ImagePixels<'_> {
    pub(crate) fn as_slice(&self) -> &[u8] {
        match self {
            ImagePixels::Borrowed(s) => s,
            ImagePixels::Shared(s) => s.as_ref(),
        }
    }
}

/// Computes the layout and pixel buffer for an image widget of logical size
/// `w`×`h` at `scale`. RGBA sources are borrowed; SVG sources are rasterized
/// at device resolution. Returns `None` if the widget is degenerate.
pub(crate) fn paint_spec(data: &ImageData, w: f32, h: f32, scale: f32) -> Option<ImagePaint<'_>> {
    // Also rejects NaN / infinite sizes.
    if !(w >= 1.0 && h >= 1.0 && w.is_finite() && h.is_finite()) {
        return None;
    }
    let (nat_w, nat_h) = data.natural_size();
    let (nat_w_f, nat_h_f) = (nat_w as f32, nat_h as f32);

    // Target logical rectangle for the image.
    let (dx, dy, dw, dh) = match data.fit {
        ImageFit::Fill => (0.0, 0.0, w, h),
        ImageFit::Center => {
            let s = (w / nat_w_f).min(h / nat_h_f).min(1.0);
            let dw = nat_w_f * s;
            let dh = nat_h_f * s;
            ((w - dw) / 2.0, (h - dh) / 2.0, dw, dh)
        }
        ImageFit::Contain => {
            let s = (w / nat_w_f).min(h / nat_h_f);
            let dw = nat_w_f * s;
            let dh = nat_h_f * s;
            ((w - dw) / 2.0, (h - dh) / 2.0, dw, dh)
        }
    };

    match &data.source {
        ImageSource::Rgba { w: sw, h: sh, rgba } => {
            if *sw == 0 || *sh == 0 {
                return None;
            }
            let needed = (*sw as usize)
                .checked_mul(*sh as usize)
                .and_then(|n| n.checked_mul(4));
            match needed {
                Some(n) if rgba.len() >= n => {}
                _ => return None,
            }
            // B24: the filter choice depends on the device-pixel size.
            let smooth = !is_integer_upscale(dw * scale, dh * scale, *sw, *sh);
            Some(ImagePaint {
                x: dx,
                y: dy,
                w: dw,
                h: dh,
                src_w: *sw,
                src_h: *sh,
                rgba: ImagePixels::Borrowed(rgba),
                smooth,
            })
        }
        #[cfg(feature = "svg")]
        ImageSource::Svg(tree) => {
            let rw = ((dw * scale).round() as u32).max(1);
            let rh = ((dh * scale).round() as u32).max(1);
            let rgba = render_svg_cached(tree, rw, rh, data.fit == ImageFit::Fill)?;
            Some(ImagePaint {
                x: dx,
                y: dy,
                w: dw,
                h: dh,
                src_w: rw,
                src_h: rh,
                rgba: ImagePixels::Shared(rgba),
                smooth: true,
            })
        }
    }
}
