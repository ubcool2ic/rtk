//! Regression tests for the GPT 6.3 audit, Wave 1 WP-A (render).
//! Findings: B1, B2, B6, B7, B8, B9, B23, B24 (including the B1 audit repro).

use rtk::{
    Button, Canvas, Color, Compound, Fill, Frame, FrameDamage, Image, ImageFit, Label,
    LinearGradient, Opt, PackOpts, PlaceOpts, Rect, ScrollArea, Shadow, StyleSpec, Tk,
};

type Rgb = (u8, u8, u8);

/// Copy of a rendered pixmap's premultiplied RGBA8 bytes.
struct Pm {
    w: u32,
    h: u32,
    d: Vec<u8>,
}

trait Pixels {
    fn pm(&self) -> Pm;
}

impl Pixels for tiny_skia::Pixmap {
    fn pm(&self) -> Pm {
        Pm {
            w: self.width(),
            h: self.height(),
            d: self.data().to_vec(),
        }
    }
}

impl Pm {
    fn width(&self) -> u32 {
        self.w
    }
    fn height(&self) -> u32 {
        self.h
    }
}

fn px(p: &Pm, x: u32, y: u32) -> Rgb {
    let i = ((y * p.w + x) * 4) as usize;
    (p.d[i], p.d[i + 1], p.d[i + 2])
}

fn diff_count(a: &Pm, b: &Pm, tol: u8) -> usize {
    assert_eq!((a.w, a.h), (b.w, b.h), "pixmap sizes differ");
    a.d.chunks_exact(4)
        .zip(b.d.chunks_exact(4))
        .filter(|(p, q)| (0..4).any(|i| p[i].abs_diff(q[i]) > tol))
        .count()
}

fn is_red(c: Rgb) -> bool {
    c.0 > 150 && c.1 < 100 && c.2 < 100
}

fn is_magenta(c: Rgb) -> bool {
    c.0 > 200 && c.1 < 60 && c.2 > 200
}

fn placed(x: f32, y: f32, w: f32, h: f32) -> PlaceOpts {
    PlaceOpts {
        x,
        y,
        width: Some(w),
        height: Some(h),
        anchor: rtk::Anchor::Nw,
        ..PlaceOpts::default()
    }
}

/// Root with a packed holder frame that fills the window; children of the
/// holder can be placed freely.
fn holder(tk: &mut Tk) -> rtk::WidgetId {
    let root = tk.root();
    let h = Frame::new(tk, root).unwrap();
    tk.pack(
        h,
        PackOpts {
            fill: Fill::Both,
            expand: true,
            ..PackOpts::default()
        },
    );
    h
}

/// B1 (audit repro): render_to_pixmap() cleared the dirty flag without
/// refreshing the retained frame, so the next render_frame() reported None and
/// kept a stale frame.
#[test]
fn b1_offscreen_render_leaves_retained_frame_fresh() {
    let mut tk = Tk::new();
    let root = tk.root();
    let frame = Frame::new(&mut tk, root).unwrap();
    tk.pack(frame, Default::default());
    let b = Button::new(&mut tk, frame, "One").unwrap();
    tk.pack(b, Default::default());
    assert_eq!(tk.render_frame(320, 200).unwrap(), FrameDamage::Full);
    tk.config(b, Opt::Text("A much longer button caption".into()));
    let _snapshot = tk.render_to_pixmap(320, 200).unwrap();
    let dmg = tk.render_frame(320, 200).unwrap();
    let cached = tk.frame().unwrap().pm();
    let fresh = tk.render_to_pixmap(320, 200).unwrap().pm();
    let diff = diff_count(&cached, &fresh, 8);
    assert!(
        diff == 0,
        "retained frame is stale after render_to_pixmap: damage={dmg:?}, {diff} px differ"
    );
}

