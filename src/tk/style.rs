//! Styling cascade, themes, tokens, images and animation.

#[allow(unused_imports)]
use super::*;

/// Returns the style class name used for the given widget kind.
pub(crate) fn kind_class_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Frame => "TFrame",
        Kind::Label => "TLabel",
        Kind::Button => "TButton",
        Kind::Entry => "TEntry",
        Kind::Checkbutton => "TCheckbutton",
        Kind::Scale => "TScale",
        Kind::Listbox => "TListbox",
        Kind::Scrollbar => "TScrollbar",
        Kind::Radiobutton => "TRadiobutton",
        Kind::Canvas => "TCanvas",
        Kind::Spinbox => "TSpinbox",
        Kind::ProgressBar => "TProgressbar",
        Kind::Text => "TText",
        Kind::Combobox => "TCombobox",
        Kind::Notebook => "TNotebook",
        Kind::ProgressRing => "TProgressRing",
        Kind::Switch => "TSwitch",
        Kind::Slider => "TSlider",
        Kind::DoubleSpinbox => "TDoubleSpinbox",
        Kind::ScrollArea => "TScrollArea",
        Kind::Table => "TTable",
        Kind::TreeView => "TTreeview",
        Kind::Menubar => "TMenubar",
        Kind::Chart => "TChart",
        Kind::Image => "TImage",
    }
}

fn pixmap_from_rgba(w: u32, h: u32, rgba: &[u8]) -> Option<Pixmap> {
    let expected = (w as usize)
        .checked_mul(h as usize)
        .and_then(|n| n.checked_mul(4));
    if w == 0 || h == 0 || expected != Some(rgba.len()) {
        return None;
    }
    let mut pixmap = Pixmap::new(w, h)?;
    let data = pixmap.data_mut();
    for (dst, src) in data.chunks_exact_mut(4).zip(rgba.chunks_exact(4)) {
        let a = u32::from(src[3]);
        dst[0] = ((u32::from(src[0]) * a + 127) / 255) as u8;
        dst[1] = ((u32::from(src[1]) * a + 127) / 255) as u8;
        dst[2] = ((u32::from(src[2]) * a + 127) / 255) as u8;
        dst[3] = src[3];
    }
    Some(pixmap)
}

pub(crate) struct NodeSnapshot {
    pub(crate) scale: Option<crate::Var<i64>>,
    pub(crate) range: (i64, i64),
    pub(crate) canvas_size: (f32, f32),
    /// Legacy sizing value retained for shared snapshot construction.
    #[allow(dead_code)]
    pub(crate) progress_length: f32,
    pub(crate) list_height: usize,
    pub(crate) parent: Option<WidgetId>,
    pub(crate) kind: Kind,
    pub(crate) style: crate::widgets::Style,
    pub(crate) image: Option<ImageId>,
}

/// Legacy (pre-style-engine) dark-theme background/foreground for a widget
/// kind. Shared by `set_theme` and widget creation so both agree (review F9).
pub(crate) fn dark_default_colors(kind: Kind) -> (Color, Color) {
    let bg = match kind {
        Kind::Entry | Kind::Listbox | Kind::Text | Kind::Combobox => Color::rgb(23, 26, 33),
        Kind::Canvas => Color::rgb(20, 22, 28),
        _ => Color::rgb(23, 26, 33),
    };
    (bg, Color::rgb(230, 232, 238))
}

impl Tk {
    // -----------------------------------------------------------------------
    // Style API
    // -----------------------------------------------------------------------

    /// ttk `style.configure(name, **opts)`: sets the base spec of a named style.
    /// The user specification survives theme rebuilds and stylesheet reloads.
    pub fn style_configure(&mut self, style_name: impl Into<String>, spec: StyleSpec) {
        self.style_engine.configure(style_name, spec);
        self.dirty = true;
    }

