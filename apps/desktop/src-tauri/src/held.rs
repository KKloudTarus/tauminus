// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local terminals that go on when the app ends (ADR 0053): what starts them,
//! and finding them again before the page asks which sessions there are.

use std::path::Path;
use std::sync::Arc;

use tauminus_app::agents::AgentSessions;
use tauminus_app::ports::{KeptShells, PtyLauncher, ScreenModel};
use tauminus_app::{LocalShells, SessionManager};
use tauminus_pty::{IntegratedPtyLauncher, NativeShellFinder, ShellIntegration};
use tokio::sync::watch;

/// The sessions of the app before this one, and whether they were looked for.
pub(crate) struct Kept {
    shells: Option<Arc<dyn KeptShells>>,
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
        let Some(kept) = self.shells.clone() else {
            self.looked.send_replace(true);
            return;
        };
        let looked = Looked(Arc::clone(self));
        tauri::async_runtime::spawn_blocking(move || {
            shells.restore(&*kept, Some((&agents, &*screens)));
            drop(looked);
        });
    }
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
    let (launcher, kept) = launchers(app, plain, local_data_dir, home);
    let shells =
        LocalShells::new(launcher, Arc::clone(sessions)).with_finder(Arc::new(NativeShellFinder));
    let kept = Arc::new(Kept {
        shells: kept,
        looked: watch::Sender::new(false),
    });
    (shells, kept)
}

type Launchers = (Arc<dyn PtyLauncher>, Option<Arc<dyn KeptShells>>);

#[cfg(all(unix, not(test)))]
fn launchers<R: tauri::Runtime>(
    app: &tauri::App<R>,
    plain: IntegratedPtyLauncher,
    local_data_dir: &Path,
    home: Option<&Path>,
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
        Arc::new(own_key),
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
) -> Launchers {
    (Arc::new(plain), None)
}

/// The key from which every held session's secret comes, made on first use.
/// It is on this device only, and not in what sync carries.
#[cfg(all(unix, not(test)))]
fn own_key() -> Result<tauminus_domain::hold::Secret, String> {
    use tauminus_domain::hold::Secret;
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
