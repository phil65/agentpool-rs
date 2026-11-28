//! Typed GPUI workspace actions and cross-platform default keymap.
//!
//! All workspace shortcuts are declared once here using `gpui_kit::actions!`
//! and registered via [`init`] so both keyboard dispatch and Command Palette
//! [`gpui_kit::component::kbd::Kbd`] shortcut badges stay in sync.

use gpui_kit::{App, KeyBinding, actions};

/// Key context attached to the root workspace container.
pub const WORKSPACE_CONTEXT: &str = "AgentPool";

actions!(
    agentpool_rs,
    [
        Quit,
        OpenCommandPalette,
        NewConnection,
        NextConnection,
        NewSession,
        CloseActiveSession,
        ForkActiveSession,
        FindInTranscript,
        ToggleSidebar,
        ToggleFilesPanel,
        ToggleChangesPanel,
        OpenSettings,
        OpenAgentsManager,
        OpenSessionSetup,
        OpenDebugLog,
        ToggleTheme,
        SelectWorkspaceDirectory,
        FocusComposer,
        ToggleVoiceInput,
        CancelOrDismiss,
    ]
);

/// Build the platform-appropriate keybinding list (`cmd-*` on macOS, `ctrl-*` elsewhere).
pub fn default_key_bindings() -> Vec<KeyBinding> {
    #[cfg(target_os = "macos")]
    macro_rules! primary {
        ($suffix:literal) => {
            concat!("cmd-", $suffix)
        };
    }

    #[cfg(not(target_os = "macos"))]
    macro_rules! primary {
        ($suffix:literal) => {
            concat!("ctrl-", $suffix)
        };
    }

    vec![
        KeyBinding::new(primary!("q"), Quit, None),
        KeyBinding::new(primary!("k"), OpenCommandPalette, None),
        KeyBinding::new(primary!("shift-n"), NewConnection, None),
        KeyBinding::new("ctrl-tab", NextConnection, None),
        KeyBinding::new(primary!("n"), NewSession, None),
        KeyBinding::new(primary!("w"), CloseActiveSession, None),
        KeyBinding::new(primary!("shift-f"), ForkActiveSession, None),
        KeyBinding::new(primary!("f"), FindInTranscript, None),
        KeyBinding::new(primary!("b"), ToggleSidebar, None),
        KeyBinding::new(primary!("shift-e"), ToggleFilesPanel, None),
        KeyBinding::new(primary!("shift-g"), ToggleChangesPanel, None),
        KeyBinding::new(primary!(","), OpenSettings, None),
        KeyBinding::new(primary!("shift-a"), OpenAgentsManager, None),
        KeyBinding::new(primary!("shift-m"), OpenSessionSetup, None),
        KeyBinding::new(primary!("shift-d"), OpenDebugLog, None),
        KeyBinding::new(primary!("shift-t"), ToggleTheme, None),
        KeyBinding::new(primary!("o"), SelectWorkspaceDirectory, None),
        KeyBinding::new(primary!("l"), FocusComposer, None),
        KeyBinding::new(primary!("shift-r"), ToggleVoiceInput, None),
        // Scoped to the workspace context so modals, sheets, popovers, and selects
        // keep their own Escape handling without interference.
        KeyBinding::new("escape", CancelOrDismiss, Some(WORKSPACE_CONTEXT)),
    ]
}

/// Register the application's global `Quit` handler and default keymap.
pub fn init(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.bind_keys(default_key_bindings());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_key_bindings_parse_without_panicking() {
        let bindings = default_key_bindings();
        assert_eq!(bindings.len(), 20);
    }
}
