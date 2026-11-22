//! Recursive file search: the **Find Files** dialog, its worker and the tab
//! that streams the results.
//!
//! The walk is deliberately not a [`crate::tasks::TaskManager`] task: it is a
//! plain `tokio::spawn` that reports through the [`crate::tasks::EventBus`] and
//! is cancelled through the flag owned by the result tab's
//! [`crate::app_state::tabs::SearchView`]. Closing the tab or navigating away
//! therefore always stops it.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use globset::GlobMatcher;
use termina::event::{KeyCode, Modifiers};

use crate::app::AppState;
use crate::fs::provider::FileSystemProvider;
use crate::fs::utils::FileEntry;
use crate::tasks::{EventBus, FsEvent, UiEvent};

static NEXT_SEARCH_ID: AtomicUsize = AtomicUsize::new(1);

fn next_search_id() -> usize {
    NEXT_SEARCH_ID.fetch_add(1, Ordering::Relaxed)
}

pub fn handle_init_file_search(app: &mut AppState) {
    app.popups.file_search.show();
}

#[allow(clippy::unused_async)] // uniform popup-handler signature, awaited by the registry
pub async fn handle_file_search_event(
    code: KeyCode,
    modifiers: Modifiers,
    app: &mut AppState,
) -> bool {
    match code {
        KeyCode::Escape => {
            app.popups.reset_popup(crate::app::PopupKind::FileSearch);
        }
        KeyCode::Enter => {
            confirm_search(app);
        }
        _ => {
            let _ = app
                .popups
                .file_search
                .query
                .handle_key(code, modifiers, false);
            app.popups.file_search.error = None;
        }
    }
    false
}

/// Reads the dialog's term, validates it and starts the walk.
///
/// An empty term does nothing at all: the dialog stays open, no error is shown
/// and no tab is created.
fn confirm_search(app: &mut AppState) {
    let term = app.popups.file_search.query.text().to_string();
    if term.is_empty() {
        return;
    }
    match crate::state::compile_glob(&term) {
        Ok(matcher) => {
            app.popups.reset_popup(crate::app::PopupKind::FileSearch);
            start_file_search(app, term, matcher);
        }
        Err(error) => {
            app.popups.file_search.error = Some(error.to_string());
        }
    }
}

/// Inserts a search tab after the active one and spawns the walk.
pub fn start_file_search(app: &mut AppState, term: String, matcher: GlobMatcher) {
    let search_id = next_search_id();
    let (root, provider, show_hidden, sort, unix_attributes) = {
        let tab = app.active_tab();
        (
            tab.current_dir.clone(),
            tab.provider.clone(),
            tab.show_hidden,
            tab.sort,
            tab.provider.unix_attributes(),
        )
    };

    let tab = crate::app_state::tabs::Tab::new_search(
        provider.clone(),
        root.clone(),
        term,
        search_id,
        show_hidden,
        sort,
    );
    let cancel = tab
        .search_view
        .as_ref()
        .map(|view| view.cancel.clone())
        .unwrap_or_default();
    app.active_tab_manager_mut().insert_tab_after_active(tab);
    app.apply_show_hidden();

    let tx = app.tasks.task_manager.get_tx();
    tokio::spawn(run_file_search(
        provider,
        root,
        matcher,
        show_hidden,
        unix_attributes,
        cancel,
        tx,
        search_id,
    ));
}

/// Walks `root` depth-first, streaming one result batch per directory.
///
/// When the backend can run the host's `find` command (local Unix, SFTP), that
/// single traversal is used instead; the directory walk below is the fallback
/// for archives, Windows local files, and hosts without `find`.
///
/// Errors below the root are ignored: an unreadable subdirectory simply yields
/// no matches. A failure to list the root itself is reported through
/// [`FsEvent::FileSearchFinished`].
#[allow(clippy::too_many_arguments)]
pub async fn run_file_search(
    provider: Arc<dyn FileSystemProvider>,
    root: PathBuf,
    matcher: GlobMatcher,
    show_hidden: bool,
    unix_attributes: bool,
    cancel: Arc<AtomicBool>,
    tx: EventBus,
    search_id: usize,
) {
    let native = {
        let mut emit = |batch: Vec<FileEntry>| {
            tx.send(UiEvent::Fs(FsEvent::FileSearchResults {
                search_id,
                entries: batch,
            }));
        };
        provider
            .search_native(&root, &matcher, show_hidden, &cancel, &mut emit)
            .await
    };
    match native {
        Some(Ok(())) => {
            tx.send(UiEvent::Fs(FsEvent::FileSearchFinished {
                search_id,
                error: None,
            }));
            return;
        }
        Some(Err(error)) => {
            // `find` started but died partway through: its output is
            // untrustworthy, report the failure instead of the walk's.
            tx.send(UiEvent::Fs(FsEvent::FileSearchFinished {
                search_id,
                error: Some(format!(
                    "Failed to search '{}': {error}",
                    root.to_string_lossy()
                )),
            }));
            return;
        }
        // `None` means the backend cannot run the host's `find` (no `find`,
        // unsupported platform, archives): the walk below is the authoritative
        // result.
        None => {}
    }

    let mut error = None;
    // Iterative DFS. Children are pushed in reverse so the next directory
    // visited is the first one encountered, giving deterministic pre-order.
    let mut stack = vec![root.clone()];

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }

        let entries = match provider.list_dir(&dir).await {
            Ok(entries) => entries,
            Err(e) => {
                if dir == root {
                    error = Some(format!("Failed to read '{}': {e}", dir.to_string_lossy()));
                }
                continue;
            }
        };

        let mut batch = Vec::new();
        let mut children = Vec::new();
        for entry in &entries {
            if entry.name == ".." {
                continue;
            }
            if !show_hidden && entry.is_hidden(unix_attributes) {
                continue;
            }
            // A symlinked directory is listed as a directory so it can be
            // entered, but following it here could loop the walk.
            if entry.is_dir && !entry.is_symlink {
                children.push(dir.join(&entry.name));
            }
            if matcher.is_match(&entry.name) {
                let mut found = entry.clone();
                found.full_path = Some(dir.join(&entry.name));
                batch.push(found);
            }
        }

        if !batch.is_empty() {
            tx.send(UiEvent::Fs(FsEvent::FileSearchResults {
                search_id,
                entries: batch,
            }));
        }

        for child in children.into_iter().rev() {
            stack.push(child);
        }
    }

    tx.send(UiEvent::Fs(FsEvent::FileSearchFinished {
        search_id,
        error,
    }));
}

#[cfg(test)]
mod tests;
