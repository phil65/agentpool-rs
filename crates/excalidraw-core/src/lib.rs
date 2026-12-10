//! Excalidraw's data model, `.excalidraw` (JSON) format and hand-drawn ("rough") renderer,
//! with no UI toolkit: draw [`render::shape::render_element`]'s paths with whatever toolkit
//! you use. With the `export` feature: SVG / PNG export and the bucket fill.
//!
//! `core/` and `render/` come from gpui-excalidraw by pujianquan (MIT, see
//! `LICENSE-gpui-excalidraw`), at commit 2641e1b of
//! <https://github.com/LittleGuest/gpui-excalidraw>, without its GPUI editor UI.

#![recursion_limit = "512"]

#[path = "core/lib.rs"]
pub mod core;
pub mod fonts;
#[path = "render/lib.rs"]
pub mod render;

pub use core::*;
pub use render::{rough::*, shape::*};
