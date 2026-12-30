// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! SFTP against a real OpenSSH server running `internal-sftp`. sshd runs
//! as the current user, so "remote" paths are on this machine too.

#![cfg(unix)]

#[path = "sftp/demo_m8.rs"]
mod demo_m8;
#[path = "support/download_link.rs"]
mod download_link;
mod support;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};
use support::*;
use tauminus_app::ports::{
    Download, EntryKind, FsError, SftpError, SftpPort, SshConnection, SshConnector, TransferJob,
    TransferProgress, Upload,
};
use tauminus_app::project_files::contract::run_project_fs_contract;
use tauminus_domain::{HostPath, Route};
use tauminus_ssh::{AgentSource, HostKeyStore, RusshConnector};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

const MIB: usize = 1024 * 1024;

struct Setup {
    sshd: Sshd,
    scratch: Scratch,
    connector: RusshConnector,
    target: tauminus_domain::SshTarget,
    connection: Arc<dyn SshConnection>,
    sftp: Arc<dyn SftpPort>,
}

impl Setup {
    /// SFTP on a new connection, as after a reconnect.
    async fn again(&self) -> (Arc<dyn SshConnection>, Arc<dyn SftpPort>) {
        let connection = self
            .connector
            .connection(
                &self.target,
                ScriptedPrompter::new(vec![]),
                Arc::default(),
                false,
            )
            .await
            .expect("logs in again");
        let sftp = connection.open_sftp().await.expect("sftp starts again");
        (connection, sftp)
    }
}

impl Setup {
    /// SFTP through a network that brings only `rate` bytes a second from the
    /// server, and how many those were.
    async fn slowly(
        &self,
        rate: u32,
    ) -> (Arc<dyn SshConnection>, Arc<dyn SftpPort>, Arc<AtomicU64>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let (port, server) = (listener.local_addr().unwrap().port(), self.sshd.port);
        let received = Arc::new(AtomicU64::new(0));
        let count = Arc::clone(&received);
        tokio::spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            let server = tokio::net::TcpStream::connect(("127.0.0.1", server))
                .await
                .unwrap();
            let (mut from_client, mut to_client) = client.into_split();
            let (mut from_server, mut to_server) = server.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut from_client, &mut to_server).await });
            let mut bytes = vec![0; 16 * 1024];
            while let Ok(read @ 1..) = from_server.read(&mut bytes).await {
                let read = u32::try_from(read).unwrap();
                count.fetch_add(read.into(), Ordering::Relaxed);
                tokio::time::sleep(Duration::from_secs(1) * read / rate).await;
                let read = read as usize;
                if to_client.write_all(&bytes[..read]).await.is_err() {
                    break;
                }
            }
        });
        let known = format!("[127.0.0.1]:{port} {}\n", self.sshd.host_public_key());
        std::fs::write(self.scratch.path("known_slow"), known).unwrap();
        let store = HostKeyStore::new(
            vec![self.scratch.path("known_slow")],
            self.scratch.path("tauminus_known_slow"),
        );
        let connector = RusshConnector::new(store, Some(self.scratch.0.clone()), AgentSource::None);
        let target = target(
            endpoint("127.0.0.1", port),
            vec![],
            Route::Direct,
            key_auth(&[self.scratch.path("id")]),
        );
        let connection = connector
            .connection(
                &target,
                ScriptedPrompter::new(vec![]),
                Arc::default(),
                false,
            )
            .await
            .expect("logs in over the slow network");
        let sftp = connection.open_sftp().await.expect("sftp starts");
        (connection, sftp, received)
    }

    /// A path in the scratch directory, as a string for the server.
    fn remote(&self, name: &str) -> String {
        self.scratch.path(name).to_string_lossy().into_owned()
    }
}

async fn setup() -> Option<Setup> {
    setup_with("internal-sftp").await
}

async fn setup_with(subsystem: &str) -> Option<Setup> {
    setup_with_config(vec![format!("Subsystem sftp {subsystem}")]).await
}

async fn setup_with_config(extra: Vec<String>) -> Option<Setup> {
    let binary = sshd_binary()?;
    let scratch = Scratch::new("sftp");
    keygen(&scratch.0, &["-q", "-t", "ed25519", "-N", "", "-f", "id"]);
    let sshd = Sshd::start(
        &binary,
        &[&scratch.path("id.pub")],
        None,
        SshdOptions {
            extra,
            ..SshdOptions::default()
        },
    );
    std::fs::write(
        scratch.path("known_hosts"),
        format!("[127.0.0.1]:{} {}", sshd.port, sshd.host_public_key()),
    )
    .unwrap();
    let store = HostKeyStore::new(
        vec![scratch.path("known_hosts")],
        scratch.path("tauminus_known_hosts"),
    );
    let connector = RusshConnector::new(store, Some(scratch.0.clone()), AgentSource::None);
    let target = target(
        sshd.endpoint(),
        vec![],
        Route::Direct,
        key_auth(&[scratch.path("id")]),
    );
    let connection = connector
        .connection(
            &target,
            ScriptedPrompter::new(vec![]),
            Arc::default(),
            false,
        )
        .await
        .expect("logs in");
    let sftp = connection.open_sftp().await.expect("sftp starts");
    Some(Setup {
        sshd,
        scratch,
        connector,
        target,
        connection,
        sftp,
    })
}

#[tokio::test]
async fn project_fs_contract_against_openssh() {
    let Some(setup) = setup().await else { return };
    let fs = setup.connection.open_project_fs().await.unwrap();
    let root = setup.scratch.path("project");
    let outside = setup.scratch.path("outside");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(&outside, b"outside the project").unwrap();
    std::os::unix::fs::symlink(outside, root.join("outside-link")).unwrap();
    let root = HostPath::parse(fs.family(), root.to_str().unwrap()).unwrap();
    run_project_fs_contract(
        fs,
        root,
        Some("outside-link"),
        tauminus_pty::create_download_stage,
    )
    .await;
}

#[tokio::test]
async fn project_reads_work_with_forced_sftp_but_staging_is_refused() {
    let Some(setup) = setup_with_config(vec![
        "Subsystem sftp internal-sftp".into(),
        "ForceCommand internal-sftp".into(),
    ])
    .await
    else {
        return;
    };
    std::fs::write(setup.scratch.path("original"), b"original").unwrap();
    let fs = setup.connection.open_project_fs().await.unwrap();
    let original = setup.remote("original");
    let stage = setup.remote(".tauminus-save-guard");
    assert!(
        fs.list(&setup.remote(""))
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.name == "original")
    );
    assert_eq!(fs.stat(&original).await.unwrap().known_size, Some(8));
    let reader = fs.open_read(&original).await.unwrap();
    assert_eq!(reader.read_at(0, 8).await.unwrap(), b"original");
    reader.close().await.unwrap();
    assert!(matches!(
        fs.write_staged(&stage, b"new data", None).await,
        Err(FsError::CannotReplace { .. })
    ));
    assert!(matches!(
        fs.copy_to_staged(&original, &stage, None).await,
        Err(FsError::CannotReplace { .. })
    ));
    assert!(!Path::new(&stage).exists());
    assert_eq!(std::fs::read(original).unwrap(), b"original");
    std::fs::create_dir(setup.scratch.path("dir")).unwrap();
    fs.rename_no_replace(&setup.remote("dir"), &setup.remote("renamed"))
        .await
        .unwrap();
    assert!(setup.scratch.path("renamed").is_dir());
}

#[tokio::test]
async fn project_sftp_rename_moves_files_links_and_directories_without_replacing_an_existing_name()
{
    let Some(setup) = setup().await else { return };
    let fs = setup.connection.open_project_fs().await.unwrap();
    std::fs::write(setup.scratch.path("file"), b"file").unwrap();
    std::os::unix::fs::symlink("renamed-file", setup.scratch.path("link")).unwrap();
    std::fs::create_dir(setup.scratch.path("dir")).unwrap();
    std::fs::write(setup.scratch.path("occupied"), b"original").unwrap();

    for name in ["file", "link", "dir"] {
        assert!(matches!(
            fs.rename_no_replace(&setup.remote(name), &setup.remote("occupied"))
                .await,
            Err(FsError::AlreadyExists(_))
        ));
        assert_eq!(
            std::fs::read(setup.scratch.path("occupied")).unwrap(),
            b"original"
        );
        let new = format!("renamed-{name}");
        fs.rename_no_replace(&setup.remote(name), &setup.remote(&new))
            .await
            .unwrap();
        assert!(matches!(
            fs.lstat(&setup.remote(name)).await,
            Err(FsError::NotFound(_))
        ));
    }
    assert_eq!(
        std::fs::read(setup.scratch.path("renamed-file")).unwrap(),
        b"file"
    );
    assert_eq!(
        std::fs::read_link(setup.scratch.path("renamed-link")).unwrap(),
        Path::new("renamed-file")
    );
    assert!(setup.scratch.path("renamed-dir").is_dir());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn openssh_default_acl_refuses_group_or_other_access_and_keeps_private_save_available() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use tauminus_app::project_files::contract::project_files_for_test;
    use tauminus_app::project_files::{ProjectFilesError, ProjectScope, WriteOptions};
    use tauminus_domain::HostRef;

    let Some(setup) = setup().await else { return };
    let root = setup.scratch.path("project");
    std::fs::create_dir(&root).unwrap();
    let target = root.join("target");
    let other = root.join("other");
    let private = root.join("private");
    for (path, bytes, mode) in [
        (&target, b"group".as_slice(), 0o640),
        (&other, b"other".as_slice(), 0o604),
        (&private, b"private".as_slice(), 0o600),
    ] {
        std::fs::write(path, bytes).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    symlink("private", root.join("link")).unwrap();
    if !set_linux_default_acl(&root).await {
        return;
    }

    let fs = setup.connection.open_project_fs().await.unwrap();
    let scope = ProjectScope {
        host: HostRef::Local,
        root: HostPath::parse(fs.family(), root.to_str().unwrap()).unwrap(),
    };
    let files = project_files_for_test(fs.clone(), tauminus_pty::create_download_stage);
    assert!(
        fs.list(root.to_str().unwrap())
            .await
            .unwrap()
            .iter()
            .any(|entry| entry.name == "target")
    );
    assert_eq!(
        fs.stat(target.to_str().unwrap()).await.unwrap().known_size,
        Some(5)
    );
    let reader = fs.open_read(target.to_str().unwrap()).await.unwrap();
    assert_eq!(reader.read_at(0, 5).await.unwrap(), b"group");
    reader.close().await.unwrap();

    for (name, bytes, mode) in [("target", b"group", 0o640), ("other", b"other", 0o604)] {
        let save = files
            .write(&scope, name, "new", WriteOptions::default())
            .await;
        assert!(
            matches!(
                save,
                Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
            ),
            "{save:?}"
        );
        let copy = files.copy(&scope, "private", name, true).await;
        assert!(
            matches!(
                copy,
                Err(ProjectFilesError::Fs(FsError::CannotReplace { .. }))
            ),
            "{copy:?}"
        );
        let path = root.join(name);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            mode
        );
    }
    files
        .write(&scope, "private", "private new", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(&private).unwrap(), b"private new");
    assert_eq!(
        std::fs::metadata(&private).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(std::fs::read_dir(root).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".tauminus-save-")
    }));
}

#[cfg(target_os = "linux")]
async fn set_linux_default_acl(root: &Path) -> bool {
    let result = tokio::process::Command::new("python3")
        .args([
            "-c",
            r#"
import errno, os, struct, sys
acl = struct.pack("<I", 2) + b"".join(struct.pack("<HHI", *entry) for entry in
    [(1, 7, 0xffffffff), (2, 4, 65534), (4, 0, 0xffffffff),
     (16, 4, 0xffffffff), (32, 0, 0xffffffff)])
try:
    os.setxattr(sys.argv[1], "system.posix_acl_default", acl)
except OSError as e:
    if e.errno in (errno.EOPNOTSUPP, errno.ENOSYS):
        sys.exit(77)
    raise
"#,
        ])
        .arg(root)
        .output()
        .await
        .unwrap();
    if result.status.code() == Some(77) {
        return false;
    }
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    true
}

#[cfg(target_os = "macos")]
mod macos_project_acl {
    use super::*;
    use tauminus_app::project_files::contract::project_files_for_test;
    use tauminus_app::project_files::{ProjectFilesError, ProjectScope, ReadOutcome, WriteOptions};
    use tauminus_domain::HostRef;

    #[tokio::test]
    async fn inheritable_read_acl_refuses_project_save_and_copy_but_allows_reads() {
        exercise_acl("everyone allow read,file_inherit,directory_inherit", true).await;
    }

    #[tokio::test]
    async fn non_inheritable_acl_allows_project_save_and_copy() {
        exercise_acl("everyone deny delete", false).await;
    }

    async fn exercise_acl(acl: &str, inherits: bool) {
        let Some(setup) = setup().await else { return };
        let root = setup.scratch.path("project");
        std::fs::create_dir(&root).unwrap();
        let target = root.join("original");
        std::fs::write(&target, b"original").unwrap();
        std::fs::write(root.join("source"), b"copied").unwrap();
        set_acl(&root, &["+a", acl]).await;

        let fs = setup.connection.open_project_fs().await.unwrap();
        let scope = ProjectScope {
            host: HostRef::Local,
            root: HostPath::parse(fs.family(), root.to_str().unwrap()).unwrap(),
        };
        let files = project_files_for_test(fs, tauminus_pty::create_download_stage);
        let read = files.read(&scope, "original", None).await.unwrap();
        let save = files
            .write(&scope, "original", "saved", WriteOptions::default())
            .await;
        let after_save = std::fs::read(&target).unwrap();
        let copy = files.copy(&scope, "source", "original", true).await;
        let after_copy = std::fs::read(&target).unwrap();
        set_acl(&root, &["-N"]).await;

        assert!(matches!(read, ReadOutcome::Text { bytes, .. } if bytes == b"original"));
        if inherits {
            assert_parent_acl_refusal(&save);
            assert_parent_acl_refusal(&copy);
            assert_eq!(after_save, b"original");
            assert_eq!(after_copy, b"original");
        } else {
            save.unwrap();
            copy.unwrap();
            assert_eq!(after_save, b"saved");
            assert_eq!(after_copy, b"copied");
        }
        assert!(std::fs::read_dir(root).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".tauminus-save-")
        }));
    }

    async fn set_acl(path: &Path, args: &[&str]) {
        let output = tokio::process::Command::new("/bin/chmod")
            .args(args)
            .arg(path)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn assert_parent_acl_refusal<T: std::fmt::Debug>(result: &Result<T, ProjectFilesError>) {
        assert!(
            matches!(
                result,
                Err(ProjectFilesError::Fs(FsError::CannotReplace { reason, .. }))
                    if reason.contains("has an inheritable access control list")
            ),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn project_listing_preserves_the_valid_replacement_character_filename() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use tauminus_app::WriteOptions;
    use tauminus_app::project_files::contract::project_files_for_test;

    let Some(setup) = setup().await else { return };
    let fs = setup.connection.open_project_fs().await.unwrap();
    let root = setup.scratch.path("project");
    std::fs::create_dir(&root).unwrap();
    let invalid = root.join(OsStr::from_bytes(b"note-\xff.txt"));
    let valid = root.join("note-\u{FFFD}.txt");
    let made = made_non_utf8(std::fs::write(&invalid, b"invalid-utf8"));
    std::fs::write(&valid, b"valid-replacement").unwrap();
    let root = HostPath::parse(fs.family(), root.to_str().unwrap()).unwrap();
    let files = project_files_for_test(Arc::clone(&fs), tauminus_pty::create_download_stage);
    let scope = tauminus_app::ProjectScope {
        host: tauminus_domain::HostRef::Local,
        root,
    };
    let listing = files.list(&scope, "").await.unwrap();
    assert_eq!(listing.entries.len(), 1);
    let name = &listing.entries[0].raw_name;
    assert_eq!(name, "note-\u{FFFD}.txt");
    files
        .write(&scope, name, "updated", WriteOptions::default())
        .await
        .unwrap();
    assert_eq!(std::fs::read(valid).unwrap(), b"updated");
    if !made {
        return;
    }
    assert_eq!(std::fs::read(&invalid).unwrap(), b"invalid-utf8");

    let link = setup.scratch.path("project/invalid-link");
    std::os::unix::fs::symlink(invalid, &link).unwrap();
    let link = link.to_str().unwrap();
    assert!(matches!(
        fs.canonicalize(link).await,
        Err(FsError::Io(message)) if message == "remote path is not valid UTF-8"
    ));
    assert!(matches!(
        setup.sftp.canonicalize(link).await,
        Err(SftpError::Server(message)) if message == "remote path is not valid UTF-8"
    ));
}

/// Writes `size` bytes no two MiB of which are alike, so a block copied to
/// the wrong place changes the checksum.
async fn write_pattern(path: &Path, size: usize) {
    let mut file = tokio::io::BufWriter::new(tokio::fs::File::create(path).await.unwrap());
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut block = vec![0_u8; MIB];
    let mut left = size;
    while left > 0 {
        for chunk in block.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            chunk.copy_from_slice(&state.to_le_bytes());
        }
        let n = left.min(MIB);
        file.write_all(&block[..n]).await.unwrap();
        left -= n;
    }
    file.flush().await.unwrap();
}

async fn sha256(path: &Path) -> Vec<u8> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut file = std::fs::File::open(path).unwrap();
        let mut hasher = Sha256::new();
        let mut buffer = vec![0_u8; MIB];
        loop {
            let read = file.read(&mut buffer).unwrap();
            if read == 0 {
                break hasher.finalize().to_vec();
            }
            hasher.update(&buffer[..read]);
        }
    })
    .await
    .unwrap()
}

fn progress() -> (
    watch::Sender<TransferProgress>,
    watch::Receiver<TransferProgress>,
) {
    watch::channel(TransferProgress::default())
}

fn never() -> watch::Receiver<()> {
    let (stop, receiver) = watch::channel(());
    std::mem::forget(stop);
    receiver
}

fn download(setup: &Setup, remote: &str, local: &str) -> Download {
    Download {
        recovery: None,
        remote: setup.remote(remote),
        local: setup.scratch.path(local).into(),
        host: "test".into(),
        overwrite: true,
        resume: true,
        max: None,
        owner: 0,
    }
}

fn upload(setup: &Setup, local: &str, remote: &str) -> Upload {
    Upload {
        local: setup.scratch.path(local).into(),
        remote: setup.remote(remote),
        host: "test".into(),
        destination_login: None,
        overwrite: true,
        state: setup.scratch.path("state"),
        resume: true,
        owner: 0,
    }
}

#[tokio::test]
async fn renaming_the_selected_upload_file_stops_publication() {
    let Some(setup) = setup().await else { return };
    for resume in [false, true] {
        let mut job = upload(&setup, "notes.txt", "published.txt");
        job.overwrite = false;
        job.resume = resume;
        job.owner = 7;
        std::fs::write(&job.local, b"meeting notes").unwrap();
        let moved = setup.scratch.path("filed.txt");
        let (report, mut updates) = progress();
        let (result, ()) = tokio::join!(setup.sftp.upload(&job, report, never()), async {
            drop(
                updates
                    .wait_for(|progress| progress.total > 0)
                    .await
                    .unwrap(),
            );
            std::fs::rename(&job.local, &moved).unwrap();
            std::fs::write(&job.local, b"revised notes").unwrap();
        });
        assert!(matches!(result, Err(SftpError::Changed)), "{result:?}");
        assert_eq!(std::fs::read(&moved).unwrap(), b"meeting notes");
        assert!(!Path::new(&job.remote).exists());
        assert_eq!(std::fs::read_dir(&job.state).unwrap().count(), 0);
        assert!(
            std::fs::read_dir(&setup.scratch.0)
                .unwrap()
                .map(Result::unwrap)
                .all(|entry| !entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("published.txt.tauminus-part-"))
        );

        let (report, updates) = progress();
        let copied = setup.sftp.upload(&job, report, never()).await.unwrap();
        assert_eq!(updates.borrow().resumed_from, 0);
        assert_eq!(copied, 13);
        assert_eq!(std::fs::read(&job.remote).unwrap(), b"revised notes");
        std::fs::remove_file(&job.remote).unwrap();
        std::fs::remove_file(&moved).unwrap();
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one interrupted upload, its cleanup and the receipt it leaves"
)]
async fn unavailable_upload_cleanup_retains_only_a_deletion_receipt() {
    let Some(setup) = setup_with("internal-sftp -P remove").await else {
        return;
    };
    let mut job = upload(&setup, "note.txt", "published.txt");
    job.overwrite = false;
    job.owner = 11;
    std::fs::write(&job.local, b"original note").unwrap();
    let (report, mut updates) = progress();
    let (result, ()) = tokio::join!(setup.sftp.upload(&job, report, never()), async {
        drop(
            updates
                .wait_for(|progress| progress.total > 0)
                .await
                .unwrap(),
        );
        std::fs::rename(&job.local, setup.scratch.path("filed.txt")).unwrap();
        std::fs::write(&job.local, b"revised note!").unwrap();
    });
    assert!(
        matches!(result, Err(SftpError::UploadSourceChangedWithStage(_))),
        "{result:?}"
    );
    let receipts: Vec<_> = std::fs::read_dir(&job.state)
        .unwrap()
        .map(Result::unwrap)
        .map(|entry| entry.file_name())
        .collect();
    assert!(
        receipts
            .iter()
            .any(|name| name.to_string_lossy().ends_with(".discards"))
    );
    assert!(
        !receipts
            .iter()
            .any(|name| name.to_string_lossy().ends_with(".part"))
    );
    assert_eq!(
        setup
            .sftp
            .resume_plan(&TransferJob::Upload(job.clone()))
            .await
            .unwrap(),
        tauminus_domain::Start::Fresh
    );
    assert!(!Path::new(&job.remote).exists());

    // The resume preview also requires a regular file at the selected name.
    std::fs::remove_file(&job.local).unwrap();
    std::fs::create_dir(&job.local).unwrap();
    assert!(matches!(
        setup
            .sftp
            .resume_plan(&TransferJob::Upload(job.clone()))
            .await,
        Err(SftpError::Local(_))
    ));
    std::fs::remove_dir(&job.local).unwrap();
    std::fs::write(&job.local, b"revised note!").unwrap();

    // This same server permits create and rename while it still refuses remove.
    // Pause the fresh retry after acknowledged writes and resume its new stage.
    let size = 16 * MIB;
    write_pattern(&job.local, size).await;
    let expected = sha256(&job.local).await;
    let retired = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut retry = tauminus_app::ports::UploadAttempt {
        retire_previous: Arc::clone(&retired),
        ..Default::default()
    };
    interrupted(MIB as u64, |report, cancel| {
        setup.sftp.upload_attempt(&job, report, cancel, &mut retry)
    })
    .await;
    drop(retry);
    assert!(!retired.load(Ordering::Acquire));
    assert!(!Path::new(&job.remote).exists());
    let tauminus_domain::Start::Resume { offset } = setup
        .sftp
        .resume_plan(&TransferJob::Upload(job.clone()))
        .await
        .unwrap()
    else {
        panic!("the fresh stage retains its acknowledged prefix");
    };
    assert!(offset >= MIB as u64 && offset < size as u64);
    let mut resumed = tauminus_app::ports::UploadAttempt {
        retire_previous: retired,
        ..Default::default()
    };
    let (report, updates) = progress();
    let copied = setup
        .sftp
        .upload_attempt(&job, report, never(), &mut resumed)
        .await
        .unwrap();
    drop(resumed);
    assert_eq!(updates.borrow().resumed_from, offset);
    assert_eq!(copied + offset, size as u64);
    assert_eq!(sha256(Path::new(&job.remote)).await, expected);
    let directory = std::fs::read_dir(&job.state)
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert!(
        directory
            .file_name()
            .to_string_lossy()
            .ends_with(".discards")
    );
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    // Once deletion is available, the earlier receipt still names its stage.
    let restored = self::setup().await.unwrap();
    restored
        .sftp
        .discard(&TransferJob::Upload(job.clone()))
        .await
        .unwrap();
    assert_eq!(sha256(Path::new(&job.remote)).await, expected);
    assert_eq!(std::fs::read_dir(&job.state).unwrap().count(), 0);
    assert!(
        !std::fs::read_dir(&setup.scratch.0)
            .unwrap()
            .map(Result::unwrap)
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("published.txt.tauminus-part-"))
    );
}

#[tokio::test]
async fn a_new_interactive_upload_preserves_a_file_created_while_it_runs() {
    let Some(setup) = setup().await else { return };
    let mut job = upload(&setup, "incoming", "notes (1).txt");
    job.overwrite = false;
    job.destination_login = Some("test-login".into());
    std::fs::write(&job.local, b"first transfer").unwrap();
    let (report, mut updates) = progress();
    let (result, ()) = tokio::join!(
        setup.sftp.upload_interactive(&job, report, never(), None),
        async {
            updates.changed().await.unwrap();
            assert!(updates.borrow().total > 0);
            std::fs::write(&job.remote, b"second transfer").unwrap();
        },
    );
    assert!(matches!(result, Err(SftpError::Exists(_))));
    assert_eq!(std::fs::read(&job.remote).unwrap(), b"second transfer");
}

