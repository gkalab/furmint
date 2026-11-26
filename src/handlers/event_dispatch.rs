//! Application event dispatch: the sole consumer of the app-level UI event
//! bus ([`crate::tasks::UiEvent`]), routing each event to its subsystem
//! handler.

use crate::handlers::navigation::update_viewer_content;

/// Sole dispatcher of the app-level UI event bus
/// ([`crate::tasks::UiEvent`]): routes each event to its subsystem handler.
pub async fn dispatch_ui_event(event: crate::tasks::UiEvent, app: &mut crate::app::AppState) {
    match event {
        crate::tasks::UiEvent::Task(e) => dispatch_task_event(e, app).await,
        crate::tasks::UiEvent::TaskSnapshot { task_id, field } => {
            // Coalesced progress: the bus collapsed a burst of updates for this
            // (task, field) into one notification, which carries the newest
            // value. Everything queued after it is still applied in order.
            if let Some(e) = app.tasks.task_manager.take_coalesced(task_id, field) {
                dispatch_task_event(e, app).await;
            }
        }
        crate::tasks::UiEvent::Ssh(e) => dispatch_ssh_event(e, app).await,
        crate::tasks::UiEvent::Fs(e) => dispatch_fs_event(e, app).await,
        crate::tasks::UiEvent::Alert(e) => dispatch_alert_event(e, app),
    }
}

async fn dispatch_task_event(e: crate::tasks::TaskEvent, app: &mut crate::app::AppState) {
    match e {
        crate::tasks::TaskEvent::UpdateStatus { task_id, status } => {
            handle_update_status(app, task_id, &status).await;
        }
        crate::tasks::TaskEvent::UpdateProgress {
            task_id,
            processed,
            total,
        } => {
            handle_update_progress(app, task_id, processed, total);
        }
        crate::tasks::TaskEvent::UpdateByteProgress {
            task_id,
            processed,
            total,
        } => {
            app.tasks
                .task_manager
                .update_task_byte_progress(task_id, processed, total);
        }
        crate::tasks::TaskEvent::UpdateCurrentFile { task_id, filename } => {
            app.tasks
                .task_manager
                .update_task_current_file(task_id, filename);
        }
        crate::tasks::TaskEvent::SetRsyncMode { task_id, rsync } => {
            app.tasks
                .task_manager
                .update_task_rsync_mode(task_id, rsync);
        }
    }
}

async fn dispatch_ssh_event(e: crate::tasks::SshEvent, app: &mut crate::app::AppState) {
    match e {
        crate::tasks::SshEvent::Connected(ctx) => {
            app.handle_ssh_connected(ctx).await;
        }
        crate::tasks::SshEvent::Reconnected(ctx) => {
            app.handle_ssh_reconnected(ctx).await;
        }
        crate::tasks::SshEvent::ReconnectFailed { session_id, error } => {
            handle_ssh_reconnect_failed(app, &session_id, error);
        }
        crate::tasks::SshEvent::Error { host, user, error } => {
            handle_ssh_error(app, host, user, error);
        }
        crate::tasks::SshEvent::HostKey {
            host,
            port,
            user,
            presented_fp,
            stored_fp,
            key_line,
            password,
            target_path,
            key_auth,
            connection_name,
        } => {
            handle_ssh_host_key(
                app,
                crate::state::host_key::HostKeyPrompt {
                    host,
                    port,
                    user,
                    presented_fp,
                    stored_fp,
                    key_line,
                    password,
                    target_path,
                    key_auth,
                    connection_name,
                },
            );
        }
    }
}

async fn dispatch_fs_event(e: crate::tasks::FsEvent, app: &mut crate::app::AppState) {
    match e {
        crate::tasks::FsEvent::DirSizeCalculated { path, size } => {
            handle_dir_size_calculated(app, &path, size);
        }
        crate::tasks::FsEvent::RemoteReloadCompleted {
            side,
            tab_index,
            current_dir,
            result,
        } => {
            handle_remote_reload_completed(app, side, tab_index, &current_dir, result);
        }
        crate::tasks::FsEvent::ArchiveLoaded {
            side_index,
            provider,
            filename,
            path,
        } => {
            handle_archive_loaded(app, side_index, provider, filename, path).await;
        }
        crate::tasks::FsEvent::ArchiveOpenFailed {
            task_id,
            side_index,
            path,
            message,
        } => {
            handle_archive_open_failed(app, task_id, side_index, &path, &message);
        }
        crate::tasks::FsEvent::FileSearchResults { search_id, entries } => {
            handle_file_search_results(app, search_id, entries);
        }
        crate::tasks::FsEvent::FileSearchFinished { search_id, error } => {
            handle_file_search_finished(app, search_id, error);
        }
        crate::tasks::FsEvent::SearchPathsRemoved { paths } => {
            handle_search_paths_removed(app, &paths);
        }
    }
}

