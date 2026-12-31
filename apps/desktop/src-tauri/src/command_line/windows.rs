// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The user's `Path` in the registry. Other entries and the value's type stay
//! as they are, and a value that cannot be read in full, or that another
//! program changed since it was read, is never written. A value Install made,
//! and that holds nothing else, goes with Remove.

use std::path::Path;

use super::{Added, UserShells};

/// The user's `Path` value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Stored {
    /// `REG_EXPAND_SZ`, not `REG_SZ`.
    pub(super) expand: bool,
    /// Its UTF-16 units without the ending NUL.
    pub(super) units: Vec<u16>,
}

/// Where the user's environment is kept.
pub(super) trait UserEnvironment: Send + Sync {
    /// `None` when there is no `Path` value.
    fn read(&self) -> Result<Option<Stored>, String>;
    fn write(&self, value: &Stored) -> Result<(), String>;
    /// Removes the `Path` value.
    fn delete(&self) -> Result<(), String>;
    /// Tells running programs that the environment changed.
    fn broadcast(&self);
}

/// The value of `bytes` of the registry's `kind`, or why it is not taken.
pub(super) fn stored(kind: u32, bytes: &[u8]) -> Result<Stored, String> {
    const REG_SZ: u32 = 1;
    const REG_EXPAND_SZ: u32 = 2;
    let unreadable = || "The user Path is not text, so it was left as it is.".to_owned();
    if !matches!(kind, REG_SZ | REG_EXPAND_SZ) || !bytes.len().is_multiple_of(2) {
        return Err(unreadable());
    }
    let pairs = bytes.as_chunks::<2>().0;
    let mut units: Vec<u16> = pairs.iter().map(|&pair| u16::from_le_bytes(pair)).collect();
    if units.last() == Some(&0) {
        units.pop();
    }
    // What follows a NUL would be lost on the next write.
    if units.contains(&0) {
        return Err(unreadable());
    }
    Ok(Stored {
        expand: kind == REG_EXPAND_SZ,
        units,
    })
}

const SEPARATOR: u16 = b';' as u16;

/// One folder spelled two ways, as Windows compares names.
fn same_folder(entry: &[u16], folder: &[u16]) -> bool {
    let plain = |units: &[u16]| {
        String::from_utf16_lossy(units)
            .trim_end_matches('\\')
            .to_lowercase()
    };
    plain(entry) == plain(folder)
}

/// Where the first entry that names `folder` starts and ends.
fn find(units: &[u16], folder: &[u16]) -> Option<(usize, usize)> {
    let mut start = 0;
    for entry in units.split(|&unit| unit == SEPARATOR) {
        let end = start + entry.len();
        if !entry.is_empty() && same_folder(entry, folder) {
            return Some((start, end));
        }
        start = end + 1;
    }
    None
}

/// `units` with `folder` as its last entry, or `None` when it has it. An ending
/// `;` stays at the end, so that removing gives the old text back.
fn with_entry(units: &[u16], folder: &[u16]) -> Option<Vec<u16>> {
    if find(units, folder).is_some() {
        return None;
    }
    let mut out = units.to_vec();
    match units.last() {
        None => out.extend_from_slice(folder),
        Some(&SEPARATOR) => {
            out.extend_from_slice(folder);
            out.push(SEPARATOR);
        }
        Some(_) => {
            out.push(SEPARATOR);
            out.extend_from_slice(folder);
        }
    }
    Some(out)
}

/// `units` without the last entry that is `entry` as written, or `None`
/// without one. Another spelling of the folder is someone else's entry.
fn without_entry(units: &[u16], entry: &[u16]) -> Option<Vec<u16>> {
    let mut start = 0;
    let mut found = None;
    for one in units.split(|&unit| unit == SEPARATOR) {
        let end = start + one.len();
        if one == entry {
            found = Some((start, end));
        }
        start = end + 1;
    }
    let (start, end) = found?;
    let mut out = units.to_vec();
    if end < out.len() {
        out.drain(start..=end);
    } else {
        out.drain(start.saturating_sub(1)..end);
    }
    Some(out)
}

/// The command's folder as one entry of the user's `Path`.
pub(super) struct UserPath<E>(pub(super) E);

