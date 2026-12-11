use ratatui::style::Color;
use std::collections::HashMap;

pub type Rgb = (u8, u8, u8);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorDepth {
    Default,
    Ansi,
    Indexed,
    TrueColor,
}

impl ColorDepth {
    pub fn detect(term: &str, colorterm: &str, no_color: bool) -> Self {
        if no_color || term == "dumb" {
            Self::Default
        } else if matches!(
            colorterm.to_ascii_lowercase().as_str(),
            "truecolor" | "24bit"
        ) || term.ends_with("-direct")
            || term.ends_with("-truecolor")
        {
            Self::TrueColor
        } else if term.ends_with("-256color")
            || matches!(term, "xterm-kitty" | "alacritty" | "foot" | "foot-extra")
        {
            Self::Indexed
        } else if term.is_empty() {
            Self::Default
        } else {
            Self::Ansi
        }
    }
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub accent: Color,
    pub user_text: Color,
    pub assistant_text: Color,
    pub tool_name: Color,
    pub tool_ok: Color,
    pub tool_denied: Color,
    pub code_bg: Color,
    pub border: Color,
    pub muted: Color,
    pub bg: Color,
    pub fg: Color,
    pub thinking_header: Color,
    pub thinking_text: Color,
    pub thinking_border: Color,
    /// Messages waiting to be sent (queued or "send now").
    pub queued: Color,
}

impl Theme {
    pub fn dark() -> Self {
        let fg = Color::Rgb(229, 231, 235);
        Self {
            accent: Color::Rgb(177, 185, 249),
            user_text: fg,
            assistant_text: fg,
            tool_name: Color::Rgb(192, 132, 252),
            tool_ok: Color::Rgb(78, 186, 101),
            tool_denied: Color::Rgb(255, 107, 128),
            code_bg: Color::Rgb(22, 28, 40),
            border: Color::Rgb(136, 136, 136),
            muted: Color::Rgb(153, 153, 153),
            bg: Color::Rgb(30, 38, 55),
            fg,
            thinking_header: Color::Rgb(251, 191, 36),
            thinking_text: Color::Rgb(180, 180, 180),
            thinking_border: Color::Rgb(251, 191, 36),
            queued: Color::Rgb(125, 211, 252),
        }
    }

    pub fn light() -> Self {
        let fg = Color::Rgb(31, 41, 55);
        Self {
            accent: Color::Rgb(87, 105, 247),
            user_text: fg,
            assistant_text: fg,
            tool_name: Color::Rgb(124, 58, 237),
            tool_ok: Color::Rgb(44, 122, 57),
            tool_denied: Color::Rgb(171, 43, 63),
            code_bg: Color::Rgb(249, 250, 251),
            border: Color::Rgb(153, 153, 153),
            muted: Color::Rgb(102, 102, 102),
            bg: Color::Rgb(250, 250, 250),
            fg,
            thinking_header: Color::Rgb(217, 119, 6),
            thinking_text: Color::Rgb(87, 87, 87),
            thinking_border: Color::Rgb(217, 119, 6),
            queued: Color::Rgb(2, 132, 199),
        }
    }

    pub fn from_config(preset: &str, overrides: &HashMap<String, String>) -> Self {
        let mut theme = Self::preset(preset, false);
        for (name, color) in theme.colors() {
            if let Some(custom) = overrides.get(name).and_then(|value| parse_hex(value)) {
                *color = custom;
            }
        }
        theme
    }