/// Appends one streaming batch to the tab running `search_id`.
///
/// An unknown id means the tab was closed or navigated away from the search; the
/// batch is simply dropped.
fn handle_file_search_results(
    app: &mut crate::app::AppState,
    search_id: usize,
    entries: Vec<crate::fs::utils::FileEntry>,
) {
    for panel in [&mut app.panels.left, &mut app.panels.right] {
        for tab in &mut panel.tabs {
            if tab
                .search_view
                .as_ref()
                .is_some_and(|view| view.search_id == search_id)
            {
                tab.append_search_results(entries);
                return;
            }
        }
    }
}

fn handle_file_search_finished(
    app: &mut crate::app::AppState,
    search_id: usize,
    error: Option<String>,
) {
    for panel in [&mut app.panels.left, &mut app.panels.right] {
        for tab in &mut panel.tabs {
            if tab
                .search_view
                .as_ref()
                .is_some_and(|view| view.search_id == search_id)
            {
                tab.finish_search(error);
                return;
            }
        }
    }
}

fn handle_search_paths_removed(app: &mut crate::app::AppState, paths: &[std::path::PathBuf]) {
    for panel in [&mut app.panels.left, &mut app.panels.right] {
        for tab in &mut panel.tabs {
            tab.prune_removed_paths(paths);
        }
    }
}

fn dispatch_alert_event(e: crate::tasks::AlertEvent, app: &mut crate::app::AppState) {
    match e {
        crate::tasks::AlertEvent::Conflict {
            task_id,
            path,
            conflict_type,
        } => {
            handle_conflict(app, task_id, path, conflict_type);
        }
        crate::tasks::AlertEvent::TaskError {
            task_id,
            path,
            message,
        } => {
            handle_task_error(app, task_id, path, message);
        }
    }
}

async fn handle_update_status(
    app: &mut crate::app::AppState,
    id: usize,
    status: &crate::tasks::TaskStatus,
) {
    app.tasks.task_manager.update_task_status(id, status);
    if let crate::tasks::TaskStatus::Completed = status {
        if app.watcher.is_none() || app.is_any_tab_on_network_share() {
            app.refresh_active_tabs().await;
        } else {
            app.reload_remote();
        }
    }
}

fn handle_update_progress(app: &mut crate::app::AppState, id: usize, p: usize, t: usize) {
    app.tasks.task_manager.update_task_progress(id, p, t);
    app.reload_remote_throttled();
}

fn handle_conflict(
    app: &mut crate::app::AppState,
    id: usize,
    path: std::path::PathBuf,
    conflict_type: crate::tasks::ConflictType,
) {
    app.popups.conflict.show(id, path, conflict_type);
}

fn handle_task_error(app: &mut crate::app::AppState, id: usize, path: String, msg: String) {
    app.popups.error.show(id, path, msg);
}

fn handle_ssh_host_key(
    app: &mut crate::app::AppState,
    prompt: crate::state::host_key::HostKeyPrompt,
) {
    app.popups.host_key.show(prompt);
}

fn handle_dir_size_calculated(app: &mut crate::app::AppState, path: &std::path::Path, size: u64) {
    for panel in [&mut app.panels.left, &mut app.panels.right] {
        for tab in &mut panel.tabs {
            tab.set_dir_size(path.to_path_buf(), size);
            tab.deselect_calculated_dir(path);
        }
    }
}