    /// ttk `style.map(name, state=[...])`: sets the spec applied while `state` is active.
    /// Combined states such as `HOVER | PRESSED` are supported.
    pub fn style_map(&mut self, style_name: impl Into<String>, state: State, spec: StyleSpec) {
        self.style_engine.map(style_name, state, spec);
        self.dirty = true;
    }

    /// Removes user `style_configure` and `style_map` contributions for a style.
    /// Builtins and current stylesheet rules remain in force.
    pub fn style_reset(&mut self, style_name: &str) {
        self.style_engine.reset_user_style(style_name);
        self.dirty = true;
    }

    /// Removes exactly one user state-map contribution for a style.
    pub fn style_unmap(&mut self, style_name: &str, state: State) {
        self.style_engine.unmap_user_state(style_name, state);
        self.dirty = true;
    }

    /// Parses a CSS-like stylesheet into the style engine, returning the rule count.
    ///
    /// Each successful call **replaces** the previous string-loaded stylesheet;
    /// selectors and properties omitted from the new sheet stop applying. The
    /// watched-file stylesheet, user styles and user state maps are independent
    /// and are retained. A parse error leaves the previous sheet untouched.
    pub fn load_stylesheet(&mut self, css: &str) -> Result<usize, StyleError> {
        let parser = StylesheetParser::new(css);
        let count = parser.parse(&mut self.style_engine)?;
        self.dirty = true;
        Ok(count)
    }

    /// Reads and parses a stylesheet file; I/O errors are reported as `StyleError` at line 0.
    /// Like [`Tk::load_stylesheet`], this replaces the string-loaded layer.
    pub fn load_stylesheet_file(&mut self, path: impl AsRef<Path>) -> Result<usize, StyleError> {
        let path = path.as_ref();
        let content = fs::read_to_string(path).map_err(|e| StyleError {
            line: 0,
            message: format!("cannot read file {}: {e}", path.display()),
        })?;
        self.load_stylesheet(&content)
    }

    /// Reads and atomically replaces only the watched-file stylesheet layer.
    fn load_watched_stylesheet_file(&mut self, path: &Path) -> Result<usize, StyleError> {
        let content = fs::read_to_string(path).map_err(|e| StyleError {
            line: 0,
            message: format!("cannot read file {}: {e}", path.display()),
        })?;
        let count = StylesheetParser::new(&content).parse_watched(&mut self.style_engine)?;
        self.dirty = true;
        Ok(count)
    }

    /// Removes every loaded stylesheet rule and stops watching the hot-reload
    /// file. User `style_configure` and `style_map` contributions are retained.
    pub fn clear_stylesheets(&mut self) {
        self.watched_stylesheet = None;
        self.style_engine.clear_stylesheets();
        self.dirty = true;
    }

    /// Loads a stylesheet and remembers its mtime so [`Tk::poll_stylesheet`] can hot-reload it.
    /// Returns false if the file cannot be stat'ed or its initial load fails.
    /// A failed initial load still establishes the watch with a sentinel mtime,
    /// so the next poll retries even when the file's real mtime is unchanged.
    pub fn watch_stylesheet(&mut self, path: impl AsRef<Path>) -> bool {
        let path = path.as_ref().to_path_buf();
        if let Ok(meta) = fs::metadata(&path) {
            if let Ok(mtime) = meta.modified() {
                let loaded = self.load_watched_stylesheet_file(&path).is_ok();
                let stored_mtime = if loaded { mtime } else { std::time::UNIX_EPOCH };
                self.watched_stylesheet = Some((path, stored_mtime));
                return loaded;
            }
        }
        false
    }

