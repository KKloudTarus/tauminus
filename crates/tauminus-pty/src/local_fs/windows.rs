// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io;
use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, RawHandle};
use std::path::{Component, Path, PathBuf};
use std::ptr;

use tauminus_app::ports::{FsError, FsStat, RemoteEntry};

use super::{map_io, meta_to_stat, read_listing, relative_path};

const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_TRAVERSE: u32 = 0x20;
const FILE_SHARE_READ_WRITE: u32 = 3;
const FILE_SHARE_ALL: u32 = 7;
const FILE_LIST_DIRECTORY: u32 = 1;
const FILE_DIRECTORY_FILE: u32 = 1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
const FILE_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const DELETE: u32 = 0x0001_0000;
const SYNCHRONIZE: u32 = 0x0010_0000;
const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OBJ_CASE_INSENSITIVE: u32 = 0x40;
const OBJ_DONT_REPARSE: u32 = 0x1000;
const FILE_RENAME_INFORMATION: u32 = 10;
const FILE_DISPOSITION_INFORMATION: u32 = 13;
const FILE_FULL_DIR_INFO: u32 = 14;
const FILE_FULL_DIR_RESTART_INFO: u32 = 15;
const ERROR_NO_MORE_FILES: i32 = 18;

#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

#[repr(C)]
struct ObjectAttributes {
    length: u32,
    root_directory: RawHandle,
    name: *const UnicodeString,
    attributes: u32,
    security_descriptor: *mut std::ffi::c_void,
    security_quality_of_service: *mut std::ffi::c_void,
}

#[repr(C)]
#[derive(Default)]
struct IoStatus {
    status: usize,
    information: usize,
}

#[repr(C)]
struct FileRenameInfo {
    replace: u32,
    root_directory: RawHandle,
    name_length: u32,
    file_name: [u16; 1],
}

#[allow(
    unsafe_code,
    reason = "these Win32 APIs inspect an already-open handle"
)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFinalPathNameByHandleW(handle: RawHandle, path: *mut u16, len: u32, flags: u32) -> u32;
    fn GetFileInformationByHandleEx(handle: RawHandle, class: u32, info: *mut u8, len: u32) -> i32;
}

#[allow(
    unsafe_code,
    reason = "NT APIs expose directory-relative opens and mutations"
)]
#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtCreateFile(
        file: *mut RawHandle,
        access: u32,
        attributes: *const ObjectAttributes,
        status: *mut IoStatus,
        allocation: *const i64,
        file_attributes: u32,
        share: u32,
        disposition: u32,
        options: u32,
        ea: *const u8,
        ea_len: u32,
    ) -> i32;
    fn NtSetInformationFile(
        file: RawHandle,
        status: *mut IoStatus,
        buffer: *const u8,
        len: u32,
        class: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> i32;
}

#[derive(Debug)]
pub(super) struct Root {
    original: PathBuf,
    canonical: PathBuf,
    directory: File,
    // Deny delete sharing on the root's ancestors so the selected directory
    // retains its location for final-path checks.
    _ancestry: Vec<File>,
}

pub(super) struct Located<'a> {
    root: &'a Root,
    path: PathBuf,
    parent: File,
    leaf: Option<OsString>,
    _parents: Vec<File>,
}

impl Root {
    pub(super) fn open(original: PathBuf) -> Result<Self, FsError> {
        let canonical = fs::canonicalize(&original).map_err(|error| map_io(error, &original))?;
        let mut current = PathBuf::new();
        let mut ancestry = Vec::new();
        for part in canonical.components() {
            current.push(part);
            if matches!(part, Component::RootDir | Component::Normal(_)) {
                ancestry.push(lock_directory(&current, current == canonical)?);
            }
        }
        let directory = ancestry.pop().ok_or(FsError::EscapesRoot)?;
        Ok(Self {
            original,
            canonical,
            directory,
            _ancestry: ancestry,
        })
    }