/// B1: save_png goes through render_to_pixmap and must also keep the retained
/// frame current; later partial changes still reach it.
#[test]
fn b1_save_png_refreshes_retained_frame() {
    let mut tk = Tk::new();
    let root = tk.root();
    let b = Button::new(&mut tk, root, "One").unwrap();
    tk.pack(b, PackOpts::default());
    tk.render_frame(200, 100).unwrap();
    tk.config(b, Opt::Text("Changed caption".into()));
    let path = std::env::temp_dir().join(format!("rtk_wpa_b1_{}.png", std::process::id()));
    tk.save_png(&path, 200, 100).unwrap();
    let _ = std::fs::remove_file(&path);
    let cached = tk.frame().unwrap().pm();
    let fresh = tk.render_to_pixmap(200, 100).unwrap().pm();
    assert_eq!(diff_count(&cached, &fresh, 0), 0);
    tk.config(b, Opt::Text("Again".into()));
    tk.render_frame(200, 100).unwrap();
    let cached = tk.frame().unwrap().pm();
    let fresh = tk.render_to_pixmap(200, 100).unwrap().pm();
    assert_eq!(diff_count(&cached, &fresh, 0), 0);
}

/// B1: an invalid offscreen size is an error and must not drop pending redraws.
#[test]
fn b1_invalid_offscreen_size_keeps_redraw_pending() {
    let mut tk = Tk::new();
    let root = tk.root();
    let b = Button::new(&mut tk, root, "One").unwrap();
    tk.pack(b, PackOpts::default());
    tk.render_frame(200, 100).unwrap();
    tk.config(b, Opt::Text("Two".into()));
    assert!(tk.needs_redraw());
    assert!(tk.render_to_pixmap(0, 10).is_err());
    assert!(tk.needs_redraw());
}

/// B2: a styled widget half scrolled out of a ScrollArea must not paint its
/// background, border or shadow outside the ScrollArea, and a fully visible
/// styled widget keeps its drop shadow outside its own rect.
#[test]
fn b2_styled_box_is_clipped_to_scrollarea() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let area = ScrollArea::new(&mut tk, h, 200.0, 100.0).unwrap();
    assert!(tk.place(area, placed(40.0, 60.0, 200.0, 100.0)));
    let content = tk.scrollarea_content(area).unwrap();
    let b = Button::new(&mut tk, content, "").unwrap();
    tk.pack(b, PackOpts::default());
    for i in 0..30 {
        let l = Label::new(&mut tk, content, format!("row {i}")).unwrap();
        tk.pack(l, PackOpts::default());
    }
    tk.style_configure(
        "Wpa.TButton",
        StyleSpec {
            bg: Some(Color::rgb(255, 0, 0)),
            border_color: Some(Color::rgb(255, 0, 0)),
            border_width: Some(2.0),
            shadow: Some(Some(Shadow {
                dx: 0.0,
                dy: -8.0,
                blur: 4.0,
                color: Color::rgba(255, 0, 0, 255),
            })),
            ..StyleSpec::default()
        },
    );
    tk.config(b, Opt::Style("Wpa.TButton".into()));
    tk.sim_resize(320, 240);
    let _ = tk.render_to_pixmap(320, 240).unwrap();
    let area_rect = tk.widget_rect(area).unwrap();
    // Scroll down so the top of the button is above the ScrollArea.
    assert!(tk.scrollarea_scroll_to(area, 0.0, 30.0));
    let p = tk.render_to_pixmap(320, 240).unwrap().pm();
    let area_top = area_rect.y.round() as u32;
    let red_above = (0..area_top.saturating_sub(1))
        .flat_map(|y| (0..p.width()).map(move |x| (x, y)))
        .filter(|&(x, y)| is_red(px(&p, x, y)))
        .count();
    assert_eq!(
        red_above, 0,
        "styled button painted {red_above} red pixels above the ScrollArea (top {area_top})"
    );
    let br = tk.widget_rect(b).unwrap();
    let inside = px(&p, (br.x + br.width / 2.0) as u32, area_top + 6);
    assert!(
        is_red(inside),
        "visible part of the button is not red: {inside:?}"
    );
}