#[tokio::test]
async fn interactive_upload_publishes_only_over_the_approved_remote_version() {
    let Some(setup) = setup().await else { return };
    let mut job = upload(&setup, "incoming", "target");
    job.destination_login = Some("test-login".into());
    std::fs::write(&job.local, b"incoming content").unwrap();
    std::fs::write(&job.remote, b"original").unwrap();
    let approval = tauminus_app::FileVersion::remote(setup.sftp.as_ref(), &job.remote)
        .await
        .unwrap()
        .expect("the original destination can be fingerprinted over SFTP");
    let (report, mut updates) = progress();
    let (result, ()) = tokio::join!(
        setup
            .sftp
            .upload_interactive(&job, report, never(), Some(approval)),
        async {
            updates.changed().await.unwrap();
            assert!(updates.borrow().total > 0);
            let time = std::fs::metadata(&job.remote).unwrap().modified().unwrap();
            std::fs::write(&job.remote, b"modified").unwrap();
            std::fs::File::open(&job.remote)
                .unwrap()
                .set_modified(time)
                .unwrap();
        },
    );
    assert!(matches!(result, Err(SftpError::Exists(_))));
    assert_eq!(std::fs::read(&job.remote).unwrap(), b"modified");
    let changed = tauminus_app::FileVersion::remote(setup.sftp.as_ref(), &job.remote)
        .await
        .unwrap()
        .expect("the newer destination was restored");
    assert_eq!(changed.size, approval.size);
    assert_eq!(changed.modified, approval.modified);
    assert_eq!(changed.mode, approval.mode);
    assert_ne!(changed.digest, approval.digest);
    setup
        .sftp
        .upload_interactive(&job, progress().0, never(), Some(changed))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&job.remote).unwrap(), b"incoming content");
    // All transfer, swap and request receipts are gone; only ownership
    // directories may remain.
    for entry in std::fs::read_dir(&job.state).unwrap() {
        let path = entry.unwrap().path();
        assert!(
            path.is_dir(),
            "unexpected pending receipt: {}",
            path.display()
        );
        assert_eq!(path.file_name().unwrap(), "sftp-move-requests");
        for folder in std::fs::read_dir(path).unwrap() {
            assert_eq!(
                std::fs::read_dir(folder.unwrap().path())
                    .unwrap()
                    .map(Result::unwrap)
                    .filter(|entry| entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".tauminus-move-v2-"))
                    .count(),
                0
            );
        }
    }
}

/// While Replace looks at the original, nobody finds a file at its path. That
/// must not last as long as a download of it.
#[tokio::test]
async fn replace_over_a_slow_network_does_not_read_the_original_back() {
    let Some(setup) = setup().await else { return };
    let (_connection, slow, received) = setup.slowly(1024 * 1024).await;
    let mut job = upload(&setup, "incoming", "target");
    job.destination_login = Some("test-login".into());
    std::fs::write(&job.local, b"incoming content").unwrap();
    let original = vec![b'o'; 4 * MIB];
    std::fs::write(&job.remote, &original).unwrap();
    let approval = tauminus_app::FileVersion::remote(setup.sftp.as_ref(), &job.remote)
        .await
        .unwrap()
        .unwrap();
    let replace = || async {
        let before = received.load(Ordering::Relaxed);
        let result = slow
            .upload_interactive(&job, progress().0, never(), Some(approval))
            .await;
        let read = received.load(Ordering::Relaxed) - before;
        assert!(read < original.len() as u64 / 16, "{read} bytes came back");
        result
    };

    // Only its contents tell that it changed. It is put back.
    let time = std::fs::metadata(&job.remote).unwrap().modified().unwrap();
    let mut changed = original.clone();
    changed[3 * MIB] = b'c';
    let write = |contents: &[u8]| {
        std::fs::write(&job.remote, contents).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&job.remote)
            .unwrap()
            .set_modified(time)
            .unwrap();
    };
    write(&changed);
    assert!(matches!(replace().await, Err(SftpError::Exists(_))));
    assert_eq!(std::fs::read(&job.remote).unwrap(), changed);

    write(&original);
    replace().await.unwrap();
    assert_eq!(std::fs::read(&job.remote).unwrap(), b"incoming content");
    let kept = left_in(&setup.scratch.0, "tauminus-old");
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(std::fs::read(&kept[0]).unwrap(), original);
    let part = left_in(&setup.scratch.0, "tauminus-part");
    assert_eq!(part, Vec::<std::path::PathBuf>::new());
}

fn left_in(folder: &Path, name: &str) -> Vec<std::path::PathBuf> {
    let all = std::fs::read_dir(folder).unwrap();
    all.map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains(name))
        .collect()
}

/// The processes that compute a digest of a file in `folder` for Replace.
fn readers(folder: &Path) -> Vec<String> {
    let hex = |text: &str| {
        text.bytes()
            .fold(String::new(), |all, byte| all + &format!("{byte:02x}"))
    };
    // As an argument: the helper itself, which is there too, names it as well.
    let actions = ["digest-file", "fingerprint-file"].map(|action| format!(" {} ", hex(action)));
    let folder = hex(folder.to_str().unwrap());
    let all = tool("ps", &["-axww", "-o", "pid=,command="]);
    all.lines()
        .filter(|line| actions.iter().any(|action| line.contains(action)) && line.contains(&folder))
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect()
}

fn tool(name: &str, args: &[&str]) -> String {
    #[expect(clippy::disallowed_methods, reason = "a short command of a test")]
    let out = std::process::Command::new(name)
        .args(args)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Stopped processes, which are ended with the test.
struct Hung(Vec<String>);

impl Hung {
    fn signal(&self, name: &str) {
        let pids = self.0.iter().map(String::as_str);
        tool("kill", &[name].into_iter().chain(pids).collect::<Vec<_>>());
    }
}

impl Drop for Hung {
    fn drop(&mut self) {
        self.signal("-KILL");
    }
}

/// A stalled comparison leaves the original openable at its public name and
/// gives up without capturing it or changing its bytes.
#[tokio::test]
async fn replace_keeps_the_original_named_when_the_host_stops_reading_it() {
    use std::os::unix::fs::MetadataExt as _;
    let Some(setup) = setup().await else { return };
    let mut job = upload(&setup, "incoming", "target");
    job.destination_login = Some("test-login".into());
    std::fs::write(&job.local, b"incoming content").unwrap();
    // It needs no room, and far longer to read than to find who does.
    let original = std::fs::File::create(&job.remote).unwrap();
    original.set_len(64 << 30).unwrap();
    let before = original.metadata().unwrap();
    let attrs = setup.sftp.snapshot_metadata(&job.remote).await.unwrap();
    let approval = tauminus_app::FileVersion::of_remote(&attrs.unwrap(), [0; 32]).unwrap();

    let stop_it = tokio::time::timeout(Duration::from_secs(60), async {
        let hung = loop {
            let hung = Hung(readers(&setup.scratch.0));
            if !hung.0.is_empty() {
                break hung;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        hung.signal("-STOP");
        let named = std::fs::File::open(&job.remote)
            .expect("the original keeps its public name throughout the comparison");
        let named = named.metadata().unwrap();
        assert_eq!((named.ino(), named.len()), (before.ino(), before.len()));
        (hung, std::time::Instant::now())
    });
    let replace = setup
        .sftp
        .upload_interactive(&job, progress().0, never(), Some(approval));
    let replace = tokio::time::timeout(Duration::from_secs(120), replace);
    let (result, stopped) = tokio::join!(replace, stop_it);
    let (_hung, since) = stopped.expect("the host reads the original");
    let waited = since.elapsed();
    let result = result.expect("a Replace that gives up");

    let Err(SftpError::Server(reason)) = result else {
        panic!("{result:?}");
    };
    assert!(
        reason.contains("could not read the existing file"),
        "{reason}"
    );
    // It counts from the last sign of the helper, which is before it hung.
    assert!((15..60).contains(&waited.as_secs()), "after {waited:?}");
    let after = std::fs::metadata(&job.remote).unwrap();
    assert_eq!((after.ino(), after.len()), (before.ino(), before.len()));
    let mut left = std::fs::read_dir(&setup.scratch.0).unwrap();
    let aside = left.find(|entry| {
        let name = entry.as_ref().unwrap().file_name();
        name.to_string_lossy().contains("tauminus-old")
    });
    assert!(aside.is_none(), "{aside:?}");
}

#[tokio::test]
async fn a_folder_opens_for_listing_only_when_the_account_may_read_it() {
    use std::os::unix::fs::PermissionsExt;
    let Some(setup) = setup().await else { return };
    let open = setup.remote("open");
    let shut = setup.remote("shut");
    std::fs::create_dir(&open).unwrap();
    std::fs::create_dir(&shut).unwrap();
    for i in 0..3 {
        std::fs::create_dir(format!("{open}/d{i}")).unwrap();
    }
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o300)).unwrap();
    setup.sftp.open_dir(&open).await.unwrap();
    // A root account reads it anyway.
    if std::fs::read_dir(&shut).is_err() {
        assert!(setup.sftp.open_dir(&shut).await.is_err());
    }
    assert!(setup.sftp.open_dir(&setup.remote("nothing")).await.is_err());
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[tokio::test]
async fn a_folder_the_server_opens_but_will_not_read_is_not_listable() {
    // A server that allows OPENDIR and bans READDIR.
    let Some(setup) = setup_with("internal-sftp -P readdir").await else {
        return;
    };
    let open = setup.remote("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::create_dir(format!("{open}/d")).unwrap();
    assert!(setup.sftp.open_dir(&open).await.is_err());
    // A missing folder is refused at the open, as before.
    assert!(setup.sftp.open_dir(&setup.remote("nothing")).await.is_err());
}

#[tokio::test]
async fn files_are_listed_made_moved_and_changed() {
    let Some(setup) = setup().await else { return };
    let dir = setup.remote("tree");
    setup.sftp.mkdir(&dir).await.unwrap();
    std::fs::write(setup.scratch.path("tree/a.txt"), b"hello").unwrap();
    std::os::unix::fs::symlink("a.txt", setup.scratch.path("tree/link")).unwrap();
    let mut entries = setup.sftp.list(&dir).await.unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let summary: Vec<_> = entries.iter().map(|e| (e.name.as_str(), e.kind)).collect();
    assert_eq!(
        summary,
        [("a.txt", EntryKind::File), ("link", EntryKind::Link)]
    );
    assert_eq!(entries[0].size, 5);

    let a = format!("{dir}/a.txt");
    let b = format!("{dir}/b.txt");
    setup.sftp.chmod(&a, 0o640).await.unwrap();
    assert_eq!(setup.sftp.stat(&a).await.unwrap().mode, Some(0o640));
    // A rename never replaces what is there.
    std::fs::write(setup.scratch.path("tree/b.txt"), b"old").unwrap();
    assert!(setup.sftp.rename(&a, &b).await.is_err());
    assert_eq!(
        std::fs::read(setup.scratch.path("tree/b.txt")).unwrap(),
        b"old"
    );
    std::fs::remove_file(setup.scratch.path("tree/b.txt")).unwrap();
    setup.sftp.rename(&a, &b).await.unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("tree/b.txt")).unwrap(),
        b"hello"
    );
    setup.sftp.remove_file(&b).await.unwrap();
    setup
        .sftp
        .remove_file(&format!("{dir}/link"))
        .await
        .unwrap();
    setup.sftp.remove_dir(&dir).await.unwrap();
    assert!(setup.sftp.stat(&dir).await.is_err());
    let home = setup.sftp.canonicalize(".").await.unwrap();
    assert!(home.starts_with('/'), "{home}");
    let missing = setup.sftp.list(&setup.remote("nothing")).await;
    assert!(matches!(missing, Err(SftpError::Server(_))), "{missing:?}");
}

/// A release-build CI step runs this; in a debug build it takes minutes.
#[tokio::test]
#[ignore = "1 GiB; CI runs it in release with --ignored"]
async fn a_gibibyte_goes_up_and_comes_back_unchanged() {
    let Some(setup) = setup().await else { return };
    let size = 1024 * MIB;
    write_pattern(&setup.scratch.path("source"), size).await;
    let (tx, rx) = progress();
    let sent = setup
        .sftp
        .upload(&upload(&setup, "source", "uploaded"), tx, never())
        .await
        .unwrap();
    assert_eq!(sent, size as u64);
    assert_eq!(rx.borrow().done, size as u64);
    let (tx, _) = progress();
    let got = setup
        .sftp
        .download(&download(&setup, "uploaded", "downloaded"), tx, never())
        .await
        .unwrap();
    assert_eq!(got, size as u64);
    let expected = sha256(&setup.scratch.path("source")).await;
    assert_eq!(sha256(&setup.scratch.path("uploaded")).await, expected);
    assert_eq!(sha256(&setup.scratch.path("downloaded")).await, expected);
    // Nothing is left behind.
    assert!(!setup.scratch.path("downloaded.tauminus-part").exists());
    assert!(!setup.scratch.path("uploaded.tauminus-part").exists());
}

/// Starts a transfer and cancels it once `at_least` bytes are in place.
/// A download counts what it handed over to be written, so its part file may
/// be a little shorter. An upload counts what the server confirmed.
async fn interrupted<F, Fut>(at_least: u64, run: F)
where
    F: FnOnce(watch::Sender<TransferProgress>, watch::Receiver<()>) -> Fut,
    Fut: Future<Output = Result<u64, SftpError>>,
{
    let (tx, mut rx) = progress();
    let (stop, cancel) = watch::channel(());
    let watcher = tokio::spawn(async move {
        let _ = rx.wait_for(|p| p.done >= at_least).await;
        stop.send_replace(());
        // Keep the sender until the transfer saw it.
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let result = run(tx, cancel).await;
    assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
    watcher.abort();
}

/// What a cut download to `local` has on the disk. Its last write may still
/// come, so the next run resumes there or a little later.
fn part_len(setup: &Setup) -> u64 {
    let part = setup.scratch.path("local.tauminus-part");
    let len = std::fs::metadata(part).unwrap().len();
    assert!(len > 0, "nothing arrived");
    len
}

#[tokio::test]
async fn an_interrupted_download_resumes_where_it_stopped() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("remote"), size).await;
    let job = download(&setup, "remote", "local");
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    let unfinished = std::fs::metadata(setup.scratch.path("local.tauminus-part")).unwrap();
    assert_eq!(unfinished.permissions().mode() & 0o7177, 0);
    assert!(!setup.scratch.path("local").exists());
    let kept = unfinished.len();
    assert!(kept > 0, "nothing arrived");
    let (tx, rx) = progress();
    let moved = setup.sftp.download(&job, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= kept, "resumed from {resumed} of {kept}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
}

#[tokio::test]
async fn an_interrupted_upload_resumes_where_it_stopped() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("local"), size).await;
    let job = upload(&setup, "local", "remote");
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    assert!(
        !setup.scratch.path("remote").exists(),
        "not in place until whole"
    );
    let part = std::fs::read_dir(&setup.scratch.0)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("remote.tauminus-part-")
        })
        .expect("the resumable upload retains its private part");
    assert_eq!(part.metadata().unwrap().permissions().mode() & 0o7177, 0);
    let (tx, rx) = progress();
    let moved = setup.sftp.upload(&job, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed > 0, "resumed from {resumed}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("remote")).await,
        sha256(&setup.scratch.path("local")).await
    );
}

#[tokio::test]
async fn the_plan_of_an_interrupted_download_says_resume_and_a_discard_removes_the_part() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let job = download(&setup, "remote", "local");
    let planned = TransferJob::Download(job.clone());
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    let kept = part_len(&setup);
    let plan = setup.sftp.resume_plan(&planned).await.unwrap();
    assert!(
        matches!(plan, tauminus_domain::Start::Resume { offset } if offset >= kept),
        "{plan:?}"
    );
    let mut again = job.clone();
    again.resume = false;
    assert_eq!(
        setup
            .sftp
            .resume_plan(&TransferJob::Download(again))
            .await
            .unwrap(),
        tauminus_domain::Start::Fresh
    );
    // A finished file at the destination stays when the part goes.
    tokio::fs::write(setup.scratch.path("local"), b"finished")
        .await
        .unwrap();
    setup.sftp.discard(&planned).await.unwrap();
    assert!(!setup.scratch.path("local.tauminus-part").exists());
    assert!(!setup.scratch.path("local.tauminus-part.info").exists());
    assert_eq!(
        tokio::fs::read(setup.scratch.path("local")).await.unwrap(),
        b"finished"
    );
    setup.sftp.discard(&planned).await.unwrap();
}

#[tokio::test]
async fn the_plan_of_an_interrupted_upload_says_resume_and_a_discard_removes_the_part() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("local"), 32 * MIB).await;
    let job = upload(&setup, "local", "remote");
    let planned = TransferJob::Upload(job.clone());
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    let plan = setup.sftp.resume_plan(&planned).await.unwrap();
    assert!(
        matches!(plan, tauminus_domain::Start::Resume { offset } if offset > 0),
        "{plan:?}"
    );
    let parts = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    };
    assert_eq!(parts(&setup.scratch.0), 1);
    setup.sftp.discard(&planned).await.unwrap();
    assert_eq!(parts(&setup.scratch.0), 0, "the part on the server is gone");
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    assert!(!setup.scratch.path("remote").exists());
    setup.sftp.discard(&planned).await.unwrap();
}

#[tokio::test]
async fn an_upload_record_that_names_another_file_is_not_trusted() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("local"), 32 * MIB).await;
    let job = upload(&setup, "local", "remote");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    // The record of the part file now names a file that is no part file:
    // a record written by hand, or one damaged on disk.
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    let part_record = std::fs::read_dir(setup.scratch.path("state"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().ends_with(".upload.part"))
        .expect("the interrupted upload left a part record");
    let text = std::fs::read_to_string(&part_record).unwrap();
    let rest: Vec<&str> = text.lines().skip(1).collect();
    let victim = data_encoding::HEXLOWER.encode(setup.remote("victim").as_bytes());
    std::fs::write(&part_record, format!("{victim}\n{}\n", rest.join("\n"))).unwrap();

    let planned = TransferJob::Upload(job.clone());
    assert_eq!(
        setup.sftp.resume_plan(&planned).await.unwrap(),
        tauminus_domain::Start::Fresh
    );
    setup
        .sftp
        .upload(&job, progress().0, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me",
        "the file the record named is neither written nor removed"
    );
    assert_eq!(
        sha256(&setup.scratch.path("remote")).await,
        sha256(&setup.scratch.path("local")).await
    );
}

#[tokio::test]
async fn a_discard_leaves_the_part_file_of_another_source_alone() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("older"), 32 * MIB).await;
    write_pattern(&setup.scratch.path("newer"), 32 * MIB).await;
    // Two files with one name in two places, both downloaded to "local".
    let newer = download(&setup, "newer", "local");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&newer, tx, cancel)
    })
    .await;
    let older = TransferJob::Download(download(&setup, "older", "local"));
    setup.sftp.discard(&older).await.unwrap();
    assert!(setup.scratch.path("local.tauminus-part").exists());
    assert!(setup.scratch.path("local.tauminus-part.info").exists());
    setup
        .sftp
        .discard(&TransferJob::Download(newer))
        .await
        .unwrap();
    assert!(!setup.scratch.path("local.tauminus-part").exists());
}

#[tokio::test]
async fn an_upload_discard_leaves_the_part_file_of_another_local_file_alone() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("one"), 32 * MIB).await;
    write_pattern(&setup.scratch.path("two"), 32 * MIB).await;
    let job = upload(&setup, "one", "remote");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&job, tx, cancel)
    })
    .await;
    let other = TransferJob::Upload(upload(&setup, "two", "remote"));
    setup.sftp.discard(&other).await.unwrap();
    let parts = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    };
    assert_eq!(parts(&setup.scratch.0), 1, "the other file's part stays");
    setup.sftp.discard(&TransferJob::Upload(job)).await.unwrap();
    assert_eq!(parts(&setup.scratch.0), 0);
}

#[tokio::test]
async fn a_discard_by_an_older_owner_leaves_the_part_file_a_newer_run_resumed() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("remote"), size).await;
    // The same source to the same file, twice. Both are cut short.
    let mut first = download(&setup, "remote", "local");
    first.owner = 1;
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&first, tx, cancel)
    })
    .await;
    let mut second = first.clone();
    second.owner = 2;
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&second, tx, cancel)
    })
    .await;
    let kept = part_len(&setup);
    // The first job's row is cancelled: its part file is no longer its own.
    setup
        .sftp
        .discard(&TransferJob::Download(first.clone()))
        .await
        .unwrap();
    assert!(part_len(&setup) >= kept, "cut short by the older owner");
    assert!(setup.scratch.path("local.tauminus-part.info").exists());
    // The second one resumes from there, and the bytes are the source's.
    let (tx, rx) = progress();
    let moved = setup.sftp.download(&second, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= kept, "resumed from {resumed} of {kept}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
    assert!(
        !setup
            .scratch
            .path("local.tauminus-part.info.owner")
            .exists()
    );
}

#[tokio::test]
async fn the_current_owner_discards_its_download_part_file() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let mut job = download(&setup, "remote", "local");
    job.owner = 7;
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    assert!(
        setup
            .scratch
            .path("local.tauminus-part.info.owner")
            .exists()
    );
    setup
        .sftp
        .discard(&TransferJob::Download(job))
        .await
        .unwrap();
    for name in [
        "local.tauminus-part",
        "local.tauminus-part.info",
        "local.tauminus-part.info.owner",
    ] {
        assert!(!setup.scratch.path(name).exists(), "{name}");
    }
}

#[tokio::test]
async fn a_discard_by_an_older_owner_leaves_the_part_file_a_newer_upload_resumed() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("local"), size).await;
    let mut first = upload(&setup, "local", "remote");
    first.owner = 1;
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&first, tx, cancel)
    })
    .await;
    let mut second = first.clone();
    second.owner = 2;
    interrupted(16 * MIB as u64, |tx, cancel| {
        setup.sftp.upload(&second, tx, cancel)
    })
    .await;
    let parts = |dir: &Path| {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    };
    setup
        .sftp
        .discard(&TransferJob::Upload(first.clone()))
        .await
        .unwrap();
    assert_eq!(
        parts(&setup.scratch.0),
        1,
        "the newer run's part file stays"
    );
    let (tx, rx) = progress();
    let moved = setup.sftp.upload(&second, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= 8 * MIB as u64, "resumed from {resumed}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("remote")).await,
        sha256(&setup.scratch.path("local")).await
    );
}

/// The queue over the real adapter and a real sshd: `Files` with the SSH
/// connector, as the app builds it.
fn queue_over_sshd(setup: &Setup) -> (tauminus_app::Files, tauminus_app::Login) {
    let store = HostKeyStore::new(
        vec![setup.scratch.path("known_hosts")],
        setup.scratch.path("tauminus_known_hosts"),
    );
    let connector = RusshConnector::new(store, Some(setup.scratch.0.clone()), AgentSource::None);
    let connections = Arc::new(tauminus_app::Connections::new(Arc::new(connector)));
    let login = tauminus_app::Login::new(
        tauminus_domain::HostId::parse("test").unwrap(),
        setup.target.clone(),
        None,
        Arc::default(),
    );
    (tauminus_app::Files::new(connections, rand::random), login)
}

async fn until_row(
    files: &tauminus_app::Files,
    id: u64,
    ready: impl Fn(&tauminus_app::TransferState) -> bool,
) -> tauminus_app::TransferState {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(row) = files.transfers().into_iter().find(|t| t.id == id)
                && ready(&row)
            {
                return row;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("row {id} ready: {:?}", files.transfers()))
}

