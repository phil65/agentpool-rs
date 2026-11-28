//! Modular GPUI presentation layer decoupled from protocol/thread state.

pub mod agents;
pub mod command_palette;
pub mod composer;
pub mod elicitation;
pub mod entry_view_state;
pub mod file_viewer;
pub mod lightbox;
pub mod overlays;
pub mod panels;
pub mod providers;
pub mod session_setup;
pub mod settings;
pub mod sidebar;
pub mod skills;
pub mod status_bar;
pub mod transcript;
pub mod usage;
pub mod workspace_panels;

pub use entry_view_state::EntryViewState;
