//! Data-driven palette + semantic styles for the TUI.
//!
//! The palette is a 25-swatch [`Palette`] (Catppuccin's slot layout). A named
//! built-in skin is selected in config, with optional per-swatch hex
//! overrides:
//!
//! ```toml
//! [skin]
//! name = "gruvbox"
//!
//! [skin.colors]        # optional; keys are swatch names (see `Palette` fields)
//! red   = "#fb4934"
//! mauve = "#d3869b"
//! ```
//!
//! Leaving out `[skin]`/`name` entirely defaults to an auto-detected
//! Catppuccin flavor: `catppuccin-latte` on a light terminal background,
//! `catppuccin-mocha` otherwise. Detection queries the terminal's background
//! color (OSC 11) and is best-effort — it silently falls back to mocha on
//! terminals that don't answer the query (e.g. `TERM=dumb`, piped output, an
//! SSH hop with high latency).
//!
//! [`init`] installs the resolved palette once at startup; every color accessor
//! (`text()`, `peach()`, …) and semantic style (`title()`, `selected_row()`, …)
//! reads from it. All 25 palette fields remain available for config overrides.

use std::cell::Cell;
use std::collections::HashMap;
#[cfg(not(test))]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

use ratatui::style::{Color, Modifier, Style};
use terminal_colorsaurus::{QueryOptions, ThemeMode};

macro_rules! palette_swatches {
    ($($idx:expr => $field:ident),+ $(,)?) => {
        /// A full 25-swatch palette. Field names double as the override keys
        /// accepted under `[skin.colors]` in config.
        #[derive(Debug, Clone, Copy, PartialEq)]
        pub struct Palette {
            $(pub $field: Color,)+
        }

        /// Swatch names in the order the built-in tables list their hex values.
        const FIELDS: &[&str] = &[$(stringify!($field),)+];

        impl Palette {
            /// Build a palette from 25 hex strings in [`FIELDS`] order. Panics
            /// on a malformed value — only ever called with the hardcoded
            /// built-in tables, so a bad hex here is a programmer error, not
            /// user input.
            fn from_hexes(h: &[&str]) -> Palette {
                assert_eq!(
                    h.len(),
                    FIELDS.len(),
                    "built-in palette has {} colors but {} swatches are defined",
                    h.len(),
                    FIELDS.len()
                );
                let c = |i: usize| {
                    parse_hex(h[i]).unwrap_or_else(|| panic!("bad built-in hex {}", h[i]))
                };
                Palette {
                    $($field: c($idx),)+
                }
            }

            /// Override one swatch by name. Returns `false` for an unknown key.
            fn set(&mut self, key: &str, color: Color) -> bool {
                match key {
                    $(stringify!($field) => self.$field = color,)+
                    _ => return false,
                }
                true
            }

            /// One swatch by name, `None` for an unknown key.
            fn get(&self, key: &str) -> Option<Color> {
                match key {
                    $(stringify!($field) => Some(self.$field),)+
                    _ => None,
                }
            }
        }

        $(pub fn $field() -> Color {
            palette().$field
        })+
    };
}

palette_swatches! {
    0 => rosewater,
    1 => flamingo,
    2 => pink,
    3 => mauve,
    4 => red,
    5 => maroon,
    6 => peach,
    7 => yellow,
    8 => green,
    9 => teal,
    10 => sky,
    11 => sapphire,
    12 => blue,
    13 => lavender,
    14 => text,
    15 => subtext1,
    16 => subtext0,
    17 => overlay1,
    18 => overlay0,
    19 => surface2,
    20 => surface1,
    21 => surface0,
    22 => base,
    23 => mantle,
    24 => crust,
}

// ---------------------------------------------------------------------------
// Built-in skins
// ---------------------------------------------------------------------------

/// Names accepted by [`builtin`] (canonical spellings), for help/error text.
pub const BUILTIN_NAMES: &[&str] = &[
    "catppuccin-mocha",
    "catppuccin-latte",
    "catppuccin-frappe",
    "catppuccin-macchiato",
    "gruvbox-dark",
    "gruvbox-light",
    "nord",
    "dracula",
    "solarized-dark",
    "solarized-light",
    "tokyo-night",
    "one-dark",
    "rose-pine",
    "rose-pine-dawn",
    "monokai",
    "flexoki-dark",
    "flexoki-light",
];

