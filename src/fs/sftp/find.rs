//! Native `find`-backed search for the SFTP backend.
//!
//! One remote `find` replaces a directory listing (and often a symlink stat)
//! per directory. The command is run through the SSH session that already backs
//! the SFTP connection, so no extra authentication is needed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::Result;
use globset::GlobMatcher;
use russh::{ChannelMsg, client};

use super::{SftpFs, SshClientHandler};
use crate::fs::find::{
    BATCH_SIZE, build_find_command, entry_from_meta, epoch_to_system_time, match_name,
    parse_gnu_meta,
};
use crate::fs::utils::{FileEntry, format_sftp_permissions, normalize_sftp_path};

/// Run `find` on the remote host, streaming matching entries.
///
/// Returns `None` when the command cannot be started, or when it failed
/// without producing anything (for example because the host has no `find`, the
/// root is unreadable, or the implementation rejects the options). The caller
/// then falls back to the directory walk.
pub(super) async fn search(
    fs: &SftpFs,
    root: &Path,
    matcher: &GlobMatcher,
    show_hidden: bool,
    cancel: &Arc<AtomicBool>,
    emit: &mut (dyn FnMut(Vec<FileEntry>) + Send),
) -> Option<Result<()>> {
    if cancel.load(Ordering::Relaxed) {
        return Some(Ok(()));
    }

    let root = normalize_sftp_path(root);
    let gnu = fs.gnu_find().await?;
    let command = build_find_command(&root, show_hidden, gnu);

    let mut channel = fs.session.channel_open_session().await.ok()?;
    if channel.exec(true, command).await.is_err() {
        return None;
    }

    let expected_fields = if gnu { 5 } else { 1 };
    let mut fields: Vec<Vec<u8>> = Vec::with_capacity(expected_fields);
    let mut pending = Vec::new();
    let mut batch = Vec::new();
    let mut produced = false;

    loop {
        if cancel.load(Ordering::Relaxed) {
            // Best effort: stop the remote `find` so it does not keep walking
            // after the results tab is gone. Servers may not support signals.
            let _ = channel.signal(russh::Sig::TERM).await;
            let _ = channel.close().await;
            return Some(Ok(()));
        }

        match channel.wait().await {
            Some(ChannelMsg::Data { data }) => {
                pending.extend_from_slice(&data);
                let mut start = 0;
                while let Some(offset) = pending[start..].iter().position(|&byte| byte == 0) {
                    let end = start + offset;
                    fields.push(pending[start..end].to_vec());
                    start = end + 1;
                    if fields.len() == expected_fields {
                        produced = true;
                        if let Some(entry) = make_entry(fs, &fields, gnu, &root, matcher).await {
                            batch.push(entry);
                            if batch.len() >= BATCH_SIZE {
                                emit(std::mem::take(&mut batch));
                            }
                        }
                        fields.clear();
                    }
                }
                pending.drain(..start);
            }
            Some(ChannelMsg::ExitStatus { .. } | ChannelMsg::Eof) | None => break,
            _ => {}
        }
    }

    if !batch.is_empty() {
        emit(batch);
    }

    // `find` printed nothing: either the tree is empty or the command failed
    // (no `find`, unknown predicate, unreadable root). The caller's walk is
    // authoritative in that case, and reports root failures itself.
    if produced { Some(Ok(())) } else { None }
}

/// Whether the remote `find` is GNU findutils (and therefore supports
/// `-printf`). BSD and `BusyBox` find fall back to `-print0` plus an SFTP stat per
/// match.
pub(super) async fn detect_gnu(session: &Arc<client::Handle<SshClientHandler>>) -> Option<bool> {
    let mut channel = session.channel_open_session().await.ok()?;
    if channel.exec(true, "find --version").await.is_err() {
        return None;
    }

    let mut output = Vec::new();
    let mut exit_status = None;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Data { data }) => output.extend_from_slice(&data),
            Some(ChannelMsg::ExitStatus {
                exit_status: status,
            }) => {
                exit_status = Some(status);
            }
            Some(ChannelMsg::Eof) | None => break,
            _ => {}
        }
    }
    Some(exit_status == Some(0) && String::from_utf8_lossy(&output).contains("GNU findutils"))
}

async fn make_entry(
    fs: &SftpFs,
    fields: &[Vec<u8>],
    gnu: bool,
    root: &str,
    matcher: &GlobMatcher,
) -> Option<FileEntry> {
    let path = PathBuf::from(
        String::from_utf8_lossy(if gnu { &fields[4] } else { &fields[0] }).into_owned(),
    );
    match_name(&path, Path::new(root), matcher)?;
    if gnu {
        let meta = parse_gnu_meta(&fields[0], &fields[1], &fields[2], &fields[3])?;
        let is_dir = if meta.kind == b'd' {
            true
        } else if meta.kind == b'l' {
            fs.sftp
                .metadata(normalize_sftp_path(&path))
                .await
                .is_ok_and(|target| target.is_dir())
        } else {
            false
        };
        entry_from_meta(path, &meta, is_dir)
    } else {
        entry_from_remote_path(fs, &path).await
    }
}

/// Build an entry from an SFTP stat when the remote `find` cannot report
/// metadata.
async fn entry_from_remote_path(fs: &SftpFs, path: &Path) -> Option<FileEntry> {
    let remote = normalize_sftp_path(path);
    let meta = fs.sftp.symlink_metadata(&remote).await.ok()?;
    let is_symlink = meta.is_symlink();
    let is_dir = if is_symlink {
        fs.sftp
            .metadata(&remote)
            .await
            .is_ok_and(|target| target.is_dir())
    } else {
        meta.is_dir()
    };
    let size = if is_dir { None } else { meta.size };
    // SFTP `mtime` is `u32` seconds since the epoch; no negative values are
    // possible, and `epoch_to_system_time` guards the upper end.
    let modified = meta
        .mtime
        .and_then(|seconds| epoch_to_system_time(i64::from(seconds)));
    let attributes = format_sftp_permissions(meta.permissions.unwrap_or(0));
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
