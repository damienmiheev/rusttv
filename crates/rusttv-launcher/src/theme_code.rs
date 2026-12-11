//! Runtime-code theme engine (`PANEL_STUDIO.md` § 5.9).
//!
//! Compiles and runs `runtime: code` theme packages (`code/home.slint` inside
//! an installed `<sha256>.zip`) using `slint-interpreter`, behind the
//! `"Allow packages with code"` setting.
//!
//! Security invariants enforced here:
//! - Static allowlist on every `code/*.slint` file before compilation:
//!   only imports `@rusttv/theme.slint` (or `@rusttv/skin.slint`) and sibling
//!   files inside `code/`; rejects `Window`, `PopupWindow`, `Dialog`,
//!   `TextInput`, `TextEdit`, and external/parent `@image-url(...)` paths.
//! - Launcher-owned wrapper `Window` shell (`__rusttv_shell.slint`): keys
//!   reach the launcher's `FocusScope` first (so Back, Settings, and the 5 s
//!   safe-look hold always work), and a subtle `"Custom Home"` mark is drawn
//!   above the theme.
//! - Locked surfaces (Settings, Review, Folders, SafeLook) always switch back
//!   to `HomeWindow`'s compiled tree via [`crate::ui::one_window::Trees`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;

use rusttv_panels::{Capabilities, Contents, Runtime, Version, read_package};
use slint::{ComponentHandle as _, Image, ModelRc, SharedString, VecModel};
use slint_interpreter::{
    Compiler, ComponentInstance, DiagnosticLevel, Struct as InterpStruct, Value as InterpValue,
};

use crate::ui::HomeWindow;
use crate::ui::one_window::Trees;

/// Maximum combined bytes of all `code/*.slint` files in a theme package.
const MAX_TOTAL_CODE_BYTES: usize = 512 * 1024;

/// Maximum `{` brace nesting depth allowed in any `.slint` file.
const MAX_BRACE_DEPTH: usize = 24;

/// Virtual `@rusttv/theme.slint` host API module (`PANEL_STUDIO.md` § 5.9).
pub const THEME_API_SLINT: &str = r#"
export struct ThemeTile {
    id: string,
    label: string,
    image: image,
    mono-image: image,
    kind: int,
    running: bool,
}

export global RustTV {
    in-out property <[ThemeTile]> tiles;
    in-out property <int> focused-index: 0;
    in-out property <string> clock-text: "";
    in-out property <string> hero-title: "";
    in-out property <image> hero-image;
    in-out property <int> mode: 0;
    in-out property <bool> rtl: false;
    in-out property <bool> reduced-effects: false;
    in-out property <string> toast: "";
    in-out property <bool> single-row: false;
    in-out property <bool> moving: false;
    in-out property <bool> top-bar-focused: false;
    in-out property <int> top-bar-index: 0;
    in-out property <int> top-bar-count: 0;
    in-out property <int> view-mode: 0;
    in-out property <bool> menu-open: false;
    in-out property <string> menu-title: "";
    in-out property <[string]> menu-items;
    in-out property <int> menu-selected: 0;

    callback key(string, bool, bool) -> bool;
    callback tile-clicked(int, bool);
    callback tile-hovered(int);
    callback scrolled(length);
    callback menu-clicked(int);
}
"#;

/// Launcher-owned wrapper shell that hosts the theme's `ThemeHome` component.
/// Keys hit the launcher `FocusScope` first; a subtle `"Custom Home"` mark
/// stays visible in the top-left corner above the theme.
const HOST_SHELL_SLINT: &str = r#"
import { RustTV } from "@rusttv/theme.slint";
import { ThemeHome } from "code/home.slint";

export { RustTV }

