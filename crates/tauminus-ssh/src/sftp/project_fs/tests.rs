// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use russh_sftp::protocol::{Attrs, Data, File, Handle, Name, Packet, Status, Version};
use russh_sftp::server::{self, Handler, StatusReply};
use tauminus_app::ports::{DecodedFileText, FileCodec, HostFs};
use tauminus_app::project_files::contract::run_project_fs_contract;
use tauminus_app::project_files::{ProjectFiles, ProjectFilesError, ProjectScope, WriteOptions};
use tauminus_domain::project_files::FileEncoding;
use tauminus_domain::{HostPath, HostRef};

use super::*;
use crate::sftp::POSIX_RENAME;

#[tokio::test]
async fn publish_refuses_permissions_tightened_after_staging() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let fs = connect(peer).await;
    let staged = "/project/staged";
    let target = "/project/original";
    let stage = fs
        .write_staged(staged, b"staged", Some(0o644))
        .await
        .unwrap();
    fs.0.raw
        .setstat(
            target,
            FileAttributes {
                permissions: Some(0o600),
                ..FileAttributes::default()
            },
        )
        .await
        .unwrap();

    let result = stage
        .publish_replace(
            target,
            PublishTarget {
                kind: EntryKind::File,
                mode: Some(0o644),
            },
        )
        .await;
    assert!(
        matches!(result, Err(FsError::CannotReplace { .. })),
        "{result:?}"
    );
    assert!(matches!(fs.lstat(staged).await, Err(FsError::NotFound(_))));
    assert_eq!(fs.lstat(target).await.unwrap().entry.mode, Some(0o600));
    assert_eq!(read_file(&fs, target).await, b"original bytes");
}

#[tokio::test(start_paused = true)]
async fn sftp_filesystem_reports_idle_channel_eof() {
    let (client, server) = tokio::io::duplex(1024);
    let peer = tokio::spawn(crate::sftp::idle_test_peer(server));
    let fs = SftpProjectFs::new(Sftp::from_stream(client, None).await.unwrap());
    // Keep the observation independent of filesystem requests.
    peer.abort();
    let _ = peer.await;
    tokio::time::timeout(std::time::Duration::from_secs(1), fs.closed())
        .await
        .expect("idle SFTP filesystem did not report EOF");
    assert!(!fs.is_open());
}

#[tokio::test]
async fn copy_refuses_permissions_tightened_during_staging() {
    let mut peer = Peer::new(true, false);
    peer.original();
    peer.files
        .insert("/project/source".into(), Node::new(0o100_644));
    peer.files.get_mut("/project/source").unwrap().data = b"source bytes".to_vec();
    peer.tighten_on_write = Some("/project/original");
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(Arc::clone(&fs))), Arc::new(Utf8));

    let result = project.copy(&scope(), "source", "original", true).await;
    assert!(
        matches!(
            result,
            Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
        ),
        "{result:?}"
    );
    assert_eq!(
        fs.lstat("/project/original").await.unwrap().entry.mode,
        Some(0o600)
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    assert!(
        fs.list("/project")
            .await
            .unwrap()
            .iter()
            .all(|entry| !entry.name.contains(".tauminus-save-"))
    );
}

#[tokio::test]
async fn disconnected_status_invalidates_the_open_sftp_stream() {
    for status in [StatusCode::NoConnection, StatusCode::ConnectionLost] {
        let mut peer = Peer::new(true, false);
        peer.lstat_status = Some(status);
        let fs = connect(peer).await;
        assert!(fs.is_open());
        assert!(matches!(
            fs.lstat("/project").await,
            Err(FsError::Disconnected(_))
        ));
        assert!(!fs.is_open());
    }
}

#[tokio::test]
async fn shared_project_fs_contract() {
    let fs = connect(Peer::new(true, true)).await;
    let root = HostPath::parse(OsFamily::Posix, "/project").unwrap();
    run_project_fs_contract(Arc::new(fs), root, Some("outside-link")).await;
}