    pub(super) fn canonicalize(&self, path: &Path) -> Result<PathBuf, FsError> {
        let relative = self.relative(path)?;
        if relative.as_os_str().is_empty() {
            return Ok(self.canonical.clone());
        }
        // Use a metadata-only handle to resolve in-root symlinks and junctions.
        // All subsequent I/O goes through locate(), which pins each ancestor.
        let candidate = self.canonical.join(relative);
        let file = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&candidate)
            .map_err(|error| map_io(error, &candidate))?;
        self.verified_path(&file, &candidate)
    }

    fn relative<'a>(&self, path: &'a Path) -> Result<&'a Path, FsError> {
        if path.starts_with(&self.canonical) {
            return relative_path(path, &self.canonical, &self.canonical);
        }
        relative_path(path, &self.original, &normal_path(&self.canonical))
    }

    fn verified_path(&self, file: &File, label: &Path) -> Result<PathBuf, FsError> {
        let path = final_path(file).map_err(|error| map_io(error, label))?;
        if !path.starts_with(&self.canonical) {
            return Err(FsError::EscapesRoot);
        }
        Ok(path)
    }

    pub(super) fn locate(&self, path: &Path) -> Result<Located<'_>, FsError> {
        let relative = self.relative(path)?;
        let mut location = self.canonical.clone();
        let mut parent = self
            .directory
            .try_clone()
            .map_err(|error| map_io(error, path))?;
        let mut parents = Vec::new();
        let mut parts = relative.components().peekable();
        let mut leaf = None;
        while let Some(Component::Normal(name)) = parts.next() {
            location.push(name);
            if parts.peek().is_none() {
                leaf = Some(name.to_owned());
                break;
            }
            let dir = relative_open(
                &parent,
                name,
                FILE_TRAVERSE,
                FILE_OPEN,
                0,
                FILE_SHARE_READ_WRITE,
                &location,
            )?;
            check_directory(&dir, &location)?;
            parents.push(parent);
            parent = dir;
        }
        Ok(Located {
            root: self,
            path: location,
            parent,
            leaf,
            _parents: parents,
        })
    }
}