/// B2: clipping must not remove the drop shadow of a fully visible widget.
#[test]
fn b2_unclipped_widget_keeps_shadow() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let f = Frame::new(&mut tk, h).unwrap();
    assert!(tk.place(f, placed(40.0, 40.0, 80.0, 40.0)));
    let plain = tk.render_to_pixmap(200, 140).unwrap().pm();
    tk.style_configure(
        "WpaShadow.TFrame",
        StyleSpec {
            shadow: Some(Some(Shadow {
                dx: 0.0,
                dy: 8.0,
                blur: 4.0,
                color: Color::rgba(0, 0, 0, 255),
            })),
            ..StyleSpec::default()
        },
    );
    tk.config(f, Opt::Style("WpaShadow.TFrame".into()));
    let shaded = tk.render_to_pixmap(200, 140).unwrap().pm();
    // Just below the frame the shadow darkens the background.
    let below_plain = px(&plain, 80, 84);
    let below_shaded = px(&shaded, 80, 84);
    assert!(
        below_shaded.0 + 10 < below_plain.0,
        "shadow missing below fully visible frame: {below_plain:?} vs {below_shaded:?}"
    );
}

/// B6: compound images are logical-pixel sized; at 2x a 16x16 icon must be
/// drawn about 32x32 device px.
#[test]
fn b6_compound_image_scales_with_hidpi() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let icon: Vec<u8> = [255u8, 0, 255, 255].repeat(16 * 16);
    let id = tk.register_image_rgba(16, 16, &icon).unwrap();
    let b = Button::new(&mut tk, h, "").unwrap();
    tk.config(b, Opt::Image(id));
    tk.config(b, Opt::Compound(Compound::ImageOnly));
    assert!(tk.place(b, placed(20.0, 20.0, 80.0, 60.0)));
    assert!(tk.sim_scale_factor(2.0));
    let p = tk.render_to_pixmap(240, 200).unwrap().pm();
    let xs: Vec<u32> = (0..p.height())
        .flat_map(|y| (0..p.width()).map(move |x| (x, y)))
        .filter(|&(x, y)| is_magenta(px(&p, x, y)))
        .map(|(x, _)| x)
        .collect();
    assert!(!xs.is_empty(), "icon not drawn");
    let w = xs.iter().max().unwrap() - xs.iter().min().unwrap() + 1;
    assert!(
        (30..=34).contains(&w),
        "16px icon at 2x should span ~32 device px, got {w}"
    );
}

/// B6: an oversized compound image is clipped to the widget clip.
#[test]
fn b6_compound_image_is_clipped_to_widget() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let icon: Vec<u8> = [255u8, 0, 255, 255].repeat(60 * 60);
    let id = tk.register_image_rgba(60, 60, &icon).unwrap();
    let b = Button::new(&mut tk, h, "").unwrap();
    tk.config(b, Opt::Image(id));
    tk.config(b, Opt::Compound(Compound::ImageOnly));
    assert!(tk.place(b, placed(40.0, 40.0, 20.0, 20.0)));
    let p = tk.render_to_pixmap(160, 120).unwrap().pm();
    let r = tk.widget_rect(b).unwrap();
    let mut outside = 0;
    for y in 0..p.height() {
        for x in 0..p.width() {
            let inside = (x as f32) >= r.x - 1.0
                && (x as f32) <= r.x + r.width + 1.0
                && (y as f32) >= r.y - 1.0
                && (y as f32) <= r.y + r.height + 1.0;
            if !inside && is_magenta(px(&p, x, y)) {
                outside += 1;
            }
        }
    }
    assert_eq!(
        outside, 0,
        "oversized icon painted {outside} px outside the button"
    );
}