/// Look up a built-in palette by name (case-insensitive; a few aliases). The
/// short Catppuccin flavor names (`mocha`, `latte`, …) are accepted too.
pub fn builtin(name: &str) -> Option<Palette> {
    // FIELDS order: rosewater, flamingo, pink, mauve, red, maroon, peach,
    // yellow, green, teal, sky, sapphire, blue, lavender, text, subtext1,
    // subtext0, overlay1, overlay0, surface2, surface1, surface0, base, mantle, crust
    let hex: [&str; 25] = match name {
        "catppuccin-mocha" | "mocha" => [
            "#f5e0dc", "#f2cdcd", "#f5c2e7", "#cba6f7", "#f38ba8", "#eba0ac", "#fab387", "#f9e2af",
            "#a6e3a1", "#94e2d5", "#89dceb", "#74c7ec", "#89b4fa", "#b4befe", "#cdd6f4", "#bac2de",
            "#a6adc8", "#7f849c", "#6c7086", "#585b70", "#45475a", "#313244", "#1e1e2e", "#181825",
            "#11111b",
        ],
        "catppuccin-latte" | "latte" => [
            "#dc8a78", "#dd7878", "#ea76cb", "#8839ef", "#d20f39", "#e64553", "#fe640b", "#df8e1d",
            "#40a02b", "#179299", "#04a5e5", "#209fb5", "#1e66f5", "#7287fd", "#4c4f69", "#5c5f77",
            "#6c6f85", "#8c8fa1", "#9ca0b0", "#acb0be", "#bcc0cc", "#ccd0da", "#eff1f5", "#e6e9ef",
            "#dce0e8",
        ],
        "catppuccin-frappe" | "frappe" => [
            "#f2d5cf", "#eebebe", "#f4b8e4", "#ca9ee6", "#e78284", "#ea999c", "#ef9f76", "#e5c890",
            "#a6d189", "#81c8be", "#99d1db", "#85c1dc", "#8caaee", "#babbf1", "#c6d0f5", "#b5bfe2",
            "#a5adce", "#949cbb", "#838ba7", "#626880", "#51576d", "#414559", "#303446", "#292c3c",
            "#232634",
        ],
        "catppuccin-macchiato" | "macchiato" => [
            "#f4dbd6", "#f0c6c6", "#f5bde6", "#c6a0f6", "#ed8796", "#ee99a0", "#f5a97f", "#eed49f",
            "#a6da95", "#8bd5ca", "#91d7e3", "#7dc4e4", "#8aadf4", "#b7bdf8", "#cad3f5", "#b8c0e0",
            "#a5adcb", "#8087a2", "#6e738d", "#5b6078", "#494d64", "#363a4f", "#24273a", "#1e2030",
            "#181926",
        ],
        "gruvbox" | "gruvbox-dark" => [
            "#ebdbb2", "#d5c4a1", "#d3869b", "#d3869b", "#fb4934", "#cc241d", "#fe8019", "#fabd2f",
            "#b8bb26", "#8ec07c", "#83a598", "#458588", "#83a598", "#d3869b", "#ebdbb2", "#d5c4a1",
            "#bdae93", "#a89984", "#928374", "#665c54", "#504945", "#3c3836", "#282828", "#1d2021",
            "#1d2021",
        ],
        "nord" => [
            "#d8dee9", "#e5e9f0", "#b48ead", "#b48ead", "#bf616a", "#bf616a", "#d08770", "#ebcb8b",
            "#a3be8c", "#8fbcbb", "#88c0d0", "#81a1c1", "#5e81ac", "#b48ead", "#eceff4", "#e5e9f0",
            "#d8dee9", "#616e88", "#4c566a", "#434c5e", "#3b4252", "#333a47", "#2e3440", "#2b303b",
            "#242933",
        ],
        "dracula" => [
            "#f8f8f2", "#ffb86c", "#ff79c6", "#bd93f9", "#ff5555", "#ff5555", "#ffb86c", "#f1fa8c",
            "#50fa7b", "#8be9fd", "#8be9fd", "#62d6e8", "#6272a4", "#bd93f9", "#f8f8f2", "#d8d8d2",
            "#b8b8b2", "#6272a4", "#565761", "#44475a", "#3a3c4e", "#343746", "#282a36", "#21222c",
            "#191a21",
        ],
        "gruvbox-light" => [
            "#ebdbb2", "#d5c4a1", "#b16286", "#b16286", "#cc241d", "#9d0006", "#d65d0e", "#d79921",
            "#98971a", "#689d6a", "#458588", "#076678", "#458588", "#b16286", "#282828", "#3c3836",
            "#504945", "#665c54", "#7c6f64", "#928374", "#a89984", "#bdae93", "#fbf1c7", "#ebdbb2",
            "#d5c4a1",
        ],
        "solarized-dark" | "solarized" => [
            "#d33682", "#d33682", "#d33682", "#6c71c4", "#dc322f", "#dc322f", "#cb4b16", "#b58900",
            "#859900", "#2aa198", "#2aa198", "#268bd2", "#268bd2", "#6c71c4", "#93a1a1", "#839496",
            "#657b83", "#586e75", "#586e75", "#586e75", "#073642", "#073642", "#002b36", "#002b36",
            "#001e26",
        ],
        "solarized-light" => [
            "#d33682", "#d33682", "#d33682", "#6c71c4", "#dc322f", "#dc322f", "#cb4b16", "#b58900",
            "#859900", "#2aa198", "#2aa198", "#268bd2", "#268bd2", "#6c71c4", "#002b36", "#073642",
            "#586e75", "#657b83", "#839496", "#93a1a1", "#eee8d5", "#eee8d5", "#fdf6e3", "#eee8d5",
            "#eee8d5",
        ],
        "tokyo-night" | "tokyonight" => [
            "#f7768e", "#f7768e", "#bb9af7", "#9d7cd8", "#f7768e", "#db4b4b", "#ff9e64", "#e0af68",
            "#9ece6a", "#73daca", "#7dcfff", "#0db9d7", "#7aa2f7", "#9d7cd8", "#c0caf5", "#a9b1d6",
            "#545c7e", "#545c7e", "#3b4261", "#3b4261", "#292e42", "#292e42", "#1a1b26", "#16161e",
            "#13131a",
        ],
        "one-dark" | "onedark" => [
            "#e06c75", "#e06c75", "#c678dd", "#c678dd", "#e06c75", "#be5046", "#d19a66", "#e5c07b",
            "#98c379", "#56b6c2", "#56b6c2", "#61afef", "#61afef", "#c678dd", "#abb2bf", "#828997",
            "#5c6370", "#5c6370", "#4b5263", "#4b5263", "#3b4048", "#323842", "#282c34", "#21252b",
            "#1b1d23",
        ],
        "rose-pine" | "rosepine" => [
            "#ebbcba", "#ebbcba", "#ebbcba", "#c4a7e7", "#eb6f92", "#eb6f92", "#f6c177", "#f6c177",
            "#31748f", "#31748f", "#9ccfd8", "#9ccfd8", "#9ccfd8", "#c4a7e7", "#e0def4", "#908caa",
            "#6e6a86", "#6e6a86", "#524f67", "#524f67", "#403d52", "#26233a", "#191724", "#191724",
            "#14121d",
        ],
        "rose-pine-dawn" | "rosepinedawn" => [
            "#d7827e", "#d7827e", "#d7827e", "#907aa9", "#b4637a", "#b4637a", "#ea9d34", "#ea9d34",
            "#286983", "#286983", "#56949f", "#56949f", "#56949f", "#907aa9", "#575279", "#797593",
            "#9893a5", "#9893a5", "#cecacd", "#cecacd", "#dfdad9", "#f2e9e1", "#faf4ed", "#faf4ed",
            "#f4ede8",
        ],
        // Flexoki (https://stephango.com/flexoki): dark uses the 400 accents
        // on the black/base-950..800 surface ramp, light the 600 accents on
        // paper/base-50..200, per the palette's own theme role tables.
        "flexoki" | "flexoki-dark" => [
            "#E47DA8", "#CE5D97", "#CE5D97", "#8B7EC8", "#D14D41", "#AF3029", "#DA702C", "#D0A215",
            "#879A39", "#3AA99F", "#5ABDAC", "#66A0C8", "#4385BE", "#A699D0", "#CECDC3", "#B7B5AC",
            "#878580", "#6F6E69", "#575653", "#403E3C", "#343331", "#282726", "#100F0F", "#1C1B1A",
            "#100F0F",
        ],
        "flexoki-light" => [
            "#CE5D97", "#A02F6F", "#A02F6F", "#5E409D", "#AF3029", "#C03E35", "#BC5215", "#AD8301",
            "#66800B", "#24837B", "#2F968D", "#3171B2", "#205EA6", "#735EB5", "#100F0F", "#575653",
            "#6F6E69", "#878580", "#9F9D96", "#B7B5AC", "#CECDC3", "#DAD8CE", "#FFFCF0", "#F2F0E5",
            "#E6E4D9",
        ],
        "monokai" => [
            "#f92672", "#f92672", "#f92672", "#ae81ff", "#f92672", "#f92672", "#fd971f", "#e6db74",
            "#a6e22e", "#66d9ef", "#66d9ef", "#66d9ef", "#66d9ef", "#ae81ff", "#f8f8f2", "#cfcfc2",
            "#75715e", "#75715e", "#49483e", "#49483e", "#3e3d32", "#3e3d32", "#272822", "#23241f",
            "#1e1f1c",
        ],
        _ => return None,
    };
    Some(Palette::from_hexes(&hex))
}

