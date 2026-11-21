use crate::app::AppState;
use crate::config::KeyboardConfig;
use crate::handlers::event_dispatch::dispatch_ui_event;
use crate::handlers::navigation::reset_expired_search;
use crate::handlers::terminal::{disable_mouse_capture, enable_mouse_capture};
use crate::theme::ThemePalette;
use ratatui::Terminal;
use termina::EventReader;
use termina::event::Event;
use tokio::sync::mpsc::UnboundedReceiver;

#[must_use]
pub fn spawn_input_polling(
    input_tx: tokio::sync::mpsc::UnboundedSender<Event>,
    reader: EventReader,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            if input_tx.is_closed() {
                break;
            }
            match tokio::task::spawn_blocking({
                let reader = reader.clone();
                move || reader.poll(Some(std::time::Duration::from_millis(100)), |_| true)
            })
            .await
            {
                Ok(Ok(true)) => {
                    let reader = reader.clone();
                    match tokio::task::spawn_blocking(move || reader.read(|_| true)).await {
                        Ok(Ok(ev)) => {
                            if input_tx.send(ev).is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                Ok(Ok(false)) => {}
                Ok(Err(_)) | Err(_) => break,
            }
        }
    })
}

/// Returns true if the input polling task is not running and a new one must
/// be spawned: either the handle was taken (e.g. by `SuspendedUi`) or the
/// task has finished, which happens when `reader.poll`/`read` errored.
#[must_use]
pub(crate) fn input_polling_needs_respawn(handle: Option<&tokio::task::JoinHandle<()>>) -> bool {
    !matches!(handle, Some(h) if !h.is_finished())
}

/// (Re)spawns the input polling task if it is missing or has died, so the
/// app never keeps running with a dead `Some(handle)` and no keyboard input.
pub(crate) fn ensure_input_polling(
    app: &mut AppState,
    input_tx: &tokio::sync::mpsc::UnboundedSender<Event>,
    reader: &EventReader,
) {
    if !input_polling_needs_respawn(app.input_polling_handle.as_ref()) {
        return;
    }
    app.input_polling_handle = Some(spawn_input_polling(input_tx.clone(), reader.clone()));
}

/// Input event sources for the event loop.
pub(crate) struct EventSources<'a> {
    pub reader: EventReader,
    pub watcher_rx: &'a mut UnboundedReceiver<crate::fs::watcher::WatcherEvent>,
    pub task_rx: &'a mut UnboundedReceiver<crate::tasks::UiEvent>,
    pub image_load_rx: &'a mut UnboundedReceiver<crate::state::ImageLoadResult>,
    pub content_load_rx: &'a mut UnboundedReceiver<crate::state::ContentLoadResult>,
    pub highlight_rx: &'a mut UnboundedReceiver<crate::state::HighlightBatch>,
}