impl Located<'_> {
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn lstat(&self) -> Result<FsStat, FsError> {
        let file = if self.leaf.is_some() {
            self.open(0, FILE_OPEN, 0, FILE_SHARE_ALL)?
        } else {
            self.parent
                .try_clone()
                .map_err(|error| map_io(error, &self.path))?
        };
        file_stat(&file, &self.path)
    }

    pub(super) fn list(&self) -> Result<Vec<RemoteEntry>, FsError> {
        let dir = match &self.leaf {
            Some(_) => self.open(FILE_LIST_DIRECTORY, FILE_OPEN, 0, FILE_SHARE_READ_WRITE)?,
            None => self
                .parent
                .try_clone()
                .map_err(|error| map_io(error, &self.path))?,
        };
        check_directory(&dir, &self.path)?;
        read_listing(DirectoryNames::new(&dir, &self.path), |name| {
            let path = self.path.join(name);
            let file = relative_open(&dir, name, 0, FILE_OPEN, 0, FILE_SHARE_ALL, &path)?;
            file_stat(&file, &path)
        })
    }

    pub(super) fn open_regular(&self, write: bool) -> Result<File, FsError> {
        let access = if write { GENERIC_WRITE } else { GENERIC_READ };
        let file = self.open(access, FILE_OPEN, FILE_NON_DIRECTORY_FILE, FILE_SHARE_ALL)?;
        let stat = file_stat(&file, &self.path)?;
        if stat.entry.kind != tauminus_app::ports::EntryKind::File {
            return Err(FsError::NotAFile(self.path.display().to_string()));
        }
        self.root.verified_path(&file, &self.path)?;
        Ok(file)
    }

    pub(super) fn create(&self, _staged: bool) -> Result<File, FsError> {
        self.open(
            GENERIC_WRITE,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
            FILE_SHARE_ALL,
        )
    }

    pub(super) fn remove(&self) -> Result<(), FsError> {
        let file = self.open(DELETE, FILE_OPEN, FILE_NON_DIRECTORY_FILE, FILE_SHARE_ALL)?;
        set_information(&file, &1_u8, 1, FILE_DISPOSITION_INFORMATION, &self.path)
    }

    pub(super) fn mkdir(&self) -> Result<(), FsError> {
        self.open(0, FILE_CREATE, FILE_DIRECTORY_FILE, FILE_SHARE_ALL)
            .map(drop)
    }

    pub(super) fn rename(&self, to: &Self, replace: bool) -> Result<(), FsError> {
        let leaf = to.leaf.as_deref().ok_or(FsError::EscapesRoot)?;
        // The relative destination keeps the rename anchored to the directory
        // handle. MoveFileExW would resolve the destination again by name.
        let source = self.open(DELETE, FILE_OPEN, 0, FILE_SHARE_ALL)?;
        let name = wide_name(leaf, &to.path)?;
        let name_offset = std::mem::offset_of!(FileRenameInfo, file_name);
        let name_length = name.len() * size_of::<u16>();
        let len = (name_offset + name_length).max(size_of::<FileRenameInfo>());
        let mut storage = vec![0_usize; len.div_ceil(size_of::<usize>())];
        let info = FileRenameInfo {
            replace: u32::from(replace),
            root_directory: to.parent.as_raw_handle(),
            name_length: u32::try_from(name_length)
                .map_err(|error| FsError::Io(error.to_string()))?,
            file_name: [0],
        };
        #[allow(
            unsafe_code,
            reason = "the native rename record has a variable-length filename"
        )]
        // SAFETY: the storage is pointer-aligned and sized for the header
        // and all UTF-16 code units at the flexible array offset.
        let buffer = unsafe {
            let storage = storage.as_mut_ptr();
            storage.cast::<FileRenameInfo>().write(info);
            let buffer = storage.cast::<u8>();
            ptr::copy_nonoverlapping(name.as_ptr().cast(), buffer.add(name_offset), name_length);
            buffer
        };
        set_information(
            &source,
            buffer,
            u32::try_from(len).map_err(|error| FsError::Io(error.to_string()))?,
            FILE_RENAME_INFORMATION,
            &to.path,
        )
    }

    fn open(
        &self,
        access: u32,
        disposition: u32,
        options: u32,
        share: u32,
    ) -> Result<File, FsError> {
        let leaf = self.leaf.as_deref().ok_or(FsError::EscapesRoot)?;
        relative_open(
            &self.parent,
            leaf,
            access,
            disposition,
            options,
            share,
            &self.path,
        )
    }
}

fn file_stat(file: &File, path: &Path) -> Result<FsStat, FsError> {
    let metadata = file.metadata().map_err(|error| map_io(error, path))?;
    Ok(meta_to_stat(path, &metadata))
}

pub(super) fn is_reparse(metadata: &Metadata) -> bool {
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

fn lock_directory(path: &Path, list: bool) -> Result<File, FsError> {
    let mut access = FILE_READ_ATTRIBUTES | FILE_TRAVERSE;
    if list {
        access |= FILE_LIST_DIRECTORY;
    }
    let file = OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|error| map_io(error, path))?;
    check_directory(&file, path)?;
    Ok(file)
}

fn check_directory(file: &File, path: &Path) -> Result<(), FsError> {
    let metadata = file.metadata().map_err(|error| map_io(error, path))?;
    if is_reparse(&metadata) {
        return Err(FsError::EscapesRoot);
    }
    if !metadata.is_dir() {
        return Err(FsError::NotADirectory(path.display().to_string()));
    }
    let actual = final_path(file).map_err(|error| map_io(error, path))?;
    if !same_windows_path(&actual, path) {
        return Err(FsError::EscapesRoot);
    }
    Ok(())
}

fn same_windows_path(left: &Path, right: &Path) -> bool {
    left.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&right.as_os_str().to_string_lossy())
}

fn wide_name(name: &OsStr, path: &Path) -> Result<Vec<u16>, FsError> {
    let wide: Vec<u16> = name.encode_wide().collect();
    if wide
        .iter()
        .any(|&unit| matches!(unit, 0 | 0x2f | 0x3a | 0x5c))
    {
        return Err(FsError::Io(format!("{}: invalid filename", path.display())));
    }
    Ok(wide)
}

