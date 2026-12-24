//! Design tokens: every colour, spacing and type size used by the app lives here.
//! One dark theme. One accent colour (focus and active item only). Green, amber
//! and red mean server health and nothing else.

use gpui_kit::{Hsla, Pixels, Rgba, px, rgb, rgba};

// ---- Surfaces (dark, separated by slight shade changes rather than borders) ----
pub const BG_APP: u32 = 0x181b22; // window / title bar
pub const BG_SIDEBAR: u32 = 0x1d2129;
pub const BG_TERMINAL: u32 = 0x1a1d24;
pub const BG_ELEVATED: u32 = 0x262b35; // cards, prompts, inputs
pub const BG_HOVER: u32 = 0x2a303b;
pub const BG_ACTIVE: u32 = 0x323947;
pub const HAIRLINE: u32 = 0x2d3340; // used sparingly, never heavy

// ---- Text ----
pub const TEXT: u32 = 0xe6e9f0;
pub const TEXT_MUTED: u32 = 0x9aa2b4;
pub const TEXT_FAINT: u32 = 0x6e768a;

// ---- Accent (focus and active item only) ----
pub const ACCENT: u32 = 0x7c9cff;
pub const ACCENT_SOFT: u32 = 0x7c9cff; // used with alpha, see accent_soft()

// ---- Health (server state only) ----
pub const OK: u32 = 0x4ade80;
pub const WARN: u32 = 0xfbbf24;
pub const BAD: u32 = 0xf87171;

// ---- Spacing scale ----
pub const SP_1: Pixels = px(4.);
pub const SP_2: Pixels = px(8.);
pub const SP_3: Pixels = px(12.);
pub const SP_4: Pixels = px(16.);
pub const SP_6: Pixels = px(24.);

// ---- Sizes ----
pub const SIDEBAR_W: Pixels = px(248.);
pub const STATUS_H: Pixels = px(24.);
pub const RADIUS: Pixels = px(8.);
pub const RADIUS_SM: Pixels = px(6.);

// ---- Type ----
pub const UI_FONT: &str = if cfg!(windows) { "Segoe UI Variable Text" } else { ".SystemUIFont" };
pub const MONO_FONT: &str = "Cascadia Mono";
pub const TEXT_XS: Pixels = px(11.);
pub const TEXT_SM: Pixels = px(12.5);
pub const TEXT_MD: Pixels = px(13.5);
pub const TEXT_LG: Pixels = px(18.);
pub const TERM_FONT_SIZE: Pixels = px(14.);
pub const TERM_LINE_HEIGHT: f32 = 1.25;
pub const TERM_PADDING: Pixels = px(10.);

pub fn c(hex: u32) -> Rgba {
    rgb(hex)
}

pub fn accent_soft() -> Rgba {
    rgba((ACCENT_SOFT << 8) | 0x26)
}

pub fn hsla(hex: u32) -> Hsla {
    rgb(hex).into()
}

// ---- Terminal palette (xterm 16 colours, tuned for the dark background) ----
pub const TERM_FG: u32 = 0xd8dde8;
pub const TERM_BG: u32 = BG_TERMINAL;
pub const TERM_CURSOR: u32 = 0xe6e9f0;
pub const TERM_SELECTION: u32 = 0x37446b;

pub const ANSI_16: [u32; 16] = [
    0x2e3440, // black
    0xf07178, // red
    0x9ece6a, // green
    0xe0af68, // yellow
    0x7aa2f7, // blue
    0xbb9af7, // magenta
    0x7dcfff, // cyan
    0xc0caf5, // white
    0x636b80, // bright black
    0xff8b92, // bright red
    0xb9f27c, // bright green
    0xffc777, // bright yellow
    0x9bb8ff, // bright blue
    0xd4b6ff, // bright magenta
    0xa4e2ff, // bright cyan
    0xeef1fa, // bright white
];

/// The standard xterm 256-colour table, with the first 16 replaced by ANSI_16.
pub fn xterm_256() -> [u32; 256] {
    let mut t = [0u32; 256];
    t[..16].copy_from_slice(&ANSI_16);
    let steps = [0u32, 95, 135, 175, 215, 255];
    for i in 0..216 {
        let r = steps[i / 36];
        let g = steps[(i / 6) % 6];
        let b = steps[i % 6];
        t[16 + i] = (r << 16) | (g << 8) | b;
    }
    for i in 0..24 {
        let v = 8 + 10 * i as u32;
        t[232 + i] = (v << 16) | (v << 8) | v;
    }
    t
}
