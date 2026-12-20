//! WP-B style/theme regression and stylesheet feature tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rtk::{
    Button, Color, ColorRole, Edges, Frame, Label, Opt, PackOpts, State, StyleSpec, Theme, Tk,
    Tokens,
};

fn temp_sheet(tag: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("rtk-wpb-{tag}-{}-{nonce}.css", std::process::id()))
}

fn rewrite(path: &Path, contents: &str) {
    std::thread::sleep(Duration::from_millis(30));
    fs::write(path, contents).unwrap();
}

/// B3: user configure contributions survive every built-in style rebuild.
#[test]
fn b3_user_configure_survives_theme_token_accent_and_colourblind_rebuilds() {
    let mut tk = Tk::new();
    let root = tk.root();
    let button = Button::new(&mut tk, root, "custom").unwrap();
    let fg = Color::rgb(7, 19, 31);
    tk.style_configure(
        "TButton",
        StyleSpec {
            fg: Some(fg),
            ..Default::default()
        },
    );

    tk.set_theme(Theme::Dark);
    assert_eq!(tk.resolved_style(button).unwrap().fg, fg);
    let mut tokens = Tokens::material();
    tokens.palette.bg = Color::rgb(1, 2, 3);
    tk.set_tokens(tokens);
    assert_eq!(tk.resolved_style(button).unwrap().fg, fg);
    tk.set_accent(Color::rgb(4, 80, 120));
    assert_eq!(tk.resolved_style(button).unwrap().fg, fg);
    tk.set_colorblind_safe(true);
    assert_eq!(tk.resolved_style(button).unwrap().fg, fg);
    tk.set_colorblind_safe(false);
    assert_eq!(tk.resolved_style(button).unwrap().fg, fg);
}