export component ThemeHostWindow inherits Window {
    title: "RustTV";
    background: #0E1014;
    forward-focus: host-keys;

    host-keys := FocusScope {
        key-pressed(event) => {
            RustTV.key(event.text, true, event.repeat) ? accept : reject
        }
        key-released(event) => {
            RustTV.key(event.text, false, false) ? accept : reject
        }
    }

    ThemeHome {
        width: 100%;
        height: 100%;
    }

    // Launcher-owned "custom Home" mark (PANEL_STUDIO.md § 5.9).
    Rectangle {
        x: 14px;
        y: parent.height - 32px;
        width: mark.preferred-width + 14px;
        height: 22px;
        border-radius: 6px;
        background: #00000044;
        mark := Text {
            x: 8px;
            y: 0;
            height: parent.height;
            text: "Custom Home";
            color: #FFFFFF99;
            font-size: 12px;
            vertical-alignment: center;
        }
    }
}
"#;

/// Forbidden element types that a `runtime: code` theme may never instantiate.
const FORBIDDEN_ELEMENTS: &[&str] = &["Window", "PopupWindow", "Dialog", "TextInput", "TextEdit"];

/// Validates all `code/*.slint` sources in a `runtime: code` theme package
/// against the static allowlist (`PANEL_STUDIO.md` § 5.9).
fn code_map_from_contents(contents: &Contents) -> BTreeMap<String, String> {
    contents
        .code
        .iter()
        .map(|src| (format!("{}.slint", src.name.as_str()), src.text.clone()))
        .collect()
}

pub(crate) fn validate_package(contents: &Contents) -> Result<(), &'static str> {
    if contents.package.meta.runtime != Runtime::Code {
        return Ok(());
    }
    let code_map = code_map_from_contents(contents);
    if !code_map.contains_key("home.slint") {
        return Err("MISSING_FILE");
    }
    let mut total_bytes = 0usize;
    for (name, source) in &code_map {
        total_bytes = total_bytes.saturating_add(source.len());
        if total_bytes > MAX_TOTAL_CODE_BYTES {
            return Err("BAD_SOURCE");
        }
        validate_slint_source(name, source, &code_map)?;
    }
    Ok(())
}

/// Checks one `.slint` file: imports, forbidden elements, `@image-url`, and
/// brace nesting depth. Strips `//` and `/* ... */` comments before scanning.
fn validate_slint_source(
    _name: &str,
    source: &str,
    available_code: &BTreeMap<String, String>,
) -> Result<(), &'static str> {
    let cleaned = strip_comments(source);

    // 1. Check brace nesting depth.
    let mut depth = 0usize;
    let mut in_str = false;
    let mut escape = false;
    for ch in cleaned.chars() {
        if in_str {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => {
                depth += 1;
                if depth > MAX_BRACE_DEPTH {
                    return Err("BAD_SOURCE");
                }
            }
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }

    // 2. Check imports: only @rusttv/theme.slint, @rusttv/skin.slint, or sibling code/*.slint.
    for line in cleaned.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("import ")
            && let Some(from_idx) = trimmed.find("from")
        {
            let rest = &trimmed[from_idx + 4..];
            let Some(start) = rest.find('"') else {
                return Err("BAD_SOURCE");
            };
            let rest = &rest[start + 1..];
            let Some(end) = rest.find('"') else {
                return Err("BAD_SOURCE");
            };
            let target = &rest[..end];
            if target == "@rusttv/theme.slint" || target == "@rusttv/skin.slint" {
                continue;
            }
            let rel = target.strip_prefix("./").unwrap_or(target);
            if rel.contains("..")
                || rel.starts_with('/')
                || rel.contains('\\')
                || !available_code.contains_key(rel)
            {
                return Err("BAD_SOURCE");
            }
        }
    }

    // 3. Reject forbidden element types (Window, PopupWindow, Dialog, TextInput, TextEdit).
    for forbidden in FORBIDDEN_ELEMENTS {
        if contains_element_token(&cleaned, forbidden) {
            return Err("BAD_SOURCE");
        }
    }

    // 4. Reject @image-url(...) pointing outside assets/ or using network/file schemes.
    let mut search = cleaned.as_str();
    while let Some(idx) = search.find("@image-url") {
        let after = &search[idx + 10..];
        let Some(q1) = after.find('"') else {
            return Err("BAD_SOURCE");
        };
        let rest = &after[q1 + 1..];
        let Some(q2) = rest.find('"') else {
            return Err("BAD_SOURCE");
        };
        let url = &rest[..q2];
        if url.contains("..")
            || url.starts_with('/')
            || url.contains("://")
            || !url.starts_with("assets/")
        {
            return Err("BAD_SOURCE");
        }
        search = &rest[q2 + 1..];
    }

    Ok(())
}

