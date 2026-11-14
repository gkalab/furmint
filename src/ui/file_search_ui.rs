use crate::state::FileSearchState;
use crate::theme::ThemePalette;
use crate::ui::ui_utils::{InputPopupOptions, draw_input_popup};

/// Draws the **Find Files** dialog: a title and the glob field, in the same
/// visual language as the other input popups. `Enter` starts the search,
/// `Esc` cancels it; there is no button row.
pub fn draw_file_search_popup(
    f: &mut ratatui::Frame,
    state: &FileSearchState,
    palette: &ThemePalette,
) {
    if !state.is_visible {
        return;
    }

    draw_input_popup(
        f,
        &InputPopupOptions {
            title: Some("Find Files"),
            input: &state.query,
            error: state.error.as_deref(),
            placeholder: "*",
            width: crate::popup_layout::FILE_SEARCH_WIDTH,
        },
        palette,
    );
}

#[cfg(test)]
mod tests;
