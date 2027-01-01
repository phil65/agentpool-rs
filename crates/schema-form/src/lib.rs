#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod check;
mod form;
mod schema;
#[cfg(feature = "rune")]
mod view;

pub use form::{Edit, Form, Id, Input, Node, Problem};
pub use schema::{Choice, Field, Format, Kind};
#[cfg(feature = "rune")]
pub use view::form_view;
