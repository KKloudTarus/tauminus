// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use nix::dir::Dir;
use nix::errno::Errno;
use nix::fcntl::{self, AtFlags, OFlag};
use nix::sys::stat::{FileStat, Mode, SFlag, fstat, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use tauminus_app::ports::{EntryKind, FsError, FsStat, RemoteEntry};
#[cfg(target_os = "linux")]
use xattr::FileExt as _;

use super::{RenameMode, map_io, read_listing, relative_path, stage_changed, utf8_name};

#[derive(Debug)]
pub(super) struct Root {
    original: PathBuf,
    canonical: PathBuf,
    dir: File,
}

pub(super) struct Located {
    parent: File,
    leaf: OsString,
    path: PathBuf,
}

pub(super) type StageIdentity = (nix::libc::dev_t, nix::libc::ino_t);

pub(super) fn stage_identity(file: &File, path: &Path) -> Result<StageIdentity, FsError> {
    let stat = fstat(file.as_raw_fd()).map_err(|_| stage_changed(path))?;
    Ok((stat.st_dev, stat.st_ino))
}

#[cfg(target_os = "linux")]
const POSIX_ACL_ACCESS: &str = "system.posix_acl_access";

#[cfg(target_os = "linux")]
fn acl_unavailable(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(Errno::from_raw),
        Some(Errno::ENODATA | Errno::EOPNOTSUPP | Errno::ENOSYS)
    )
}

#[cfg(target_os = "linux")]
fn read_posix_acl(file: &File) -> io::Result<Option<Vec<u8>>> {
    match file.get_xattr(POSIX_ACL_ACCESS) {
        Err(error) if acl_unavailable(&error) => Ok(None),
        result => result,
    }
}

