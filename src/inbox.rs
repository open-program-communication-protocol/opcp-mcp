//! The receiving side: the targets that the instance lists, and the inbox
//! where each accepted delivery is saved until the client takes it.

use std::collections::BTreeMap;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use bytes::Bytes;
use opcp_desktop::core::{
    Admission, Bytes as B, Content, DELIVER, Deliver, Error, MediaType, Program, Receiver, TARGETS,
    Target, TargetId,
};
use opcp_desktop::{Caller, SharedMimeInfo};
use serde::Serialize;

/// Most bytes read from a handle. Data and text are already bounded by the
/// limits of the binding.
const MAX_HANDLE: u64 = 256 * 1024 * 1024;

/// Most bytes of a text item given inline in `take`.
pub const MAX_INLINE_TEXT: usize = 64 * 1024;

/// What is told of the sender. Without confinement the sender is an unknown
/// program (`spec/profiles/desktop.md`, "Identity"): the path of its
/// executable is a fact about the process, never a program identifier.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Sender {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub program: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    pub verified: bool,
}

/// A content item received and not yet taken.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Entry {
    /// Unique while the process runs.
    pub n: u64,
    pub target: String,
    #[serde(rename = "type")]
    pub media_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    pub sender: Sender,
}

#[derive(Debug, Default)]
struct State {
    next: u64,
    pending: BTreeMap<u64, Entry>,
}