fn catppuccin_mocha() -> Palette {
    builtin("catppuccin-mocha").expect("mocha built-in")
}

/// Best-effort dark/light detection via an OSC 11 background-color query.
/// `None` means the terminal didn't answer (unsupported, `TERM=dumb`, piped
/// output, or the query timed out) — callers should treat that as "assume
/// dark" rather than blocking or erroring.
fn detect_terminal_mode() -> Option<ThemeMode> {
    terminal_colorsaurus::theme_mode(QueryOptions::default()).ok()
}

/// The built-in name of the palette `resolve_skin` draws for `name`.
pub fn canonical_skin_name(name: &str) -> &'static str {
    let palette = builtin(&name.trim().to_ascii_lowercase()).unwrap_or_else(catppuccin_mocha);
    BUILTIN_NAMES
        .iter()
        .find(|n| builtin(n) == Some(palette))
        .expect("every built-in palette is listed in BUILTIN_NAMES")
}

/// The skin used when config names none: auto-detected from the terminal's
/// dark/light mode (OSC 11 query — run this before entering the alternate
/// screen).
pub fn auto_skin_name() -> &'static str {
    match detect_terminal_mode() {
        Some(ThemeMode::Light) => "catppuccin-latte",
        _ => "catppuccin-mocha",
    }
}

/// Resolve the active palette from config: start from the named built-in, or
/// — when no name is configured — auto-detect the terminal's dark/light mode
/// and pick `catppuccin-latte`/`catppuccin-mocha` accordingly. Then apply
/// per-swatch hex overrides. Warns on an unknown name, unknown swatch key, or
/// malformed hex, and carries on.
pub fn resolve_skin(name: Option<&str>, colors: &HashMap<String, String>) -> Palette {
    let mut p = match name {
        None => builtin(auto_skin_name()).expect("auto skin is a built-in"),
        Some(n) => match builtin(&n.trim().to_ascii_lowercase()) {
            Some(p) => p,
            None => {
                eprintln!(
                    "warning: unknown skin '{n}' (known: {}); using catppuccin-mocha",
                    BUILTIN_NAMES.join(", ")
                );
                catppuccin_mocha()
            }
        },
    };
    for (k, v) in colors {
        let key = k.trim().to_ascii_lowercase();
        match parse_hex(v) {
            Some(c) if p.set(&key, c) => {}
            Some(_) => eprintln!("warning: unknown skin color '{k}' (ignored)"),
            None => eprintln!("warning: invalid hex '{v}' for skin color '{k}' (ignored)"),
        }
    }
    p
}

/// How the cursor row is highlighted in resource tables.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CursorStyle {
    /// Solid `lavender` bar with `base` text, bold (default).
    #[default]
    Bar,
    /// Lavender-tinted background (`base` blended toward `lavender`), bold,
    /// with a `lavender` `▌ ` gutter marker and no foreground override so row
    /// tint, `STATUS` badge, threshold colors and filter matches stay visible.
    Tint,
}

/// Parse `[skin] cursor`: `None` or `"bar"` is [`CursorStyle::Bar`], `"tint"`
/// is [`CursorStyle::Tint`], anything else is `None`.
pub fn parse_cursor_style(value: Option<&str>) -> Option<CursorStyle> {
    let Some(raw) = value else {
        return Some(CursorStyle::Bar);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "bar" => Some(CursorStyle::Bar),
        "tint" => Some(CursorStyle::Tint),
        _ => None,
    }
}

/// Resolve `[skin] cursor`, falling back to [`CursorStyle::Bar`] on an unknown
/// value.
pub fn resolve_cursor_style(value: Option<&str>) -> CursorStyle {
    parse_cursor_style(value).unwrap_or_default()
}

/// Validate `[skin] cursor`, returning a warning when set to an unknown value.
pub fn validate_cursor_style(value: Option<&str>) -> Option<String> {
    if parse_cursor_style(value).is_some() {
        return None;
    }
    let raw = value.unwrap_or_default();
    Some(format!(
        "skin.cursor: unknown cursor style '{raw}' (expected bar or tint); using bar"
    ))
}

/// Check a skin selection without applying it: an unknown built-in name, an
/// unknown swatch key under `[skin.colors]`, or a malformed hex value. One
/// human-readable warning per problem (sorted for stable output), empty when
/// the selection is clean — the validation half of [`resolve_skin`], for the
/// `:reload`/`:config` report.
pub fn validate_skin(name: Option<&str>, colors: &HashMap<String, String>) -> Vec<String> {
    let mut warns = Vec::new();
    if let Some(n) = name
        && builtin(&n.trim().to_ascii_lowercase()).is_none()
    {
        warns.push(format!(
            "skin.name: unknown skin '{n}' (known: {})",
            BUILTIN_NAMES.join(", ")
        ));
    }
    let mut probe = catppuccin_mocha();
    for (k, v) in colors {
        let key = k.trim().to_ascii_lowercase();
        match parse_hex(v) {
            Some(c) if probe.set(&key, c) => {}
            Some(_) => warns.push(format!("skin.colors.{k}: unknown swatch name")),
            None => warns.push(format!(
                "skin.colors.{k}: invalid hex '{v}' (expected #rrggbb)"
            )),
        }
    }
    warns.sort();
    warns
}

