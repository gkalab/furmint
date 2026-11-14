mod highlight;
mod image;
mod text;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::fs::utils::FileEntry;
use crate::layout::ViewerGeometry;
use crate::ui::text_edit::TextEditState;

pub use highlight::{HighlightBatch, HighlightWorker, parse_hex_color};
pub use image::{ImageLoadResult, ImageViewerState};
pub use text::{ContentLoadResult, TextViewerState};

/// The single line the viewer shows when the selected entry is the
/// parent-directory entry (`..`). The parent's contents are deliberately not
/// previewed.
const PARENT_DIRECTORY_LABEL: &str = "Parent directory";

/// One line of the directory preview shown when a directory is selected in the
/// viewer.
///
/// The viewer keeps a plain rendering of every line in
/// [`TextViewerState::content`] for scrolling and search, and uses these rows to
/// draw the line with the same foreground colors a tab uses for the same
/// entries. The entry itself is reused from [`FileEntry`]; only the flags the
/// draw pass needs are added on top.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryListingRow {
    /// True for the selected directory's own line (the listing's header), which
    /// carries the full path and optionally a link target.
    pub is_header: bool,
    /// The entry. For the header this is the selected directory itself, with
    /// `name` holding the display path.
    pub entry: FileEntry,
    /// Whether the entry is hidden on its filesystem. Precomputed because the
    /// draw pass has no provider to classify with.
    pub hidden: bool,
    /// Whether the entry is executable. Precomputed because the check needs the
    /// directory path.
    pub executable: bool,
    /// The link target, shown for a header that is a symbolic link.
    pub link_target: Option<String>,
}

/// Top-level state for the file viewer panel.
///
/// Owns the shared panel state (path, visibility) and delegates to
/// [`TextViewerState`] for the text/archive view and [`ImageViewerState`] for
/// the image view. Screen geometry comes from [`ViewerGeometry`], computed per
/// frame alongside the rest of the layout.
#[derive(Default)]
pub struct FileViewerState {
    pub path: PathBuf,
    pub is_visible: bool,
    pub focused: bool,
    pub is_loading: bool,
    pub text: TextViewerState,
    pub image: ImageViewerState,
    cancel_flag: Option<Arc<AtomicBool>>,
}

#[derive(Default)]
pub struct FileViewerSearchState {
    pub is_visible: bool,
    pub query: TextEditState,
    pub error: Option<String>,
}

impl FileViewerSearchState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the viewer search prompt pre-filled with `query` and the whole term
    /// selected. Visibility is set here, so a caller cannot show the prompt without
    /// populating it.
    pub fn show(&mut self, query: String) {
        self.query.set_text(query);
        self.query.select_all();
        self.error = None;
        self.is_visible = true;
    }

    pub fn reset(&mut self) {
        self.query.clear();
        self.error = None;
    }
}

impl FileViewerState {
    #[must_use]
    pub fn new(is_dark_theme: bool, app_theme_name: &str) -> Self {
        let theme_name = if app_theme_name == "solarized light" {
            "solarized_winter_light"
        } else if app_theme_name == "catppuccin macchiato" {
            "catppuccin_macchiato"
        } else if app_theme_name == "catppuccin frappe" {
            "catppuccin_frappe"
        } else if app_theme_name == "catppuccin mocha" {
            "catppuccin_mocha"
        } else if app_theme_name == "catppuccin latte" {
            "catppuccin_latte"
        } else if app_theme_name == "dracula" {
            "dracula"
        } else if app_theme_name == "nord" {
            "nord"
        } else if is_dark_theme {
            "catppuccin_mocha"
        } else {
            "papercolor_light"
        };
        let theme = lumis::themes::get(theme_name).ok();

        Self {
            path: PathBuf::new(),
            is_visible: false,
            focused: false,
            is_loading: false,
            text: TextViewerState::with_theme_name(theme_name, theme),
            image: ImageViewerState::default(),
            cancel_flag: None,
        }
    }

    pub fn reset(&mut self) {
        self.image.release_decoded();
        self.text.reset();
    }

