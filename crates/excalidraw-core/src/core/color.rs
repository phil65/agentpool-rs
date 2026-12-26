use crate::types::Theme;

pub fn is_transparent(color: &str) -> bool {
    color == "transparent" || color == "none" || color.is_empty()
}

/// The colour names of CSS, each followed by its value.
const NAMED_COLORS: &str = "\
    aliceblue f0f8ff antiquewhite faebd7 aqua 00ffff aquamarine 7fffd4 azure f0ffff beige f5f5dc \
    bisque ffe4c4 black 000000 blanchedalmond ffebcd blue 0000ff blueviolet 8a2be2 brown a52a2a \
    burlywood deb887 cadetblue 5f9ea0 chartreuse 7fff00 chocolate d2691e coral ff7f50 \
    cornflowerblue 6495ed cornsilk fff8dc crimson dc143c cyan 00ffff darkblue 00008b \
    darkcyan 008b8b darkgoldenrod b8860b darkgray a9a9a9 darkgreen 006400 darkgrey a9a9a9 \
    darkkhaki bdb76b darkmagenta 8b008b darkolivegreen 556b2f darkorange ff8c00 \
    darkorchid 9932cc darkred 8b0000 darksalmon e9967a darkseagreen 8fbc8f darkslateblue 483d8b \
    darkslategray 2f4f4f darkslategrey 2f4f4f darkturquoise 00ced1 darkviolet 9400d3 \
    deeppink ff1493 deepskyblue 00bfff dimgray 696969 dimgrey 696969 dodgerblue 1e90ff \
    firebrick b22222 floralwhite fffaf0 forestgreen 228b22 fuchsia ff00ff gainsboro dcdcdc \
    ghostwhite f8f8ff gold ffd700 goldenrod daa520 gray 808080 green 008000 greenyellow adff2f \
    grey 808080 honeydew f0fff0 hotpink ff69b4 indianred cd5c5c indigo 4b0082 ivory fffff0 \
    khaki f0e68c lavender e6e6fa lavenderblush fff0f5 lawngreen 7cfc00 lemonchiffon fffacd \
    lightblue add8e6 lightcoral f08080 lightcyan e0ffff lightgoldenrodyellow fafad2 \
    lightgray d3d3d3 lightgreen 90ee90 lightgrey d3d3d3 lightpink ffb6c1 lightsalmon ffa07a \
    lightseagreen 20b2aa lightskyblue 87cefa lightslategray 778899 lightslategrey 778899 \
    lightsteelblue b0c4de lightyellow ffffe0 lime 00ff00 limegreen 32cd32 linen faf0e6 \
    magenta ff00ff maroon 800000 mediumaquamarine 66cdaa mediumblue 0000cd mediumorchid ba55d3 \
    mediumpurple 9370db mediumseagreen 3cb371 mediumslateblue 7b68ee mediumspringgreen 00fa9a \
    mediumturquoise 48d1cc mediumvioletred c71585 midnightblue 191970 mintcream f5fffa \
    mistyrose ffe4e1 moccasin ffe4b5 navajowhite ffdead navy 000080 oldlace fdf5e6 olive 808000 \
    olivedrab 6b8e23 orange ffa500 orangered ff4500 orchid da70d6 palegoldenrod eee8aa \
    palegreen 98fb98 paleturquoise afeeee palevioletred db7093 papayawhip ffefd5 \
    peachpuff ffdab9 peru cd853f pink ffc0cb plum dda0dd powderblue b0e0e6 purple 800080 \
    rebeccapurple 663399 red ff0000 rosybrown bc8f8f royalblue 4169e1 saddlebrown 8b4513 \
    salmon fa8072 sandybrown f4a460 seagreen 2e8b57 seashell fff5ee sienna a0522d silver c0c0c0 \
    skyblue 87ceeb slateblue 6a5acd slategray 708090 slategrey 708090 snow fffafa \
    springgreen 00ff7f steelblue 4682b4 tan d2b48c teal 008080 thistle d8bfd8 tomato ff6347 \
    turquoise 40e0d0 violet ee82ee wheat f5deb3 white ffffff whitesmoke f5f5f5 yellow ffff00 \
    yellowgreen 9acd32";

/// Red, green, blue and opacity of a colour as Excalidraw takes it: `#rgb`, `#rgba`, `#rrggbb` or
/// `#rrggbbaa` (the `#` may be missing), a CSS colour name or `transparent`; `None` for any other
/// text.
pub fn parse_color(color: &str) -> Option<[u8; 4]> {
    if is_transparent(color) {
        return Some([0; 4]);
    }
    let mut words = NAMED_COLORS.split_ascii_whitespace();
    let hex = std::iter::from_fn(|| Some((words.next()?, words.next()?)))
        .find(|(name, _)| name.eq_ignore_ascii_case(color))
        .map_or(color.trim_start_matches('#'), |(_, value)| value);
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let value = u32::from_str_radix(hex, 16).ok()?;
    let doubled = |shift: u32| ((value >> shift) & 0xf) as u8 * 0x11;
    match hex.len() {
        3 => Some([doubled(8), doubled(4), doubled(0), 0xff]),
        4 => Some([doubled(12), doubled(8), doubled(4), doubled(0)]),
        6 => Some([(value >> 16) as u8, (value >> 8) as u8, value as u8, 0xff]),
        8 => Some(value.to_be_bytes()),
        _ => None,
    }
}

pub fn is_dark_color(color: &str) -> bool {
    let Some([r, g, b, _]) = parse_color(color).filter(|_| !is_transparent(color)) else {
        return false;
    };
    let luminance = 0.2126 * f64::from(r) + 0.7152 * f64::from(g) + 0.0722 * f64::from(b);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_values_and_names_are_colours() {
        for (text, color) in [
            ("#1e90ff", [0x1e, 0x90, 0xff, 0xff]),
            ("1E90FF", [0x1e, 0x90, 0xff, 0xff]),
            ("#fa0", [0xff, 0xaa, 0x00, 0xff]),
            ("#fa08", [0xff, 0xaa, 0x00, 0x88]),
            ("#1e90ff80", [0x1e, 0x90, 0xff, 0x80]),
            ("808080", [0x80, 0x80, 0x80, 0xff]),
            ("Red", [0xff, 0x00, 0x00, 0xff]),
            ("yellowgreen", [0x9a, 0xcd, 0x32, 0xff]),
            ("transparent", [0; 4]),
        ] {
            assert_eq!(parse_color(text), Some(color), "{text}");
        }
        assert!(is_dark_color("#000"));
        assert!(!is_dark_color("white"));
    }

    #[test]
    fn text_that_is_no_colour_is_neither_parsed_nor_a_panic() {
        // Six bytes each, some with a letter across the borders of the channels.
        for text in [
            "#café!",
            "#aübcd",
            "#ééé",
            "#日本",
            "#+1+2+3",
            "#xyzxyz",
            "#",
            "#12345",
            "#123456789",
            "no colour",
        ] {
            assert_eq!(parse_color(text), None, "{text}");
            assert!(!is_dark_color(text), "{text}");
        }
        assert!(is_dark_color("#1e1e1e"));
        assert!(!is_dark_color("#ffffff"));
        assert!(!is_dark_color("transparent"));
    }
}