    /// Reloads the watched stylesheet if its mtime advanced. Returns true when reloaded.
    /// Failed reloads keep the old rules and old mtime, so the next poll retries.
    pub fn poll_stylesheet(&mut self) -> bool {
        let (path, mtime) = {
            let Some((path, last_mtime)) = self.watched_stylesheet.as_ref() else {
                return false;
            };
            let Ok(meta) = fs::metadata(path) else {
                return false;
            };
            let Ok(mtime) = meta.modified() else {
                return false;
            };
            if mtime == *last_mtime {
                return false;
            }
            (path.clone(), mtime)
        };
        if self.load_watched_stylesheet_file(&path).is_err() {
            return false;
        }
        if let Some((_, stored)) = self.watched_stylesheet.as_mut() {
            *stored = mtime;
        }
        true
    }

    /// Loads a PNG, either from a file path (UTF-8 string that names a readable file)
    /// or from in-memory PNG bytes. Returns `None` if decoding fails.
    pub fn load_image(&mut self, path_or_png_bytes: impl AsRef<[u8]>) -> Option<ImageId> {
        let bytes = path_or_png_bytes.as_ref();
        let pixmap = if let Ok(s) = std::str::from_utf8(bytes) {
            if let Ok(file_bytes) = fs::read(s) {
                Pixmap::decode_png(&file_bytes).ok()
            } else {
                Pixmap::decode_png(bytes).ok()
            }
        } else {
            Pixmap::decode_png(bytes).ok()
        }?;
        let id = ImageId(self.next_image_id);
        self.next_image_id = self.next_image_id.saturating_add(1);
        self.images.insert(id, pixmap);
        Some(id)
    }

    /// Registers a raw RGBA buffer as an image, premultiplying color channels by alpha.
    pub fn register_image_rgba(&mut self, w: u32, h: u32, rgba: &[u8]) -> Option<ImageId> {
        let pixmap = pixmap_from_rgba(w, h, rgba)?;
        let id = ImageId(self.next_image_id);
        self.next_image_id = self.next_image_id.saturating_add(1);
        self.images.insert(id, pixmap);
        Some(id)
    }

    /// Drops a previously loaded or registered image. Returns `true` if `id` was present.
    pub fn unload_image(&mut self, id: ImageId) -> bool {
        let removed = self.images.remove(&id).is_some();
        if removed {
            self.dirty = true;
        }
        removed
    }

    /// Replaces the RGBA buffer of an existing image, premultiplying color by alpha.
    ///
    /// Returns `false` if `id` is unknown or `rgba` is not `w * h * 4` bytes
    /// (or `w`/`h` is zero). Does not allocate a new [`ImageId`].
    pub fn update_image_rgba(&mut self, id: ImageId, w: u32, h: u32, rgba: &[u8]) -> bool {
        if !self.images.contains_key(&id) {
            return false;
        }
        let Some(pixmap) = pixmap_from_rgba(w, h, rgba) else {
            return false;
        };
        self.images.insert(id, pixmap);
        self.dirty = true;
        true
    }

    /// Current ttk-style state flags (hover/pressed/focused/checked/...) of a widget.
    pub fn widget_state(&self, id: WidgetId) -> State {
        let Some(node) = self.node(id) else {
            return State::empty();
        };
        let mut s = State::empty();
        if node.disabled {
            s |= State::DISABLED;
        }
        if self.hovered == Some(id) {
            s |= State::HOVER;
        }
        if self.pressed == Some(id) {
            s |= State::PRESSED;
        }
        if self.focused == Some(id) {
            s |= State::FOCUSED;
        }
        if node.selected {
            s |= State::SELECTED;
        }
        if node.kind == Kind::Checkbutton || node.kind == Kind::Switch {
            if node.check.and_then(|v| v.get(self)).unwrap_or(false) {
                s |= State::CHECKED;
            }
        } else if node.kind == Kind::Radiobutton {
            if node.radio_var.and_then(|v| v.get(self)) == Some(node.radio_value) {
                s |= State::CHECKED;
            }
        } else if node.kind == Kind::Listbox && node.list_selection.is_some() {
            s |= State::SELECTED;
        }
        s
    }

