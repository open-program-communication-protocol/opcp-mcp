//! Linux: the desktop profile of opcp-lib, Unix users and permissions, and
//! the XDG base directories.

use std::fs::{DirBuilder, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use opcp_desktop::core::Program;

use crate::inbox::Sender;

pub use opcp_desktop::Caller;
pub type Handle = std::os::fd::OwnedFd;

/// A user, by its user id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct User(u32);

impl User {
    pub fn current() -> Self {
        Self(rustix::process::getuid().as_raw())
    }

    pub fn of(caller: &Caller) -> Self {
        Self(caller.peer.uid)
    }
}

/// A verified program when the sender is confined, and otherwise the path of
/// its executable, unverified (`spec/profiles/desktop.md`, "Identity").
pub fn sender(caller: &Caller) -> Sender {
    let peer = &caller.peer;
    match &peer.program {
        Program::Known(id) => Sender {
            program: Some(id.as_str().to_owned()),
            executable: None,
            verified: true,
        },
        Program::Unknown => Sender {
            program: None,
            executable: peer.exe.as_ref().map(|p| p.display().to_string()),
            verified: false,
        },
    }
}

pub fn handle_of(file: File) -> Handle {
    Handle::from(file)
}

pub fn file_of(handle: Handle) -> File {
    File::from(handle)
}

/// A directory of this process for what it receives: under
/// `$XDG_RUNTIME_DIR`, or the cache directory when there is none.
pub fn inbox_dir() -> PathBuf {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let base = absolute("XDG_RUNTIME_DIR")
        .or_else(|| absolute("XDG_CACHE_HOME"))
        .or_else(|| absolute("HOME").map(|h| h.join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    base.join("opcp-mcp")
        .join(format!("{}-{started}", std::process::id()))
}

/// Creates `dir`, and its missing parents, readable only by the user. An
/// existing `dir` is kept.
pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}

/// Creates a new file readable only by the user; fails if it exists.
pub fn create_private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// Resolves when the process is asked to terminate (`SIGTERM`).
pub async fn terminated() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut s) => {
            s.recv().await;
        }
        Err(_) => std::future::pending().await,
    }
}