/// Removes `// ...` and `/* ... */` comments (preserving strings) so checks
/// don't trip on comments and can't be bypassed by comments.
fn strip_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    let mut escape = false;
    while i < bytes.len() {
        let b = bytes[i];
        if in_str {
            out.push(b as char);
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            in_str = true;
            out.push('"');
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
        } else {
            out.push(b as char);
            i += 1;
        }
    }
    out
}

/// Returns true if `ident` appears as a standalone identifier followed by
/// whitespace/`{` (an instantiation or `inherits <ident>`).
fn contains_element_token(src: &str, ident: &str) -> bool {
    let mut rest = src;
    while let Some(idx) = rest.find(ident) {
        let before = rest[..idx].chars().next_back();
        let after = rest[idx + ident.len()..].chars().next();
        let start_ok = before.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
        let end_ok = after.is_none_or(|c| !c.is_alphanumeric() && c != '_' && c != '-');
        if start_ok && end_ok {
            let tail = rest[idx + ident.len()..].trim_start();
            let head = rest[..idx].trim_end();
            if tail.starts_with('{') || head.ends_with("inherits") {
                return true;
            }
        }
        rest = &rest[idx + ident.len()..];
    }
    false
}

/// One tile pushed to a `runtime: code` theme's `RustTV.tiles` model.
#[derive(Clone)]
pub(crate) struct CodeTile {
    pub id: String,
    pub label: String,
    pub image: Image,
    pub kind: i32,
    pub running: bool,
}

/// Host callbacks wired from the theme's `RustTV` global to `Controller`.
pub(crate) struct ThemeCallbacks {
    pub on_key: Box<dyn Fn(SharedString, bool, bool) -> bool>,
    pub on_click: Box<dyn Fn(i32, bool)>,
    pub on_hover: Box<dyn Fn(i32)>,
    pub on_scroll: Box<dyn Fn(f32)>,
}

/// Live Home state pushed into the theme's `RustTV` global.
pub(crate) struct ThemeState<'a> {
    pub focused_index: i32,
    pub clock: &'a str,
    pub hero_title: &'a str,
    pub hero_image: Image,
    pub mode: i32,
    pub moving: bool,
    pub menu_open: bool,
    pub menu_title: &'a str,
    pub menu_selected: i32,
    pub rtl: bool,
    pub reduced_effects: bool,
}

/// A compiled and instantiated `runtime: code` theme sharing `HomeWindow`.
pub(crate) struct CodeTheme {
    pub id: String,
    instance: ComponentInstance,
    tiles_model: Rc<VecModel<InterpValue>>,
    menu_model: Rc<VecModel<InterpValue>>,
    trees: Trees,
    _asset_dir: Option<PathBuf>,
}