/// B7: widgets drawn through a sub-pixmap (canvas here) honour opacity.
#[test]
fn b7_sub_pixmap_widgets_honour_opacity() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let c = Canvas::new(&mut tk, h, 80.0, 60.0).unwrap();
    assert!(tk.place(c, placed(20.0, 20.0, 80.0, 60.0)));
    tk.canvas_create_rect(c, 0.0, 0.0, 80.0, 60.0, Color::rgb(255, 0, 0));
    let r = {
        let _ = tk.render_to_pixmap(160, 120).unwrap();
        tk.widget_rect(c).unwrap()
    };
    let (sx, sy) = ((r.x + r.width / 2.0) as u32, (r.y + r.height / 2.0) as u32);
    let opaque = px(&tk.render_to_pixmap(160, 120).unwrap().pm(), sx, sy);
    assert!(is_red(opaque), "setup: canvas centre {opaque:?}");
    tk.style_configure(
        "Wpa.TCanvas",
        StyleSpec {
            opacity: Some(0.5),
            ..StyleSpec::default()
        },
    );
    tk.config(c, Opt::Style("Wpa.TCanvas".into()));
    let faded = px(&tk.render_to_pixmap(160, 120).unwrap().pm(), sx, sy);
    assert!(
        faded.1 > 60 && faded.2 > 60,
        "canvas ignored opacity 0.5: opaque {opaque:?}, faded {faded:?}"
    );
}

/// B8: a vertical gradient spans the widget height (CSS gradient line), not
/// the half-diagonal.
#[test]
fn b8_vertical_gradient_spans_widget() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let f = Frame::new(&mut tk, h).unwrap();
    assert!(tk.place(f, placed(10.0, 10.0, 300.0, 40.0)));
    tk.style_configure(
        "Wpa.TFrame",
        StyleSpec {
            gradient: Some(Some(LinearGradient {
                angle_deg: 180.0,
                stops: vec![(0.0, Color::rgb(255, 0, 0)), (1.0, Color::rgb(0, 0, 255))],
            })),
            radius: Some(0.0),
            border_width: Some(0.0),
            ..StyleSpec::default()
        },
    );
    tk.config(f, Opt::Style("Wpa.TFrame".into()));
    let p = tk.render_to_pixmap(340, 80).unwrap().pm();
    let r = tk.widget_rect(f).unwrap();
    let cx = (r.x + r.width / 2.0) as u32;
    let top = px(&p, cx, (r.y + 2.0) as u32);
    let bottom = px(&p, cx, (r.y + r.height - 3.0) as u32);
    assert!(
        top.0 > 200 && top.2 < 60,
        "top of a 180deg gradient should be the first stop (red), got {top:?}"
    );
    assert!(
        bottom.2 > 200 && bottom.0 < 60,
        "bottom of a 180deg gradient should be the last stop (blue), got {bottom:?}"
    );
}

/// B9: a partial repaint whose damage touches only a neighbour's drop shadow
/// must repaint that shadow, matching a full render.
#[test]
fn b9_partial_repaint_keeps_neighbour_shadow() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let a = Frame::new(&mut tk, h).unwrap();
    assert!(tk.place(a, placed(20.0, 20.0, 80.0, 60.0)));
    tk.style_configure(
        "WpaShadow.TFrame",
        StyleSpec {
            shadow: Some(Some(Shadow {
                dx: 14.0,
                dy: 14.0,
                blur: 6.0,
                color: Color::rgba(0, 0, 0, 220),
            })),
            ..StyleSpec::default()
        },
    );
    tk.config(a, Opt::Style("WpaShadow.TFrame".into()));
    let l = Label::new(&mut tk, h, "label").unwrap();
    assert!(tk.place(l, placed(150.0, 120.0, 60.0, 20.0)));
    assert_eq!(tk.render_frame(240, 160).unwrap(), FrameDamage::Full);
    // Damage a small rect inside the frame's shadow, outside the frame rect.
    tk.invalidate_rect(Rect::new(104.0, 84.0, 8.0, 8.0));
    let dmg = tk.render_frame(240, 160).unwrap();
    assert!(
        matches!(dmg, FrameDamage::Partial(_)),
        "expected a partial repaint, got {dmg:?}"
    );
    let cached = tk.frame().unwrap().pm();
    let fresh = tk.render_to_pixmap(240, 160).unwrap().pm();
    let diff = diff_count(&cached, &fresh, 4);
    assert_eq!(
        diff, 0,
        "partial repaint ({dmg:?}) differs from full render in {diff} px"
    );
}

