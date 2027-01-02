// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `$HOME/.tauminus/run/[<machine>/]<key>.sock`: mode 0600 in a folder of mode
//! 0700, both this user's own and neither reached through a link.

use std::fs::{self, DirBuilder, Permissions};
use std::io;
use std::os::unix::fs::{
    DirBuilderExt as _, FileTypeExt as _, MetadataExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tokio::net::{UnixListener, UnixStream};

pub(super) struct Listener(UnixListener);

fn euid() -> u32 {
    nix::unistd::geteuid().as_raw()
}

pub(super) fn bind(home: &Path, data: &Path) -> io::Result<(String, Listener)> {
    let path = run_folder(home)?.join(format!("{}.sock", key(data)));
    let address = path.to_str().map(str::to_owned);
    let address = address.ok_or_else(|| io::Error::other("the home folder is not UTF-8"))?;
    remove_stale(&path)?;
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    Ok((address, Listener(UnixListener::from_std(listener)?)))
}

/// The first 8 hex digits of the SHA-256 of the data folder's path.
fn key(data: &Path) -> String {
    let digest = Sha256::digest(data.as_os_str().as_encoded_bytes());
    let digest = digest[..4].try_into().map(u32::from_be_bytes);
    format!("{:08x}", digest.unwrap_or_default())
}

/// Private launch files live beside the endpoint, separate for each app profile.
///
/// # Errors
/// Returns an error if the runtime path cannot be made private to this user.
pub fn launch_folder(home: &Path, data: &Path) -> io::Result<PathBuf> {
    let folder = run_folder(home)?.join(format!("{}.launch", key(data)));
    own_folder(&folder, 0o077)?;
    Ok(folder)
}

fn run_folder(home: &Path) -> io::Result<PathBuf> {
    let mut folder = home.join(".tauminus");
    // Others may see what is in it, and may not put anything there.
    own_folder(&folder, 0o022)?;
    folder.push("run");
    own_folder(&folder, 0o077)?;
    // Machines that share a home folder each have their own.
    #[cfg(not(target_os = "macos"))]
    {
        folder.push(crate::held::machine());
        own_folder(&folder, 0o077)?;
    }
    Ok(folder)
}

/// Makes `folder`, or checks that it is this user's own real folder, and takes
/// the `closed` permissions from it.
fn own_folder(folder: &Path, closed: u32) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(folder) {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    let meta = fs::symlink_metadata(folder)?;
    if !meta.is_dir() || meta.uid() != euid() {
        return Err(refused(folder, "is not a folder of this user"));
    }
    if meta.mode() & closed != 0 {
        fs::set_permissions(
            folder,
            Permissions::from_mode(meta.mode() & 0o7777 & !closed),
        )?;
    }
    Ok(())
}

/// Removes the socket an earlier run left, and nothing else.
fn remove_stale(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        meta => meta?,
    };
    if !meta.file_type().is_socket() || meta.uid() != euid() {
        return Err(refused(path, "is not a socket of this user"));
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            "another Tauminus listens there",
        )),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => fs::remove_file(path),
        Err(error) => Err(error),
    }
}

fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} {why}", path.display()),
    )
}

/// Closing the socket drops what was not read; there is nothing more to do.
pub(super) fn hang_up(_stream: &UnixStream) {}

/// The mode of the socket keeps other users out; this asks the system too.
fn admit(caller: u32) -> io::Result<()> {
    if caller == euid() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "another user called",
        ))
    }
}

impl Listener {
    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        let (stream, _) = self.0.accept().await?;
        admit(stream.peer_cred()?.uid())?;
        Ok(stream)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    /// A short home: a socket's path has room for about 100 bytes.
    fn home() -> tempfile::TempDir {
        tempfile::Builder::new().prefix("tm").tempdir().unwrap()
    }

    #[tokio::test]
    async fn the_socket_and_its_folder_are_this_users_alone() {
        let home = home();
        let data = Path::new("/data/tauminus");
        fs::create_dir(home.path().join(".tauminus")).unwrap();
        fs::set_permissions(home.path().join(".tauminus"), Permissions::from_mode(0o775)).unwrap();
        let (address, _listener) = bind(home.path(), data).unwrap();
        let socket = Path::new(&address);
        assert!(socket.starts_with(home.path().join(".tauminus/run")));
        assert_eq!(mode(socket), 0o600);
        assert_eq!(mode(socket.parent().unwrap()), 0o700);
        assert_eq!(mode(&home.path().join(".tauminus/run")), 0o700);
        assert_eq!(mode(&home.path().join(".tauminus")), 0o755);
        // The name comes from the data folder alone, so it lasts.
        assert_eq!(key(data).len(), 8);
        assert_eq!(socket.file_stem().unwrap().to_str(), Some(&*key(data)));
        assert_ne!(key(data), key(Path::new("/data/other")));
        // A folder that was opened to others is closed again.
        fs::set_permissions(socket.parent().unwrap(), Permissions::from_mode(0o755)).unwrap();
        run_folder(home.path()).unwrap();
        assert_eq!(mode(socket.parent().unwrap()), 0o700);
    }

    #[tokio::test]
    async fn only_a_socket_nobody_listens_on_is_replaced() {
        let home = home();
        let data = Path::new("/data/tauminus");
        let (address, listener) = bind(home.path(), data).unwrap();
        let error = bind(home.path(), data).map(|_| ()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse, "{error}");
        assert!(std::os::unix::net::UnixStream::connect(&address).is_ok());
        drop(listener);
        let (again, _listener) = bind(home.path(), data).unwrap();
        assert_eq!(again, address);
        assert!(std::os::unix::net::UnixStream::connect(&again).is_ok());
    }

    #[tokio::test]
    async fn links_and_files_in_the_way_are_left_alone() {
        let data = Path::new("/data/tauminus");
        // A file where the socket goes.
        let one = home();
        let socket = run_folder(one.path())
            .unwrap()
            .join(format!("{}.sock", key(data)));
        fs::write(&socket, "mine").unwrap();
        assert!(bind(one.path(), data).is_err());
        assert_eq!(fs::read_to_string(&socket).unwrap(), "mine");
        // A link where the socket goes, to a socket nobody listens on.
        fs::remove_file(&socket).unwrap();
        let stale = one.path().join("stale");
        drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
        symlink(&stale, &socket).unwrap();
        assert!(bind(one.path(), data).is_err());
        assert!(stale.exists() && fs::read_link(&socket).is_ok());
        // Links in place of the folders.
        for link in [".tauminus", ".tauminus/run"] {
            let two = home();
            let target = two.path().join("elsewhere");
            fs::create_dir(&target).unwrap();
            if link.ends_with("run") {
                fs::create_dir(two.path().join(".tauminus")).unwrap();
            }
            symlink(&target, two.path().join(link)).unwrap();
            assert!(bind(two.path(), data).is_err(), "{link}");
            assert_eq!(fs::read_dir(&target).unwrap().count(), 0, "{link}");
        }
    }

    #[test]
    fn a_caller_of_another_user_is_turned_away() {
        assert!(admit(euid()).is_ok());
        assert_eq!(
            admit(euid().wrapping_add(1)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
