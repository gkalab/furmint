use super::*;
use crate::fs::archive::preview::ArchiveTreeRow;
use crate::theme::catppuccin_macchiato;
use unicode_width::UnicodeWidthStr;

fn test_palette() -> crate::theme::ThemePalette {
    catppuccin_macchiato()
}

#[test]
fn test_archive_search_highlight() {
    let mut viewer = FileViewerState::new(true, "catppuccin macchiato");
    viewer.text.archive_rows = Some(vec![ArchiveTreeRow {
        prefix: "└─ ".to_string(),
        name: "src".to_string(),
        is_dir: true,
        size: None,
    }]);
    // Content line is "└─ src"; match "src" at chars 3-6.
    viewer.text.current_search_match = Some((0, 3, 6));

    let ctx = ViewerLineContext {
        line_idx: 0,
        viewer: &viewer,
        is_large_file: false,
        segments: None,
        default_fg: None,
        normalized_selection: None,
        max_width: 100,
        palette: &test_palette(),
        icons_enabled: true,
    };

    let line = render_viewer_line(&ctx).expect("line should render");
    let text: String = line.spans.iter().map(|s| s.content.to_string()).collect();
    assert_eq!(text, "└─ 󰉋 src");

    // The highlighted "src" span should have yellow bg and base fg.
    let highlighted = line
        .spans
        .iter()
        .find(|s| s.content == "src")
        .expect("src span");
    assert_eq!(
        highlighted.style.bg,
        Some(Color::Rgb(
            test_palette().yellow.r,
            test_palette().yellow.g,
            test_palette().yellow.b
        ))
    );
    assert_eq!(
        highlighted.style.fg,
        Some(Color::Rgb(
            test_palette().base.r,
            test_palette().base.g,
            test_palette().base.b
        ))
    );
}

#[test]
fn test_archive_line_hides_icons_when_disabled() {
    let mut viewer = FileViewerState::new(true, "catppuccin macchiato");
    viewer.text.archive_rows = Some(vec![ArchiveTreeRow {
        prefix: "└─ ".to_string(),
        name: "main.rs".to_string(),
        is_dir: false,
        size: Some(1024),
    }]);

    let ctx = ViewerLineContext {
        line_idx: 0,
        viewer: &viewer,
        is_large_file: false,
        segments: None,
        default_fg: None,
        normalized_selection: None,
        max_width: 100,
        palette: &test_palette(),
        icons_enabled: false,
    };

    let line = render_viewer_line(&ctx).expect("line should render");
    let text: String = line.spans.iter().map(|s| s.content.to_string()).collect();
    assert!(text.starts_with("└─ main.rs"), "got: {text}");
    assert!(!line.spans.iter().any(|s| s.content == "󰉋"));
}

#[test]
fn test_rendering_overflow_prevention() {
    // Simulate a viewport width
    let max_width = 10;
    let h_offset = 0;

    // Dummy colour for testing
    let dummy_color = Some(Color::Rgb(0xff, 0xff, 0xff));

    // Test cases that would overflow if tabs were counted as 1 char but rendered as 4 spaces
    // or if unicode width wasn't handled correctly.
    let test_cases = vec![
        // Case 1: Tabs expanding.
        // '\t' (4 spaces) + '\t' (4 spaces) + "ABC" (3 chars) = 11 width.
        // Char count = 5. If we only checked char count (5 < 10), this would overflow.
        ("\t\tABC", "Two tabs and text"),
        // Case 2: Mixed content just over the limit
        // "1234567890" (10 chars) + "1" = 11 width.
        ("12345678901", "Simple overflow"),
        // Case 3: Tab crossing the boundary
        // "12345678" (8 chars) + "\t" (4 chars -> pos 12).
        ("12345678\t", "Tab crossing boundary"),
    ];

    for (input, description) in test_cases {
        // Treat the whole line as one run for baseline testing
        let segments = vec![(dummy_color, input)];

        let spans = generate_line_spans(&LineSpansContext {
            segments: &segments,
            h_offset,
            max_width,
            default_fg: None,
            selection: None,
            selection_bg: None,
            search_ranges: &[],
            search_bg: None,
            search_fg: None,
        });

        // Calculate total display width of the generated spans
        let mut total_width = 0;
        let mut resulting_text = String::new();
        for span in &spans {
            // Note: generate_line_spans converts tabs to spaces, so width() works here
            total_width += span.content.width();
            resulting_text.push_str(&span.content);
        }

        println!("Test Case: {description}");
        println!("  Input: {input:?}");
        println!("  Result: '{resulting_text}'");
        println!("  Display width: {total_width}");

        // Assert that the total width does not exceed max_width
        assert!(
            total_width <= max_width,
            "Overflow detected for '{description}'! Width: {total_width}, Max: {max_width}. Result: '{resulting_text}'"
        );
    }
}