impl CodeTheme {
    /// Compiles `code/home.slint` from an installed theme `.zip` and creates
    /// its component on `window`'s existing surface.
    pub(crate) fn load_from_zip(
        id: String,
        zip_bytes: &[u8],
        cache_root: &std::path::Path,
        window: &HomeWindow,
        home_tree: slint::private_unstable_api::re_exports::ItemTreeRc,
        callbacks: ThemeCallbacks,
    ) -> Result<Self, String> {
        let ThemeCallbacks {
            on_key,
            on_click,
            on_hover,
            on_scroll,
        } = callbacks;
        let launcher = Version::parse(env!("CARGO_PKG_VERSION")).map_err(|e| e.to_string())?;
        let caps = Capabilities::new(launcher, Vec::<String>::new());
        let contents = read_package(zip_bytes, &caps).map_err(|e| format!("{:?}", e.code))?;
        if contents.package.meta.runtime != Runtime::Code {
            return Err("not a runtime: code theme".to_owned());
        }
        validate_package(&contents).map_err(|code| format!("validation failed: {code}"))?;

        let asset_dir = extract_assets(cache_root, &id, &contents);
        let shell_path = asset_dir
            .as_ref()
            .map(|d| d.join("__rusttv_shell.slint"))
            .unwrap_or_else(|| PathBuf::from("__rusttv_shell.slint"));
        let code_files = Rc::new(code_map_from_contents(&contents));
        let mut compiler = Compiler::default();
        let mut libs = std::collections::HashMap::new();
        libs.insert("rusttv".to_owned(), PathBuf::from("__rusttv_lib"));
        compiler.set_library_paths(libs);
        compiler.set_file_loader(move |path| {
            let key = path.to_string_lossy().replace('\\', "/");
            if key == "__rusttv_lib/theme.slint"
                || key == "__rusttv_lib/skin.slint"
                || key.ends_with("/__rusttv_lib/theme.slint")
                || key.ends_with("/__rusttv_lib/skin.slint")
            {
                return Box::pin(async { Some(Ok(THEME_API_SLINT.to_owned())) });
            }
            let rel = key
                .strip_prefix("code/")
                .or_else(|| key.rsplit_once("/code/").map(|(_, r)| r))
                .unwrap_or(&key);
            let found = code_files.get(rel).cloned();
            Box::pin(async move { found.map(Ok) })
        });

        let result =
            block_on_ready(compiler.build_from_source(HOST_SHELL_SLINT.to_owned(), shell_path));
        let errors: Vec<String> = result
            .diagnostics()
            .filter(|d| d.level() == DiagnosticLevel::Error)
            .map(|d| d.to_string())
            .collect();
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        let Some(definition) = result.component("ThemeHostWindow") else {
            return Err("ThemeHostWindow component missing".to_owned());
        };

        let inner = slint::private_unstable_api::re_exports::WindowInner::from_pub(window.window());
        let instance = definition
            .create_with_existing_window(window.window())
            .map_err(|e| format!("create_with_existing_window failed: {e}"))?;
        let theme_tree = inner.component();
        // Restore HomeWindow's tree until the controller explicitly shows the theme.
        inner.set_component(&home_tree);

        let _ = instance.set_global_callback("RustTV", "key", move |args| {
            let text = match args.first() {
                Some(InterpValue::String(s)) => s.clone(),
                _ => SharedString::default(),
            };
            let pressed = matches!(args.get(1), Some(InterpValue::Bool(true)));
            let repeat = matches!(args.get(2), Some(InterpValue::Bool(true)));
            InterpValue::Bool(on_key(text, pressed, repeat))
        });
        let _ = instance.set_global_callback("RustTV", "tile-clicked", move |args| {
            let idx = match args.first() {
                Some(InterpValue::Number(n)) => *n as i32,
                _ => return InterpValue::Void,
            };
            let menu = matches!(args.get(1), Some(InterpValue::Bool(true)));
            on_click(idx, menu);
            InterpValue::Void
        });
        let _ = instance.set_global_callback("RustTV", "tile-hovered", move |args| {
            if let Some(InterpValue::Number(n)) = args.first() {
                on_hover(*n as i32);
            }
            InterpValue::Void
        });
        let _ = instance.set_global_callback("RustTV", "scrolled", move |args| {
            if let Some(InterpValue::Number(n)) = args.first() {
                on_scroll(*n as f32);
            }
            InterpValue::Void
        });

        let tiles_model = Rc::new(VecModel::<InterpValue>::default());
        let _ = instance.set_global_property(
            "RustTV",
            "tiles",
            InterpValue::Model(ModelRc::from(tiles_model.clone())),
        );
        let menu_model = Rc::new(VecModel::<InterpValue>::default());
        let _ = instance.set_global_property(
            "RustTV",
            "menu-items",
            InterpValue::Model(ModelRc::from(menu_model.clone())),
        );

        Ok(Self {
            id,
            instance,
            tiles_model,
            menu_model,
            trees: Trees::new(home_tree, theme_tree),
            _asset_dir: asset_dir,
        })
    }

    pub(crate) fn show_theme(&self, window: &HomeWindow) {
        self.trees.show_theme(window);
    }

    pub(crate) fn show_home(&self, window: &HomeWindow) {
        self.trees.show_home(window);
    }

