//! Embedded terminal for hrn-desk: `alacritty_terminal` state painted by a GPUI element.

pub mod ime;
pub mod keys;
pub mod model;
pub mod palette;
pub mod view;

pub use view::{TermEvent, TermSource, TermStatus, TerminalView};
