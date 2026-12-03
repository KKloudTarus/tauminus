// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tauminus_domain::project_files::{
    FileEncoding, LineEnding, MAX_EDIT_BYTES, MAX_READ_ONLY_BYTES,
};
use tauminus_domain::{HostPath, HostRef, OsFamily};

use crate::ports::{
    BoxFuture, DecodedFileText, EntryKind, FileCodec, FsError, FsStat, HostFs, ProjectFs,
    ProjectReadHandle, RemoteEntry,
};
use crate::project_files::{
    CreateKind, FsEntry, MetadataReason, ProjectFiles, ProjectFilesError, ProjectScope,
    ReadOutcome, WriteOptions,
};

struct TestCodec;

impl FileCodec for TestCodec {
    fn decode(
        &self,
        bytes: &[u8],
        _forced: Option<FileEncoding>,
    ) -> Result<DecodedFileText, String> {
        let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        Ok(DecodedFileText {
            text: text.to_owned(),
            encoding: FileEncoding::Utf8,
            bom: false,
        })
    }

    fn encode(&self, text: &str, _encoding: FileEncoding, _bom: bool) -> Result<Vec<u8>, String> {
        Ok(text.as_bytes().to_vec())
    }
}

#[derive(Default)]
struct FakeFsState {
    entries: HashMap<String, (EntryKind, Vec<u8>, Option<u32>)>,
    /// Optional simulated reported size (for the 100 MiB boundary test
    /// without allocating 100 MiB in RAM).
    reported_size: HashMap<String, u64>,
    /// Symlink map: `link_path` -> `canonical_target`.
    symlinks: HashMap<String, String>,
    /// Entries returned by `list(dir)` verbatim (for `NoAccess` / hostile names).
    list_override: HashMap<String, Vec<RemoteEntry>>,
    /// If true, `rename_replace` returns `CannotReplace`.
    forbid_replace: bool,
    /// If true, `rename_replace` fails with a generic I/O error.
    fail_rename: bool,
    /// If true, the next non-staged `rename_no_replace` returns `CrossDevice`.
    cross_device_rename: bool,
    connection: FakeConnection,
    /// Recorded sequence of staged writes and renames.
    ops: Vec<String>,
}

#[derive(Default, PartialEq, Eq)]
enum FakeConnection {
    #[default]
    Connected,
    DisconnectAfterMutation,
    Disconnected,
}

impl FakeConnection {
    fn finish_mutation(&mut self) {
        if *self == Self::DisconnectAfterMutation {
            *self = Self::Disconnected;
        }
    }
}

struct FakeFs {
    state: Arc<Mutex<FakeFsState>>,
}

impl FakeFs {
    fn new() -> (Arc<Self>, Arc<Mutex<FakeFsState>>) {
        let state = Arc::new(Mutex::new(FakeFsState::default()));
        (
            Arc::new(Self {
                state: Arc::clone(&state),
            }),
            state,
        )
    }

    fn entry_for(path: &str, kind: EntryKind, size: u64, mode: Option<u32>) -> RemoteEntry {
        let name = path.rsplit('/').next().unwrap_or(path).to_owned();
        RemoteEntry {
            name,
            kind,
            size,
            modified: Some(1_700_000_000),
            mode,
            uid: Some(1000),
            gid: Some(1000),
            owner: Some("alice".into()),
            group: Some("dev".into()),
        }
    }

    fn replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        operation: &'static str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let mut guard = self.state.lock().unwrap();
            if guard.cross_device_rename && !from.contains(".tauminus-save-") {
                return Err(FsError::CrossDevice);
            }
            if guard.forbid_replace {
                return Err(FsError::CannotReplace {
                    path: to.to_owned(),
                    reason: "server lacks posix-rename@openssh.com".into(),
                });
            }
            if guard.fail_rename {
                return Err(FsError::Io("simulated rename failure".into()));
            }
            let item = guard
                .entries
                .remove(from)
                .ok_or_else(|| FsError::NotFound(from.to_owned()))?;
            guard.symlinks.remove(to);
            guard.entries.insert(to.to_owned(), item);
            guard.ops.push(format!("{operation}:{from}->{to}"));
            guard.connection.finish_mutation();
            Ok(())
        })
    }
}

