//! A tab that streams the results of a recursive file-name search.
//!
//! The walk itself lives in [`crate::handlers::file_search`]; this module owns
//! the tab-side state: the search that feeds it, how incoming batches are
//! appended, and how leaving the search turns the tab back into a normal
//! directory view.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::fs::provider::FileSystemProvider;
use crate::fs::utils::FileEntry;
use crate::ui::ui_utils::replace_home_with_tilde;

use super::{SortSettings, Tab};

/// Braille-dot spinner frames, cycled at ~100 ms intervals.
const SPINNER_FRAMES: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// State of a recursive search whose results are shown in this tab.
#[derive(Clone)]
pub struct SearchView {
    /// The glob the user entered, kept for the tab title and diagnostics.
    #[allow(dead_code)]
    pub term: String,
    /// Directory the walk started at.
    #[allow(dead_code)]
    pub root: PathBuf,
    /// Identifier carried by [`crate::tasks::FsEvent`]s for this search.
    pub search_id: usize,
    /// Set to stop the background walk. Owned here so closing the tab or
    /// navigating away always cancels reliably.
    pub cancel: Arc<AtomicBool>,
    /// Whether the walk has reported completion (or failure).
    pub finished: bool,
    /// Number of results received so far.
    pub result_count: usize,
    /// When the search started, used to drive the spinner animation.
    pub started_at: Instant,
}

impl SearchView {
    /// Returns the current spinner character for the in-progress animation.
    ///
    /// The frame advances roughly every 100 ms so the indicator visibly
    /// rotates at each redraw while results are still streaming.
    #[must_use]
    pub fn spinner_frame(&self) -> char {
        let idx = (self.started_at.elapsed().as_millis() / 100) as usize % SPINNER_FRAMES.len();
        SPINNER_FRAMES[idx]
    }
}

impl Tab {
    /// Creates a tab showing the results of a search rooted at `root`.
    ///
    /// The tab starts empty: no `..` row (there is no parent of a result list),
    /// cursor at `0`, and a title naming the term and root. Results arrive via
    /// [`Self::append_search_results`].
    #[must_use]
    pub fn new_search(
        provider: Arc<dyn FileSystemProvider>,
        root: PathBuf,
        term: String,
        search_id: usize,
        show_hidden: bool,
        sort: SortSettings,
    ) -> Self {
        let title = format!("search: {term} in {}", replace_home_with_tilde(&root));
        Self {
            provider,
            current_dir: root.clone(),
            entries: Vec::new(),
            cursor: 0,
            search: super::IncrementalSearch::default(),
            sort,
            scroll_offset: 0,
            error: None,
            custom_title: Some(title),
            ssh_session_id: None,
            status_msg: None,
            dir_sizes: std::collections::HashMap::new(),
            is_reloading: false,
            visible_indices: Vec::new(),
            filter: crate::state::FileFilterState::new(),
            show_hidden,
            search_view: Some(SearchView {
                term,
                root,
                search_id,
                cancel: Arc::new(AtomicBool::new(false)),
                finished: false,
                result_count: 0,
                started_at: Instant::now(),
            }),
        }
    }

    /// Whether this tab shows recursive search results.
    #[must_use]
    pub fn is_search(&self) -> bool {
        self.search_view.is_some()
    }

    /// Whether the background walk is still running (search tab exists and
    /// has not yet reported completion).
    #[must_use]
    pub fn is_searching(&self) -> bool {
        self.search_view.as_ref().is_some_and(|view| !view.finished)
    }

    /// Returns the active spinner character for an ongoing search, or the default initial frame.
    #[must_use]
    pub fn spinner_frame(&self) -> char {
        self.search_view
            .as_ref()
            .map_or('⠋', SearchView::spinner_frame)
    }

    /// Appends one streaming batch of results.
    ///
    /// The tab stays sorted as results arrive.
    pub fn append_search_results(&mut self, results: Vec<FileEntry>) {
        if !self.is_search() {
            return;
        }
        if let Some(view) = &mut self.search_view {
            view.result_count += results.len();
        }
        let cursor_path = self
            .cursor_entry_index()
            .and_then(|i| self.entries[i].full_path.clone());
        self.entries.extend(results);
        self.sort_entries();
        if let Some(path) = cursor_path
            && let Some(row) = self
                .entries
                .iter()
                .position(|entry| entry.full_path.as_ref() == Some(&path))
                .and_then(|idx| self.entry_index_to_visible_row(idx))
        {
            self.cursor = row;
        }
    }

    /// Marks the walk finished, reporting an error when it failed.
    pub fn finish_search(&mut self, error: Option<String>) {
        let Some(view) = &mut self.search_view else {
            return;
        };
        view.finished = true;
        let count = view.result_count;
        match error {
            Some(error) => self.error = Some(error),
            None => {
                self.status_msg =
                    Some((format!("Found {count} entries"), std::time::Instant::now()));
            }
        }
    }

    /// Cancels the running walk and turns this tab back into a normal view.
    pub fn clear_search(&mut self) {
        if let Some(view) = self.search_view.take() {
            view.cancel.store(true, Ordering::Relaxed);
            // Only a search tab derived its title from the search; a normal
            // tab's custom title (an archive name, a renamed tab) must survive
            // navigation.
            self.custom_title = None;
        }
    }

    /// Rewrites the result rows after a successful rename.
    ///
    /// The exact result is renamed, and any result below a renamed directory has
    /// its stored path prefix rewritten. Descendant basenames do not change.
    pub fn apply_search_rename(&mut self, old_path: &Path, new_path: &Path, new_name: &str) {
        if !self.is_search() {
            return;
        }
        for entry in &mut self.entries {
            let Some(full_path) = entry.full_path.as_mut() else {
                continue;
            };
            if full_path == old_path {
                entry.name = new_name.to_string();
                *full_path = new_path.to_path_buf();
            } else if let Ok(rest) = full_path.strip_prefix(old_path) {
                *full_path = new_path.join(rest);
            }
        }
        self.recompute_visible_indices();

        // Land the cursor on the renamed entry when it is visible.
        if let Some(row) = self
            .entries
            .iter()
            .position(|entry| entry.full_path.as_deref() == Some(new_path))
            .and_then(|idx| self.entry_index_to_visible_row(idx))
        {
            self.cursor = row;
        }
    }

    /// Drops results that live at, or below, a removed path.
    ///
    /// This prunes a deleted/moved directory together with every result that was
    /// found inside it, so a search tab never points at paths that no longer
    /// exist.
    pub fn prune_removed_paths(&mut self, removed: &[PathBuf]) {
        if !self.is_search() {
            return;
        }
        self.entries.retain(|entry| {
            entry.full_path.as_deref().is_none_or(|path| {
                !removed
                    .iter()
                    .any(|gone| path == gone || path.starts_with(gone))
            })
        });
        let count = self.entries.len();
        if let Some(view) = &mut self.search_view {
            view.result_count = count;
        }
        self.recompute_visible_indices();
    }
}
