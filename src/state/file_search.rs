use crate::ui::text_edit::TextEditState;

/// State of the **Find Files** dialog.
pub struct FileSearchState {
    pub is_visible: bool,
    pub query: TextEditState,
    pub error: Option<String>,
}

impl FileSearchState {
    #[must_use]
    pub fn new() -> Self {
        Self {
            is_visible: false,
            query: TextEditState::new(),
            error: None,
        }
    }

    /// Opens the dialog with the initial `*` term and the caret before it, so
    /// typing builds a prefix search (`foo*`) while `*.rs` still works.
    pub fn show(&mut self) {
        self.query.set_text("*");
        self.query.set_cursor(0);
        self.error = None;
        self.is_visible = true;
    }

    pub fn reset(&mut self) {
        self.is_visible = false;
        self.query.clear();
        self.error = None;
    }
}

impl Default for FileSearchState {
    fn default() -> Self {
        Self::new()
    }
}
