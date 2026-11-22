//! Native `find`-backed search for the local filesystem.
//!
//! Only built on Unix: the `find` shipped with Windows (`find.exe`) is a text
//! filter with completely different syntax, so the directory walk remains the
//! local fallback there.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use globset::GlobMatcher;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::fs::find::{BATCH_SIZE, entry_from_meta, find_args, parse_gnu_meta};
use crate::fs::utils::{FileEntry, get_attributes};

/// Run the host's `find` over `root`, streaming matching entries.
///
/// Returns `None` when `find` cannot be started, or when it failed without
/// producing anything (for example because the root is unreadable or the
/// implementation does not support the options used). The caller then falls
/// back to the directory walk.
pub(super) async fn search(
    root: &Path,
    matcher: &GlobMatcher,
    show_hidden: bool,
    cancel: &Arc<AtomicBool>,
    emit: &mut (dyn FnMut(Vec<FileEntry>) + Send),
) -> Option<anyhow::Result<()>> {
    if cancel.load(Ordering::Relaxed) {
        return Some(Ok(()));
    }

    let gnu = gnu_find().await;
    let mut command = Command::new("find");
    command.arg(root);
    command.args(find_args(show_hidden, gnu));
    command.stdout(Stdio::piped());
    command.stderr(Stdio::null());
    command.kill_on_drop(true);

    let mut child = command.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let expected_fields = if gnu { 5 } else { 1 };
    let mut fields: Vec<Vec<u8>> = Vec::with_capacity(expected_fields);
    let mut batch = Vec::new();
    let mut produced = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill().await;
            return Some(Ok(()));
        }

        let mut field = Vec::new();
        match reader.read_until(0, &mut field).await {
            Ok(0) => break,
            Ok(_) => {
                if field.last() == Some(&0) {
                    field.pop();
                }
                fields.push(field);
                if fields.len() == expected_fields {
                    produced = true;
                    if let Some(entry) = make_entry(&fields, gnu, root, matcher) {
                        batch.push(entry);
                        if batch.len() >= BATCH_SIZE {
                            emit(std::mem::take(&mut batch));
                        }
                    }
                    fields.clear();
                }
            }
            Err(error) => {
                let _ = child.kill().await;
                return Some(Err(error.into()));
            }
        }
    }

    if !batch.is_empty() {
        emit(batch);
    }

    let _ = child.wait().await;
    // `find` printed nothing: either the tree is empty or the command failed
    // (no `find`, unknown predicate, unreadable root). The caller's walk is
    // authoritative in that case, and reports root failures itself.
    if produced { Some(Ok(())) } else { None }
}

/// Whether the host's `find` is GNU findutils (and therefore supports
/// `-printf`). BSD and `BusyBox` find fall back to `-print0` plus a stat per
/// match.
async fn gnu_find() -> bool {
    Command::new("find")
        .arg("--version")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout).contains("GNU findutils")
        })
}

fn make_entry(
    fields: &[Vec<u8>],
    gnu: bool,
    root: &Path,
    matcher: &GlobMatcher,
) -> Option<FileEntry> {
    if gnu {
        let meta = parse_gnu_meta(&fields[0], &fields[1], &fields[2], &fields[3])?;
        let path = PathBuf::from(OsStr::from_bytes(&fields[4]));
        if path == root {
            return None;
        }
        let name = path.file_name()?.to_string_lossy();
        if !matcher.is_match(name.as_ref()) {
            return None;
        }
        let is_dir = if meta.kind == b'd' {
            true
        } else if meta.kind == b'l' {
            std::fs::metadata(&path).is_ok_and(|target| target.is_dir())
        } else {
            false
        };
        entry_from_meta(path, &meta, is_dir)
    } else {
        let path = PathBuf::from(OsStr::from_bytes(&fields[0]));
        if path == root {
            return None;
        }
        let name = path.file_name()?.to_string_lossy();
        if !matcher.is_match(name.as_ref()) {
            return None;
        }
        entry_from_path(&path)
    }
}

/// Build an entry for a path when the host's `find` cannot report metadata.
fn entry_from_path(path: &Path) -> Option<FileEntry> {
    let link_meta = std::fs::symlink_metadata(path).ok()?;
    let is_symlink = link_meta.file_type().is_symlink();
    let is_dir = if is_symlink {
        std::fs::metadata(path).is_ok_and(|target| target.is_dir())
    } else {
        link_meta.is_dir()
    };
    let size = if is_dir { None } else { Some(link_meta.len()) };
    let modified = link_meta.modified().ok();
    let attributes = get_attributes(&link_meta, is_dir, is_symlink);
    let name = path.file_name()?.to_string_lossy().into_owned();
    Some(FileEntry {
        name,
        is_dir,
        is_symlink,
        size,
        modified,
        attributes,
        selected: false,
        full_path: Some(path.to_path_buf()),
    })
}