    pub(crate) fn is_single_row(&self) -> bool {
        matches!(
            self.instance.get_global_property("RustTV", "single-row"),
            Ok(InterpValue::Bool(true))
        )
    }

    pub(crate) fn top_bar_count(&self) -> i32 {
        match self.instance.get_global_property("RustTV", "top-bar-count") {
            Ok(InterpValue::Number(n)) => n as i32,
            _ => 0,
        }
    }

    pub(crate) fn top_bar_focused(&self) -> bool {
        matches!(
            self.instance
                .get_global_property("RustTV", "top-bar-focused"),
            Ok(InterpValue::Bool(true))
        )
    }

    pub(crate) fn set_top_bar_focused(&self, focused: bool) {
        let _ = self.instance.set_global_property(
            "RustTV",
            "top-bar-focused",
            InterpValue::Bool(focused),
        );
    }

    pub(crate) fn top_bar_index(&self) -> i32 {
        match self.instance.get_global_property("RustTV", "top-bar-index") {
            Ok(InterpValue::Number(n)) => n as i32,
            _ => 0,
        }
    }

    pub(crate) fn set_top_bar_index(&self, idx: i32) {
        let _ = self.instance.set_global_property(
            "RustTV",
            "top-bar-index",
            InterpValue::Number(f64::from(idx)),
        );
    }

    pub(crate) fn view_mode(&self) -> i32 {
        match self.instance.get_global_property("RustTV", "view-mode") {
            Ok(InterpValue::Number(n)) => n as i32,
            _ => 0,
        }
    }

    pub(crate) fn set_view_mode(&self, mode: i32) {
        let _ = self.instance.set_global_property(
            "RustTV",
            "view-mode",
            InterpValue::Number(f64::from(mode)),
        );
    }

    pub(crate) fn sync_menu_items(&self, items: &[SharedString]) {
        let vals: Vec<InterpValue> = items
            .iter()
            .map(|s| InterpValue::String(s.clone()))
            .collect();
        self.menu_model.set_vec(vals);
    }

    fn tile_value(t: &CodeTile) -> InterpValue {
        let mono = extract_glyph_image(&t.image, 0.0, (0xF4, 0xF4, 0xF1));
        let mut st = InterpStruct::default();
        st.set_field("id".into(), InterpValue::String(t.id.as_str().into()));
        st.set_field("label".into(), InterpValue::String(t.label.as_str().into()));
        st.set_field("image".into(), InterpValue::Image(t.image.clone()));
        st.set_field("mono-image".into(), InterpValue::Image(mono));
        st.set_field("kind".into(), InterpValue::Number(f64::from(t.kind)));
        st.set_field("running".into(), InterpValue::Bool(t.running));
        InterpValue::Struct(st)
    }

    pub(crate) fn sync_tiles(&self, tiles: &[CodeTile]) {
        let items: Vec<InterpValue> = tiles.iter().map(Self::tile_value).collect();
        self.tiles_model.set_vec(items);
    }

    pub(crate) fn update_tile(&self, index: usize, tile: &CodeTile) {
        use slint::Model;
        if index < self.tiles_model.row_count() {
            self.tiles_model.set_row_data(index, Self::tile_value(tile));
        }
    }

    pub(crate) fn sync_clock(&self, clock: &str) {
        let _ = self.instance.set_global_property(
            "RustTV",
            "clock-text",
            InterpValue::String(clock.into()),
        );
    }