/// The receiver of the instance.
pub struct Inbox {
    uid: u32,
    hierarchy: SharedMimeInfo,
    dir: PathBuf,
    targets: Mutex<Vec<Target>>,
    state: Mutex<State>,
    /// Called after the list of pending entries changes.
    changed: Box<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for Inbox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inbox")
            .field("uid", &self.uid)
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Inbox {
    /// An inbox that saves into `dir`, which it creates when it first saves.
    /// Only senders with user id `uid` are admitted.
    pub fn new(
        uid: u32,
        hierarchy: SharedMimeInfo,
        dir: PathBuf,
        changed: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self {
            uid,
            hierarchy,
            dir,
            targets: Mutex::new(Vec::new()),
            state: Mutex::new(State {
                next: 1,
                pending: BTreeMap::new(),
            }),
            changed: Box::new(changed),
        }
    }

    /// Adds a target, or replaces the one with the same identifier: the
    /// same identifier is the same target.
    pub fn publish(&self, target: Target) {
        let mut targets = self.targets.lock().expect("poisoned");
        match targets.iter_mut().find(|t| t.id == target.id) {
            Some(t) => *t = target,
            None => targets.push(target),
        }
    }

    /// Removes a target. Whether it was listed.
    pub fn unpublish(&self, id: &TargetId) -> bool {
        let mut targets = self.targets.lock().expect("poisoned");
        let before = targets.len();
        targets.retain(|t| &t.id != id);
        targets.len() != before
    }

    pub fn targets(&self) -> Vec<Target> {
        self.targets.lock().expect("poisoned").clone()
    }

    /// The pending entries, oldest first.
    pub fn pending(&self) -> Vec<Entry> {
        let state = self.state.lock().expect("poisoned");
        state.pending.values().cloned().collect()
    }

    pub fn get(&self, n: u64) -> Option<Entry> {
        self.state
            .lock()
            .expect("poisoned")
            .pending
            .get(&n)
            .cloned()
    }

    /// Takes every pending entry.
    pub fn take(&self) -> Vec<Entry> {
        let taken: Vec<Entry> = {
            let mut state = self.state.lock().expect("poisoned");
            std::mem::take(&mut state.pending).into_values().collect()
        };
        if !taken.is_empty() {
            (self.changed)();
        }
        taken
    }

    fn reserve(&self, count: usize) -> u64 {
        let mut state = self.state.lock().expect("poisoned");
        let first = state.next;
        state.next += count as u64;
        first
    }

    fn ensure_dir(&self) -> io::Result<()> {
        if let Some(parent) = self.dir.parent() {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        match DirBuilder::new().mode(0o700).create(&self.dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    }

    /// Saves every item, or none.
    async fn save(
        &self,
        target: &TargetId,
        sender: Sender,
        content: Vec<Content<Bytes, OwnedFd>>,
    ) -> Result<Vec<Entry>, Error> {
        self.ensure_dir()
            .map_err(|e| Error::failed(format!("inbox: {e}")))?;
        let first = self.reserve(content.len());
        let mut entries: Vec<Entry> = Vec::new();
        let mut written: Vec<PathBuf> = Vec::new();
        let mut result = Ok(());
        for (i, c) in content.into_iter().enumerate() {
            let n = first + i as u64;
            match self.save_item(n, target, &sender, c, &mut written).await {
                Ok(e) => entries.push(e),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        if let Err(e) = result {
            for p in written {
                let _ = std::fs::remove_file(p);
            }
            return Err(e);
        }
        Ok(entries)
    }

    async fn save_item(
        &self,
        n: u64,
        target: &TargetId,
        sender: &Sender,
        c: Content<Bytes, OwnedFd>,
        written: &mut Vec<PathBuf>,
    ) -> Result<Entry, Error> {
        let media_type = c.media_type().clone();
        let filename = c.filename().map(|f| f.as_str().to_owned());
        let location = c.location().map(|l| l.as_str().to_owned());
        let is_text = media_type.type_() == "text";
        let path = self.dir.join(format!(
            "{n}{}",
            extension(&media_type, filename.as_deref())
        ));
        let mut text = None;
        let saved = match c.into_bytes() {
            None => None,
            Some(B::Text(t)) => {
                write_new(&path, t.as_bytes(), written)?;
                if t.len() <= MAX_INLINE_TEXT {
                    text = Some(t);
                }
                Some(path)
            }
            Some(B::Data(d)) => {
                write_new(&path, &d, written)?;
                if is_text && d.len() <= MAX_INLINE_TEXT {
                    text = String::from_utf8(d.to_vec()).ok();
                }
                Some(path)
            }
            Some(B::Handle(fd)) => {
                let file = create_new(&path)?;
                written.push(path.clone());
                // A handle may be a stream that never ends: copy it apart
                // from the other requests, and only so much of it.
                tokio::task::spawn_blocking(move || copy_handle(fd, file))
                    .await
                    .map_err(|e| Error::failed(format!("copying handle: {e}")))??;
                Some(path)
            }
        };
        Ok(Entry {
            n,
            target: target.as_str().to_owned(),
            media_type: media_type.as_str().to_owned(),
            path: saved,
            filename,
            location,
            text: if is_text { text } else { None },
            sender: sender.clone(),
        })
    }
}

fn create_new(path: &Path) -> Result<File, Error> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::failed(format!("inbox: {e}")))
}

fn write_new(path: &Path, bytes: &[u8], written: &mut Vec<PathBuf>) -> Result<(), Error> {
    let mut f = create_new(path)?;
    written.push(path.to_owned());
    f.write_all(bytes)
        .map_err(|e| Error::failed(format!("inbox: {e}")))
}

fn copy_handle(fd: OwnedFd, mut to: File) -> Result<(), Error> {
    let mut from = File::from(fd).take(MAX_HANDLE + 1);
    let n = io::copy(&mut from, &mut to).map_err(|e| Error::failed(format!("handle: {e}")))?;
    if n > MAX_HANDLE {
        return Err(Error::too_large(format!("at most {MAX_HANDLE} bytes")));
    }
    Ok(())
}

/// The extension of a saved file, so that tools can tell what it is: that
/// of the received file name when it is short and plain, and otherwise one
/// for a few common types. The received name itself is never used.
fn extension(media_type: &MediaType, filename: Option<&str>) -> String {
    let from_name = filename
        .and_then(|f| f.rsplit_once('.'))
        .map(|(_, e)| e)
        .filter(|e| !e.is_empty() && e.len() <= 10 && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    if let Some(e) = from_name {
        return format!(".{}", e.to_ascii_lowercase());
    }
    let e = match media_type.essence().as_str() {
        "text/plain" => "txt",
        "text/markdown" => "md",
        "text/html" => "html",
        "text/csv" => "csv",
        "text/uri-list" => "uris",
        "application/json" => "json",
        "application/pdf" => "pdf",
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        _ if media_type.type_() == "text" => "txt",
        _ => return String::new(),
    };
    format!(".{e}")
}

fn sender_of(caller: &Caller) -> Sender {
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

impl Receiver<Caller, Bytes, OwnedFd> for Inbox {
    fn implements(&self, operation: &str) -> bool {
        operation == DELIVER || operation == TARGETS
    }

    fn admit(&self, caller: &Caller, _: &Admission<'_>) -> Result<(), Error> {
        if caller.peer.uid != self.uid {
            return Err(Error::denied("user not allowed"));
        }
        Ok(())
    }

    async fn targets(&self, _: &Caller) -> Result<Vec<Target>, Error> {
        Ok(self.targets())
    }

    async fn deliver(
        &self,
        caller: &Caller,
        request: Deliver<Bytes, OwnedFd>,
    ) -> Result<(), Error> {
        let exposed = self.targets();
        // The instance itself accepts no content: it has no manifest and
        // its program no media ranges. Content goes to a target.
        let Some(target) = request.target_in(&exposed)? else {
            return Err(Error::not_accepted("content is delivered to a target"));
        };
        if let Some(c) = request
            .content()
            .iter()
            .find(|c| !target.accepts_content(*c, &self.hierarchy))
        {
            return Err(Error::not_accepted(format!(
                "{} is not accepted",
                c.media_type()
            )));
        }
        let id = target.id.clone();
        let entries = self
            .save(&id, sender_of(caller), request.into_content())
            .await?;
        {
            let mut state = self.state.lock().expect("poisoned");
            for e in entries {
                state.pending.insert(e.n, e);
            }
        }
        (self.changed)();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mt(s: &str) -> MediaType {
        MediaType::parse(s).unwrap()
    }

    #[test]
    fn extensions() {
        assert_eq!(extension(&mt("image/png"), None), ".png");
        assert_eq!(extension(&mt("image/png"), Some("cat.PNG")), ".png");
        assert_eq!(extension(&mt("text/x-rust"), None), ".txt");
        assert_eq!(extension(&mt("application/x-thing"), None), "");
        assert_eq!(
            extension(&mt("text/plain"), Some("../../etc/passwd")),
            ".txt"
        );
        assert_eq!(extension(&mt("text/plain"), Some("a.b/c")), ".txt");
        assert_eq!(
            extension(&mt("text/plain"), Some("x.verylongextension")),
            ".txt"
        );
    }
}