impl ProjectFs for FakeFs {
    fn bind_root(self: Arc<Self>, _: &str) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async move { Ok(self as Arc<dyn ProjectFs>) })
    }

    fn family(&self) -> OsFamily {
        OsFamily::Posix
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if let Some(target) = guard.symlinks.get(path) {
                return Ok(target.clone());
            }
            if guard.entries.contains_key(path) || guard.list_override.contains_key(path) {
                return Ok(path.to_owned());
            }
            Err(FsError::NotFound(path.to_owned()))
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if guard.connection == FakeConnection::Disconnected {
                return Err(FsError::Disconnected("simulated connection loss".into()));
            }
            let resolved = guard.symlinks.get(path).map_or(path, String::as_str);
            let (kind, data, mode) = guard
                .entries
                .get(resolved)
                .ok_or_else(|| FsError::NotFound(path.to_owned()))?;
            let size = guard
                .reported_size
                .get(resolved)
                .copied()
                .unwrap_or(data.len() as u64);
            Ok(FsStat {
                entry: Self::entry_for(resolved, *kind, size, *mode),
                known_size: Some(size),
                hard_links: Some(1),
            })
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if guard.connection == FakeConnection::Disconnected {
                return Err(FsError::Disconnected("simulated connection loss".into()));
            }
            if guard.symlinks.contains_key(path) {
                return Ok(FsStat {
                    entry: Self::entry_for(path, EntryKind::Link, 0, Some(0o777)),
                    known_size: Some(0),
                    hard_links: Some(1),
                });
            }
            let (kind, data, mode) = guard
                .entries
                .get(path)
                .ok_or_else(|| FsError::NotFound(path.to_owned()))?;
            let size = guard
                .reported_size
                .get(path)
                .copied()
                .unwrap_or(data.len() as u64);
            Ok(FsStat {
                entry: Self::entry_for(path, *kind, size, *mode),
                known_size: Some(size),
                hard_links: Some(1),
            })
        })
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let guard = state.lock().unwrap();
            if let Some(entries) = guard.list_override.get(dir) {
                return Ok(entries.clone());
            }
            let prefix = if dir == "/" {
                "/".to_owned()
            } else {
                format!("{dir}/")
            };
            let mut out = Vec::new();
            for (path, (kind, data, mode)) in &guard.entries {
                if let Some(rest) = path.strip_prefix(&prefix)
                    && !rest.is_empty()
                    && !rest.contains('/')
                {
                    let size = guard
                        .reported_size
                        .get(path)
                        .copied()
                        .unwrap_or(data.len() as u64);
                    out.push(Self::entry_for(path, *kind, size, *mode));
                }
            }
            Ok(out)
        })
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .ops
                .push(format!("open_read:{path}"));
            let stat = self.stat(path).await?;
            let data = self.state.lock().unwrap().entries[path].1.clone();
            Ok(Box::new(FakeRead { stat, data }) as Box<dyn ProjectReadHandle>)
        })
    }

    fn probe_writable<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async { Ok(()) })
    }

    fn write_staged<'a>(
        &'a self,
        staged_path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let state = Arc::clone(&self.state);
        let data = data.to_vec();
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.ops.push(format!("write_staged:{staged_path}"));
            let len = data.len() as u64;
            guard
                .entries
                .insert(staged_path.to_owned(), (EntryKind::File, data, mode));
            Ok(FsStat {
                entry: Self::entry_for(staged_path, EntryKind::File, len, mode),
                known_size: Some(len),
                hard_links: Some(1),
            })
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        staged_to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            let (_, data, _) = guard
                .entries
                .get(from)
                .cloned()
                .ok_or_else(|| FsError::NotFound(from.to_owned()))?;
            let len = data.len() as u64;
            guard
                .entries
                .insert(staged_to.to_owned(), (EntryKind::File, data, mode));
            Ok(FsStat {
                entry: Self::entry_for(staged_to, EntryKind::File, len, mode),
                known_size: Some(len),
                hard_links: Some(1),
            })
        })
    }

    fn remove_staged<'a>(&'a self, staged_path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            guard.ops.push(format!("remove_staged:{staged_path}"));
            guard.entries.remove(staged_path);
            Ok(())
        })
    }

    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            if guard.cross_device_rename && !from.contains(".tauminus-save-") {
                return Err(FsError::CrossDevice);
            }
            if guard.entries.contains_key(to) {
                return Err(FsError::AlreadyExists(to.to_owned()));
            }
            let item = guard
                .entries
                .remove(from)
                .ok_or_else(|| FsError::NotFound(from.to_owned()))?;
            guard.entries.insert(to.to_owned(), item);
            guard.ops.push(format!("rename_no_replace:{from}->{to}"));
            guard.connection.finish_mutation();
            Ok(())
        })
    }

    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.replace(from, to, "rename_replace")
    }

    fn publish_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.replace(from, to, "publish_replace")
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            if guard.entries.contains_key(path) {
                return Err(FsError::AlreadyExists(path.to_owned()));
            }
            guard
                .entries
                .insert(path.to_owned(), (EntryKind::Dir, Vec::new(), Some(0o755)));
            guard.connection.finish_mutation();
            Ok(())
        })
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let mut guard = state.lock().unwrap();
            if guard.entries.contains_key(path) {
                return Err(FsError::AlreadyExists(path.to_owned()));
            }
            guard
                .entries
                .insert(path.to_owned(), (EntryKind::File, Vec::new(), Some(0o644)));
            guard.connection.finish_mutation();
            Ok(())
        })
    }
}