#[tokio::test]
async fn acknowledged_empty_create_succeeds_when_close_fails() {
    let mut peer = Peer::new(true, false);
    let failed_closes = Arc::new(AtomicUsize::new(0));
    peer.failed_closes = Some(Arc::clone(&failed_closes));
    let fs = connect(peer).await;
    let path = "/project/created.txt";

    fs.create_empty_file(path).await.unwrap();

    assert_eq!(failed_closes.load(Ordering::Relaxed), 1);
    let created = fs.lstat(path).await.unwrap();
    assert_eq!(created.entry.kind, EntryKind::File);
    assert_eq!(created.known_size, Some(0));
}

#[tokio::test]
async fn missing_posix_rename_keeps_original_and_project_write_cleans_stage() {
    let mut peer = Peer::new(false, false);
    peer.original();
    let fs = Arc::new(connect(peer).await);
    let scope = ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(OsFamily::Posix, "/project").unwrap(),
    };
    let project = ProjectFiles::new(Arc::new(Files(Arc::clone(&fs))), Arc::new(Utf8));
    assert!(matches!(
        project.write(&scope, "original", "replacement", WriteOptions { replace: true, ..WriteOptions::default() }).await,
        Err(ProjectFilesError::Fs(FsError::CannotReplace { path, reason }))
            if path == "/project/original" && reason == "server does not support posix-rename@openssh.com"
    ));
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    let names: Vec<_> = fs
        .list("/project")
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names.len(), 2);
    assert!(!names.iter().any(|name| name.contains(".tauminus-save-")));
}

#[tokio::test]
async fn replace_refuses_different_owner_or_group() {
    for (uid, gid) in [(1002, 1001), (1000, 1002)] {
        let mut peer = Peer::new(true, false);
        let original = peer.original();
        original.attrs.uid = Some(uid);
        original.attrs.gid = Some(gid);
        let fs = connect(peer).await;
        let _stage = fs
            .write_staged("/project/staged", b"new", Some(0o4640))
            .await
            .unwrap();
        assert!(matches!(
            fs.rename_replace("/project/staged", "/project/original").await,
            Err(FsError::CannotReplace { path, reason })
                if path == "/project/original" && reason == "owner or group differs or is unavailable"
        ));
        assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
        assert_eq!(read_file(&fs, "/project/staged").await, b"new");
    }
}

#[tokio::test]
async fn staged_identity_change_refuses_publication_of_write_or_copy() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let fs = connect(peer).await;
    let target = "/project/original";
    let staged = "/project/staged";
    for copy in [false, true] {
        let stage = if copy {
            fs.copy_to_staged(target, staged, Some(0o644))
                .await
                .unwrap()
        } else {
            fs.write_staged(staged, b"staged", Some(0o644))
                .await
                .unwrap()
        };
        assert_eq!(read_file(&fs, target).await, b"original bytes");
        fs.rename_no_replace(staged, "/project/retired")
            .await
            .unwrap();
        let foreign = fs
            .write_staged(staged, b"foreign file", Some(0o644))
            .await
            .unwrap();
        assert!(matches!(
            stage
                .publish_replace(
                    target,
                    PublishTarget {
                        kind: EntryKind::File,
                        mode: Some(0o644)
                    }
                )
                .await,
            Err(FsError::CannotReplace { .. })
        ));
        assert_eq!(read_file(&fs, target).await, b"original bytes");
        assert_eq!(read_file(&fs, staged).await, b"foreign file");
        foreign.discard().await.unwrap();
        fs.0.raw.remove("/project/retired").await.unwrap();
    }
}

#[tokio::test]
async fn replace_refuses_missing_owner_or_group() {
    for (uid, gid) in [(None, Some(1001)), (Some(1000), None)] {
        let mut peer = Peer::new(true, false);
        let original = peer.original();
        original.attrs.uid = uid;
        original.attrs.gid = gid;
        let fs = connect(peer).await;
        let staged = fs
            .write_staged("/project/staged", b"new", Some(0o644))
            .await
            .unwrap();
        let expected = PublishTarget {
            kind: EntryKind::File,
            mode: Some(0o644),
        };
        assert!(matches!(
            staged.publish_replace("/project/original", expected).await,
            Err(FsError::CannotReplace { reason, .. }) if reason == "owner or group differs or is unavailable"
        ));
        assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
    }
}

