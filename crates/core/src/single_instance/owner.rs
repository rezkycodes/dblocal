//! Which process serves a home's named pipe (Windows only).
//!
//! A pipe name lives in one machine-wide namespace: another local user can create
//! a home's name before the app starts, and a second launch would then talk to
//! their pipe and report success. So the lock holder writes its process id into
//! `<home>/ipc/app.pid`, in the data home that other users cannot write, and a
//! second launch sends nothing unless the pipe is served by that process. Unix
//! needs none of this: the socket is a file inside the private IPC directory.

use std::path::{Path, PathBuf};

use interprocess::local_socket::Stream;
use interprocess::local_socket::traits::StreamCommon as _;

/// Record file name inside the IPC directory.
const OWNER_FILE: &str = "app.pid";

pub(super) fn record_path(ipc_dir: &Path) -> PathBuf {
    ipc_dir.join(OWNER_FILE)
}

/// Removes a record left by an earlier owner. Only the lock holder calls this.
pub(super) fn clear(record: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(record) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Records this process as the one serving the pipe.
pub(super) fn write(record: &Path) -> std::io::Result<()> {
    std::fs::write(record, std::process::id().to_string())
}

/// Whether the process at the other end of `stream` is the recorded one.
///
/// A missing or half-written record is "no": the caller retries within its bound.
pub(super) fn serves(record: &Path, stream: &Stream) -> bool {
    let recorded = std::fs::read_to_string(record)
        .ok()
        .and_then(|text| text.parse::<u32>().ok());
    let server = stream.peer_creds().ok().and_then(|creds| creds.pid());
    recorded.is_some() && recorded == server
}
