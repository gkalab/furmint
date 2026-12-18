//! Delete popup event handler and deletion logic

use crate::app::AppState;
use termina::event::KeyCode;

pub fn handle_delete_event(code: KeyCode, app: &mut AppState) -> bool {
    use crate::handlers::popup_utils::{ChoiceResult, get_choice_with_selection};
    match get_choice_with_selection(code, &mut app.popups.delete.selected_no) {
        ChoiceResult::Confirmed => {
            handle_confirm_delete(app);
            app.popups.reset_popup(crate::app::PopupKind::Delete);
        }
        ChoiceResult::Cancelled => {
            app.popups.reset_popup(crate::app::PopupKind::Delete);
        }
        ChoiceResult::None => {}
    }
    false
}

pub fn handle_init_delete(app: &mut AppState, permanent: bool) {
    if !crate::handlers::popup_utils::active_fs_accepts_writes(app) {
        return;
    }

    let tab = app.active_tab();
    let mut selected: Vec<_> = tab
        .get_selected_entries()
        .iter()
        .map(|e| tab.entry_path(e))
        .collect();

    // Fall back to the entry under the cursor. The cursor always sits on a
    // visible row, so anything under it is on screen.
    if selected.is_empty()
        && let Some(entry) = tab.current_entry()
        && entry.name != ".."
    {
        selected.push(tab.entry_path(entry));
    }

    if selected.is_empty() {
        return;
    }

    let is_remote = !tab.provider.capabilities().is_local();

    // A remote host or archive has no trash: the delete is permanent, so say so
    // explicitly in the prompt instead of silently promoting the safe key.
    app.popups.delete.show(selected, permanent, is_remote);
}

fn delete_scope(
    provider: &dyn crate::fs::provider::FileSystemProvider,
    paths: &[std::path::PathBuf],
    is_permanent: bool,
) -> crate::tasks::OperationScope {
    let context = provider.context_key();
    let mut scope = crate::tasks::OperationScope::new();
    for path in paths {
        scope = scope.touch_path(&context, path);
    }
    if is_permanent {
        scope
    } else {
        scope.with_resource(crate::tasks::OperationResource::Trash)
    }
}

pub fn handle_confirm_delete(app: &mut AppState) {
    let paths = app.popups.delete.selected_paths.clone();
    let is_permanent = app.popups.delete.is_permanent;
    let provider = app.active_tab().provider.clone();

    let name = if is_permanent {
        format!("Deleting {} items permanently", paths.len())
    } else {
        format!("Trashing {} items", paths.len())
    };

    let scope = delete_scope(provider.as_ref(), &paths, is_permanent);

    app.tasks.task_manager.spawn_queued_task_with_scope(
        &name,
        scope,
        move |cancel, tx, id| async move {
            let total = paths.len();
            let mut success = 0;
            let mut succeeded_paths = Vec::new();
            let mut failures = Vec::new();
            for (i, path) in paths.iter().enumerate() {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    if !succeeded_paths.is_empty() {
                        tx.send(crate::tasks::UiEvent::Fs(
                            crate::tasks::FsEvent::SearchPathsRemoved {
                                paths: std::mem::take(&mut succeeded_paths),
                            },
                        ));
                    }
                    tx.send(crate::tasks::UiEvent::Task(
                        crate::tasks::TaskEvent::UpdateStatus {
                            task_id: id,
                            status: crate::tasks::TaskStatus::Cancelled,
                        },
                    ));
                    return;
                }

                let result = if is_permanent {
                    provider
                        .delete_cancellable(path, true, &cancel)
                        .await
                        .map_err(|e| e.to_string())
                } else {
                    let path_buf = path.clone();
                    tokio::task::spawn_blocking(move || {
                        trash::delete(&path_buf).map_err(|e| anyhow::anyhow!(e))
                    })
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("Task join error: {e}")))
                    .map_err(|e| e.to_string())
                };

                match result {
                    Ok(()) => {
                        success += 1;
                        succeeded_paths.push(path.clone());
                    }
                    Err(e) => failures.push(format!("{}: {e}", path.display())),
                }
                tx.send(crate::tasks::UiEvent::Task(
                    crate::tasks::TaskEvent::UpdateProgress {
                        task_id: id,
                        processed: i + 1,
                        total,
                    },
                ));
            }
            if !succeeded_paths.is_empty() {
                tx.send(crate::tasks::UiEvent::Fs(
                    crate::tasks::FsEvent::SearchPathsRemoved {
                        paths: succeeded_paths,
                    },
                ));
            }
            if failures.is_empty() {
                tx.send(crate::tasks::UiEvent::Task(
                    crate::tasks::TaskEvent::UpdateStatus {
                        task_id: id,
                        status: crate::tasks::TaskStatus::Completed,
                    },
                ));
            } else {
                let error_msg = if success > 0 {
                    format!("Completed with errors: {} failed", failures.len())
                } else {
                    format!("Failed: {}", failures[0])
                };
                tx.send(crate::tasks::UiEvent::Task(
                    crate::tasks::TaskEvent::UpdateStatus {
                        task_id: id,
                        status: crate::tasks::TaskStatus::Failed(error_msg),
                    },
                ));
            }
        },
    );

    // Clear selection in active tab if deletion started
    for entry in &mut app.active_tab_mut().entries {
        entry.selected = false;
    }
}

#[cfg(test)]
mod tests;