/// Swatch names accepted where config names a skin color.
pub fn swatch_names() -> &'static [&'static str] {
    FIELDS
}

/// The active palette's swatch called `name` (lowercase), so a color named
/// in config follows `:skin` and per-context skins.
pub fn swatch(name: &str) -> Option<Color> {
    palette().get(name)
}

/// Parse `#rrggbb` (or `rrggbb`) into a `Color::Rgb`. Returns `None` for any
/// other length or non-hex content.
fn parse_hex(s: &str) -> Option<Color> {
    let s = s.trim();
    let s = s.strip_prefix('#').unwrap_or(s);
    if s.len() != 6 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

// ---------------------------------------------------------------------------
// Active palette + accessors
// ---------------------------------------------------------------------------

static ACTIVE: OnceLock<RwLock<Palette>> = OnceLock::new();

/// Bumped whenever the active palette changes. Readers compare it against
/// their thread-local copy; equal means the copy is current.
///
/// Starts at 1 so a thread-local cache initialized at epoch 0 always misses
/// on first use and loads the real palette.
static EPOCH: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Per-thread copy of the active palette, tagged with the epoch it was
    /// taken at.
    ///
    /// Every color accessor used to take the `RwLock` and copy the whole
    /// 25-swatch palette to read one 4-byte `Color` — `ui.rs` alone has 334
    /// call sites, several inside per-cell and per-log-line closures, so a
    /// frame cost hundreds of uncontended atomic read-lock acquire/release
    /// pairs for nothing. The palette only changes on `:skin` or a context
    /// switch, so the steady state is now one relaxed atomic load and a
    /// stack copy.
    static CACHED: Cell<(u64, Palette)> = Cell::new((0, catppuccin_mocha()));
}

#[cfg(test)]
thread_local! {
    /// Tests run on parallel threads of one process, so each test thread gets
    /// its own active palette, background flag and cursor style: a test that
    /// switches skins can't repaint a frame another test is asserting on.
    static TEST_PALETTE: Cell<Option<Palette>> = const { Cell::new(None) };
    static TEST_BACKGROUND: Cell<bool> = const { Cell::new(false) };
    static TEST_CURSOR_STYLE: Cell<CursorStyle> = const { Cell::new(CursorStyle::Bar) };
}

/// Reset thread-local test theme state back to clean defaults so reused test
/// worker threads never inherit a palette, background fill, or cursor style
/// left behind by an earlier test.
#[cfg(test)]
pub(crate) fn reset_for_test() {
    TEST_PALETTE.with(|c| c.set(None));
    TEST_BACKGROUND.with(|c| c.set(false));
    TEST_CURSOR_STYLE.with(|c| c.set(CursorStyle::Bar));
}