#[allow(
    unsafe_code,
    reason = "NT provides the directory-relative file open and create API"
)]
fn relative_open(
    parent: &File,
    name: &OsStr,
    access: u32,
    disposition: u32,
    options: u32,
    share: u32,
    path: &Path,
) -> Result<File, FsError> {
    let wide = wide_name(name, path)?;
    let length = u16::try_from(wide.len() * size_of::<u16>())
        .map_err(|error| FsError::Io(error.to_string()))?;
    let name = UnicodeString {
        length,
        maximum_length: length,
        buffer: wide.as_ptr(),
    };
    let attributes = ObjectAttributes {
        length: u32::try_from(size_of::<ObjectAttributes>())
            .map_err(|error| FsError::Io(error.to_string()))?,
        root_directory: parent.as_raw_handle(),
        name: &raw const name,
        attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        security_descriptor: ptr::null_mut(),
        security_quality_of_service: ptr::null_mut(),
    };
    let mut file = ptr::null_mut();
    let mut io = IoStatus::default();
    // SAFETY: all input and output pointers refer to live objects matching
    // the NT ABI. The single-component name is relative to a live directory.
    let status = unsafe {
        NtCreateFile(
            &raw mut file,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const attributes,
            &raw mut io,
            ptr::null(),
            0,
            share,
            disposition,
            options | FILE_SYNCHRONOUS_IO_NONALERT | FILE_OPEN_REPARSE_POINT,
            ptr::null(),
            0,
        )
    };
    check_status(status, path)?;
    // SAFETY: NtCreateFile returned success and assigned a new owned handle.
    let file = unsafe { File::from_raw_handle(file) };
    Ok(file)
}

fn set_information(
    file: &File,
    buffer: *const u8,
    len: u32,
    class: u32,
    path: &Path,
) -> Result<(), FsError> {
    let mut io = IoStatus::default();
    #[allow(
        unsafe_code,
        reason = "rename and disposition use fixed NT information classes"
    )]
    // SAFETY: the two internal callers supply the initialized record for
    // the information class and keep it live for the synchronous request.
    let status =
        unsafe { NtSetInformationFile(file.as_raw_handle(), &raw mut io, buffer, len, class) };
    check_status(status, path)
}

fn check_status(status: i32, path: &Path) -> Result<(), FsError> {
    if status >= 0 {
        return Ok(());
    }
    #[allow(unsafe_code, reason = "convert an NT status to its Win32 error")]
    // SAFETY: RtlNtStatusToDosError accepts an NTSTATUS value by value.
    let error = unsafe { RtlNtStatusToDosError(status) };
    Err(map_io(io::Error::from_raw_os_error(error), path))
}

struct DirectoryNames<'a> {
    dir: &'a File,
    path: &'a Path,
    buffer: Vec<u64>,
    offset: Option<usize>,
    restart: bool,
    done: bool,
}

impl<'a> DirectoryNames<'a> {
    fn new(dir: &'a File, path: &'a Path) -> Self {
        Self {
            dir,
            path,
            buffer: vec![0; 8192],
            offset: None,
            restart: true,
            done: false,
        }
    }
}

