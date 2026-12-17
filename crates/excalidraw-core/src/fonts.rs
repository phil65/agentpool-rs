//! The hand-drawn font, for text elements and exports.
//!
//! Virgil is licensed under the SIL Open Font License 1.1 (<https://github.com/excalidraw/virgil>),
//! which is embedded in the font file. Excalifont, Excalidraw's newer default, is not bundled:
//! its file says "All rights reserved" and carries no license of its own.

pub const VIRGIL_FAMILY: &str = "Virgil";

pub const VIRGIL_TTF: &[u8] = include_bytes!("../assets/fonts/Virgil-Regular.ttf");
