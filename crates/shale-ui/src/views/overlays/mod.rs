//! Modal overlays: Command Palette (`Cmd/Ctrl-K`), Global Search (`Cmd/Ctrl-Shift-F`), and Keyboard Cheat-Sheet (`Cmd/Ctrl-/`).

mod cheatsheet;
mod command_palette;
mod global_search;
mod model_picker;
mod palette_commands;
mod palette_match;
#[cfg(test)]
mod tests;

pub(crate) use cheatsheet::shortcut_reference_rows;
pub use global_search::parse_highlighted_snippet;
pub(crate) use model_picker::{
    ModelPickerMark, ModelPickerRowSizes, model_picker_option_top, model_picker_page_len,
};
pub(crate) use palette_commands::PaletteAction;
pub(crate) use palette_match::PaletteModelRow;
