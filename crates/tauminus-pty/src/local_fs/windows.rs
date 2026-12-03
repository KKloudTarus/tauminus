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

use super::{RenameMode, map_io, meta_to_stat, read_listing, relative_path};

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
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;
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
const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
const TOKEN_QUERY: u32 = 0x0008;
const TOKEN_USER_CLASS: u32 = 1;
const SE_FILE_OBJECT: u32 = 1;
const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
const UNPROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x2000_0000;
const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
const SE_DACL_PROTECTED: u16 = 0x1000;
const SDDL_REVISION_1: u32 = 1;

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
    reason = "these Win32 APIs inspect an already-open handle or free Win32 buffers"
)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetFinalPathNameByHandleW(handle: RawHandle, path: *mut u16, len: u32, flags: u32) -> u32;
    fn GetFileInformationByHandleEx(handle: RawHandle, class: u32, info: *mut u8, len: u32) -> i32;
    fn GetCurrentProcess() -> RawHandle;
    fn CloseHandle(handle: RawHandle) -> i32;
    fn LocalFree(mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

#[allow(
    unsafe_code,
    reason = "Win32 security APIs create restrictive staged DACLs and preserve target ACLs"
)]
#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: RawHandle, access: u32, token: *mut RawHandle) -> i32;
    fn GetTokenInformation(
        token: RawHandle,
        class: u32,
        info: *mut u8,
        len: u32,
        ret_len: *mut u32,
    ) -> i32;
    fn ConvertSidToStringSidW(sid: *const std::ffi::c_void, string_sid: *mut *mut u16) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        sddl: *const u16,
        revision: u32,
        sd: *mut *mut std::ffi::c_void,
        sd_size: *mut u32,
    ) -> i32;
    fn GetSecurityInfo(
        handle: RawHandle,
        object_type: u32,
        info: u32,
        owner: *mut *mut std::ffi::c_void,
        group: *mut *mut std::ffi::c_void,
        dacl: *mut *mut std::ffi::c_void,
        sacl: *mut *mut std::ffi::c_void,
        sd: *mut *mut std::ffi::c_void,
    ) -> u32;
    fn GetSecurityDescriptorControl(
        sd: *const std::ffi::c_void,
        control: *mut u16,
        revision: *mut u32,
    ) -> i32;
    fn SetSecurityInfo(
        handle: RawHandle,
        object_type: u32,
        info: u32,
        owner: *mut std::ffi::c_void,
        group: *mut std::ffi::c_void,
        dacl: *mut std::ffi::c_void,
        sacl: *mut std::ffi::c_void,
    ) -> u32;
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

    pub(super) fn create(&self, staged: bool) -> Result<File, FsError> {
        let sd = if staged {
            Some(restrictive_security_descriptor(&self.path)?)
        } else {
            None
        };
        let leaf = self.leaf.as_deref().ok_or(FsError::EscapesRoot)?;
        relative_open_with_sd(
            &self.parent,
            leaf,
            GENERIC_WRITE,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
            FILE_SHARE_ALL,
            sd.as_ref().map_or(ptr::null_mut(), |guard| guard.0),
            &self.path,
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

    pub(super) fn rename(&self, to: &Self, mode: RenameMode) -> Result<(), FsError> {
        let leaf = to.leaf.as_deref().ok_or(FsError::EscapesRoot)?;
        // The relative destination keeps the rename anchored to the directory
        // handle. MoveFileExW would resolve the destination again by name.
        let publishing = matches!(mode, RenameMode::PublishReplace);
        let access = if publishing {
            DELETE | READ_CONTROL | WRITE_DAC
        } else {
            DELETE
        };
        let source = self.open(access, FILE_OPEN, 0, FILE_SHARE_ALL)?;
        let name = wide_name(leaf, &to.path)?;
        let name_offset = std::mem::offset_of!(FileRenameInfo, file_name);
        let name_length = name.len() * size_of::<u16>();
        let len = (name_offset + name_length).max(size_of::<FileRenameInfo>());
        let mut storage = vec![0_usize; len.div_ceil(size_of::<usize>())];
        let info = FileRenameInfo {
            replace: u32::from(!matches!(mode, RenameMode::NoReplace)),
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
        let len = u32::try_from(len).map_err(|error| FsError::Io(error.to_string()))?;
        let dacl = if publishing {
            preserve_target_dacl(to, &source)
        } else {
            Ok(())
        };
        let result = dacl.and_then(|()| {
            set_information(&source, buffer, len, FILE_RENAME_INFORMATION, &to.path)
        });
        if publishing && result.is_err() {
            // The destination DACL may prevent reopening the staged file for deletion.
            let _ = set_information(&source, &1_u8, 1, FILE_DISPOSITION_INFORMATION, &self.path);
        }
        result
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

fn relative_open(
    parent: &File,
    name: &OsStr,
    access: u32,
    disposition: u32,
    options: u32,
    share: u32,
    path: &Path,
) -> Result<File, FsError> {
    relative_open_with_sd(
        parent,
        name,
        access,
        disposition,
        options,
        share,
        ptr::null_mut(),
        path,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "maps directly to NtCreateFile's relative-open parameters"
)]
#[allow(
    unsafe_code,
    reason = "NT provides the directory-relative file open and create API"
)]
fn relative_open_with_sd(
    parent: &File,
    name: &OsStr,
    access: u32,
    disposition: u32,
    options: u32,
    share: u32,
    security_descriptor: *mut std::ffi::c_void,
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
        security_descriptor,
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

struct LocalMem(*mut std::ffi::c_void);

impl Drop for LocalMem {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[allow(unsafe_code, reason = "free Win32 LocalAlloc buffer")]
            // SAFETY: self.0 was allocated by a Win32 API that requires LocalFree.
            unsafe {
                let _ = LocalFree(self.0);
            }
        }
    }
}

struct OwnedWinHandle(RawHandle);

impl Drop for OwnedWinHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[allow(unsafe_code, reason = "close owned Win32 token handle")]
            // SAFETY: self.0 is an owned handle opened by OpenProcessToken.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[repr(C)]
struct TokenUserHeader {
    sid: *mut std::ffi::c_void,
    attributes: u32,
}

fn current_user_sid(path: &Path) -> Result<String, FsError> {
    let mut raw_token: RawHandle = ptr::null_mut();
    #[allow(unsafe_code, reason = "query current process user SID for staged ACL")]
    // SAFETY: GetCurrentProcess returns a pseudo-handle; raw_token receives the opened token.
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut raw_token) };
    if ok == 0 {
        return Err(map_io(io::Error::last_os_error(), path));
    }
    let token = OwnedWinHandle(raw_token);
    let mut needed = 0_u32;
    #[allow(unsafe_code, reason = "query required buffer size for TokenUser")]
    // SAFETY: null buffer with zero length queries the required byte size.
    let _ = unsafe {
        GetTokenInformation(
            token.0,
            TOKEN_USER_CLASS,
            ptr::null_mut(),
            0,
            &raw mut needed,
        )
    };
    let size_err = io::Error::last_os_error();
    if needed == 0 && size_err.raw_os_error() != Some(ERROR_INSUFFICIENT_BUFFER) {
        return Err(map_io(size_err, path));
    }
    let mut buffer = vec![0_usize; (needed as usize).div_ceil(size_of::<usize>())];
    #[allow(unsafe_code, reason = "read TokenUser into aligned buffer")]
    // SAFETY: buffer is pointer-aligned and holds at least `needed` bytes.
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TOKEN_USER_CLASS,
            buffer.as_mut_ptr().cast(),
            needed,
            &raw mut needed,
        )
    };
    if ok == 0 {
        return Err(map_io(io::Error::last_os_error(), path));
    }
    #[allow(unsafe_code, reason = "read TokenUser SID pointer from filled buffer")]
    // SAFETY: GetTokenInformation succeeded and initialized a TokenUserHeader at offset 0.
    let sid = unsafe { (*buffer.as_ptr().cast::<TokenUserHeader>()).sid };
    let mut wide_sid: *mut u16 = ptr::null_mut();
    #[allow(unsafe_code, reason = "format current user SID to SDDL string")]
    // SAFETY: sid points inside `buffer` which stays alive for this call.
    let ok = unsafe { ConvertSidToStringSidW(sid, &raw mut wide_sid) };
    if ok == 0 {
        return Err(map_io(io::Error::last_os_error(), path));
    }
    let _guard = LocalMem(wide_sid.cast());
    let mut len = 0_usize;
    #[allow(unsafe_code, reason = "measure NUL-terminated UTF-16 SID string")]
    // SAFETY: ConvertSidToStringSidW returns a valid NUL-terminated UTF-16 string.
    let slice = unsafe {
        while *wide_sid.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(wide_sid, len)
    };
    Ok(OsString::from_wide(slice).to_string_lossy().into_owned())
}