fn folder(copy: &Path) -> Result<&str, String> {
    let folder = copy
        .parent()
        .and_then(Path::to_str)
        .filter(|folder| !folder.contains(';'));
    folder.ok_or_else(|| format!("{} cannot be an entry of Path.", copy.display()))
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

impl<E: UserEnvironment> UserPath<E> {
    /// Refuses when the value is no longer `read`: what another program
    /// wrote meanwhile would be lost.
    fn unchanged_since(&self, read: Option<&Stored>) -> Result<(), String> {
        if self.0.read()?.as_ref() == read {
            Ok(())
        } else {
            Err("The user Path changed while Tauminus was changing it. Try again.".to_owned())
        }
    }
}

impl<E: UserEnvironment> UserShells for UserPath<E> {
    fn finds(&self, copy: &Path) -> Result<bool, String> {
        let folder = units(folder(copy)?);
        Ok(self
            .0
            .read()?
            .is_some_and(|value| find(&value.units, &folder).is_some()))
    }

    fn add(&self, copy: &Path) -> Result<Option<Added>, String> {
        let folder = folder(copy)?;
        let read = self.0.read()?;
        let made = read.is_none();
        let value = read.clone().unwrap_or(Stored {
            expand: true,
            units: Vec::new(),
        });
        let Some(with) = with_entry(&value.units, &units(folder)) else {
            return Ok(None);
        };
        self.unchanged_since(read.as_ref())?;
        self.0.write(&Stored {
            units: with,
            ..value
        })?;
        self.0.broadcast();
        Ok(Some(Added {
            entry: folder.to_owned(),
            made,
        }))
    }

    fn remove(&self, _copy: &Path, entry: Option<&str>, made: bool) -> Result<(), String> {
        let Some(entry) = entry else {
            return Ok(());
        };
        let Some(value) = self.0.read()? else {
            return Ok(());
        };
        if let Some(without) = without_entry(&value.units, &units(entry)) {
            self.unchanged_since(Some(&value))?;
            if made && without.is_empty() {
                self.0.delete()?;
            } else {
                self.0.write(&Stored {
                    units: without,
                    ..value
                })?;
            }
            self.0.broadcast();
        }
        Ok(())
    }

    fn left(&self, copy: &Path) -> String {
        let folder = copy.parent().unwrap_or(copy).display();
        format!("{folder} in your user Path")
    }

    fn warning(&self) -> Option<String> {
        None
    }
}

/// `HKEY_CURRENT_USER\Environment`.
#[cfg(windows)]
pub(super) struct Registry;

#[cfg(windows)]
mod registry {
    #![expect(unsafe_code, reason = "the registry and the broadcast are Win32 calls")]

    use std::ptr;

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_EXPAND_SZ, REG_SZ,
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    use super::{Registry, Stored, UserEnvironment, stored};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn failed(status: u32) -> String {
        let error = std::io::Error::from_raw_os_error(status.cast_signed());
        format!("The user Path cannot be used: {error}.")
    }

    struct Key(HKEY);

    impl Key {
        fn open(access: u32) -> Result<Self, String> {
            let name = wide("Environment");
            let mut key = ptr::null_mut();
            // SAFETY: `name` ends in NUL and `key` receives a handle.
            let status =
                unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, name.as_ptr(), 0, access, &raw mut key) };
            if status == ERROR_SUCCESS {
                Ok(Self(key))
            } else {
                Err(failed(status))
            }
        }
    }

    impl Drop for Key {
        fn drop(&mut self) {
            // SAFETY: the handle was opened here and is closed once.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }

    impl UserEnvironment for Registry {
        fn read(&self) -> Result<Option<Stored>, String> {
            let key = Key::open(KEY_QUERY_VALUE)?;
            let name = wide("Path");
            let (mut kind, mut size) = (0, 0);
            // SAFETY: a null buffer only sets the type and the size.
            let status = unsafe {
                RegQueryValueExW(
                    key.0,
                    name.as_ptr(),
                    ptr::null(),
                    &raw mut kind,
                    ptr::null_mut(),
                    &raw mut size,
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            if status != ERROR_SUCCESS {
                return Err(failed(status));
            }
            let mut bytes = vec![0; size as usize];
            // SAFETY: `bytes` holds the `size` bytes the system may write. A
            // value that grew meanwhile gives ERROR_MORE_DATA.
            let status = unsafe {
                RegQueryValueExW(
                    key.0,
                    name.as_ptr(),
                    ptr::null(),
                    &raw mut kind,
                    bytes.as_mut_ptr(),
                    &raw mut size,
                )
            };
            if status != ERROR_SUCCESS {
                return Err(failed(status));
            }
            bytes.truncate(size as usize);
            stored(kind, &bytes).map(Some)
        }

        fn write(&self, value: &Stored) -> Result<(), String> {
            let key = Key::open(KEY_SET_VALUE)?;
            let name = wide("Path");
            let kind = if value.expand { REG_EXPAND_SZ } else { REG_SZ };
            let bytes: Vec<u8> = value
                .units
                .iter()
                .chain(&[0])
                .flat_map(|unit| unit.to_le_bytes())
                .collect();
            let size = u32::try_from(bytes.len()).map_err(|_| "The user Path is too long.")?;
            // SAFETY: `name` ends in NUL and `bytes` holds `size` bytes.
            let status =
                unsafe { RegSetValueExW(key.0, name.as_ptr(), 0, kind, bytes.as_ptr(), size) };
            if status == ERROR_SUCCESS {
                Ok(())
            } else {
                Err(failed(status))
            }
        }

        fn delete(&self) -> Result<(), String> {
            let key = Key::open(KEY_SET_VALUE)?;
            let name = wide("Path");
            // SAFETY: `name` ends in NUL and the key is open.
            let status = unsafe { RegDeleteValueW(key.0, name.as_ptr()) };
            if matches!(status, ERROR_SUCCESS | ERROR_FILE_NOT_FOUND) {
                Ok(())
            } else {
                Err(failed(status))
            }
        }

        fn broadcast(&self) {
            let what = wide("Environment");
            // SAFETY: `what` ends in NUL and lives through the call, which
            // gives up on a window that hangs.
            unsafe {
                SendMessageTimeoutW(
                    HWND_BROADCAST,
                    WM_SETTINGCHANGE,
                    0,
                    what.as_ptr() as isize,
                    SMTO_ABORTIFHUNG,
                    5000,
                    ptr::null_mut(),
                );
            }
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use super::*;

    /// A registry in memory: the value, and what was done to it.
    #[derive(Default)]
    pub(crate) struct Memory {
        pub(crate) value: Mutex<Option<Stored>>,
        pub(crate) unreadable: Mutex<bool>,
        pub(crate) unwritable: Mutex<bool>,
        pub(crate) writes: Mutex<u32>,
        pub(crate) told: Mutex<u32>,
        /// Someone else's edit, made right after the next read.
        pub(crate) edit: Mutex<Option<Stored>>,
    }

    impl UserEnvironment for Arc<Memory> {
        fn read(&self) -> Result<Option<Stored>, String> {
            if *self.unreadable.lock().unwrap() {
                return Err("cannot read".into());
            }
            let value = self.value.lock().unwrap().clone();
            if let Some(edit) = self.edit.lock().unwrap().take() {
                *self.value.lock().unwrap() = Some(edit);
            }
            Ok(value)
        }

        fn write(&self, value: &Stored) -> Result<(), String> {
            if *self.unwritable.lock().unwrap() {
                return Err("cannot write".into());
            }
            *self.writes.lock().unwrap() += 1;
            *self.value.lock().unwrap() = Some(value.clone());
            Ok(())
        }

        fn delete(&self) -> Result<(), String> {
            if *self.unwritable.lock().unwrap() {
                return Err("cannot write".into());
            }
            *self.writes.lock().unwrap() += 1;
            *self.value.lock().unwrap() = None;
            Ok(())
        }

        fn broadcast(&self) {
            *self.told.lock().unwrap() += 1;
        }
    }

    const OURS: &str = r"C:\Users\A B\AppData\Local\Tauminus\bin";

    fn copy() -> PathBuf {
        // Spelled with this system's separator, so the folder is the parent.
        PathBuf::from(OURS).join("tauminus.exe")
    }

    #[test]
    fn our_entry_is_added_once_and_removing_it_gives_the_old_value_back() {
        for before in ["", "a", r"%SystemRoot%\x;C:\b", "a;b;", "a;;b", ";", "a;"] {
            let added = with_entry(&units(before), &units(OURS)).unwrap();
            assert_eq!(with_entry(&added, &units(OURS)), None, "{before}");
            assert_eq!(
                without_entry(&added, &units(OURS)),
                Some(units(before)),
                "{before}"
            );
        }
        assert_eq!(with_entry(&units("a;b"), &units("c")), Some(units("a;b;c")));
        assert_eq!(
            with_entry(&units("a;b;"), &units("c")),
            Some(units("a;b;c;"))
        );
    }

    #[test]
    fn another_spelling_of_the_folder_is_found_and_never_removed() {
        let shout = OURS.to_uppercase();
        let theirs = format!(r"x;{shout}\;{OURS}-other;{OURS}\sub");
        assert_eq!(with_entry(&units(&theirs), &units(OURS)), None);
        assert_eq!(without_entry(&units(&theirs), &units(OURS)), None);
        let value = format!("{theirs};{OURS};y");
        assert_eq!(
            without_entry(&units(&value), &units(OURS)),
            Some(units(&format!("{theirs};y")))
        );
        // Of two written alike, the later one is the one that was appended.
        let twice = format!("{OURS};x;{OURS}");
        assert_eq!(
            without_entry(&units(&twice), &units(OURS)),
            Some(units(&format!("{OURS};x")))
        );
        for alone in [format!("{OURS};"), OURS.to_owned()] {
            assert_eq!(
                without_entry(&units(&alone), &units(OURS)),
                Some(units("")),
                "{alone}"
            );
        }
        // Units that are no character stay as they are.
        let odd = [0xD800, SEPARATOR, 0x61];
        let added = with_entry(&odd, &units(OURS)).unwrap();
        assert_eq!(without_entry(&added, &units(OURS)).unwrap(), odd);
    }

    #[test]
    fn a_value_is_taken_only_when_it_can_be_read_in_full() {
        let bytes = |text: &[u16]| {
            text.iter()
                .flat_map(|unit| unit.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let text = units("a;b");
        for ending in [&[0][..], &[]] {
            let data = bytes(&[&text[..], ending].concat());
            for (kind, expand) in [(1, false), (2, true)] {
                assert_eq!(
                    stored(kind, &data),
                    Ok(Stored {
                        expand,
                        units: text.clone()
                    })
                );
            }
        }
        for (kind, data) in [
            (2, vec![0x61]),
            (2, bytes(&[0x61, 0, 0x62, 0])),
            (2, bytes(&[0x61, 0, 0])),
            (3, bytes(&text)),
            (7, bytes(&text)),
        ] {
            assert!(stored(kind, &data).is_err(), "{kind} {data:?}");
        }
    }

    #[test]
    fn the_path_keeps_its_type_and_is_written_only_for_a_change() {
        for expand in [true, false] {
            let memory = Arc::new(Memory::default());
            let before = Stored {
                expand,
                units: units(r"%A%\x;C:\y"),
            };
            *memory.value.lock().unwrap() = Some(before.clone());
            let path = UserPath(Arc::clone(&memory));
            assert_eq!(path.finds(&copy()), Ok(false));
            let added = path.add(&copy()).unwrap().map(|added| added.entry);
            assert_eq!(added.as_deref(), Some(OURS));
            assert_eq!(path.add(&copy()), Ok(None));
            assert_eq!(path.finds(&copy()), Ok(true));
            assert_eq!(
                memory.value.lock().unwrap().clone(),
                Some(Stored {
                    expand,
                    units: units(&format!(r"%A%\x;C:\y;{OURS}"))
                })
            );
            path.remove(&copy(), None, false).unwrap();
            path.remove(&copy(), Some(OURS), false).unwrap();
            path.remove(&copy(), Some(OURS), false).unwrap();
            assert_eq!(memory.value.lock().unwrap().clone(), Some(before));
            assert_eq!(*memory.writes.lock().unwrap(), 2);
            assert_eq!(*memory.told.lock().unwrap(), 2);
        }
    }

    #[test]
    fn an_edit_made_meanwhile_is_never_written_over() {
        let memory = Arc::new(Memory::default());
        let path = UserPath(Arc::clone(&memory));
        let stored = |text: &str| Stored {
            expand: true,
            units: units(text),
        };
        *memory.value.lock().unwrap() = Some(stored("A"));
        *memory.edit.lock().unwrap() = Some(stored("A;B"));
        assert!(path.add(&copy()).unwrap_err().contains("changed"));
        assert_eq!(memory.value.lock().unwrap().clone(), Some(stored("A;B")));
        // And none made meanwhile.
        *memory.value.lock().unwrap() = None;
        *memory.edit.lock().unwrap() = Some(stored("C"));
        assert!(path.add(&copy()).unwrap_err().contains("changed"));
        let ours = format!("A;{OURS}");
        *memory.value.lock().unwrap() = Some(stored(&ours));
        *memory.edit.lock().unwrap() = Some(stored(&format!("{ours};C")));
        let refused = path.remove(&copy(), Some(OURS), false).unwrap_err();
        assert!(refused.contains("changed"), "{refused}");
        let now = memory.value.lock().unwrap().clone();
        assert_eq!(now, Some(stored(&format!("{ours};C"))));
        assert_eq!(*memory.writes.lock().unwrap(), 0);
    }

    #[test]
    fn a_missing_value_is_made_and_an_unreadable_one_is_never_written() {
        let memory = Arc::new(Memory::default());
        let path = UserPath(Arc::clone(&memory));
        path.remove(&copy(), Some(OURS), false).unwrap();
        assert_eq!(*memory.writes.lock().unwrap(), 0);
        path.add(&copy()).unwrap();
        assert_eq!(
            memory.value.lock().unwrap().clone(),
            Some(Stored {
                expand: true,
                units: units(OURS)
            })
        );
        *memory.unreadable.lock().unwrap() = true;
        assert!(path.finds(&copy()).is_err());
        assert!(path.add(&copy()).is_err());
        assert!(path.remove(&copy(), Some(OURS), false).is_err());
        assert_eq!(*memory.writes.lock().unwrap(), 1);
        assert!(path.add(Path::new("a;b/tauminus")).is_err());
    }
}