#[tokio::test]
async fn cancelling_a_partial_agent_upload_over_openssh_discards_only_its_file() {
    use tauminus_app::project_files::contract::project_files_for_test;
    use tauminus_app::{ProjectScope, TransferStatus};
    use tauminus_domain::HostRef;

    let Some(setup) = setup().await else { return };
    let (queue, login) = queue_over_sshd(&setup);
    let temp = setup.remote("agent-cancel-temp");
    std::fs::create_dir(&temp).unwrap();
    let scope = ProjectScope {
        host: HostRef::Saved(login.host),
        root: HostPath::parse(tauminus_domain::OsFamily::Posix, &temp).unwrap(),
    };
    let size = 16 * MIB;
    let selected = setup.scratch.path("cancel-source");
    std::fs::File::create(&selected)
        .unwrap()
        .set_len(size as u64)
        .unwrap();
    let source = std::fs::File::open(selected).unwrap();
    let project = project_files_for_test(
        setup.connection.open_project_fs().await.unwrap(),
        tauminus_pty::create_download_stage,
    );
    let (id, destination) = queue
        .upload_for_agent(&project, &scope, source, "report.txt", &temp)
        .await
        .unwrap();
    let parent = Path::new(&destination).parent().unwrap();
    // Observe a partial write on the server before asking the queue to stop.
    let stage = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(entries) = std::fs::read_dir(parent) {
                for entry in entries.flatten() {
                    if entry.file_name().to_string_lossy().starts_with(".part-")
                        && entry
                            .metadata()
                            .is_ok_and(|m| (1..size as u64).contains(&m.len()))
                    {
                        return entry.path();
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .unwrap();
    let other = parent.join("keep.txt");
    std::fs::write(&other, b"owned separately").unwrap();
    assert!(queue.cancel(id));
    until_row(&queue, id, |row| row.status == TransferStatus::Cancelled).await;
    assert!(!stage.exists());
    assert!(!Path::new(&destination).exists());
    assert_eq!(std::fs::read(other).unwrap(), b"owned separately");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one agent upload across a dropped and a new connection"
)]
async fn a_disconnected_agent_upload_needs_a_new_selection_on_the_new_connection() {
    use tauminus_app::project_files::contract::project_files_for_test;
    use tauminus_app::{FilesError, ProjectScope, TransferStatus};
    use tauminus_domain::HostRef;

    let Some(setup) = setup().await else { return };
    let (queue, login) = queue_over_sshd(&setup);
    let mut notices = queue.notice_events(|_| true);
    let temp = setup.remote("agent-temp");
    std::fs::create_dir(&temp).unwrap();
    let scope = ProjectScope {
        host: HostRef::Saved(login.host.clone()),
        root: HostPath::parse(tauminus_domain::OsFamily::Posix, &temp).unwrap(),
    };
    let native_source = setup.scratch.path("private-picker-source");
    std::fs::write(&native_source, b"first selection").unwrap();
    let old_fs = setup.connection.open_project_fs().await.unwrap();
    let old_project =
        project_files_for_test(Arc::clone(&old_fs), tauminus_pty::create_download_stage);
    let (old_id, old_path) = queue
        .upload_for_agent(
            &old_project,
            &scope,
            std::fs::File::open(&native_source).unwrap(),
            "brief!.txt",
            &temp,
        )
        .await
        .unwrap();
    // The current-thread runtime has not run the queued worker yet. Place
    // another owner's directory at the planned destination before it can claim it.
    let old_parent = Path::new(&old_path).parent().unwrap();
    assert!(!old_parent.exists());
    std::fs::create_dir(old_parent).unwrap();
    std::fs::write(&old_path, b"existing file").unwrap();
    let failed = until_row(&queue, old_id, |r| r.status == TransferStatus::Failed).await;
    assert!(!failed.reselect_upload);
    assert_eq!(
        notices.try_recv().unwrap(),
        (
            Some(login.host.clone()),
            tauminus_app::notify::TransferNotice::Failed.into()
        )
    );
    let (paused_id, paused_path) = queue
        .upload_for_agent(
            &old_project,
            &scope,
            std::fs::File::open(&native_source).unwrap(),
            "paused.txt",
            &temp,
        )
        .await
        .unwrap();
    queue.pause(paused_id).unwrap();
    let paused = until_row(&queue, paused_id, |r| r.status == TransferStatus::Paused).await;
    assert!(!paused.reselect_upload);
    assert!(!Path::new(&paused_path).parent().unwrap().exists());
    setup.sshd.kill_sessions();
    tokio::time::timeout(Duration::from_secs(10), old_fs.closed())
        .await
        .unwrap();
    let (new_connection, _sftp) = setup.again().await;
    assert!(matches!(
        queue.retry(old_id),
        Err(FilesError::ReselectUpload)
    ));
    assert!(matches!(
        queue.resume(paused_id),
        Err(FilesError::ReselectUpload)
    ));
    let paused = until_row(&queue, paused_id, |r| r.reselect_upload).await;
    assert_eq!(paused.status, TransferStatus::Paused);
    assert!(!Path::new(&paused_path).exists());
    let old = until_row(&queue, old_id, |r| r.reselect_upload).await;
    assert_eq!(old.status, TransferStatus::Failed);
    assert!(old.revision > failed.revision);
    let same = until_row(&queue, old_id, |r| r.reselect_upload).await;
    assert_eq!(same.revision, old.revision);
    assert_eq!(old.source, "brief_.txt");

    std::fs::write(&native_source, b"selected after reconnect").unwrap();
    let project = project_files_for_test(
        new_connection.open_project_fs().await.unwrap(),
        tauminus_pty::create_download_stage,
    );
    let (new_id, new_path) = queue
        .upload_for_agent(
            &project,
            &scope,
            std::fs::File::open(&native_source).unwrap(),
            "brief!.txt",
            &temp,
        )
        .await
        .unwrap();
    let row = until_row(&queue, new_id, |r| r.status == TransferStatus::Completed).await;
    assert_eq!(
        notices.try_recv().unwrap(),
        (
            Some(login.host),
            tauminus_app::notify::TransferNotice::Completed.into()
        )
    );
    assert_eq!(row.destination, new_path);
    assert_eq!(row.source, "brief_.txt");
    assert_ne!(new_path, old_path);
    assert_eq!(std::fs::read(old_path).unwrap(), b"existing file");
    assert_private_upload(Path::new(&new_path), b"selected after reconnect");
}

fn assert_private_upload(path: &Path, contents: &[u8]) {
    use std::os::unix::fs::PermissionsExt as _;

    assert_eq!(std::fs::read(path).unwrap(), contents);
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let parent = path.parent().unwrap();
    assert_eq!(
        std::fs::metadata(parent).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

const REPORT_NAME: &str = "release-report.bin";
const REPORT_BODY: &str = "fixture-228-sftp-report-contents";
const REPORT_PASSPHRASE: &str = "fixture-228-sftp-key-passphrase";
const REPORT_MARKERS: [&str; 3] = [
    REPORT_BODY,
    REPORT_PASSPHRASE,
    "-----BEGIN OPENSSH PRIVATE KEY-----",
];
const RECONNECT_TEST: &str = "sftp_round_trip_reports_public_progress_across_reconnect";
const SFTP_CHILD: &str = "TAUMINUS_TEST_SFTP_RECEIVER_CHILD";
const RECONNECT_RECEIPT: &str = "verified reconnect destination, notice and bytes";

#[expect(
    clippy::disallowed_methods,
    reason = "the parent must capture both streams through child exit"
)]
fn capture_sftp_fixture(name: &str) -> std::process::Output {
    std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture", "--color", "never"])
        .env(SFTP_CHILD, name)
        .output()
        .expect("run the exact SFTP fixture")
}

#[derive(Debug, PartialEq, Eq)]
enum ReceiverFailure {
    StdoutMarker,
    StderrMarker,
    ChildFailed,
    MissingReceipt,
}

fn check_fixture_streams(output: &std::process::Output) -> Result<(), ReceiverFailure> {
    for (failure, bytes) in [
        (ReceiverFailure::StdoutMarker, &output.stdout),
        (ReceiverFailure::StderrMarker, &output.stderr),
    ] {
        for marker in REPORT_MARKERS {
            if bytes
                .windows(marker.len())
                .any(|part| part == marker.as_bytes())
            {
                return Err(failure);
            }
        }
    }
    Ok(())
}

fn check_reconnect_output(output: &std::process::Output) -> Result<(), ReceiverFailure> {
    check_fixture_streams(output)?;
    if !output.status.success() {
        return Err(ReceiverFailure::ChildFailed);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stdout
        .lines()
        .any(|line| line.starts_with("test result: ok. 1 passed; 0 failed; 0 ignored;"))
        && stderr.lines().any(|line| line == RECONNECT_RECEIPT)
    {
        Ok(())
    } else {
        Err(ReceiverFailure::MissingReceipt)
    }
}

#[test]
fn reconnect_output_requires_the_receiver_and_checks_both_streams() {
    use std::os::unix::process::ExitStatusExt as _;

    let clean = || std::process::Output {
        status: std::process::ExitStatus::from_raw(0),
        stdout: b"test result: ok. 1 passed; 0 failed; 0 ignored;\n".to_vec(),
        stderr: RECONNECT_RECEIPT.as_bytes().to_vec(),
    };
    assert_eq!(check_reconnect_output(&clean()), Ok(()));
    let mut unsuccessful = clean();
    unsuccessful.status = std::process::ExitStatus::from_raw(1 << 8);
    assert_eq!(
        check_reconnect_output(&unsuccessful),
        Err(ReceiverFailure::ChildFailed)
    );
    for marker in REPORT_MARKERS {
        let mut out = unsuccessful.clone();
        out.stdout.extend_from_slice(marker.as_bytes());
        assert_eq!(
            check_reconnect_output(&out),
            Err(ReceiverFailure::StdoutMarker)
        );
        let mut err = unsuccessful.clone();
        err.stderr.extend_from_slice(marker.as_bytes());
        assert_eq!(
            check_reconnect_output(&err),
            Err(ReceiverFailure::StderrMarker)
        );
    }
    let mut missing = clean();
    missing.stderr.clear();
    assert_eq!(
        check_reconnect_output(&missing),
        Err(ReceiverFailure::MissingReceipt)
    );
    let mut unrun = clean();
    unrun.stdout.clear();
    assert_eq!(
        check_reconnect_output(&unrun),
        Err(ReceiverFailure::MissingReceipt)
    );
}

#[test]
fn key_generation_failure_keeps_the_passphrase_out_of_its_diagnostic() {
    const NAME: &str = "key_generation_failure_keeps_the_passphrase_out_of_its_diagnostic";
    if std::env::var(SFTP_CHILD).as_deref() != Ok(NAME) {
        let output = capture_sftp_fixture(NAME);
        check_fixture_streams(&output).expect("key-generation diagnostic must be public");
        assert!(
            !output.status.success()
                && String::from_utf8_lossy(&output.stderr)
                    .lines()
                    .any(|line| line.starts_with("ssh-keygen failed with ")),
            "expected the key-generation child to report the executable and exit status"
        );
        return;
    }
    let dir = Scratch::new("keygen-failure");
    keygen(
        &dir.0,
        &[
            "-q",
            "-p",
            "-P",
            REPORT_PASSPHRASE,
            "-N",
            REPORT_PASSPHRASE,
            "-f",
            "missing",
        ],
    );
}

fn report_queue(setup: &Setup) -> (tauminus_app::Files, tauminus_app::Login) {
    use tauminus_app::ports::{Credentials, Secret};

    let (files, mut login) = queue_over_sshd(setup);
    // Encrypt this fixture's authorized key and use only its in-memory credentials on each dial.
    keygen(
        &setup.scratch.0,
        &["-p", "-q", "-P", "", "-N", REPORT_PASSPHRASE, "-f", "id"],
    );
    login.target.auth.identity_files.clear();
    login.target.auth.vault_key_only = true;
    let key = std::fs::read_to_string(setup.scratch.path("id")).unwrap();
    login.credentials = Arc::new(Credentials {
        private_key: Some(Secret::new(key)),
        passphrase: Some(Secret::new(REPORT_PASSPHRASE.to_owned())),
        ..Credentials::default()
    });
    (files, login)
}

async fn report_row(
    files: &tauminus_app::Files,
    id: u64,
    ready: impl Fn(&tauminus_app::TransferState) -> bool,
) -> tauminus_app::TransferState {
    until_row(files, id, |row| {
        for text in [
            row.name.as_str(),
            &row.source,
            &row.destination,
            row.note.as_deref().unwrap_or_default(),
            row.cause.as_deref().unwrap_or_default(),
            row.leftover.as_deref().unwrap_or_default(),
        ] {
            for marker in REPORT_MARKERS {
                assert!(!text.contains(marker), "fixture marker in transfer {id}");
            }
        }
        assert_eq!(row.name, REPORT_NAME);
        assert!(matches!(row.hosts.as_slice(), [host] if host.as_str() == "test"));
        assert_ne!(
            row.status,
            tauminus_app::TransferStatus::Failed,
            "{:?}",
            row.cause
        );
        ready(row)
    })
    .await
}

async fn upload_report(
    setup: &Setup,
    files: &tauminus_app::Files,
    session: u64,
    size: usize,
) -> (String, Vec<u8>) {
    use std::io::Write as _;

    let source = setup.scratch.path(REPORT_NAME);
    write_pattern(&source, size).await;
    std::fs::OpenOptions::new()
        .write(true)
        .open(&source)
        .unwrap()
        .write_all(REPORT_BODY.as_bytes())
        .unwrap();
    let expected = sha256(&source).await;
    let server = setup.scratch.path("server");
    std::fs::create_dir(&server).unwrap();
    let remote = server.join(REPORT_NAME);
    let id = files
        .upload(
            session,
            &source,
            server.to_str().unwrap(),
            false,
            setup.scratch.path("state"),
        )
        .unwrap();
    let row = report_row(files, id, |row| {
        row.status == tauminus_app::TransferStatus::Completed
    })
    .await;
    assert_eq!(row.direction, tauminus_app::Direction::Upload);
    assert_eq!(row.session, session);
    assert_eq!(Path::new(&row.source), source);
    assert_eq!(Path::new(&row.destination), remote);
    assert_eq!(
        row.progress,
        TransferProgress {
            done: size as u64,
            total: size as u64,
            resumed_from: 0,
        }
    );
    let sftp = files.sftp(session).unwrap();
    let listing = sftp.list(server.to_str().unwrap()).await.unwrap();
    let [entry] = listing.as_slice() else {
        panic!("expected one published remote file");
    };
    assert_eq!(entry.name, REPORT_NAME);
    assert_eq!(entry.kind, EntryKind::File);
    assert_eq!(entry.size, size as u64);
    let reader = sftp.open_read(&row.destination).await.unwrap();
    let length = u32::try_from(REPORT_BODY.len()).unwrap();
    let prefix = reader.read(0, length).await.unwrap();
    reader.close().await;
    assert!(
        prefix == REPORT_BODY.as_bytes(),
        "wrong report contents over SFTP"
    );
    assert_eq!(sha256(&remote).await, expected);
    (row.destination, expected)
}

#[tokio::test]
#[expect(
    clippy::print_stderr,
    reason = "the parent requires a receipt after the final receiver assertions"
)]
async fn sftp_round_trip_reports_public_progress_across_reconnect() {
    if std::env::var(SFTP_CHILD).as_deref() != Ok(RECONNECT_TEST) {
        if sshd_binary().is_none() {
            return;
        }
        let output = capture_sftp_fixture(RECONNECT_TEST);
        check_reconnect_output(&output).unwrap_or_else(|failure| {
            panic!("SFTP reconnect child {}: {failure:?}", output.status)
        });
        return;
    }
    let setup = setup().await.expect("the reconnect receiver requires sshd");
    verify_report_reconnect(setup).await;
    eprintln!("{RECONNECT_RECEIPT}");
}

#[expect(
    clippy::too_many_lines,
    reason = "one download through a dropped link, then its report on reconnect"
)]
async fn verify_report_reconnect(setup: Setup) {
    use tauminus_app::TransferStatus;

    let size = 16 * MIB;
    let mut link = download_link::DownloadLink::start(setup.sshd.port).await;
    std::fs::write(
        setup.scratch.path("known_hosts"),
        format!(
            "[127.0.0.1]:{} {}",
            link.port(),
            setup.sshd.host_public_key()
        ),
    )
    .unwrap();
    let (files, mut login) = report_queue(&setup);
    login.target.destination.port = link.port();
    // The first grant also carries the handshake and upload acknowledgements.
    link.forward(4 * MIB as u64);
    let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
    let prompts = ScriptedPrompter::new(vec![]);
    let session = files
        .open_observed(
            &login,
            prompts.clone(),
            Some(Box::new(move || {
                let _ = closed_tx.send(());
            })),
        )
        .await
        .unwrap();
    let mut notices = files.notice_events(|_| true);
    let (remote, expected) = upload_report(&setup, &files, session, size).await;
    let mut expect_completion = || {
        assert_eq!(
            notices.try_recv().unwrap(),
            (
                Some(login.host.clone()),
                tauminus_app::notify::TransferNotice::Completed.into()
            )
        );
    };
    expect_completion();

    let into = setup.scratch.path("dl");
    std::fs::create_dir(&into).unwrap();
    let destination = into.join(REPORT_NAME);
    let id = files.download(session, &remote, &into, false).unwrap();
    link.wait_until_held().await;
    let active = report_row(&files, id, |row| row.progress.done > 0).await;
    assert_eq!(active.direction, tauminus_app::Direction::Download);
    assert_eq!(active.status, TransferStatus::Transferring);
    assert_eq!(active.session, session);
    assert_eq!(active.progress.total, size as u64);
    assert!(active.progress.done < active.progress.total);
    files.pause(id).unwrap();
    // Up to 8 MiB of outstanding READ replies can precede the CLOSE reply.
    // Allow another 2 MiB for framing, CLOSE and progress on the first resume.
    // Both grants together still leave at least 2 MiB for the replacement link.
    link.forward(10 * MIB as u64);
    let paused = report_row(&files, id, |row| {
        row.status == TransferStatus::Paused && row.resume.is_some()
    })
    .await;
    let Some(tauminus_domain::Start::Resume {
        offset: first_offset,
    }) = paused.resume
    else {
        panic!("pause did not retain a resumable download");
    };
    let part = into.join(format!("{REPORT_NAME}.tauminus-part"));
    assert!(first_offset > 0);
    assert_eq!(part.metadata().unwrap().len(), first_offset);
    assert!(!destination.exists());

    files.resume(id).unwrap();
    // Deliberately observe the row only after the relay has stopped forwarding.
    link.wait_until_held().await;
    let before_cut = report_row(&files, id, |row| {
        row.progress.resumed_from == first_offset && row.progress.done > first_offset
    })
    .await;
    assert_eq!(before_cut.status, TransferStatus::Transferring);
    assert!(before_cut.progress.done < size as u64);
    link.disconnect();
    tokio::time::timeout(Duration::from_secs(10), closed_rx)
        .await
        .expect("the original browse transport closed")
        .expect("the close observer delivered its event");
    let second_offset = link
        .reconnect(|| {
            assert!(!destination.exists());
            part.metadata().unwrap().len()
        })
        .await;
    assert!(second_offset >= before_cut.progress.done);
    assert!(second_offset < size as u64);
    let done = report_row(&files, id, |row| row.status == TransferStatus::Completed).await;
    assert_eq!(done.source, remote);
    assert_eq!(Path::new(&done.destination), destination);
    assert_eq!(done.progress.resumed_from, second_offset);
    assert_eq!(done.progress.done, size as u64);
    assert_eq!(done.progress.total, size as u64);
    expect_completion();
    assert!(matches!(
        notices.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert_eq!(prompts.asked().len(), 0, "unexpected authentication prompt");
    assert_eq!(sha256(&destination).await, expected);
    assert!(!part.exists());
}

#[tokio::test]
async fn a_cancelled_upload_through_the_queue_removes_its_part_files() {
    use tauminus_app::TransferStatus;
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("local"), 128 * MIB).await;
    std::fs::create_dir_all(setup.scratch.path("out")).unwrap();
    let (files, login) = queue_over_sshd(&setup);
    let session = files
        .open(&login, ScriptedPrompter::new(vec![]))
        .await
        .unwrap();
    let id = files
        .upload(
            session,
            &setup.scratch.path("local"),
            &setup.remote("out"),
            true,
            setup.scratch.path("state"),
        )
        .unwrap();
    until_row(&files, id, |t| t.progress.done >= 8 * MIB as u64).await;
    files.cancel(id);
    until_row(&files, id, |t| t.status == TransferStatus::Cancelled).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let leftovers = std::fs::read_dir(setup.scratch.path("out")).map_or(0, Iterator::count);
    assert_eq!(leftovers, 0);
}

#[tokio::test]
async fn a_source_changed_since_the_partial_copy_starts_over() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let job = download(&setup, "remote", "local");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    // The file on the server is now a different one of the same size.
    let mut bytes = std::fs::read(setup.scratch.path("remote")).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(setup.scratch.path("remote"), &bytes).unwrap();
    let modified = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options()
        .write(true)
        .open(setup.scratch.path("remote"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    let (tx, rx) = progress();
    setup.sftp.download(&job, tx, never()).await.unwrap();
    assert_eq!(rx.borrow().resumed_from, 0);
    assert_eq!(std::fs::read(setup.scratch.path("local")).unwrap(), bytes);
}

#[tokio::test]
async fn a_link_planted_where_the_partial_copy_goes_is_not_followed() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("remote"), b"from the server").unwrap();
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    std::os::unix::fs::symlink(
        setup.scratch.path("victim"),
        setup.scratch.path("local.tauminus-part"),
    )
    .unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .download(&download(&setup, "remote", "local"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me"
    );
    assert_eq!(
        std::fs::read(setup.scratch.path("local")).unwrap(),
        b"from the server"
    );
}

#[tokio::test]
async fn an_existing_file_is_kept_unless_asked() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("remote"), b"new").unwrap();
    std::fs::write(setup.scratch.path("local"), b"mine").unwrap();
    let mut job = download(&setup, "remote", "local");
    job.overwrite = false;
    let (tx, _) = progress();
    let result = setup.sftp.download(&job, tx, never()).await;
    assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
    assert_eq!(std::fs::read(setup.scratch.path("local")).unwrap(), b"mine");
    let mut job = upload(&setup, "local", "remote");
    job.overwrite = false;
    let (tx, _) = progress();
    let result = setup.sftp.upload(&job, tx, never()).await;
    assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
    // An empty file goes both ways too.
    std::fs::write(setup.scratch.path("empty"), b"").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "empty", "empty-remote"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("empty-remote")).unwrap(),
        b""
    );
}

#[tokio::test]
async fn a_download_cut_off_by_a_dropped_connection_resumes_on_the_next_one() {
    let Some(setup) = setup().await else { return };
    let size = 64 * MIB;
    write_pattern(&setup.scratch.path("remote"), size).await;
    let job = download(&setup, "remote", "local");
    let (tx, mut rx) = progress();
    let killer = async {
        let _ = rx.wait_for(|p| p.done >= 16 * MIB as u64).await;
        setup.sshd.kill_sessions();
    };
    let (result, ()) = tokio::join!(setup.sftp.download(&job, tx, never()), killer);
    assert!(matches!(result, Err(SftpError::Closed)), "{result:?}");
    let kept = part_len(&setup);
    let (_connection, sftp) = setup.again().await;
    let (tx, rx) = progress();
    let moved = sftp.download(&job, tx, never()).await.unwrap();
    let resumed = rx.borrow().resumed_from;
    assert!(resumed >= kept, "resumed from {resumed} of {kept}");
    assert_eq!(moved + resumed, size as u64);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
}

#[tokio::test]
async fn an_upload_replaces_a_link_at_the_target_and_never_writes_through_it() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    std::os::unix::fs::symlink(setup.scratch.path("victim"), setup.scratch.path("target")).unwrap();
    std::fs::write(setup.scratch.path("local"), b"new content").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "local", "target"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me"
    );
    let target = std::fs::symlink_metadata(setup.scratch.path("target")).unwrap();
    assert!(target.is_file(), "the link was replaced by the file");
    assert_eq!(
        std::fs::read(setup.scratch.path("target")).unwrap(),
        b"new content"
    );
}

#[tokio::test]
async fn an_upload_keeps_the_targets_mode_without_setuid() {
    use std::os::unix::fs::PermissionsExt;
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("tool"), b"old").unwrap();
    std::fs::set_permissions(
        setup.scratch.path("tool"),
        std::fs::Permissions::from_mode(0o4750),
    )
    .unwrap();
    std::fs::write(setup.scratch.path("local"), b"new").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "local", "tool"), tx, never())
        .await
        .unwrap();
    let mode = std::fs::metadata(setup.scratch.path("tool"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o7777, 0o750);
    // No partial copy is left beside it.
    let leftovers: Vec<_> = std::fs::read_dir(&setup.scratch.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("tauminus-part"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[tokio::test]
async fn a_source_that_changes_during_the_copy_is_reported_not_kept() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 64 * MIB).await;
    let job = download(&setup, "remote", "local");
    let (tx, mut rx) = progress();
    let remote = setup.scratch.path("remote");
    let grow = async {
        let _ = rx.wait_for(|p| p.done >= 16 * MIB as u64).await;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&remote)
            .unwrap();
        std::io::Write::write_all(&mut file, b"more").unwrap();
    };
    let (result, ()) = tokio::join!(setup.sftp.download(&job, tx, never()), grow);
    assert!(matches!(result, Err(SftpError::Changed)), "{result:?}");
    assert!(
        !setup.scratch.path("local").exists(),
        "nothing mixed is kept"
    );
}

#[tokio::test]
async fn a_partial_copy_whose_tail_differs_starts_over() {
    let Some(setup) = setup().await else { return };
    write_pattern(&setup.scratch.path("remote"), 32 * MIB).await;
    let job = download(&setup, "remote", "local");
    interrupted(8 * MIB as u64, |tx, cancel| {
        setup.sftp.download(&job, tx, cancel)
    })
    .await;
    // The record still matches, but the bytes before the resume point do
    // not: someone wrote into the partial copy.
    let part = setup.scratch.path("local.tauminus-part");
    let mut bytes = std::fs::read(&part).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    std::fs::write(&part, &bytes).unwrap();
    let (tx, rx) = progress();
    setup.sftp.download(&job, tx, never()).await.unwrap();
    assert_eq!(rx.borrow().resumed_from, 0);
    assert_eq!(
        sha256(&setup.scratch.path("local")).await,
        sha256(&setup.scratch.path("remote")).await
    );
}