impl Iterator for DirectoryNames<'_> {
    type Item = Result<OsString, FsError>;

    fn next(&mut self) -> Option<Self::Item> {
        const NAME_LENGTH: usize = 60;
        const NAME: usize = 68;
        if self.done {
            return None;
        }
        let capacity = self.buffer.len() * size_of::<u64>();
        if self.offset.is_none() {
            let class = if std::mem::take(&mut self.restart) {
                FILE_FULL_DIR_RESTART_INFO
            } else {
                FILE_FULL_DIR_INFO
            };
            #[allow(
                unsafe_code,
                reason = "enumerate entries through the verified directory handle"
            )]
            // SAFETY: the buffer is writable, aligned and sized for the
            // directory-information records Windows returns.
            let found = unsafe {
                GetFileInformationByHandleEx(
                    self.dir.as_raw_handle(),
                    class,
                    self.buffer.as_mut_ptr().cast(),
                    u32::try_from(capacity).ok()?,
                )
            };
            if found == 0 {
                self.done = true;
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NO_MORE_FILES) {
                    return None;
                }
                return Some(Err(map_io(error, self.path)));
            }
        }
        let offset = self.offset.unwrap_or(0);
        let invalid = || FsError::Io("invalid Windows directory record".into());
        #[allow(
            unsafe_code,
            reason = "read the packed directory-information records as bytes"
        )]
        // SAFETY: every byte in the aligned backing buffer was initialized,
        // and it is borrowed immutably until we return the owned name.
        let bytes =
            unsafe { std::slice::from_raw_parts(self.buffer.as_ptr().cast::<u8>(), capacity) };
        let Some(record) = bytes.get(offset..) else {
            self.done = true;
            return Some(Err(invalid()));
        };
        let word = |at| {
            record
                .get(at..at + 4)
                .and_then(|raw| raw.try_into().ok())
                .map(u32::from_ne_bytes)
        };
        let next = word(0).and_then(|size| usize::try_from(size).ok());
        let name_len = word(NAME_LENGTH).and_then(|size| usize::try_from(size).ok());
        let (Some(next), Some(name_len)) = (next, name_len) else {
            self.done = true;
            return Some(Err(invalid()));
        };
        let Some(name) = record.get(NAME..).and_then(|space| space.get(..name_len)) else {
            self.done = true;
            return Some(Err(invalid()));
        };
        if name_len % 2 != 0 || (next != 0 && (next < NAME + name_len || next >= record.len())) {
            self.done = true;
            return Some(Err(invalid()));
        }
        self.offset = (next != 0).then_some(offset + next);
        let wide: Vec<_> = name
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_ne_bytes)
            .collect();
        Some(Ok(OsString::from_wide(&wide)))
    }
}

fn final_path(file: &File) -> io::Result<PathBuf> {
    let mut buffer = vec![0; 512];
    loop {
        let bound = u32::try_from(buffer.len()).map_err(io::Error::other)?;
        #[allow(
            unsafe_code,
            reason = "resolve the verified handle to its canonical Windows path"
        )]
        // SAFETY: the handle is live and the buffer has the stated capacity in UTF-16 units.
        let len = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle(), buffer.as_mut_ptr(), bound, 0)
        };
        if len == 0 {
            return Err(io::Error::last_os_error());
        }
        if len < bound {
            buffer.truncate(len as usize);
            return Ok(PathBuf::from(OsString::from_wide(&buffer)));
        }
        buffer.resize(len as usize, 0);
    }
}

fn normal_path(path: &Path) -> PathBuf {
    let name = path.as_os_str().to_string_lossy();
    if let Some(rest) = name.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    PathBuf::from(
        name.strip_prefix(r"\\?\")
            .map_or_else(|| path.as_os_str(), OsStr::new),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_path_strips_verbatim_prefixes() {
        assert_eq!(
            normal_path(Path::new(r"\\?\C:\Users\dev\proj")),
            PathBuf::from(r"C:\Users\dev\proj")
        );
        assert_eq!(
            normal_path(Path::new(r"\\?\UNC\server\share\proj")),
            PathBuf::from(r"\\server\share\proj")
        );
        assert_eq!(
            normal_path(Path::new(r"C:\Users\dev\proj")),
            PathBuf::from(r"C:\Users\dev\proj")
        );
    }

    #[test]
    fn bound_root_accepts_canonical_and_case_variant_subdirs() {
        let base = std::env::temp_dir().join(format!("tauminus-win-case-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sub = base.join("Src");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("main.rs"), "fn main() {}").unwrap();

        let root = Root::open(base.clone()).unwrap();
        let canonical_no_prefix = normal_path(&root.canonical);
        let case_variant = canonical_no_prefix.join("src").join("main.rs");
        let located = root.locate(&case_variant).unwrap();
        assert_eq!(
            located.lstat().unwrap().entry.kind,
            tauminus_app::ports::EntryKind::File
        );

        drop(located);
        drop(root);
        let _ = fs::remove_dir_all(&base);
    }
}