#[tokio::test]
async fn staged_writes_and_copies_sync_on_the_open_handle_when_advertised() {
    let peer = Peer::new(true, true);
    let syncs = Arc::clone(&peer.syncs);
    let fs = connect(peer).await;
    let source = "/project/source";
    let staged = fs.write_staged(source, b"contents", None).await.unwrap();
    assert_eq!(staged.stat().entry.mode, Some(0o600));
    assert_eq!(syncs.load(Ordering::Relaxed), 1);
    let stat = fs
        .copy_to_staged(source, "/project/copy", Some(0o7640))
        .await
        .unwrap();
    assert_eq!(stat.stat().entry.mode, Some(0o640));
    assert_eq!(syncs.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn failed_write_and_copy_close_and_remove_staged_files() {
    let mut peer = Peer::new(true, true);
    peer.original();
    peer.fail_write = true;
    let fs = connect(peer).await;
    let stage = "/project/staged";
    assert!(fs.write_staged(stage, b"bytes", None).await.is_err());
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
    assert!(
        fs.copy_to_staged("/project/original", stage, None)
            .await
            .is_err()
    );
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
    assert_eq!(read_file(&fs, "/project/original").await, b"original bytes");
}

#[tokio::test]
async fn failed_close_still_rejects_unpublished_writes_and_copies() {
    let mut peer = Peer::new(true, false);
    peer.original();
    peer.failed_closes = Some(Arc::new(AtomicUsize::new(0)));
    let fs = connect(peer).await;
    let stage = "/project/staged";

    assert!(fs.write_staged(stage, b"bytes", None).await.is_err());
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
    assert!(
        fs.copy_to_staged("/project/original", stage, None)
            .await
            .is_err()
    );
    assert!(matches!(fs.lstat(stage).await, Err(FsError::NotFound(_))));
}

#[tokio::test]
async fn listing_keeps_numeric_ids_and_names_and_maps_sftp_statuses() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let fs = connect(peer).await;
    let listing = fs.list("/project").await.unwrap();
    let entry = listing.iter().find(|e| e.name == "original").unwrap();
    assert_eq!((entry.uid, entry.gid), (Some(1000), Some(1001)));
    assert_eq!(
        (entry.owner.as_deref(), entry.group.as_deref()),
        (Some("editor"), Some("staff"))
    );
    assert!(matches!(
        fs.list("/missing").await,
        Err(FsError::NotFound(_))
    ));
    assert!(matches!(
        fs.list("/restricted").await,
        Err(FsError::PermissionDenied(_))
    ));
}

#[tokio::test]
async fn whole_and_range_reads_each_open_the_file_once() {
    let mut peer = Peer::new(true, false);
    peer.original();
    let opens = peer.read_opens.clone();
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(fs)), Arc::new(Utf8));

    project.read(&scope(), "original", None).await.unwrap();
    assert_eq!(opens.load(Ordering::SeqCst), 1);
    let range = project
        .read_range(&scope(), "original", 2, 4)
        .await
        .unwrap();
    assert_eq!(range.bytes, b"igin");
    assert_eq!(opens.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn project_reads_refuse_an_unknown_size_before_reading_data() {
    let mut peer = Peer::new(true, false);
    peer.original().report_size = false;
    let reads = peer.reads.clone();
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(fs)), Arc::new(Utf8));
    for error in [
        project
            .read_range(&scope(), "original", 0, 10)
            .await
            .unwrap_err(),
        project.read(&scope(), "original", None).await.unwrap_err(),
    ] {
        assert_eq!(
            error,
            ProjectFilesError::Fs(FsError::Io("file size is unknown".into()))
        );
    }
    assert_eq!(reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn denied_lstat_of_entry_without_type_is_reported_as_no_access() {
    let mut peer = Peer::new(true, false);
    peer.files
        .insert("/project/denied".into(), Node::new(0o100_600));
    peer.files
        .insert("/project/missing-type".into(), Node::new(0o040_700));
    let fs = Arc::new(connect(peer).await)
        .bind_root("/project")
        .await
        .unwrap();
    let entries = fs.list("/project").await.unwrap();
    assert!(
        entries
            .iter()
            .any(|entry| entry.name == "denied" && entry.kind == EntryKind::NoAccess)
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.name == "missing-type" && entry.kind == EntryKind::Dir)
    );
}