#[tokio::test]
async fn a_link_planted_at_a_guessed_partial_name_is_never_written() {
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("victim"), b"keep me").unwrap();
    std::os::unix::fs::symlink(
        setup.scratch.path("victim"),
        setup.scratch.path("target.tauminus-part"),
    )
    .unwrap();
    std::fs::write(setup.scratch.path("local"), b"uploaded").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "local", "target"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("victim")).unwrap(),
        b"keep me"
    );
    assert_eq!(
        std::fs::read(setup.scratch.path("target")).unwrap(),
        b"uploaded"
    );
}

#[tokio::test]
async fn a_new_file_keeps_the_local_files_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let Some(setup) = setup().await else { return };
    std::fs::write(setup.scratch.path("secret"), b"token").unwrap();
    std::fs::set_permissions(
        setup.scratch.path("secret"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "secret", "uploaded-secret"), tx, never())
        .await
        .unwrap();
    let mode = std::fs::metadata(setup.scratch.path("uploaded-secret"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "never wider than the source");
}

#[tokio::test]
async fn a_server_that_moves_files_exclusively_offers_replace_and_leaves_no_probe() {
    let Some(setup) = setup().await else { return };
    let folder = setup.scratch.path("kept");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("report"), b"before").unwrap();
    assert!(
        setup
            .sftp
            .replacement_supported(
                folder.to_str().unwrap(),
                Some(&tauminus_app::ports::SftpMoveMarkers::for_upload(&upload(
                    &setup, "incoming", "target"
                )))
            )
            .await
    );
    let names: Vec<_> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, ["report"]);
    assert_eq!(std::fs::read(folder.join("report")).unwrap(), b"before");
}

#[tokio::test]
async fn sftp_only_folder_copies_publish_nested_bytes_and_refuse_exclusive_staging_early() {
    let Some(setup) = setup_with_config(vec![
        "Subsystem sftp internal-sftp".into(),
        "ForceCommand internal-sftp".into(),
    ])
    .await
    else {
        return;
    };
    assert!(
        !setup
            .sftp
            .replacement_supported(
                &setup.remote(""),
                Some(&tauminus_app::ports::SftpMoveMarkers::for_upload(&upload(
                    &setup, "incoming", "target"
                )))
            )
            .await
    );
    let root = setup.remote("free");
    let stage = setup
        .sftp
        .copy_directory_for_choice(&root, 0o755, None, false)
        .await
        .unwrap();
    let nested_path = format!("{}/nested", stage.work_path);
    let nested = setup
        .sftp
        .copy_directory_for_choice(&nested_path, 0o755, None, false)
        .await
        .unwrap();
    let mut job = upload(&setup, "source", "unused");
    std::fs::write(&job.local, b"folder payload").unwrap();
    job.remote = format!("{}/file", nested.work_path);
    job.overwrite = false;
    job.destination_login = Some("fixture".into());
    setup
        .sftp
        .upload_interactive(&job, progress().0, never(), None)
        .await
        .unwrap();
    setup.sftp.publish_directory(&nested).await.unwrap();
    setup.sftp.publish_directory(&stage).await.unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("free/nested/file")).unwrap(),
        b"folder payload"
    );
    let names = || {
        let mut names: Vec<_> = std::fs::read_dir(&setup.scratch.0)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let before = names();
    let refused = setup
        .sftp
        .copy_directory_for_choice(&setup.remote("free (1)"), 0o755, None, true)
        .await;
    assert!(
        matches!(refused, Err(SftpError::Server(ref message)) if message.contains("cannot publish a folder"))
    );
    assert_eq!(names(), before);
    assert_eq!(
        std::fs::read(setup.scratch.path("free/nested/file")).unwrap(),
        b"folder payload"
    );
}

#[tokio::test]
async fn fresh_folder_children_preserve_safe_modes_and_times_in_both_directions() {
    use std::os::unix::fs::PermissionsExt as _;
    let Some(setup) = setup().await else { return };
    let when = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_001);
    std::fs::create_dir(setup.scratch.path("source")).unwrap();
    let script = setup.scratch.path("source/script");
    std::fs::write(&script, b"folder child").unwrap();
    std::fs::File::open(&script)
        .unwrap()
        .set_modified(when)
        .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o1700)).unwrap();
    let stage = setup
        .sftp
        .copy_directory(&setup.remote("uploaded"), 0o700, None)
        .await
        .unwrap();
    let mut up = upload(&setup, "source/script", "uploaded/script");
    up.remote = format!("{}/script", stage.work_path);
    up.overwrite = false;
    setup.sftp.upload(&up, progress().0, never()).await.unwrap();
    setup.sftp.publish_directory(&stage).await.unwrap();
    let check = |path: &Path, mode| {
        let meta = std::fs::metadata(path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, mode);
        assert_eq!(meta.modified().unwrap(), when);
        assert_eq!(std::fs::read(path).unwrap(), b"folder child");
    };
    let remote = setup.scratch.path("uploaded/script");
    check(&remote, 0o700);
    std::fs::set_permissions(&remote, std::fs::Permissions::from_mode(0o1700)).unwrap();
    std::fs::create_dir(setup.scratch.path("downloaded")).unwrap();
    let local = setup.scratch.path("downloaded/script");
    let mut down = download(&setup, "uploaded/script", "downloaded/script");
    down.overwrite = false;
    setup
        .sftp
        .download(&down, progress().0, never())
        .await
        .unwrap();
    check(&local, 0o700);
    assert!(matches!(
        setup.sftp.download(&down, progress().0, never()).await,
        Err(SftpError::Exists(_))
    ));
    down.overwrite = true;
    std::fs::set_permissions(&local, std::fs::Permissions::from_mode(0o600)).unwrap();
    setup
        .sftp
        .download(&down, progress().0, never())
        .await
        .unwrap();
    check(&local, 0o600);
}

#[tokio::test]
async fn an_upload_lands_where_the_server_refuses_to_set_modes() {
    let Some(setup) = setup_with("internal-sftp -P fsetstat,setstat").await else {
        return;
    };
    std::fs::write(setup.scratch.path("plain"), b"content").unwrap();
    let (tx, _) = progress();
    setup
        .sftp
        .upload(&upload(&setup, "plain", "landed"), tx, never())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(setup.scratch.path("landed")).unwrap(),
        b"content"
    );
    let left: Vec<_> = std::fs::read_dir(&setup.scratch.0)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part"))
        .collect();
    assert!(left.is_empty(), "no partial file left: {left:?}");
}