    pub(crate) fn sync_state(&self, state: ThemeState<'_>) {
        let ThemeState {
            focused_index,
            clock,
            hero_title,
            hero_image,
            mode,
            moving,
            menu_open,
            menu_title,
            menu_selected,
            rtl,
            reduced_effects,
        } = state;
        let _ = self
            .instance
            .set_global_property("RustTV", "moving", InterpValue::Bool(moving));
        let _ =
            self.instance
                .set_global_property("RustTV", "menu-open", InterpValue::Bool(menu_open));
        let _ = self.instance.set_global_property(
            "RustTV",
            "menu-title",
            InterpValue::String(menu_title.into()),
        );
        let _ = self.instance.set_global_property(
            "RustTV",
            "menu-selected",
            InterpValue::Number(f64::from(menu_selected)),
        );
        let _ = self.instance.set_global_property(
            "RustTV",
            "focused-index",
            InterpValue::Number(f64::from(focused_index)),
        );
        let _ = self.instance.set_global_property(
            "RustTV",
            "clock-text",
            InterpValue::String(clock.into()),
        );
        let _ = self.instance.set_global_property(
            "RustTV",
            "hero-title",
            InterpValue::String(hero_title.into()),
        );
        let _ = self.instance.set_global_property(
            "RustTV",
            "hero-image",
            InterpValue::Image(hero_image),
        );
        let _ = self.instance.set_global_property(
            "RustTV",
            "mode",
            InterpValue::Number(f64::from(mode)),
        );
        let _ = self
            .instance
            .set_global_property("RustTV", "rtl", InterpValue::Bool(rtl));
        let _ = self.instance.set_global_property(
            "RustTV",
            "reduced-effects",
            InterpValue::Bool(reduced_effects),
        );
    }
}

/// Extracts a crisp warm-white monochrome glyph from an app icon/banner.
/// Samples up to 4 perimeter color clusters so both solid and gradient banner
/// backgrounds are stripped cleanly while preserving the inner foreground glyph.
fn extract_glyph_image(src: &Image, badge_backing_alpha: f32, fg: (u8, u8, u8)) -> Image {
    use slint::{Rgba8Pixel, SharedPixelBuffer};
    use std::collections::HashMap;

    let Some(rgba) = src.to_rgba8() else {
        return src.clone();
    };
    let (w, h) = (rgba.width() as usize, rgba.height() as usize);
    if w == 0 || h == 0 {
        return src.clone();
    }
    let pixels = rgba.as_slice();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0usize, 0usize);
    let mut visible_count = 0usize;
    for y in 0..h {
        for x in 0..w {
            if pixels[y * w + x].a >= 32 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                visible_count += 1;
            }
        }
    }
    if visible_count == 0 {
        return src.clone();
    }
    let bw = (max_x - min_x + 1).max(1);
    let bh = (max_y - min_y + 1).max(1);
    let ring_x = (bw / 8).max(2);
    let ring_y = (bh / 8).max(2);
    type ColorBucket = (u64, u64, u64, u64);
    let mut buckets: HashMap<(u8, u8, u8), ColorBucket> = HashMap::new();
    let mut ring_opaque = 0usize;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let on_ring = x < min_x + ring_x
                || x + ring_x > max_x
                || y < min_y + ring_y
                || y + ring_y > max_y;
            if !on_ring {
                continue;
            }
            let p = pixels[y * w + x];
            if p.a < 180 {
                continue;
            }
            ring_opaque += 1;
            let key = (p.r >> 4, p.g >> 4, p.b >> 4);
            let entry = buckets.entry(key).or_insert((0, 0, 0, 0));
            entry.0 += 1;
            entry.1 += u64::from(p.r);
            entry.2 += u64::from(p.g);
            entry.3 += u64::from(p.b);
        }
    }
    let mut sorted: Vec<ColorBucket> = buckets.into_values().filter(|v| v.0 > 0).collect();
    sorted.sort_by_key(|b| std::cmp::Reverse(b.0));
    // Keep up to 4 perimeter clusters that each represent >= 6% of the perimeter ring.
    let min_cluster = (ring_opaque as u64 / 16).max(4);
    let bg_palette: Vec<(i32, i32, i32)> = sorted
        .into_iter()
        .take(4)
        .filter(|(n, _, _, _)| *n >= min_cluster)
        .map(|(n, r, g, b)| ((r / n) as i32, (g / n) as i32, (b / n) as i32))
        .collect();

    let min_bg_dist = |p: Rgba8Pixel| -> f32 {
        bg_palette
            .iter()
            .map(|&(br, bg_g, bb)| {
                let dr = i32::from(p.r) - br;
                let dg = i32::from(p.g) - bg_g;
                let db = i32::from(p.b) - bb;
                ((dr * dr + dg * dg + db * db) as f32).sqrt()
            })
            .fold(f32::MAX, f32::min)
    };

    let mut is_badge = false;
    if !bg_palette.is_empty() {
        let mut near_bg = 0usize;
        let mut far_fg = 0usize;
        for &p in pixels {
            if p.a < 128 {
                continue;
            }
            let dist = min_bg_dist(p);
            if dist < 52.0 {
                near_bg += 1;
            } else if dist > 72.0 {
                far_fg += 1;
            }
        }
        is_badge = near_bg * 4 >= visible_count && far_fg * 30 >= visible_count;
    }

    let mut out = SharedPixelBuffer::<Rgba8Pixel>::new(w as u32, h as u32);
    let dst = out.make_mut_slice();
    if is_badge {
        let backing_alpha = badge_backing_alpha.clamp(0.0, 1.0);
        for (&s, d) in pixels.iter().zip(dst.iter_mut()) {
            if s.a == 0 {
                *d = Rgba8Pixel {
                    r: fg.0,
                    g: fg.1,
                    b: fg.2,
                    a: 0,
                };
                continue;
            }
            let dist = min_bg_dist(s);
            let fg_t = ((dist - 38.0) / 52.0).clamp(0.0, 1.0);
            let weight = backing_alpha + (1.0 - backing_alpha) * fg_t;
            let a = (f32::from(s.a) * weight).round().clamp(0.0, 255.0) as u8;
            *d = Rgba8Pixel {
                r: fg.0,
                g: fg.1,
                b: fg.2,
                a,
            };
        }
    } else {
        for (&s, d) in pixels.iter().zip(dst.iter_mut()) {
            *d = Rgba8Pixel {
                r: fg.0,
                g: fg.1,
                b: fg.2,
                a: s.a,
            };
        }
    }
    Image::from_rgba8(out)
}

