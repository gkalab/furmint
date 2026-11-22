//! Shared helpers for the native `find`-backed recursive file search.
//!
//! The local filesystem (on Unix) and the SFTP backend ask the host's `find`
//! command to enumerate a tree in one process instead of listing every
//! directory. This module owns the command line and output formats so both
//! backends agree on matching, hidden-file pruning and metadata.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::fs::utils::{FileEntry, mode_to_attributes};

/// GNU find's `-printf` fields: type, size, mtime (seconds since the epoch,
/// with a fractional part), mode, path.
pub(crate) const GNU_PRINTF_FORMAT: &str = r"%y\0%s\0%T@\0%m\0%p\0";

/// Number of entries accumulated before a batch is handed to the UI.
pub(crate) const BATCH_SIZE: usize = 256;

/// Quote `value` for a POSIX shell.
pub(crate) fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The `find` command line after the `find` binary itself: the root and the
/// shared predicates. Hidden entries are pruned when `show_hidden` is false,
/// so a hidden directory is never descended into.
pub(crate) fn find_args(show_hidden: bool, gnu: bool) -> Vec<&'static str> {
    let mut args = vec!["-mindepth", "1"];
    if !show_hidden {
        args.extend(["-name", ".*", "-prune", "-o"]);
    }
    if gnu {
        args.extend(["-printf", GNU_PRINTF_FORMAT]);
    } else {
        args.push("-print0");
    }
    args
}

/// Build the remote `find` command line by shell-quoting each argument.
pub(crate) fn build_find_command(root: &str, show_hidden: bool, gnu: bool) -> String {
    let mut command = format!("find {}", shell_quote(root));
    for arg in find_args(show_hidden, gnu) {
        command.push(' ');
        command.push_str(&shell_quote(arg));
    }
    command
}

/// Metadata parsed from one GNU find `-printf` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GnuMeta {
    /// `%y`: `f`, `d`, `l`, ...
    pub kind: u8,
    /// `%s`: size in bytes.
    pub size: u64,
    /// `%T@`: modification time since the Unix epoch.
    pub modified: Option<SystemTime>,
    /// `%m`: permission bits, without the file-type bits.
    pub mode: u32,
}

/// Parse the metadata fields of a GNU find `-printf` record.
pub(crate) fn parse_gnu_meta(
    kind: &[u8],
    size: &[u8],
    modified: &[u8],
    mode: &[u8],
) -> Option<GnuMeta> {
    let kind = *kind.first()?;
    let size = parse_decimal(size)?;
    let mode = u32::from_str_radix(std::str::from_utf8(mode).ok()?, 8).ok()?;
    Some(GnuMeta {
        kind,
        size,
        // A timestamp the host cannot represent only costs the entry its date;
        // the file is still a result.
        modified: parse_seconds(modified),
        mode,
    })
}

fn parse_decimal(bytes: &[u8]) -> Option<u64> {
    std::str::from_utf8(bytes).ok()?.parse().ok()
}

/// Convert signed seconds since the epoch to a `SystemTime`, dropping out-of-
/// range values instead of wrapping.
pub(crate) fn epoch_to_system_time(seconds: i64) -> Option<SystemTime> {
    let magnitude = Duration::from_secs(seconds.unsigned_abs());
    if seconds >= 0 {
        UNIX_EPOCH.checked_add(magnitude)
    } else {
        UNIX_EPOCH.checked_sub(magnitude)
    }
}

/// Parse a GNU find `%T@` timestamp: seconds since the epoch, optionally with a
/// fractional part. The fraction is dropped; results show whole seconds.
fn parse_seconds(bytes: &[u8]) -> Option<SystemTime> {
    let text = std::str::from_utf8(bytes).ok()?;
    let whole = text.split('.').next()?;
    epoch_to_system_time(whole.parse().ok()?)
}

/// Check whether `path` matches the glob, skipping the root itself and any
/// path without a file name. Returns the name on a match.
pub(crate) fn match_name(
    path: &Path,
    root: &Path,
    matcher: &globset::GlobMatcher,
) -> Option<String> {
    if path == root {
        return None;
    }
    let name = path.file_name()?.to_string_lossy();
    if !matcher.is_match(name.as_ref()) {
        return None;
    }
    Some(name.into_owned())
}

/// Build an entry from a GNU find record. `is_dir` may differ from
/// `meta.kind == b'd'` for a symlink whose target is a directory.
pub(crate) fn entry_from_meta(path: PathBuf, meta: &GnuMeta, is_dir: bool) -> Option<FileEntry> {
    let name = path.file_name()?.to_string_lossy().into_owned();
    let is_symlink = meta.kind == b'l';
    Some(FileEntry {
        name,
        is_dir,
        is_symlink,
        size: if is_dir { None } else { Some(meta.size) },
        modified: meta.modified,
        attributes: mode_to_attributes(meta.mode, is_dir, is_symlink),
        selected: false,
        full_path: Some(path),
    })
}

#[cfg(test)]
mod tests;