/// B23: an SVG with ImageFit::Fill stretches to the widget instead of being
/// letterboxed, and the raster cache does not mix fit modes.
#[cfg(feature = "svg")]
#[test]
fn b23_svg_fill_stretches() {
    let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" width="20" height="20"><rect width="20" height="20" fill="#ff0000"/></svg>"##;
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let img = Image::new(&mut tk, h, 120.0, 30.0).unwrap();
    assert!(tk.image_set_svg(img, svg));
    assert!(tk.image_set_fit(img, ImageFit::Fill));
    assert!(tk.place(img, placed(10.0, 10.0, 120.0, 30.0)));
    let _ = tk.render_to_pixmap(160, 60).unwrap();
    let r = tk.widget_rect(img).unwrap();
    let (lx, cy) = ((r.x + 3.0) as u32, (r.y + r.height / 2.0) as u32);
    let left = px(&tk.render_to_pixmap(160, 60).unwrap().pm(), lx, cy);
    assert!(
        is_red(left),
        "SVG Fill is letterboxed: left edge pixel {left:?}"
    );
    assert!(tk.image_set_fit(img, ImageFit::Contain));
    let left = px(&tk.render_to_pixmap(160, 60).unwrap().pm(), lx, cy);
    assert!(!is_red(left), "Contain should letterbox: {left:?}");
    assert!(tk.image_set_fit(img, ImageFit::Fill));
    let left = px(&tk.render_to_pixmap(160, 60).unwrap().pm(), lx, cy);
    assert!(is_red(left), "Fill after Contain: {left:?}");
}

/// B24: an RGBA image shown at its logical size on a 2x display is a 2x
/// integer device upscale and must use nearest sampling (crisp texels).
#[test]
fn b24_integer_upscale_uses_device_pixels() {
    let mut tk = Tk::new();
    let h = holder(&mut tk);
    let img = Image::new(&mut tk, h, 4.0, 4.0).unwrap();
    let mut rgba = Vec::new();
    for y in 0..4 {
        for x in 0..4 {
            let v = if (x + y) % 2 == 0 { 255 } else { 0 };
            rgba.extend_from_slice(&[v, v, v, 255]);
        }
    }
    assert!(tk.image_set_rgba(img, 4, 4, &rgba));
    assert!(tk.image_set_fit(img, ImageFit::Fill));
    assert!(tk.place(img, placed(10.0, 10.0, 4.0, 4.0)));
    assert!(tk.sim_scale_factor(2.0));
    let p = tk.render_to_pixmap(80, 80).unwrap().pm();
    let r = tk.widget_rect(img).unwrap();
    // Each source texel covers 2x2 device px; with nearest sampling the two
    // device pixels inside one texel are identical and pure black/white.
    let x0 = (r.x * 2.0).round() as u32;
    let y0 = (r.y * 2.0).round() as u32;
    let a = px(&p, x0, y0);
    let b = px(&p, x0 + 1, y0);
    assert_eq!(a, b, "bilinear blur inside a texel: {a:?} vs {b:?}");
    assert!(a.0 > 250 || a.0 < 5, "texel not crisp: {a:?}");
}