fn extract_assets(cache_root: &std::path::Path, id: &str, contents: &Contents) -> Option<PathBuf> {
    if contents.assets.is_empty() {
        return None;
    }
    let safe_id: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let dir = cache_root.join(safe_id);
    let assets_dir = dir.join("code").join("assets");
    std::fs::create_dir_all(&assets_dir).ok()?;
    for asset in &contents.assets {
        let rusttv_panels::AssetVariant::Base = asset.variant else {
            continue;
        };
        let out_path = assets_dir.join(format!("{}.png", asset.name.as_str()));
        let _ = std::fs::write(&out_path, &asset.png);
    }
    Some(dir)
}

fn block_on_ready<F: std::future::Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let waker = std::task::Waker::noop();
    let mut cx = std::task::Context::from_waker(waker);
    loop {
        if let std::task::Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_map(home: &str) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        map.insert("home.slint".to_owned(), home.to_owned());
        map
    }

    #[test]
    fn valid_theme_home_passes_allowlist() {
        let src = r#"
            import { RustTV } from "@rusttv/theme.slint";
            export component ThemeHome inherits Rectangle {
                background: #10141c;
                Text { text: RustTV.clock-text; }
            }
        "#;
        assert!(validate_slint_source("home.slint", src, &code_map(src)).is_ok());
    }

    #[test]
    fn hostile_popup_window_and_text_input_are_rejected() {
        let popup = r#"
            import { RustTV } from "@rusttv/theme.slint";
            export component ThemeHome inherits Rectangle {
                PopupWindow { Rectangle {} }
            }
        "#;
        assert_eq!(
            validate_slint_source("home.slint", popup, &code_map(popup)),
            Err("BAD_SOURCE")
        );

        let fake_window = r#"
            export component ThemeHome inherits Window {}
        "#;
        assert_eq!(
            validate_slint_source("home.slint", fake_window, &code_map(fake_window)),
            Err("BAD_SOURCE")
        );

        let input = r#"
            export component ThemeHome inherits Rectangle {
                TextInput { text: ""; }
            }
        "#;
        assert_eq!(
            validate_slint_source("home.slint", input, &code_map(input)),
            Err("BAD_SOURCE")
        );
    }

    #[test]
    fn forbidden_imports_and_external_image_urls_are_rejected() {
        let std_import = r#"
            import { Button } from "std-widgets.slint";
            export component ThemeHome inherits Rectangle {}
        "#;
        assert_eq!(
            validate_slint_source("home.slint", std_import, &code_map(std_import)),
            Err("BAD_SOURCE")
        );

        let escape_img = r#"
            export component ThemeHome inherits Rectangle {
                Image { source: @image-url("../secret.png"); }
            }
        "#;
        assert_eq!(
            validate_slint_source("home.slint", escape_img, &code_map(escape_img)),
            Err("BAD_SOURCE")
        );

        let net_img = r#"
            export component ThemeHome inherits Rectangle {
                Image { source: @image-url("https://evil.example/a.png"); }
            }
        "#;
        assert_eq!(
            validate_slint_source("home.slint", net_img, &code_map(net_img)),
            Err("BAD_SOURCE")
        );
    }

    #[test]
    fn shared_rusttv_global_reaches_theme_home() {
        i_slint_backend_testing::init_no_event_loop();
        let mut code_files = BTreeMap::new();
        code_files.insert(
            "home.slint".to_owned(),
            r#"import { RustTV, ThemeTile } from "@rusttv/theme.slint";
export component ThemeHome inherits Rectangle {
    out property <string> seen-clock: RustTV.clock-text;
    out property <int> seen-tiles: RustTV.tiles.length;
    Text { text: RustTV.clock-text; }
}
"#
            .to_owned(),
        );
        let code_files = Rc::new(code_files);
        let mut compiler = Compiler::default();
        let mut libs = std::collections::HashMap::new();
        libs.insert("rusttv".to_owned(), PathBuf::from("__rusttv_lib"));
        compiler.set_library_paths(libs);
        compiler.set_file_loader(move |path| {
            let key = path.to_string_lossy().replace('\\', "/");
            if key == "__rusttv_lib/theme.slint"
                || key == "__rusttv_lib/skin.slint"
                || key.ends_with("/__rusttv_lib/theme.slint")
                || key.ends_with("/__rusttv_lib/skin.slint")
            {
                return Box::pin(async { Some(Ok(THEME_API_SLINT.to_owned())) });
            }
            let rel = key
                .strip_prefix("code/")
                .or_else(|| key.rsplit_once("/code/").map(|(_, r)| r))
                .unwrap_or(&key);
            let found = code_files.get(rel).cloned();
            Box::pin(async move { found.map(Ok) })
        });
        let shell = format!(
            "{}\n",
            HOST_SHELL_SLINT.replace(
                "    ThemeHome {",
                "    out property <string> check-clock: th.seen-clock;\n    out property <int> check-tiles: th.seen-tiles;\n    th := ThemeHome {"
            )
        );
        let res = block_on_ready(
            compiler.build_from_source(shell, PathBuf::from("__rusttv_shell.slint")),
        );
        assert_eq!(
            res.diagnostics()
                .filter(|d| d.level() == DiagnosticLevel::Error)
                .count(),
            0
        );
        let def = res.component("ThemeHostWindow").expect("ThemeHostWindow");
        let inst = def.create().expect("create");
        inst.set_global_property("RustTV", "clock-text", InterpValue::String("13:45".into()))
            .expect("clock-text");
        let mut st = InterpStruct::default();
        st.set_field("id".into(), InterpValue::String("a".into()));
        st.set_field("label".into(), InterpValue::String("App A".into()));
        st.set_field("image".into(), InterpValue::Image(Image::default()));
        st.set_field("mono-image".into(), InterpValue::Image(Image::default()));
        st.set_field("kind".into(), InterpValue::Number(0.0));
        st.set_field("running".into(), InterpValue::Bool(false));
        inst.set_global_property(
            "RustTV",
            "tiles",
            InterpValue::Model(ModelRc::new(VecModel::from(vec![InterpValue::Struct(st)]))),
        )
        .expect("tiles");
        assert_eq!(
            inst.get_property("check-clock").expect("check-clock"),
            InterpValue::String("13:45".into())
        );
        assert_eq!(
            inst.get_property("check-tiles").expect("check-tiles"),
            InterpValue::Number(1.0)
        );
    }
}