/// Runs the main event loop for the application.
///
/// # Errors
///
/// Returns an error if the event loop encounters an unrecoverable error.
pub(crate) async fn run_event_loop<B>(
    terminal: &mut Terminal<B>,
    app: &mut AppState,
    palette: &ThemePalette,
    keyboard: KeyboardConfig,
    sources: EventSources<'_>,
) -> anyhow::Result<Option<crate::app::PendingAction>>
where
    B: ratatui::backend::Backend,
    B::Error: Send + Sync + 'static,
{
    // Create channel for terminal events
    let (input_tx, mut input_rx) = tokio::sync::mpsc::unbounded_channel();

    // Start input polling and store handle
    app.input_polling_handle = Some(spawn_input_polling(
        input_tx.clone(),
        sources.reader.clone(),
    ));

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));

    // Drives fast UI updates: viewer selection auto-scroll while dragging past
    // the edge, and the file-search busy spinner animation.
    let mut fast_tick_interval = tokio::time::interval(std::time::Duration::from_millis(50));
    fast_tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut last_spinner_frame: Option<char> = None;

    let mut should_exit = false;
    let mut mouse_capture_active = app.global.mouse.unwrap_or(true);

    // Initial draw
    draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;

    while !should_exit {
        // Automatically resume input polling if it was taken by a handler
        // or if the polling task died (e.g. on a reader error).
        ensure_input_polling(app, &input_tx, &sources.reader);

        tokio::select! {
                            // Handle watcher events
                            Some(event) = sources.watcher_rx.recv() => {
                                handle_watcher_event(event, app).await;
                                app.sync_watcher();
                                draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                            }
                            // Handle input events
                            Some(event) = input_rx.recv() => {
                let mut exit = handle_event(event, app, &keyboard).await;
                // Drain any other immediately available events to prevent buffering
                // This allows skipping frames if input is faster than rendering
        while !exit {
            match input_rx.try_recv() {
                Ok(ev) => {
                    if handle_event(ev, app, &keyboard).await {
                        exit = true;
                    }
                }
                Err(_) => break,
            }
        }

                                if exit {
                                    should_exit = true;
                                } else {
                                    draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                                }

                                // Sync watcher if navigation happened
                                app.sync_watcher();
                            }
                            // Handle task events
                            Some(event) = sources.task_rx.recv() => {
                                let redraw = !matches!(
                                    event,
                                    crate::tasks::UiEvent::Fs(
                                        crate::tasks::FsEvent::FileSearchResults { .. }
                                    )
                                ) || !app.any_popup_visible();
                                dispatch_ui_event(event, app).await;
                                if redraw {
                                    draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                                }
                            }
                            _ = interval.tick() => {
                                handle_interval_tick(app);
                                draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                            }
                            // Keep scrolling a held viewer selection drag, or advance the search spinner animation.
                            _ = fast_tick_interval.tick() => {
                                let autoscroll = crate::handlers::mouse::tick_viewer_autoscroll(app);
                                if autoscroll || check_spinner_changed(app, &mut last_spinner_frame) {
                                    draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                                }
                            }
                            // Handle image resize requests immediately and off-thread
                            Some(request) = async {
                                if let Some(rx) = app.file_viewer.image.resize_receiver() {
                                    rx.recv().await
                                } else {
                                    std::future::pending().await
                                }
                            } => {
                                let encoded = tokio::task::spawn_blocking(move || -> Result<ratatui_image::thread::ResizeResponse, _> {
                                    request.resize_encode()
                                }).await.ok().and_then(std::result::Result::ok);

                                if let (Some(encoded), Some(protocol)) = (encoded, &mut app.file_viewer.image.protocol) {
                                    let _ = protocol.update_resized_protocol(encoded);
                                    draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                                }
                            }
                            // Handle image load results
                            Some(load_result) = sources.image_load_rx.recv() => {
                                app.file_viewer.handle_load_result(load_result);
                                draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                            }
                            // Handle content load results (archive scans, etc.)
                            Some(content_result) = sources.content_load_rx.recv() => {
                                app.file_viewer.handle_content_load_result(content_result);
                                draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                            }
                            // Handle syntax-highlighted lines from the worker
                            Some(batch) = sources.highlight_rx.recv() => {
                                app.file_viewer.text.apply_highlight_batch(batch);
                                draw_ui(terminal, app, palette, &keyboard, &mut mouse_capture_active)?;
                            }
                            else => break,
                        }
        if let Some(action) = app.pending_action.take() {
            return Ok(Some(action));
        }
    }
    // Clear terminal
    crate::handlers::suspended_ui::clear_terminal_screen()?;
    Ok(None)
}