fn handle_ssh_error(
    app: &mut crate::app::AppState,
    host: String,
    user: String,
    error: crate::ssh::manager::SshError,
) {
    match error {
        crate::ssh::manager::SshError::Network(_)
        | crate::ssh::manager::SshError::Connection(_) => {
            app.popups.ssh_connection.show_error(error.to_string());
        }
        crate::ssh::manager::SshError::HostKey {
            host,
            port,
            presented,
            stored,
            key_line,
        } => {
            // Fallback: should normally be emitted as SshHostKey, but handle direct error too
            app.popups
                .host_key
                .show(crate::state::host_key::HostKeyPrompt {
                    host,
                    port,
                    user,
                    presented_fp: presented,
                    stored_fp: stored,
                    key_line,
                    password: None,
                    target_path: None,
                    key_auth: true,
                    connection_name: None,
                });
        }
        crate::ssh::manager::SshError::Auth(_) => {
            app.popups
                .ssh_password
                .show(String::new(), host, user, Some(error.to_string()));
        }
        crate::ssh::manager::SshError::InvalidInput(msg)
        | crate::ssh::manager::SshError::Internal(msg) => {
            app.popups.ssh_connection.show_error(msg);
        }
    }
}

fn handle_ssh_reconnect_failed(app: &mut crate::app::AppState, session_id: &str, error: String) {
    let sessions = app.ssh_manager.get_all_sessions();
    if let Some(session) = sessions.iter().find(|s| s.session_id == session_id) {
        app.popups.ssh_password.show(
            session.session_id.clone(),
            session.host.clone(),
            session.user.clone(),
            Some(error),
        );
    }
}

fn handle_remote_reload_completed(
    app: &mut crate::app::AppState,
    side: crate::app_state::tabs::PanelSide,
    tab_index: usize,
    current_dir: &std::path::Path,
    result: Result<Vec<crate::fs::utils::FileEntry>, String>,
) {
    let panel = match side {
        crate::app_state::tabs::PanelSide::Left => &mut app.panels.left,
        crate::app_state::tabs::PanelSide::Right => &mut app.panels.right,
    };
    if let Some(tab) = panel.tabs.get_mut(tab_index) {
        tab.is_reloading = false;
        if !tab.is_search() && tab.current_dir == current_dir {
            match result {
                Ok(entries) => {
                    tab.error = None;
                    tab.reload_preserving_state(entries);
                }
                Err(e) => {
                    tab.error = Some(format!("Remote reload failed: {e}"));
                }
            }
        }
    }
}

async fn handle_archive_loaded(
    app: &mut crate::app::AppState,
    side_index: usize,
    wrapper: crate::tasks::ProviderWrapper,
    filename: String,
    path: std::path::PathBuf,
) {
    let provider = wrapper.0;
    // Cache the provider with metadata
    if let Ok(metadata) = std::fs::metadata(&path) {
        let mtime = metadata
            .modified()
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let size = metadata.len();
        app.cache.archive_cache.insert(
            path,
            crate::app::ArchiveCacheEntry {
                mtime,
                size,
                provider: provider.clone(),
                closed_at: None,
            },
        );
    }

    let manager = if side_index == 0 {
        &mut app.panels.left
    } else {
        &mut app.panels.right
    };

    // Create a new tab for the archive
    match crate::app_state::tabs::Tab::with_provider(&std::path::PathBuf::from("/"), provider).await
    {
        Ok(mut tab) => {
            tab.custom_title = Some(filename);
            manager.insert_tab_after_active(tab);

            // Set active panel to this side
            if side_index == 0 {
                app.panels.active = crate::app_state::tabs::PanelSide::Left;
            } else {
                app.panels.active = crate::app_state::tabs::PanelSide::Right;
            }
        }
        Err(e) => {
            // If we fail to create the tab, show error on the active tab of that side
            manager.active_tab_mut().error = Some(format!("Failed to create archive tab: {e}"));
        }
    }
    // The new tab was listed with the default (hidden shown); reconcile it.
    app.apply_show_hidden();
    // The archive tab is now active; refresh the viewer for its selected entry.
    update_viewer_content(app).await;
}

/// Reports a failed archive open on the panel status line of the side that requested it.
fn handle_archive_open_failed(
    app: &mut crate::app::AppState,
    task_id: usize,
    side_index: usize,
    path: &std::path::Path,
    message: &str,
) {
    app.tasks.task_manager.mark_error_reported(task_id);

    let manager = if side_index == 0 {
        &mut app.panels.left
    } else {
        &mut app.panels.right
    };

    manager.active_tab_mut().error = Some(format!(
        "Failed to open archive '{}': {message}",
        path.display()
    ));
}
