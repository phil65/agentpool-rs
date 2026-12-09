//! AgentPool ACP v2 desktop client — experimental Rune frontend over `agentpool-core`.
//!
//! Run interactively:
//! ```sh
//! cargo run
//! ```
//! Render any demo scene headlessly to PNG (no display server required):
//! ```sh
//! cargo run -- --snap target/rune-snapshots/full.png --scene full
//! cargo run -- --list-scenes
//! ```

#![forbid(unsafe_code)]

mod demo;
mod state;
mod ui;
mod worker;

use rune::AppSpec;
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt as _, util::SubscriberInitExt as _};

use crate::state::AppState;

fn init_logging() {
    let debug = std::env::args().any(|arg| arg == "--debug" || arg == "-d");
    let filter = if debug {
        EnvFilter::new("debug")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"))
    };
    let _ = tracing_subscriber::registry()
        .with(fmt::layer().with_target(true))
        .with(filter)
        .try_init();
}

fn main() {
    init_logging();
    rune::run(AppSpec::<AppState> {
        scenes: demo::SCENES,
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: Some(AppState::setup),
        poll: Some(AppState::poll),
        on_key: Some(AppState::on_key),
        ..AppSpec::new("AgentPool", (1320.0, 860.0), AppState::init, ui::view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn make_runtime(scene: fn(&mut AppState)) -> Runtime<AppState> {
        let mut s = AppState::init();
        scene(&mut s);
        let env = Env {
            system_dark: true,
            scale: 1.0,
        };
        let mut rt = Runtime::new(s, ui::view, (1320.0, 860.0), env);
        rt.frame(0.0);
        rt
    }

    #[test]
    fn renders_all_demo_scenes_headlessly_without_panicking() {
        for (name, scene_fn) in demo::SCENES {
            let mut rt = make_runtime(*scene_fn);
            rt.frame(1.0 / 60.0);
            assert!(
                rt.presented("app-shell").is_some(),
                "scene `{name}` should mount app-shell"
            );
        }
    }

    #[test]
    fn full_scene_toggles_inspector_and_command_palette() {
        let mut rt = make_runtime(demo::scene_full);
        assert!(!rt.state.inspector_pane.is_open());
        assert_eq!(rt.state.active_modal, None);

        rt.update(|s, _| s.toggle_inspector_tab(state::InspectorTab::DebugLog));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.inspector_pane.is_open());
        assert!(rt.presented("inspector-panel").is_some());

        rt.update(|s, _| s.active_modal = Some(state::ActiveModal::CommandPalette));
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("palette-list").is_some());
    }

    #[test]
    fn subagent_scene_displays_breadcrumbs_and_returns_to_parent() {
        let mut rt = make_runtime(demo::scene_subagent);
        assert!(rt.presented("subagent-header").is_some());
        assert!(rt.presented("subagent-footer").is_some());

        rt.update(|s, _| s.inspect_subagent(None));
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("composer-box").is_some());
    }

    #[test]
    fn overlays_scene_renders_permission_elicitation_and_queue() {
        let rt = make_runtime(demo::scene_overlays);
        assert!(rt.presented("overlay-permission").is_some());
        assert!(rt.presented("overlay-elicitation").is_some());
        assert!(rt.presented("overlay-queue").is_some());
    }
}