#[tokio::test]
async fn two_downloads_to_one_file_never_finish_with_the_other_ones_bytes() {
    let Some(setup) = setup().await else { return };
    let big: Vec<u8> = (0..16 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    let small = vec![7u8; 256 * 1024 * 1024];
    std::fs::write(setup.scratch.path("big"), &big).unwrap();
    std::fs::write(setup.scratch.path("small"), &small).unwrap();
    std::fs::create_dir(setup.scratch.path("d")).unwrap();
    std::os::unix::fs::symlink(setup.scratch.path("d"), setup.scratch.path("d2")).unwrap();
    let first = download(&setup, "big", "d/x");
    let second = download(&setup, "small", "d2/x");
    let (tx1, mut rx1) = progress();
    let (tx2, _) = progress();
    let sftp = Arc::clone(&setup.sftp);
    let one = tokio::spawn(async move { sftp.download(&first, tx1, never()).await });
    rx1.wait_for(|p| p.done >= 2 * 1024 * 1024).await.unwrap();
    let two = setup.sftp.download(&second, tx2, never()).await;
    let one = one.await.unwrap();
    let landed = std::fs::read(setup.scratch.path("d/x")).unwrap_or_default();
    // Whichever finished Ok, the file holds that one's bytes.
    match (one, two) {
        (Ok(_), Ok(_)) => assert!(landed == small || landed == big),
        (Ok(_), Err(_)) => assert!(landed == big, "the first said Done"),
        (Err(_), Ok(_)) => assert!(landed == small, "the second said Done"),
        (Err(a), Err(b)) => panic!("both failed: {a} / {b}"),
    }
}

mod host_to_host {
    //! A copy from one sshd to another through this machine. Both servers
    //! run as the current user, so each "host" is a scratch folder.

    use std::collections::BTreeSet;

    use tauminus_app::copy::copy;
    use tauminus_app::ports::HostCopy;

    use super::*;

    pub(super) fn job(a: &Setup, b: &Setup, from: &str, to: &str) -> HostCopy {
        HostCopy {
            from: a.remote(from),
            from_host: "a".into(),
            to: b.remote(to),
            to_host: "b".into(),
            from_login: String::new(),
            to_login: String::new(),
            overwrite: true,
            // A local folder for the small record a resume needs.
            state: a.scratch.path("state"),
            resume: true,
            owner: 0,
        }
    }

    /// Names in the system's temp folder.
    fn temp_names() -> BTreeSet<String> {
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// Every file of at least 1 MiB under `dir`, by path relative to it.
    fn big_files(dir: &Path) -> Vec<String> {
        let mut found = Vec::new();
        let mut stack = vec![dir.to_owned()];
        while let Some(next) = stack.pop() {
            for entry in std::fs::read_dir(next).unwrap().filter_map(Result::ok) {
                let meta = entry.metadata().unwrap();
                if meta.is_dir() {
                    stack.push(entry.path());
                } else if meta.len() >= MIB as u64 {
                    found.push(
                        entry
                            .path()
                            .strip_prefix(dir)
                            .unwrap()
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
            }
        }
        found.sort();
        found
    }

    #[tokio::test]
    async fn a_100_mb_copy_matches_by_checksum_and_leaves_no_file_in_the_temp_folder() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        let size = 100 * MIB;
        write_pattern(&a.scratch.path("source"), size).await;
        let before = temp_names();
        let (tx, rx) = progress();
        let moved = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            tx,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(moved, size as u64);
        assert_eq!(rx.borrow().done, size as u64);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
        // No temporary file: nothing new in the temp folder that holds file
        // data. Entries other tests make there meanwhile are small or are
        // folders, so only a new file of the data's order (1 MiB or more),
        // or one named as a part file, counts.
        let temp = std::env::temp_dir();
        let left: Vec<String> = temp_names()
            .difference(&before)
            .filter(|name| {
                let big = std::fs::symlink_metadata(temp.join(name))
                    .is_ok_and(|m| m.is_file() && m.len() >= MIB as u64);
                big || name.contains(".tauminus-part")
            })
            .cloned()
            .collect();
        assert!(left.is_empty(), "left in the temp folder: {left:?}");
        assert_eq!(big_files(&a.scratch.0), ["source"]);
        assert_eq!(big_files(&b.scratch.0), ["target"]);
        // No part file or record is left on either server or here.
        let leftovers = |dir: &Path| {
            std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part"))
                .count()
        };
        assert_eq!(leftovers(&b.scratch.0), 0);
        assert_eq!(
            std::fs::read_dir(a.scratch.path("state")).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn mtime_and_mode_arrive_and_a_0600_file_stays_0600() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 3 * MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        let when = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        std::fs::File::options()
            .write(true)
            .open(a.scratch.path("source"))
            .unwrap()
            .set_modified(when)
            .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        let meta = std::fs::metadata(b.scratch.path("target")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        assert_eq!(meta.modified().unwrap(), when);
        // Over a wider file already there, nothing gets wider than either.
        std::fs::write(b.scratch.path("wide"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("wide"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "wide"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        let meta = std::fs::metadata(b.scratch.path("wide")).unwrap();
        assert_eq!(meta.permissions().mode() & 0o7777, 0o640);
    }

    #[tokio::test]
    async fn an_interrupted_copy_resumes_from_the_destination_part_file() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        let size = 64 * MIB;
        write_pattern(&a.scratch.path("source"), size).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(16 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert!(
            !b.scratch.path("target").exists(),
            "not in place until whole"
        );
        let parts = std::fs::read_dir(&b.scratch.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count();
        assert_eq!(parts, 1, "the part file waits on the destination");
        let planned = TransferJob::Copy(copy_job.clone());
        let plan = b.sftp.resume_plan(&planned).await.unwrap();
        assert!(
            matches!(plan, tauminus_domain::Start::Resume { offset } if offset > 0),
            "{plan:?}"
        );
        let (tx, rx) = progress();
        let moved = copy(&*a.sftp, &*b.sftp, &copy_job, tx, never())
            .await
            .unwrap();
        let resumed = rx.borrow().resumed_from;
        assert!(resumed > 0, "resumed from {resumed}");
        assert_eq!(moved + resumed, size as u64);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_copy_onto_its_own_source_is_refused_and_the_source_is_not_replaced() {
        use std::os::unix::fs::MetadataExt;
        let Some(a) = setup().await else { return };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        let inode = std::fs::metadata(a.scratch.path("source")).unwrap().ino();
        let mut same = job(&a, &a, "source", "source");
        same.to_host = same.from_host.clone();
        let result = copy(&*a.sftp, &*a.sftp, &same, progress().0, never()).await;
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        let after = std::fs::metadata(a.scratch.path("source")).unwrap();
        assert_eq!(after.ino(), inode, "the source file was not replaced");
        assert_eq!(after.len(), 2 * MIB as u64);
    }

    /// Part files named for copies on `dir`.
    fn part_files(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count()
    }

    #[tokio::test]
    async fn a_copy_whose_finish_fails_leaves_no_part_file_when_it_cannot_resume() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 3 * MIB).await;
        // The target is a folder: the bytes arrive, the rename cannot.
        std::fs::create_dir(b.scratch.path("target")).unwrap();
        let mut copy_job = job(&a, &b, "source", "target");
        copy_job.resume = false;
        let result = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        assert!(result.is_err(), "{result:?}");
        assert_eq!(part_files(&b.scratch.0), 0, "no orphan part file");
        assert!(b.scratch.path("target").is_dir());
        assert_eq!(
            std::fs::read_dir(a.scratch.path("state")).unwrap().count(),
            0
        );
    }

    #[tokio::test]
    async fn an_older_owner_cannot_discard_the_part_file_a_newer_one_took() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        let mut newer = job(&a, &b, "source", "target");
        newer.owner = 7;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &newer, tx, cancel)
        })
        .await;
        let mut older = newer.clone();
        older.owner = 5;
        b.sftp.discard(&TransferJob::Copy(older)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 1, "the newer owner's file stays");
        b.sftp.discard(&TransferJob::Copy(newer)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    fn state_entries(a: &Setup) -> usize {
        std::fs::read_dir(a.scratch.path("state")).map_or(0, Iterator::count)
    }

    #[tokio::test]
    async fn the_owner_file_goes_with_the_record_however_a_copy_ends() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        // Complete.
        let mut done = job(&a, &b, "source", "target");
        done.owner = 9;
        copy(&*a.sftp, &*b.sftp, &done, progress().0, never())
            .await
            .unwrap();
        assert_eq!(state_entries(&a), 0, "after a completed copy");
        // The target appears while it runs: Exists at the rename.
        let mut refusing = job(&a, &b, "source", "other");
        refusing.owner = 9;
        refusing.overwrite = false;
        let (tx, mut rx) = progress();
        let target = b.scratch.path("other");
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 8 * MIB as u64).await;
            std::fs::write(target, b"theirs").unwrap();
        });
        let result = copy(&*a.sftp, &*b.sftp, &refusing, tx, never()).await;
        watcher.abort();
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(state_entries(&a), 0, "after the Exists path");
        assert_eq!(part_files(&b.scratch.0), 0);
        // Stopped, with nothing to resume.
        let mut fresh = job(&a, &b, "source", "third");
        fresh.owner = 9;
        fresh.resume = false;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &fresh, tx, cancel)
        })
        .await;
        assert_eq!(state_entries(&a), 0, "after an abort that keeps nothing");
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    #[tokio::test]
    async fn a_resumed_part_file_is_the_resumer_s_and_an_older_owner_cannot_discard_it() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut first = job(&a, &b, "source", "target");
        first.owner = 5;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &first, tx, cancel)
        })
        .await;
        let mut second = first.clone();
        second.owner = 7;
        interrupted(24 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &second, tx, cancel)
        })
        .await;
        b.sftp.discard(&TransferJob::Copy(first)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 1, "the resumer's file stays");
        b.sftp.discard(&TransferJob::Copy(second)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    #[tokio::test]
    async fn a_state_folder_that_cannot_be_written_fails_a_resume_and_the_next_one_works() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        let mut copy_job = job(&a, &b, "source", "target");
        copy_job.owner = 5;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        let state = a.scratch.path("state");
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500)).unwrap();
        let mut again = copy_job.clone();
        again.owner = 6;
        let blocked = copy(&*a.sftp, &*b.sftp, &again, progress().0, never()).await;
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(blocked.is_err(), "{blocked:?}");
        // The failed try left the part file for the one after it.
        let moved = copy(&*a.sftp, &*b.sftp, &again, progress().0, never())
            .await
            .unwrap();
        assert!(moved < 32 * MIB as u64, "resumed, moved {moved}");
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_part_file_left_by_an_earlier_run_is_anyone_s_to_discard() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        // Owner tokens: the run in the high bits, the item id below.
        let shift = tauminus_app::ports::OWNER_ID_BITS;
        let mut earlier = job(&a, &b, "source", "target");
        earlier.owner = (6 << shift) | 9;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &earlier, tx, cancel)
        })
        .await;
        // Same run, another item: refused. Another run: its owner is gone.
        let mut same_run = earlier.clone();
        same_run.owner = (6 << shift) | 3;
        b.sftp.discard(&TransferJob::Copy(same_run)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 1);
        let mut later = earlier.clone();
        later.owner = (7 << shift) | 3;
        b.sftp.discard(&TransferJob::Copy(later)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
    }

    #[tokio::test]
    async fn a_zero_byte_file_still_copies() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        std::fs::write(a.scratch.path("empty"), b"").unwrap();
        let moved = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "empty", "empty"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(moved, 0);
        assert_eq!(std::fs::metadata(b.scratch.path("empty")).unwrap().len(), 0);
    }

    #[tokio::test]
    async fn a_read_only_source_and_a_read_only_destination_keep_their_modes() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        let mode = |dir: &Setup, name: &str| {
            std::fs::metadata(dir.scratch.path(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode(&b, "target"), 0o400);
        // Replacing an existing 0400 file: the narrower of the two.
        std::fs::write(b.scratch.path("old"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("old"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "old"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode(&b, "old"), 0o400);
        assert_eq!(
            sha256(&b.scratch.path("old")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_server_that_refuses_to_set_modes_never_publishes_a_wider_file() {
        use std::os::unix::fs::PermissionsExt;
        let Some(a) = setup().await else { return };
        let Some(b) = setup_with("internal-sftp -P setstat,fsetstat").await else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        // 0400 asked, 0600 is all the server leaves: refused, part kept.
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        let copy_job = job(&a, &b, "source", "target");
        let result = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        let Err(SftpError::Server(why)) = &result else {
            panic!("{result:?}");
        };
        assert!(why.contains("mode"), "{why}");
        assert!(!b.scratch.path("target").exists(), "nothing is published");
        assert_eq!(
            part_files(&b.scratch.0),
            1,
            "the part file waits for a resume"
        );
        // 0644 asked: the file stays 0600, narrower, and is published.
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let mut wide = job(&a, &b, "source", "wide");
        wide.owner = 2;
        copy(&*a.sftp, &*b.sftp, &wide, progress().0, never())
            .await
            .unwrap();
        let mode = std::fs::metadata(b.scratch.path("wide"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
    }

    #[tokio::test]
    async fn a_refused_rename_keeps_the_part_file_and_says_so_while_a_real_conflict_still_ends_exists()
     {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut keeping = job(&a, &b, "source", "target");
        keeping.overwrite = false;
        let (tx, mut rx) = progress();
        let folder = b.scratch.0.clone();
        // The folder turns read-only once the bytes are in: the rename of
        // the part file into place is refused, and nothing is in the way.
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 60 * MIB as u64).await;
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        });
        let result = copy(&*a.sftp, &*b.sftp, &keeping, tx, never()).await;
        watcher.abort();
        std::fs::set_permissions(&b.scratch.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            matches!(&result, Err(SftpError::Server(_))),
            "a refusal is not a conflict: {result:?}"
        );
        assert_eq!(part_files(&b.scratch.0), 1, "the part file is kept");
        assert!(state_entries(&a) > 0, "and its records");
        assert!(!b.scratch.path("target").exists());
        // The next try goes through, and leaves nothing behind.
        copy(&*a.sftp, &*b.sftp, &keeping, progress().0, never())
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(state_entries(&a), 0);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn special_bits_of_the_source_are_not_propagated() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        let mode = std::fs::metadata(b.scratch.path("target"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o755, "no setuid on the copy");
    }

    #[tokio::test]
    async fn a_dropped_open_leaves_no_part_file_and_no_handle_however_far_it_got() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let reader = a.sftp.open_read(&a.remote("source")).await.unwrap();
        let entry = reader.entry().clone();
        let copy_job = job(&a, &b, "source", "target");
        // Drop the open after longer and longer waits: some land before the
        // part file exists, some after it was made and before it was
        // recorded, some after it all.
        for micros in [0_u64, 100, 300, 600, 1000, 2000, 4000, 8000, 20_000] {
            let opening = b.sftp.open_write(&copy_job, &entry);
            // An open that finished in time is the copy's: it ends it.
            if let Ok(Ok(writer)) =
                tokio::time::timeout(Duration::from_micros(micros), opening).await
            {
                writer.abort(false).await;
            }
            // The background cleanup of a guard.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert_eq!(part_files(&b.scratch.0), 0, "after {micros} us");
        }
        reader.close().await;
    }

    #[tokio::test]
    async fn replacing_a_0600_file_keeps_it_0600_and_an_absent_target_gets_the_source_mode() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let mode = |name: &str| {
            std::fs::metadata(b.scratch.path(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        std::fs::write(b.scratch.path("secret"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("secret"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "secret"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("secret"), 0o600, "a 0600 file stays 0600");
        // Confirmed absent: the source's mode, narrowed to what it has.
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "fresh"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("fresh"), 0o644);
    }

    /// Writes the part of an upload for `target` on `b` that stops early,
    /// recorded in `a`'s state folder under host "b".
    async fn interrupted_upload(a: &Setup, b: &Setup, target: &str) {
        let up = Upload {
            local: a.scratch.path("source").into(),
            remote: b.remote(target),
            host: "b".into(),
            destination_login: None,
            overwrite: true,
            state: a.scratch.path("state"),
            resume: true,
            owner: 0,
        };
        interrupted(8 * MIB as u64, |tx, cancel| b.sftp.upload(&up, tx, cancel)).await;
    }

    #[tokio::test]
    async fn a_retry_that_cannot_resume_removes_the_old_part_file_first() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(part_files(&b.scratch.0), 1);
        // The source is saved again: its time differs, so the part cannot
        // be continued.
        std::fs::File::options()
            .write(true)
            .open(a.scratch.path("source"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
            .unwrap();
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(part_files(&b.scratch.0), 1, "the old one went, one is left");
        copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never())
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(state_entries(&a), 0);
        assert_eq!(
            sha256(&b.scratch.path("target")).await,
            sha256(&a.scratch.path("source")).await
        );
    }

    #[tokio::test]
    async fn a_record_of_another_transfer_is_left_alone() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        // An upload to the same target left a part file and a record.
        interrupted_upload(&a, &b, "target").await;
        assert_eq!(part_files(&b.scratch.0), 1);
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(
            part_files(&b.scratch.0),
            2,
            "the other transfer's file stays"
        );
    }

    #[tokio::test]
    async fn a_target_that_appears_during_the_copy_is_never_replaced_by_a_wider_file() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let appear = |b: &Setup, rx: watch::Receiver<TransferProgress>| {
            let target = b.scratch.path("target");
            tokio::spawn(async move {
                let mut rx = rx;
                let _ = rx.wait_for(|p| p.done >= 8 * MIB as u64).await;
                std::fs::write(&target, b"theirs").unwrap();
                std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            })
        };
        // Replacing is allowed: the file that appeared (0600) is replaced
        // by a copy no wider than it.
        let (tx, rx) = progress();
        let watcher = appear(&b, rx);
        let copy_job = job(&a, &b, "source", "target");
        let result = copy(&*a.sftp, &*b.sftp, &copy_job, tx, never()).await;
        watcher.abort();
        if result.is_ok() {
            let mode = std::fs::metadata(b.scratch.path("target"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o7777, 0o600, "never wider than what it replaced");
        }
        // Not replacing: what appeared is untouched.
        std::fs::remove_file(b.scratch.path("target")).ok();
        let mut keeping = job(&a, &b, "source", "target");
        keeping.overwrite = false;
        let (tx, rx) = progress();
        let watcher = appear(&b, rx);
        let result = copy(&*a.sftp, &*b.sftp, &keeping, tx, never()).await;
        watcher.abort();
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(std::fs::read(b.scratch.path("target")).unwrap(), b"theirs");
        assert_eq!(part_files(&b.scratch.0), 0, "the part file went");
    }

    #[tokio::test]
    async fn an_upload_and_a_copy_to_one_target_keep_their_own_part_files_and_records() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        // A failed upload, then a copy to the same destination.
        let up = Upload {
            local: a.scratch.path("source").into(),
            remote: b.remote("target"),
            host: "b".into(),
            destination_login: None,
            overwrite: true,
            state: a.scratch.path("state"),
            resume: true,
            owner: 0,
        };
        interrupted(8 * MIB as u64, |tx, cancel| b.sftp.upload(&up, tx, cancel)).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        assert_eq!(part_files(&b.scratch.0), 2);
        // The upload still resumes from its own part file.
        let (tx, rx) = progress();
        b.sftp.upload(&up, tx, never()).await.unwrap();
        assert!(rx.borrow().resumed_from > 0, "the upload resumed");
        assert_eq!(part_files(&b.scratch.0), 1, "the copy's part file stays");
        // And the copy's own discard finds its part file.
        b.sftp
            .discard(&TransferJob::Copy(copy_job.clone()))
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        // The other way round: the copy resumes, the upload is discarded.
        std::fs::remove_file(b.scratch.path("target")).unwrap();
        interrupted(8 * MIB as u64, |tx, cancel| b.sftp.upload(&up, tx, cancel)).await;
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        b.sftp
            .discard(&TransferJob::Upload(up.clone()))
            .await
            .unwrap();
        assert_eq!(part_files(&b.scratch.0), 1, "only the upload's went");
        let (tx, rx) = progress();
        copy(&*a.sftp, &*b.sftp, &copy_job, tx, never())
            .await
            .unwrap();
        assert!(rx.borrow().resumed_from > 0, "the copy resumed");
    }

    #[tokio::test]
    async fn a_part_file_that_cannot_be_removed_keeps_its_records_until_a_discard_can() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut keeping = job(&a, &b, "source", "target");
        keeping.overwrite = false;
        let (tx, mut rx) = progress();
        let folder = b.scratch.0.clone();
        // The target appears and the folder turns read-only: the lookup
        // finds the target, and the part file cannot be removed.
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 60 * MIB as u64).await;
            std::fs::write(folder.join("target"), b"theirs").unwrap();
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
        });
        let result = copy(&*a.sftp, &*b.sftp, &keeping, tx, never()).await;
        watcher.abort();
        std::fs::set_permissions(&b.scratch.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err(), "{result:?}");
        assert_eq!(part_files(&b.scratch.0), 1, "the part file is still there");
        assert!(state_entries(&a) > 0, "and its records name it");
        b.sftp.discard(&TransferJob::Copy(keeping)).await.unwrap();
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(state_entries(&a), 0);
    }

    #[tokio::test]
    async fn a_symlink_source_replaced_through_a_link_to_its_folder_is_refused() {
        use std::os::unix::fs::symlink;
        let Some(a) = setup().await else { return };
        std::fs::create_dir(a.scratch.path("d")).unwrap();
        std::fs::create_dir(a.scratch.path("e")).unwrap();
        write_pattern(&a.scratch.path("e/real"), MIB).await;
        symlink(a.scratch.path("e/real"), a.scratch.path("d/link")).unwrap();
        symlink(a.scratch.path("d"), a.scratch.path("alias")).unwrap();
        let mut same = job(&a, &a, "d/link", "alias/link");
        same.to_host = same.from_host.clone();
        let result = copy(&*a.sftp, &*a.sftp, &same, progress().0, never()).await;
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(
            std::fs::read_link(a.scratch.path("d/link")).unwrap(),
            a.scratch.path("e/real"),
            "the source link is still a link to its file"
        );
    }

    /// Entries of `dir` left by a swap or a probe.
    fn swap_leftovers(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            // The aside names of a swap and the probe files of the rename
            // check.
            .filter(|n| n.contains(".tauminus-old-") || n.starts_with(".tmp-"))
            .collect()
    }

    #[tokio::test]
    async fn replacing_swaps_the_target_aside_and_leaves_nothing_behind() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 2 * MIB).await;
        let mode = |name: &str| {
            std::fs::metadata(b.scratch.path(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        // A 0644 target replaced by a 0644 source.
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        std::fs::write(b.scratch.path("t644"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("t644"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "t644"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("t644"), 0o644);
        assert_eq!(
            sha256(&b.scratch.path("t644")).await,
            sha256(&a.scratch.path("source")).await
        );
        // A 0400 target keeps 0400.
        std::fs::write(b.scratch.path("t400"), b"old").unwrap();
        std::fs::set_permissions(
            b.scratch.path("t400"),
            std::fs::Permissions::from_mode(0o400),
        )
        .unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "t400"),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(mode("t400"), 0o400);
        // A folder is not replaced.
        std::fs::create_dir(b.scratch.path("folder")).unwrap();
        let result = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "folder"),
            progress().0,
            never(),
        )
        .await;
        assert!(result.is_err(), "{result:?}");
        assert!(b.scratch.path("folder").is_dir());
        assert_eq!(swap_leftovers(&b.scratch.0), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_0600_file_that_appears_is_never_replaced_by_a_wider_one_whoever_wins() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        // A 0644 target is there at the start; before the end a 0600 file
        // takes its place.
        std::fs::write(b.scratch.path("target"), b"first").unwrap();
        std::fs::set_permissions(
            b.scratch.path("target"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let (tx, mut rx) = progress();
        let target = b.scratch.path("target");
        let watcher = tokio::spawn(async move {
            let _ = rx.wait_for(|p| p.done >= 60 * MIB as u64).await;
            let secret = target.with_extension("secret");
            std::fs::write(&secret, b"secret").unwrap();
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::rename(&secret, &target).unwrap();
        });
        let result = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            tx,
            never(),
        )
        .await;
        watcher.abort();
        let mode = std::fs::metadata(b.scratch.path("target"))
            .unwrap()
            .permissions()
            .mode();
        if result.is_ok() {
            assert_eq!(mode & 0o7777, 0o600, "published over a 0600 file: no wider");
        } else {
            assert_eq!(
                std::fs::read(b.scratch.path("target")).unwrap(),
                b"secret",
                "{result:?}"
            );
        }
        assert!(
            swap_leftovers(&b.scratch.0).is_empty() || result.is_err(),
            "a finished copy leaves nothing aside"
        );
    }

    #[tokio::test]
    async fn a_copy_continues_a_part_file_only_with_the_same_logins() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 64 * MIB).await;
        let mut first = job(&a, &b, "source", "target");
        first.from_login = "login-a".into();
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &first, tx, cancel)
        })
        .await;
        // The source login changed: the part file of the other is removed
        // and the copy starts from 0, leaving exactly one part file.
        let mut edited = first.clone();
        edited.from_login = "login-b".into();
        let (tx, rx) = progress();
        let watcher_rx = rx.clone();
        let (stop, cancel) = watch::channel(());
        let stopper = tokio::spawn(async move {
            let mut rx = watcher_rx;
            let _ = rx.wait_for(|p| p.done >= 4 * MIB as u64).await;
            stop.send_replace(());
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let result = copy(&*a.sftp, &*b.sftp, &edited, tx, cancel).await;
        stopper.abort();
        assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
        assert_eq!(rx.borrow().resumed_from, 0, "it started over");
        assert_eq!(part_files(&b.scratch.0), 1, "the old part file went");
        // The same login continues.
        let (tx, rx) = progress();
        copy(&*a.sftp, &*b.sftp, &edited, tx, never())
            .await
            .unwrap();
        assert!(rx.borrow().resumed_from > 0, "the same logins resume");
    }

    /// A copy of `source` to `target` on `b` whose finish is dropped after
    /// `micros`: the swap is cut wherever the time falls.
    async fn cut_finish(a: &Setup, b: &Setup, micros: u64) {
        finish_within(a, b, None, Duration::from_micros(micros)).await;
    }

    /// The same, or a Replace of the `approved` version. Returns what the user
    /// has to know of a finished one.
    async fn finish_within(
        a: &Setup,
        b: &Setup,
        approved: Option<tauminus_app::FileVersion>,
        limit: Duration,
    ) -> Option<String> {
        let copy_job = job(a, b, "source", "target");
        finish_job(a, b, &copy_job, approved, limit).await.1
    }

    /// Copies `source` as `copy_job` says, up to `limit` for its finish. How
    /// that ended, if it did, and what the user has to know. It is a transfer
    /// of the user when it replaces an `approved` version or nothing.
    async fn finish_job(
        a: &Setup,
        b: &Setup,
        copy_job: &HostCopy,
        approved: Option<tauminus_app::FileVersion>,
        limit: Duration,
    ) -> (Option<Result<(), SftpError>>, Option<String>) {
        use tauminus_app::ports::CopyMeta;
        let reader = a.sftp.open_read(&a.remote("source")).await.unwrap();
        let entry = reader.entry().clone();
        let writer = if approved.is_some() || !copy_job.overwrite {
            b.sftp.open_write_interactive(copy_job, &entry, approved)
        } else {
            b.sftp.open_write(copy_job, &entry)
        };
        let writer = writer.await.unwrap();
        let chunk = u64::from(reader.chunk().min(writer.chunk()));
        let mut at = 0;
        while at < entry.size {
            let len = (entry.size - at).min(chunk);
            let data = reader.read(at, u32::try_from(len).unwrap()).await.unwrap();
            // As the copy loop does: fed in order, then written.
            writer.feed(at, &data);
            writer.write(at, data).await.unwrap();
            at += len;
        }
        writer.acked(entry.size);
        let meta = CopyMeta {
            mode: entry.mode,
            modified: entry.modified,
        };
        let finished = tokio::time::timeout(limit, writer.finish(meta)).await.ok();
        reader.close().await;
        // What was in flight reaches the server.
        tokio::time::sleep(Duration::from_millis(300)).await;
        (finished, writer.warning())
    }

    fn aside_files(dir: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-old-"))
            .map(|e| e.path())
            .collect()
    }

    #[tokio::test]
    async fn a_swap_cut_short_is_settled_before_the_next_try_judges_the_target() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        std::fs::set_permissions(
            a.scratch.path("source"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        for micros in [
            0_u64, 300, 600, 1000, 1500, 2000, 3000, 4000, 6000, 9000, 15_000, 40_000,
        ] {
            std::fs::write(b.scratch.path("target"), b"original").unwrap();
            std::fs::set_permissions(
                b.scratch.path("target"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            cut_finish(&a, &b, micros).await;
            // The retry: whatever state the cut left, the original is put
            // back first, so the mode is judged by it and never by an
            // absent path.
            let result = copy(
                &*a.sftp,
                &*b.sftp,
                &job(&a, &b, "source", "target"),
                progress().0,
                never(),
            )
            .await;
            if let Err(SftpError::Server(why)) = &result {
                // The cut left a file at the target that nothing proves is
                // the copy's: the original is kept, never deleted on a
                // guess, and the error names it. Clear it by hand.
                assert!(why.contains(".tauminus-old-"), "after {micros} us: {why}");
                let aside = aside_files(&b.scratch.0);
                assert_eq!(aside.len(), 1, "after {micros} us");
                assert_eq!(std::fs::read(&aside[0]).unwrap(), b"original");
                std::fs::remove_file(&aside[0]).unwrap();
                for entry in std::fs::read_dir(a.scratch.path("state"))
                    .unwrap()
                    .flatten()
                {
                    std::fs::remove_file(entry.path()).unwrap();
                }
                for entry in std::fs::read_dir(&b.scratch.0).unwrap().flatten() {
                    if entry
                        .file_name()
                        .to_string_lossy()
                        .contains(".tauminus-part-")
                    {
                        std::fs::remove_file(entry.path()).unwrap();
                    }
                }
                continue;
            }
            result.unwrap_or_else(|e| panic!("after {micros} us: {e:?}"));
            let mode = std::fs::metadata(b.scratch.path("target"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(
                mode & 0o7777,
                0o600,
                "never wider than the original, after {micros} us"
            );
            assert_eq!(
                sha256(&b.scratch.path("target")).await,
                sha256(&a.scratch.path("source")).await,
                "{micros} us"
            );
            assert_eq!(
                aside_files(&b.scratch.0),
                Vec::<std::path::PathBuf>::new(),
                "after {micros} us"
            );
            assert_eq!(part_files(&b.scratch.0), 0, "after {micros} us");
            assert_eq!(
                state_entries(&a),
                0,
                "the swap record is cleared, after {micros} us"
            );
        }
    }

    #[tokio::test]
    async fn a_foreign_file_at_the_target_of_a_cut_swap_is_never_replaced() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((aside, record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        // A foreign file takes the empty target; the part file still waits.
        std::fs::write(b.scratch.path("target"), b"foreign").unwrap();
        let recovery = tauminus_ssh::read_remote_swap_info(&record, &[])
            .unwrap()
            .unwrap();
        assert!(!recovery.published);
        assert_eq!(recovery.host.as_deref(), Some("b"));
        assert_eq!(recovery.destination, b.remote("target"));
        assert_eq!(Path::new(&recovery.original), aside);
        assert_eq!(std::fs::read(&recovery.original).unwrap(), b"original");
        assert_eq!(std::fs::read(&recovery.destination).unwrap(), b"foreign");
        let result = copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", "target"),
            progress().0,
            never(),
        )
        .await;
        let Err(SftpError::Server(why)) = &result else {
            panic!("{result:?}");
        };
        assert!(why.contains(".tauminus-old-"), "names the original: {why}");
        assert_eq!(std::fs::read(b.scratch.path("target")).unwrap(), b"foreign");
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
    }

    fn swap_files(a: &Setup) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(a.scratch.path("state"))
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "swap"))
            .collect()
    }

    /// Cuts a swap until the original is aside and the target empty, with
    /// its record in the state folder. Returns the aside file and the record.
    async fn cut_to_aside(
        a: &Setup,
        b: &Setup,
    ) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        for micros in (0..80).map(|n| n * 300) {
            std::fs::write(b.scratch.path("target"), b"original").unwrap();
            std::fs::set_permissions(
                b.scratch.path("target"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            cut_finish(a, b, micros).await;
            let aside = aside_files(&b.scratch.0);
            let record = swap_files(a);
            if aside.len() == 1 && !b.scratch.path("target").exists() && record.len() == 1 {
                return Some((aside[0].clone(), record[0].clone()));
            }
            // Not the state wanted: settle it and try the next delay.
            let _ = copy(
                &*a.sftp,
                &*b.sftp,
                &job(a, b, "source", "target"),
                progress().0,
                never(),
            )
            .await;
            for entry in std::fs::read_dir(&b.scratch.0).unwrap().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.contains(".tauminus-part-") || name.contains(".tauminus-old-") {
                    std::fs::remove_file(entry.path()).ok();
                }
            }
            for entry in std::fs::read_dir(a.scratch.path("state"))
                .unwrap()
                .flatten()
            {
                std::fs::remove_file(entry.path()).ok();
            }
        }
        None
    }

    /// Everything in `dir`, with contents, to see that nothing changed.
    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut all: Vec<(String, Vec<u8>)> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().is_file())
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                // The scratch folder also holds the sshd's own files.
                name == "target" || name.contains(".tauminus-") || name.starts_with(".tmp-")
            })
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    std::fs::read(e.path()).unwrap_or_default(),
                )
            })
            .collect();
        all.sort();
        all
    }

    #[tokio::test]
    async fn a_swap_record_that_cannot_be_trusted_stops_the_copy_before_the_target_is_touched() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((aside, record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        let good = std::fs::read(&record).unwrap();
        let before = snapshot(&b.scratch.0);
        let broken: [(&str, Vec<u8>); 4] = [
            ("truncated", b"tauminus-swap 2\nmo".to_vec()),
            (
                "unknown version",
                b"tauminus-swap 9\nmoved\n00\n00\n00\n".to_vec(),
            ),
            ("extra fields", [good.clone(), b"00\n".to_vec()].concat()),
            ("empty", Vec::new()),
        ];
        let try_copy = || async {
            copy(
                &*a.sftp,
                &*b.sftp,
                &job(&a, &b, "source", "target"),
                progress().0,
                never(),
            )
            .await
        };
        for (what, bytes) in broken {
            std::fs::write(&record, &bytes).unwrap();
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
            let result = try_copy().await;
            let Err(SftpError::Server(why)) = &result else {
                panic!("{what}: {result:?}");
            };
            assert!(why.contains("replacement"), "{what}: {why}");
            assert_eq!(
                snapshot(&b.scratch.0),
                before,
                "{what}: nothing at the target changed"
            );
            assert_eq!(
                std::fs::read(&record).unwrap(),
                bytes,
                "{what}: kept as it was"
            );
        }
        // Unreadable.
        std::fs::write(&record, &good).unwrap();
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = try_copy().await;
        std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(&result, Err(SftpError::Server(_))), "{result:?}");
        assert_eq!(
            snapshot(&b.scratch.0),
            before,
            "unreadable: nothing changed"
        );
        // A good record is settled: the original goes back, then the copy.
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        try_copy().await.unwrap();
        let mode = std::fs::metadata(b.scratch.path("target"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o7777, 0o600);
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
        assert_eq!(swap_files(&a), Vec::<std::path::PathBuf>::new());
    }

    /// A disk of the host may not be mounted yet after a restart.
    #[tokio::test]
    async fn a_missing_folder_does_not_settle_a_cut_swap() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((aside, record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        let copy_job = job(&a, &b, "source", "target");
        let away = b.scratch.0.with_extension("away");
        std::fs::rename(&b.scratch.0, &away).unwrap();
        let retry = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never())
            .await
            .map(drop);
        let discard = b.sftp.discard(&TransferJob::Copy(copy_job.clone())).await;
        std::fs::rename(&away, &b.scratch.0).unwrap();
        let name = aside.file_name().unwrap().to_str().unwrap();
        for result in [retry, discard] {
            assert!(
                matches!(&result, Err(SftpError::Server(why)) if why.contains(name)),
                "{result:?}"
            );
        }
        assert!(record.exists());
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        // With the folder back, the original goes back, and then the copy.
        copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never())
            .await
            .unwrap();
        assert!(!aside.exists());
        assert!(!record.exists());
    }

    #[tokio::test]
    async fn a_foreign_file_and_a_removed_part_never_get_the_original_deleted() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        // (1) the original is aside.
        let Some((aside, record)) = cut_to_aside(&a, &b).await else {
            panic!("no delay cut the swap between its two renames");
        };
        // (2) a foreign file appears at the target.
        std::fs::write(b.scratch.path("target"), b"foreign").unwrap();
        // (3) the publish failed and the abort removed the part file.
        for entry in std::fs::read_dir(&b.scratch.0).unwrap().flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .contains(".tauminus-part-")
            {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        // (4) a retry and a discard: neither deletes the original.
        let copy_job = job(&a, &b, "source", "target");
        let retry = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        let Err(SftpError::Server(why)) = &retry else {
            panic!("{retry:?}");
        };
        assert!(why.contains(".tauminus-old-"), "{why}");
        let discarded = b.sftp.discard(&TransferJob::Copy(copy_job)).await;
        assert!(discarded.is_err(), "{discarded:?}");
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        assert_eq!(std::fs::read(b.scratch.path("target")).unwrap(), b"foreign");
        assert!(record.exists(), "the record stays");
    }

    /// Replaces `target` on `b` and loses the link right before the original
    /// is deleted. Returns the file kept aside, and the record at that moment
    /// with its path: what an app that ends there leaves behind.
    async fn cut_before_the_removal(
        a: &Setup,
        b: &Setup,
    ) -> (std::path::PathBuf, (std::path::PathBuf, Vec<u8>)) {
        std::fs::write(b.scratch.path("target"), b"original").unwrap();
        let taken = Arc::new(std::sync::Mutex::new(None));
        let _hook = {
            let (taken, state, sshd) = (Arc::clone(&taken), a.scratch.path("state"), b.sshd.pid());
            tauminus_ssh::testing::before_swap_ends(&b.remote("target"), move || {
                let record = left_in(&state, ".swap").remove(0);
                let bytes = std::fs::read(&record).unwrap();
                *taken.lock().unwrap() = Some((record, bytes));
                kill_sessions_of(sshd);
            })
        };
        let note = finish_within(a, b, None, Duration::from_secs(60)).await;
        let note = note.expect("what the user has to know");
        let aside = aside_files(&b.scratch.0);
        assert_eq!(aside.len(), 1, "the original was not deleted");
        let name = aside[0].file_name().unwrap().to_str().unwrap();
        assert!(
            note.contains("could not be deleted") && note.contains(name),
            "{note}"
        );
        assert_eq!(std::fs::read(&aside[0]).unwrap(), b"original");
        assert_eq!(swap_files(a), Vec::<std::path::PathBuf>::new());
        let record = taken.lock().unwrap().take();
        (aside[0].clone(), record.expect("it got that far"))
    }

    /// What happened to the file a replacement left beside its target.
    #[derive(Clone, Copy, Debug)]
    enum Since {
        Nothing,
        /// Saved in place.
        Edited,
        /// Moved away, and another file saved under its name.
        Substituted,
    }

    impl Since {
        const ALL: [Self; 3] = [Self::Nothing, Self::Edited, Self::Substituted];

        fn bytes(self) -> &'static [u8] {
            match self {
                Self::Nothing => b"original",
                Self::Edited => b"edited!!",
                Self::Substituted => b"replaced",
            }
        }

        /// Does it to `aside`, and returns the bytes it holds from then on.
        /// Size and time stay, so nothing but the bytes tells of it.
        fn happens_to(self, aside: &Path) -> &'static [u8] {
            let time = std::fs::metadata(aside).unwrap().modified().unwrap();
            let bytes = self.bytes();
            if matches!(self, Self::Substituted) {
                std::fs::rename(aside, aside.with_file_name("moved-away")).unwrap();
            }
            std::fs::write(aside, bytes).unwrap();
            set_time(aside, time);
            bytes
        }
    }

    /// Two retries, a Replace of the user and a discard name the file at
    /// `aside` and leave it, the target and the record alone. Once the user
    /// gave that file another name, the copy runs, and the file keeps its
    /// bytes.
    async fn no_retry_deletes(
        a: &Setup,
        (b, sftp): (&Setup, &dyn SftpPort),
        (aside, record): (&Path, &Path),
        bytes: &[u8],
        what: &str,
    ) {
        let copy_job = job(a, b, "source", "target");
        let mut replace = upload(a, "source", "unused");
        replace.remote.clone_from(&copy_job.to);
        replace.host.clone_from(&copy_job.to_host);
        replace.destination_login = Some(copy_job.to_login.clone());
        let name = aside.file_name().unwrap().to_str().unwrap();
        let there = || std::fs::read(b.scratch.path("target")).ok();
        let target = there();
        for step in ["first retry", "second retry", "replace", "discard"] {
            let result = match step {
                "discard" => sftp.discard(&TransferJob::Copy(copy_job.clone())).await,
                "replace" => {
                    let approval = tauminus_app::FileVersion::remote(sftp, &replace.remote);
                    let approval = approval.await.unwrap();
                    sftp.upload_interactive(&replace, progress().0, never(), approval)
                        .await
                        .map(drop)
                }
                _ => copy(&*a.sftp, sftp, &copy_job, progress().0, never())
                    .await
                    .map(drop),
            };
            let Err(SftpError::Server(why)) = result else {
                panic!("{what}, {step}: {result:?}");
            };
            let said = if target.is_some() {
                "the new file at"
            } else {
                "where nothing is now"
            };
            assert!(why.contains(said), "{what}, {step}: {why}");
            assert!(why.contains(name), "{what}, {step}: {why}");
            assert_eq!(std::fs::read(aside).unwrap(), bytes, "{what}, {step}");
            assert!(record.exists(), "{what}, {step}");
            assert_eq!(there(), target, "{what}, {step}");
        }
        let mine = aside.with_file_name("mine");
        std::fs::rename(aside, &mine).unwrap();
        copy(&*a.sftp, sftp, &copy_job, progress().0, never())
            .await
            .unwrap_or_else(|error| panic!("{what}: {error:?}"));
        assert_eq!(std::fs::read(&mine).unwrap(), bytes, "{what}");
        assert!(!record.exists(), "{what}");
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
    }

    #[tokio::test]
    async fn no_retry_deletes_the_original_of_a_copy_recorded_as_published() {
        use std::os::unix::fs::PermissionsExt;
        for (since, gone) in Since::ALL
            .into_iter()
            .flat_map(|since| [(since, false), (since, true)])
        {
            let (Some(a), Some(b)) = (setup().await, setup().await) else {
                return;
            };
            write_pattern(&a.scratch.path("source"), MIB).await;
            let (aside, (record, bytes)) = cut_before_the_removal(&a, &b).await;
            // As if the app had ended there.
            std::fs::write(&record, bytes).unwrap();
            std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o600)).unwrap();
            let found = tauminus_ssh::read_remote_swap_info(&record, &[])
                .unwrap()
                .unwrap();
            assert!(found.published);
            assert_eq!(Path::new(&found.original), aside);
            let bytes = since.happens_to(&aside);
            let (_connection, sftp) = b.again().await;
            if gone {
                std::fs::remove_file(b.scratch.path("target")).unwrap();
            }
            let what = format!("published, {since:?}, gone since: {gone}");
            no_retry_deletes(&a, (&b, &*sftp), (&aside, &record), bytes, &what).await;
        }
    }

    /// The app is still there when the link is lost: it says where the
    /// original is, and has no more to do with it.
    #[tokio::test]
    async fn an_original_left_by_a_lost_link_is_never_deleted_later() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let (aside, _) = cut_before_the_removal(&a, &b).await;
        let bytes = Since::Edited.happens_to(&aside);
        let (_connection, sftp) = b.again().await;
        for _ in 0..2 {
            let copy_job = job(&a, &b, "source", "target");
            copy(&*a.sftp, &*sftp, &copy_job, progress().0, never())
                .await
                .unwrap();
            assert_eq!(aside_files(&b.scratch.0), std::slice::from_ref(&aside));
            assert_eq!(std::fs::read(&aside).unwrap(), bytes);
        }
    }

    #[tokio::test]
    async fn approved_replace_needs_only_one_command_channel_beside_sftp() {
        let Some(b) = setup_with_config(vec![
            "Subsystem sftp internal-sftp".into(),
            "MaxSessions 2".into(),
        ])
        .await
        else {
            return;
        };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        b.sftp
            .upload_interactive(&replace, progress().0, never(), approval)
            .await
            .expect("SFTP and one command channel suffice for Replace");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        let kept = aside_files(&b.scratch.0);
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"original");
    }

    #[tokio::test]
    async fn an_approved_replace_rejects_a_changed_receipt_before_capture() {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        let edited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook = {
            let (edited, target) = (Arc::clone(&edited), replace.remote.clone());
            tauminus_ssh::testing::before_approved_move(&replace.remote, move || {
                Since::Edited.happens_to(Path::new(&target));
                edited.store(true, Ordering::SeqCst);
            })
        };
        let result = b
            .sftp
            .upload_interactive(&replace, progress().0, never(), approval)
            .await;
        drop(hook);
        assert!(
            edited.load(Ordering::SeqCst),
            "the approved inode was edited before capture"
        );
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"edited!!");
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
    }

    #[tokio::test]
    async fn nine_pre_capture_conflicts_leave_no_receipts_for_later_replacements() {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        let assert_no_receipts = || {
            for folder in std::fs::read_dir(replace.state.join("sftp-move-requests")).unwrap() {
                assert_eq!(
                    std::fs::read_dir(folder.unwrap().path())
                        .unwrap()
                        .map(Result::unwrap)
                        .filter(|entry| entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(".tauminus-move-v2-"))
                        .count(),
                    0
                );
            }
        };
        for _ in 0..9 {
            std::fs::write(&replace.remote, b"original").unwrap();
            let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
                .await
                .unwrap();
            let hook = {
                let target = replace.remote.clone();
                tauminus_ssh::testing::before_approved_move(&replace.remote, move || {
                    Since::Edited.happens_to(Path::new(&target));
                })
            };
            let result = b
                .sftp
                .upload_interactive(&replace, progress().0, never(), approval)
                .await;
            drop(hook);
            assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
            assert_no_receipts();
        }
        for name in ["target", "another-target"] {
            let mut next = replace.clone();
            next.remote = b.scratch.path(name).to_string_lossy().into_owned();
            std::fs::write(&next.remote, b"original").unwrap();
            let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &next.remote)
                .await
                .unwrap();
            b.sftp
                .upload_interactive(&next, progress().0, never(), approval)
                .await
                .unwrap();
            assert_eq!(std::fs::read(&next.remote).unwrap(), b"replacement");
            assert_no_receipts();
        }
    }

    #[tokio::test]
    async fn renaming_the_approved_target_before_capture_is_a_clean_conflict() {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        let saved = b.scratch.path("editor-saved");
        let hook = {
            let (target, saved) = (replace.remote.clone(), saved.clone());
            tauminus_ssh::testing::before_approved_move(&replace.remote, move || {
                std::fs::rename(&target, &saved).unwrap();
            })
        };
        let result = b
            .sftp
            .upload_interactive(&replace, progress().0, never(), approval)
            .await;
        drop(hook);
        assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
        assert_eq!(std::fs::read(saved).unwrap(), b"original");
        assert!(!Path::new(&replace.remote).exists());
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
        for entry in std::fs::read_dir(&replace.state).unwrap() {
            let path = entry.unwrap().path();
            assert!(
                path.is_dir(),
                "unexpected pending journal: {}",
                path.display()
            );
        }
        assert_eq!(
            std::fs::read_dir(&b.scratch.0)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().contains(".part"))
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn an_approved_replace_does_not_adopt_a_substituted_original() {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        let saved = b.scratch.path("editor-kept-original");
        let hook = {
            let (folder, saved) = (b.scratch.0.clone(), saved.clone());
            tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
                let original = aside_files(&folder).pop().unwrap();
                let metadata = std::fs::metadata(&original).unwrap();
                std::fs::rename(&original, &saved).unwrap();
                std::fs::write(&original, b"foreign!").unwrap();
                std::fs::set_permissions(&original, metadata.permissions()).unwrap();
                std::fs::File::open(&original)
                    .unwrap()
                    .set_modified(metadata.modified().unwrap())
                    .unwrap();
            })
        };
        let result = b
            .sftp
            .upload_interactive(&replace, progress().0, never(), approval)
            .await;
        drop(hook);
        assert!(
            matches!(result, Err(SftpError::PublicationIncomplete(_))),
            "{result:?}"
        );
        assert_eq!(std::fs::read(&saved).unwrap(), b"original");
        let aside = aside_files(&b.scratch.0).pop().unwrap();
        assert_eq!(std::fs::read(&aside).unwrap(), b"foreign!");
        assert!(!Path::new(&replace.remote).exists());
        assert!(
            std::fs::read_dir(&replace.state)
                .unwrap()
                .map(Result::unwrap)
                .any(|entry| entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "swap"))
        );
        let (_connection, again) = b.again().await;
        let retry = again
            .upload_interactive(&replace, progress().0, never(), approval)
            .await;
        assert!(
            matches!(retry, Err(SftpError::PublicationIncomplete(_))),
            "{retry:?}"
        );
        assert!(
            !Path::new(&replace.remote).exists(),
            "recovery must not restore the foreign file"
        );
        assert_eq!(std::fs::read(&aside).unwrap(), b"foreign!");
        let foreign = b.scratch.path("foreign-kept");
        std::fs::rename(&aside, &foreign).unwrap();
        std::fs::rename(&saved, &aside).unwrap();
        again
            .upload_interactive(&replace, progress().0, never(), approval)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        assert_eq!(std::fs::read(foreign).unwrap(), b"foreign!");
        let retained = aside_files(&b.scratch.0);
        assert_eq!(retained.len(), 1);
        assert_eq!(std::fs::read(&retained[0]).unwrap(), b"original");
    }

    #[tokio::test]
    async fn an_approved_replace_keeps_writes_after_its_final_content_check() {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        let edited = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook = {
            let (edited, folder) = (Arc::clone(&edited), b.scratch.0.clone());
            tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
                let aside = aside_files(&folder);
                assert_eq!(aside.len(), 1);
                Since::Edited.happens_to(&aside[0]);
                edited.store(true, Ordering::SeqCst);
            })
        };
        let result = tokio::time::timeout(
            Duration::from_secs(60),
            b.sftp
                .upload_interactive(&replace, progress().0, never(), approval),
        )
        .await
        .expect("the replacement completes its comparison");
        drop(hook);
        assert!(
            edited.load(Ordering::SeqCst),
            "the captured file was edited"
        );
        result.expect("writes after the final comparison stay in the retained original");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        let kept = aside_files(&b.scratch.0);
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"edited!!");
    }

    #[tokio::test]
    async fn an_approved_replace_needs_no_directory_lock_after_capture() {
        use std::io::BufRead as _;
        use std::process::{Child, Command, Stdio};
        struct HeldLock(Option<Child>);
        impl Drop for HeldLock {
            fn drop(&mut self) {
                if let Some(child) = self.0.as_mut() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        let held = Arc::new(std::sync::Mutex::new(HeldLock(None)));
        let hook = {
            let (held, folder) = (Arc::clone(&held), b.scratch.0.clone());
            tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
                let mut child = Command::new("python3").args(["-c",
                    "import fcntl,os,sys,time; fd=os.open(sys.argv[1],os.O_RDONLY|os.O_DIRECTORY); fcntl.flock(fd,fcntl.LOCK_EX); print('locked',flush=True); time.sleep(60)"
                ]).arg(&folder).stdout(Stdio::piped()).spawn().unwrap();
                let output = child.stdout.take().unwrap();
                held.lock().unwrap().0 = Some(child);
                let mut ready = String::new();
                std::io::BufReader::new(output)
                    .read_line(&mut ready)
                    .unwrap();
                assert_eq!(ready.trim(), "locked");
            })
        };
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            b.sftp
                .upload_interactive(&replace, progress().0, never(), approval),
        )
        .await;
        drop(hook);
        assert!(
            held.lock().unwrap().0.is_some(),
            "the folder was locked after capture"
        );
        drop(held);
        result
            .expect("another request's directory lock cannot block publication")
            .expect("the checked native publication succeeds");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        let kept = aside_files(&b.scratch.0);
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"original");
    }

    #[tokio::test]
    async fn an_approved_replace_survives_disconnect_after_capturing_the_original() {
        approved_capture_after_disconnect(false).await;
    }

    #[tokio::test]
    async fn a_new_target_in_the_same_folder_retires_a_known_abandoned_marker() {
        approved_capture_after_disconnect(true).await;
    }

    #[tokio::test]
    async fn a_replace_clears_the_marker_of_a_disconnected_capability_probe() {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let parent = replace.remote.rsplit_once('/').unwrap().0.to_owned();
        let probe = format!("{parent}/.tauminus-probe");
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook = {
            let (cut, sshd) = (Arc::clone(&cut), b.sshd.pid());
            tauminus_ssh::testing::before_file_marker_cleanup(&probe, move || {
                cut.store(true, Ordering::SeqCst);
                kill_sessions_of(sshd);
            })
        };
        assert!(
            b.sftp
                .replacement_supported(
                    &parent,
                    Some(&tauminus_app::ports::SftpMoveMarkers::for_upload(&replace))
                )
                .await
        );
        drop(hook);
        assert!(cut.load(Ordering::SeqCst));
        let markers = || {
            std::fs::read_dir(&b.scratch.0)
                .unwrap()
                .map(Result::unwrap)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".tauminus-move-v2-")
                })
                .count()
        };
        assert_eq!(markers(), 1, "the disconnected probe left its marker");
        let (_connection, sftp) = b.again().await;
        let approval = tauminus_app::FileVersion::remote(sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        sftp.upload_interactive(&replace, progress().0, never(), approval)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        assert_eq!(
            markers(),
            0,
            "the next Replace must retire the known probe marker too"
        );
    }

    /// A host whose shell can turn away the helper's commands by their action,
    /// before they run or, as a system that refuses the rename, after them.
    struct Guarded {
        host: Setup,
        shell: Scratch,
    }

    impl Guarded {
        async fn new() -> Option<Self> {
            Self::with("internal-sftp").await
        }

        async fn with(subsystem: &str) -> Option<Self> {
            use std::os::unix::fs::PermissionsExt as _;
            let shell = Scratch::new("shell");
            let folder = shell.0.display();
            let script = format!(
                r#"#!/bin/sh
if [ -e "{folder}/stderr-action" ]; then
  case " $* " in
    *" $(cat "{folder}/stderr-action") "*)
      printf 'Session ready' >&2
      if [ -e "{folder}/stderr-newline" ]; then printf '\n' >&2; fi
      ;;
  esac
fi
if [ -e "{folder}/occupy-action" ]; then
  case " $* " in
    *" $(cat "{folder}/occupy-action") "*) printf 'occupied during restore' > "$(cat "{folder}/occupy-target")" ;;
  esac
fi
for rule in "{folder}"/refuse "{folder}"/deny "{folder}"/silent; do
  [ -e "$rule" ] || continue
  case " $* " in *" $(cat "$rule") "*) ;; *) continue ;; esac
  echo x >> "{folder}/turned-away"
  case "$rule" in */refuse) exit 1 ;; esac
  echo __TAUMINUS_MOVE_READY__
  head -c 1 > /dev/null
  case "$rule" in */silent) exit 0 ;; esac
  printf '__TAUMINUS_DIR_BEGIN__\nDENIED\n__TAUMINUS_DIR_END__\n'
  exit 0