fn restrictive_security_descriptor(path: &Path) -> Result<LocalMem, FsError> {
    let sid = current_user_sid(path)?;
    // Protected DACL blocks inheritance from shared parent directories so staged
    // bytes are readable and writable only by the current user until replacement.
    security_descriptor(&format!("D:P(A;;FA;;;{sid})"), path)
}

fn security_descriptor(sddl: &str, path: &Path) -> Result<LocalMem, FsError> {
    let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
    let mut sd: *mut std::ffi::c_void = ptr::null_mut();
    #[allow(
        unsafe_code,
        reason = "build self-relative security descriptor from SDDL"
    )]
    // SAFETY: wide is NUL-terminated UTF-16 and sd receives a LocalAlloc descriptor.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide.as_ptr(),
            SDDL_REVISION_1,
            &raw mut sd,
            ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        return Err(map_io(io::Error::last_os_error(), path));
    }
    Ok(LocalMem(sd))
}

fn preserve_target_dacl(target: &Located<'_>, staged: &File) -> Result<(), FsError> {
    let cannot_replace = |reason: String| FsError::CannotReplace {
        path: target.path.display().to_string(),
        reason,
    };
    let target_file = match target.open(READ_CONTROL, FILE_OPEN, 0, FILE_SHARE_ALL) {
        Ok(file) => file,
        Err(FsError::NotFound(_)) => return Ok(()),
        Err(error) => {
            return Err(cannot_replace(format!(
                "cannot read target access restrictions: {error}"
            )));
        }
    };
    // The destination may have changed since the caller checked its kind.
    let metadata = target_file
        .metadata()
        .map_err(|error| cannot_replace(format!("cannot verify target file: {error}")))?;
    if is_reparse(&metadata) {
        return Ok(());
    }
    if !metadata.is_file() {
        return Err(cannot_replace("target is no longer a regular file".into()));
    }
    let mut dacl: *mut std::ffi::c_void = ptr::null_mut();
    let mut sd: *mut std::ffi::c_void = ptr::null_mut();
    #[allow(unsafe_code, reason = "read target file DACL from verified handle")]
    // SAFETY: target_file is an open handle with READ_CONTROL; sd is freed via LocalMem.
    let code = unsafe {
        GetSecurityInfo(
            target_file.as_raw_handle(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            ptr::null_mut(),
            ptr::null_mut(),
            &raw mut dacl,
            ptr::null_mut(),
            &raw mut sd,
        )
    };
    if code != 0 {
        let error = io::Error::from_raw_os_error(i32::try_from(code).unwrap_or(i32::MAX));
        return Err(cannot_replace(format!(
            "cannot read target access restrictions: {error}"
        )));
    }
    let _sd_guard = LocalMem(sd);
    let mut control = 0_u16;
    let mut revision = 0_u32;
    #[allow(unsafe_code, reason = "inspect SE_DACL_PROTECTED on target descriptor")]
    // SAFETY: sd is a valid security descriptor returned by GetSecurityInfo.
    let ok = unsafe { GetSecurityDescriptorControl(sd, &raw mut control, &raw mut revision) };
    if ok == 0 {
        let error = io::Error::last_os_error();
        return Err(cannot_replace(format!(
            "cannot inspect target access restrictions: {error}"
        )));
    }
    let info = DACL_SECURITY_INFORMATION
        | if control & SE_DACL_PROTECTED != 0 {
            PROTECTED_DACL_SECURITY_INFORMATION
        } else {
            UNPROTECTED_DACL_SECURITY_INFORMATION
        };
    #[allow(
        unsafe_code,
        reason = "apply target DACL to staged handle before replacement"
    )]
    // SAFETY: staged is open with WRITE_DAC and dacl points inside live `_sd_guard`.
    let set_code = unsafe {
        SetSecurityInfo(
            staged.as_raw_handle(),
            SE_FILE_OBJECT,
            info,
            ptr::null_mut(),
            ptr::null_mut(),
            dacl,
            ptr::null_mut(),
        )
    };
    if set_code != 0 {
        let error = io::Error::from_raw_os_error(i32::try_from(set_code).unwrap_or(i32::MAX));
        return Err(cannot_replace(format!(
            "cannot preserve target access restrictions: {error}"
        )));
    }
    Ok(())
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
    use std::io::Write as _;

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

    fn is_dacl_protected(file: &File) -> bool {
        let mut sd: *mut std::ffi::c_void = ptr::null_mut();
        #[allow(
            unsafe_code,
            reason = "inspect DACL protection flag in Windows ACL test"
        )]
        // SAFETY: file is an open handle with READ_CONTROL.
        let code = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut sd,
            )
        };
        assert_eq!(code, 0, "GetSecurityInfo failed: {code}");
        let _guard = LocalMem(sd);
        let mut control = 0_u16;
        let mut revision = 0_u32;
        #[allow(unsafe_code, reason = "read control bits in Windows ACL test")]
        // SAFETY: sd is a valid security descriptor from GetSecurityInfo.
        let ok = unsafe { GetSecurityDescriptorControl(sd, &raw mut control, &raw mut revision) };
        assert_ne!(ok, 0);
        control & SE_DACL_PROTECTED != 0
    }

    #[allow(
        unsafe_code,
        reason = "Windows ACL test fixtures use security descriptors"
    )]
    fn set_test_dacl(path: &Path, sddl: &str) {
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn GetSecurityDescriptorDacl(
                sd: *const std::ffi::c_void,
                present: *mut i32,
                dacl: *mut *mut std::ffi::c_void,
                defaulted: *mut i32,
            ) -> i32;
        }

        let file = OpenOptions::new()
            .access_mode(READ_CONTROL | WRITE_DAC)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .unwrap();
        let sd = security_descriptor(sddl, path).unwrap();
        let mut present = 0;
        let mut dacl = ptr::null_mut();
        let mut defaulted = 0;
        // SAFETY: sd is alive and the out-pointers refer to writable storage.
        let ok = unsafe {
            GetSecurityDescriptorDacl(sd.0, &raw mut present, &raw mut dacl, &raw mut defaulted)
        };
        assert_ne!(ok, 0);
        assert_ne!(present, 0);
        // SAFETY: file is open with WRITE_DAC and dacl points inside the live descriptor.
        let code = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                dacl,
                ptr::null_mut(),
            )
        };
        assert_eq!(
            code,
            0,
            "SetSecurityInfo failed for {}: {code}",
            path.display()
        );
    }

    #[test]
    fn failed_publish_removes_stage_after_dacl_denies_delete() {
        let base =
            std::env::temp_dir().join(format!("tauminus-win-publish-acl-{}", std::process::id()));
        let sub = base.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let target_path = sub.join("target.txt");
        fs::write(&target_path, b"original").unwrap();

        let sid = current_user_sid(&base).unwrap();
        set_test_dacl(
            &target_path,
            &format!("D:P(D;;SD;;;{sid})(A;;GRGWRCWD;;;{sid})"),
        );
        // Generic directory rights permit staging and traversal without FILE_DELETE_CHILD.
        set_test_dacl(&sub, &format!("D:P(A;;GRGWGXRCWD;;;{sid})"));
        let locked_target = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .open(&target_path)
            .unwrap();

        let root = Root::open(base.clone()).unwrap();
        let sub = normal_path(&root.canonical).join("sub");
        let target = root.locate(&sub.join("target.txt")).unwrap();
        let staged = root.locate(&sub.join("staged.txt")).unwrap();
        staged
            .create(true)
            .unwrap()
            .write_all(b"replacement")
            .unwrap();
        let result = staged.rename(&target, RenameMode::PublishReplace);
        let stage_stat = staged.lstat();
        let target_bytes = fs::read(&target_path);
        drop(locked_target);

        // Restore deletion rights before checking the results so a regression can clean up too.
        let permissive = format!("D:P(A;;FA;;;{sid})");
        if stage_stat.is_ok() {
            set_test_dacl(staged.path(), &permissive);
        }
        set_test_dacl(&target_path, &permissive);
        set_test_dacl(&sub, &permissive);
        drop(staged);
        drop(target);
        drop(root);
        fs::remove_dir_all(&base).unwrap();

        assert!(result.is_err());
        assert!(
            matches!(stage_stat, Err(FsError::NotFound(_))),
            "staged file remains: {stage_stat:?}"
        );
        assert_eq!(target_bytes.unwrap(), b"original");
    }

    #[test]
    fn failed_ordinary_replace_keeps_source_dacl_protected() {
        let base =
            std::env::temp_dir().join(format!("tauminus-win-rename-acl-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        let root = Root::open(base.clone()).unwrap();
        let dir = normal_path(&root.canonical);
        let source = root.locate(&dir.join("source.txt")).unwrap();
        let target = root.locate(&dir.join("target.txt")).unwrap();

        drop(source.create(true).unwrap());
        drop(target.create(false).unwrap());
        let locked_target = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .open(target.path())
            .unwrap();
        let open_source = || {
            source
                .open(
                    READ_CONTROL,
                    FILE_OPEN,
                    FILE_NON_DIRECTORY_FILE,
                    FILE_SHARE_ALL,
                )
                .unwrap()
        };
        assert!(!is_dacl_protected(&locked_target));
        assert!(is_dacl_protected(&open_source()));
        assert!(source.rename(&target, RenameMode::Replace).is_err());
        assert!(is_dacl_protected(&open_source()));

        drop(locked_target);
        drop(target);
        drop(source);
        drop(root);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn staged_create_is_protected_and_replace_preserves_target_dacl() {
        let base = std::env::temp_dir().join(format!("tauminus-win-acl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let root = Root::open(base.clone()).unwrap();
        let dir_path = normal_path(&root.canonical);

        // 1. A staged file is created with a protected DACL (does not inherit parent ACL).
        let stage_path = dir_path.join(".secret.tauminus-save-1");
        let staged = root.locate(&stage_path).unwrap();
        let staged_file = staged.create(true).unwrap();
        drop(staged_file);
        let staged_ro = staged
            .open(
                READ_CONTROL,
                FILE_OPEN,
                FILE_NON_DIRECTORY_FILE,
                FILE_SHARE_ALL,
            )
            .unwrap();
        assert!(
            is_dacl_protected(&staged_ro),
            "staged file must have a protected DACL"
        );
        drop(staged_ro);

        // 2. Create a normal target (unprotected/inherited), then replace it with a
        //    restrictive protected target and verify replacing preserves protection.
        let target_path = dir_path.join("secret.txt");
        let target = root.locate(&target_path).unwrap();
        let target_file = target.create(true).unwrap();
        drop(target_file);

        let next_stage_path = dir_path.join(".secret.tauminus-save-2");
        let next_stage = root.locate(&next_stage_path).unwrap();
        let f = next_stage.create(false).unwrap();
        drop(f);
        // Even if the source starts unprotected, replacing a protected target
        // preserves the target's protected DACL.
        next_stage
            .rename(&target, RenameMode::PublishReplace)
            .unwrap();
        let replaced_ro = target
            .open(
                READ_CONTROL,
                FILE_OPEN,
                FILE_NON_DIRECTORY_FILE,
                FILE_SHARE_ALL,
            )
            .unwrap();
        assert!(
            is_dacl_protected(&replaced_ro),
            "replacing a protected target must preserve SE_DACL_PROTECTED"
        );

        drop(replaced_ro);
        drop(next_stage);
        drop(target);
        drop(staged);
        drop(root);
        let _ = fs::remove_dir_all(&base);
    }
}
