//! Bundled SVG icons (line + solid twins) and BoltTorrent brand marks for NSH `svg()` elements.
//!
//! Icon sizes strictly snap to `12 / 16 / 20 / 24 px` so strokes stay crisp at 100–200% Windows
//! DPI scaling. `currentColor` is substituted with the explicit hex color so Direct2D renders the
//! exact requested tint on every theme.

use nsh_core::element::ImageSrc;
use nsh_core::prelude::*;

/// Allowed snapped icon sizes in logical pixels.
pub const SIZES: [f32; 4] = [S, M, L, XL];
pub const S: f32 = 12.0;
pub const M: f32 = 16.0;
pub const L: f32 = 20.0;
pub const XL: f32 = 24.0;

/// Brand tile colors (`#e4f21a` lemon + `#0a0a0b` ink).
pub const BRAND_LEMON: u32 = 0xe4f21a;
pub const BRAND_INK: u32 = 0x0a0a0b;

const BRAND_NAME_SVG: &str = include_str!("../assets/brand/name.svg");
const BRAND_NAME_SIGN_SVG: &str = include_str!("../assets/brand/name-sign.svg");
const BRAND_SIGN_SVG: &str = include_str!("../assets/brand/sign.svg");
const BRAND_TILE_SIGN_SVG: &str = include_str!("../assets/brand/tile-sign.svg");

const NAME_W: f32 = 7.6038;
const NAME_H: f32 = 1.06;

/// Snaps a requested icon size to the nearest allowed multiple of 4 (`12 | 16 | 20 | 24`).
pub fn snap(size: f32) -> f32 {
    if size <= S {
        return S;
    }
    SIZES[1..]
        .iter()
        .copied()
        .find(|s| size < s + 2.0)
        .unwrap_or(XL)
}