struct FakeRead {
    stat: FsStat,
    data: Vec<u8>,
}

impl ProjectReadHandle for FakeRead {
    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>> {
        Box::pin(async { Ok(self.stat.clone()) })
    }

    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>> {
        Box::pin(async move {
            let start = usize::try_from(offset)
                .unwrap_or(self.data.len())
                .min(self.data.len());
            let end = start
                .saturating_add(usize::try_from(len).unwrap_or(usize::MAX))
                .min(self.data.len());
            Ok(self.data[start..end].to_vec())
        })
    }
}

struct FakeHostFs(Arc<FakeFs>);

impl HostFs for FakeHostFs {
    fn open<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        let fs: Arc<dyn ProjectFs> = self.0.clone();
        Box::pin(async move { Ok(fs) })
    }
}

fn scope() -> ProjectScope {
    ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(OsFamily::Posix, "/srv/project").unwrap(),
    }
}

#[tokio::test]
async fn age_identity_with_windows_1252_comment_header_is_blocked_by_both_reads() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/identity.txt".into(),
            (
                EntryKind::File,
                b"# created: caf\xe9\n# public key: age1example\nAGE-SECRET-KEY-1EXAMPLE\n"
                    .to_vec(),
                Some(0o600),
            ),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert!(matches!(
        pf.read(&scope(), "identity.txt", None).await.unwrap(),
        ReadOutcome::MetadataOnly {
            reason: MetadataReason::PrivateKey,
            ..
        }
    ));
    assert!(matches!(
        pf.read_range(&scope(), "identity.txt", 0, 64).await,
        Err(ProjectFilesError::PrivateKey)
    ));
}

fn disconnecting_project_files() -> (ProjectFiles, Arc<Mutex<FakeFsState>>) {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/source.txt".into(),
            (EntryKind::File, b"source".to_vec(), Some(0o640)),
        );
        s.entries.insert(
            "/srv/project/target.txt".into(),
            (EntryKind::File, b"target bytes".to_vec(), Some(0o644)),
        );
        s.connection = FakeConnection::DisconnectAfterMutation;
    }
    (
        ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec)),
        state,
    )
}

#[tokio::test]
async fn create_returns_known_metadata_after_post_mutation_disconnect() {
    for (kind, entry_kind) in [
        (CreateKind::File, EntryKind::File),
        (CreateKind::Dir, EntryKind::Dir),
    ] {
        let (pf, state) = disconnecting_project_files();
        let entry = pf.create(&scope(), "new", kind).await.unwrap();
        assert_eq!(
            entry,
            FsEntry::from_remote(RemoteEntry {
                name: "new".into(),
                kind: entry_kind,
                size: 0,
                modified: None,
                mode: None,
                uid: None,
                gid: None,
                owner: None,
                group: None,
            })
        );
        assert_eq!(
            state.lock().unwrap().entries["/srv/project/new"].0,
            entry_kind
        );
    }
}