#[cfg(target_os = "linux")]
pub(super) fn strip_posix_acl(file: &File) -> io::Result<()> {
    match file.remove_xattr(POSIX_ACL_ACCESS) {
        Err(error) if acl_unavailable(&error) => Ok(()),
        result => result,
    }?;
    #[cfg(test)]
    super::acl_test_hooks::record(file);
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn verify_no_posix_acl(file: &File) -> io::Result<()> {
    if read_posix_acl(file)?.is_some() {
        return Err(io::Error::other("staged file still has a POSIX access ACL"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) struct PublishAcl {
    target: File,
    identity: StageIdentity,
    stat: FsStat,
    bytes: Option<Vec<u8>>,
}

#[cfg(target_os = "linux")]
impl PublishAcl {
    pub(super) fn apply_to(
        &self,
        stage: &File,
        stage_path: &Path,
        target: &Located,
    ) -> Result<(), FsError> {
        use std::os::unix::fs::PermissionsExt as _;

        let cannot_preserve = || target.acl_error("cannot preserve target access control list");
        if let Some(bytes) = &self.bytes {
            // Linux updates the ACL and derived mode in the same operation.
            stage
                .set_xattr(POSIX_ACL_ACCESS, bytes)
                .map_err(|_| cannot_preserve())?;
            #[cfg(test)]
            super::acl_test_hooks::record(stage);
        } else {
            super::apply_mode(stage, self.stat.entry.mode, stage_path)?;
        }
        let mode = stage
            .metadata()
            .map_err(|_| cannot_preserve())?
            .permissions()
            .mode()
            & 0o777;
        if Some(mode) != self.stat.entry.mode.map(|mode| mode & 0o777)
            || read_posix_acl(stage).map_err(|_| cannot_preserve())? != self.bytes
        {
            return Err(cannot_preserve());
        }
        Ok(())
    }

    pub(super) fn verify(&self, target: &Located) -> Result<(), FsError> {
        let cannot_verify = || target.acl_error("cannot verify target access control list");
        if read_posix_acl(&self.target).map_err(|_| cannot_verify())? != self.bytes {
            return Err(cannot_verify());
        }
        let (current, identity) = target.lstat_with_identity().map_err(|_| cannot_verify())?;
        if identity != self.identity
            || current.entry.kind != EntryKind::File
            || current.entry.mode != self.stat.entry.mode
            || current.entry.uid != self.stat.entry.uid
            || current.entry.gid != self.stat.entry.gid
            || current.hard_links != self.stat.hard_links
        {
            return Err(cannot_verify());
        }
        Ok(())
    }
}

const DIR_FLAGS: OFlag = OFlag::O_DIRECTORY.union(OFlag::O_NOFOLLOW);
#[cfg(target_os = "linux")]
const WALK_FLAGS: OFlag = DIR_FLAGS.union(OFlag::O_PATH);
#[cfg(not(target_os = "linux"))]
const WALK_FLAGS: OFlag = DIR_FLAGS.union(OFlag::O_RDONLY);

impl Root {
    pub(super) fn open(original: PathBuf) -> Result<Self, FsError> {
        let canonical = fs::canonicalize(&original).map_err(|error| map_io(error, &original))?;
        let mut dir = open_at(None, Path::new("/"), WALK_FLAGS, Mode::empty(), &canonical)?;
        // Pin the root without following a link substituted after canonicalize.
        for part in canonical.components() {
            if let Component::Normal(name) = part {
                dir = open_at(
                    Some(dir.as_raw_fd()),
                    name,
                    WALK_FLAGS,
                    Mode::empty(),
                    &canonical,
                )?;
            }
        }
        Ok(Self {
            original,
            canonical,
            dir,
        })
    }

    pub(super) fn canonicalize(&self, path: &Path) -> Result<PathBuf, FsError> {
        let relative = relative_path(path, &self.original, &self.canonical)?;
        let mut pending = components(relative);
        let mut dirs = vec![self.dir.try_clone().map_err(|error| map_io(error, path))?];
        let mut resolved = self.canonical.clone();
        let mut links = 0;
        while let Some(part) = pending.pop_front() {
            if part == ".." {
                if dirs.len() == 1 {
                    return Err(FsError::EscapesRoot);
                }
                dirs.pop();
                resolved.pop();
                continue;
            }
            let fd = dirs.last().ok_or(FsError::EscapesRoot)?.as_raw_fd();
            let stat = fstatat(Some(fd), part.as_os_str(), AtFlags::AT_SYMLINK_NOFOLLOW)
                .map_err(|error| map_errno(error, path))?;
            if file_kind(&stat) == EntryKind::Link {
                links += 1;
                if links > 40 {
                    return Err(FsError::Io(format!(
                        "{}: too many symbolic links",
                        path.display()
                    )));
                }
                let link = fcntl::readlinkat(Some(fd), part.as_os_str())
                    .map_err(|error| map_errno(error, path))?;
                let link = Path::new(&link);
                let target = if link.is_absolute() {
                    dirs.truncate(1);
                    resolved.clone_from(&self.canonical);
                    link.strip_prefix(&self.canonical)
                        .or_else(|_| link.strip_prefix(&self.original))
                        .map_err(|_| FsError::EscapesRoot)?
                } else {
                    link
                };
                let mut target_parts = components(target);
                target_parts.append(&mut pending);
                pending = target_parts;
            } else {
                if !pending.is_empty() {
                    dirs.push(open_at(Some(fd), &part, WALK_FLAGS, Mode::empty(), path)?);
                }
                resolved.push(part);
            }
        }
        Ok(resolved)
    }

    pub(super) fn locate(&self, path: &Path) -> Result<Located, FsError> {
        let relative = relative_path(path, &self.original, &self.canonical)?;
        let mut parent = self.dir.try_clone().map_err(|error| map_io(error, path))?;
        let mut parts = relative.components().peekable();
        let mut leaf = OsString::from(".");
        while let Some(Component::Normal(name)) = parts.next() {
            if parts.peek().is_none() {
                name.clone_into(&mut leaf);
                break;
            }
            parent = open_at(
                Some(parent.as_raw_fd()),
                name,
                WALK_FLAGS,
                Mode::empty(),
                path,
            )?;
        }
        Ok(Located {
            parent,
            leaf,
            path: self.canonical.join(relative),
        })
    }
}

fn components(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|part| match part {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some(OsString::from("..")),
            _ => None,
        })
        .collect()
}

impl Located {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn lstat(&self) -> Result<FsStat, FsError> {
        let name = self.path.file_name().unwrap_or(self.path.as_os_str());
        stat_at(self.parent.as_raw_fd(), &self.leaf, name, &self.path)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn lstat_with_identity(&self) -> Result<(FsStat, StageIdentity), FsError> {
        let metadata = fstatat(
            Some(self.parent.as_raw_fd()),
            self.leaf.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(|error| map_errno(error, &self.path))?;
        let stat = stat_from_metadata(&metadata, &self.leaf, &self.path)?;
        Ok((stat, (metadata.st_dev, metadata.st_ino)))
    }

    #[cfg(target_os = "linux")]
    fn open_publish_target(&self, identity: StageIdentity) -> Result<File, FsError> {
        let cannot_verify = || self.acl_error("cannot verify target access control list");
        // open() also supplies O_NOFOLLOW and pins the file in the located directory.
        let file = self
            .open(OFlag::O_RDONLY | OFlag::O_NONBLOCK, Mode::empty())
            .map_err(|_| cannot_verify())?;
        let metadata = fstat(file.as_raw_fd()).map_err(|_| cannot_verify())?;
        if file_kind(&metadata) != EntryKind::File || (metadata.st_dev, metadata.st_ino) != identity
        {
            return Err(cannot_verify());
        }
        Ok(file)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn capture_publish_acl(
        &self,
        stat: FsStat,
        identity: StageIdentity,
    ) -> Result<PublishAcl, FsError> {
        let target = self.open_publish_target(identity)?;
        let bytes = read_posix_acl(&target)
            .map_err(|_| self.acl_error("cannot verify target access control list"))?;
        Ok(PublishAcl {
            target,
            identity,
            stat,
            bytes,
        })
    }

    #[cfg(target_os = "linux")]
    fn acl_error(&self, reason: &str) -> FsError {
        FsError::CannotReplace {
            path: self.path.display().to_string(),
            reason: reason.into(),
        }
    }

    pub(super) fn list(&self) -> Result<Vec<RemoteEntry>, FsError> {
        let mut dir = Dir::openat(
            Some(self.parent.as_raw_fd()),
            self.leaf.as_os_str(),
            DIR_FLAGS | OFlag::O_RDONLY | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map_err(|error| map_errno(error, &self.path))?;
        let fd = dir.as_raw_fd();
        let items = dir.iter().map(|entry| {
            let entry = entry.map_err(|error| map_errno(error, &self.path))?;
            Ok(OsStr::from_bytes(entry.file_name().to_bytes()).to_owned())
        });
        read_listing(items, |name| stat_at(fd, name, name, &self.path.join(name)))
    }

    pub(super) fn open_regular(&self, write: bool) -> Result<File, FsError> {
        let bad_type = || FsError::NotAFile(self.path.display().to_string());
        if self.lstat()?.entry.kind != EntryKind::File {
            return Err(bad_type());
        }
        let access = if write {
            OFlag::O_WRONLY
        } else {
            OFlag::O_RDONLY
        };
        let file = self.open(access | OFlag::O_NONBLOCK, Mode::empty())?;
        let stat = file.metadata().map_err(|error| map_io(error, &self.path))?;
        if !stat.is_file() {
            return Err(bad_type());
        }
        Ok(file)
    }

    fn open(&self, flags: OFlag, mode: Mode) -> Result<File, FsError> {
        open_at(
            Some(self.parent.as_raw_fd()),
            &self.leaf,
            flags | OFlag::O_NOFOLLOW,
            mode,
            &self.path,
        )
    }

    pub(super) fn create(&self, staged: bool) -> Result<File, FsError> {
        let mode = if staged {
            Mode::S_IRUSR | Mode::S_IWUSR
        } else {
            Mode::from_bits_truncate(0o666)
        };
        self.open(OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL, mode)
    }

    pub(super) fn verify_stage(
        &self,
        file: &File,
        identity: StageIdentity,
    ) -> Result<FsStat, FsError> {
        let fd = self.parent.as_raw_fd();
        let held = stage_identity(file, &self.path)?;
        let named = fstatat(
            Some(fd),
            self.leaf.as_os_str(),
            AtFlags::AT_SYMLINK_NOFOLLOW,
        )
        .map_err(|_| stage_changed(&self.path))?;
        if held != identity || (named.st_dev, named.st_ino) != identity {
            return Err(stage_changed(&self.path));
        }
        stat_from_metadata(&named, &self.leaf, &self.path)
    }

    pub(super) fn discard_stage(
        &self,
        file: &File,
        identity: StageIdentity,
    ) -> Result<(), FsError> {
        self.verify_stage(file, identity)?;
        self.remove()
    }

    fn remove(&self) -> Result<(), FsError> {
        unlinkat(
            Some(self.parent.as_raw_fd()),
            self.leaf.as_os_str(),
            UnlinkatFlags::NoRemoveDir,
        )
        .map_err(|error| map_errno(error, &self.path))
    }

    pub(super) fn mkdir(&self) -> Result<(), FsError> {
        mkdirat(
            Some(self.parent.as_raw_fd()),
            self.leaf.as_os_str(),
            Mode::from_bits_truncate(0o777),
        )
        .map_err(|error| map_errno(error, &self.path))
    }

    pub(super) fn rename(&self, to: &Self, mode: RenameMode) -> Result<(), FsError> {
        let from_fd = self.parent.as_raw_fd();
        let to_fd = to.parent.as_raw_fd();
        if !matches!(mode, RenameMode::NoReplace) {
            return fcntl::renameat(
                Some(from_fd),
                self.leaf.as_os_str(),
                Some(to_fd),
                to.leaf.as_os_str(),
            )
            .map_err(|error| map_errno(error, &to.path));
        }
        rename_exclusive(from_fd, &self.leaf, to_fd, &to.leaf).map_err(|error| {
            let unsupported = matches!(error, Errno::ENOSYS | Errno::EOPNOTSUPP);
            #[cfg(target_os = "macos")]
            let unsupported = unsupported || error == Errno::ENOTSUP;
            if unsupported {
                FsError::CannotReplace {
                    path: to.path.display().to_string(),
                    reason: "filesystem does not support atomic no-replace rename".into(),
                }
            } else {
                map_errno(error, &to.path)
            }
        })
    }
}

fn open_at(
    parent: Option<RawFd>,
    leaf: impl AsRef<OsStr>,
    flags: OFlag,
    mode: Mode,
    label: &Path,
) -> Result<File, FsError> {
    let fd = fcntl::openat(parent, leaf.as_ref(), flags | OFlag::O_CLOEXEC, mode)
        .map_err(|error| map_errno(error, label))?;
    #[allow(unsafe_code, reason = "nix 0.28 returns a raw descriptor from openat")]
    // SAFETY: openat returned a new descriptor owned by this call.
    let file = unsafe { File::from_raw_fd(fd) };
    Ok(file)
}

fn map_errno(error: Errno, path: &Path) -> FsError {
    if error == Errno::ELOOP {
        return FsError::EscapesRoot;
    }
    map_io(io::Error::from_raw_os_error(error as i32), path)
}

fn stat_at(parent: RawFd, leaf: &OsStr, name: &OsStr, path: &Path) -> Result<FsStat, FsError> {
    let metadata = fstatat(Some(parent), leaf, AtFlags::AT_SYMLINK_NOFOLLOW)
        .map_err(|error| map_errno(error, path))?;
    stat_from_metadata(&metadata, name, path)
}

fn stat_from_metadata(metadata: &FileStat, name: &OsStr, path: &Path) -> Result<FsStat, FsError> {
    let size = unsigned(metadata.st_size);
    Ok(FsStat {
        entry: RemoteEntry {
            name: utf8_name(name, path)?.to_owned(),
            kind: file_kind(metadata),
            size: size.unwrap_or(0),
            modified: unsigned(metadata.st_mtime),
            mode: Some(mode_bits(metadata.st_mode & 0o7777)),
            uid: Some(metadata.st_uid),
            gid: Some(metadata.st_gid),
            owner: None,
            group: None,
        },
        known_size: size,
        hard_links: unsigned(metadata.st_nlink),
    })
}

fn mode_bits(mode: impl Into<u32>) -> u32 {
    mode.into()
}

fn unsigned(value: impl TryInto<u64>) -> Option<u64> {
    value.try_into().ok()
}

fn file_kind(stat: &FileStat) -> EntryKind {
    match SFlag::from_bits_truncate(stat.st_mode) & SFlag::S_IFMT {
        SFlag::S_IFLNK => EntryKind::Link,
        SFlag::S_IFREG => EntryKind::File,
        SFlag::S_IFDIR => EntryKind::Dir,
        _ => EntryKind::Other,
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn rename_exclusive(from_fd: RawFd, from: &OsStr, to_fd: RawFd, to: &OsStr) -> nix::Result<()> {
    fcntl::renameat2(
        Some(from_fd),
        from,
        Some(to_fd),
        to,
        fcntl::RenameFlags::RENAME_NOREPLACE,
    )
}

#[cfg(any(target_os = "macos", all(target_os = "linux", not(target_env = "gnu"))))]
#[allow(
    unsafe_code,
    reason = "nix has no exclusive rename wrapper on these targets"
)]
fn rename_exclusive(from_fd: RawFd, from: &OsStr, to_fd: RawFd, to: &OsStr) -> nix::Result<()> {
    use nix::{NixPath as _, libc};

    from.with_nix_path(|from| {
        to.with_nix_path(|to| {
            #[cfg(target_os = "macos")]
            // SAFETY: the directory descriptors are live and NixPath supplies valid C strings.
            let result = unsafe {
                libc::renameatx_np(
                    from_fd,
                    from.as_ptr(),
                    to_fd,
                    to.as_ptr(),
                    libc::RENAME_EXCL,
                )
            };
            #[cfg(target_os = "linux")]
            // SAFETY: the directory descriptors are live and NixPath supplies valid C strings.
            let result = unsafe {
                libc::syscall(
                    libc::SYS_renameat2,
                    from_fd,
                    from.as_ptr(),
                    to_fd,
                    to.as_ptr(),
                    libc::RENAME_NOREPLACE,
                )
            };
            Errno::result(result).map(drop)
        })
    })??
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn rename_exclusive(_: RawFd, _: &OsStr, _: RawFd, _: &OsStr) -> nix::Result<()> {
    Err(Errno::ENOSYS)
}

pub(super) fn local_umask() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        status
            .lines()
            .find_map(|line| u32::from_str_radix(line.strip_prefix("Umask:")?.trim(), 8).ok())
    }
    #[cfg(not(target_os = "linux"))]
    None
}
