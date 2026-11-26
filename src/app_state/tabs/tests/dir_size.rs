use super::*;

#[test]
fn test_calculated_dir_is_unselected() {
    let mut tab = tab_with(listing());
    tab.entries[2].selected = true; // "docs"
    let docs = tab.entry_path(&tab.entries[2]);

    tab.deselect_calculated_dir(&docs);

    assert!(
        !tab.entries[2].selected,
        "the directory whose size was calculated must not stay selected"
    );
}

#[test]
fn test_calculating_one_dir_keeps_other_selections() {
    let mut tab = tab_with(listing());
    tab.entries[1].selected = true; // ".config"
    tab.entries[2].selected = true; // "docs"
    let docs = tab.entry_path(&tab.entries[2]);

    tab.deselect_calculated_dir(&docs);

    assert!(tab.entries[1].selected, "other selected dirs stay selected");
    assert!(!tab.entries[2].selected);
}

#[test]
fn test_calculated_path_that_is_not_selected_is_a_no_op() {
    let mut tab = tab_with(listing());
    tab.entries[1].selected = true; // ".config"
    let docs = tab.entry_path(&tab.entries[2]);

    tab.deselect_calculated_dir(&docs);

    assert!(
        tab.entries[1].selected,
        "clearing an unselected path must not touch other selections"
    );
    assert!(!tab.entries[2].selected);
}