/// RAII guard that serializes tests mutating shared/thread-local theme state
/// and restores clean defaults on drop (even if a test panics).
#[cfg(test)]
pub(crate) struct TestGuard(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

#[cfg(test)]
impl Drop for TestGuard {
    fn drop(&mut self) {
        reset_for_test();
        if ACTIVE.get().is_some() {
            set_shared(catppuccin_mocha());
        }
    }
}

#[cfg(test)]
pub(crate) fn test_guard() -> TestGuard {
    static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
    let guard = LOCK
        .get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reset_for_test();
    TestGuard(guard)
}

/// Install the active palette. If called after startup, replaces the active
/// palette so `:skin` can update colors without restarting the TUI.
pub fn init(p: Palette) {
    if ACTIVE.set(RwLock::new(p)).is_err() {
        set_shared(p);
    }
    EPOCH.fetch_add(1, Ordering::Release);
}

pub fn set(p: Palette) {
    #[cfg(test)]
    TEST_PALETTE.with(|c| c.set(Some(p)));
    #[cfg(not(test))]
    set_shared(p);
}

fn set_shared(p: Palette) {
    let lock = ACTIVE.get_or_init(|| RwLock::new(catppuccin_mocha()));
    match lock.write() {
        Ok(mut active) => *active = p,
        Err(poisoned) => *poisoned.into_inner() = p,
    }
    // After the write, so any thread that observes the new epoch also
    // observes the new palette behind the lock.
    EPOCH.fetch_add(1, Ordering::Release);
}

/// The active palette, as a snapshot. Prefer this over calling several
/// individual swatch accessors in a row.
pub fn snapshot() -> Palette {
    palette()
}

fn palette() -> Palette {
    // Never the shared palette in tests: the cache test below rewrites it.
    #[cfg(test)]
    return TEST_PALETTE
        .with(|c| c.get())
        .unwrap_or_else(catppuccin_mocha);
    #[cfg(not(test))]
    shared_palette()
}

fn shared_palette() -> Palette {
    let epoch = EPOCH.load(Ordering::Acquire);
    CACHED.with(|c| {
        let (cached_epoch, cached) = c.get();
        if cached_epoch == epoch {
            return cached;
        }
        let fresh = load_active();
        c.set((epoch, fresh));
        fresh
    })
}

/// Read through the lock. Only on an epoch change — startup, `:skin`, or a
/// context switch — never in the per-frame path.
fn load_active() -> Palette {
    let lock = ACTIVE.get_or_init(|| RwLock::new(catppuccin_mocha()));
    match lock.read() {
        Ok(active) => *active,
        Err(poisoned) => *poisoned.into_inner(),
    }
}

/// Whether views are filled with the skin's own background (`base`) rather than
/// left transparent. Independent of the active palette so it survives a live
/// `:skin`/context switch.
#[cfg(not(test))]
static BACKGROUND: AtomicBool = AtomicBool::new(false);

/// Whether resource tables render the cursor row as a status-preserving tint
/// (`CursorStyle::Tint`) instead of the solid lavender bar (`CursorStyle::Bar`).
#[cfg(not(test))]
static CURSOR_TINT: AtomicBool = AtomicBool::new(false);

/// Enable (or disable) painting the palette's `base` swatch as the app
/// background. Off by default, so sofka inherits the terminal's — possibly
/// transparent — background. On, every view is filled with the skin's own
/// background color: pair it with a per-context skin override to make e.g. a
/// light prod skin visibly glow.
pub fn set_background(on: bool) {
    #[cfg(test)]
    TEST_BACKGROUND.with(|c| c.set(on));
    #[cfg(not(test))]
    BACKGROUND.store(on, Ordering::Relaxed);
}

/// The background fill color when enabled, or `None` to leave the terminal
/// background untouched.
pub fn background() -> Option<Color> {
    #[cfg(test)]
    let on = TEST_BACKGROUND.with(|c| c.get());
    #[cfg(not(test))]
    let on = BACKGROUND.load(Ordering::Relaxed);
    on.then(base)
}

/// Set how the cursor row is highlighted in resource tables.
pub fn set_cursor_style(style: CursorStyle) {
    #[cfg(test)]
    TEST_CURSOR_STYLE.with(|c| c.set(style));
    #[cfg(not(test))]
    CURSOR_TINT.store(style == CursorStyle::Tint, Ordering::Relaxed);
}

/// Active resource table cursor style.
pub fn cursor_style() -> CursorStyle {
    #[cfg(test)]
    return TEST_CURSOR_STYLE.with(|c| c.get());
    #[cfg(not(test))]
    if CURSOR_TINT.load(Ordering::Relaxed) {
        CursorStyle::Tint
    } else {
        CursorStyle::Bar
    }
}

// ---------------------------------------------------------------------------
// Semantic styles
// ---------------------------------------------------------------------------

// The frame styles below mirror k9s' catppuccin skin element-for-element
// (`frame.title`, `frame.border`, `views.table.*`), so sofka's chrome matches.

/// Border-title text: k9s `frame.title.fgColor` (teal), bold.
pub fn title() -> Style {
    Style::default().fg(teal()).add_modifier(Modifier::BOLD)
}

/// Unfocused border: k9s `frame.border.fgColor` (mauve).
pub fn border() -> Style {
    Style::default().fg(mauve())
}

/// Focused border: k9s `frame.border.focusColor` (lavender).
pub fn border_focused() -> Style {
    Style::default().fg(lavender())
}

/// Table header: k9s `views.table.header.fgColor` (yellow), rendered non-bold.
pub fn header_row() -> Style {
    Style::default().fg(yellow())
}

/// Cursor / selected row: a bright lavender bar with dark text, bold. Using
/// `lavender` (light in dark themes, mid-tone in light themes) as the bg and
/// `base` as the fg keeps the cursor high-contrast under every skin. Pickers
/// and lists always use this style; resource tables use [`cursor_row`], which
/// switches to a lavender-tinted bar when `[skin] cursor = "tint"`.
pub fn selected_row() -> Style {
    Style::default()
        .bg(lavender())
        .fg(base())
        .add_modifier(Modifier::BOLD)
}

/// Cursor row in resource tables: follows [`cursor_style`]. Under
/// [`CursorStyle::Bar`] (the default) this is the solid [`selected_row`] bar.
/// Under [`CursorStyle::Tint`] it paints `base` blended 20% toward `lavender`,
/// bold, with no foreground of its own so row tint, `STATUS` badge, threshold
/// colors and filter matches stay visible on the cursor row.
pub fn cursor_row() -> Style {
    match cursor_style() {
        CursorStyle::Bar => selected_row(),
        CursorStyle::Tint => Style::default()
            .bg(blend_rgb(base(), lavender(), 1, 5))
            .add_modifier(Modifier::BOLD),
    }
}

/// The `▌ ` gutter marker on a resource table cursor row: matches
/// [`selected_row`] under [`CursorStyle::Bar`], or draws in `lavender` on the
/// tinted bar under [`CursorStyle::Tint`].
pub fn cursor_marker() -> Style {
    match cursor_style() {
        CursorStyle::Bar => selected_row(),
        CursorStyle::Tint => cursor_row().fg(lavender()),
    }
}

/// Blend `a` toward `b` by `num / den` in RGB space; non-RGB colors return `a`.
fn blend_rgb(a: Color, b: Color, num: u16, den: u16) -> Color {
    match (a, b) {
        (Color::Rgb(ar, ag, ab), Color::Rgb(br, bg, bb)) => {
            let mix = |x: u8, y: u8| -> u8 {
                let x = u16::from(x);
                let y = u16::from(y);
                ((x * (den - num) + y * num + den / 2) / den) as u8
            };
            Color::Rgb(mix(ar, br), mix(ag, bg), mix(ab, bb))
        }
        _ => a,
    }
}

/// Cursor on a marked row: the mark color as the bar, like k9s, so marking
/// the row under the cursor shows without moving away from it. The text takes
/// whichever of `base` and `text` reads better on the mark color, since some
/// skins (gruvbox-light) put `base` and the mark color close together.
pub fn selected_marked_row() -> Style {
    let bg = mark();
    let fg = if contrast(base(), bg) >= contrast(text(), bg) {
        base()
    } else {
        text()
    };
    Style::default().bg(bg).fg(fg).add_modifier(Modifier::BOLD)
}

/// WCAG contrast ratio between two colors; 1.0 when either is not RGB.
fn contrast(a: Color, b: Color) -> f64 {
    fn luminance(color: Color) -> Option<f64> {
        let Color::Rgb(r, g, b) = color else {
            return None;
        };
        let channel = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        Some(0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b))
    }
    match (luminance(a), luminance(b)) {
        (Some(a), Some(b)) => (a.max(b) + 0.05) / (a.min(b) + 0.05),
        _ => 1.0,
    }
}

/// Sort-indicator arrow in the header: k9s `header.sorterColor` (sky).
pub fn sorter() -> Color {
    sky()
}

/// Title `[count]` color: k9s `frame.title.counterColor` (yellow).
pub fn counter() -> Color {
    yellow()
}

/// Marked-row color: k9s `views.table.markColor` (rosewater).
pub fn mark() -> Color {
    rosewater()
}

