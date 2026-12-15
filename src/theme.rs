use std::collections::HashMap;
use std::env;
use std::fs;
use std::path::PathBuf;

use ratatui::prelude::*;

pub const DEFAULT_THEME_NAME: &str = "catppuccin";
pub const MATUGEN_THEME_NAME: &str = "matugen";

pub const THEME_NAMES: &[&str] = &[
    "catppuccin",
    "catppuccin-latte",
    "ethereal",
    "everforest",
    "flexoki-light",
    "gruvbox",
    "hackerman",
    "kanagawa",
    "matte-black",
    "miasma",
    "nord",
    "osaka-jade",
    "ristretto",
    "rose-pine",
    "tokyo-night",
    "vantablack",
    MATUGEN_THEME_NAME,
];

#[derive(Clone, Copy)]
pub struct Theme {
    pub charge: Color,
    pub power: Color,
    pub temp: Color,
    pub voltage: Color,
    pub border: Color,
    pub text: Color,
    pub dim: Color,
    pub charging: Color,
    pub online: Color,
    pub bg: Color,
    pub stripe: Color,
}

type Rgb = (u8, u8, u8);

const MATUGEN_THEME_ENV: &str = "ASAHI_BATTERY_TUI_THEME_FILE";
const MATUGEN_THEME_PATHS: &[&str] = &[
    ".local/share/color-schemes/DankMatugen.colors",
    ".config/qt5ct/colors/matugen.conf",
    ".config/qt6ct/colors/matugen.conf",
];

pub fn is_dynamic_theme_name(name: &str) -> bool {
    name == MATUGEN_THEME_NAME
}

fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

fn mix_rgb(a: Rgb, b: Rgb, ratio: f32) -> Rgb {
    let blend = |lhs: u8, rhs: u8| -> u8 {
        let value = lhs as f32 + (rhs as f32 - lhs as f32) * ratio;
        value.round().clamp(0.0, 255.0) as u8
    };
    (blend(a.0, b.0), blend(a.1, b.1), blend(a.2, b.2))
}

fn home_relative(path: &str) -> Option<PathBuf> {
    env::var_os("HOME").map(|home| PathBuf::from(home).join(path))
}

fn parse_rgb_triplet(value: &str) -> Option<Rgb> {
    let mut parts = value.split(',').map(str::trim);
    let r = parts.next()?.parse().ok()?;
    let g = parts.next()?.parse().ok()?;
    let b = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((r, g, b))
}

fn parse_ini_rgb_map(contents: &str) -> HashMap<String, HashMap<String, Rgb>> {
    let mut sections: HashMap<String, HashMap<String, Rgb>> = HashMap::new();
    let mut current_section: Option<String> = None;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current_section = Some(line[1..line.len() - 1].to_string());
            continue;
        }

        let Some(section) = current_section.as_ref() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let Some(rgb) = parse_rgb_triplet(value.trim()) else {
            continue;
        };

        sections
            .entry(section.clone())
            .or_default()
            .insert(key.trim().to_string(), rgb);
    }

    sections
}

fn ini_rgb(
    sections: &HashMap<String, HashMap<String, Rgb>>,
    section: &str,
    key: &str,
) -> Option<Rgb> {
    sections
        .get(section)
        .and_then(|values| values.get(key))
        .copied()
}

fn theme_from_kde_scheme(contents: &str) -> Option<Theme> {
    let sections = parse_ini_rgb_map(contents);

    let bg = ini_rgb(&sections, "Colors:Window", "BackgroundNormal")?;
    let text = ini_rgb(&sections, "Colors:Window", "ForegroundNormal")?;
    let border = ini_rgb(&sections, "Colors:Window", "DecorationFocus")
        .or_else(|| ini_rgb(&sections, "Colors:Selection", "BackgroundNormal"))?;

    let stripe = ini_rgb(&sections, "Colors:View", "BackgroundAlternate")
        .filter(|&value| value != bg)
        .unwrap_or_else(|| mix_rgb(bg, text, 0.08));

    let dim = ini_rgb(&sections, "Colors:Window", "ForegroundInactive")
        .map(|value| mix_rgb(value, bg, 0.35))
        .unwrap_or_else(|| mix_rgb(text, bg, 0.5));

    let charge = ini_rgb(&sections, "Colors:Selection", "BackgroundNormal")
        .or_else(|| ini_rgb(&sections, "Colors:Button", "ForegroundActive"))
        .unwrap_or(border);
    let power = ini_rgb(&sections, "Colors:Button", "ForegroundNeutral").unwrap_or(charge);
    let temp = ini_rgb(&sections, "Colors:Button", "ForegroundNegative").unwrap_or(power);
    let voltage = ini_rgb(&sections, "Colors:Button", "ForegroundLink").unwrap_or(border);
    let charging = ini_rgb(&sections, "Colors:Button", "ForegroundPositive").unwrap_or(charge);

    Some(Theme {
        charge: rgb(charge.0, charge.1, charge.2),
        power: rgb(power.0, power.1, power.2),
        temp: rgb(temp.0, temp.1, temp.2),
        voltage: rgb(voltage.0, voltage.1, voltage.2),
        border: rgb(border.0, border.1, border.2),
        text: rgb(text.0, text.1, text.2),
        dim: rgb(dim.0, dim.1, dim.2),
        charging: rgb(charging.0, charging.1, charging.2),
        online: rgb(charging.0, charging.1, charging.2),
        bg: rgb(bg.0, bg.1, bg.2),
        stripe: rgb(stripe.0, stripe.1, stripe.2),
    })
}

