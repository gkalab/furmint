use super::*;

#[tokio::test]
async fn test_task_cleanup() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut manager = TaskManager::new(tx);

    let id = manager.spawn_task("test", |_cancel, _tx, _id| async move {});

    // Task should be running
    assert_eq!(manager.get_tasks().len(), 1);
    assert_eq!(manager.get_tasks()[0].status, TaskStatus::Running);

    // Mark as completed
    manager.update_task_status(id, &TaskStatus::Completed);

    // Should NOT be removed immediately
    assert_eq!(manager.get_tasks().len(), 1);
    assert_eq!(manager.get_tasks()[0].status, TaskStatus::Completed);
    assert!(manager.get_tasks()[0].completed_at.is_some());

    // Cleanup should not remove it yet (it's new)
    manager.cleanup_tasks();
    assert_eq!(manager.get_tasks().len(), 1);
}

#[tokio::test]
async fn test_task_order_descending() {
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let id1 = tm.spawn_task("task 1", |_cancel, _tx, _id| async move {});
    let id2 = tm.spawn_task("task 2", |_cancel, _tx, _id| async move {});
    let id3 = tm.spawn_task("task 3", |_cancel, _tx, _id| async move {});

    let tasks = tm.get_tasks();
    assert_eq!(tasks.len(), 3);
    // Should be id3, id2, id1
    assert_eq!(tasks[0].id, id3);
    assert_eq!(tasks[1].id, id2);
    assert_eq!(tasks[2].id, id1);

    // Verify selected task id mapping matches visual order
    tm.selected_index = 0;
    assert_eq!(tm.get_selected_task_id(), Some(id3));
    tm.selected_index = 2;
    assert_eq!(tm.get_selected_task_id(), Some(id1));
}

#[tokio::test]
async fn test_task_selection_navigation() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);
    tm.spawn_task("task1", |_c, _tx, _id| async {});
    tm.spawn_task("task2", |_c, _tx, _id| async {});

    assert_eq!(tm.selected_index(), 0);
    tm.move_selection_down();
    assert_eq!(tm.selected_index(), 1);
    tm.move_selection_down(); // should clamp
    assert_eq!(tm.selected_index(), 1);
    tm.move_selection_up();
    assert_eq!(tm.selected_index(), 0);
    tm.move_selection_up(); // should clamp
    assert_eq!(tm.selected_index(), 0);
}

#[tokio::test]
async fn test_task_status_updates() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);
    let id = tm.spawn_task("task1", |_c, _tx, _id| async {});

    tm.update_task_status(id, &TaskStatus::Completed);
    let tasks = tm.get_tasks();
    assert!(matches!(tasks[0].status, TaskStatus::Completed));
    assert!(tasks[0].completed_at.is_some()); // completed_at should be set

    tm.update_task_progress(id, 50, 100);
    let tasks = tm.get_tasks();
    assert_eq!(tasks[0].progress, Some((50, 100)));
}

#[tokio::test]
async fn test_cancel_task_aborts_worker() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);
    let id = tm.spawn_task("task1", |_c, _tx, _id| async {
        // Never completes on its own — only abort can end this.
        std::future::pending::<()>().await;
    });

    assert!(tm.has_running_tasks());
    tm.cancel_task(id);
    let task = &tm.tasks[&id];
    assert!(task.cancel_flag.load(Ordering::Relaxed));
    assert!(
        task.handle.is_none(),
        "worker handle should have been aborted"
    );
    assert_eq!(task.status, TaskStatus::Cancelled);
    assert!(!tm.has_running_tasks());
}

#[tokio::test]
async fn test_queued_tasks_admit_one_at_a_time() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let copy = tm.spawn_queued_task("copy", |_c, _tx, _id| async {});
    let move_task = tm.spawn_queued_task("move", |_c, _tx, _id| async {});

    assert_eq!(tm.tasks[&copy].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&move_task].status, TaskStatus::Queued);
    assert!(
        tm.tasks[&move_task].handle.is_none(),
        "a queued worker must not be spawned yet"
    );

    tm.update_task_status(copy, &TaskStatus::Completed);

    assert_eq!(tm.tasks[&move_task].status, TaskStatus::Running);
    assert!(tm.tasks[&move_task].handle.is_some());
    assert!(tm.queued.is_empty());
}

#[tokio::test]
async fn test_queued_tasks_are_admitted_fifo() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let first = tm.spawn_queued_task("first", |_c, _tx, _id| async {});
    let second = tm.spawn_queued_task("second", |_c, _tx, _id| async {});
    let third = tm.spawn_queued_task("third", |_c, _tx, _id| async {});

    tm.update_task_status(first, &TaskStatus::Completed);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&third].status, TaskStatus::Queued);

    tm.update_task_status(second, &TaskStatus::Failed("boom".to_string()));
    assert_eq!(tm.tasks[&third].status, TaskStatus::Running);
}