    /// Background colour currently shown, including an in-flight transition.
    #[doc(hidden)]
    pub fn displayed_bg(&self, id: WidgetId) -> Option<Color> {
        let node = self.node(id)?;
        match node.transition.as_ref() {
            Some(transition) => Some(transition.current_bg()),
            None => self.resolved_style(id).map(|style| style.bg),
        }
    }

    /// Resolves the concrete style for widget `id` by cascading:
    /// "TClass" -> Frame inheritance (text props) -> "Named.TClass" -> widget override -> state map -> legacy Opt.
    pub fn resolved_style(&self, id: WidgetId) -> Option<ResolvedStyle> {
        self.resolved_style_in(id, self.widget_state(id))
    }

    /// Returns the text inherited by `id`'s children, including `id`'s own
    /// named style and override. The parent's stamp is refreshed first so cache
    /// hits remain valid when any ancestor changes.
    fn inherited_text(&self, id: WidgetId) -> crate::style::InheritedText {
        let Some(node) = self.node(id) else {
            return crate::style::InheritedText::default();
        };

        let (mut value, parent_stamp) = if let Some(parent) = node.parent {
            let value = self.inherited_text(parent);
            let stamp = self
                .style_engine
                .inheritance_stamp(parent.index, parent.gen);
            (value, stamp)
        } else {
            (crate::style::InheritedText::default(), None)
        };

        // The parent was validated first, so its stamp is transitively valid:
        // recomputing an ancestor forces every descendant on this path to miss
        // until it has recorded the new direct-parent stamp.
        if let Some(cached) = self.style_engine.cached_inheritance(
            id.index,
            id.gen,
            node.parent.map(|p| (p.index, p.gen)),
            node.named_style.as_deref(),
            node.style_override.as_ref(),
            parent_stamp,
        ) {
            return cached;
        }

        // Closer ancestors overwrite farther ones through `value`. On one node
        // the named style is applied first, so its local override wins.
        if let Some(named) = &node.named_style {
            if let Some(spec) = self.style_engine.lookup(named) {
                if spec.fg.is_some() {
                    value.fg = spec.fg;
                }
                if spec.font_family.is_some() {
                    value.font_family = spec.font_family.clone();
                }
                if spec.font_size.is_some() {
                    value.font_size = spec.font_size;
                }
                if spec.font_weight.is_some() {
                    value.font_weight = spec.font_weight;
                }
                if spec.italic.is_some() {
                    value.italic = spec.italic;
                }
            }
        }
        if let Some(ovr) = &node.style_override {
            if ovr.fg.is_some() {
                value.fg = ovr.fg;
            }
            if ovr.font_family.is_some() {
                value.font_family = ovr.font_family.clone();
            }
            if ovr.font_size.is_some() {
                value.font_size = ovr.font_size;
            }
            if ovr.font_weight.is_some() {
                value.font_weight = ovr.font_weight;
            }
            if ovr.italic.is_some() {
                value.italic = ovr.italic;
            }
        }
        self.style_engine.cache_inheritance(
            id.index,
            id.gen,
            node.parent.map(|p| (p.index, p.gen)),
            node.named_style.as_deref(),
            node.style_override.as_ref(),
            parent_stamp,
            value.clone(),
        );
        value
    }

