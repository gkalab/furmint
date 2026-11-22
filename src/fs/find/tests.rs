use super::*;

#[test]
fn test_build_find_command_quotes_root_and_prunes_hidden() {
    assert_eq!(
        build_find_command("/tmp/a b'c", false, false),
        "find '/tmp/a b'\\''c' '-mindepth' '1' '-name' '.*' '-prune' '-o' '-print0'"
    );
}

#[test]
fn test_build_find_command_gnu_printf() {
    assert_eq!(
        build_find_command("/tmp", true, true),
        "find '/tmp' '-mindepth' '1' '-printf' '%y\\0%s\\0%T@\\0%m\\0%p\\0'"
    );
}

#[test]
fn test_find_args_prune_hidden() {
    assert_eq!(
        find_args(false, false),
        vec!["-mindepth", "1", "-name", ".*", "-prune", "-o", "-print0"]
    );
    assert_eq!(
        find_args(true, true),
        vec!["-mindepth", "1", "-printf", GNU_PRINTF_FORMAT]
    );
}

#[test]
fn test_parse_gnu_meta() {
    let meta = parse_gnu_meta(b"f", b"12", b"1700000000.1234567890", b"644").unwrap();
    assert_eq!(meta.kind, b'f');
    assert_eq!(meta.size, 12);
    assert_eq!(meta.mode, 0o644);
    assert_eq!(
        meta.modified,
        UNIX_EPOCH.checked_add(Duration::from_secs(1_700_000_000))
    );
}

#[test]
fn test_parse_gnu_meta_drops_only_a_bad_timestamp() {
    let meta = parse_gnu_meta(b"f", b"1", b"not-a-time", b"644").unwrap();
    assert_eq!(meta.modified, None);
}

#[test]
fn test_parse_gnu_meta_handles_pre_epoch_times() {
    let meta = parse_gnu_meta(b"f", b"1", b"-1.5000000000", b"644").unwrap();
    assert_eq!(
        meta.modified,
        UNIX_EPOCH.checked_sub(Duration::from_secs(1))
    );
}

#[test]
fn test_parse_gnu_meta_rejects_bad_fields() {
    assert!(parse_gnu_meta(b"", b"1", b"1", b"644").is_none());
    assert!(parse_gnu_meta(b"f", b"x", b"1", b"644").is_none());
    assert!(parse_gnu_meta(b"f", b"1", b"1", b"999").is_none());
}

#[test]
fn test_entry_from_meta_marks_symlink() {
    let meta = GnuMeta {
        kind: b'l',
        size: 3,
        modified: None,
        mode: 0o777,
    };
    let entry = entry_from_meta(PathBuf::from("/tmp/link"), &meta, false).unwrap();
    assert_eq!(entry.name, "link");
    assert!(entry.is_symlink);
    assert!(!entry.is_dir);
    assert_eq!(entry.size, Some(3));
    assert_eq!(entry.attributes, "lrwxrwxrwx");
}

#[test]
fn test_match_name_skips_root() {
    let root = Path::new("/tmp");
    let matcher = globset::Glob::new("*").unwrap().compile_matcher();
    assert_eq!(
        match_name(root, root, &matcher),
        None,
        "the root itself never matches"
    );
}

#[test]
fn test_match_name_matches_and_filters() {
    let root = Path::new("/tmp");
    let matcher = globset::Glob::new("*.txt").unwrap().compile_matcher();
    assert_eq!(
        match_name(Path::new("/tmp/a.txt"), root, &matcher),
        Some("a.txt".to_string())
    );
    assert_eq!(
        match_name(Path::new("/tmp/b.rs"), root, &matcher),
        None,
        "non-matching names are filtered out"
    );
}

#[test]
fn test_match_name_rejects_path_without_file_name() {
    let root = Path::new("/");
    let matcher = globset::Glob::new("*").unwrap().compile_matcher();
    assert_eq!(match_name(Path::new("/"), root, &matcher), None);
}
