mod actions;
mod assets;
mod chat;
mod demo;
mod handler;
mod mermaid;
mod notifications;
mod persistence;
mod services;
mod settings;
mod speech;
mod theme;
mod thread;
mod ui;
mod window;

use gpui_kit::component::ActiveTheme as _;

use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt as _, util::SubscriberInitExt as _};

use crate::{
    assets::Assets,
    chat::ChatAI,
    theme::change_color_mode,
    window::{blur_window, get_window_options},
};

fn init_logging() {
    // Check for --debug flag or -d
    let debug = std::env::args().any(|arg| arg == "--debug" || arg == "-d");

    // Also respect RUST_LOG env var for fine-grained control
    let filter = if debug {
        EnvFilter::new("debug")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"))
    };

    tracing_subscriber::registry()
        .with(fmt::layer().with_target(true))
        .with(filter)
        .init();
}

fn main() {
    init_logging();

    // Create app w/ assets
    let app = gpui_kit::application().with_assets(Assets);

    app.run(move |cx| {
        // This must be called before using any GPUI Component features.
        gpui_kit::init(cx);
        actions::init(cx);

        // Close app on macOS close icon click
        cx.on_window_closed(|cx, _window_id| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let demo_options = demo::parse_demo_options_from_args(std::env::args());
        let window_opts = get_window_options(cx);
        let opening = gpui_kit::open_window(window_opts, cx, move |window, cx| {
            blur_window(window);
            change_color_mode(cx.theme().mode, window, cx);
            if let Some(opts) = demo_options {
                demo::build_demo_view(opts, window, cx)
            } else {
                ChatAI::view(window, cx)
            }
        });
        cx.spawn(async move |_| {
            if let Err(err) = opening.await {
                tracing::error!("Failed to open window: {err}");
            }
        })
        .detach();

        // Bring app to front
        cx.activate(true);
    });
}