    /// Resolves the cascade as if the widget were in `state`.
    pub(crate) fn resolved_style_in(&self, id: WidgetId, state: State) -> Option<ResolvedStyle> {
        let node = self.node(id)?;
        let kind = node.kind;
        let class_name = kind_class_name(kind);
        let mut res = ResolvedStyle::default();

        // 1. Theme default for class
        if let Some(spec) = self.style_engine.lookup(class_name) {
            spec.merge_into(&mut res);
        }

        // 2. Inherited text props from ancestor Frames (after class defaults,
        // so a plain Label takes the frame's fg/font; before named styles,
        // so Heading/Accent are not clobbered).
        let inherited = node
            .parent
            .map(|parent| self.inherited_text(parent))
            .unwrap_or_default();
        if let Some(c) = inherited.fg {
            res.fg = c;
        }
        if let Some(ff) = inherited.font_family {
            res.font_family = ff;
        }
        if let Some(fs) = inherited.font_size {
            res.font_size = fs;
        }
        if let Some(fw) = inherited.font_weight {
            res.font_weight = fw;
        }
        if let Some(it) = inherited.italic {
            res.italic = it;
        }

        // 3. Named style if specified on node
        if let Some(named) = &node.named_style {
            if named != class_name {
                if let Some(spec) = self.style_engine.lookup(named) {
                    spec.merge_into(&mut res);
                }
            }
        }

        // 4. Per-widget override
        if let Some(ovr) = &node.style_override {
            ovr.merge_into(&mut res);
        }

        if node.monospace {
            res.font_family = Some("monospace".into());
        }

        // 5. State maps for the requested states
        let style_key = node.named_style.as_deref().unwrap_or(class_name);
        let merge_state = |res: &mut ResolvedStyle, state: State| {
            // Class state properties remain visible beneath a sparse named map.
            if style_key != class_name {
                if let Some(spec) = self.style_engine.lookup_state(class_name, state) {
                    spec.merge_into(res);
                }
            }
            if let Some(spec) = self.style_engine.lookup_state(style_key, state) {
                spec.merge_into(res);
            }
        };
        for check_state in [
            State::HOVER,
            State::FOCUSED,
            State::PRESSED,
            State::CHECKED,
            State::SELECTED,
            State::DISABLED,
        ] {
            if state.contains(check_state) {
                merge_state(&mut res, check_state);
            }
        }
        // Combined maps are more specific than every active single-bit map.
        let mut combined: Vec<State> = (0u8..=0b0011_1111)
            .map(State::from_bits_truncate)
            .filter(|candidate| candidate.bits().count_ones() > 1 && state.contains(*candidate))
            .collect();
        combined.sort_by_key(|candidate| (candidate.bits().count_ones(), candidate.bits()));
        for candidate in combined {
            merge_state(&mut res, candidate);
        }

        // 6. Legacy Opt::Bg/Fg/FontSize wins if explicitly set
        if node.style.bg_overridden {
            res.bg = node.style.bg;
        }
        if node.style.fg_overridden {
            res.fg = node.style.fg;
        }
        if node.style.font_size != 14.0 {
            res.font_size = node.style.font_size;
        }

        Some(res)
    }

    /// Advances simulated animation time by `ms` milliseconds for transitions.
    pub fn sim_advance_time(&mut self, ms: u32) {
        if self.hovered.is_some() {
            self.hover_timer_ms = self.hover_timer_ms.saturating_add(ms);
            if self.hover_timer_ms >= 500 && !self.tooltip_visible {
                let has_tip = self
                    .hovered
                    .and_then(|id| self.node(id))
                    .and_then(|n| n.tooltip.as_ref())
                    .is_some();
                if has_tip {
                    self.tooltip_visible = true;
                    self.dirty = true;
                }
            }
        }

        // Single pass: advance transitions/indeterminate bars and collect the
        // widgets needing invalidation plus the input-widget animations.
        let mut transitioning: Vec<WidgetId> = Vec::new();
        let mut anim_ids: Vec<(WidgetId, Kind)> = Vec::new();
        for (index, slot) in self.nodes.iter_mut().enumerate() {
            if let Some(node) = &mut slot.node {
                let wid = WidgetId {
                    index: index as u32,
                    gen: slot.gen,
                };
                let mut invalidate = false;
                if let Some(trans) = &mut node.transition {
                    let done = trans.advance(ms);
                    if done {
                        node.transition = None;
                    }
                    invalidate = true;
                }
                if node.kind == Kind::ProgressBar && node.progress_indeterminate && node.visible {
                    node.progress_phase = (node.progress_phase + (ms as f32) / 1000.0) % 1.0;
                    invalidate = true;
                }
                if invalidate {
                    transitioning.push(wid);
                }
                if node.visible
                    && matches!(
                        node.kind,
                        Kind::ProgressRing | Kind::Switch | Kind::ProgressBar
                    )
                {
                    anim_ids.push((wid, node.kind));
                }
            }
        }

        if self.toasts.advance(ms) {
            self.dirty = true;
        }
        for id in transitioning {
            self.invalidate_widget(id);
        }

        // Milestone 0.10 input-widget animations (ring spinner, switch knob,
        // smooth progress easing). Collected first so we can call &mut self
        // helpers without holding a borrow of `self.nodes`.

        for (id, kind) in anim_ids {
            match kind {
                Kind::ProgressRing => {
                    self.ring_advance(id, ms);
                }
                Kind::Switch => {
                    self.switch_advance(id, ms);
                }
                Kind::ProgressBar => {
                    self.progress_advance(id, ms);
                }
                _ => {}
            }
        }
    }

