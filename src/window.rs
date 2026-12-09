use gpui_kit::{component::TitleBar, *};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Serialize, Clone, Default)]
#[serde(rename_all = "lowercase", tag = "type")]
pub enum WindowBackgroundAppearanceContent {
    Blurred {
        opacity: f32,
    },
    Transparent {
        opacity: f32,
    },
    #[default]
    Opaque,
}

impl From<WindowBackgroundAppearanceContent> for WindowBackgroundAppearance {
    fn from(content: WindowBackgroundAppearanceContent) -> Self {
        match content {
            WindowBackgroundAppearanceContent::Blurred { .. } => {
                WindowBackgroundAppearance::Blurred
            }
            WindowBackgroundAppearanceContent::Transparent { .. } => {
                WindowBackgroundAppearance::Transparent
            }
            WindowBackgroundAppearanceContent::Opaque => WindowBackgroundAppearance::Opaque,
        }
    }
}

impl WindowBackgroundAppearanceContent {
    pub fn opacity(&self) -> f32 {
        match self {
            WindowBackgroundAppearanceContent::Blurred { opacity }
            | WindowBackgroundAppearanceContent::Transparent { opacity } => *opacity,
            WindowBackgroundAppearanceContent::Opaque => 1.0,
        }
    }
}

fn parse_window_size_override() -> Option<(f32, f32)> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let raw = if let Some(val) = arg.strip_prefix("--window-size=") {
            Some(val.to_string())
        } else if arg == "--window-size" {
            args.next()
        } else {
            None
        };
        if let Some(raw) = raw {
            let (w_str, h_str) = raw.split_once('x').or_else(|| raw.split_once('X'))?;
            let w: f32 = w_str.trim().parse().ok()?;
            let h: f32 = h_str.trim().parse().ok()?;
            if w >= 320.0 && h >= 240.0 {
                return Some((w, h));
            }
        }
    }
    None
}

pub fn saved_window_size_from_settings() -> Option<(f32, f32)> {
    let settings = agentpool_core::settings::AppSettingsStore::load_default();
    let w = settings.settings().window_width? as f32;
    let h = settings.settings().window_height? as f32;
    if (640.0..=3840.0).contains(&w) && (480.0..=2160.0).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

pub fn get_window_options(app: &mut App) -> WindowOptions {
    let display_id_maybe = app.displays().last().map(|d| d.id());
    let is_demo = std::env::args().any(|a| a == "--demo" || a.starts_with("--demo="));
    let (width, height) = parse_window_size_override()
        .or_else(|| (!is_demo).then(saved_window_size_from_settings).flatten())
        .unwrap_or((1080.0, 740.0));
    let bounds = Bounds::centered(display_id_maybe, size(px(width), px(height)), app);
    WindowOptions {
        display_id: display_id_maybe,
        is_movable: true,
        kind: WindowKind::Normal,
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitleBar::title_bar_options()),
        window_decorations: Some(WindowDecorations::Client),
        ..Default::default()
    }
}

pub fn blur_window(window: &mut Window) {
    window.set_background_appearance(WindowBackgroundAppearance::from(
        WindowBackgroundAppearanceContent::Blurred { opacity: 0.9 },
    ));
}