#[tokio::test]
async fn save_through_link_keeps_the_sftp_referent_mode_and_link() {
    let mut peer = Peer::new(true, true);
    peer.original().attrs.permissions = Some(0o100_640);
    peer.files
        .insert("/project/edit-link".into(), Node::new(0o120_777));
    let fs = Arc::new(connect(peer).await);
    let project = ProjectFiles::new(Arc::new(Files(fs.clone())), Arc::new(Utf8));

    project
        .write(&scope(), "edit-link", "edited", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(
        fs.lstat("/project/edit-link").await.unwrap().entry.kind,
        EntryKind::Link
    );
    assert_eq!(read_file(&fs, "/project/original").await, b"edited");
    assert_eq!(
        fs.lstat("/project/original").await.unwrap().entry.mode,
        Some(0o640)
    );
}

fn scope() -> ProjectScope {
    ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(OsFamily::Posix, "/project").unwrap(),
    }
}

struct Files(Arc<SftpProjectFs>);

impl HostFs for Files {
    fn open<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async { Ok(self.0.clone() as Arc<dyn ProjectFs>) })
    }
}

struct Utf8;

impl FileCodec for Utf8 {
    fn decode(&self, bytes: &[u8], _: Option<FileEncoding>) -> Result<DecodedFileText, String> {
        Ok(DecodedFileText {
            text: String::from_utf8(bytes.to_vec()).map_err(|error| error.to_string())?,
            encoding: FileEncoding::Utf8,
            bom: false,
        })
    }

    fn encode(&self, text: &str, _: FileEncoding, _: bool) -> Result<Vec<u8>, String> {
        Ok(text.as_bytes().to_vec())
    }
}

async fn read_file(fs: &SftpProjectFs, path: &str) -> Vec<u8> {
    let handle = fs.open_read(path).await.unwrap();
    let bytes = handle.read_at(0, 50).await.unwrap();
    handle.close().await.unwrap();
    bytes
}

async fn connect(peer: Peer) -> SftpProjectFs {
    let (client, server) = tokio::io::duplex(128 * 1024);
    tokio::spawn(server::run(server, peer));
    SftpProjectFs::new(Sftp::from_stream(client, None).await.unwrap())
}

struct Node {
    attrs: FileAttributes,
    data: Vec<u8>,
    report_size: bool,
}

impl Node {
    fn new(mode: u32) -> Self {
        Self {
            attrs: FileAttributes {
                permissions: Some(mode),
                uid: Some(1000),
                gid: Some(1001),
                ..FileAttributes::default()
            },
            data: Vec::new(),
            report_size: true,
        }
    }

    fn stat(&self, id: u32) -> Attrs {
        let mut attrs = self.attrs.clone();
        attrs.size = self.report_size.then_some(self.data.len() as u64);
        Attrs { id, attrs }
    }
}

enum OpenHandle {
    File(String, OpenFlags),
    Dir(Option<Vec<File>>),
}

struct Peer {
    files: HashMap<String, Node>,
    handles: HashMap<String, OpenHandle>,
    posix_rename: bool,
    fsync: bool,
    syncs: Arc<AtomicUsize>,
    fail_write: bool,
    tighten_on_write: Option<&'static str>,
    lstat_status: Option<StatusCode>,
    failed_closes: Option<Arc<AtomicUsize>>,
    reads: Arc<AtomicUsize>,
    read_opens: Arc<AtomicUsize>,
}

impl Peer {
    fn new(posix_rename: bool, fsync: bool) -> Self {
        Self {
            files: HashMap::from([
                ("/project".into(), Node::new(0o040_755)),
                ("/outside".into(), Node::new(0o100_644)),
                ("/project/outside-link".into(), Node::new(0o120_777)),
            ]),
            handles: HashMap::new(),
            posix_rename,
            fsync,
            syncs: Arc::default(),
            fail_write: false,
            tighten_on_write: None,
            lstat_status: None,
            failed_closes: None,
            reads: Arc::default(),
            read_opens: Arc::default(),
        }
    }