#[tokio::test]
async fn rename_returns_source_metadata_after_post_mutation_disconnect() {
    let (pf, state) = disconnecting_project_files();
    let entry = pf
        .rename(&scope(), "source.txt", "target.txt", true)
        .await
        .unwrap();
    assert_eq!(
        entry,
        FsEntry::from_remote(FakeFs::entry_for(
            "target.txt",
            EntryKind::File,
            6,
            Some(0o640)
        ))
    );
    let s = state.lock().unwrap();
    assert!(!s.entries.contains_key("/srv/project/source.txt"));
    assert_eq!(s.entries["/srv/project/target.txt"].1, b"source");
}

#[tokio::test]
async fn copy_returns_staged_metadata_after_post_mutation_disconnect() {
    let (pf, state) = disconnecting_project_files();
    state
        .lock()
        .unwrap()
        .reported_size
        .insert("/srv/project/source.txt".into(), 10);
    let entry = pf
        .copy(&scope(), "source.txt", "target.txt", true)
        .await
        .unwrap();
    assert_eq!(
        entry,
        FsEntry::from_remote(FakeFs::entry_for(
            "target.txt",
            EntryKind::File,
            6,
            Some(0o644)
        ))
    );
    let s = state.lock().unwrap();
    assert_eq!(s.entries["/srv/project/source.txt"].1, b"source");
    assert_eq!(s.entries["/srv/project/target.txt"].1, b"source");
    assert!(s.ops.iter().any(|op| op.starts_with("publish_replace:")));
}

#[tokio::test]
async fn copy_over_symlink_uses_source_mode_and_keeps_referent() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/source.txt".into(),
            (EntryKind::File, b"source".to_vec(), Some(0o600)),
        );
        s.entries.insert(
            "/srv/project/referent.txt".into(),
            (EntryKind::File, b"referent".to_vec(), Some(0o644)),
        );
        s.symlinks.insert(
            "/srv/project/target.txt".into(),
            "/srv/project/referent.txt".into(),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    pf.copy(&scope(), "source.txt", "target.txt", true)
        .await
        .unwrap();

    let s = state.lock().unwrap();
    let (_, bytes, staged_mode) = &s.entries["/srv/project/target.txt"];
    assert_eq!(*staged_mode, Some(0o600));
    assert_eq!(bytes, b"source");
    assert_eq!(s.entries["/srv/project/referent.txt"].1, b"referent");
    assert!(!s.symlinks.contains_key("/srv/project/target.txt"));
    assert!(s.ops.iter().any(|op| op.starts_with("publish_replace:")));
}

#[tokio::test]
async fn listing_distinguishes_kinds_and_sanitizes_host_names() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries.insert(
            "/srv/project".into(),
            (EntryKind::Dir, Vec::new(), Some(0o755)),
        );
        s.list_override.insert(
            "/srv/project".into(),
            vec![
                FakeFs::entry_for("evil\u{202E}txt.exe\n", EntryKind::File, 12, Some(0o644)),
                FakeFs::entry_for("sub", EntryKind::Dir, 0, Some(0o755)),
                FakeFs::entry_for("link", EntryKind::Link, 0, Some(0o777)),
                FakeFs::entry_for("secret-dir", EntryKind::NoAccess, 0, None),
            ],
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let listing = pf.list(&scope(), "").await.unwrap();
    assert_eq!(listing.entries[0].kind, EntryKind::Dir);
    assert_eq!(listing.entries[0].display_name, "sub");
    let evil = listing
        .entries
        .iter()
        .find(|e| e.kind == EntryKind::File)
        .unwrap();
    assert_eq!(evil.display_name, "eviltxt.exe");
    assert!(listing.entries.iter().any(|e| e.kind == EntryKind::Link));
    assert!(
        listing
            .entries
            .iter()
            .any(|e| e.kind == EntryKind::NoAccess)
    );
}