    pub fn for_terminal(
        preset: &str,
        overrides: &HashMap<String, String>,
        depth: ColorDepth,
        terminal_bg: Option<Rgb>,
        light_hint: Option<bool>,
    ) -> Self {
        let primary_text = |name| matches!(name, "fg" | "user_text" | "assistant_text");
        let custom_color = |name| {
            overrides
                .get(name)
                .and_then(|value| parse_hex(value))
                .or_else(|| {
                    if primary_text(name) {
                        overrides.get("fg").and_then(|value| parse_hex(value))
                    } else {
                        None
                    }
                })
        };
        let custom_bg = custom_color("bg");
        let light = custom_bg
            .map(as_rgb)
            .or(terminal_bg)
            .map_or(light_hint.unwrap_or_default(), |bg| luminance(bg) > 0.179);
        let mut theme = Self::preset(preset, light);
        let use_ansi = preset == "ansi" && depth != ColorDepth::Default;
        let unknown_bg = preset == "auto"
            && terminal_bg.is_none()
            && light_hint.is_none()
            && custom_bg.is_none();
        let extended = matches!(depth, ColorDepth::Indexed | ColorDepth::TrueColor);
        if use_ansi || unknown_bg || !extended {
            for (name, color) in theme.colors() {
                *color = if let Some(custom) = extended.then(|| custom_color(name)).flatten() {
                    render_color(as_rgb(custom), depth, None).0
                } else if use_ansi {
                    match name {
                        "accent" if light => Color::Blue,
                        "accent" => Color::LightBlue,
                        "tool_name" | "queued" => Color::Cyan,
                        "tool_ok" => Color::Green,
                        "tool_denied" => Color::Red,
                        "thinking_header" | "thinking_border" => Color::Magenta,
                        _ => Color::Reset,
                    }
                } else {
                    Color::Reset
                };
            }
            return theme;
        }

        let (background, rendered_bg) = if let Some(bg) = custom_bg {
            render_color(as_rgb(bg), depth, None)
        } else {
            (
                Color::Reset,
                terminal_bg.unwrap_or_else(|| as_rgb(theme.bg)),
            )
        };
        for (name, color) in theme.colors() {
            let custom = custom_color(name);
            *color = if name == "bg" {
                background
            } else if custom_bg.is_none() && primary_text(name) && custom.is_none() {
                Color::Reset
            } else {
                let contrast = match name {
                    "code_bg" => None,
                    _ if custom.is_some() => None,
                    _ => Some(rendered_bg),
                };
                render_color(as_rgb(custom.unwrap_or(*color)), depth, contrast).0
            };
        }
        theme
    }

    fn preset(preset: &str, light: bool) -> Self {
        match preset {
            "light" => Self::light(),
            "auto" if light => Self::light(),
            _ => Self::dark(),
        }
    }

    fn colors(&mut self) -> [(&'static str, &mut Color); 15] {
        [
            ("accent", &mut self.accent),
            ("user_text", &mut self.user_text),
            ("assistant_text", &mut self.assistant_text),
            ("tool_name", &mut self.tool_name),
            ("tool_ok", &mut self.tool_ok),
            ("tool_denied", &mut self.tool_denied),
            ("code_bg", &mut self.code_bg),
            ("border", &mut self.border),
            ("muted", &mut self.muted),
            ("bg", &mut self.bg),
            ("fg", &mut self.fg),
            ("thinking_header", &mut self.thinking_header),
            ("thinking_text", &mut self.thinking_text),
            ("thinking_border", &mut self.thinking_border),
            ("queued", &mut self.queued),
        ]
    }
}

fn parse_hex(hex: &str) -> Option<Color> {
    let hex = hex.strip_prefix('#').unwrap_or(hex);
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let rgb = u32::from_str_radix(hex, 16).ok()?;
    Some(Color::Rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8))
}

fn as_rgb(color: Color) -> Rgb {
    match color {
        Color::Rgb(r, g, b) => (r, g, b),
        _ => unreachable!("theme preset and custom colors are RGB"),
    }
}

