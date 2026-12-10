use crate::types::Theme;

pub fn is_transparent(color: &str) -> bool {
    color == "transparent" || color == "none" || color.is_empty()
}

pub fn is_dark_color(hex: &str) -> bool {
    let hex = hex.trim_start_matches('#');
    if hex.len() != 6 {
        return false;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).unwrap_or(255) as f64;
    let g = u8::from_str_radix(&hex[2..4], 16).unwrap_or(255) as f64;
    let b = u8::from_str_radix(&hex[4..6], 16).unwrap_or(255) as f64;
    let luminance = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    luminance < 140.0
}

pub fn contrast_text_color(bg: &str) -> &'static str {
    if is_transparent(bg) {
        return "#1e1e1e";
    }
    if is_dark_color(bg) {
        "#ffffff"
    } else {
        "#1e1e1e"
    }
}

pub fn default_stroke_color(theme: Theme) -> &'static str {
    match theme {
        Theme::Light => "#1e1e1e",
        Theme::Dark => "#e0e0e0",
    }
}

pub fn default_background_color(_theme: Theme) -> &'static str {
    "transparent"
}

const DARK_MODE_INVERT_PERCENT: f64 = 93.0;
const DARK_MODE_HUE_ROTATE_DEGREES: f64 = 180.0;

/// Upstream darkens exports with the CSS filter `invert(93%) hue-rotate(180deg)`
/// rather than swapping palettes, so a yellow sticky note comes out dark olive
/// and a white background comes out #121212. Replicating the same maths keeps our
/// SVG and PNG pixel-identical to theirs.
pub fn dark_mode_color(r: u8, g: u8, b: u8) -> (u8, u8, u8) {
    let percent = DARK_MODE_INVERT_PERCENT / 100.0;
    let invert = |channel: f64| {
        (channel * (1.0 - percent) + (255.0 - channel) * percent)
            .round()
            .clamp(0.0, 255.0)
    };
    let (r, g, b) = (
        invert(r as f64) / 255.0,
        invert(g as f64) / 255.0,
        invert(b as f64) / 255.0,
    );

    let radians = DARK_MODE_HUE_ROTATE_DEGREES.to_radians();
    let (cos, sin) = (radians.cos(), radians.sin());
    let m = [
        0.213 + cos * 0.787 - sin * 0.213,
        0.715 - cos * 0.715 - sin * 0.715,
        0.072 - cos * 0.072 + sin * 0.928,
        0.213 - cos * 0.213 + sin * 0.143,
        0.715 + cos * 0.285 + sin * 0.140,
        0.072 - cos * 0.072 - sin * 0.283,
        0.213 - cos * 0.213 - sin * 0.787,
        0.715 - cos * 0.715 + sin * 0.715,
        0.072 + cos * 0.928 + sin * 0.072,
    ];
    let channel = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    (
        channel(r * m[0] + g * m[1] + b * m[2]),
        channel(r * m[3] + g * m[4] + b * m[5]),
        channel(r * m[6] + g * m[7] + b * m[8]),
    )
}
