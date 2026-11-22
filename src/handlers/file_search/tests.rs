use crate::app::AppState;
use crate::app_state::tabs::{Tab, TabManager};
use crate::fs::local::LocalFs;
use crate::fs::provider::FileSystemProvider;
use crate::fs::utils::FileEntry;
use crate::handlers::file_search::{
    handle_file_search_event, handle_init_file_search, run_file_search,
};
use crate::tasks::{EventBus, FsEvent, UiEvent};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use termina::event::{KeyCode, Modifiers};
use tokio::sync::mpsc;

struct Outcome {
    batches: Vec<Vec<FileEntry>>,
    error: Option<String>,
}

impl Outcome {
    fn entries(&self) -> Vec<&FileEntry> {
        self.batches.iter().flatten().collect()
    }

    fn names(&self) -> Vec<&str> {
        self.entries()
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }
}

async fn walk(root: &Path, term: &str, show_hidden: bool) -> Outcome {
    let provider: Arc<dyn FileSystemProvider> = Arc::new(LocalFs::new());
    let matcher = crate::state::compile_glob(term).unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel::<UiEvent>();
    let bus = EventBus::new(tx);
    run_file_search(
        provider.clone(),
        root.to_path_buf(),
        matcher,
        show_hidden,
        provider.unix_attributes(),
        Arc::new(AtomicBool::new(false)),
        bus,
        1,
    )
    .await;

    let mut batches = Vec::new();
    let mut error = None;
    let mut finished = false;
    while let Some(event) = rx.recv().await {
        match event {
            UiEvent::Fs(FsEvent::FileSearchResults { entries, .. }) => batches.push(entries),
            UiEvent::Fs(FsEvent::FileSearchFinished { error: e, .. }) => {
                error = e;
                finished = true;
                break;
            }
            _ => {}
        }
    }
    assert!(finished, "every walk ends with FileSearchFinished");
    Outcome { batches, error }
}

fn fixture() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("sub/deep")).unwrap();
    std::fs::write(temp.path().join("a.txt"), b"a").unwrap();
    std::fs::write(temp.path().join("sub/b.rs"), b"b").unwrap();
    std::fs::write(temp.path().join("sub/deep/c.txt"), b"c").unwrap();
    temp
}

#[test]
fn test_show_initialises_term_and_caret() {
    let mut app = AppState::test_default();
    handle_init_file_search(&mut app);
    assert!(app.popups.file_search.is_visible);
    assert_eq!(app.popups.file_search.query.text(), "*");
    assert_eq!(app.popups.file_search.query.cursor(), 0);
}

#[tokio::test]
async fn test_escape_closes_dialog() {
    let mut app = AppState::test_default();
    handle_init_file_search(&mut app);
    handle_file_search_event(KeyCode::Escape, Modifiers::NONE, &mut app).await;
    assert!(!app.popups.file_search.is_visible);
}

#[tokio::test]
async fn test_empty_term_does_nothing() {
    let mut app = AppState::test_default();
    handle_init_file_search(&mut app);
    app.popups.file_search.query.clear();
    let before = app.panels.left.tabs.len();
    handle_file_search_event(KeyCode::Enter, Modifiers::NONE, &mut app).await;
    assert!(app.popups.file_search.is_visible, "dialog must stay open");
    assert!(app.popups.file_search.error.is_none());
    assert_eq!(app.panels.left.tabs.len(), before);
}

#[tokio::test]
async fn test_invalid_glob_keeps_dialog_open() {
    let mut app = AppState::test_default();
    handle_init_file_search(&mut app);
    app.popups.file_search.query.set_text("[");
    let before = app.panels.left.tabs.len();
    handle_file_search_event(KeyCode::Enter, Modifiers::NONE, &mut app).await;
    assert!(app.popups.file_search.is_visible);
    assert!(app.popups.file_search.error.is_some());
    assert_eq!(app.panels.left.tabs.len(), before);
}