#[tokio::test]
async fn test_read_only_tasks_are_not_queued() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let destructive = tm.spawn_queued_task("copy", |_c, _tx, _id| async {});
    let read_only = tm.spawn_task("calculate size", |_c, _tx, _id| async {});

    assert_eq!(tm.tasks[&destructive].status, TaskStatus::Running);
    assert_eq!(
        tm.tasks[&read_only].status,
        TaskStatus::Running,
        "read-only work must not wait behind destructive work"
    );
}

#[tokio::test]
async fn test_cancelling_a_queued_task_never_starts_it() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);
    let started = Arc::new(AtomicBool::new(false));

    let first = tm.spawn_queued_task("copy", |_c, _tx, _id| async {});
    let started_in_worker = Arc::clone(&started);
    let second = tm.spawn_queued_task("move", move |_c, _tx, _id| async move {
        started_in_worker.store(true, Ordering::Relaxed);
    });

    tm.cancel_task(second);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Cancelled);

    tm.update_task_status(first, &TaskStatus::Completed);
    tokio::task::yield_now().await;

    assert!(
        !started.load(Ordering::Relaxed),
        "a cancelled queued worker must never run"
    );
    assert_eq!(tm.tasks[&second].status, TaskStatus::Cancelled);
}

#[tokio::test]
async fn test_cancel_all_drops_queued_tasks() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let first = tm.spawn_queued_task("copy", |_c, _tx, _id| async {
        std::future::pending::<()>().await;
    });
    let second = tm.spawn_queued_task("move", |_c, _tx, _id| async {});

    tm.cancel_all_tasks();

    assert_eq!(tm.tasks[&first].status, TaskStatus::Cancelled);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Cancelled);
    assert!(tm.queued.is_empty());
    assert!(!tm.has_running_tasks());
}

fn local_scope(paths: &[&str]) -> OperationScope {
    let context = crate::fs::provider::ContextKey::Local;
    let mut scope = OperationScope::new();
    for path in paths {
        scope = scope.touch_path(&context, std::path::Path::new(path));
    }
    scope
}

#[tokio::test]
async fn test_disjoint_directory_operations_run_in_parallel() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let first = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/src-one/file", "/dst-one/file"]),
        |_c, _tx, _id| async {},
    );
    let second = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/src-two/file", "/dst-two/file"]),
        |_c, _tx, _id| async {},
    );

    assert_eq!(tm.tasks[&first].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Running);
    assert!(tm.tasks[&first].handle.is_some());
    assert!(tm.tasks[&second].handle.is_some());
    assert!(tm.queued.is_empty());
    assert_eq!(tm.running_operations.len(), 2);
}

#[tokio::test]
async fn test_operations_touching_same_directory_are_queued() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let first = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/src/file1", "/dst/file1"]),
        |_c, _tx, _id| async {},
    );
    let second = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/src/file2", "/dst/file2"]),
        |_c, _tx, _id| async {},
    );

    assert_eq!(tm.tasks[&first].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Queued);
    assert!(tm.tasks[&second].handle.is_none());

    tm.update_task_status(first, &TaskStatus::Completed);

    assert_eq!(tm.tasks[&second].status, TaskStatus::Running);
    assert!(tm.tasks[&second].handle.is_some());
    assert!(tm.queued.is_empty());
}

#[tokio::test]
async fn test_nested_directory_trees_conflict() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let outer = tm.spawn_queued_task_with_scope(
        "delete",
        local_scope(&["/project"]),
        |_c, _tx, _id| async {},
    );
    let inner = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/project/sub/file"]),
        |_c, _tx, _id| async {},
    );

    assert_eq!(tm.tasks[&outer].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&inner].status, TaskStatus::Queued);
}

#[tokio::test]
async fn test_different_filesystem_contexts_do_not_conflict() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);
    let local = local_scope(&["/shared/file"]);
    let remote_context = crate::fs::provider::ContextKey::Ssh {
        user: "test".to_string(),
        host: "remote".to_string(),
        port: 22,
    };
    let remote =
        OperationScope::new().touch_path(&remote_context, std::path::Path::new("/shared/file"));

    let first = tm.spawn_queued_task_with_scope("copy", local, |_c, _tx, _id| async {});
    let second = tm.spawn_queued_task_with_scope("copy", remote, |_c, _tx, _id| async {});

    assert_eq!(tm.tasks[&first].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Running);
}