pub fn dim() -> Style {
    Style::default().fg(overlay1())
}

pub fn accent() -> Style {
    Style::default().fg(teal())
}

/// Colorize a status-like string (pod phase, node condition, etc.) for the
/// STATUS badge itself. Terminal/faded states (Succeeded, Terminating) match
/// their [`row_color`] counterpart so the badge blends into the already-faded
/// row instead of popping green/yellow and contradicting it; active states
/// (healthy, pending, error) keep a distinct pop color so they stand out
/// against the row tint.
pub fn status_color(s: &str) -> Color {
    with_lowercase(s, |s| {
        if s == "ready,schedulingdisabled" {
            return yellow();
        }
        match s.strip_suffix(",schedulingdisabled").unwrap_or(s) {
            s if failure_status(s) => red(),
            s if s.starts_with("init:") => yellow(),
            "running" | "ready" | "active" | "bound" | "true" | "deployed" | "synced"
            | "healthy" => green(),
            // Faded, not "healthy green" — a finished pod isn't running, and a
            // scaled-to-zero workload isn't serving.
            "succeeded" | "completed" | "superseded" | "uninstalled" | "scaleddown" => overlay0(),
            s if pending_status(s) || s == "outofsync" => yellow(),
            // Matches row_color's killColor — a distinct "on its way out" hue,
            // not the same bucket as Pending.
            "terminating" | "uninstalling" => mauve(),
            "unknown" | "" => overlay1(),
            _ => text(),
        }
    })
}

/// Runs `f` on the ASCII-lowercased `s`. Both colorers run for every visible
/// row on every frame, so status-sized strings are lowered on the stack.
fn with_lowercase<R>(s: &str, f: impl FnOnce(&str) -> R) -> R {
    let mut buf = [0u8; 48];
    match buf.get_mut(..s.len()) {
        Some(lower) => {
            lower.copy_from_slice(s.as_bytes());
            lower.make_ascii_lowercase();
            f(std::str::from_utf8(lower).expect("ASCII lowercasing keeps UTF-8 valid"))
        }
        None => f(&s.to_ascii_lowercase()),
    }
}

/// `status` must already be lowercase: CRDs spell the same state as
/// `Healthy`, `healthy` or `HEALTHY`.
fn pending_status(status: &str) -> bool {
    matches!(
        status,
        "pending"
            | "suspended"
            | "completing"
            | "containercreating"
            | "podinitializing"
            | "schedulinggated"
            | "progressing"
            | "processing"
            | "reconciling"
            | "syncing"
            | "pending-install"
            | "pending-upgrade"
            | "pending-rollback"
    )
}

/// `status` must already be lowercase, like [`pending_status`].
fn failure_status(status: &str) -> bool {
    let status = status.strip_prefix("init:").unwrap_or(status);
    matches!(
        status,
        "failed"
            | "error"
            | "crashloopbackoff"
            | "imagepullbackoff"
            | "errimagepull"
            | "evicted"
            | "oomkilled"
            | "notready"
            | "unhealthy"
            | "false"
            | "degraded"
            | "missing"
            | "unavailable"
            | "stalled"
            | "createcontainerconfigerror"
            | "createcontainererror"
            | "invalidimagename"
            | "containercannotrun"
            | "runcontainererror"
            | "errimageneverpull"
            | "starterror"
            | "deadlineexceeded"
            | "lost"
            | "containerstatusunknown"
    ) || status.starts_with("notready")
        || status
            .strip_prefix("signal:")
            .or_else(|| status.strip_prefix("exitcode:"))
            .and_then(|n| n.parse::<i64>().ok())
            .is_some_and(|n| n != 0)
}

/// k9s-style whole-row color: every table row is tinted a single color chosen
/// by its status, exactly like k9s' colorer (`StdColor`/`ErrColor`/
/// `PendingColor`/`CompletedColor`/`KillColor`).
///
/// - errors → red
/// - transitional (pending/creating/progressing) → peach
/// - completed/succeeded → dim gray
/// - terminating/deleting → dimmer gray
/// - everything healthy (Running/Ready/Bound/…) **or without a status** → the
///   standard row color (blue), so healthy rows read blue like k9s, not white.
pub fn row_color(s: &str) -> Color {
    with_lowercase(s, |s| {
        match s.strip_suffix(",schedulingdisabled").unwrap_or(s) {
            s if failure_status(s) => red(),
            s if s.starts_with("init:") => peach(),
            s if pending_status(s) => peach(),
            "completed" | "succeeded" | "superseded" | "uninstalled" | "scaleddown" => overlay0(),
            // k9s killColor — terminating/deleting rows.
            "terminating" | "uninstalling" => mauve(),
            _ => blue(),
        }
    })
}