#[tokio::test]
async fn test_valid_term_creates_search_tab_after_active() {
    let mut app = AppState::test_default();
    let original_dir = app.active_tab().current_dir.clone();
    handle_init_file_search(&mut app);
    app.popups.file_search.query.set_text("*.txt");
    handle_file_search_event(KeyCode::Enter, Modifiers::NONE, &mut app).await;

    assert!(!app.popups.file_search.is_visible);
    assert_eq!(app.panels.left.tabs.len(), 2);
    assert_eq!(app.panels.left.active_tab_index, 1);
    let search = app.active_tab();
    assert!(search.is_search());
    assert_eq!(search.current_dir, original_dir);
    assert!(search.title().starts_with("search: *.txt in "));
}

#[tokio::test]
async fn test_worker_matches_files_and_directories() {
    let temp = fixture();
    let outcome = walk(temp.path(), "*", true).await;
    let names = outcome.names();
    for expected in ["a.txt", "sub", "deep", "b.rs", "c.txt"] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    assert!(!names.contains(&".."), "parent link must be skipped");
    assert_ne!(outcome.batches.len(), 0);
    assert!(outcome.error.is_none());
}

#[tokio::test]
async fn test_worker_sets_full_paths() {
    let temp = fixture();
    let outcome = walk(temp.path(), "*.txt", true).await;
    let entries = outcome.entries();
    assert_eq!(entries.len(), 2);
    let paths: Vec<&Path> = outcome
        .entries()
        .iter()
        .filter_map(|entry| entry.full_path.as_deref())
        .collect();
    assert!(paths.iter().any(|path| *path == temp.path().join("a.txt")));
    assert!(
        paths
            .iter()
            .any(|path| *path == temp.path().join("sub/deep/c.txt"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_native_find_streams_matching_entries() {
    let temp = fixture();
    let provider = LocalFs::new();
    let matcher = crate::state::compile_glob("*.txt").unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut batches = Vec::new();
    let result = provider
        .search_native(temp.path(), &matcher, true, &cancel, &mut |batch| {
            batches.push(batch);
        })
        .await;
    let Some(result) = result else {
        // No `find` on this host; the fallback walk is covered by the other
        // tests.
        return;
    };
    result.expect("native find succeeds");
    let names: Vec<&str> = batches
        .iter()
        .flatten()
        .map(|entry| entry.name.as_str())
        .collect();
    assert!(names.contains(&"a.txt"), "{names:?}");
    assert!(names.contains(&"c.txt"), "{names:?}");
    assert!(!names.contains(&"b.rs"), "{names:?}");
}

#[tokio::test]
async fn test_worker_skips_hidden_entries_when_asked() {
    let temp = fixture();
    let secret = temp.path().join(".secret.txt");
    std::fs::write(&secret, b"x").unwrap();
    crate::test_utils::mark_hidden(&secret);
    let hidden_dir = temp.path().join(".hidden");
    std::fs::create_dir_all(hidden_dir.join("deep")).unwrap();
    crate::test_utils::mark_hidden(&hidden_dir);
    let hidden_file = hidden_dir.join("deep/x.txt");
    std::fs::write(&hidden_file, b"x").unwrap();
    crate::test_utils::mark_hidden(&hidden_file);

    let visible = walk(temp.path(), "*", true).await;
    let names = visible.names();
    assert!(names.contains(&".secret.txt"));
    assert!(names.contains(&".hidden"));

    let hidden = walk(temp.path(), "*", false).await;
    let names = hidden.names();
    assert!(!names.contains(&".secret.txt"));
    assert!(!names.contains(&".hidden"));
    assert!(
        !names.contains(&"deep")
            || !hidden.entries().iter().any(|e| {
                e.full_path
                    .as_deref()
                    .is_some_and(|p| p.starts_with(temp.path().join(".hidden")))
            })
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_worker_does_not_descend_symlinked_directories() {
    let temp = fixture();
    let link = temp.path().join("link");
    std::os::unix::fs::symlink(temp.path().join("sub"), &link).unwrap();

    let outcome = walk(temp.path(), "*", true).await;
    assert!(
        outcome.names().contains(&"link"),
        "the link itself is a result"
    );
    assert!(
        !outcome.entries().iter().any(|entry| {
            entry
                .full_path
                .as_deref()
                .is_some_and(|path| path != link && path.starts_with(&link))
        }),
        "the walk must not follow the link"
    );
}

#[tokio::test]
async fn test_worker_reports_root_failure() {
    let outcome = walk(Path::new("/definitely/not/a/real/directory"), "*", true).await;
    assert_eq!(outcome.entries().len(), 0);
    let error = outcome.error.expect("root failure is reported");
    assert!(error.contains("Failed to read"), "{error}");
}

#[tokio::test]
async fn test_results_only_reach_the_matching_search_id() {
    let temp = fixture();
    let search = |id: usize| {
        Tab::new_search(
            Arc::new(LocalFs::new()),
            temp.path().to_path_buf(),
            "*".to_string(),
            id,
            true,
            crate::app_state::tabs::SortSettings::default(),
        )
    };
    let left = TabManager {
        tabs: vec![search(1)],
        active_tab_index: 0,
    };
    let right = TabManager {
        tabs: vec![search(2)],
        active_tab_index: 0,
    };
    let mut app = crate::test_utils::TestAppBuilder::new()
        .left(left)
        .right(right)
        .build();

    let entry = FileEntry {
        name: "a.txt".to_string(),
        is_dir: false,
        is_symlink: false,
        size: Some(1),
        modified: None,
        attributes: String::new(),
        selected: false,
        full_path: Some(temp.path().join("a.txt")),
    };
    crate::handlers::event_dispatch::dispatch_ui_event(
        UiEvent::Fs(FsEvent::FileSearchResults {
            search_id: 1,
            entries: vec![entry],
        }),
        &mut app,
    )
    .await;

    assert_eq!(app.panels.left.tabs[0].entries.len(), 1);
    assert_eq!(app.panels.right.tabs[0].entries.len(), 0);

    // An unknown id (the tab was closed or navigated away) is dropped.
    crate::handlers::event_dispatch::dispatch_ui_event(
        UiEvent::Fs(FsEvent::FileSearchResults {
            search_id: 99,
            entries: vec![],
        }),
        &mut app,
    )
    .await;
}

#[tokio::test]
async fn test_search_paths_removed_prunes_descendants() {
    let temp = fixture();
    let mut tab = Tab::new_search(
        Arc::new(LocalFs::new()),
        temp.path().to_path_buf(),
        "*".to_string(),
        1,
        true,
        crate::app_state::tabs::SortSettings::default(),
    );
    tab.append_search_results(vec![
        FileEntry {
            name: "sub".to_string(),
            is_dir: true,
            is_symlink: false,
            size: None,
            modified: None,
            attributes: String::new(),
            selected: false,
            full_path: Some(temp.path().join("sub")),
        },
        FileEntry {
            name: "c.txt".to_string(),
            is_dir: false,
            is_symlink: false,
            size: Some(1),
            modified: None,
            attributes: String::new(),
            selected: false,
            full_path: Some(temp.path().join("sub/deep/c.txt")),
        },
        FileEntry {
            name: "a.txt".to_string(),
            is_dir: false,
            is_symlink: false,
            size: Some(1),
            modified: None,
            attributes: String::new(),
            selected: false,
            full_path: Some(temp.path().join("a.txt")),
        },
    ]);
    let left = TabManager {
        tabs: vec![tab.clone()],
        active_tab_index: 0,
    };
    let right = TabManager {
        tabs: vec![tab],
        active_tab_index: 0,
    };
    let mut app = crate::test_utils::TestAppBuilder::new()
        .left(left)
        .right(right)
        .build();

    crate::handlers::event_dispatch::dispatch_ui_event(
        UiEvent::Fs(FsEvent::SearchPathsRemoved {
            paths: vec![temp.path().join("sub")],
        }),
        &mut app,
    )
    .await;

    let names: Vec<&str> = app.panels.left.tabs[0]
        .entries
        .iter()
        .map(|entry| entry.name.as_str())
        .collect();
    assert_eq!(names, vec!["a.txt"]);
    assert_eq!(
        app.panels.left.tabs[0]
            .search_view
            .as_ref()
            .unwrap()
            .result_count,
        1
    );
}

#[tokio::test]
async fn test_rename_on_search_result_uses_real_parent_and_rewrites_descendants() {
    let temp = fixture();
    let mut tab = Tab::new_search(
        Arc::new(LocalFs::new()),
        temp.path().to_path_buf(),
        "*".to_string(),
        1,
        true,
        crate::app_state::tabs::SortSettings::default(),
    );
    let old_dir = temp.path().join("sub");
    let old_nested = old_dir.join("deep/c.txt");
    tab.append_search_results(vec![
        FileEntry {
            name: "sub".to_string(),
            is_dir: true,
            is_symlink: false,
            size: None,
            modified: None,
            attributes: String::new(),
            selected: false,
            full_path: Some(old_dir.clone()),
        },
        FileEntry {
            name: "c.txt".to_string(),
            is_dir: false,
            is_symlink: false,
            size: Some(1),
            modified: None,
            attributes: String::new(),
            selected: false,
            full_path: Some(old_nested.clone()),
        },
    ]);
    tab.cursor = 0;
    let left = TabManager {
        tabs: vec![tab.clone()],
        active_tab_index: 0,
    };
    let right = TabManager {
        tabs: vec![tab],
        active_tab_index: 0,
    };
    let mut app = crate::test_utils::TestAppBuilder::new()
        .left(left)
        .right(right)
        .build();

    crate::handlers::popup_rename::handle_init_rename(&mut app);
    assert_eq!(app.popups.rename.parent_dir, temp.path());
    app.popups.rename.new_name.set_text("renamed");
    crate::handlers::popup_rename::handle_rename_event(KeyCode::Enter, Modifiers::NONE, &mut app)
        .await;

    assert!(temp.path().join("renamed/deep/c.txt").exists());
    let tab = app.active_tab();
    assert!(tab.is_search(), "the result tab stays a search tab");
    assert_eq!(tab.entries[0].name, "renamed");
    assert_eq!(
        tab.entries[0].full_path.as_deref(),
        Some(temp.path().join("renamed").as_path())
    );
    assert_eq!(
        tab.entries[1].full_path.as_deref(),
        Some(temp.path().join("renamed/deep/c.txt").as_path())
    );
}

#[tokio::test]
async fn test_mouse_click_places_caret_in_dialog() {
    let mut app = AppState::test_default();
    app.layout.screen = ratatui::layout::Rect::new(0, 0, 100, 40);
    handle_init_file_search(&mut app);
    // The shared input-popup geometry must agree with the mouse hit-test.
    let area = crate::ui::ui_utils::input_popup_text_area(
        crate::popup_layout::FILE_SEARCH_WIDTH,
        true,
        app.layout.screen,
    );
    let event = termina::event::MouseEvent {
        kind: termina::event::MouseEventKind::Down(termina::event::MouseButton::Left),
        column: area.x + 2,
        row: area.y,
        modifiers: Modifiers::NONE,
    };
    let consumed =
        crate::handlers::mouse::handle_file_search_popup_mouse(&mut app, event, false).await;
    assert!(consumed);
    // The click column is clamped to the one-character `*` term.
    assert_eq!(app.popups.file_search.query.cursor(), 1);
}