    /// True while any style transition, indeterminate progress bar, ring
    /// spinner, switch knob, smooth progress easing or toast needs frames.
    pub fn is_animating(&self) -> bool {
        let base = self.toasts.is_animating()
            || self.nodes.iter().filter_map(|s| s.node.as_ref()).any(|n| {
                n.transition.is_some()
                    || (n.kind == Kind::ProgressBar && n.progress_indeterminate && n.visible)
            });
        if base {
            return true;
        }
        for (index, slot) in self.nodes.iter().enumerate() {
            let Some(node) = &slot.node else { continue };
            if !node.visible {
                continue;
            }
            let id = WidgetId {
                index: index as u32,
                gen: slot.gen,
            };
            match node.kind {
                Kind::ProgressRing if self.ring_is_animating(id) => return true,
                Kind::Switch if self.switch_is_animating(id) => return true,
                Kind::ProgressBar if self.progress_is_animating(id) => return true,
                _ => {}
            }
        }
        false
    }

    /// Starts a style transition when a widget's state changes, animating from the currently displayed colors.
    /// No transition is created when all displayed animated colours already
    /// equal the new target; any stale in-flight transition is dropped instead.
    pub(crate) fn check_state_transition(&mut self, id: WidgetId, old_state: State) {
        let new_state = self.widget_state(id);
        if old_state == new_state {
            return;
        }
        let Some(resolved) = self.resolved_style_in(id, new_state) else {
            return;
        };
        if resolved.transition_ms > 0 {
            // Only resolve the old state's cascade when a transition actually starts.
            let Some(previous) = self.resolved_style_in(id, old_state) else {
                return;
            };
            if let Some(node) = self.node_mut(id) {
                // Start from what is on screen: an in-flight transition, else the old state's style.
                let from_bg = node
                    .transition
                    .as_ref()
                    .map(|t| t.current_bg())
                    .unwrap_or(previous.bg);
                let from_fg = node
                    .transition
                    .as_ref()
                    .map(|t| t.current_fg())
                    .unwrap_or(previous.fg);
                let from_border = node
                    .transition
                    .as_ref()
                    .map(|t| t.current_border())
                    .unwrap_or(previous.border_color);
                if from_bg == resolved.bg
                    && from_fg == resolved.fg
                    && from_border == resolved.border_color
                {
                    node.transition = None;
                    return;
                }
                node.transition = Some(TransitionState::new(
                    from_bg,
                    resolved.bg,
                    from_fg,
                    resolved.fg,
                    from_border,
                    resolved.border_color,
                    resolved.transition_ms,
                ));
            }
        } else if let Some(node) = self.node_mut(id) {
            // Instant style change: drop any stale in-flight transition toward the old state.
            node.transition = None;
        }
    }
}
