// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pin an on-disk Windows executable and its directory chain for as long as it
//! can be started by name. The expected digest comes from the producer.
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf, Prefix};

use sha2::{Digest as _, Sha256};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW,
    READ_CONTROL,
};

use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE,
};

/// The OS denies replacement of these directory entries and writes to the image.
#[derive(Debug)]
pub struct PinnedImage {
    path: PathBuf,
    file: File,
    _parents: Vec<File>,
}

pub(crate) fn local_disk(path: &Path) -> bool {
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    if !matches!(parts.next(), Some(Component::RootDir))
        || !parts.all(|c| matches!(c, Component::Normal(n) if n.to_str().is_some_and(|s| !s.contains([':', '/']) && !s.ends_with([' ', '.']))))
    {
        return false;
    }
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    #[allow(
        unsafe_code,
        reason = "the Windows drive table distinguishes mapped network drives from local volumes"
    )]
    // SAFETY: GetDriveTypeW only reads the NUL-terminated root during this call.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    matches!(
        kind,
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_RAMDISK | DRIVE_CDROM
    )
}

pub(crate) fn pin_directories(directory: &Path) -> io::Result<Vec<File>> {
    if !local_disk(directory) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut chain = directory.ancestors().collect::<Vec<_>>();
    chain.reverse();
    let mut pins = Vec::new();
    for part in chain {
        let file = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | READ_CONTROL)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(part)?;
        let meta = file.metadata()?;
        if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        pins.push(file);
    }
    Ok(pins)
}

/// A local folder that no link leads to, from its drive down, held so for as
/// long as it lives: none of those folders can be renamed, removed or made a
/// link meanwhile, so what is written into it stays there.
#[derive(Debug)]
pub struct PinnedFolder {
    _parts: Vec<File>,
}

impl PinnedFolder {
    /// Creates or verifies a folder with the holder's inheritable owner-only ACL.
    ///
    /// # Errors
    /// Returns an error on a link, a non-local path or an unexpected ACL.
    pub fn private(path: &Path) -> io::Result<Self> {
        let _parents = Self::pin(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        crate::sys::create_private_dir(path)?;
        let folder = Self::pin(path)?;
        crate::sys::check_folder(path, crate::sys::euid())
            .map_err(|_| io::ErrorKind::PermissionDenied)?;
        Ok(folder)
    }

    /// # Errors
    /// Returns an error for a folder not on a local drive, or one that a
    /// link leads to or through.
    pub fn pin(path: &Path) -> io::Result<Self> {
        Ok(Self {
            _parts: pin_directories(path)?,
        })
    }
}

impl PinnedImage {
    /// Open a regular image on a local drive without traversing reparse points,
    /// deny write/delete sharing, and hash the file read through that handle.
    ///
    /// # Errors
    /// Returns an error for an inaccessible, mutable, oversized or unexpected image.
    pub fn verify(path: &Path, digest: &str, limit: u64) -> io::Result<Self> {
        let mut image = Self::open(path, limit)?;
        let mut hash = Sha256::new();
        let mut chunk = vec![0_u8; 64 * 1024];
        loop {
            let n = image.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            hash.update(&chunk[..n]);
        }
        let mut actual = String::with_capacity(64);
        for byte in hash.finalize() {
            write!(actual, "{byte:02x}").map_err(io::Error::other)?;
        }
        if !actual.eq_ignore_ascii_case(digest) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(image)
    }

    /// Opens and pins as [`Self::verify`] does, without looking at what is in
    /// the file: the caller checks that by reading it.
    pub(crate) fn open(path: &Path, limit: u64) -> io::Result<Self> {
        if !local_disk(path) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let parents = pin_directories(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
        let file = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || meta.len() == 0
            || meta.len() > limit
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Self {
            path: path.to_owned(),
            file,
            _parents: parents,
        })
    }
    /// The exact, still-pinned path passed to `CreateProcess`.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Reads the pinned file through the handle that holds it.
impl Read for PinnedImage {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.file.read(buffer)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn image_must_match_its_pin_and_stays_immutable_through_launch() {
        let mut nonce = [0; 8];
        getrandom::fill(&mut nonce).unwrap();
        let root =
            std::env::temp_dir().join(format!("tauminus-image-{:016x}", u64::from_le_bytes(nonce)));
        fs::create_dir(&root).unwrap();
        let path = root.join("fixture.exe");
        fs::write(&path, b"abc").unwrap();
        let digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(PinnedImage::verify(&path, &"0".repeat(64), 100).is_err());
        let image = PinnedImage::verify(&path, digest, 100).unwrap();
        assert_eq!(image.path(), path);
        assert!(fs::write(&path, b"changed").is_err());
        assert!(fs::rename(&path, root.join("moved")).is_err());
        drop(image);
        fs::write(&path, b"changed").unwrap();
        assert!(PinnedImage::verify(&path, digest, 100).is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