    fn cancel_background_load(&mut self) {
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Relaxed);
        }
    }

    fn new_cancel_flag(&mut self) -> Arc<AtomicBool> {
        self.cancel_background_load();
        let flag = Arc::new(AtomicBool::new(false));
        self.cancel_flag = Some(flag.clone());
        flag
    }

    /// Drop the decoded image, its scaled cache and any installed protocol.
    ///
    /// Called when the viewer is hidden so a large decoded image is not held in memory
    /// while it cannot be seen. The image is reloaded the next time the viewer is shown.
    pub fn release_image(&mut self) {
        self.image.release_decoded();
    }

    pub async fn init_picker(&mut self) {
        self.image.init_picker().await;
    }

    #[must_use]
    pub fn is_image(path: &std::path::Path) -> bool {
        if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
            let ext = ext.to_lowercase();
            return matches!(
                ext.as_str(),
                "avif"
                    | "bmp"
                    | "dds"
                    | "exr"
                    | "ff"
                    | "gif"
                    | "hdr"
                    | "ico"
                    | "jpg"
                    | "jpeg"
                    | "png"
                    | "pbm"
                    | "pgm"
                    | "ppm"
                    | "pnm"
                    | "qoi"
                    | "tga"
                    | "tif"
                    | "tiff"
                    | "webp"
            );
        }
        false
    }

    pub fn load_image(
        &mut self,
        path: &std::path::Path,
        provider: &std::sync::Arc<dyn crate::fs::provider::FileSystemProvider>,
    ) {
        self.is_loading = true;
        let flag = self.new_cancel_flag();
        self.image.load_image(path, provider, flag);
    }

    pub async fn load_content(
        &mut self,
        path: &std::path::Path,
        provider: &std::sync::Arc<dyn crate::fs::provider::FileSystemProvider>,
        size: Option<u64>,
        limit_bytes: u64,
        show_hidden: bool,
    ) {
        self.cancel_background_load();
        self.reset();
        self.path.clone_from(&path.to_path_buf());
        if provider.is_dir(path).await {
            self.load_directory(path, provider, show_hidden).await;
            return;
        }

        // RPM metadata view (F3)
        if let Some(ext) = path.extension().and_then(|e| e.to_str())
            && ext.to_lowercase() == "rpm"
            && provider.is_local()
        {
            let handler = crate::fs::archive::rpm::RpmHandler::new(path);
            match handler.get_metadata() {
                Ok(meta) => {
                    self.text.content = meta.lines().map(String::from).collect();
                    return;
                }
                Err(e) => {
                    self.text.content = vec![
                        "RPM package detected.".to_string(),
                        format!("Failed to parse metadata: {e}"),
                        "Falling back to binary view...".to_string(),
                    ];
                    // Don't return, let it fall back
                }
            }
        }

        if Self::is_image(path) {
            self.load_image(path, provider);
            return;
        }

        // Archive tree preview — scan in background to avoid blocking the UI
        if provider.is_local() && crate::fs::archive::looks_like_archive(path) {
            self.is_loading = true;
            let flag = self.new_cancel_flag();
            self.text.spawn_archive_scan(path, flag);
            return;
        }

        let limit = usize::try_from(limit_bytes).unwrap_or(usize::MAX);
        let limit_u64 = limit_bytes;

        // Read small chunk to check for binary and encoding
        let chunk = match provider.read_file_at(&self.path, 0u64, 8192usize).await {
            Ok(buf) => buf,
            Err(e) => {
                self.text.content = vec![format!("Error reading file: {e}")];
                return;
            }
        };

        if crate::large_text::file_reader::is_binary(&chunk) {
            if provider.is_local() {
                let path = self.path.clone();
                // `file` is an external process; run it off the event loop.
                let description =
                    tokio::task::spawn_blocking(move || crate::fs::binary_info::describe(&path))
                        .await
                        .ok()
                        .flatten();
                if let Some(description) = description {
                    let lines = description.lines().map(String::from).collect();
                    self.text.set_wrapped_content(lines);
                    return;
                }
            }
            self.text.content = vec!["Binary file detected".to_string()];
            return;
        }

        // Text: name the language from the extension when it is known, and fall
        // back to the content (shebang, Emacs mode header, HTML/XML doctype)
        // when it is not, so an extension-less script still gets highlighted.
        self.text.language = lumis::languages::Language::guess(
            Some(&self.path.to_string_lossy()),
            &String::from_utf8_lossy(&chunk),
        );

        if let Some(s) = size
            && s > limit_u64
        {
            if provider.is_local() {
                // Try vendored large_text for local files — index in background to avoid
                // blocking the UI event loop
                let encoding = crate::large_text::file_reader::detect_encoding(&chunk);
                self.is_loading = true;
                let flag = self.new_cancel_flag();
                self.text
                    .spawn_large_file_index(path, encoding, s, limit_u64, flag);
                return;
            }

            self.text.content = vec![format!(
                "File too large to display (size: {}, limit: {})",
                crate::fs::utils::format_size(Some(s), false, false),
                crate::fs::utils::format_size(Some(limit_u64), false, false)
            )];
            return;
        }

        self.text.warm_highlight();

        // Now safe to read content up to limit
        match provider.read_file_content(&self.path, limit).await {
            Ok(content) => {
                self.text.content = content.lines().map(String::from).collect();
            }
            Err(e) => {
                self.text.content = vec![format!("Error reading file: {e}")];
            }
        }
    }

    /// Shows the placeholder the viewer uses when the selected entry is the
    /// parent-directory entry (`..`).
    ///
    /// Unlike a real directory, `..` is not previewed: the viewer only names
    /// the entry, so selecting it does not read as a listing of the directory
    /// above.
    pub fn show_parent_directory(&mut self, path: &std::path::Path) {
        self.cancel_background_load();
        self.reset();
        self.path.clone_from(&path.to_path_buf());
        self.text.content = vec![PARENT_DIRECTORY_LABEL.to_string()];
    }

    /// Fills the viewer with a directory preview: the directory's full name
    /// (annotated with its link target when it is reached through a symbolic
    /// link) followed by its children as a vertical listing.
    ///
    /// The plain `content` lines keep scrolling, search and selection working
    /// as for any other viewer content, while [`DirectoryListingRow`]s carry
    /// the type flags the draw pass uses to color the lines like a tab listing.
    async fn load_directory(
        &mut self,
        path: &std::path::Path,
        provider: &std::sync::Arc<dyn crate::fs::provider::FileSystemProvider>,
        show_hidden: bool,
    ) {
        let unix_attributes = provider.unix_attributes();
        let link_target = provider
            .read_link(path)
            .await
            .map(|target| target.to_string_lossy().to_string());

        let name = provider.display_path(path);
        let header = match &link_target {
            Some(target) => format!("{name} -> {target}"),
            None => name.clone(),
        };
        let mut rows = vec![DirectoryListingRow {
            is_header: true,
            entry: FileEntry {
                name,
                is_dir: true,
                is_symlink: link_target.is_some(),
                size: None,
                modified: None,
                attributes: String::new(),
                selected: false,
                full_path: None,
            },
            hidden: false,
            executable: false,
            link_target,
        }];
        let mut content = vec![header];

        match provider.list_dir(path).await {
            Ok(entries) => {
                for entry in entries.iter().filter(|e| e.name != "..") {
                    let hidden = entry.is_hidden(unix_attributes);
                    if hidden && !show_hidden {
                        continue;
                    }
                    rows.push(DirectoryListingRow {
                        is_header: false,
                        entry: entry.clone(),
                        hidden,
                        executable: crate::fs::utils::is_executable(&path.join(&entry.name), entry),
                        link_target: None,
                    });
                    content.push(entry.name.clone());
                }
            }
            Err(e) => content.push(format!("Error reading directory: {e}")),
        }

        self.text.directory_rows = Some(rows);
        self.text.content = content;
    }

    pub fn handle_load_result(&mut self, res: ImageLoadResult) {
        if let Some(p) = res.picker {
            self.image.picker = Some(p);
        }
        if res.load_id == 0 {
            return;
        }
        if res.load_id != self.image.current_load_id || res.path != self.path {
            return;
        }
        self.is_loading = false;
        self.image.image_zoom.reset();
        self.image.image_zoom.image = res.image;
        match res.result {
            Ok(proto) => self.image.install_protocol(proto),
            Err(e) => {
                self.text.content = vec![format!("Error loading image: {e}")];
            }
        }
    }

    pub fn handle_content_load_result(&mut self, res: ContentLoadResult) {
        if res.load_id != self.text.content_load_id || res.path != self.path {
            return;
        }
        self.is_loading = false;
        self.text.content = res.content;
        self.text.archive_rows = res.archive_rows;
        self.text.language = res.language;
        if let Some((reader, indexer)) = res.large_file {
            self.text.large_file_reader = Some(reader);
            self.text.large_file_indexer = Some(indexer);
        }
    }

    /// The active search query, if any.
    #[must_use]
    pub fn search_query(&self) -> &str {
        self.text.search_query()
    }

    #[must_use]
    pub fn total_lines(&self) -> usize {
        self.text.total_lines()
    }

    /// Number of lines that fit in the viewer's visible area (borders excluded).
    #[must_use]
    pub fn visible_lines(geometry: &ViewerGeometry) -> usize {
        geometry.area.height.saturating_sub(2) as usize
    }

    /// Maximum scroll offset so the last line sits at the bottom of the viewport.
    #[must_use]
    pub fn max_scroll_offset(&self, geometry: &ViewerGeometry) -> usize {
        self.text
            .total_lines()
            .saturating_sub(Self::visible_lines(geometry))
    }

    #[must_use]
    pub fn get_selected_text(&self) -> Option<String> {
        self.text.get_selected_text()
    }

    /// Converts a display column to a character index for a given row.
    /// Handles tab expansion (4 spaces) and wide characters.
    #[must_use]
    pub fn display_col_to_char_idx(&self, row: usize, display_col: usize) -> usize {
        self.text.display_col_to_char_idx(row, display_col)
    }

    /// The number of display columns a directory-listing row draws before the
    /// text stored in `content` (its icon plus a trailing space).
    ///
    /// Zero for the header row, for non-listing content, and when icons are
    /// disabled. Mouse coordinates are in rendered columns while selections are
    /// stored in `content` character coordinates, so callers subtract this
    /// before mapping a click to a character.
    #[must_use]
    pub fn rendered_row_prefix(&self, row_idx: usize, icons_enabled: bool) -> usize {
        if !icons_enabled {
            return 0;
        }
        match self
            .text
            .directory_rows
            .as_ref()
            .and_then(|rows| rows.get(row_idx))
        {
            Some(row) if !row.is_header => {
                crate::icons::get_icon(
                    &row.entry.name,
                    row.entry.is_dir,
                    row.entry.is_symlink,
                    row.executable,
                )
                .chars()
                .count()
                    + 1
            }
            _ => 0,
        }
    }

    /// Selects the word or syntax chunk at the given display coordinates.
    pub fn select_word_at(&mut self, row: usize, display_col: usize) {
        self.text.select_word_at(row, display_col);
    }

    /// Maps a rendered column inside the viewer (a click's `inner_x`) to the
    /// `content` display column it points at.
    ///
    /// This applies the horizontal scroll offset and removes any directory-listing
    /// icon prefix, so callers that hit-test the mouse share one mapping with the
    /// draw pass. `icons_enabled` is the global icon setting.
    #[must_use]
    pub fn content_col_at(&self, row: usize, inner_x: usize, icons_enabled: bool) -> usize {
        (inner_x + self.text.horizontal_scroll_offset)
            .saturating_sub(self.rendered_row_prefix(row, icons_enabled))
    }

    pub fn search(&mut self, query: &str, geometry: &ViewerGeometry) -> bool {
        self.text.search(query, geometry.area)
    }

    pub fn search_next(&mut self, geometry: &ViewerGeometry) -> bool {
        self.text.search_next(geometry.area)
    }

    pub fn search_prev(&mut self, geometry: &ViewerGeometry) -> bool {
        self.text.search_prev(geometry.area)
    }

    /// Whether an image is currently displayed zoomed in beyond "fit" (panning is active).
    #[must_use]
    pub fn is_image_zoomed(&self, geometry: &ViewerGeometry) -> bool {
        self.image.is_zoomed(geometry.render_area)
    }

    /// Zoom in one step towards 100%.
    pub fn zoom_image_in(&mut self, geometry: &ViewerGeometry) {
        self.image.zoom_in(geometry.render_area);
    }

    /// Zoom out one step towards "fit".
    pub fn zoom_image_out(&mut self, geometry: &ViewerGeometry) {
        self.image.zoom_out(geometry.render_area);
    }

    /// Pan the displayed window by `(dx, dy)` viewport cells (clamped to image bounds).
    pub fn pan_image(&mut self, dx: i64, dy: i64, geometry: &ViewerGeometry) {
        self.image.pan(dx, dy, geometry.render_area);
    }

    /// Scale factor that fits the image proportionally into the viewport (capped at 1.0).
    #[cfg(test)]
    #[must_use]
    pub fn fit_scale(&self, geometry: &ViewerGeometry) -> f32 {
        self.image.fit_scale(geometry.render_area)
    }

    /// Ensure the image protocol matches the current zoom/pan/`render_area`.
    ///
    /// When zoomed in, a crop of the scaled source image sized to the viewport is produced so
    /// the (larger than viewport) image can be panned. When not zoomed, the full image protocol
    /// is restored. Rebuilds only when the zoom, pan or area changed.
    pub fn prepare_image_protocol(&mut self, geometry: &ViewerGeometry) {
        self.image.prepare_protocol(geometry.render_area);
    }
}

#[cfg(test)]
mod tests;