/// Foreground tint for a threshold [`Severity`](crate::thresholds::Severity):
/// a warning stands out in peach, critical in red. The cutoffs themselves are
/// user-configurable — see [`crate::thresholds`].
pub fn severity_fg(sev: crate::thresholds::Severity) -> Color {
    match sev {
        crate::thresholds::Severity::Warn => peach(),
        crate::thresholds::Severity::Critical => red(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marked_cursor_row_text_is_readable_in_every_builtin_skin() {
        let _guard = test_guard();
        for name in BUILTIN_NAMES {
            set(builtin(name).unwrap());
            let style = selected_marked_row();
            let ratio = contrast(style.fg.unwrap(), style.bg.unwrap());
            assert!(ratio >= 2.5, "{name}: {ratio:.2}");
        }
        // gruvbox-light's `base` is cream on its cream mark color.
        set(builtin("gruvbox-light").unwrap());
        assert_eq!(selected_marked_row().fg, Some(text()));
    }

    #[test]
    fn cursor_tint_keeps_status_colors_readable_in_every_builtin_skin() {
        let _guard = test_guard();
        set_cursor_style(CursorStyle::Tint);
        for name in BUILTIN_NAMES {
            set(builtin(name).unwrap());
            let row = cursor_row();
            assert_eq!(row.fg, None, "{name}: tinted cursor must keep cell fg");
            let bar = row.bg.expect("tinted cursor background");
            let bar_vs_base = contrast(bar, base());
            assert!(
                bar_vs_base >= 1.2,
                "{name}: cursor tint bar contrast against base is only {bar_vs_base:.2}"
            );
            for (swatch, color) in [
                ("blue", blue()),
                ("red", red()),
                ("peach", peach()),
                ("overlay0", overlay0()),
                ("overlay1", overlay1()),
                ("mauve", mauve()),
                ("green", green()),
                ("yellow", yellow()),
                ("text", text()),
                ("lavender", cursor_marker().fg.unwrap()),
            ] {
                let on_bar = contrast(color, bar);
                let on_base = contrast(color, base());
                assert!(
                    on_bar >= 0.6 * on_base,
                    "{name} {swatch}: {on_bar:.2} on cursor tint, {on_base:.2} on base"
                );
            }
        }
        set_cursor_style(CursorStyle::Bar);
        assert_eq!(cursor_row(), selected_row());
        assert_eq!(cursor_marker(), selected_row());
    }

    #[test]
    fn validate_cursor_style_accepts_bar_and_tint_and_warns_otherwise() {
        assert_eq!(resolve_cursor_style(None), CursorStyle::Bar);
        assert_eq!(resolve_cursor_style(Some("bar")), CursorStyle::Bar);
        assert_eq!(resolve_cursor_style(Some(" TINT ")), CursorStyle::Tint);
        assert_eq!(resolve_cursor_style(Some("glow")), CursorStyle::Bar);
        assert_eq!(validate_cursor_style(None), None);
        assert_eq!(validate_cursor_style(Some("bar")), None);
        assert_eq!(validate_cursor_style(Some("tint")), None);
        let warn = validate_cursor_style(Some("glow")).expect("warning");
        assert!(
            warn.contains("skin.cursor") && warn.contains("glow"),
            "{warn}"
        );
    }

    #[test]
    fn all_builtins_parse() {
        for name in BUILTIN_NAMES {
            assert!(builtin(name).is_some(), "missing built-in {name}");
        }
    }

    #[test]
    fn canonical_skin_name_follows_resolve_skin() {
        assert_eq!(canonical_skin_name(" Nord "), "nord");
        assert_eq!(canonical_skin_name("gruvbox"), "gruvbox-dark");
        assert_eq!(canonical_skin_name("typo"), "catppuccin-mocha");
    }

    /// The per-thread palette cache must not outlive a `:skin` change. This is
    /// the one hazard the caching introduces, so it gets a test: read a colour
    /// (populating the cache), swap the palette, and read again.
    #[test]
    fn live_skin_change_invalidates_the_cached_palette() {
        let _guard = test_guard();
        let mocha = builtin("catppuccin-mocha").unwrap();
        let dawn = builtin("rose-pine-dawn").unwrap();
        assert_ne!(mocha.base, dawn.base, "test needs two distinct palettes");

        // The shared, cached palette that production reads; test builds
        // route `set`/accessors to a per-thread copy instead.
        set_shared(mocha);
        assert_eq!(shared_palette().base, mocha.base);
        // Warm the cache several times, not just once.
        let _ = (shared_palette(), shared_palette());

        set_shared(dawn);
        assert_eq!(
            shared_palette().base,
            dawn.base,
            "stale palette served after :skin"
        );
        assert_eq!(shared_palette().text, dawn.text);

        set_shared(mocha);
        assert_eq!(
            shared_palette().base,
            mocha.base,
            "stale palette served on switch back"
        );
    }

    #[test]
    fn mocha_base_matches_golden_swatch() {
        let p = builtin("catppuccin-mocha").unwrap();
        assert_eq!(p.base, Color::Rgb(30, 30, 46));
    }

    #[test]
    fn rose_pine_dawn_swatches_match_palette_spec() {
        let dawn = builtin("rose-pine-dawn").unwrap();
        assert_eq!(dawn.base, Color::Rgb(0xFA, 0xF4, 0xED));
        assert_eq!(dawn.text, Color::Rgb(0x57, 0x52, 0x79));
        assert_eq!(dawn.red, Color::Rgb(0xB4, 0x63, 0x7A));
        assert_eq!(builtin("rosepinedawn").unwrap().base, dawn.base);
    }

    #[test]
    fn flexoki_swatches_match_palette_spec() {
        let dark = builtin("flexoki-dark").unwrap();
        assert_eq!(dark.base, Color::Rgb(0x10, 0x0F, 0x0F)); // flexoki black
        assert_eq!(dark.red, Color::Rgb(0xD1, 0x4D, 0x41)); // red-400
        assert_eq!(dark.text, Color::Rgb(0xCE, 0xCD, 0xC3)); // base-200
        // Bare "flexoki" aliases the dark variant.
        assert_eq!(builtin("flexoki").unwrap().base, dark.base);
        let light = builtin("flexoki-light").unwrap();
        assert_eq!(light.base, Color::Rgb(0xFF, 0xFC, 0xF0)); // paper
        assert_eq!(light.red, Color::Rgb(0xAF, 0x30, 0x29)); // red-600
        assert_eq!(light.text, Color::Rgb(0x10, 0x0F, 0x0F)); // black
    }

    #[test]
    fn parse_hex_forms() {
        assert_eq!(parse_hex("#1e1e2e"), Some(Color::Rgb(30, 30, 46)));
        assert_eq!(parse_hex("1e1e2e"), Some(Color::Rgb(30, 30, 46)));
        assert_eq!(parse_hex("#fff"), None);
        assert_eq!(parse_hex("#gggggg"), None);
        assert_eq!(parse_hex("##010203"), None);
        assert_eq!(parse_hex("###010203"), None);
    }

    #[test]
    fn resolve_applies_overrides_and_ignores_junk() {
        let mut colors = HashMap::new();
        colors.insert("red".to_string(), "#010203".to_string());
        colors.insert("nope".to_string(), "#040506".to_string()); // unknown key
        colors.insert("green".to_string(), "zzzzzz".to_string()); // bad hex
        let p = resolve_skin(Some("catppuccin-mocha"), &colors);
        assert_eq!(p.red, Color::Rgb(1, 2, 3));
        assert_eq!(p.green, builtin("catppuccin-mocha").unwrap().green); // unchanged
    }

    #[test]
    fn row_color_matches_k9s_model() {
        // Healthy and status-less rows read blue (k9s StdColor), not white.
        assert_eq!(row_color("Running"), blue());
        assert_eq!(row_color("Ready"), blue());
        assert_eq!(row_color(""), blue());
        // Special states mirror k9s' colorer.
        assert_eq!(row_color("CrashLoopBackOff"), red());
        assert_eq!(row_color("Pending"), peach());
        assert_eq!(row_color("Completed"), overlay0());
        assert_eq!(row_color("Terminating"), mauve());
        assert_eq!(row_color("Ready,SchedulingDisabled"), blue());
        assert_eq!(row_color("NotReady,SchedulingDisabled"), red());
        assert_eq!(row_color("Unknown,SchedulingDisabled"), blue());
    }

    #[test]
    fn status_color_fades_terminal_states_pops_active_ones() {
        // Healthy pops distinct from the row's blue.
        assert_eq!(status_color("Running"), green());
        // Terminal states fade to match their row_color, not a bright color.
        assert_eq!(status_color("Succeeded"), row_color("Succeeded"));
        assert_eq!(status_color("Completed"), row_color("Completed"));
        assert_eq!(status_color("Terminating"), row_color("Terminating"));
        // Errors are unambiguously red, still matching the row.
        assert_eq!(status_color("CrashLoopBackOff"), red());
        assert_eq!(
            status_color("CrashLoopBackOff"),
            row_color("CrashLoopBackOff")
        );
        // Pending pops distinct from the row's peach.
        assert_eq!(status_color("Pending"), yellow());
        assert_ne!(status_color("Pending"), row_color("Pending"));
        assert_eq!(status_color("Ready,SchedulingDisabled"), yellow());
        assert_eq!(status_color("NotReady,SchedulingDisabled"), red());
        assert_eq!(status_color("Unknown,SchedulingDisabled"), overlay1());
    }

    #[test]
    fn helm_release_statuses_are_colored() {
        // Helm's own Status.String() values are lowercase, unlike k8s phases.
        assert_eq!(row_color("deployed"), blue());
        assert_eq!(status_color("deployed"), green());
        assert_eq!(row_color("failed"), red());
        assert_eq!(status_color("failed"), red());
        assert_eq!(row_color("superseded"), overlay0());
        assert_eq!(row_color("pending-upgrade"), peach());
        assert_eq!(status_color("pending-upgrade"), yellow());
        // An Argo CD sync in flight is progress, like Progressing.
        assert_eq!(status_color("Syncing"), yellow());
        assert_eq!(row_color("Syncing"), peach());
    }

    #[test]
    fn status_words_match_in_any_case() {
        assert_eq!(status_color("healthy"), green());
        assert_eq!(status_color("HEALTHY"), green());
        assert_eq!(status_color("unhealthy"), red());
        assert_eq!(row_color("unhealthy"), red());
        assert_eq!(status_color("crashloopbackoff"), red());
        assert_eq!(status_color("init:0/1"), yellow());
        assert_eq!(status_color("exitcode:1"), red());
        assert_eq!(status_color("ready,schedulingdisabled"), yellow());
        assert_eq!(status_color("Processing"), yellow());
        assert_eq!(row_color("processing"), peach());
        assert_eq!(status_color("Reconciling"), yellow());
        assert_eq!(row_color("Reconciling"), peach());
        assert_eq!(status_color("SUCCEEDED"), overlay0());
        assert_eq!(status_color("Somethingelse"), text());
        let long = format!("NotReady,{}", "X".repeat(60));
        assert_eq!(status_color(&long), red());
        assert_eq!(row_color(&long), red());
    }

    #[test]
    fn severity_maps_to_warn_and_critical_tints() {
        use crate::thresholds::Severity;
        assert_eq!(severity_fg(Severity::Warn), peach());
        assert_eq!(severity_fg(Severity::Critical), red());
    }

    #[test]
    fn validate_skin_reports_each_problem_and_passes_clean_config() {
        let mut colors = HashMap::new();
        colors.insert("red".to_string(), "#010203".to_string());
        assert!(validate_skin(Some("gruvbox-dark"), &colors).is_empty());
        assert!(validate_skin(None, &HashMap::new()).is_empty());

        colors.insert("nope".to_string(), "#040506".to_string());
        colors.insert("green".to_string(), "zzzzzz".to_string());
        let warns = validate_skin(Some("no-such-skin"), &colors);
        assert_eq!(warns.len(), 3);
        assert!(
            warns
                .iter()
                .any(|w| w.contains("skin.name") && w.contains("no-such-skin"))
        );
        assert!(
            warns
                .iter()
                .any(|w| w.contains("skin.colors.nope") && w.contains("unknown swatch"))
        );
        assert!(
            warns
                .iter()
                .any(|w| w.contains("skin.colors.green") && w.contains("invalid hex"))
        );
    }

    #[test]
    fn unknown_skin_falls_back_to_mocha() {
        let p = resolve_skin(Some("no-such-skin"), &HashMap::new());
        assert_eq!(p.base, catppuccin_mocha().base);
    }

    #[test]
    fn detect_terminal_mode_is_best_effort() {
        // No TTY in the test harness, so this should return `None` promptly
        // rather than panicking or blocking on the query timeout.
        let _ = detect_terminal_mode();
    }

    #[test]
    fn failure_colors_cover_specific_reasons_and_init_failures() {
        for status in [
            "CreateContainerConfigError",
            "CreateContainerError",
            "InvalidImageName",
            "ContainerCannotRun",
            "RunContainerError",
            "ErrImageNeverPull",
            "StartError",
            "DeadlineExceeded",
            "Lost",
            "ContainerStatusUnknown",
            "Init:CrashLoopBackOff",
            "Init:Error",
            "Init:ExitCode:42",
            "Signal:9",
            "ExitCode:42",
        ] {
            assert_eq!(row_color(status), red(), "{status}");
            assert_eq!(status_color(status), red(), "{status}");
        }
        for status in ["Init:0/2", "Init:1/2", "SchedulingGated"] {
            assert_eq!(row_color(status), peach(), "{status}");
            assert_eq!(status_color(status), yellow(), "{status}");
        }
        assert_ne!(row_color("ExitCode:0"), red());
        assert_ne!(status_color("ExitCode:0"), red());
    }
}
