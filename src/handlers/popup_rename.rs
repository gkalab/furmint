//! Rename popup event handler and helpers

use crate::app::AppState;

use termina::event::{KeyCode, Modifiers};

pub fn handle_init_rename(app: &mut AppState) {
    if !crate::handlers::popup_utils::active_fs_accepts_writes(app) {
        return;
    }

    let entry = app.active_tab().current_entry().cloned();
    let parent_dir = entry.as_ref().and_then(|entry| {
        app.active_tab()
            .entry_path(entry)
            .parent()
            .map(std::path::Path::to_path_buf)
    });

    if let (Some(entry), Some(parent_dir)) = (entry, parent_dir) {
        if entry.name == ".." {
            return;
        }
        app.popups.rename.show(entry.name, parent_dir, entry.is_dir);
    }
}

pub async fn handle_rename_event(code: KeyCode, modifiers: Modifiers, app: &mut AppState) -> bool {
    if app.popups.rename.show_overwrite_confirm {
        use crate::handlers::popup_utils::handle_button_nav;

        if handle_button_nav(code, &mut app.popups.rename.focused_button, 2) {
            return false;
        }

        match code {
            KeyCode::Enter if app.popups.rename.focused_button == 1 => {
                perform_rename(app, true).await;
                app.popups.reset_popup(crate::app::PopupKind::Rename);
            }
            KeyCode::Char('y' | 'Y') => {
                perform_rename(app, true).await;
                app.popups.reset_popup(crate::app::PopupKind::Rename);
            }
            KeyCode::Enter | KeyCode::Char('n' | 'N') | KeyCode::Escape => {
                app.popups.rename.show_overwrite_confirm = false;
                app.popups.reset_popup(crate::app::PopupKind::Rename);
            }
            _ => {}
        }
        return false;
    }

    match code {
        KeyCode::Escape => {
            app.popups.reset_popup(crate::app::PopupKind::Rename);
        }
        KeyCode::Enter => {
            if app.popups.rename.new_name.text() == app.popups.rename.original_name {
                app.popups.reset_popup(crate::app::PopupKind::Rename);
            } else {
                let new_path = app
                    .popups
                    .rename
                    .parent_dir
                    .join(app.popups.rename.new_name.text());
                if app.active_tab().provider.exists(&new_path).await {
                    if app.popups.rename.is_dir {
                        app.popups.rename.error =
                            Some("Error: Target directory exists".to_string());
                    } else {
                        app.popups.rename.show_overwrite_confirm = true;
                    }
                } else {
                    perform_rename(app, false).await;
                    app.popups.reset_popup(crate::app::PopupKind::Rename);
                }
            }
        }
        _ => {
            let _ = app
                .popups
                .rename
                .new_name
                .handle_key(code, modifiers, false);
            if app.popups.rename.error.is_some() {
                app.popups.rename.error = None;
            }
        }
    }
    false
}

pub(crate) async fn perform_rename(app: &mut AppState, overwrite: bool) {
    let old_path = app
        .popups
        .rename
        .parent_dir
        .join(&app.popups.rename.original_name);
    let new_path = app
        .popups
        .rename
        .parent_dir
        .join(app.popups.rename.new_name.text());

    let new_name = app.popups.rename.new_name.text().to_string();
    let panel = app.active_tab_mut();
    let result = if overwrite && panel.provider.exists(&new_path).await {
        match panel.provider.delete(&new_path, false).await {
            Ok(()) => panel.provider.rename(&old_path, &new_path).await,
            Err(e) => Err(e),
        }
    } else {
        panel.provider.rename(&old_path, &new_path).await
    };

    match result {
        Ok(()) if panel.is_search() => {
            // A streamed result list is a snapshot of the search root, not a
            // listing of it: rewrite the affected rows in place.
            panel.apply_search_rename(&old_path, &new_path, &new_name);
            if app.is_any_tab_on_network_share() {
                app.refresh_active_tabs().await;
            }
        }
        Ok(()) => {
            // panel is already borrowed mutably
            match panel.provider.list_dir(&panel.current_dir).await {
                Ok(entries) => {
                    panel.entries = entries;
                    panel.sort_entries();
                    // The new name may be withheld by the file filter or the
                    // hidden-file setting, in which case leave the cursor where
                    // `sort_entries` put it.
                    if let Some(row) = panel
                        .entries
                        .iter()
                        .position(|e| e.name == new_name)
                        .and_then(|idx| panel.entry_index_to_visible_row(idx))
                    {
                        panel.cursor = row;
                    }
                    if app.is_any_tab_on_network_share() {
                        app.refresh_active_tabs().await;
                    }
                }
                Err(e) => {
                    panel.error = Some(format!("Error refreshing directory: {e}"));
                }
            }
        }
        Err(e) => {
            app.active_tab_mut().error = Some(format!("Error renaming: {e}"));
        }
    }
}

#[cfg(test)]
mod tests;
