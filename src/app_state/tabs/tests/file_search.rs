use crate::app_state::tabs::{SortSettings, Tab, TabManager};
use crate::fs::local::LocalFs;
use crate::fs::utils::FileEntry;
use std::path::PathBuf;
use std::sync::Arc;

fn result(name: &str, full_path: &str, is_dir: bool) -> FileEntry {
    FileEntry {
        name: name.to_string(),
        is_dir,
        is_symlink: false,
        size: if is_dir { None } else { Some(1) },
        modified: None,
        attributes: String::new(),
        selected: false,
        full_path: Some(PathBuf::from(full_path)),
    }
}

fn search_tab(root: PathBuf, term: &str) -> Tab {
    Tab::new_search(
        Arc::new(LocalFs::new()),
        root,
        term.to_string(),
        7,
        true,
        SortSettings::default(),
    )
}

#[test]
fn test_new_search_tab_identity() {
    let root = PathBuf::from("/tmp/search-root");
    let tab = search_tab(root.clone(), "*.txt");
    assert!(tab.is_search());
    assert_eq!(tab.title(), "search: *.txt in /tmp/search-root");
    assert_eq!(tab.current_dir, root);
    assert_eq!(tab.cursor, 0);
    assert_eq!(tab.entries.len(), 0);
    let view = tab.search_view.as_ref().unwrap();
    assert_eq!(view.search_id, 7);
    assert_eq!(view.result_count, 0);
    assert!(!view.finished);
    assert!(!view.cancel.load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
fn test_append_search_results_keeps_cursor_and_visible_indices_valid() {
    let mut tab = search_tab(PathBuf::from("/tmp/search-root"), "*");
    tab.append_search_results(vec![
        result("a.txt", "/tmp/search-root/a.txt", false),
        result("sub", "/tmp/search-root/sub", true),
    ]);
    assert_eq!(tab.search_view.as_ref().unwrap().result_count, 2);
    // Directories first, so the unsorted append order is fixed up.
    assert_eq!(tab.visible_indices, vec![0, 1]);
    assert_eq!(tab.entries[0].name, "sub");
    assert_eq!(tab.entries[1].name, "a.txt");

    tab.append_search_results(vec![result("b.txt", "/tmp/search-root/sub/b.txt", false)]);
    assert_eq!(
        tab.visible_indices,
        vec![0, 1, 2],
        "resorting keeps the visible set in order"
    );
    assert_eq!(tab.entries[0].name, "sub");
    assert_eq!(tab.entries[1].name, "a.txt");
    assert_eq!(tab.entries[2].name, "b.txt");
    assert_eq!(tab.search_view.as_ref().unwrap().result_count, 3);
}

#[test]
fn test_append_search_results_keeps_cursor_on_same_entry() {
    let mut tab = search_tab(PathBuf::from("/tmp/search-root"), "*");
    tab.append_search_results(vec![
        result("z.txt", "/tmp/search-root/z.txt", false),
        result("m.txt", "/tmp/search-root/m.txt", false),
    ]);
    // Park the cursor on "z.txt" (row 1).
    tab.cursor = 1;
    // A late batch sorts "a.txt" ahead of the cursor entry, which would move
    // row 1 to a different entry without the re-landing.
    tab.append_search_results(vec![result("a.txt", "/tmp/search-root/a.txt", false)]);

    let cursor_name = tab
        .cursor_entry_index()
        .map(|i| tab.entries[i].name.as_str());
    assert_eq!(
        cursor_name,
        Some("z.txt"),
        "the cursor must stay on its entry after the resort"
    );
    assert_eq!(tab.cursor, 2, "z.txt drops to row 2 behind a.txt and m.txt");
}

#[test]
fn test_finish_search_sets_status_and_finished() {
    let mut tab = search_tab(PathBuf::from("/tmp/search-root"), "*");
    tab.append_search_results(vec![result("a", "/tmp/search-root/a", false)]);
    tab.finish_search(None);
    let view = tab.search_view.as_ref().unwrap();
    assert!(view.finished);
    assert!(tab.error.is_none());
    assert_eq!(tab.status_msg.as_ref().unwrap().0, "Found 1 entries");

    tab.finish_search(Some("boom".to_string()));
    assert_eq!(tab.error.as_deref(), Some("boom"));
}

#[test]
fn test_entry_path_prefers_full_path() {
    let tab = search_tab(PathBuf::from("/tmp/search-root"), "*");
    let found = result("a.txt", "/tmp/elsewhere/a.txt", false);
    assert_eq!(
        tab.entry_path(&found),
        PathBuf::from("/tmp/elsewhere/a.txt")
    );

    let listed = FileEntry {
        full_path: None,
        ..found
    };
    assert_eq!(
        tab.entry_path(&listed),
        PathBuf::from("/tmp/search-root/a.txt")
    );
}

#[tokio::test]
async fn test_reload_is_a_no_op_for_search_tabs() {
    let mut tab = search_tab(PathBuf::from("/definitely/not/a/directory"), "*");
    assert!(!tab.reload().await.unwrap());
    assert!(tab.is_search());
}

#[tokio::test]
async fn test_navigate_to_clears_search_view() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let target = temp.path().join("target");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&target).unwrap();

    let mut tab = search_tab(root, "*");
    tab.append_search_results(vec![result("target", target.to_str().unwrap(), true)]);

    tab.navigate_to(&target).await.unwrap();
    assert!(!tab.is_search());
    assert!(tab.custom_title.is_none());
    assert_eq!(tab.current_dir, target);
}