async fn handle_watcher_event(event: crate::fs::watcher::WatcherEvent, app: &mut AppState) {
    match event {
        crate::fs::watcher::WatcherEvent::FileSystemChange(paths) => {
            async fn handle_tab(
                tab: &mut crate::app_state::tabs::Tab,
                paths: &[std::path::PathBuf],
            ) {
                // Watcher only supports local filesystem; a search tab is a
                // streamed snapshot and is never reloaded from disk.
                if !tab.provider.is_local() || tab.is_search() {
                    return;
                }

                // Check info about current directory
                let current_exists = tab.current_dir.exists();

                if !current_exists {
                    // Directory removed, try to go up
                    let _ = tab.go_up().await;
                }

                // Check if we need to reload
                let needs_reload = paths
                    .iter()
                    .any(|p| p == &tab.current_dir || p.parent() == Some(&tab.current_dir));

                if needs_reload && let Ok(entries) = tab.provider.list_dir(&tab.current_dir).await {
                    tab.reload_preserving_state(entries);
                }
            }

            for tab in &mut app.panels.left.tabs {
                handle_tab(tab, &paths).await;
            }
            for tab in &mut app.panels.right.tabs {
                handle_tab(tab, &paths).await;
            }
        }
        crate::fs::watcher::WatcherEvent::RemoteReloadRequested => {
            app.reload_remote();
        }
        crate::fs::watcher::WatcherEvent::Error(msg) => {
            // Fallback only: a tab error from a failed navigation or
            // refresh is more specific and must not be clobbered.
            let tab = app.active_tab_mut();
            if tab.error.is_none() {
                tab.error = Some(format!("File watcher error: {msg}"));
            }
        }
    }
}

fn draw_ui<B>(
    terminal: &mut Terminal<B>,
    app: &mut AppState,
    palette: &ThemePalette,
    keyboard: &KeyboardConfig,
    mouse_capture_active: &mut bool,
) -> anyhow::Result<()>
where
    B: ratatui::backend::Backend,
    B::Error: Send + Sync + 'static,
{
    let should_mouse_be_active = app.global.mouse.unwrap_or(true);
    if should_mouse_be_active != *mouse_capture_active {
        if should_mouse_be_active {
            let _ = enable_mouse_capture();
        } else {
            let _ = disable_mouse_capture();
        }
        *mouse_capture_active = should_mouse_be_active;
    }

    let size = terminal
        .size()
        .map_err(|e| anyhow::anyhow!("Failed to get terminal size: {e}"))?;
    let viewer_side = if app.file_viewer.is_visible {
        Some(app.panels.active.opposite())
    } else {
        None
    };
    let screen = ratatui::layout::Rect {
        x: 0,
        y: 0,
        width: size.width,
        height: size.height,
    };
    app.layout = crate::layout::compute_layout(
        screen,
        &app.panels.left.tabs,
        &app.panels.right.tabs,
        viewer_side,
        app.global.icons.unwrap_or(false),
    );
    app.layout.popups = crate::popup_layout::compute_popup_layout(app, screen);

    terminal.draw(|f| {
        crate::ui::main_ui::draw_main_layout(f, app, palette);
        crate::ui::main_ui::draw_all_popups(f, app, palette, keyboard);
    })?;
    Ok(())
}

/// Returns true if the event is a quit event (Ctrl-q or Esc)
pub async fn handle_event(ev: Event, app: &mut AppState, keyboard: &KeyboardConfig) -> bool {
    crate::handlers::main_handler::route_event(ev, app, keyboard).await
}

/// Advances the search spinner frame and returns `true` when a redraw is needed.
///
/// Returns `false` while a modal dialog is open so periodic terminal redraws do not
/// cause the dialog's text cursor to flicker.
fn check_spinner_changed(app: &AppState, last_frame: &mut Option<char>) -> bool {
    if app.any_popup_visible() {
        return false;
    }
    let current = app.search_spinner_frame();
    if current.is_some() && current != *last_frame {
        *last_frame = current;
        true
    } else {
        if current.is_none() {
            *last_frame = None;
        }
        false
    }
}

fn handle_interval_tick(app: &mut AppState) {
    app.tasks.task_manager.cleanup_tasks();
    app.cleanup_archive_cache();
    reset_expired_search(app);
    if let Some(w) = &mut app.watcher {
        let _ = w.poll();
    }
    if let Some(w) = &mut app.remote_watcher {
        let _ = w.poll();
    }
}

#[cfg(test)]
mod tests;