/// P3: the cached canvas display list must be invalidated by every change:
/// moving, deleting, adding, reordering-relevant edits and scrolling.
#[test]
fn p3_canvas_display_list_cache_tracks_mutations() {
    let build = || {
        let mut tk = Tk::new();
        let h = holder(&mut tk);
        let c = Canvas::new(&mut tk, h, 120.0, 90.0).unwrap();
        assert!(tk.place(c, placed(10.0, 10.0, 120.0, 90.0)));
        let a = tk
            .canvas_create_rect(c, 5.0, 5.0, 40.0, 30.0, Color::rgb(255, 0, 0))
            .unwrap();
        let b = tk
            .canvas_create_rect(c, 20.0, 20.0, 70.0, 60.0, Color::rgb(0, 0, 255))
            .unwrap();
        tk.canvas_create_text(c, 10.0, 70.0, "txt", Color::rgb(0, 128, 0));
        (tk, c, a, b)
    };
    let (mut tk, c, a, b) = build();
    let first = tk.render_to_pixmap(160, 120).unwrap().pm();
    // Paint again unchanged (cache hit) and compare with a fresh scene.
    let again = tk.render_to_pixmap(160, 120).unwrap().pm();
    assert_eq!(diff_count(&first, &again, 0), 0);
    let (fresh, _, _, _) = build();
    let mut fresh = fresh;
    assert_eq!(
        diff_count(&first, &fresh.render_to_pixmap(160, 120).unwrap().pm(), 0),
        0
    );

    // Move an item: cached list must not show the old position.
    assert!(tk.canvas_move(c, a, 30.0, 25.0));
    let moved = tk.render_to_pixmap(160, 120).unwrap().pm();
    assert!(diff_count(&first, &moved, 0) > 0, "move not reflected");
    let (mut f2, c2, a2, _) = build();
    f2.canvas_move(c2, a2, 30.0, 25.0);
    assert_eq!(
        diff_count(&moved, &f2.render_to_pixmap(160, 120).unwrap().pm(), 0),
        0
    );

    // Delete an item.
    assert!(tk.canvas_delete(c, b));
    let deleted = tk.render_to_pixmap(160, 120).unwrap().pm();
    let (mut f3, c3, a3, b3) = build();
    f3.canvas_move(c3, a3, 30.0, 25.0);
    f3.canvas_delete(c3, b3);
    assert_eq!(
        diff_count(&deleted, &f3.render_to_pixmap(160, 120).unwrap().pm(), 0),
        0
    );

    // Add an item into the freed slot.
    tk.canvas_create_rect(c, 60.0, 5.0, 110.0, 40.0, Color::rgb(255, 200, 0));
    let added = tk.render_to_pixmap(160, 120).unwrap().pm();
    assert!(diff_count(&deleted, &added, 0) > 0, "add not reflected");

    // Scroll the view: compare with a fresh scene scrolled the same way.
    tk.canvas_scrollregion(c, 400.0, 400.0);
    tk.yview_moveto(c, 0.1);
    let scrolled = tk.render_to_pixmap(160, 120).unwrap().pm();
    let (mut f4, c4, a4, b4) = build();
    f4.canvas_move(c4, a4, 30.0, 25.0);
    f4.canvas_delete(c4, b4);
    f4.canvas_create_rect(c4, 60.0, 5.0, 110.0, 40.0, Color::rgb(255, 200, 0));
    f4.canvas_scrollregion(c4, 400.0, 400.0);
    f4.yview_moveto(c4, 0.1);
    let fresh_scrolled = f4.render_to_pixmap(160, 120).unwrap().pm();
    assert_eq!(
        diff_count(&scrolled, &fresh_scrolled, 0),
        0,
        "scroll not reflected"
    );
    assert!(
        diff_count(&added, &scrolled, 0) > 0,
        "scroll did not change the picture"
    );
}

/// B1: an offscreen snapshot at a different size must not replace the
/// retained frame with a wrong-sized surface or drop pending redraws.
#[test]
fn b1_different_size_snapshot_keeps_retained_frame() {
    let mut tk = Tk::new();
    let root = tk.root();
    let b = Button::new(&mut tk, root, "One").unwrap();
    tk.pack(b, PackOpts::default());
    tk.render_frame(200, 100).unwrap();
    tk.config(b, Opt::Text("Changed caption".into()));
    let _ = tk.render_to_pixmap(320, 240).unwrap();
    let f = tk.frame().unwrap().pm();
    assert_eq!((f.width(), f.height()), (200, 100));
    assert!(
        tk.needs_redraw(),
        "pending redraw dropped by offscreen snapshot"
    );
    let dmg = tk.render_frame(200, 100).unwrap();
    assert_ne!(dmg, FrameDamage::None);
    let cached = tk.frame().unwrap().pm();
    let fresh = tk.render_to_pixmap(200, 100).unwrap().pm();
    assert_eq!(diff_count(&cached, &fresh, 0), 0);
}