#[tokio::test]
async fn test_go_up_clears_search_view() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    std::fs::create_dir_all(&root).unwrap();

    let mut tab = search_tab(root, "*");
    tab.go_up().await.unwrap();
    assert!(!tab.is_search());
    assert!(tab.custom_title.is_none());
    assert_eq!(tab.current_dir, temp.path());
}

#[test]
fn test_to_persistent_excludes_search_tabs_and_adjusts_index() {
    let normal = crate::test_utils::create_test_tab();
    let search = search_tab(PathBuf::from("/tmp/search-root"), "*");

    let manager = TabManager {
        tabs: vec![normal.clone(), search.clone()],
        active_tab_index: 1,
    };
    let persistent = manager.to_persistent();
    assert_eq!(persistent.tabs.len(), 1);
    assert_eq!(persistent.tabs[0].path, normal.current_dir);
    assert_eq!(persistent.active_tab_index, 0);

    let manager = TabManager {
        tabs: vec![search, normal],
        active_tab_index: 1,
    };
    let persistent = manager.to_persistent();
    assert_eq!(persistent.tabs.len(), 1);
    assert_eq!(persistent.active_tab_index, 0);
}

#[test]
fn test_search_tab_spinner_state() {
    let mut tab = search_tab(PathBuf::from("/tmp/search-root"), "*.rs");
    assert!(tab.is_search());
    assert!(tab.is_searching());

    let view = tab.search_view.as_ref().unwrap();
    let frame = view.spinner_frame();
    assert!(
        ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'].contains(&frame),
        "frame '{frame}' should be a braille spinner character"
    );

    tab.finish_search(None);
    assert!(tab.is_search());
    assert!(!tab.is_searching());
}

#[test]
fn test_append_search_results_sorts_each_batch() {
    let mut tab = search_tab(PathBuf::from("/tmp/search-root"), "*");
    // A late batch can arrive with names out of order relative to earlier
    // results; the tab must stay sorted.
    tab.append_search_results(vec![
        result("c.txt", "/tmp/search-root/c.txt", false),
        result("z", "/tmp/search-root/z", true),
    ]);
    tab.append_search_results(vec![
        result("a.txt", "/tmp/search-root/a.txt", false),
        result("m", "/tmp/search-root/m", true),
    ]);
    let names: Vec<_> = tab.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["m", "z", "a.txt", "c.txt"]);
}