fn luminance((r, g, b): Rgb) -> f64 {
    fn linear(channel: u8) -> f64 {
        let channel = f64::from(channel) / 255.0;
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * linear(r) + 0.7152 * linear(g) + 0.0722 * linear(b)
}

fn render_color(rgb: Rgb, depth: ColorDepth, background: Option<Rgb>) -> (Color, Rgb) {
    let background = background.map(luminance);
    let readable = |candidate| {
        background.is_none_or(|bg| {
            let fg = luminance(candidate);
            (fg.max(bg) + 0.05) / (fg.min(bg) + 0.05) >= 4.5
        })
    };

    if depth == ColorDepth::Indexed {
        // The first 16 slots depend on the terminal profile. Use the xterm
        // color cube and grayscale ramp for predictable foreground/background pairs.
        let (index, rgb) = (16..=255)
            .map(|index| (index, indexed_rgb(index)))
            .filter(|&(_, candidate)| readable(candidate))
            // Contrast alone can map a blue accent to violet on cream backgrounds.
            // Preserve channel order when reducing the palette. Grays (including
            // black and white) remain available at every contrast threshold.
            .filter(|&(_, (r, g, b))| {
                let ordered = |a: u8, b: u8, x: u8, y: u8| a == b || x == y || (a < b) == (x < y);
                ordered(rgb.0, rgb.1, r, g)
                    && ordered(rgb.1, rgb.2, g, b)
                    && ordered(rgb.0, rgb.2, r, b)
            })
            .min_by_key(|&(_, candidate)| {
                let square = |a, b| (i32::from(a) - i32::from(b)).pow(2);
                square(rgb.0, candidate.0) + square(rgb.1, candidate.1) + square(rgb.2, candidate.2)
            })
            .expect("black or white is readable against any background");
        return (Color::Indexed(index), rgb);
    }

    if readable(rgb) {
        return (Color::Rgb(rgb.0, rgb.1, rgb.2), rgb);
    }
    // Blend toward whichever of black and white can provide more contrast.
    let target = if background.unwrap_or_default() > 0.179 {
        0
    } else {
        255
    };
    for step in 1..=255 {
        let blend = |channel| ((u16::from(channel) * (255 - step) + target * step) / 255) as u8;
        let rgb = (blend(rgb.0), blend(rgb.1), blend(rgb.2));
        if readable(rgb) {
            return (Color::Rgb(rgb.0, rgb.1, rgb.2), rgb);
        }
    }
    unreachable!("black or white is readable against any background")
}

fn indexed_rgb(index: u8) -> Rgb {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    if index >= 232 {
        let gray = 8 + 10 * (index - 232);
        return (gray, gray, gray);
    }
    let cube = usize::from(index - 16);
    (LEVELS[cube / 36], LEVELS[cube / 6 % 6], LEVELS[cube % 6])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn novel_background_keeps_indexed_suggestions_blue() {
        let theme = Theme::for_terminal(
            "auto",
            &HashMap::new(),
            ColorDepth::Indexed,
            Some((0xdf, 0xdb, 0xc3)),
            None,
        );
        assert_eq!(theme.accent, Color::Indexed(25));
        assert_eq!(theme.fg, Color::Reset);
        assert_eq!(theme.bg, Color::Reset);
    }

    #[test]
    fn parse_valid_hex() {
        assert_eq!(parse_hex("#ff0000"), Some(Color::Rgb(255, 0, 0)));
        assert_eq!(parse_hex("00ff00"), Some(Color::Rgb(0, 255, 0)));
    }

    #[test]
    fn parse_invalid_hex() {
        assert_eq!(parse_hex("#xyz"), None);
        assert_eq!(parse_hex(""), None);
        assert_eq!(parse_hex("aéaé"), None);
    }

    #[test]
    fn color_depth_uses_terminal_capabilities() {
        assert_eq!(
            ColorDepth::detect("xterm-256color", "", false),
            ColorDepth::Indexed
        );
        assert_eq!(
            ColorDepth::detect("xterm-256color", "truecolor", false),
            ColorDepth::TrueColor
        );
        assert_eq!(
            ColorDepth::detect("xterm-256color", "truecolor", true),
            ColorDepth::Default
        );
        assert_eq!(
            ColorDepth::detect("xterm-16color", "", false),
            ColorDepth::Ansi
        );
    }

    #[test]
    fn terminal_theme_has_readable_text_after_color_conversion() {
        let overrides = HashMap::new();
        for background in [
            None,
            Some((0, 0, 0)),
            Some((120, 120, 120)),
            Some((255, 255, 255)),
        ] {
            for depth in [ColorDepth::Indexed, ColorDepth::TrueColor] {
                let mut theme =
                    Theme::for_terminal("auto", &overrides, depth, background, Some(false));
                let rgb = |color| match depth {
                    ColorDepth::Indexed => match color {
                        Color::Indexed(index @ 16..=255) => indexed_rgb(index),
                        other => panic!("expected extended palette color, got {other:?}"),
                    },
                    _ => as_rgb(color),
                };
                assert_eq!(theme.bg, Color::Reset);
                assert_eq!(theme.fg, Color::Reset);
                assert_eq!(theme.user_text, theme.fg);
                assert_eq!(theme.assistant_text, theme.fg);
                let bg = luminance(background.unwrap_or_else(|| as_rgb(Theme::dark().bg)));
                for (name, color) in theme.colors() {
                    if !matches!(name, "bg" | "code_bg") && *color != Color::Reset {
                        let fg = luminance(rgb(*color));
                        assert!((fg.max(bg) + 0.05) / (fg.min(bg) + 0.05) >= 4.5, "{name}");
                    }
                }
            }
        }
    }

    #[test]
    fn terminal_theme_honors_explicit_preset_and_custom_colors() {
        let overrides = HashMap::from([("accent".into(), "#123456".into())]);
        let theme = Theme::for_terminal(
            "light",
            &overrides,
            ColorDepth::TrueColor,
            Some((0, 0, 0)),
            Some(false),
        );
        assert_eq!(theme.bg, Color::Reset);
        assert_eq!(theme.fg, Color::Reset);
        assert_eq!(theme.accent, Color::Rgb(0x12, 0x34, 0x56));
        let mut theme = Theme::for_terminal("auto", &overrides, ColorDepth::Default, None, None);
        assert!(
            theme
                .colors()
                .into_iter()
                .all(|(_, color)| *color == Color::Reset)
        );
    }

    #[test]
    fn light_and_dark_are_accent_presets_on_both_terminal_backgrounds() {
        for preset in ["light", "dark"] {
            for bg in [(250, 250, 250), (0, 0, 0)] {
                let theme = Theme::for_terminal(
                    preset,
                    &HashMap::new(),
                    ColorDepth::Indexed,
                    Some(bg),
                    None,
                );
                assert_eq!(theme.bg, Color::Reset);
                assert_eq!(theme.user_text, Color::Reset);
                assert_eq!(theme.assistant_text, Color::Reset);
                let Color::Indexed(border) = theme.border else {
                    panic!("expected an indexed border color");
                };
                let fg = luminance(indexed_rgb(border));
                let bg = luminance(bg);
                assert!((fg.max(bg) + 0.05) / (fg.min(bg) + 0.05) >= 4.5);
            }
        }
    }

    #[test]
    fn explicit_canvas_colors_still_take_effect() {
        let overrides = HashMap::from([
            ("bg".into(), "#101820".into()),
            ("fg".into(), "#e0e8f0".into()),
        ]);
        let theme = Theme::for_terminal("light", &overrides, ColorDepth::TrueColor, None, None);
        assert_eq!(theme.bg, Color::Rgb(16, 24, 32));
        assert_eq!(theme.fg, Color::Rgb(224, 232, 240));
        assert_eq!(theme.user_text, theme.fg);
        assert_eq!(theme.assistant_text, theme.fg);
    }

    #[test]
    fn auto_without_a_background_hint_uses_terminal_defaults() {
        let overrides = HashMap::from([("accent".into(), "#264080".into())]);
        let theme = Theme::for_terminal("auto", &overrides, ColorDepth::TrueColor, None, None);
        assert_eq!(theme.bg, Color::Reset);
        assert_eq!(theme.fg, Color::Reset);
        assert_eq!(theme.tool_ok, Color::Reset);
        assert_eq!(theme.accent, Color::Rgb(0x26, 0x40, 0x80));
    }

    #[test]
    fn ansi_preset_uses_profile_colors_and_respects_no_color() {
        let mut theme = Theme::for_terminal("ansi", &HashMap::new(), ColorDepth::Ansi, None, None);
        assert_eq!(theme.bg, Color::Reset);
        assert_eq!(theme.fg, Color::Reset);
        assert_eq!(theme.tool_ok, Color::Green);
        assert_eq!(theme.tool_denied, Color::Red);
        theme = Theme::for_terminal("ansi", &HashMap::new(), ColorDepth::Default, None, None);
        assert!(
            theme
                .colors()
                .iter()
                .all(|(_, color)| **color == Color::Reset)
        );
    }

    #[test]
    fn overrides_apply_to_preset() {
        let mut overrides = HashMap::new();
        overrides.insert("accent".into(), "#ff0000".into());
        let theme = Theme::from_config("dark", &overrides);
        assert_eq!(theme.accent, Color::Rgb(255, 0, 0));
        assert_eq!(theme.tool_ok, Color::Rgb(78, 186, 101));
    }

    #[test]
    fn dark_theme_expected_colors() {
        let theme = Theme::dark();
        assert_eq!(theme.accent, Color::Rgb(177, 185, 249));
        assert_eq!(theme.bg, Color::Rgb(30, 38, 55));
        assert_eq!(theme.fg, Color::Rgb(229, 231, 235));
        assert_eq!(theme.tool_ok, Color::Rgb(78, 186, 101));
        assert_eq!(theme.tool_denied, Color::Rgb(255, 107, 128));
        assert_eq!(theme.thinking_header, Color::Rgb(251, 191, 36));
        assert_eq!(theme.thinking_text, Color::Rgb(180, 180, 180));
        assert_eq!(theme.thinking_border, Color::Rgb(251, 191, 36));
    }

    #[test]
    fn light_theme_expected_colors() {
        let theme = Theme::light();
        assert_eq!(theme.accent, Color::Rgb(87, 105, 247));
        assert_eq!(theme.bg, Color::Rgb(250, 250, 250));
        assert_eq!(theme.fg, Color::Rgb(31, 41, 55));
        assert_eq!(theme.tool_ok, Color::Rgb(44, 122, 57));
        assert_eq!(theme.tool_denied, Color::Rgb(171, 43, 63));
        assert_eq!(theme.thinking_header, Color::Rgb(217, 119, 6));
        assert_eq!(theme.thinking_text, Color::Rgb(87, 87, 87));
        assert_eq!(theme.thinking_border, Color::Rgb(217, 119, 6));
    }

    #[test]
    fn from_config_light_preset() {
        let theme = Theme::from_config("light", &HashMap::new());
        assert_eq!(theme.accent, Color::Rgb(87, 105, 247));
        assert_eq!(theme.bg, Color::Rgb(250, 250, 250));
    }

    #[test]
    fn from_config_unknown_preset_falls_back_to_dark() {
        let theme = Theme::from_config("nonexistent", &HashMap::new());
        assert_eq!(theme.accent, Color::Rgb(177, 185, 249));
    }

    #[test]
    fn unknown_color_key_in_overrides_is_ignored() {
        let mut overrides = HashMap::new();
        overrides.insert("nonexistent_key".into(), "#ff0000".into());
        let theme = Theme::from_config("dark", &overrides);
        // Should be unchanged from dark defaults
        assert_eq!(theme.accent, Color::Rgb(177, 185, 249));
    }

    #[test]
    fn invalid_hex_in_overrides_is_ignored() {
        let mut overrides = HashMap::new();
        overrides.insert("accent".into(), "not-hex".into());
        let theme = Theme::from_config("dark", &overrides);
        assert_eq!(theme.accent, Color::Rgb(177, 185, 249));
    }

    #[test]
    fn all_color_overrides() {
        let mut overrides = HashMap::new();
        overrides.insert("user_text".into(), "#aabbcc".into());
        overrides.insert("assistant_text".into(), "#112233".into());
        overrides.insert("tool_name".into(), "#445566".into());
        overrides.insert("tool_ok".into(), "#778899".into());
        overrides.insert("tool_denied".into(), "#aabb00".into());
        overrides.insert("code_bg".into(), "#001122".into());
        overrides.insert("border".into(), "#334455".into());
        overrides.insert("muted".into(), "#667788".into());
        overrides.insert("bg".into(), "#000000".into());
        overrides.insert("fg".into(), "#ffffff".into());
        let theme = Theme::from_config("dark", &overrides);
        assert_eq!(theme.user_text, Color::Rgb(0xaa, 0xbb, 0xcc));
        assert_eq!(theme.assistant_text, Color::Rgb(0x11, 0x22, 0x33));
        assert_eq!(theme.tool_name, Color::Rgb(0x44, 0x55, 0x66));
        assert_eq!(theme.tool_ok, Color::Rgb(0x77, 0x88, 0x99));
        assert_eq!(theme.tool_denied, Color::Rgb(0xaa, 0xbb, 0x00));
        assert_eq!(theme.code_bg, Color::Rgb(0x00, 0x11, 0x22));
        assert_eq!(theme.border, Color::Rgb(0x33, 0x44, 0x55));
        assert_eq!(theme.muted, Color::Rgb(0x66, 0x77, 0x88));
        assert_eq!(theme.bg, Color::Rgb(0, 0, 0));
        assert_eq!(theme.fg, Color::Rgb(255, 255, 255));
    }

    #[test]
    fn parse_hex_without_hash() {
        assert_eq!(parse_hex("abcdef"), Some(Color::Rgb(0xab, 0xcd, 0xef)));
    }

    #[test]
    fn parse_hex_wrong_length() {
        assert_eq!(parse_hex("#abc"), None);
        assert_eq!(parse_hex("#abcdefab"), None);
    }
}
