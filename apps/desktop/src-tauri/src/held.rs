// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Terminals that go on when the app ends (ADR 0053): what starts them, and
//! finding them again before the page asks which sessions there are.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use tauminus_app::agents::AgentSessions;
use tauminus_app::held::Looks;
use tauminus_app::held_host::HostShells;
use tauminus_app::ports::{KeptShells, PtyLauncher, ScreenModel};
use tauminus_app::{LocalShells, SessionManager};
use tauminus_domain::hold::{Rgb, Secret};
use tauminus_pty::{IntegratedPtyLauncher, NativeShellFinder, ShellIntegration};
use tokio::sync::watch;

/// The sessions of the app before this one, and whether they were looked for.
pub(crate) struct Kept {
    shells: Option<Arc<dyn KeptShells>>,
    /// The same on saved hosts.
    hosts: OnceLock<HostShells>,
    key: OwnKey,
    looked: watch::Sender<bool>,
}

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kept")
            .field("looked", &*self.looked.borrow())
            .finish_non_exhaustive()
    }
}

impl Kept {
    /// Waits until every session there is to go on with is known. A page that
    /// asked before would open new shells in place of those.
    pub(crate) async fn known(&self) {
        let _ = self.looked.subscribe().wait_for(|looked| *looked).await;
    }

    /// What keeps terminals on saved hosts.
    pub(crate) fn on_hosts(&self) -> Option<&HostShells> {
        self.hosts.get()
    }

    fn set_looks(&self, looks: &Looks) {
        if let Some(shells) = &self.shells {
            shells.set_looks(looks);
        }
        if let Some(hosts) = self.hosts.get() {
            hosts.set_looks(looks);
        }
    }

    /// Looks for them, off the async workers.
    pub(crate) fn look(
        self: &Arc<Self>,
        shells: LocalShells,
        agents: Arc<AgentSessions>,
        screens: Arc<dyn ScreenModel>,
    ) {
        /// Says so however the search ends.
        struct Looked(Arc<Kept>);
        impl Drop for Looked {
            fn drop(&mut self) {
                self.0.looked.send_replace(true);
            }
        }
        let looked = Looked(Arc::clone(self));
        let (local, hosts) = (self.shells.clone(), self.hosts.get().cloned());
        tauri::async_runtime::spawn(async move {
            // Those on hosts first: none of them waits for an answer.
            if let Some(hosts) = hosts {
                let agents = Some((&agents, &*screens));
                hosts.restore(shells.sessions(), agents).await;
            }
            if let Some(local) = local {
                let work = move || shells.restore(&*local, Some((&agents, &*screens)));
                let _ = tauri::async_runtime::spawn_blocking(work).await;
            }
            drop(looked);
        });
    }
}

/// The colours the page draws terminals with, each as `#rrggbb`.
#[derive(Debug, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TerminalLooks {
    foreground: Option<String>,
    background: Option<String>,
    cursor: Option<String>,
    /// From black to bright white.
    palette: Vec<String>,
}

fn colour(text: &str) -> Option<Rgb> {
    let digits = text.strip_prefix('#')?;
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some(Rgb(r, g, b))
}

impl From<TerminalLooks> for Looks {
    /// What is no colour is left out. A palette ends there, since the place
    /// of a colour is its number.
    fn from(looks: TerminalLooks) -> Self {
        let one = |text: Option<String>| text.as_deref().and_then(colour);
        Self {
            foreground: one(looks.foreground),
            background: one(looks.background),
            cursor: one(looks.cursor),
            palette: looks
                .palette
                .iter()
                .take(16)
                .map_while(|text| colour(text))
                .collect(),
        }
    }
}

/// Tells the terminals their colours, which a program may ask for while the
/// app is closed.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn terminal_looks(kept: tauri::State<'_, Arc<Kept>>, looks: TerminalLooks) {
    kept.set_looks(&looks.into());
}

/// The local terminals, held where this build and system can.
pub(crate) fn local_shells<R: tauri::Runtime>(
    app: &tauri::App<R>,
    local_data_dir: &Path,
    home: Option<&Path>,
    sessions: &Arc<SessionManager>,
) -> (LocalShells, Arc<Kept>) {
    let plain = IntegratedPtyLauncher::new(ShellIntegration::new(
        local_data_dir.join("shell-integration"),
    ));
    let key = own_key(local_data_dir);
    let (launcher, kept) = launchers(app, plain, local_data_dir, home, Arc::clone(&key));
    let shells =
        LocalShells::new(launcher, Arc::clone(sessions)).with_finder(Arc::new(NativeShellFinder));
    let kept = Arc::new(Kept {
        shells: kept,
        hosts: OnceLock::new(),
        key,
        looked: watch::Sender::new(false),
    });
    (shells, kept)
}

/// Gives this user's own key. It may ask the keychain, and blocks.
type OwnKey = Arc<dyn Fn() -> Result<Secret, String> + Send + Sync>;

/// Reads the key once: the keychain asks about every new build that is not
/// signed, and each terminal would wait for the answer.
fn own_key(local_data_dir: &Path) -> OwnKey {
    let file = local_data_dir.join("holder").join("key");
    let known = std::sync::Mutex::new(None::<Secret>);
    Arc::new(move || {
        let mut known = known
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(key) = &*known {
            return Ok(key.clone());
        }
        let key = read_key(&file)?;
        *known = Some(key.clone());
        Ok(key)
    })
}

#[cfg(not(test))]
fn read_key(file: &Path) -> Result<Secret, String> {
    #[cfg(unix)]
    if cfg!(debug_assertions) {
        return key_in_file(file).map_err(|error| error.to_string());
    }
    let _ = file;
    key_in_keychain()
}