fn matugen_theme_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(path) = env::var_os(MATUGEN_THEME_ENV) {
        paths.push(PathBuf::from(path));
    }
    for path in MATUGEN_THEME_PATHS {
        if let Some(expanded) = home_relative(path) {
            paths.push(expanded);
        }
    }
    paths
}

fn load_matugen_theme() -> Option<Theme> {
    for path in matugen_theme_paths() {
        let Ok(contents) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(theme) = theme_from_kde_scheme(&contents) {
            return Some(theme);
        }
    }
    None
}

// All themes sourced from Omarchy colors.toml.
// charge=color2, power=color3, temp=color1, voltage=color6,
// border=accent, text=foreground, dim=color8, charging/online=color10,
// bg=background, stripe=color0 (surface for zebra rows)
impl Theme {
    pub fn from_name(name: &str) -> Self {
        match name {
            MATUGEN_THEME_NAME => {
                load_matugen_theme().unwrap_or_else(|| Self::from_name(DEFAULT_THEME_NAME))
            }
            "catppuccin" => Self {
                charge: Color::Rgb(0xa6, 0xe3, 0xa1),   // color2  #a6e3a1
                power: Color::Rgb(0xf9, 0xe2, 0xaf),    // color3  #f9e2af
                temp: Color::Rgb(0xf3, 0x8b, 0xa8),     // color1  #f38ba8
                voltage: Color::Rgb(0x94, 0xe2, 0xd5),  // color6  #94e2d5
                border: Color::Rgb(0x89, 0xb4, 0xfa),   // accent  #89b4fa
                text: Color::Rgb(0xcd, 0xd6, 0xf4),     // fg      #cdd6f4
                dim: Color::Rgb(0x58, 0x5b, 0x70),      // color8  #585b70
                charging: Color::Rgb(0xa6, 0xe3, 0xa1), // color10 #a6e3a1
                online: Color::Rgb(0xa6, 0xe3, 0xa1),   // color10 #a6e3a1
                bg: Color::Rgb(0x1e, 0x1e, 0x2e),       // bg      #1e1e2e
                stripe: Color::Rgb(0x45, 0x47, 0x5a),   // color0  #45475a
            },
            "catppuccin-latte" => Self {
                charge: Color::Rgb(0x40, 0xa0, 0x2b),   // color2  #40a02b
                power: Color::Rgb(0xdf, 0x8e, 0x1d),    // color3  #df8e1d
                temp: Color::Rgb(0xd2, 0x0f, 0x39),     // color1  #d20f39
                voltage: Color::Rgb(0x17, 0x92, 0x99),  // color6  #179299
                border: Color::Rgb(0x1e, 0x66, 0xf5),   // accent  #1e66f5
                text: Color::Rgb(0x4c, 0x4f, 0x69),     // fg      #4c4f69
                dim: Color::Rgb(0xac, 0xb0, 0xbe),      // color8  #acb0be
                charging: Color::Rgb(0x40, 0xa0, 0x2b), // color10 #40a02b
                online: Color::Rgb(0x40, 0xa0, 0x2b),   // color10 #40a02b
                bg: Color::Rgb(0xef, 0xf1, 0xf5),       // bg      #eff1f5
                stripe: Color::Rgb(0xbc, 0xc0, 0xcc),   // color0  #bcc0cc
            },
            "ethereal" => Self {
                charge: Color::Rgb(0x92, 0xa5, 0x93),   // color2  #92a593
                power: Color::Rgb(0xe9, 0xbb, 0x4f),    // color3  #E9BB4F
                temp: Color::Rgb(0xed, 0x5b, 0x5a),     // color1  #ED5B5A
                voltage: Color::Rgb(0xa3, 0xbf, 0xd1),  // color6  #a3bfd1
                border: Color::Rgb(0x7d, 0x82, 0xd9),   // accent  #7d82d9
                text: Color::Rgb(0xff, 0xce, 0xad),     // fg      #ffcead
                dim: Color::Rgb(0x6d, 0x7d, 0xb6),      // color8  #6d7db6
                charging: Color::Rgb(0xc4, 0xcf, 0xc4), // color10 #c4cfc4
                online: Color::Rgb(0xc4, 0xcf, 0xc4),   // color10 #c4cfc4
                bg: Color::Rgb(0x06, 0x0b, 0x1e),       // bg      #060B1E
                stripe: Color::Rgb(0x12, 0x17, 0x2e),   // color0+offset
            },
            "everforest" => Self {
                charge: Color::Rgb(0xa7, 0xc0, 0x80),   // color2  #a7c080
                power: Color::Rgb(0xdb, 0xbc, 0x7f),    // color3  #dbbc7f
                temp: Color::Rgb(0xe6, 0x7e, 0x80),     // color1  #e67e80
                voltage: Color::Rgb(0x83, 0xc0, 0x92),  // color6  #83c092
                border: Color::Rgb(0x7f, 0xbb, 0xb3),   // accent  #7fbbb3
                text: Color::Rgb(0xd3, 0xc6, 0xaa),     // fg      #d3c6aa
                dim: Color::Rgb(0x47, 0x52, 0x58),      // color8  #475258
                charging: Color::Rgb(0xa7, 0xc0, 0x80), // color10 #a7c080
                online: Color::Rgb(0xa7, 0xc0, 0x80),   // color10 #a7c080
                bg: Color::Rgb(0x2d, 0x35, 0x3b),       // bg      #2d353b
                stripe: Color::Rgb(0x47, 0x52, 0x58),   // color0  #475258
            },
            "flexoki-light" => Self {
                charge: Color::Rgb(0x87, 0x9a, 0x39),   // color2  #879A39
                power: Color::Rgb(0xd0, 0xa2, 0x15),    // color3  #D0A215
                temp: Color::Rgb(0xd1, 0x4d, 0x41),     // color1  #D14D41
                voltage: Color::Rgb(0x3a, 0xa9, 0x9f),  // color6  #3AA99F
                border: Color::Rgb(0x20, 0x5e, 0xa6),   // accent  #205EA6
                text: Color::Rgb(0x10, 0x0f, 0x0f),     // fg      #100F0F
                dim: Color::Rgb(0xb7, 0xb5, 0xac),      // color7  #B7B5AC (adjusted)
                charging: Color::Rgb(0x87, 0x9a, 0x39), // color10 #879A39
                online: Color::Rgb(0x87, 0x9a, 0x39),   // color10 #879A39
                bg: Color::Rgb(0xff, 0xfc, 0xf0),       // bg      #FFFCF0
                stripe: Color::Rgb(0xce, 0xcd, 0xc3),   // selection_bg #CECDC3
            },
            "gruvbox" => Self {
                charge: Color::Rgb(0xa9, 0xb6, 0x65),   // color2  #a9b665
                power: Color::Rgb(0xd8, 0xa6, 0x57),    // color3  #d8a657
                temp: Color::Rgb(0xea, 0x69, 0x62),     // color1  #ea6962
                voltage: Color::Rgb(0x89, 0xb4, 0x82),  // color6  #89b482
                border: Color::Rgb(0x7d, 0xae, 0xa3),   // accent  #7daea3
                text: Color::Rgb(0xd4, 0xbe, 0x98),     // fg      #d4be98
                dim: Color::Rgb(0x66, 0x5c, 0x54),      // bg3     #665c54 (color8 too dark)
                charging: Color::Rgb(0xa9, 0xb6, 0x65), // color10 #a9b665
                online: Color::Rgb(0xa9, 0xb6, 0x65),   // color10 #a9b665
                bg: Color::Rgb(0x28, 0x28, 0x28),       // bg      #282828
                stripe: Color::Rgb(0x3c, 0x38, 0x36),   // color0  #3c3836
            },
            "hackerman" => Self {
                charge: Color::Rgb(0x4f, 0xe8, 0x8f),   // color2  #4fe88f
                power: Color::Rgb(0x50, 0xf7, 0xd4),    // color3  #50f7d4
                temp: Color::Rgb(0x50, 0xf8, 0x72),     // color1  #50f872
                voltage: Color::Rgb(0x7c, 0xf8, 0xf7),  // color6  #7cf8f7
                border: Color::Rgb(0x82, 0xfb, 0x9c),   // accent  #82FB9C
                text: Color::Rgb(0xdd, 0xf7, 0xff),     // fg      #ddf7ff
                dim: Color::Rgb(0x6a, 0x6e, 0x95),      // color8  #6a6e95
                charging: Color::Rgb(0x9c, 0xf7, 0xc2), // color10 #9cf7c2
                online: Color::Rgb(0x9c, 0xf7, 0xc2),   // color10 #9cf7c2
                bg: Color::Rgb(0x0b, 0x0c, 0x16),       // bg      #0B0C16
                stripe: Color::Rgb(0x17, 0x18, 0x26),   // color0+offset
            },
            "kanagawa" => Self {
                charge: Color::Rgb(0x76, 0x94, 0x6a),   // color2  #76946a
                power: Color::Rgb(0xc0, 0xa3, 0x6e),    // color3  #c0a36e
                temp: Color::Rgb(0xc3, 0x40, 0x43),     // color1  #c34043
                voltage: Color::Rgb(0x6a, 0x95, 0x89),  // color6  #6a9589
                border: Color::Rgb(0x7e, 0x9c, 0xd8),   // accent  #7e9cd8
                text: Color::Rgb(0xdc, 0xd7, 0xba),     // fg      #dcd7ba
                dim: Color::Rgb(0x72, 0x71, 0x69),      // color8  #727169
                charging: Color::Rgb(0x98, 0xbb, 0x6c), // color10 #98bb6c
                online: Color::Rgb(0x98, 0xbb, 0x6c),   // color10 #98bb6c
                bg: Color::Rgb(0x1f, 0x1f, 0x28),       // bg      #1f1f28
                stripe: Color::Rgb(0x09, 0x06, 0x18),   // color0  #090618
            },
            "matte-black" => Self {
                charge: Color::Rgb(0xff, 0xc1, 0x07),   // color2  #FFC107
                power: Color::Rgb(0xb9, 0x1c, 0x1c),    // color3  #b91c1c
                temp: Color::Rgb(0xd3, 0x5f, 0x5f),     // color1  #D35F5F
                voltage: Color::Rgb(0xbe, 0xbe, 0xbe),  // color6  #bebebe
                border: Color::Rgb(0xe6, 0x8e, 0x0d),   // accent  #e68e0d
                text: Color::Rgb(0xbe, 0xbe, 0xbe),     // fg      #bebebe
                dim: Color::Rgb(0x8a, 0x8a, 0x8d),      // color8  #8a8a8d
                charging: Color::Rgb(0xff, 0xc1, 0x07), // color10 #FFC107
                online: Color::Rgb(0xff, 0xc1, 0x07),   // color10 #FFC107
                bg: Color::Rgb(0x12, 0x12, 0x12),       // bg      #121212
                stripe: Color::Rgb(0x33, 0x33, 0x33),   // color0  #333333
            },
            "miasma" => Self {
                charge: Color::Rgb(0x5f, 0x87, 0x5f),   // color2  #5f875f
                power: Color::Rgb(0xb3, 0x6d, 0x43),    // color3  #b36d43
                temp: Color::Rgb(0x68, 0x57, 0x42),     // color1  #685742
                voltage: Color::Rgb(0xc9, 0xa5, 0x54),  // color6  #c9a554
                border: Color::Rgb(0x78, 0x82, 0x4b),   // accent  #78824b
                text: Color::Rgb(0xc2, 0xc2, 0xb0),     // fg      #c2c2b0
                dim: Color::Rgb(0x66, 0x66, 0x66),      // color8  #666666
                charging: Color::Rgb(0x5f, 0x87, 0x5f), // color10 #5f875f
                online: Color::Rgb(0x5f, 0x87, 0x5f),   // color10 #5f875f
                bg: Color::Rgb(0x22, 0x22, 0x22),       // bg      #222222
                stripe: Color::Rgb(0x00, 0x00, 0x00),   // color0  #000000
            },
            "nord" => Self {
                charge: Color::Rgb(0xa3, 0xbe, 0x8c),   // color2  #a3be8c
                power: Color::Rgb(0xeb, 0xcb, 0x8b),    // color3  #ebcb8b
                temp: Color::Rgb(0xbf, 0x61, 0x6a),     // color1  #bf616a
                voltage: Color::Rgb(0x88, 0xc0, 0xd0),  // color6  #88c0d0
                border: Color::Rgb(0x81, 0xa1, 0xc1),   // accent  #81a1c1
                text: Color::Rgb(0xd8, 0xde, 0xe9),     // fg      #d8dee9
                dim: Color::Rgb(0x4c, 0x56, 0x6a),      // color8  #4c566a
                charging: Color::Rgb(0xa3, 0xbe, 0x8c), // color10 #a3be8c
                online: Color::Rgb(0xa3, 0xbe, 0x8c),   // color10 #a3be8c
                bg: Color::Rgb(0x2e, 0x34, 0x40),       // bg      #2e3440
                stripe: Color::Rgb(0x3b, 0x42, 0x52),   // color0  #3b4252
            },
            "osaka-jade" => Self {
                charge: Color::Rgb(0x54, 0x9e, 0x6a),   // color2  #549e6a
                power: Color::Rgb(0x45, 0x94, 0x51),    // color3  #459451
                temp: Color::Rgb(0xff, 0x53, 0x45),     // color1  #FF5345
                voltage: Color::Rgb(0x2d, 0xd5, 0xb7),  // color6  #2DD5B7
                border: Color::Rgb(0x50, 0x94, 0x75),   // accent  #509475
                text: Color::Rgb(0xc1, 0xc4, 0x97),     // fg      #C1C497
                dim: Color::Rgb(0x53, 0x68, 0x5b),      // color8  #53685B
                charging: Color::Rgb(0x63, 0xb0, 0x7a), // color10 #63b07a
                online: Color::Rgb(0x63, 0xb0, 0x7a),   // color10 #63b07a
                bg: Color::Rgb(0x11, 0x1c, 0x18),       // bg      #111c18
                stripe: Color::Rgb(0x23, 0x37, 0x2b),   // color0  #23372B
            },
            "ristretto" => Self {
                charge: Color::Rgb(0xad, 0xda, 0x78),   // color2  #adda78
                power: Color::Rgb(0xf9, 0xcc, 0x6c),    // color3  #f9cc6c
                temp: Color::Rgb(0xfd, 0x68, 0x83),     // color1  #fd6883
                voltage: Color::Rgb(0x85, 0xda, 0xcc),  // color6  #85dacc
                border: Color::Rgb(0xf3, 0x8d, 0x70),   // accent  #f38d70
                text: Color::Rgb(0xe6, 0xd9, 0xdb),     // fg      #e6d9db
                dim: Color::Rgb(0x94, 0x8a, 0x8b),      // color8  #948a8b
                charging: Color::Rgb(0xc8, 0xe2, 0x92), // color10 #c8e292
                online: Color::Rgb(0xc8, 0xe2, 0x92),   // color10 #c8e292
                bg: Color::Rgb(0x2c, 0x25, 0x25),       // bg      #2c2525
                stripe: Color::Rgb(0x72, 0x69, 0x6a),   // color0  #72696a
            },
            "rose-pine" => Self {
                charge: Color::Rgb(0x28, 0x69, 0x83),   // color2  #286983
                power: Color::Rgb(0xea, 0x9d, 0x34),    // color3  #ea9d34
                temp: Color::Rgb(0xb4, 0x63, 0x7a),     // color1  #b4637a
                voltage: Color::Rgb(0xd7, 0x82, 0x7e),  // color6  #d7827e
                border: Color::Rgb(0x56, 0x94, 0x9f),   // accent  #56949f
                text: Color::Rgb(0x57, 0x52, 0x79),     // fg      #575279
                dim: Color::Rgb(0x98, 0x93, 0xa5),      // color8  #9893a5
                charging: Color::Rgb(0x28, 0x69, 0x83), // color10 #286983
                online: Color::Rgb(0x28, 0x69, 0x83),   // color10 #286983
                bg: Color::Rgb(0xfa, 0xf4, 0xed),       // bg      #faf4ed
                stripe: Color::Rgb(0xf2, 0xe9, 0xe1),   // color0  #f2e9e1
            },
            "tokyo-night" => Self {
                charge: Color::Rgb(0x9e, 0xce, 0x6a),   // color2  #9ece6a
                power: Color::Rgb(0xe0, 0xaf, 0x68),    // color3  #e0af68
                temp: Color::Rgb(0xf7, 0x76, 0x8e),     // color1  #f7768e
                voltage: Color::Rgb(0x44, 0x9d, 0xab),  // color6  #449dab
                border: Color::Rgb(0x7a, 0xa2, 0xf7),   // accent  #7aa2f7
                text: Color::Rgb(0xa9, 0xb1, 0xd6),     // fg      #a9b1d6
                dim: Color::Rgb(0x44, 0x4b, 0x6a),      // color8  #444b6a
                charging: Color::Rgb(0xb9, 0xf2, 0x7c), // color10 #b9f27c
                online: Color::Rgb(0xb9, 0xf2, 0x7c),   // color10 #b9f27c
                bg: Color::Rgb(0x1a, 0x1b, 0x26),       // bg      #1a1b26
                stripe: Color::Rgb(0x32, 0x34, 0x4a),   // color0  #32344a
            },
            "vantablack" => Self {
                charge: Color::Rgb(0xb6, 0xb6, 0xb6),   // color2  #b6b6b6
                power: Color::Rgb(0xce, 0xce, 0xce),    // color3  #cecece
                temp: Color::Rgb(0xa4, 0xa4, 0xa4),     // color1  #a4a4a4
                voltage: Color::Rgb(0xb0, 0xb0, 0xb0),  // color6  #b0b0b0
                border: Color::Rgb(0x8d, 0x8d, 0x8d),   // accent  #8d8d8d
                text: Color::Rgb(0xff, 0xff, 0xff),     // fg      #ffffff
                dim: Color::Rgb(0x5a, 0x5a, 0x5a),      // subdued gray
                charging: Color::Rgb(0xb6, 0xb6, 0xb6), // color10 #b6b6b6
                online: Color::Rgb(0xb6, 0xb6, 0xb6),   // color10 #b6b6b6
                bg: Color::Rgb(0x0d, 0x0d, 0x0d),       // bg      #0d0d0d
                stripe: Color::Rgb(0x1a, 0x1a, 0x1a),   // color0+offset
            },
            // Default to catppuccin
            _ => Self::from_name(DEFAULT_THEME_NAME),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn as_rgb(color: Color) -> Rgb {
        match color {
            Color::Rgb(r, g, b) => (r, g, b),
            other => panic!("expected rgb color, got {other:?}"),
        }
    }

    #[test]
    fn parses_kde_scheme_into_theme() {
        let theme = theme_from_kde_scheme(
            r#"
[Colors:Button]
ForegroundLink=229,186,216
ForegroundNegative=255,180,171
ForegroundNeutral=195,197,221
ForegroundPositive=34,197,94

[Colors:Selection]
BackgroundNormal=186,195,255

[Colors:View]
BackgroundAlternate=27,27,33

[Colors:Window]
BackgroundNormal=18,19,24
DecorationFocus=80,91,146
ForegroundInactive=198,197,208
ForegroundNormal=227,225,233
"#,
        )
        .unwrap();

        assert_eq!(as_rgb(theme.bg), (18, 19, 24));
        assert_eq!(as_rgb(theme.text), (227, 225, 233));
        assert_eq!(as_rgb(theme.border), (80, 91, 146));
        assert_eq!(as_rgb(theme.charge), (186, 195, 255));
        assert_eq!(as_rgb(theme.power), (195, 197, 221));
        assert_eq!(as_rgb(theme.temp), (255, 180, 171));
        assert_eq!(as_rgb(theme.voltage), (229, 186, 216));
        assert_eq!(as_rgb(theme.charging), (34, 197, 94));
        assert_eq!(as_rgb(theme.online), (34, 197, 94));
        assert_eq!(as_rgb(theme.stripe), (27, 27, 33));
    }

    #[test]
    fn derives_dim_and_stripe_when_scheme_lacks_them() {
        let theme = theme_from_kde_scheme(
            r#"
[Colors:Button]
ForegroundNeutral=195,197,221

[Colors:Selection]
BackgroundNormal=186,195,255

[Colors:Window]
BackgroundNormal=18,19,24
DecorationFocus=80,91,146
ForegroundNormal=227,225,233
"#,
        )
        .unwrap();

        assert_ne!(as_rgb(theme.dim), as_rgb(theme.text));
        assert_ne!(as_rgb(theme.stripe), as_rgb(theme.bg));
    }
}