#[tokio::test]
async fn size_boundaries_10mb_10mb_plus_1_and_over_100mb() {
    let edit_limit = usize::try_from(MAX_EDIT_BYTES).unwrap();
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/exact10.txt".into(),
            (EntryKind::File, vec![b'a'; edit_limit], Some(0o644)),
        );

        s.entries.insert(
            "/srv/project/over10.txt".into(),
            (EntryKind::File, vec![b'b'; edit_limit + 1], Some(0o644)),
        );
        s.entries.get_mut("/srv/project/over10.txt").unwrap().1[edit_limit] = b'z';

        s.entries.insert(
            "/srv/project/over100.txt".into(),
            (EntryKind::File, b"huge\n".to_vec(), Some(0o644)),
        );
        s.reported_size
            .insert("/srv/project/over100.txt".into(), MAX_READ_ONLY_BYTES + 1);
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));

    let ReadOutcome::Text { bytes, .. } = pf.read(&scope(), "exact10.txt", None).await.unwrap()
    else {
        panic!("expected the full editable file");
    };
    assert_eq!(bytes.len(), edit_limit);
    assert!(bytes.iter().all(|&byte| byte == b'a'));
    assert!(matches!(
        pf.read(&scope(), "over10.txt", None).await.unwrap(),
        ReadOutcome::ReadOnlyRange { .. }
    ));
    let range = pf
        .read_range(&scope(), "over10.txt", MAX_EDIT_BYTES - 8, 16)
        .await
        .unwrap();
    assert_eq!(range.bytes, b"bbbbbbbbz");
    assert!(range.eof);
    assert!(matches!(
        pf.read(&scope(), "over100.txt", None).await.unwrap(),
        ReadOutcome::MetadataOnly {
            reason: MetadataReason::TooLarge,
            ..
        }
    ));
}

#[tokio::test]
async fn write_stages_first_and_cleans_up_on_cannot_replace_or_failure() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/app.rs".into(),
            (EntryKind::File, b"original".to_vec(), Some(0o644)),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(Arc::clone(&fs))), Arc::new(TestCodec));

    // 1. Happy path: staged write precedes atomic publication.
    pf.write(
        &scope(),
        "app.rs",
        "updated",
        WriteOptions {
            line_ending: LineEnding::Lf,
            ..WriteOptions::default()
        },
    )
    .await
    .unwrap();
    {
        let s = state.lock().unwrap();
        assert_eq!(s.ops.len(), 2);
        assert!(s.ops[0].starts_with("write_staged:/srv/project/.app.rs.tauminus-save-"));
        assert!(s.ops[1].starts_with("publish_replace:/srv/project/.app.rs.tauminus-save-"));
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"updated");
    }

    // 2. Transport without rename-over returns CannotReplace, leaves original, removes staged.
    state.lock().unwrap().forbid_replace = true;
    let err = pf
        .write(&scope(), "app.rs", "blocked", WriteOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        ProjectFilesError::Fs(FsError::CannotReplace { .. })
    ));
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"updated");
        assert!(
            !s.entries.keys().any(|k| k.contains(".tauminus-save-")),
            "staged file must be removed on CannotReplace"
        );
    }

    // 3. Failed rename keeps original and removes staged file.
    {
        let mut s = state.lock().unwrap();
        s.forbid_replace = false;
        s.fail_rename = true;
    }
    assert!(
        pf.write(&scope(), "app.rs", "broken", WriteOptions::default())
            .await
            .is_err()
    );
    {
        let s = state.lock().unwrap();
        assert_eq!(s.entries["/srv/project/app.rs"].1, b"updated");
        assert!(!s.entries.keys().any(|k| k.contains(".tauminus-save-")));
    }
}

#[tokio::test]
async fn symlink_escape_is_refused() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/etc/passwd".into(),
            (EntryKind::File, b"root:x:0:0".to_vec(), Some(0o644)),
        );
        s.symlinks
            .insert("/srv/project/escape".into(), "/etc/passwd".into());
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert!(matches!(
        pf.read(&scope(), "escape", None).await,
        Err(ProjectFilesError::EscapesRoot)
    ));
    assert!(matches!(
        pf.write(&scope(), "escape", "pwn", WriteOptions::default())
            .await,
        Err(ProjectFilesError::EscapesRoot)
    ));
}