/// Tests leave the keychain alone.
#[cfg(test)]
fn read_key(_file: &Path) -> Result<Secret, String> {
    Err("tests keep no sessions".into())
}

/// Keeps terminals on saved hosts too, before their sessions are looked for.
pub(crate) fn keep_on_hosts<R: tauri::Runtime>(
    app: &tauri::App<R>,
    local_data_dir: &Path,
    saved: Arc<tauminus_app::SshHosts>,
) {
    use tauri::Manager as _;
    let kept = app.state::<Arc<Kept>>();
    let key = Arc::clone(&kept.key);
    let folder = local_data_dir.join("holder").join("hosts");
    let shells = HostShells::new(
        saved,
        Arc::new(tauminus_store::HostSessionFiles::new(folder)),
        Arc::new(move |id| Ok(key()?.of_session(id))),
        Arc::new(|| Ok(rand::random())),
    );
    match shells {
        Ok(shells) => {
            app.state::<tauminus_app::SshSessions>()
                .keep_with(shells.clone());
            let _ = kept.hosts.set(shells);
        }
        Err(error) => tracing::warn!(%error, "terminals on hosts end with the app"),
    }
}

type Launchers = (Arc<dyn PtyLauncher>, Option<Arc<dyn KeptShells>>);

#[cfg(all(unix, not(test)))]
fn launchers<R: tauri::Runtime>(
    app: &tauri::App<R>,
    plain: IntegratedPtyLauncher,
    local_data_dir: &Path,
    home: Option<&Path>,
    key: OwnKey,
) -> Launchers {
    use tauri::Manager as _;
    let helper = home
        .zip(app.path().resource_dir().ok())
        .and_then(|(home, resources)| {
            let (path, digest) = crate::agents::native_helper(&resources)?;
            Some((home, path, digest))
        });
    let Some((home, path, digest)) = helper else {
        tracing::info!("this build carries no helper; terminals end with the app");
        return (Arc::new(plain), None);
    };
    let folder = local_data_dir.join("holder");
    let held = tauminus_pty::held::HeldPtyLauncher::new(
        plain.clone(),
        home,
        Arc::new(move || tauminus_pty::installed_helper(&path, digest, &folder)),
        key,
    );
    match held {
        Ok(held) => {
            let held = Arc::new(held);
            (Arc::clone(&held) as _, Some(held))
        }
        Err(error) => {
            tracing::warn!(%error, "terminals end with the app");
            (Arc::new(plain), None)
        }
    }
}

/// Tests start no process that outlives them, and leave the keychain alone.
#[cfg(any(windows, test))]
fn launchers<R: tauri::Runtime>(
    _app: &tauri::App<R>,
    plain: IntegratedPtyLauncher,
    _local_data_dir: &Path,
    _home: Option<&Path>,
    _key: OwnKey,
) -> Launchers {
    (Arc::new(plain), None)
}

/// The key from which every held session's secret comes, made on first use.
/// It is on this device only, and not in what sync carries.
#[cfg(not(test))]
fn key_in_keychain() -> Result<Secret, String> {
    use tauminus_store::KeyStore as _;
    const NAME: &str = "held-sessions";
    let keychain = tauminus_store::OsKeychain::new();
    if let Some(key) = keychain.get(NAME)? {
        let key: [u8; 32] = key.as_slice().try_into().map_err(|_| "the key is broken")?;
        return Ok(Secret::from_bytes(key));
    }
    let key = zeroize::Zeroizing::new(rand::random::<[u8; 32]>());
    keychain.set(NAME, &*key)?;
    Ok(Secret::from_bytes(*key))
}

/// The same for a debug build, in a file only this user reads.
#[cfg(unix)]
fn key_in_file(path: &Path) -> std::io::Result<Secret> {
    use std::io::{Read as _, Write as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut key = zeroize::Zeroizing::new([0; 32]);
    match std::fs::File::open(path) {
        Ok(mut file) => file.read_exact(&mut *key)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            *key = rand::random();
            if let Some(folder) = path.parent() {
                std::fs::create_dir_all(folder)?;
            }
            let mut options = std::fs::OpenOptions::new();
            let mut file = options
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path)?;
            file.write_all(&*key)?;
        }
        Err(error) => return Err(error),
    }
    Ok(Secret::from_bytes(*key))
}

#[cfg(all(unix, test))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use tauminus_app::held::Looks;
    use tauminus_domain::hold::Rgb;

    use super::{TerminalLooks, key_in_file};

    #[test]
    fn colours_are_read_and_anything_else_is_left_out() {
        let text = |text: &str| Some(text.to_owned());
        let looks = Looks::from(TerminalLooks {
            foreground: text("#e8E8e8"),
            background: text("#121"),
            cursor: text("#+12345"),
            palette: ["#000000", "#010203", "red", "#ffffff"]
                .map(Into::into)
                .into(),
        });
        let expected = Looks {
            foreground: Some(Rgb(0xe8, 0xe8, 0xe8)),
            background: None,
            cursor: None,
            palette: vec![Rgb(0, 0, 0), Rgb(1, 2, 3)],
        };
        assert_eq!(looks, expected);
    }

    #[test]
    fn a_debug_build_keeps_one_key_that_only_its_user_reads() {
        let folder = std::env::temp_dir().join(format!("tauminus-key-{}", std::process::id()));
        let path = folder.join("holder/key");
        key_in_file(&path).unwrap();
        let first = std::fs::read(&path).unwrap();
        key_in_file(&path).unwrap();
        let again = std::fs::read(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        std::fs::remove_dir_all(&folder).unwrap();
        assert_eq!((first.len(), &first), (32, &again));
        assert_eq!(mode & 0o777, 0o600);
    }
}