#[tokio::test]
async fn test_non_conflicting_task_bypasses_conflicting_queue() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let first = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/dir-a/file"]),
        |_c, _tx, _id| async {},
    );
    let blocked = tm.spawn_queued_task_with_scope(
        "move",
        local_scope(&["/dir-a/other"]),
        |_c, _tx, _id| async {},
    );
    let independent = tm.spawn_queued_task_with_scope(
        "delete",
        local_scope(&["/dir-b/file"]),
        |_c, _tx, _id| async {},
    );

    assert_eq!(tm.tasks[&first].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&blocked].status, TaskStatus::Queued);
    assert_eq!(tm.tasks[&independent].status, TaskStatus::Running);

    tm.update_task_status(first, &TaskStatus::Completed);

    assert_eq!(tm.tasks[&blocked].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&independent].status, TaskStatus::Running);
    assert!(tm.queued.is_empty());
}

#[tokio::test]
async fn test_path_scope_is_normalized() {
    let context = crate::fs::provider::ContextKey::Local;
    let a = OperationScope::new().touch_path(&context, std::path::Path::new("/a/./b/../c/file"));
    let b = OperationScope::new().touch_path(&context, std::path::Path::new("/a/c/file"));

    assert!(a.conflicts_with(&b));
}

#[tokio::test]
async fn test_shared_resource_conflicts_but_not_unrelated_paths() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let trash = OperationScope::new().with_resource(OperationResource::Trash);
    let first = tm.spawn_queued_task_with_scope("trash", trash.clone(), |_c, _tx, _id| async {});
    let second = tm.spawn_queued_task_with_scope("empty trash", trash, |_c, _tx, _id| async {});
    let copy = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/unrelated/file"]),
        |_c, _tx, _id| async {},
    );

    assert_eq!(tm.tasks[&first].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Queued);
    assert_eq!(tm.tasks[&copy].status, TaskStatus::Running);
}

#[tokio::test]
async fn test_cancelling_one_parallel_operation_releases_only_its_scope() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let first = tm.spawn_queued_task_with_scope(
        "copy",
        local_scope(&["/dir-a/file"]),
        |_c, _tx, _id| async {},
    );
    let blocked = tm.spawn_queued_task_with_scope(
        "move",
        local_scope(&["/dir-a/other"]),
        |_c, _tx, _id| async {},
    );
    let independent = tm.spawn_queued_task_with_scope(
        "delete",
        local_scope(&["/dir-b/file"]),
        |_c, _tx, _id| async {},
    );

    tm.cancel_task(first);

    assert_eq!(tm.tasks[&blocked].status, TaskStatus::Running);
    assert_eq!(tm.tasks[&independent].status, TaskStatus::Running);
}

#[tokio::test]
async fn test_archive_operations_share_a_whole_context() {
    let archive =
        crate::fs::provider::ContextKey::Archive(std::path::PathBuf::from("/archives/data.zip"));
    let a = OperationScope::new().touch_path(&archive, std::path::Path::new("/one/file"));
    let b = OperationScope::new().touch_path(&archive, std::path::Path::new("/two/file"));

    assert!(a.conflicts_with(&b));
}

#[tokio::test]
async fn test_remove_finished_preserves_queued_tasks() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);

    let first = tm.spawn_queued_task("copy", |_c, _tx, _id| async {});
    let second = tm.spawn_queued_task("move", |_c, _tx, _id| async {});

    tm.update_task_status(first, &TaskStatus::Completed);
    tm.remove_finished_tasks();

    assert_eq!(tm.ordered_ids(), vec![second]);
    assert_eq!(tm.tasks[&second].status, TaskStatus::Running);
}

#[tokio::test]
async fn test_remove_finished_preserves_selection() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let mut tm = TaskManager::new(tx);
    let id1 = tm.spawn_task("task1", |_c, _tx, _id| async {});
    let id2 = tm.spawn_task("task2", |_c, _tx, _id| async {});
    let id3 = tm.spawn_task("task3", |_c, _tx, _id| async {});

    // Display order: id3 (0), id2 (1), id1 (2)
    tm.selected_index = 1; // select id2
    tm.update_task_status(id3, &TaskStatus::Completed);
    tm.remove_finished_tasks();

    assert_eq!(tm.ordered_ids(), vec![id2, id1]);
    assert_eq!(
        tm.get_selected_task_id(),
        Some(id2),
        "selection should follow its task"
    );

    // Remove the selected task itself: selection should fall back to the
    // nearest surviving task instead of resetting.
    tm.update_task_status(id2, &TaskStatus::Failed("boom".to_string()));
    tm.remove_finished_tasks();
    assert_eq!(tm.ordered_ids(), vec![id1]);
    assert_eq!(tm.get_selected_task_id(), Some(id1));
    assert_eq!(tm.selected_index(), 0);
}