#[tokio::test]
async fn ranges_use_the_full_content_policy() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/document.txt".into(),
            (
                EntryKind::File,
                b"-----BEGIN OPENSSH PRIVATE KEY-----\nplaceholder\n".to_vec(),
                None,
            ),
        );
        let mut late_nul = vec![b'x'; tauminus_domain::project_files::BINARY_WINDOW + 16];
        late_nul[tauminus_domain::project_files::BINARY_WINDOW + 8] = 0;
        s.entries.insert(
            "/srv/project/late-nul.txt".into(),
            (EntryKind::File, late_nul, None),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    assert_eq!(
        pf.read_range(&scope(), "document.txt", 0, 10).await,
        Err(ProjectFilesError::PrivateKey)
    );
    assert_eq!(
        pf.read_range(&scope(), "late-nul.txt", 0, 10).await,
        Err(ProjectFilesError::BinaryFile)
    );
}

#[tokio::test]
async fn editor_save_through_link_preserves_link_and_referent_mode() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/sub".into(),
            (EntryKind::Dir, Vec::new(), None),
        );
        s.entries.insert(
            "/srv/project/sub/original.txt".into(),
            (EntryKind::File, b"old".to_vec(), Some(0o640)),
        );
        s.symlinks.insert(
            "/srv/project/edit.txt".into(),
            "/srv/project/sub/original.txt".into(),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs.clone())), Arc::new(TestCodec));
    pf.write(&scope(), "edit.txt", "new", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        fs.lstat("/srv/project/edit.txt").await.unwrap().entry.kind,
        EntryKind::Link
    );
    let s = state.lock().unwrap();
    let (_, bytes, mode) = &s.entries["/srv/project/sub/original.txt"];
    assert_eq!(bytes, b"new");
    assert_eq!(*mode, Some(0o640));
    assert!(
        s.ops[0].starts_with("write_staged:/srv/project/sub/"),
        "{:?}",
        s.ops
    );
}

#[tokio::test]
async fn read_range_rejects_non_regular_file_before_opening() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/pipe".into(),
            (EntryKind::Other, Vec::new(), None),
        );
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let err = pf.read_range(&scope(), "pipe", 0, 16).await.unwrap_err();
    assert!(matches!(err, ProjectFilesError::Fs(FsError::NotAFile(_))));
    let ops = &state.lock().unwrap().ops;
    assert!(
        !ops.iter().any(|op| op.starts_with("open_read:")),
        "non-regular file must not be opened before type check: {ops:?}"
    );
}

#[tokio::test]
async fn cross_device_move_refuses_without_modifying_source_or_destination() {
    let (fs, state) = FakeFs::new();
    {
        let mut s = state.lock().unwrap();
        s.entries
            .insert("/srv/project".into(), (EntryKind::Dir, Vec::new(), None));
        s.entries.insert(
            "/srv/project/src.txt".into(),
            (EntryKind::File, b"source-bytes".to_vec(), Some(0o644)),
        );
        s.entries.insert(
            "/srv/project/dst.txt".into(),
            (EntryKind::File, b"existing-dest".to_vec(), Some(0o644)),
        );
        s.cross_device_rename = true;
    }
    let pf = ProjectFiles::new(Arc::new(FakeHostFs(fs)), Arc::new(TestCodec));
    let err = pf
        .rename(&scope(), "src.txt", "dst.txt", true)
        .await
        .unwrap_err();
    assert!(matches!(err, ProjectFilesError::Fs(FsError::CrossDevice)));
    let s = state.lock().unwrap();
    assert_eq!(s.entries["/srv/project/src.txt"].1, b"source-bytes");
    assert_eq!(s.entries["/srv/project/dst.txt"].1, b"existing-dest");
    assert!(
        !s.entries.keys().any(|k| k.contains(".tauminus-save-")),
        "no staged copy should be created when refusing cross-device move"
    );
}