/// Tabs must be emitted as spaces, not raw tab bytes: the terminal would
/// not expand them the way the viewer's 4-column hit-testing expects,
/// which would shift text left of where the selection assumes it is.
#[test]
fn test_tabs_render_as_spaces() {
    let segments = vec![(Some(Color::Rgb(0, 0, 0)), "\tABC\tDE")];
    let spans = generate_line_spans(&LineSpansContext {
        segments: &segments,
        h_offset: 0,
        max_width: 100,
        default_fg: None,
        selection: None,
        selection_bg: None,
        search_ranges: &[],
        search_bg: None,
        search_fg: None,
    });

    // First tab expands to 4 spaces; the second sits at column 7 and
    // advances to the next 4-stop (column 8), so it is a single space.
    let text: String = spans.iter().map(|s| s.content.to_string()).collect();
    assert_eq!(text, "    ABC DE");
}

/// Adjacent runs that resolve to the same style must merge into one span,
/// across run boundaries, without losing the text between them.
#[test]
fn test_runs_with_equal_style_merge() {
    let segments = vec![
        (Some(Color::Rgb(1, 2, 3)), "aaa"),
        (Some(Color::Rgb(1, 2, 3)), "bbb"),
        (Some(Color::Rgb(9, 9, 9)), "ccc"),
        (None, "ddd"),
    ];

    let spans = generate_line_spans(&LineSpansContext {
        segments: &segments,
        h_offset: 0,
        max_width: 100,
        default_fg: Some(Color::Rgb(7, 7, 7)),
        selection: None,
        selection_bg: None,
        search_ranges: &[],
        search_bg: None,
        search_fg: None,
    });

    let text: String = spans.iter().map(|span| span.content.to_string()).collect();
    assert_eq!(text, "aaabbbcccddd", "text must survive run merging");
    assert_eq!(spans.len(), 3, "expected one span per distinct style");
    assert_eq!(spans[0].content, "aaabbb");
    assert_eq!(spans[2].style.fg, Some(Color::Rgb(7, 7, 7)));
}

/// Binary info (`file` output) is re-flowed to the panel width by the draw
/// pass, so it never needs horizontal scrolling.
#[test]
fn wrapped_binary_info_is_reflowed_to_the_viewport() {
    const INFO: &str = "ELF 64-bit LSB pie executable, x86-64, dynamically linked";

    let mut viewer = FileViewerState::new(true, "catppuccin macchiato");
    viewer.text.set_wrapped_content(vec![INFO.to_string()]);

    let area = Rect::new(0, 0, 24, 10);
    let geometry = crate::layout::ViewerGeometry {
        area,
        render_area: area.inner(ratatui::layout::Margin {
            horizontal: 1,
            vertical: 1,
        }),
    };
    let palette = test_palette();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(24, 10)).unwrap();
    terminal
        .draw(|f| {
            draw_file_viewer(f, &mut viewer, area, &geometry, &palette, true, false);
        })
        .unwrap();

    let inner_width = geometry.render_area.width as usize;
    assert!(
        viewer.text.content.len() > 1,
        "the long description should have wrapped, got {:?}",
        viewer.text.content
    );
    for line in &viewer.text.content {
        assert!(
            line.width() <= inner_width,
            "wrapped line wider than the viewport: {line:?}"
        );
    }
    assert_eq!(viewer.text.content.join(" "), INFO);
}

/// The directory-preview header is the selected directory's own path, so it
/// uses the normal text color; only listing entries take the directory blue.
#[test]
fn test_directory_header_uses_text_color() {
    let mut viewer = FileViewerState::new(true, "catppuccin macchiato");
    viewer.text.directory_rows = Some(vec![
        DirectoryListingRow {
            is_header: true,
            entry: listing_entry("/tmp/dir", true, false),
            hidden: false,
            executable: false,
            link_target: None,
        },
        DirectoryListingRow {
            is_header: false,
            entry: listing_entry("subdir", true, false),
            hidden: false,
            executable: false,
            link_target: None,
        },
    ]);

    let palette = test_palette();
    let text_color = Some(Color::Rgb(palette.text.r, palette.text.g, palette.text.b));
    let dir_color = Some(Color::Rgb(palette.blue.r, palette.blue.g, palette.blue.b));

    let header = directory_line(&viewer, 0);
    assert!(
        header.spans.iter().all(|s| s.style.fg == text_color),
        "the header must use the text color, got {:?}",
        header.spans.iter().map(|s| s.style.fg).collect::<Vec<_>>()
    );

    let entry = directory_line(&viewer, 1);
    assert!(
        entry.spans.iter().any(|s| s.style.fg == dir_color),
        "a directory entry must stay blue"
    );
}

/// A bare entry for a directory-listing row, with the metadata fields the draw
/// pass does not read left unset.
fn listing_entry(name: &str, is_dir: bool, is_symlink: bool) -> crate::fs::utils::FileEntry {
    crate::fs::utils::FileEntry {
        name: name.to_string(),
        is_dir,
        is_symlink,
        size: None,
        modified: None,
        attributes: String::new(),
        selected: false,
        full_path: None,
    }
}

/// Renders one directory-listing line without icons, for colour assertions.
fn directory_line(viewer: &FileViewerState, line_idx: usize) -> Line<'static> {
    let ctx = ViewerLineContext {
        line_idx,
        viewer,
        is_large_file: false,
        segments: None,
        default_fg: None,
        normalized_selection: None,
        max_width: 100,
        palette: &test_palette(),
        icons_enabled: false,
    };
    render_viewer_line(&ctx).expect("line should render")
}