done
exec /bin/sh "$@"
"#
            );
            std::fs::write(shell.path("sh"), script).unwrap();
            let mode = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(shell.path("sh"), mode).unwrap();
            let host = setup_with_config(vec![
                format!("Subsystem sftp {subsystem}"),
                format!("SetEnv PATH={folder}:/usr/bin:/bin"),
            ])
            .await?;
            Some(Self { host, shell })
        }

        /// Turns `action` away as `rule` says, until [`Self::allow`].
        fn turn_away(&self, rule: &str, action: &str) {
            let hex = data_encoding::HEXLOWER.encode(action.as_bytes());
            std::fs::write(self.shell.path(rule), hex).unwrap();
        }

        fn emit_stderr(&self, action: &str, newline: bool) {
            std::fs::write(
                self.shell.path("stderr-action"),
                data_encoding::HEXLOWER.encode(action.as_bytes()),
            )
            .unwrap();
            if newline {
                std::fs::write(self.shell.path("stderr-newline"), b"").unwrap();
            }
        }

        fn occupy_before(&self, action: &str, target: &str) {
            std::fs::write(
                self.shell.path("occupy-action"),
                data_encoding::HEXLOWER.encode(action.as_bytes()),
            )
            .unwrap();
            std::fs::write(self.shell.path("occupy-target"), target).unwrap();
        }

        /// Runs every command again. Returns how many were turned away.
        fn allow(&self) -> usize {
            for rule in ["refuse", "deny", "silent"] {
                let _ = std::fs::remove_file(self.shell.path(rule));
            }
            let log = self.shell.path("turned-away");
            let count = std::fs::read_to_string(&log).map_or(0, |log| log.lines().count());
            let _ = std::fs::remove_file(log);
            count
        }
    }

    /// The names of move markers in `folder`, or of their receipts below it.
    fn move_markers(folder: &Path) -> Vec<std::path::PathBuf> {
        left_in(folder, "/.tauminus-move-v2-")
    }

    fn move_receipts(state: &Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(state.join("sftp-move-requests"))
            .into_iter()
            .flatten()
            .flat_map(|scope| move_markers(&scope.unwrap().path()))
            .collect()
    }

    fn replace_job(b: &Setup) -> Upload {
        let mut replace = upload(b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        replace
    }

    async fn replace_now(sftp: &dyn SftpPort, replace: &Upload) -> Result<(), SftpError> {
        let approval = tauminus_app::FileVersion::remote(sftp, &replace.remote)
            .await
            .unwrap();
        sftp.upload_interactive(replace, progress().0, never(), approval)
            .await
            .map(drop)
    }

    /// Asks whether Replace works in the folder of `replace`.
    async fn probe(sftp: &dyn SftpPort, replace: &Upload) -> bool {
        let parent = replace.remote.rsplit_once('/').unwrap().0;
        let markers = tauminus_app::ports::SftpMoveMarkers::for_upload(replace);
        sftp.replacement_supported(parent, Some(&markers)).await
    }

    /// A probe on a new connection that is lost before its marker is removed.
    async fn abandon_a_probe(b: &Setup, replace: &Upload) {
        let left = move_markers(&b.scratch.0).len();
        let (_connection, sftp) = b.again().await;
        let parent = replace.remote.rsplit_once('/').unwrap().0;
        let sshd = b.sshd.pid();
        let _hook = tauminus_ssh::testing::before_file_marker_cleanup(
            &format!("{parent}/.tauminus-probe"),
            move || kill_sessions_of(sshd),
        );
        assert!(probe(sftp.as_ref(), replace).await);
        assert_eq!(move_markers(&b.scratch.0).len(), left + 1);
    }

    #[tokio::test]
    async fn one_replace_clears_more_abandoned_markers_than_one_batch() {
        let Some(b) = setup().await else { return };
        let replace = replace_job(&b);
        for _ in 0..9 {
            abandon_a_probe(&b, &replace).await;
        }
        let (_connection, sftp) = b.again().await;
        replace_now(sftp.as_ref(), &replace).await.unwrap();
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        let none = Vec::<std::path::PathBuf>::new();
        assert_eq!(move_markers(&b.scratch.0), none);
        assert_eq!(move_receipts(&replace.state), none);
    }

    #[tokio::test]
    async fn review_one_replace_clears_a_confirmed_marker_with_either_private_creation_mask() {
        use std::os::unix::fs::PermissionsExt as _;

        for mask in [0o077, 0o277] {
            let Some(b) = setup_with(&format!("internal-sftp -u {mask:04o}")).await else {
                return;
            };
            let replace = replace_job(&b);
            abandon_a_probe(&b, &replace).await;
            let marker = move_markers(&b.scratch.0).pop().unwrap();
            let receipt = move_receipts(&replace.state).pop().unwrap();
            assert_eq!(
                std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
                0o600 & !mask
            );

            let unrelated = b
                .scratch
                .path(&format!(".tauminus-move-v2-{}", "e".repeat(32)));
            std::fs::write(&unrelated, b"unrelated user file").unwrap();
            std::fs::set_permissions(&unrelated, std::fs::Permissions::from_mode(0o400)).unwrap();
            let ambiguous = b
                .scratch
                .path(&format!(".tauminus-move-v2-{}", "f".repeat(32)));
            let incomplete = std::fs::read(&marker).unwrap()[..20].to_vec();
            std::fs::write(&ambiguous, &incomplete).unwrap();
            std::fs::set_permissions(&ambiguous, std::fs::Permissions::from_mode(0o400)).unwrap();
            let uncertain_receipt = receipt.with_file_name(ambiguous.file_name().unwrap());
            std::fs::copy(&receipt, &uncertain_receipt).unwrap();

            let (_connection, sftp) = b.again().await;
            replace_now(sftp.as_ref(), &replace).await.unwrap();
            assert!(
                !marker.exists(),
                "mask {mask:04o}: one Replace retires the complete owned marker"
            );
            assert!(
                !receipt.exists(),
                "mask {mask:04o}: its receipt is retired too"
            );
            assert_eq!(std::fs::read(&ambiguous).unwrap(), incomplete);
            assert!(
                uncertain_receipt.exists(),
                "an incomplete read-only marker remains uncertain"
            );
            assert_eq!(std::fs::read(unrelated).unwrap(), b"unrelated user file");
        }
    }

    async fn helper_stderr_is_separate(action: &str, newline: bool) {
        let Some(guarded) = Guarded::new().await else {
            return;
        };
        let b = &guarded.host;
        let replace = replace_job(b);
        guarded.emit_stderr(action, newline);
        if action == "probe-file" {
            assert!(
                probe(b.sftp.as_ref(), &replace).await,
                "helper stderr is not part of its readiness line (newline: {newline})"
            );
        }
        replace_now(b.sftp.as_ref(), &replace)
            .await
            .expect("stderr must not corrupt the publication protocol");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        assert_eq!(aside_files(&b.scratch.0).len(), 1);
    }

    #[tokio::test]
    async fn review_a_probe_ignores_stderr_without_a_newline() {
        helper_stderr_is_separate("probe-file", false).await;
    }

    #[tokio::test]
    async fn review_a_probe_ignores_stderr_with_a_newline() {
        helper_stderr_is_separate("probe-file", true).await;
    }

    #[tokio::test]
    async fn review_publication_ignores_stderr_without_a_newline() {
        helper_stderr_is_separate("publish-file", false).await;
    }

    #[tokio::test]
    async fn review_publication_ignores_stderr_with_a_newline() {
        helper_stderr_is_separate("publish-file", true).await;
    }

    async fn restore_failure_names_both_paths(collision: bool) {
        let Some(guarded) = Guarded::new().await else {
            return;
        };
        let b = &guarded.host;
        let replace = replace_job(b);
        let sshd = b.sshd.pid();
        let hook = tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
            kill_sessions_of(sshd);
        });
        assert!(replace_now(b.sftp.as_ref(), &replace).await.is_err());
        drop(hook);
        let aside = aside_files(&b.scratch.0).pop().unwrap();
        assert_eq!(left_in(&replace.state, ".swap").len(), 1);
        if collision {
            guarded.occupy_before("restore-file", &replace.remote);
        } else {
            guarded.turn_away("refuse", "restore-file");
        }
        let (_connection, sftp) = b.again().await;
        let error = replace_now(sftp.as_ref(), &replace).await.unwrap_err();
        assert!(
            matches!(&error, SftpError::Server(_)),
            "a failed restore is not an ordinary Replace conflict: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains(&replace.remote) && message.contains(&*aside.to_string_lossy()),
            "both recovery paths must be named: {message}"
        );
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        assert_eq!(left_in(&replace.state, ".swap").len(), 1);
        if collision {
            assert_eq!(
                std::fs::read(&replace.remote).unwrap(),
                b"occupied during restore"
            );
        } else {
            assert!(!Path::new(&replace.remote).exists());
        }
    }

    #[tokio::test]
    async fn review_a_restore_collision_names_both_paths_and_keeps_the_journal() {
        restore_failure_names_both_paths(true).await;
    }

    #[tokio::test]
    async fn review_a_refused_restore_names_both_paths_and_keeps_the_journal() {
        restore_failure_names_both_paths(false).await;
    }

    fn deny_marker_while_cancelling(
        b: &Setup,
        cancel: watch::Sender<()>,
    ) -> (
        tauminus_ssh::testing::HookGuard,
        tauminus_ssh::testing::HookGuard,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let reached = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let folder = b.scratch.0.clone();
        let hit = Arc::clone(&reached);
        let before = tauminus_ssh::testing::before_file_marker_open(&folder.to_string_lossy(), {
            let folder = folder.clone();
            move || {
                hit.store(true, Ordering::SeqCst);
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o500)).unwrap();
                let _ = cancel.send(());
            }
        });
        let after = tauminus_ssh::testing::after_file_marker_open(&folder.to_string_lossy(), {
            let folder = folder.clone();
            move || {
                std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
        });
        (before, after, reached)
    }

    #[tokio::test]
    async fn review_cancelling_an_upload_when_marker_open_is_denied_keeps_discard_effective() {
        use std::os::unix::fs::PermissionsExt as _;
        let Some(b) = setup_with("internal-sftp -P hardlink").await else {
            return;
        };
        let mut upload = upload(&b, "incoming", "free");
        upload.overwrite = false;
        upload.destination_login = Some("test-login".into());
        std::fs::write(&upload.local, b"complete staged upload").unwrap();
        let (stop, cancelled) = watch::channel(());
        let (before, after, reached) = deny_marker_while_cancelling(&b, stop);
        let result = b
            .sftp
            .upload_interactive(&upload, progress().0, cancelled, None)
            .await;
        drop((before, after));
        std::fs::set_permissions(&b.scratch.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            reached.load(Ordering::SeqCst),
            "cancellation happened at the marker OPEN"
        );
        assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
        b.sftp
            .discard(&TransferJob::Upload(upload.clone()))
            .await
            .unwrap();
        assert_eq!(
            part_files(&b.scratch.0),
            0,
            "Discard must not report success while the completed stage is orphaned"
        );
        assert_eq!(
            left_in(&upload.state, ".part"),
            Vec::<std::path::PathBuf>::new()
        );
        assert!(!Path::new(&upload.remote).exists());
    }

    #[tokio::test]
    async fn review_cancelling_a_host_copy_when_marker_open_is_denied_keeps_discard_effective() {
        use std::os::unix::fs::PermissionsExt as _;
        use tauminus_app::ports::CopyMeta;
        let (Some(a), Some(b)) = (setup().await, setup_with("internal-sftp -P hardlink").await)
        else {
            return;
        };
        std::fs::write(a.scratch.path("source"), b"complete staged copy").unwrap();
        let mut copy_job = job(&a, &b, "source", "free");
        copy_job.overwrite = false;
        let reader = a.sftp.open_read(&a.remote("source")).await.unwrap();
        let entry = reader.entry().clone();
        let writer = b
            .sftp
            .open_write_interactive(&copy_job, &entry, None)
            .await
            .unwrap();
        let data = std::fs::read(a.scratch.path("source")).unwrap();
        writer.feed(0, &data);
        writer.write(0, data).await.unwrap();
        writer.acked(entry.size);
        let (stop, cancelled) = watch::channel(());
        let (before, after, reached) = deny_marker_while_cancelling(&b, stop);
        let result = writer
            .finish_until(
                CopyMeta {
                    mode: entry.mode,
                    modified: entry.modified,
                },
                Some(cancelled),
            )
            .await;
        drop((before, after));
        std::fs::set_permissions(&b.scratch.0, std::fs::Permissions::from_mode(0o700)).unwrap();
        reader.close().await;
        assert!(reached.load(Ordering::SeqCst));
        assert!(matches!(result, Err(SftpError::Cancelled)), "{result:?}");
        b.sftp
            .discard(&TransferJob::Copy(copy_job.clone()))
            .await
            .unwrap();
        assert_eq!(
            part_files(&b.scratch.0),
            0,
            "Discard must still own the completed copy stage"
        );
        assert_eq!(
            left_in(&copy_job.state, ".part"),
            Vec::<std::path::PathBuf>::new()
        );
        assert!(!Path::new(&copy_job.to).exists());
    }

    #[tokio::test]
    async fn review_upload_retries_after_capability_disconnects_leave_no_extra_stages() {
        let Some(b) = setup_with("internal-sftp -P hardlink").await else {
            return;
        };
        let mut upload = upload(&b, "incoming", "free");
        upload.overwrite = false;
        upload.resume = true;
        upload.destination_login = Some("test-login".into());
        std::fs::write(&upload.local, b"resumable completed upload").unwrap();
        for _ in 0..2 {
            let (_connection, sftp) = b.again().await;
            let sshd = b.sshd.pid();
            let hook =
                tauminus_ssh::testing::before_file_move_capability(&upload.remote, move || {
                    kill_sessions_of(sshd);
                });
            let result = sftp
                .upload_interactive(&upload, progress().0, never(), None)
                .await;
            drop(hook);
            assert_eq!(move_markers(&b.scratch.0), Vec::<std::path::PathBuf>::new());
            assert_eq!(
                move_receipts(&upload.state),
                Vec::<std::path::PathBuf>::new()
            );
            assert!(
                matches!(result, Err(SftpError::Closed)),
                "a confirmed disconnect before dispatch is not an uncertain publication: {result:?}"
            );
        }
        let (_connection, sftp) = b.again().await;
        sftp.upload_interactive(&upload, progress().0, never(), None)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&upload.remote).unwrap(),
            b"resumable completed upload"
        );
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(
            left_in(&upload.state, ".part"),
            Vec::<std::path::PathBuf>::new()
        );
    }

    async fn finish_review_copy(
        a: &Setup,
        to: &dyn SftpPort,
        copy_job: &HostCopy,
    ) -> Result<(), SftpError> {
        use tauminus_app::ports::CopyMeta;
        let reader = a.sftp.open_read(&a.remote("source")).await.unwrap();
        let entry = reader.entry().clone();
        let writer = to.open_write_interactive(copy_job, &entry, None).await?;
        let at = writer.offset();
        if at < entry.size {
            let data = reader
                .read(at, u32::try_from(entry.size - at).unwrap())
                .await
                .unwrap();
            writer.feed(at, &data);
            writer.write(at, data).await.unwrap();
        }
        writer.acked(entry.size);
        let result = writer
            .finish(CopyMeta {
                mode: entry.mode,
                modified: entry.modified,
            })
            .await;
        reader.close().await;
        result
    }

    #[tokio::test]
    async fn review_host_copy_retries_after_capability_disconnects_leave_no_extra_stages() {
        let (Some(a), Some(b)) = (setup().await, setup_with("internal-sftp -P hardlink").await)
        else {
            return;
        };
        std::fs::write(a.scratch.path("source"), b"resumable completed host copy").unwrap();
        let mut copy_job = job(&a, &b, "source", "free");
        copy_job.overwrite = false;
        copy_job.resume = true;
        for _ in 0..2 {
            let (_connection, sftp) = b.again().await;
            let sshd = b.sshd.pid();
            let hook =
                tauminus_ssh::testing::before_file_move_capability(&copy_job.to, move || {
                    kill_sessions_of(sshd);
                });
            let result = finish_review_copy(&a, sftp.as_ref(), &copy_job).await;
            drop(hook);
            assert_eq!(move_markers(&b.scratch.0), Vec::<std::path::PathBuf>::new());
            assert_eq!(
                move_receipts(&copy_job.state),
                Vec::<std::path::PathBuf>::new()
            );
            assert!(matches!(result, Err(SftpError::Closed)), "{result:?}");
        }
        let (_connection, sftp) = b.again().await;
        finish_review_copy(&a, sftp.as_ref(), &copy_job)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&copy_job.to).unwrap(),
            b"resumable completed host copy"
        );
        assert_eq!(part_files(&b.scratch.0), 0);
        assert_eq!(
            left_in(&copy_job.state, ".part"),
            Vec::<std::path::PathBuf>::new()
        );
    }

    /// Where giving a complete stage its free name goes wrong. The server has
    /// no hard links.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Fails {
        /// The state folder cannot be written when publication begins.
        StateShut,
        /// It cannot be listed, so nothing in it can be synced.
        StateUnlisted,
        /// The server refuses the marker and the exclusive create.
        FolderShut,
        /// The same, with the state folder shut as well.
        FolderAndStateShut,
        /// Neither the target folder nor the local receipt pathname is accessible.
        FolderAndStateUnsearchable,
        /// The move is refused and the link lost before the stage is read.
        LostBeforeCopy,
        /// The file is published, and the state folder is shut after that.
        StateShutAfter,
        /// The helper was told to go on and never answered.
        Unanswered,
    }

    impl Fails {
        const ALL: [Self; 8] = [
            Self::StateShut,
            Self::StateUnlisted,
            Self::FolderShut,
            Self::FolderAndStateShut,
            Self::FolderAndStateUnsearchable,
            Self::LostBeforeCopy,
            Self::StateShutAfter,
            Self::Unanswered,
        ];
    }

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// One transfer to a free name, as an upload or a copy between hosts.
    async fn publish_once(
        a: &Setup,
        sftp: &dyn SftpPort,
        job: &TransferJob,
    ) -> Result<Option<String>, SftpError> {
        match job {
            TransferJob::Upload(job) => {
                let mut attempt = tauminus_app::ports::UploadAttempt {
                    interactive: true,
                    ..Default::default()
                };
                sftp.upload_attempt(job, progress().0, never(), &mut attempt)
                    .await
                    .map(|_| attempt.warning)
            }
            TransferJob::Copy(job) => {
                use tauminus_app::ports::CopyMeta;
                let reader = a.sftp.open_read(&job.from).await.unwrap();
                let entry = reader.entry().clone();
                let writer = sftp.open_write_interactive(job, &entry, None).await?;
                let at = writer.offset();
                if at < entry.size {
                    let left = u32::try_from(entry.size - at).unwrap();
                    writer
                        .write(at, reader.read(at, left).await.unwrap())
                        .await?;
                }
                writer.acked(entry.size);
                let meta = CopyMeta {
                    mode: entry.mode,
                    modified: entry.modified,
                };
                let done = writer.finish(meta).await;
                if done.is_err() {
                    writer.abort(job.resume).await;
                }
                done.map(|()| writer.warning())
            }
            TransferJob::Download(_) => unreachable!(),
        }
    }

    async fn unused_publication_reservation(copies: bool, resume: bool, retry: bool) {
        let (Some(a), Some(guarded)) = (
            setup().await,
            Guarded::with("internal-sftp -P hardlink").await,
        ) else {
            return;
        };
        let b = &guarded.host;
        std::fs::write(a.scratch.path("source"), b"complete stage").unwrap();
        let target = b.scratch.path("free");
        let to = target.to_string_lossy().into_owned();
        let job = if copies {
            let mut job = job(&a, b, "source", "free");
            job.overwrite = false;
            job.resume = resume;
            TransferJob::Copy(job)
        } else {
            let mut job = upload(&a, "source", "free");
            job.remote.clone_from(&to);
            job.overwrite = false;
            job.resume = resume;
            job.destination_login = Some("test-login".into());
            TransferJob::Upload(job)
        };
        let records = a.scratch.path("state");
        let kept = b.scratch.path("stage-moved-away");
        let hook = {
            let (records, kept) = (records.clone(), kept.clone());
            tauminus_ssh::testing::before_publication(&to, move || {
                use std::os::unix::fs::OpenOptionsExt as _;
                let record = std::fs::read_dir(&records)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .find(|path| {
                        path.extension()
                            .is_some_and(|extension| extension == "part")
                    })
                    .unwrap();
                let text = std::fs::read_to_string(&record).unwrap();
                let name = data_encoding::HEXLOWER
                    .decode(text.lines().next().unwrap().as_bytes())
                    .unwrap();
                let part = String::from_utf8(name).unwrap();
                let tag = part.rsplit_once('-').unwrap().1;
                let legacy = record.with_extension("publishing");
                std::fs::create_dir_all(&legacy).unwrap();
                drop(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(legacy.join(tag))
                        .unwrap(),
                );
                std::fs::rename(part, &kept).unwrap();
            })
        };
        let _ = publish_once(&a, b.sftp.as_ref(), &job).await;
        drop(hook);
        let published = target.exists();
        let (_connection, fresh) = b.again().await;
        if retry {
            let result = publish_once(&a, fresh.as_ref(), &job).await;
            if published {
                assert!(matches!(result, Err(SftpError::Exists(_))), "{result:?}");
            } else {
                assert!(result.is_ok(), "{result:?}");
            }
        } else {
            let result = fresh.discard(&job).await;
            assert!(result.is_ok(), "{result:?}");
        }
        assert_eq!(std::fs::read(kept).unwrap(), b"complete stage");
        assert_eq!(target.exists(), published || retry);
        if target.exists() {
            assert_eq!(std::fs::read(target).unwrap(), b"complete stage");
        }
        assert_eq!(
            left_in(&b.scratch.0, ".tauminus-part-"),
            Vec::<std::path::PathBuf>::new()
        );
        for suffix in [".part", ".publication"] {
            assert_eq!(left_in(&records, suffix), Vec::<std::path::PathBuf>::new());
        }
    }

    #[tokio::test]
    async fn an_unused_legacy_publication_reservation_never_blocks_retry_or_discard() {
        for copies in [false, true] {
            for resume in [false, true] {
                for retry in [false, true] {
                    unused_publication_reservation(copies, resume, retry).await;
                }
            }
        }
    }

    fn publication_hooks(
        fails: Fails,
        folder: &Path,
        records: &Path,
        target: &str,
        guarded: &Guarded,
    ) -> Vec<tauminus_ssh::testing::HookGuard> {
        use tauminus_ssh::testing;
        let shut = |path: &Path, mode| {
            let path = path.to_owned();
            move || chmod(&path, mode)
        };
        match fails {
            Fails::StateShut => vec![testing::before_publication(target, shut(records, 0o500))],
            Fails::StateUnlisted => vec![testing::before_publication(target, shut(records, 0o300))],
            Fails::FolderShut => {
                vec![testing::before_file_move_capability(
                    target,
                    shut(folder, 0o500),
                )]
            }
            Fails::FolderAndStateShut => {
                let (folder, state) = (shut(folder, 0o500), shut(records, 0o500));
                vec![testing::before_file_move_capability(target, move || {
                    folder();
                    state();
                })]
            }
            Fails::FolderAndStateUnsearchable => {
                let (folder, records) = (shut(folder, 0o500), shut(records, 0o000));
                vec![testing::before_file_move_capability(target, move || {
                    folder();
                    records();
                })]
            }
            Fails::LostBeforeCopy => {
                guarded.turn_away("refuse", "move-file");
                let sshd = guarded.host.sshd.pid();
                vec![testing::before_free_copy(target, move || {
                    kill_sessions_of(sshd);
                })]
            }
            Fails::StateShutAfter => vec![testing::after_publication(target, shut(records, 0o500))],
            Fails::Unanswered => {
                guarded.turn_away("silent", "move-file");
                vec![]
            }
        }
    }

    async fn publication_fails(fails: Fails, copies: bool, resume: bool, retry: bool) {
        let case = format!("{fails:?}, copy {copies}, resume {resume}, retry {retry}");
        let (Some(a), Some(guarded)) = (
            setup().await,
            Guarded::with("internal-sftp -P hardlink").await,
        ) else {
            return;
        };
        let b = &guarded.host;
        // Neither the source nor the state is in the folder that gets shut.
        let folder = b.scratch.path("folder");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(a.scratch.path("source"), b"complete stage").unwrap();
        let records = a.scratch.path("state");
        let target = folder.join("free");
        let to = target.to_string_lossy().into_owned();
        let job = if copies {
            let mut job = job(&a, b, "source", "unused");
            job.to.clone_from(&to);
            job.overwrite = false;
            job.resume = resume;
            TransferJob::Copy(job)
        } else {
            let mut job = upload(&a, "source", "unused");
            job.remote.clone_from(&to);
            job.overwrite = false;
            job.resume = resume;
            job.destination_login = Some("test-login".into());
            TransferJob::Upload(job)
        };
        let hooks = publication_hooks(fails, &folder, &records, &to, &guarded);
        let first = publish_once(&a, b.sftp.as_ref(), &job).await;
        drop(hooks);
        guarded.allow();
        chmod(&records, 0o700);
        chmod(&folder, 0o700);
        let published = matches!(fails, Fails::StateUnlisted | Fails::StateShutAfter);
        assert_eq!(target.exists(), published, "{case}: {first:?}");
        match (&first, fails) {
            (Ok(None), Fails::StateUnlisted) | (Err(SftpError::Closed), Fails::LostBeforeCopy) => {}
            (Ok(Some(why)), Fails::StateShutAfter) => assert!(why.contains(&to), "{case}: {why}"),
            (Err(SftpError::PublicationIncomplete(why)), Fails::Unanswered) => {
                let stage = left_in(&folder, ".tauminus-part-").pop().unwrap();
                assert!(why.contains(&*stage.to_string_lossy()), "{case}: {why}");
                assert_eq!(std::fs::read(stage).unwrap(), b"complete stage", "{case}");
            }
            (Err(SftpError::Server(_) | SftpError::Local(_)), _)
                if !published && fails != Fails::Unanswered => {}
            _ => panic!("{case}: {first:?}"),
        }
        let (_connection, sftp) = b.again().await;
        if fails == Fails::Unanswered {
            // Neither action touches the stage until the user has.
            let stage = left_in(&folder, ".tauminus-part-").pop().unwrap();
            let again = if retry {
                publish_once(&a, sftp.as_ref(), &job).await.map(drop)
            } else {
                sftp.discard(&job).await
            };
            let Err(SftpError::PublicationIncomplete(why)) = again else {
                panic!("{case}: {again:?}");
            };
            assert!(why.contains(&*stage.to_string_lossy()), "{case}: {why}");
            assert_eq!(
                left_in(&folder, ".tauminus-part-"),
                std::slice::from_ref(&stage)
            );
            std::fs::rename(stage, b.scratch.path("moved-by-the-user")).unwrap();
        }
        if retry {
            let again = publish_once(&a, sftp.as_ref(), &job).await;
            if published {
                assert!(
                    matches!(again, Err(SftpError::Exists(_))),
                    "{case}: {again:?}"
                );
            } else {
                assert!(matches!(again, Ok(None)), "{case}: {again:?}");
            }
        } else {
            let discarded = sftp.discard(&job).await;
            assert!(discarded.is_ok(), "{case}: {discarded:?}");
        }
        assert_eq!(target.exists(), published || retry, "{case}");
        if target.exists() {
            assert_eq!(std::fs::read(&target).unwrap(), b"complete stage", "{case}");
        }
        let none = Vec::<std::path::PathBuf>::new();
        assert_eq!(left_in(&folder, ".tauminus-part-"), none, "{case}");
        for kind in [".publication", ".part", ".discards/"] {
            assert_eq!(left_in(&records, kind), none, "{case}");
        }
    }

    async fn every_publication_failure(copies: bool) {
        for fails in Fails::ALL {
            for resume in [false, true] {
                for retry in [false, true] {
                    publication_fails(fails, copies, resume, retry).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn every_failed_publication_of_an_upload_can_be_retried_and_discarded() {
        every_publication_failure(false).await;
    }

    #[tokio::test]
    async fn every_failed_publication_of_a_host_copy_can_be_retried_and_discarded() {
        every_publication_failure(true).await;
    }

    #[tokio::test]
    async fn unpublished_cleanup_survives_a_state_folder_without_search_permission() {
        for copies in [false, true] {
            for resume in [false, true] {
                for retry in [false, true] {
                    publication_fails(Fails::FolderAndStateUnsearchable, copies, resume, retry)
                        .await;
                }
            }
        }
    }

    #[tokio::test]
    async fn a_refused_check_of_the_original_names_both_paths_on_retry_and_discard() {
        let Some(guarded) = Guarded::new().await else {
            return;
        };
        let b = &guarded.host;
        let replace = replace_job(b);
        let sshd = b.sshd.pid();
        let hook = tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
            kill_sessions_of(sshd);
        });
        assert!(replace_now(b.sftp.as_ref(), &replace).await.is_err());
        drop(hook);
        let aside = aside_files(&b.scratch.0).pop().unwrap();
        std::fs::write(&replace.remote, b"new file").unwrap();
        guarded.turn_away("refuse", "verify-original");
        let (_connection, sftp) = b.again().await;
        let retry = replace_now(sftp.as_ref(), &replace).await;
        let discard = sftp.discard(&TransferJob::Upload(replace.clone())).await;
        assert_eq!(guarded.allow(), 2);
        for result in [retry, discard] {
            let Err(SftpError::Server(why)) = result else {
                panic!("{result:?}");
            };
            assert!(why.contains(&*aside.to_string_lossy()), "{why}");
            assert!(why.contains(&format!("to {} ", replace.remote)), "{why}");
        }
        assert_eq!(std::fs::read(&aside).unwrap(), b"original");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"new file");
        assert_eq!(left_in(&replace.state, ".swap").len(), 1);
    }

    /// The backup is another file by the time it is put back, because the
    /// publication was refused.
    #[tokio::test]
    async fn a_restore_that_finds_another_backup_stays_uncertain_and_keeps_the_stage() {
        for (copies, resume) in [(false, false), (false, true), (true, false), (true, true)] {
            let case = format!("copy {copies}, resume {resume}");
            let (Some(a), Some(guarded)) = (setup().await, Guarded::new().await) else {
                return;
            };
            let b = &guarded.host;
            let target = b.scratch.path("target");
            let to = b.remote("target");
            std::fs::write(&target, b"original").unwrap();
            std::fs::write(a.scratch.path("source"), b"replacement").unwrap();
            let approved = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &to)
                .await
                .unwrap();
            guarded.turn_away("refuse", "publish-file");
            let folder = b.scratch.0.clone();
            let real = b.scratch.path("real-original");
            let hook = tauminus_ssh::testing::after_file_moved(&to, move || {
                let aside = aside_files(&folder).pop().unwrap();
                std::fs::rename(&aside, &real).unwrap();
                std::fs::write(&aside, b"foreign!").unwrap();
            });
            let result = if copies {
                use tauminus_app::ports::CopyMeta;
                let mut job = job(&a, b, "source", "target");
                job.resume = resume;
                let reader = a.sftp.open_read(&job.from).await.unwrap();
                let entry = reader.entry().clone();
                let writer = b
                    .sftp
                    .open_write_interactive(&job, &entry, approved)
                    .await
                    .unwrap();
                writer.feed(0, b"replacement");
                writer.write(0, b"replacement".to_vec()).await.unwrap();
                writer.acked(entry.size);
                let meta = CopyMeta {
                    mode: entry.mode,
                    modified: entry.modified,
                };
                let result = writer.finish(meta).await;
                writer.abort(resume).await;
                result
            } else {
                let mut job = upload(&a, "source", "unused");
                job.remote = to.clone();
                job.resume = resume;
                job.destination_login = Some("test-login".into());
                b.sftp
                    .upload_interactive(&job, progress().0, never(), approved)
                    .await
                    .map(drop)
            };
            drop(hook);
            let Err(SftpError::PublicationIncomplete(why)) = result else {
                panic!("{case}: {result:?}");
            };
            let aside = aside_files(&b.scratch.0).pop().unwrap();
            assert!(why.contains(&*aside.to_string_lossy()), "{case}: {why}");
            assert!(why.contains(&format!("for {to} ")), "{case}: {why}");
            assert!(!target.exists(), "{case}");
            assert_eq!(
                std::fs::read(b.scratch.path("real-original")).unwrap(),
                b"original"
            );
            assert_eq!(swap_files(&a).len(), 1, "{case}");
            let stages = left_in(&b.scratch.0, ".tauminus-part-");
            assert_eq!(stages.len(), 1, "{case}");
            assert_eq!(std::fs::read(&stages[0]).unwrap(), b"replacement");
        }
    }

    #[tokio::test]
    async fn a_state_folder_made_by_a_failed_setup_does_not_open_a_marker_later() {
        let Some(b) = setup().await else { return };
        let mut replace = replace_job(&b);
        // An existing folder that can be written and not listed.
        let parent = b.scratch.path("config");
        std::fs::create_dir(&parent).unwrap();
        replace.state = parent.join("app/transfers");
        chmod(&parent, 0o300);
        let opened = Arc::new(AtomicU64::new(0));
        let hook = {
            let opened = Arc::clone(&opened);
            tauminus_ssh::testing::before_file_marker_open(
                &b.scratch.0.to_string_lossy(),
                move || {
                    opened.fetch_add(1, Ordering::SeqCst);
                },
            )
        };
        let supported = [
            probe(b.sftp.as_ref(), &replace).await,
            probe(b.sftp.as_ref(), &replace).await,
        ];
        let unsynced = opened.load(Ordering::SeqCst);
        chmod(&parent, 0o700);
        assert_eq!((supported, unsynced), ([false, false], 0));
        assert!(probe(b.sftp.as_ref(), &replace).await);
        drop(hook);
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn review_failed_receipt_setup_never_opens_a_marker_or_leaves_cleanup_work() {
        use std::os::unix::fs::PermissionsExt as _;
        let Some(guarded) = Guarded::new().await else {
            return;
        };
        let b = &guarded.host;
        let replace = replace_job(b);
        let receipts = replace.state.join("sftp-move-requests");
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o300)).unwrap();
        let opened = Arc::new(AtomicU64::new(0));
        let hook =
            tauminus_ssh::testing::before_file_marker_open(&b.scratch.0.to_string_lossy(), {
                let opened = Arc::clone(&opened);
                move || {
                    opened.fetch_add(1, Ordering::SeqCst);
                }
            });
        let first = probe(b.sftp.as_ref(), &replace).await;
        let second = probe(b.sftp.as_ref(), &replace).await;
        drop(hook);
        std::fs::set_permissions(&receipts, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            !first && !second,
            "both setup attempts must fail until directory sync works"
        );
        assert_eq!(
            opened.load(Ordering::SeqCst),
            0,
            "neither failed setup may issue marker OPEN"
        );
        assert_eq!(
            move_receipts(&replace.state),
            Vec::<std::path::PathBuf>::new()
        );
        guarded.turn_away("refuse", "clean-file-markers");
        let (_connection, sftp) = b.again().await;
        replace_now(sftp.as_ref(), &replace).await.unwrap();
        assert_eq!(
            guarded.allow(),
            0,
            "no failed-setup receipt requires remote cleanup"
        );
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
    }

    #[tokio::test]
    async fn refused_commands_leave_no_receipts_to_hide_an_abandoned_marker() {
        use std::os::unix::fs::PermissionsExt as _;
        let Some(guarded) = Guarded::new().await else {
            return;
        };
        let b = &guarded.host;
        let replace = replace_job(b);
        let none = Vec::<std::path::PathBuf>::new();
        guarded.turn_away("refuse", "probe-file");
        for _ in 0..64 {
            assert!(!probe(b.sftp.as_ref(), &replace).await);
        }
        assert_eq!(guarded.allow(), 64);
        assert_eq!(move_receipts(&replace.state), none);
        // The server answers that it did not create this one either.
        let mode = std::fs::Permissions::from_mode;
        std::fs::set_permissions(&b.scratch.0, mode(0o500)).unwrap();
        let supported = probe(b.sftp.as_ref(), &replace).await;
        std::fs::set_permissions(&b.scratch.0, mode(0o700)).unwrap();
        assert!(!supported);
        assert_eq!(move_receipts(&replace.state), none);
        abandon_a_probe(b, &replace).await;
        let (_connection, sftp) = b.again().await;
        replace_now(sftp.as_ref(), &replace).await.unwrap();
        assert_eq!(move_markers(&b.scratch.0), none);
        assert_eq!(move_receipts(&replace.state), none);
    }

    #[tokio::test]
    async fn a_command_refused_before_capture_leaves_nothing_to_recover() {
        for (rule, action) in [
            ("refuse", "clean-file-markers"),
            ("refuse", "move-file"),
            ("deny", "move-file"),
        ] {
            let Some(guarded) = Guarded::new().await else {
                return;
            };
            let b = &guarded.host;
            let replace = replace_job(b);
            let none = Vec::<std::path::PathBuf>::new();
            abandon_a_probe(b, &replace).await;
            let (_connection, sftp) = b.again().await;
            guarded.turn_away(rule, action);
            let refused = replace_now(sftp.as_ref(), &replace).await;
            assert_eq!(guarded.allow(), 1, "{rule} {action}");
            assert!(refused.is_err(), "{rule} {action}");
            assert_eq!(std::fs::read(&replace.remote).unwrap(), b"original");
            assert_eq!(aside_files(&b.scratch.0), none, "{rule} {action}");
            assert_eq!(left_in(&replace.state, ".swap"), none, "{rule} {action}");
            replace_now(sftp.as_ref(), &replace).await.unwrap();
            assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
            let kept = aside_files(&b.scratch.0);
            assert_eq!(kept.len(), 1, "{rule} {action}");
            assert_eq!(std::fs::read(&kept[0]).unwrap(), b"original");
            assert_eq!(move_markers(&b.scratch.0), none, "{rule} {action}");
        }
    }

    /// Nothing but the folder of the move receipts is read-only.
    fn shut_the_receipts(state: &Path) {
        use std::os::unix::fs::PermissionsExt as _;
        let receipts = state.join("sftp-move-requests");
        std::fs::create_dir_all(&receipts).unwrap();
        std::fs::set_permissions(receipts, std::fs::Permissions::from_mode(0o500)).unwrap();
    }

    #[tokio::test]
    async fn an_upload_to_a_free_name_needs_no_move_receipt() {
        let Some(b) = setup_with("internal-sftp -P hardlink").await else {
            return;
        };
        let mut job = upload(&b, "incoming", "free");
        job.destination_login = Some("test-login".into());
        job.overwrite = false;
        std::fs::write(&job.local, b"uploaded").unwrap();
        shut_the_receipts(&job.state);
        b.sftp
            .upload_interactive(&job, progress().0, never(), None)
            .await
            .expect("one attempt publishes");
        assert_eq!(std::fs::read(&job.remote).unwrap(), b"uploaded");
        let none = Vec::<std::path::PathBuf>::new();
        assert_eq!(left_in(&b.scratch.0, ".part"), none);
        std::fs::write(&job.remote, b"occupied").unwrap();
        let retry = b
            .sftp
            .upload_interactive(&job, progress().0, never(), None)
            .await;
        assert!(matches!(retry, Err(SftpError::Exists(_))), "{retry:?}");
        assert_eq!(std::fs::read(&job.remote).unwrap(), b"occupied");
        assert_eq!(left_in(&b.scratch.0, ".part"), none);
        assert_eq!(move_markers(&b.scratch.0), none);
    }

    #[tokio::test]
    async fn a_copy_between_hosts_to_a_free_name_needs_no_move_receipt() {
        let (Some(a), Some(b)) = (setup().await, setup_with("internal-sftp -P hardlink").await)
        else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let mut copy_job = job(&a, &b, "source", "target");
        copy_job.overwrite = false;
        std::fs::create_dir_all(&copy_job.state).unwrap();
        shut_the_receipts(&copy_job.state);
        let limit = Duration::from_secs(60);
        let finished = finish_job(&a, &b, &copy_job, None, limit).await;
        assert!(matches!(finished, (Some(Ok(())), _)), "{finished:?}");
        let target = b.scratch.path("target");
        let source = sha256(&a.scratch.path("source")).await;
        assert_eq!(sha256(&target).await, source);
        let none = Vec::<std::path::PathBuf>::new();
        assert_eq!(left_in(&b.scratch.0, ".part"), none);
        std::fs::write(&target, b"occupied").unwrap();
        let entry = a.sftp.open_read(&a.remote("source")).await.unwrap();
        let retry = b
            .sftp
            .open_write_interactive(&copy_job, entry.entry(), None)
            .await;
        assert!(matches!(retry, Err(SftpError::Exists(_))));
        assert_eq!(std::fs::read(&target).unwrap(), b"occupied");
        assert_eq!(left_in(&b.scratch.0, ".part"), none);
    }

    #[tokio::test]
    async fn an_unverified_backup_is_reported_beside_its_target() {
        let Some(b) = setup().await else { return };
        let replace = replace_job(&b);
        let hook = {
            let sshd = b.sshd.pid();
            tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
                kill_sessions_of(sshd);
            })
        };
        assert!(replace_now(b.sftp.as_ref(), &replace).await.is_err());
        drop(hook);
        assert_eq!(left_in(&replace.state, ".swap").len(), 1);
        let aside = aside_files(&b.scratch.0).pop().unwrap();
        std::fs::rename(&aside, b.scratch.path("real-original")).unwrap();
        std::fs::write(&aside, b"foreign!").unwrap();
        std::fs::write(&replace.remote, b"new file").unwrap();
        let (_connection, sftp) = b.again().await;
        let Err(SftpError::PublicationIncomplete(why)) = replace_now(sftp.as_ref(), &replace).await
        else {
            panic!("a substituted backup is not verified");
        };
        let named = format!(
            "recorded for {} could not be verified at {}.",
            replace.remote,
            aside.display()
        );
        assert!(why.contains(&named), "{why}");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"new file");
        assert_eq!(std::fs::read(&aside).unwrap(), b"foreign!");
        assert_eq!(left_in(&replace.state, ".swap").len(), 1);
    }

    async fn replace_another_file_after_cut(
        b: &Setup,
        sftp: &dyn SftpPort,
        replace: &Upload,
        original: &Path,
    ) {
        let mut other = upload(b, "other-incoming", "other-target");
        other.destination_login = replace.destination_login.clone();
        std::fs::write(&other.local, b"another replacement").unwrap();
        std::fs::write(&other.remote, b"other original").unwrap();
        let other_approval = tauminus_app::FileVersion::remote(sftp, &other.remote)
            .await
            .unwrap();
        sftp.upload_interactive(&other, progress().0, never(), other_approval)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(&other.remote).unwrap(),
            b"another replacement"
        );
        assert!(
            !Path::new(&replace.remote).exists(),
            "the unrelated interrupted swap stays recoverable"
        );
        assert_eq!(std::fs::read(original).unwrap(), b"original");
        assert_eq!(left_in(&replace.state, ".swap").len(), 1);
        assert!(
            std::fs::read_dir(&b.scratch.0).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tauminus-move-v2-")
            }),
            "Replace of a different file clears the known abandoned marker"
        );
    }

    #[tokio::test]
    async fn a_replace_clears_the_marker_of_a_disconnected_publication() {
        disconnected_final_move_marker(false).await;
    }

    #[tokio::test]
    async fn a_replace_clears_the_marker_of_a_disconnected_restore() {
        disconnected_final_move_marker(true).await;
    }

    async fn disconnected_final_move_marker(restoring: bool) {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        let (_connection, sftp) = if restoring {
            let sshd = b.sshd.pid();
            let capture_cut = tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
                kill_sessions_of(sshd);
            });
            assert!(
                b.sftp
                    .upload_interactive(&replace, progress().0, never(), approval)
                    .await
                    .is_err()
            );
            drop(capture_cut);
            assert!(!Path::new(&replace.remote).exists());
            b.again().await
        } else {
            b.again().await
        };
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook = {
            let (cut, sshd) = (Arc::clone(&cut), b.sshd.pid());
            tauminus_ssh::testing::before_file_marker_cleanup(&replace.remote, move || {
                cut.store(true, Ordering::SeqCst);
                kill_sessions_of(sshd);
            })
        };
        let _result = tokio::time::timeout(
            Duration::from_secs(60),
            sftp.upload_interactive(&replace, progress().0, never(), approval),
        )
        .await
        .expect("the disconnected move stops");
        drop(hook);
        assert!(
            cut.load(Ordering::SeqCst),
            "the final move ran before the cut"
        );
        assert_eq!(
            std::fs::read(&replace.remote).unwrap(),
            if restoring {
                &b"original"[..]
            } else {
                &b"replacement"[..]
            }
        );
        let marker_count = || {
            std::fs::read_dir(&b.scratch.0)
                .unwrap()
                .map(Result::unwrap)
                .filter(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(".tauminus-move-v2-")
                })
                .count()
        };
        assert!(marker_count() >= 1, "the disconnected move left a marker");
        let (_next_connection, next) = b.again().await;
        let mut other = upload(&b, "other-incoming", "other-target");
        other.destination_login = replace.destination_login.clone();
        std::fs::write(&other.local, b"other replacement").unwrap();
        std::fs::write(&other.remote, b"other original").unwrap();
        let other_approval = tauminus_app::FileVersion::remote(next.as_ref(), &other.remote)
            .await
            .unwrap();
        next.upload_interactive(&other, progress().0, never(), other_approval)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&other.remote).unwrap(), b"other replacement");
        assert_eq!(
            marker_count(),
            0,
            "the next Replace clears every owned abandoned phase"
        );
        assert_eq!(
            std::fs::read(&replace.remote).unwrap(),
            if restoring {
                &b"original"[..]
            } else {
                &b"replacement"[..]
            }
        );
    }

    async fn approved_capture_after_disconnect(replace_other: bool) {
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::write(&replace.local, b"replacement").unwrap();
        std::fs::write(&replace.remote, b"original").unwrap();
        let approval = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote)
            .await
            .unwrap();
        let captured = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook = {
            let (captured, folder, sshd) =
                (Arc::clone(&captured), b.scratch.0.clone(), b.sshd.pid());
            tauminus_ssh::testing::after_file_moved(&replace.remote, move || {
                assert!(
                    !folder.join("target").exists(),
                    "publication has not happened"
                );
                let aside = aside_files(&folder);
                assert_eq!(aside.len(), 1);
                assert_eq!(std::fs::read(&aside[0]).unwrap(), b"original");
                captured.store(true, Ordering::SeqCst);
                kill_sessions_of(sshd);
            })
        };
        let cut = tokio::time::timeout(
            Duration::from_secs(60),
            b.sftp
                .upload_interactive(&replace, progress().0, never(), approval),
        )
        .await
        .expect("the disconnected upload stops");
        drop(hook);
        assert!(captured.load(Ordering::SeqCst), "the original was captured");
        assert!(cut.is_err(), "{cut:?}");
        assert!(!Path::new(&replace.remote).exists());
        let aside = aside_files(&b.scratch.0);
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::read(&aside[0]).unwrap(), b"original");
        assert_eq!(left_in(&replace.state, ".swap").len(), 1);
        assert!(
            std::fs::read_dir(&b.scratch.0).unwrap().any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tauminus-move-v2-")
            }),
            "the interrupted request left a namespace marker"
        );
        let (_connection, sftp) = b.again().await;
        if replace_other {
            replace_another_file_after_cut(&b, sftp.as_ref(), &replace, &aside[0]).await;
        }
        sftp.upload_interactive(&replace, progress().0, never(), approval)
            .await
            .expect("reconnection settles the capture before publishing");
        assert_eq!(std::fs::read(&replace.remote).unwrap(), b"replacement");
        let kept = aside_files(&b.scratch.0);
        let mut actual: Vec<Vec<u8>> = kept
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();
        actual.sort();
        let mut expected = vec![b"original".to_vec()];
        if replace_other {
            expected.push(b"other original".to_vec());
        }
        expected.sort();
        assert_eq!(actual, expected);
        assert_eq!(
            left_in(&replace.state, ".swap"),
            Vec::<std::path::PathBuf>::new()
        );
        assert!(
            std::fs::read_dir(&b.scratch.0).unwrap().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tauminus-move-v2-")
            }),
            "the next replacement clears abandoned namespace markers"
        );
    }

    /// A Replace of the user never deletes the file it replaced. A program may
    /// save to it, or save another one under its name, until the very end, with
    /// the connection still up.
    #[tokio::test]
    async fn replace_leaves_the_file_it_replaced_and_what_was_saved_there() {
        use std::os::unix::fs::PermissionsExt as _;
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::create_dir_all(&replace.state).unwrap();
        let mode = std::fs::Permissions::from_mode;
        let mut left = Vec::new();
        // The record of the swap stays when it cannot be removed, or when the app
        // is gone before that.
        for (since, record_stays) in Since::ALL
            .into_iter()
            .flat_map(|since| [(since, false), (since, true)])
        {
            let what = format!("{since:?}, the record stays: {record_stays}");
            std::fs::write(&replace.local, &what).unwrap();
            std::fs::write(&replace.remote, b"original").unwrap();
            let approval = || tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote);
            let mut attempt = tauminus_app::ports::UploadAttempt {
                interactive: true,
                approval: approval().await.unwrap(),
                ..Default::default()
            };
            let saved = Arc::new(std::sync::Mutex::new(None));
            let hook = {
                let (saved, before) = (Arc::clone(&saved), left.clone());
                let (folder, state) = (b.scratch.0.clone(), replace.state.clone());
                tauminus_ssh::testing::before_swap_ends(&replace.remote, move || {
                    let mut aside = aside_files(&folder);
                    aside.retain(|file| !before.iter().any(|(old, _)| old == file));
                    let aside = aside.remove(0);
                    let bytes = since.happens_to(&aside);
                    *saved.lock().unwrap() = Some((aside, bytes));
                    if record_stays {
                        std::fs::set_permissions(&state, mode(0o500)).unwrap();
                    }
                })
            };
            let replaced = b
                .sftp
                .upload_attempt(&replace, progress().0, never(), &mut attempt)
                .await;
            drop(hook);
            std::fs::set_permissions(&replace.state, mode(0o700)).unwrap();
            replaced.unwrap_or_else(|error| panic!("{what}: {error:?}"));
            let there = || std::fs::read_to_string(&replace.remote).unwrap();
            assert_eq!(there(), what);
            let (aside, bytes) = saved.lock().unwrap().take().expect("it got that far");
            assert_eq!(std::fs::read(&aside).unwrap(), bytes, "{what}");
            if matches!(since, Since::Substituted) {
                let moved = std::fs::read(b.scratch.path("moved-away")).unwrap();
                assert_eq!(moved, b"original", "{what}");
            }
            let name = aside.file_name().unwrap().to_str().unwrap().to_owned();
            let warning = attempt.warning.unwrap();
            assert!(warning.contains(&name), "{what}: {warning}");

            assert_eq!(
                left_in(&replace.state, ".swap").len(),
                usize::from(record_stays)
            );
            if record_stays {
                for _ in 0..2 {
                    let approval = approval().await.unwrap();
                    let again = b
                        .sftp
                        .upload_interactive(&replace, progress().0, never(), approval)
                        .await;
                    let reason = match (again, since) {
                        (Err(SftpError::PublicationIncomplete(reason)), Since::Substituted) => {
                            assert!(reason.contains("could not be verified"), "{what}: {reason}");
                            reason
                        }
                        (Err(SftpError::Server(reason)), Since::Nothing | Since::Edited) => {
                            assert!(reason.contains("seems to have put"), "{what}: {reason}");
                            reason
                        }
                        (again, _) => panic!("{what}: {again:?}"),
                    };
                    assert!(reason.contains(&name), "{what}: {reason}");
                    assert_eq!(std::fs::read(&aside).unwrap(), bytes, "{what}");
                    assert_eq!(there(), what);
                }
                std::fs::remove_file(aside).unwrap();
            } else {
                // It does not stand in the way of the next one.
                left.push((aside, bytes));
            }
        }
        let mut kept = aside_files(&b.scratch.0);
        kept.sort();
        left.sort();
        assert_eq!(kept.len(), Since::ALL.len());
        for (kept, (file, bytes)) in kept.iter().zip(&left) {
            assert_eq!(kept, file);
            assert_eq!(std::fs::read(file).unwrap(), *bytes);
        }
    }

    /// The same between two hosts.
    #[tokio::test]
    async fn replace_between_hosts_leaves_what_was_saved_to_the_file_it_replaced() {
        for since in Since::ALL {
            let (Some(a), Some(b)) = (setup().await, setup().await) else {
                return;
            };
            write_pattern(&a.scratch.path("source"), MIB).await;
            let target = b.scratch.path("target");
            std::fs::write(&target, b"original").unwrap();
            let remote = b.remote("target");
            let approved = tauminus_app::FileVersion::remote(&*b.sftp, &remote);
            let approved = approved.await.unwrap();
            assert!(approved.is_some());
            let folder = b.scratch.0.clone();
            let _hook = tauminus_ssh::testing::before_swap_ends(&remote, move || {
                since.happens_to(&aside_files(&folder)[0]);
            });
            let note = finish_within(&a, &b, approved, Duration::from_secs(60)).await;
            let note = note.expect("what the user has to know");
            let source = sha256(&a.scratch.path("source")).await;
            assert_eq!(sha256(&target).await, source, "{since:?}");
            let kept = aside_files(&b.scratch.0);
            assert_eq!(kept.len(), 1, "{since:?}");
            let bytes = std::fs::read(&kept[0]).unwrap();
            assert_eq!(bytes, since.bytes(), "{since:?}");
            let name = kept[0].file_name().unwrap().to_str().unwrap();
            assert!(note.contains(name), "{since:?}: {note}");
            assert_eq!(swap_files(&a), Vec::<std::path::PathBuf>::new());
        }
    }

    /// The new file is put in place only once a record can tell it apart.
    #[tokio::test]
    async fn replace_puts_the_original_back_when_its_record_cannot_be_saved() {
        use std::os::unix::fs::PermissionsExt as _;
        let Some(b) = setup().await else { return };
        let mut replace = upload(&b, "incoming", "target");
        replace.destination_login = Some("test-login".into());
        std::fs::create_dir_all(&replace.state).unwrap();
        std::fs::write(&replace.local, b"incoming content").unwrap();
        // The host needs a while to read it, and the folder is shut by then.
        std::fs::write(&replace.remote, vec![b'o'; 32 * MIB]).unwrap();
        let original = sha256(Path::new(&replace.remote)).await;
        let approved = tauminus_app::FileVersion::remote(b.sftp.as_ref(), &replace.remote);
        let approved = approved.await.unwrap();
        let mode = std::fs::Permissions::from_mode;
        let shut = async {
            while Path::new(&replace.remote).exists() {
                tokio::task::yield_now().await;
            }
            std::fs::set_permissions(&replace.state, mode(0o500)).unwrap();
            std::future::pending::<()>().await;
        };
        let replaced = b
            .sftp
            .upload_interactive(&replace, progress().0, never(), approved);
        let replaced = tokio::time::timeout(Duration::from_secs(60), async {
            tokio::select! {
                replaced = replaced => replaced,
                () = shut => unreachable!("it only ends with the Replace"),
            }
        })
        .await
        .expect("a Replace that gives up");
        std::fs::set_permissions(&replace.state, mode(0o700)).unwrap();
        // Of the record, not of a look at the original.
        assert!(matches!(replaced, Err(SftpError::Local(_))), "{replaced:?}");
        assert_eq!(sha256(Path::new(&replace.remote)).await, original);
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
    }

    /// Whether a swap record in the state folder holds a proof: the part
    /// file is final and the next step is the rename that publishes it.
    fn swap_has_proof(state: &Path) -> bool {
        std::fs::read_dir(state)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "swap"))
            .any(|e| {
                std::fs::read_to_string(e.path())
                    .ok()
                    .and_then(|text| text.lines().nth(2).map(|l| l != "-"))
                    .unwrap_or(false)
            })
    }

    /// Replaces a 0600 `target` on `b` with a copy whose record of the
    /// publish cannot be saved: the state folder turns read-only once the
    /// proof is recorded, before the rename. Returns the error, the file
    /// kept aside and the swap record, with the folder writable again.
    async fn published_unrecorded(
        a: &Setup,
        b: &Setup,
    ) -> Option<(String, std::path::PathBuf, std::path::PathBuf)> {
        use std::os::unix::fs::PermissionsExt;
        let state = a.scratch.path("state");
        let copy_job = job(a, b, "source", "target");
        for _ in 0..30 {
            std::fs::write(b.scratch.path("target"), b"original").unwrap();
            std::fs::set_permissions(
                b.scratch.path("target"),
                std::fs::Permissions::from_mode(0o600),
            )
            .unwrap();
            let side = state.clone();
            let watcher = tokio::spawn(async move {
                loop {
                    if swap_has_proof(&side) {
                        std::fs::set_permissions(&side, std::fs::Permissions::from_mode(0o500))
                            .unwrap();
                        return;
                    }
                    tokio::task::yield_now().await;
                }
            });
            let result = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
            watcher.abort();
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
            let Err(SftpError::Server(why)) = result else {
                // The folder turned read-only too late: try again.
                continue;
            };
            let aside = aside_files(&b.scratch.0);
            let record = swap_files(a);
            assert_eq!((aside.len(), record.len()), (1, 1), "{why}");
            return Some((why, aside[0].clone(), record[0].clone()));
        }
        None
    }

    #[tokio::test]
    async fn no_retry_deletes_the_original_of_a_copy_whose_record_could_not_be_saved() {
        for since in Since::ALL {
            let (Some(a), Some(b)) = (setup().await, setup().await) else {
                return;
            };
            write_pattern(&a.scratch.path("source"), MIB).await;
            let Some((why, aside, record)) = published_unrecorded(&a, &b).await else {
                panic!("the folder never turned read-only in time");
            };
            assert!(why.contains("no new transfer is needed"), "{why}");
            assert!(why.contains(".tauminus-old-"), "names the original: {why}");
            assert!(why.contains(".swap"), "names the record: {why}");
            // The data is in place, and the original is kept.
            assert_eq!(
                sha256(&b.scratch.path("target")).await,
                sha256(&a.scratch.path("source")).await
            );
            assert_eq!(std::fs::read(&aside).unwrap(), b"original");
            let bytes = since.happens_to(&aside);
            let what = format!("moved, {since:?}");
            no_retry_deletes(&a, (&b, &*b.sftp), (&aside, &record), bytes, &what).await;
        }
    }

    /// Sets the time of `path`.
    fn set_time(path: &Path, modified: std::time::SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// A retry and a discard both keep the original and the record, and ask
    /// the user to check the target. They say `said` of it.
    async fn both_keep_the_original(
        (a, b): (&Setup, &Setup),
        (aside, record): (&Path, &Path),
        said: &str,
        what: &str,
    ) {
        let asks = |why: &str| why.contains("Check /") && why.contains(said);
        let copy_job = job(a, b, "source", "target");
        let target = std::fs::read(b.scratch.path("target")).unwrap();
        let retry = copy(&*a.sftp, &*b.sftp, &copy_job, progress().0, never()).await;
        assert!(
            matches!(&retry, Err(SftpError::Server(why)) if asks(why)),
            "{what}: retry {retry:?}"
        );
        assert_eq!(std::fs::read(aside).unwrap(), b"original", "{what}: retry");
        assert!(record.exists(), "{what}: retry keeps the record");
        let discarded = b.sftp.discard(&TransferJob::Copy(copy_job)).await;
        assert!(
            matches!(&discarded, Err(SftpError::Server(why)) if asks(why)),
            "{what}: discard {discarded:?}"
        );
        assert_eq!(
            std::fs::read(aside).unwrap(),
            b"original",
            "{what}: discard"
        );
        assert!(record.exists(), "{what}: discard keeps the record");
        assert_eq!(
            std::fs::read(b.scratch.path("target")).unwrap(),
            target,
            "{what}: the target is untouched"
        );
    }

    #[tokio::test]
    async fn the_published_bytes_with_a_wider_mode_never_get_the_original_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((_, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        // The bytes of the copy, every other attribute too, but 0640 where
        // the copy was 0600.
        let target = b.scratch.path("target");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o600, "the copy kept the original's mode");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        both_keep_the_original((&a, &b), (&aside, &record), "cannot prove", "0640").await;
    }

    #[tokio::test]
    async fn the_published_bytes_with_another_time_never_get_the_original_deleted() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((_, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        let target = b.scratch.path("target");
        let time = std::fs::metadata(&target).unwrap().modified().unwrap();
        set_time(&target, time + Duration::from_secs(60));
        both_keep_the_original((&a, &b), (&aside, &record), "cannot prove", "mtime + 60 s").await;
    }

    #[tokio::test]
    async fn other_bytes_with_every_attribute_of_the_copy_never_get_the_original_deleted() {
        use std::io::{Seek, SeekFrom, Write};
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let Some((_, aside, record)) = published_unrecorded(&a, &b).await else {
            panic!("the folder never turned read-only in time");
        };
        // One byte flipped in place: same size, mode, owner; the time put back.
        let target = b.scratch.path("target");
        let time = std::fs::metadata(&target).unwrap().modified().unwrap();
        let byte = std::fs::read(&target).unwrap()[MIB / 2];
        let mut file = std::fs::File::options().write(true).open(&target).unwrap();
        file.seek(SeekFrom::Start((MIB / 2) as u64)).unwrap();
        file.write_all(&[byte ^ 0xff]).unwrap();
        drop(file);
        set_time(&target, time);
        assert_eq!(
            std::fs::metadata(&target).unwrap().modified().unwrap(),
            time
        );
        both_keep_the_original(
            (&a, &b),
            (&aside, &record),
            "seems to have put",
            "one byte flipped",
        )
        .await;
    }

    #[tokio::test]
    async fn a_long_file_name_still_probes_and_swaps() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), MIB).await;
        let name = "n".repeat(224);
        std::fs::write(b.scratch.path(&name), b"old").unwrap();
        copy(
            &*a.sftp,
            &*b.sftp,
            &job(&a, &b, "source", &name),
            progress().0,
            never(),
        )
        .await
        .unwrap();
        assert_eq!(
            sha256(&b.scratch.path(&name)).await,
            sha256(&a.scratch.path("source")).await
        );
        assert_eq!(aside_files(&b.scratch.0), Vec::<std::path::PathBuf>::new());
        assert_eq!(swap_leftovers(&b.scratch.0), Vec::<String>::new());
    }

    #[tokio::test]
    async fn a_discard_removes_the_part_file_on_the_destination() {
        let (Some(a), Some(b)) = (setup().await, setup().await) else {
            return;
        };
        write_pattern(&a.scratch.path("source"), 32 * MIB).await;
        let copy_job = job(&a, &b, "source", "target");
        interrupted(8 * MIB as u64, |tx, cancel| {
            copy(&*a.sftp, &*b.sftp, &copy_job, tx, cancel)
        })
        .await;
        let planned = TransferJob::Copy(copy_job);
        b.sftp.discard(&planned).await.unwrap();
        let parts = std::fs::read_dir(&b.scratch.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tauminus-part-"))
            .count();
        assert_eq!(parts, 0);
        assert_eq!(
            b.sftp.resume_plan(&planned).await.unwrap(),
            tauminus_domain::Start::Fresh
        );
    }
}