/// B15: combined state maps apply after all active single-bit maps.
#[test]
fn b15_combined_state_map_and_combined_stylesheet_selector_apply() {
    let mut tk = Tk::new();
    tk.geometry(240, 120);
    let root = tk.root();
    let button = Button::new(&mut tk, root, "combined").unwrap();
    tk.pack(button, PackOpts::default());
    tk.style_map(
        "TButton",
        State::HOVER,
        StyleSpec {
            bg: Some(Color::rgb(10, 0, 0)),
            ..Default::default()
        },
    );
    tk.style_map(
        "TButton",
        State::PRESSED,
        StyleSpec {
            bg: Some(Color::rgb(20, 0, 0)),
            ..Default::default()
        },
    );
    tk.style_map(
        "TButton",
        State::HOVER | State::PRESSED,
        StyleSpec {
            bg: Some(Color::rgb(30, 40, 50)),
            ..Default::default()
        },
    );
    let _ = tk.render_to_pixmap(240, 120);
    let rect = tk.widget_rect(button).unwrap();
    tk.sim_mouse_move(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
    tk.sim_mouse_down();
    assert_eq!(
        tk.resolved_style(button).unwrap().bg,
        Color::rgb(30, 40, 50)
    );

    tk.clear_stylesheets();
    tk.style_reset("TButton");
    tk.load_stylesheet("TButton:hover:pressed { background: rgb(60, 70, 80); }")
        .unwrap();
    assert_eq!(
        tk.resolved_style(button).unwrap().bg,
        Color::rgb(60, 70, 80)
    );
}

/// B15: named styles support combined maps and retain sparse class fallbacks.
#[test]
fn b15_combined_state_maps_for_named_styles() {
    let mut tk = Tk::new();
    tk.geometry(240, 120);
    let root = tk.root();
    let button = Button::new(&mut tk, root, "named combined").unwrap();
    tk.config(button, Opt::Style("Combined.TButton".into()));
    tk.pack(button, PackOpts::default());
    tk.style_map(
        "Combined.TButton",
        State::HOVER,
        StyleSpec {
            bg: Some(Color::rgb(11, 12, 13)),
            ..Default::default()
        },
    );
    tk.style_map(
        "Combined.TButton",
        State::PRESSED,
        StyleSpec {
            bg: Some(Color::rgb(21, 22, 23)),
            ..Default::default()
        },
    );
    tk.style_map(
        "Combined.TButton",
        State::HOVER | State::PRESSED,
        StyleSpec {
            bg: Some(Color::rgb(31, 32, 33)),
            ..Default::default()
        },
    );
    let _ = tk.render_to_pixmap(240, 120);
    let rect = tk.widget_rect(button).unwrap();
    tk.sim_mouse_move(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
    tk.sim_mouse_down();
    assert_eq!(
        tk.resolved_style(button).unwrap().bg,
        Color::rgb(31, 32, 33)
    );

    tk.load_stylesheet("Combined.TButton:hover:pressed { background: rgb(41, 42, 43); }")
        .unwrap();
    assert_eq!(
        tk.resolved_style(button).unwrap().bg,
        Color::rgb(41, 42, 43)
    );
}

/// B16: sparse named state maps overlay, rather than replace, class maps.
#[test]
fn b16_named_state_map_merges_over_class_state_map() {
    let mut tk = Tk::new();
    let root = tk.root();
    let button = Button::new(&mut tk, root, "disabled").unwrap();
    tk.config(button, Opt::Style("Custom.TButton".into()));
    tk.style_map(
        "Custom.TButton",
        State::DISABLED,
        StyleSpec {
            bg: Some(Color::rgb(12, 34, 56)),
            ..Default::default()
        },
    );
    tk.config(button, Opt::Disabled(true));
    let style = tk.resolved_style(button).unwrap();
    assert_eq!(style.bg, Color::rgb(12, 34, 56));
    assert_eq!(style.fg, tk.tokens().palette.muted);
    assert!(style.opacity < 1.0);
}

/// B16: a built-in state stylesheet rule merges over the built-in state spec.
#[test]
fn b16_builtin_state_stylesheet_rule_merges_over_builtin_spec() {
    let mut tk = Tk::new();
    let root = tk.root();
    let button = Button::new(&mut tk, root, "disabled").unwrap();
    tk.config(button, Opt::Disabled(true));
    tk.load_stylesheet("TButton:disabled { background: #0c2238; }")
        .unwrap();
    let style = tk.resolved_style(button).unwrap();
    assert_eq!(style.bg, Color::rgb(12, 34, 56));
    assert_eq!(style.fg, tk.tokens().palette.muted);
    assert_eq!(style.opacity, 0.55);
}

/// B30: initial failures are retried and failed reloads retain their old mtime.
#[test]
fn b30_watch_reports_failure_and_failed_reload_does_not_advance_mtime() {
    let mut tk = Tk::new();
    let missing = temp_sheet("missing");
    let _ = fs::remove_file(&missing);
    assert!(!tk.watch_stylesheet(&missing));

    let path = temp_sheet("retry");
    fs::write(&path, "TButton { definitely-unknown: 1; }").unwrap();
    assert!(!tk.watch_stylesheet(&path));
    // No sleep: even if this write receives the same real mtime, the sentinel
    // stored by the failed initial load makes the very next poll retry.
    fs::write(&path, "TButton { background: #010203; }").unwrap();
    assert!(tk.poll_stylesheet(), "initially failed watch must retry");
    let root = tk.root();
    let button = Button::new(&mut tk, root, "watched").unwrap();
    assert_eq!(tk.resolved_style(button).unwrap().bg, Color::rgb(1, 2, 3));

    rewrite(&path, "TButton { another-unknown: 1; }");
    assert!(!tk.poll_stylesheet());
    assert_eq!(tk.resolved_style(button).unwrap().bg, Color::rgb(1, 2, 3));
    rewrite(&path, "TButton { background: #040506; }");
    assert!(
        tk.poll_stylesheet(),
        "failed reload must not consume its mtime"
    );
    assert_eq!(tk.resolved_style(button).unwrap().bg, Color::rgb(4, 5, 6));

    // L2 also applies to watched files: removed selectors disappear on reload.
    rewrite(&path, "TLabel { color: #070809; }");
    assert!(tk.poll_stylesheet());
    assert_ne!(tk.resolved_style(button).unwrap().bg, Color::rgb(4, 5, 6));
    let _ = fs::remove_file(path);
}

/// L2: string loads replace old rules and user contributions survive replacement.
#[test]
fn l2_stylesheet_replacement_removes_deleted_selectors_and_properties() {
    let mut tk = Tk::new();
    let root = tk.root();
    let button = Button::new(&mut tk, root, "button").unwrap();
    let label = Label::new(&mut tk, root, "label").unwrap();
    let old_label = Color::rgb(90, 10, 20);
    tk.load_stylesheet(
        "TButton { background: #112233; color: #a0b0c0; } TLabel { color: #5a0a14; }",
    )
    .unwrap();
    assert_eq!(tk.resolved_style(label).unwrap().fg, old_label);
    tk.style_configure(
        "TButton",
        StyleSpec {
            border_color: Some(Color::rgb(8, 9, 10)),
            ..Default::default()
        },
    );

    tk.load_stylesheet("TButton { background: #445566; }")
        .unwrap();
    let style = tk.resolved_style(button).unwrap();
    assert_eq!(style.bg, Color::rgb(0x44, 0x55, 0x66));
    assert_eq!(
        style.fg,
        tk.tokens().palette.fg,
        "deleted color property must be gone"
    );
    assert_ne!(
        tk.resolved_style(label).unwrap().fg,
        old_label,
        "deleted selector must be gone"
    );
    assert_eq!(
        style.border_color,
        Color::rgb(8, 9, 10),
        "user configure survives reload"
    );

    tk.clear_stylesheets();
    assert_ne!(
        tk.resolved_style(button).unwrap().bg,
        Color::rgb(0x44, 0x55, 0x66)
    );
    assert_eq!(
        tk.resolved_style(button).unwrap().border_color,
        Color::rgb(8, 9, 10)
    );
}

/// P6: inherited text remains exact at depth and after ancestor reconfiguration.
#[test]
fn p6_deep_inheritance_cache_tracks_every_ancestor_change() {
    let mut tk = Tk::new();
    let root = tk.root();
    let top = Frame::new(&mut tk, root).unwrap();
    let first = Color::rgb(201, 42, 17);
    tk.config(
        top,
        Opt::StyleOverride(StyleSpec {
            fg: Some(first),
            font_size: Some(23.0),
            ..Default::default()
        }),
    );
    let mut frames = vec![top];
    for _ in 1..200 {
        let parent = *frames.last().unwrap();
        frames.push(Frame::new(&mut tk, parent).unwrap());
    }
    let label = Label::new(&mut tk, *frames.last().unwrap(), "deep").unwrap();
    for frame in &frames {
        assert_eq!(tk.resolved_style(*frame).unwrap().fg, first);
    }
    assert_eq!(tk.resolved_style(label).unwrap().fg, first);
    assert_eq!(tk.resolved_style(label).unwrap().font_size, 23.0);

    let second = Color::rgb(3, 177, 99);
    tk.config(
        top,
        Opt::StyleOverride(StyleSpec {
            fg: Some(second),
            font_size: Some(19.0),
            ..Default::default()
        }),
    );
    for frame in frames.iter().rev() {
        assert_eq!(tk.resolved_style(*frame).unwrap().fg, second);
    }
    assert_eq!(tk.resolved_style(label).unwrap().fg, second);
    assert_eq!(tk.resolved_style(label).unwrap().font_size, 19.0);
}

/// P6: the nearest ancestor wins and its override beats its named style.
#[test]
fn p6_closest_ancestor_and_local_override_win() {
    let mut tk = Tk::new();
    let root = tk.root();
    let outer = Frame::new(&mut tk, root).unwrap();
    let inner = Frame::new(&mut tk, outer).unwrap();
    let label = Label::new(&mut tk, inner, "closest").unwrap();
    tk.style_configure(
        "OuterText",
        StyleSpec {
            fg: Some(Color::rgb(1, 2, 3)),
            ..Default::default()
        },
    );
    tk.style_configure(
        "InnerText",
        StyleSpec {
            fg: Some(Color::rgb(4, 5, 6)),
            font_size: Some(21.0),
            ..Default::default()
        },
    );
    tk.config(outer, Opt::Style("OuterText".into()));
    tk.config(
        outer,
        Opt::StyleOverride(StyleSpec {
            fg: Some(Color::rgb(7, 8, 9)),
            ..Default::default()
        }),
    );
    tk.config(inner, Opt::Style("InnerText".into()));

    let style = tk.resolved_style(label).unwrap();
    assert_eq!(style.fg, Color::rgb(4, 5, 6));
    assert_eq!(style.font_size, 21.0);
    assert_eq!(tk.resolved_style(label).unwrap().fg, Color::rgb(4, 5, 6));

    tk.config(
        inner,
        Opt::StyleOverride(StyleSpec {
            fg: Some(Color::rgb(10, 11, 12)),
            ..Default::default()
        }),
    );
    assert_eq!(tk.resolved_style(label).unwrap().fg, Color::rgb(10, 11, 12));
    assert_eq!(
        tk.resolved_style(label).unwrap().fg,
        Color::rgb(10, 11, 12),
        "a cached hit after an ancestor change must retain precedence"
    );
    tk.set_theme(Theme::Dark);
    assert_eq!(tk.resolved_style(label).unwrap().fg, Color::rgb(10, 11, 12));
    assert_eq!(tk.resolved_style(label).unwrap().fg, Color::rgb(10, 11, 12));
}

/// P7: a real state change with identical animated colours starts no transition.
#[test]
fn p7_no_transition_when_animated_colours_do_not_change() {
    let mut tk = Tk::new();
    tk.geometry(180, 100);
    let root = tk.root();
    let button = Button::new(&mut tk, root, "stable").unwrap();
    tk.pack(button, PackOpts::default());
    tk.config(
        button,
        Opt::StyleOverride(StyleSpec {
            bg: Some(Color::rgb(20, 30, 40)),
            fg: Some(Color::rgb(50, 60, 70)),
            border_color: Some(Color::rgb(80, 90, 100)),
            transition_ms: Some(120),
            ..Default::default()
        }),
    );
    tk.style_map(
        "TButton",
        State::HOVER,
        StyleSpec {
            bg: Some(Color::rgb(20, 30, 40)),
            fg: Some(Color::rgb(50, 60, 70)),
            border_color: Some(Color::rgb(80, 90, 100)),
            ..Default::default()
        },
    );
    let _ = tk.render_to_pixmap(180, 100);
    assert!(!tk.is_animating());
    let rect = tk.widget_rect(button).unwrap();
    tk.sim_mouse_move(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
    assert!(tk.widget_state(button).contains(State::HOVER));
    assert!(
        !tk.is_animating(),
        "unchanged colours must not start a 120ms transition"
    );
}

/// P9: cached semantic values invalidate for theme, token and mode changes.
#[test]
fn p9_semantic_cache_reflects_theme_tokens_and_colourblind_mode() {
    let mut tk = Tk::new();
    assert_eq!(tk.color(ColorRole::Background), Tokens::light().palette.bg);
    let cached = tk.semantic_tokens();
    assert_eq!(tk.semantic_tokens(), cached);

    tk.set_theme(Theme::Dark);
    assert_eq!(tk.color(ColorRole::Background), Tokens::dark().palette.bg);
    assert_eq!(tk.semantic_tokens().colors.text, Tokens::dark().palette.fg);

    let mut custom = Tokens::dark();
    custom.palette.accent = Color::rgb(1, 99, 201);
    custom.palette.bg = Color::rgb(9, 8, 7);
    tk.set_tokens(custom);
    assert_eq!(tk.color(ColorRole::Accent), Color::rgb(1, 99, 201));
    assert_eq!(tk.color(ColorRole::Background), Color::rgb(9, 8, 7));

    let normal_danger = tk.color(ColorRole::Danger);
    tk.set_colorblind_safe(true);
    assert_eq!(tk.color(ColorRole::Danger), Color::rgb(240, 120, 40));
    tk.set_colorblind_safe(false);
    assert_eq!(tk.color(ColorRole::Danger), normal_danger);
}

/// Three-value padding and margin follow CSS top/right-left/bottom semantics.
#[test]
fn stylesheet_three_value_padding_and_margin() {
    let mut tk = Tk::new();
    tk.load_stylesheet("TButton { padding: 1px 2px 3px; margin: 4 5 6; }")
        .unwrap();
    let root = tk.root();
    let button = Button::new(&mut tk, root, "edges").unwrap();
    let style = tk.resolved_style(button).unwrap();
    assert_eq!(style.padding, Edges::new(1.0, 2.0, 3.0, 2.0));
    assert_eq!(style.margin, Edges::new(4.0, 5.0, 6.0, 5.0));
}

/// rgb()/rgba() work in plain, border, shadow and comma-containing gradient values.
#[test]
fn stylesheet_rgb_and_rgba_colours_in_all_colour_positions() {
    let mut tk = Tk::new();
    tk.load_stylesheet(
        "TButton { color: rgb(1, 2, 3); border: 2px rgba(4, 5, 6, 0.5); \
         box-shadow: 0 1 2 rgba(7, 8, 9, 128); } \
         Accent.TButton:hover { background: linear-gradient(90deg, rgb(10, 20, 30), rgba(40, 50, 60, 1) 100%); }",
    ).unwrap();
    let root = tk.root();
    let button = Button::new(&mut tk, root, "rgb").unwrap();
    let style = tk.resolved_style(button).unwrap();
    assert_eq!(style.fg, Color::rgb(1, 2, 3));
    assert_eq!(style.border_color, Color::rgba(4, 5, 6, 128));
    assert_eq!(style.shadow.unwrap().color, Color::rgba(7, 8, 9, 128));

    tk.config(button, Opt::Style("Accent.TButton".into()));
    tk.pack(button, PackOpts::default());
    let _ = tk.render_to_pixmap(200, 100);
    let rect = tk.widget_rect(button).unwrap();
    tk.sim_mouse_move(rect.x + rect.width / 2.0, rect.y + rect.height / 2.0);
    let gradient = tk.resolved_style(button).unwrap().gradient.unwrap();
    assert_eq!(gradient.stops.len(), 2);
    assert_eq!(gradient.stops[0].1, Color::rgb(10, 20, 30));
    assert_eq!(gradient.stops[1].1, Color::rgba(40, 50, 60, 255));
}

/// Unknown declarations are errors carrying their source line and property.
#[test]
fn stylesheet_unknown_property_is_a_strict_diagnostic() {
    let mut tk = Tk::new();
    let error = tk
        .load_stylesheet("\nTButton {\n  colour: red;\n}")
        .unwrap_err();
    assert_eq!(error.line, 3);
    assert!(error.message.contains("colour"), "{error}");
    assert!(tk
        .load_stylesheet("TButton { background: #010203; }")
        .is_ok());
}

/// Public reset/unmap APIs restore builtins without disturbing other maps.
#[test]
fn stylesheet_reset_unmap_and_clear_apis() {
    let mut tk = Tk::new();
    let root = tk.root();
    let button = Button::new(&mut tk, root, "reset").unwrap();
    let custom = Color::rgb(91, 82, 73);
    tk.style_configure(
        "TButton",
        StyleSpec {
            bg: Some(custom),
            ..Default::default()
        },
    );
    assert_eq!(tk.resolved_style(button).unwrap().bg, custom);
    tk.style_reset("TButton");
    assert_ne!(tk.resolved_style(button).unwrap().bg, custom);

    let hover = Color::rgb(1, 2, 3);
    tk.style_map(
        "TButton",
        State::HOVER,
        StyleSpec {
            bg: Some(hover),
            ..Default::default()
        },
    );
    tk.style_unmap("TButton", State::HOVER);
    tk.style_reset("TButton");
    tk.load_stylesheet("TButton { background: #070809; }")
        .unwrap();
    assert_eq!(tk.resolved_style(button).unwrap().bg, Color::rgb(7, 8, 9));
    tk.clear_stylesheets();
    assert_ne!(tk.resolved_style(button).unwrap().bg, Color::rgb(7, 8, 9));
}