    fn original(&mut self) -> &mut Node {
        let node = self
            .files
            .entry("/project/original".into())
            .or_insert_with(|| Node::new(0o100_644));
        node.data = b"original bytes".to_vec();
        node
    }

    fn file_handle(&self, handle: &str, required: OpenFlags) -> Result<&str, StatusReply> {
        match self.handles.get(handle) {
            Some(OpenHandle::File(path, flags)) if flags.contains(required) => Ok(path),
            _ => Err(StatusCode::Failure.into()),
        }
    }

    fn existing(&self, path: &str) -> Result<&Node, StatusReply> {
        self.files
            .get(path)
            .ok_or_else(|| StatusCode::NoSuchFile.into())
    }

    fn referent(path: &str) -> &str {
        match path {
            "/project/outside-link" => "/outside",
            "/project/edit-link" => "/project/original",
            _ => path,
        }
    }

    fn move_node(&mut self, from: &str, to: String) -> Result<(), StatusReply> {
        let node = self.files.remove(from).ok_or(StatusCode::NoSuchFile)?;
        self.files.insert(to, node);
        Ok(())
    }
}

fn ok(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: String::new(),
        language_tag: String::new(),
    }
}

fn take_string(data: &mut &[u8]) -> String {
    let len = u32::from_be_bytes(data[..4].try_into().unwrap()) as usize;
    let text = std::str::from_utf8(&data[4..4 + len]).unwrap().to_owned();
    *data = &data[4 + len..];
    text
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "The in-memory peer uses the async handler signatures and returns statuses with ?"
)]
impl Handler for Peer {
    type Error = StatusReply;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported.into()
    }

    async fn init(&mut self, _: u32, _: HashMap<String, String>) -> Result<Version, Self::Error> {
        let mut version = Version::new();
        if self.posix_rename {
            version.extensions.insert(POSIX_RENAME.into(), "1".into());
        }
        if self.fsync {
            version
                .extensions
                .insert(russh_sftp::extensions::FSYNC.into(), "1".into());
        }
        Ok(version)
    }

    async fn open(
        &mut self,
        id: u32,
        path: String,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        if flags.contains(OpenFlags::READ) {
            self.read_opens.fetch_add(1, Ordering::SeqCst);
        }
        if flags.contains(OpenFlags::CREATE) {
            if self.files.contains_key(&path) {
                return Err(StatusCode::Failure.into());
            }
            self.files.insert(
                path.clone(),
                Node::new(0o100_000 | attrs.permissions.unwrap_or(0o644)),
            );
        }
        self.existing(&path)?;
        assert!(!flags.contains(OpenFlags::TRUNCATE));
        let handle = id.to_string();
        self.handles
            .insert(handle.clone(), OpenHandle::File(path, flags));
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<Status, Self::Error> {
        self.handles.remove(&handle).ok_or(StatusCode::Failure)?;
        if let Some(failed_closes) = &self.failed_closes {
            failed_closes.fetch_add(1, Ordering::Relaxed);
            return Err(StatusCode::Failure.into());
        }
        Ok(ok(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let node = self.existing(self.file_handle(&handle, OpenFlags::READ)?)?;
        let start = usize::try_from(offset).unwrap().min(node.data.len());
        if start == node.data.len() {
            return Err(StatusCode::Eof.into());
        }
        // Short successful replies exercise reading to the requested length or EOF.
        let end = (start + (len as usize).min(3)).min(node.data.len());
        Ok(Data {
            id,
            data: node.data[start..end].to_vec(),
        })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        if self.fail_write {
            return Err(StatusCode::Failure.into());
        }
        let path = self.file_handle(&handle, OpenFlags::WRITE)?.to_owned();
        let node = self.files.get_mut(&path).unwrap();
        assert_eq!(offset, node.data.len() as u64);
        node.data.extend(data);
        if let Some(target) = self.tighten_on_write.take() {
            self.files.get_mut(target).unwrap().attrs.permissions = Some(0o100_600);
        }
        Ok(ok(id))
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<Name, Self::Error> {
        let path = Self::referent(&path);
        self.existing(path)?;
        Ok(Name {
            id,
            files: vec![File::dummy(path)],
        })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        Ok(self.existing(Self::referent(&path))?.stat(id))
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<Attrs, Self::Error> {
        if let Some(status) = self.lstat_status {
            return Err(status.into());
        }
        if path == "/project/denied" {
            return Err(StatusCode::PermissionDenied.into());
        }
        Ok(self.existing(&path)?.stat(id))
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<Attrs, Self::Error> {
        Ok(self
            .existing(self.file_handle(&handle, OpenFlags::empty())?)?
            .stat(id))
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let node = self.files.get_mut(&path).ok_or(StatusCode::NoSuchFile)?;
        node.attrs.permissions = attrs.permissions.map(|mode| 0o100_000 | mode);
        Ok(ok(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let path = self.file_handle(&handle, OpenFlags::WRITE)?.to_owned();
        let mode = attrs.permissions.unwrap();
        assert_eq!(mode & !0o777, 0);
        let node = self.files.get_mut(&path).unwrap();
        node.attrs.permissions = Some(0o100_000 | mode);
        Ok(ok(id))
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<Handle, Self::Error> {
        if path == "/restricted" {
            return Err(StatusCode::PermissionDenied.into());
        }
        if !self.existing(&path)?.attrs.is_dir() {
            return Err(StatusCode::Failure.into());
        }
        let prefix = format!("{path}/");
        let listing = self
            .files
            .iter()
            .filter_map(|(path, node)| {
                let name = path.strip_prefix(&prefix)?;
                if name.contains('/') {
                    return None;
                }
                Some(File {
                    filename: name.into(),
                    longname: format!("-rw-r--r-- 1 editor staff 0 Oct 01 08:15 {name}"),
                    attrs: if matches!(name, "denied" | "missing-type") {
                        FileAttributes::default()
                    } else {
                        node.stat(id).attrs
                    },
                })
            })
            .collect();
        let handle = id.to_string();
        self.handles
            .insert(handle.clone(), OpenHandle::Dir(Some(listing)));
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<Name, Self::Error> {
        match self.handles.get_mut(&handle) {
            Some(OpenHandle::Dir(listing)) => listing
                .take()
                .filter(|files| !files.is_empty())
                .map(|files| Name { id, files })
                .ok_or_else(|| StatusCode::Eof.into()),
            _ => Err(StatusCode::Failure.into()),
        }
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _: FileAttributes,
    ) -> Result<Status, Self::Error> {
        if self.files.contains_key(&path) {
            return Err(StatusCode::Failure.into());
        }
        self.files.insert(path, Node::new(0o040_755));
        Ok(ok(id))
    }

    async fn remove(&mut self, id: u32, path: String) -> Result<Status, Self::Error> {
        // A staged file must be closed before it is removed, including on failure.
        assert!(
            !self
                .handles
                .values()
                .any(|h| matches!(h, OpenHandle::File(name, _) if *name == path))
        );
        self.files.remove(&path).ok_or(StatusCode::NoSuchFile)?;
        Ok(ok(id))
    }

    async fn rename(&mut self, id: u32, from: String, to: String) -> Result<Status, Self::Error> {
        if self.files.contains_key(&to) {
            return Err(StatusCode::Failure.into());
        }
        self.move_node(&from, to)?;
        Ok(ok(id))
    }

    async fn extended(
        &mut self,
        id: u32,
        request: String,
        data: Vec<u8>,
    ) -> Result<Packet, Self::Error> {
        let mut data = data.as_slice();
        match request.as_str() {
            POSIX_RENAME if self.posix_rename => {
                let from = take_string(&mut data);
                let to = take_string(&mut data);
                self.move_node(&from, to)?;
            }
            russh_sftp::extensions::FSYNC if self.fsync => {
                let handle = take_string(&mut data);
                self.file_handle(&handle, OpenFlags::WRITE)?;
                self.syncs.fetch_add(1, Ordering::Relaxed);
            }
            _ => return Err(StatusCode::OpUnsupported.into()),
        }
        assert_eq!(data, b"");
        Ok(Packet::Status(ok(id)))
    }
}
