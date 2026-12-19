//! Modal overlays: Command Palette (`Cmd/Ctrl-K`), Model Picker, Global Search (`Cmd/Ctrl-Shift-F`),
//! and Keyboard Cheat-Sheet (`Cmd/Ctrl-/`).

mod cheatsheet;
mod command_palette;
mod global_search;
mod model_picker;
mod palette_match;

pub use global_search::parse_highlighted_snippet;