fn hsla_hex(color: Hsla) -> (String, f32) {
    let c = color.to_rgb();
    let r = (c.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (c.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (c.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    (format!("#{r:02x}{g:02x}{b:02x}"), c.a.clamp(0.0, 1.0))
}

fn tinted_src(raw: &str, color: Hsla) -> (ImageSrc, f32) {
    let (hex, alpha) = hsla_hex(color);
    let markup = raw
        .replace("currentColor", &hex)
        .replace("fill=\"#000000\"", &format!("fill=\"{hex}\""))
        .replace("fill=\"#000\"", &format!("fill=\"{hex}\""));
    (ImageSrc::svg_markup(&markup), alpha)
}

/// Renders an SVG icon from the bundled set (line when `filled == false`, solid when `true`).
pub fn icon(key: &str, filled: bool, size: f32, color: Hsla) -> Svg {
    let sz = snap(size);
    let raw = lookup_icon(key, filled).unwrap_or(FALLBACK_SVG);
    let (src, alpha) = tinted_src(raw, color);
    let el = svg(src).w(px(sz)).h(px(sz)).flex_shrink_0();
    if alpha < 0.999 {
        el.opacity(alpha)
    } else {
        el
    }
}

/// Convenience helper for a line icon (`filled = false`).
pub fn line_icon(key: &str, size: f32, color: Hsla) -> Svg {
    icon(key, false, size, color)
}

/// Convenience helper for a solid/active icon (`filled = true`).
pub fn solid_icon(key: &str, size: f32, color: Hsla) -> Svg {
    icon(key, true, size, color)
}

/// Renders the BoltTorrent wordmark with the lightning-bolt `T` in `accent`.
pub fn brand_name(cap: f32, text: Hsla, accent: Hsla) -> View {
    let w = (cap * NAME_W).round();
    let h = cap * NAME_H;
    let (name_src, name_a) = tinted_src(BRAND_NAME_SVG, text);
    let (sign_src, sign_a) = tinted_src(BRAND_NAME_SIGN_SVG, accent);
    view()
        .relative()
        .flex_shrink_0()
        .w(px(w))
        .h(px(h))
        .child(
            svg(name_src)
                .absolute()
                .top_0()
                .left_0()
                .w(px(w))
                .h(px(h))
                .opacity(name_a),
        )
        .child(
            svg(sign_src)
                .absolute()
                .top_0()
                .left_0()
                .w(px(w))
                .h(px(h))
                .opacity(sign_a),
        )
}

/// Renders the standalone bolt sign in one color.
pub fn brand_sign(size: f32, color: Hsla) -> Svg {
    let (src, alpha) = tinted_src(BRAND_SIGN_SVG, color);
    svg(src)
        .flex_shrink_0()
        .w(px(size))
        .h(px(size))
        .opacity(alpha)
}

/// Renders the app icon tile (lemon square with rounded corners and dark bolt).
pub fn brand_tile(size: f32) -> View {
    let (src, _) = tinted_src(BRAND_TILE_SIGN_SVG, rgb(BRAND_INK).to_hsla());
    view()
        .flex_shrink_0()
        .w(px(size))
        .h(px(size))
        .rounded(px(size * 0.225))
        .bg(rgb(BRAND_LEMON).to_hsla())
        .child(svg(src).w(px(size)).h(px(size)))
}

const FALLBACK_SVG: &str = include_str!("../assets/icons/circle-dashed.svg");

macro_rules! icon_table {
    ($($key:literal),* $(,)?) => {
        pub fn lookup_icon(key: &str, filled: bool) -> Option<&'static str> {
            match (key, filled) {
                $(
                    ($key, false) => Some(include_str!(concat!("../assets/icons/", $key, ".svg"))),
                    ($key, true) => Some(include_str!(concat!("../assets/icons/fill/", $key, ".svg"))),
                )*
                _ => None,
            }
        }
    };
}

// Core UI icon keys used across TitleBar, Hero, List, Classic, Details, Dialogs, Settings, Stats,
// RSS, Search, Palette, and StatusBar.
icon_table![
    "app-window",
    "archive",
    "arrow-down",
    "arrow-down-to-line",
    "arrow-left-right",
    "arrow-right",
    "arrow-up",
    "arrow-up-down",
    "arrow-up-to-line",
    "badge-check",
    "badge-info",
    "ban",
    "bed",
    "bell",
    "bell-ring",
    "book-open",
    "cable",
    "calendar-clock",
    "calendar-days",
    "chart-column",
    "chart-line",
    "check",
    "check-check",
    "chevron-down",
    "chevron-right",
    "chevron-up",
    "chevrons-down",
    "chevrons-up",
    "chevrons-up-down",
    "circle-alert",
    "circle-arrow-down",
    "circle-arrow-up",
    "circle-check",
    "circle-dashed",
    "circle-pause",
    "circle-play",
    "circle-plus",
    "circle-question-mark",
    "circle-stop",
    "circle-x",
    "clock",
    "close",
    "cloud",
    "code",
    "columns-3",
    "command",
    "copy",
    "copy-check",
    "cpu",
    "delete",
    "disc",
    "download",
    "ellipsis",
    "external-link",
    "eye",
    "eye-off",
    "fast-forward",
    "file",
    "file-check",
    "file-down",
    "file-plus",
    "file-text",
    "files",
    "film",
    "flag",
    "folder",
    "folder-open",
    "folder-plus",
    "folder-search",
    "folder-sync",
    "folder-tree",
    "funnel",
    "funnel-x",
    "gauge",
    "globe",
    "grip-vertical",
    "hard-drive",
    "hash",
    "heart-pulse",
    "history",
    "hourglass",
    "house",
    "image",
    "inbox",
    "info",
    "key-round",
    "keyboard",
    "languages",
    "layers",
    "layout-dashboard",
    "layout-grid",
    "layout-list",
    "layout-template",
    "link",
    "list",
    "list-checks",
    "list-filter",
    "list-ordered",
    "loader-circle",
    "lock",
    "lock-keyhole",
    "magnet",
    "mail",
    "medal",
    "minus",
    "monitor",
    "moon",
    "music",
    "network",
    "newspaper",
    "package",
    "palette",
    "panel-bottom",
    "panel-left",
    "panel-right",
    "panel-right-close",
    "pause",
    "pencil",
    "picture-in-picture-2",
    "pin",
    "play",
    "plug",
    "plus",
    "power",
    "puzzle",
    "radar",
    "radio-tower",
    "refresh-cw",
    "rocket",
    "rotate-ccw",
    "router",
    "rows",
    "rss",
    "save",
    "scan-search",
    "scroll-text",
    "search",
    "send",
    "server",
    "settings",
    "settings-2",
    "shield-check",
    "shield-half",
    "shield-x",
    "sparkles",
    "square-pen",
    "square-plus",
    "square-terminal",
    "sun",
    "sun-moon",
    "sunrise",
    "table-2",
    "tag",
    "text-search",
    "timer",
    "toggle-right",
    "trash",
    "triangle-alert",
    "trophy",
    "type",
    "undo-2",
    "unplug",
    "upload",
    "user-plus",
    "user-x",
    "users",
    "wifi-off",
    "wrench",
    "x",
];
