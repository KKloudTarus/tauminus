// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Terminals that go on when the app ends (ADR 0053): what starts them, and
//! finding them again before the page asks which sessions there are.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use tauminus_app::agents::AgentSessions;
use tauminus_app::guard_broker::{HelperSource as _, Target};
use tauminus_app::held::{HistoryLimit, Looks, Renewed, is_older, renew_older};
use tauminus_app::held_host::{HostShells, NoHelper};
use tauminus_app::ports::{KeptShells, PtyLauncher, ScreenModel};
use tauminus_app::{LocalShells, SessionManager, SessionSummary};
use tauminus_domain::agent_helper::HELPER_VERSION;
use tauminus_domain::hold::{Launch, Rgb, Secret, Upgrade};
use tauminus_domain::settings::Value;
use tauminus_domain::{HostId, SessionKind};
use tauminus_pty::{IntegratedPtyLauncher, NativeShellFinder, ShellIntegration};
use tokio::sync::watch;

use crate::guard::BundledHelpers;
use crate::ipc::{CommandError, ErrorCode};

/// The sessions of the app before this one, and whether they were looked for.
pub(crate) struct Kept {
    shells: Option<Arc<dyn KeptShells>>,
    /// The same on saved hosts.
    hosts: OnceLock<HostShells>,
    key: OwnKey,
    /// Where this app has the helpers for hosts.
    helpers: Option<PathBuf>,
    looked: watch::Sender<bool>,
    search: OnceLock<Search>,
    /// Whether those of this computer, and those on hosts, could be listed.
    here: tokio::sync::Mutex<Listed>,
    on_hosts: tokio::sync::Mutex<Listed>,
}

/// Where the sessions that are found go.
struct Search {
    shells: LocalShells,
    agents: Arc<AgentSessions>,
    screens: Arc<dyn ScreenModel>,
}

#[derive(Clone, Copy, Default)]
struct Listed {
    all: bool,
    /// When the last look ended.
    looked: Option<Instant>,
}

impl Listed {
    /// Whether to look, for one who asked then. A look that ended after that
    /// counts: every tab of a page asks, and one look may take long.
    fn wants_look(&self, asked: Instant) -> bool {
        !self.all && self.looked.is_none_or(|at| at < asked)
    }

    fn set(&mut self, all: bool) {
        *self = Self {
            all,
            looked: Some(Instant::now()),
        };
    }
}

/// Looks for the sessions before a page is told that they cannot be listed.
const LOOKS: u32 = 3;
const BETWEEN_LOOKS: Duration = Duration::from_millis(300);
/// A look that took this long is not worth another before the page asks.
const SLOW_LOOK: Duration = Duration::from_secs(5);

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kept")
            .field("looked", &*self.looked.borrow())
            .finish_non_exhaustive()
    }
}

impl Kept {
    fn new(shells: Option<Arc<dyn KeptShells>>, key: OwnKey, helpers: Option<PathBuf>) -> Self {
        Self {
            shells,
            hosts: OnceLock::new(),
            key,
            helpers,
            looked: watch::Sender::new(false),
            search: OnceLock::new(),
            here: tokio::sync::Mutex::default(),
            on_hosts: tokio::sync::Mutex::default(),
        }
    }

    /// Waits until every session there is to go on with is known, or those of
    /// one `kind`. A page that asked before would open new shells in place of
    /// those. `false` when they could not be listed, now either.
    pub(crate) async fn known(&self, kind: Option<SessionKind>) -> bool {
        let (here, hosts) = match kind {
            None => (true, true),
            Some(SessionKind::Local) => (true, false),
            Some(SessionKind::Ssh) => (false, true),
            // Nothing keeps these, so one that is not here is gone.
            Some(SessionKind::Telnet | SessionKind::Serial | SessionKind::Mosh) => return true,
        };
        let asked = Instant::now();
        let _ = self.looked.subscribe().wait_for(|looked| *looked).await;
        // Those on hosts first: none of them waits for an answer.
        let hosts = !hosts || self.find_on_hosts(asked).await;
        let here = !here || self.find_here(asked).await;
        hosts && here
    }

    /// Looks for those on hosts if they could not be listed yet, and says
    /// whether they are known.
    async fn find_on_hosts(&self, asked: Instant) -> bool {
        let (Some(search), Some(hosts)) = (self.search.get(), self.hosts.get()) else {
            return true;
        };
        let mut listed = self.on_hosts.lock().await;
        if listed.wants_look(asked) {
            let agents = Some((&search.agents, &*search.screens));
            listed.set(hosts.restore(search.shells.sessions(), agents).await);
        }
        listed.all
    }

    /// The same for those of this computer.
    async fn find_here(&self, asked: Instant) -> bool {
        let (Some(search), Some(local)) = (self.search.get(), self.shells.clone()) else {
            return true;
        };
        let mut listed = self.here.lock().await;
        if listed.wants_look(asked) {
            let (shells, agents) = (search.shells.clone(), Arc::clone(&search.agents));
            let screens = Arc::clone(&search.screens);
            let work = move || shells.restore(&local, Some((&agents, &*screens)));
            let all = tauri::async_runtime::spawn_blocking(work).await;
            listed.set(all.unwrap_or(false));
        }
        listed.all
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
        let _ = self.search.set(Search {
            shells,
            agents,
            screens,
        });
        tauri::async_runtime::spawn(async move {
            for look in 1..=LOOKS {
                let start = Instant::now();
                let hosts = looked.0.find_on_hosts(start).await;
                let known = looked.0.find_here(start).await && hosts;
                if known || look == LOOKS || start.elapsed() > SLOW_LOOK {
                    break;
                }
                tokio::time::sleep(BETWEEN_LOOKS).await;
            }
            drop(looked);
        });
    }
}

/// The terminals of one place that one release of the helper keeps.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeptReleaseView {
    version: String,
    terminals: u32,
    /// They run an earlier release than this app has.
    older: bool,
    /// They can go on with the one this app has while their programs run.
    /// A holder on Windows cannot, so one there keeps its release until its
    /// terminal ends.
    updatable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeptReleasesView {
    /// What this app starts terminals with.
    current: String,
    kept: Vec<KeptReleaseView>,
}

/// How an update of kept terminals went.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct KeptRenewedView {
    updated: u32,
    /// Why each of the others stays as it is.
    failed: Vec<String>,
}

fn place(host: Option<String>) -> Result<Option<HostId>, CommandError> {
    let invalid = |error| CommandError::new(ErrorCode::InvalidArgument, format!("{error}"));
    host.map(|id| HostId::parse(&id).map_err(invalid))
        .transpose()
}

/// Whether the holders of a place can replace themselves: those of a host
/// can, and those of this computer unless it is Windows, which has no `exec`.
fn renews(host: Option<&HostId>) -> bool {
    host.is_some() || cfg!(unix)
}

/// The releases the holders of a place run, as the updates panel lists them.
fn kept_of(all: &[SessionSummary], host: Option<&HostId>) -> Vec<KeptReleaseView> {
    releases(all, host, renews(host))
}

fn releases(all: &[SessionSummary], host: Option<&HostId>, renews: bool) -> Vec<KeptReleaseView> {
    let mut kept: Vec<KeptReleaseView> = Vec::new();
    for one in all.iter().filter(|one| one.meta.saved_host() == host) {
        let Some(version) = &one.keeper else {
            continue;
        };
        if let Some(known) = kept.iter_mut().find(|known| known.version == *version) {
            known.terminals += 1;
        } else {
            let older = is_older(version, HELPER_VERSION);
            kept.push(KeptReleaseView {
                version: version.clone(),
                terminals: 1,
                older,
                updatable: older && renews,
            });
        }
    }
    // The older first.
    kept.sort_by(|a, b| (b.older, &a.version).cmp(&(a.older, &b.version)));
    kept
}

/// The releases that keep the terminals of a saved host, `null` for this
/// computer.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn kept_releases(
    sessions: tauri::State<'_, Arc<SessionManager>>,
    host: Option<String>,
) -> Result<KeptReleasesView, CommandError> {
    let host = place(host)?;
    Ok(KeptReleasesView {
        current: HELPER_VERSION.to_owned(),
        kept: kept_of(&sessions.list(), host.as_ref()),
    })
}

/// Has the older of them go on with the release this app has, one after
/// another. What runs in them does not notice.
#[tauri::command]
#[specta::specta]
pub(crate) async fn kept_renew(
    sessions: tauri::State<'_, Arc<SessionManager>>,
    kept: tauri::State<'_, Arc<Kept>>,
    host: Option<String>,
) -> Result<KeptRenewedView, CommandError> {
    let host = place(host)?;
    let failed = |why: String| CommandError::new(ErrorCode::Internal, why);
    let to = if let Some(host) = &host {
        let shells = kept.on_hosts();
        let shells = shells.ok_or_else(|| failed("terminals on hosts are not kept".into()))?;
        shells.installed(host).await.map_err(|why| {
            failed(match why {
                NoHelper::Absent => {
                    format!(
                        "Install guard helper {HELPER_VERSION} on this host in Host tools first."
                    )
                }
                why => format!("The new version cannot be used: {why}."),
            })
        })?;
        let source = BundledHelpers::new(kept.helpers.clone());
        let mut to = Vec::new();
        // Which machine the host is does not matter: only one of them fits.
        for target in Target::ALL {
            let helper = source.helper(target).await;
            to.extend(helper.and_then(|helper| release(helper.sha256())));
        }
        to
    } else {
        let shells = kept.shells.clone();
        let shells = shells.ok_or_else(|| failed("terminals are not kept here".into()))?;
        let release = tauri::async_runtime::spawn_blocking(move || shells.release()).await;
        vec![
            release
                .map_err(|error| failed(error.to_string()))?
                .map_err(failed)?,
        ]
    };
    let Renewed { done, failed } = renew_older(&sessions, host.as_ref(), &to).await;
    Ok(KeptRenewedView {
        updated: u32::try_from(done).unwrap_or(u32::MAX),
        failed,
    })
}

/// This app's release, as the hash of one build of it.
fn release(sha256: &str) -> Option<Upgrade> {
    let mut bytes = [0; 32];
    if sha256.len() != 64 || !sha256.is_ascii() {
        return None;
    }
    for (n, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(sha256.get(2 * n..2 * n + 2)?, 16).ok()?;
    }
    Some(Upgrade {
        version: HELPER_VERSION.to_owned(),
        sha256: bytes,
    })
}

/// The colours the page draws terminals with, each as `#rrggbb` or `#rgb`.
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
    if !matches!(digits.len(), 3 | 6) || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    // The packaged style sheet is minified: white is `#fff` there.
    let each = if digits.len() == 3 { 2 } else { 1 };
    let digits: String = digits
        .chars()
        .flat_map(|digit| std::iter::repeat_n(digit, each))
        .collect();
    let [_, r, g, b] = u32::from_str_radix(&digits, 16).ok()?.to_be_bytes();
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
    #[cfg(test)]
    let kept = tauri::Manager::try_state::<Arc<dyn KeptShells>>(app)
        .map(|injected| Arc::clone(&injected))
        .or(kept);
    #[cfg(test)]
    let launcher = tauri::Manager::try_state::<Arc<dyn PtyLauncher>>(app)
        .map_or(launcher, |injected| Arc::clone(&injected));
    let calls = crate::call_setup::set_up(app, local_data_dir, home);
    if let (Some(home), Some(endpoint), Some(holders)) = (home, calls.endpoint.as_deref(), &kept) {
        crate::agents::sweep_launch_files(home, local_data_dir, endpoint, Arc::clone(holders));
    }
    let shells = LocalShells::new(launcher, Arc::clone(sessions))
        .with_finder(Arc::new(NativeShellFinder))
        .with_calls(calls);
    let resources = tauri::Manager::path(app).resource_dir().ok();
    let helpers = resources.map(|dir| dir.join(crate::guard::BUNDLE_DIR));
    let kept = Arc::new(Kept::new(kept, key, helpers));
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
        history_limit(app),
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

/// What the settings say when a terminal starts.
fn history_limit<R: tauri::Runtime>(app: &tauri::App<R>) -> HistoryLimit {
    use tauri::Manager as _;
    let app = app.handle().clone();
    Arc::new(move |host| {
        let settings = app.try_state::<crate::settings::Settings>();
        let set = settings.and_then(|settings| {
            let book = settings.book().ok()?;
            Some(book.get(HISTORY_SETTING, host).ok()?.0)
        });
        history_bytes(set.as_ref())
    })
}

const HISTORY_SETTING: &str = "terminal.keptHistoryMiB";

/// The default for settings that cannot be read.
fn history_bytes(set: Option<&Value>) -> u32 {
    match set {
        Some(Value::Int(mib)) => u32::try_from(*mib)
            .ok()
            .and_then(|mib| mib.checked_mul(1024 * 1024))
            .map_or(Launch::HISTORY, |bytes| {
                bytes.clamp(Launch::HISTORY, Launch::MAX_HISTORY)
            }),
        _ => Launch::HISTORY,
    }
}

type Launchers = (Arc<dyn PtyLauncher>, Option<Arc<dyn KeptShells>>);

#[cfg(not(test))]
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
            Some((home, path, digest, resources))
        });
    let Some((home, path, digest, resources)) = helper else {
        tracing::info!("this build carries no helper; terminals end with the app");
        return (Arc::new(plain), None);
    };
    let folder = local_data_dir.join("holder");
    #[cfg(unix)]
    let installed: tauminus_pty::held::HelperPath = {
        // Only the Windows copy has files from elsewhere beside it.
        drop(resources);
        Arc::new(move || tauminus_pty::installed_helper(&path, digest, &folder))
    };
    #[cfg(windows)]
    let installed: tauminus_pty::held::HelperPath = {
        let pinned = std::sync::Mutex::new(None);
        Arc::new(move || installed_helper(&path, digest, &resources, &folder, &pinned))
    };
    let held = tauminus_pty::held::HeldPtyLauncher::new(
        plain.clone(),
        home,
        installed,
        key,
        history_limit(app),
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

/// The copy of the helper and of the console host beside it that the app keeps
/// pinned while it runs.
#[cfg(windows)]
struct Installed {
    helper: tauminus_guard::windows_image::PinnedImage,
    _console_host: Vec<tauminus_guard::windows_image::PinnedImage>,
}

/// Gives a copy of the helper at `source` below `folder`, in a folder of its
/// own for each build of it, and keeps it pinned while the app runs. A
/// holder runs from the copy for as long as its session lives, which on
/// Windows keeps the file from being replaced: an update of the app writes
/// its own helper beside it, and the holders of the release before go on.
/// The console host in `resources` goes beside it when the package has a good
/// one, pinned there while the app runs; otherwise into a folder with none.
///
/// Blocks for as long as it takes to read each file twice. One caller at a
/// time makes the copy: the one pinned refuses to be replaced.
#[cfg(windows)]
fn installed_helper(
    source: &Path,
    digest: &str,
    resources: &Path,
    folder: &Path,
    pinned: &std::sync::Mutex<Option<Installed>>,
) -> Option<PathBuf> {
    use tauminus_guard::windows_image::PinnedFolder;
    let mut pinned = pinned
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(installed) = &*pinned {
        return Some(installed.helper.path().to_owned());
    }
    let folder = &real_folder(folder)?;
    let fallback = |error: std::io::Error| {
        tracing::warn!(
            %error,
            "terminals kept without the app use the console host built into Windows"
        );
    };
    // The package now decides, not a copy an earlier start left, which can
    // outlive a file removed or changed since. Holders running from it keep it.
    let shipped = shipped_console_host(resources);
    let build = build_folder(digest, shipped.is_ok())?;
    let own = folder.join(build);
    let copy = own.join("tauminus-guard.exe");
    std::fs::create_dir_all(&own).ok()?;
    // What is written goes into this folder and nowhere else: no link leads
    // to it, and none can until the copy is pinned itself.
    let held = PinnedFolder::pin(&own).ok()?;
    let image = pinned_copy(source, digest, &copy).ok()?;
    let console_host = match shipped {
        Ok(mut shipped) => match console_host_beside(resources, &own) {
            Ok(copies) => {
                shipped.extend(copies);
                shipped
            }
            Err(error) => {
                fallback(error);
                Vec::new()
            }
        },
        Err(error) => {
            fallback(error);
            Vec::new()
        }
    };
    drop(held);
    let path = image.path().to_owned();
    *pinned = Some(Installed {
        helper: image,
        _console_host: console_host,
    });
    forget_other_builds(folder, build);
    Some(path)
}

/// Gives `copy` pinned, with `digest` as its content: the file that is there,
/// or a new one made from `source`.
#[cfg(windows)]
fn pinned_copy(
    source: &Path,
    digest: &str,
    copy: &Path,
) -> std::io::Result<tauminus_guard::windows_image::PinnedImage> {
    use tauminus_guard::windows_image::PinnedImage;
    const LIMIT: u64 = tauminus_app::guard_broker::MAX_HELPER_BYTES as u64;
    if let Ok(image) = PinnedImage::verify(copy, digest, LIMIT) {
        return Ok(image);
    }
    let from = PinnedImage::verify(source, digest, LIMIT)?;
    // A new file, renamed once it is whole.
    let mut to = tempfile::Builder::new()
        .prefix(PARTIAL.0)
        .rand_bytes(PARTIAL_RANDOM)
        .suffix(PARTIAL.1)
        .tempfile_in(copy.parent().ok_or(std::io::ErrorKind::InvalidInput)?)?;
    std::io::copy(&mut std::fs::File::open(from.path())?, &mut to)?;
    to.as_file().sync_all()?;
    to.persist(copy).map_err(|error| error.error)?;
    PinnedImage::verify(copy, digest, LIMIT)
}

/// The console host as the app and its holders lay it out (#1181).
#[cfg(windows)]
mod console_host {
    pub(super) use crate::CONSOLE_HOST as FOLDER;
    pub(super) use tauminus_guard::console_host::beside_program;

    /// Each pinned SHA-256 and its file below [FOLDER], as the helper has
    /// them compiled in.
    pub(super) fn pins() -> impl Iterator<Item = (&'static str, &'static str)> {
        tauminus_domain::console_host::pins(tauminus_guard::console_host::MANIFEST)
    }
}

/// This build's folder below the holders' folder: the start of its digest, or
/// the next part of it for holders with no console host beside them. Both are
/// named as [`forget_other_builds`] knows a build's folder.
#[cfg(windows)]
fn build_folder(digest: &str, console_host: bool) -> Option<&str> {
    digest.get(if console_host { 0..16 } else { 16..32 })
}

/// Pins each file of the console host in `resources`, the package as it is
/// now, checked against its pin.
#[cfg(windows)]
fn shipped_console_host(
    resources: &Path,
) -> std::io::Result<Vec<tauminus_guard::windows_image::PinnedImage>> {
    use tauminus_guard::windows_image::PinnedImage;
    const LIMIT: u64 = tauminus_app::guard_broker::MAX_HELPER_BYTES as u64;
    console_host::pins()
        .map(|(digest, name)| {
            let source = resources.join(console_host::FOLDER).join(name);
            PinnedImage::verify(&source, digest, LIMIT).map_err(|error| {
                std::io::Error::new(error.kind(), format!("{}: {error}", source.display()))
            })
        })
        .collect()
}

/// Puts the shipped console host in `resources` beside the helper in `build`,
/// where its holders look for it (#1181), and pins each file of it.
#[cfg(windows)]
fn console_host_beside(
    resources: &Path,
    build: &Path,
) -> std::io::Result<Vec<tauminus_guard::windows_image::PinnedImage>> {
    console_host::pins()
        .map(|(digest, name)| {
            let source = resources.join(console_host::FOLDER).join(name);
            let copy = console_host::beside_program(build, name);
            pinned_copy(&source, digest, &copy).map_err(|error| {
                let why = format!("{} to {}: {error}", source.display(), copy.display());
                std::io::Error::new(error.kind(), why)
            })
        })
        .collect()
}

/// Where `folder` really is, made first. A copy is pinned only where no
/// link leads to it, so a junction above it, as when the profile was moved
/// to another drive, is followed here. `folder` itself must be no link: the
/// copies, and what is cleaned up beside them, would be somewhere else. A
/// folder on another machine has none.
#[cfg(windows)]
pub(crate) fn real_folder(folder: &Path) -> Option<PathBuf> {
    use std::os::windows::fs::MetadataExt as _;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    std::fs::create_dir_all(folder).ok()?;
    let itself = std::fs::symlink_metadata(folder).ok()?;
    if !itself.is_dir() || itself.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return None;
    }
    let real = std::fs::canonicalize(folder.parent()?)
        .ok()?
        .join(folder.file_name()?);
    let text = real.to_str()?.strip_prefix(r"\\?\")?;
    let drive = text.as_bytes();
    (drive.get(1) == Some(&b':') && drive.get(2) == Some(&b'\\')).then(|| PathBuf::from(text))
}

/// Removes the copies of other builds of the helper below `folder`. One that
/// a holder still runs from is in use, and stays until it is not. Only what
/// [`installed_helper`] writes goes: a folder with anything else in it, or
/// that is a link, stays as it is.
#[cfg(windows)]
fn forget_other_builds(folder: &Path, own: &str) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let build = name.len() == 16 && name.bytes().all(|b| b.is_ascii_hexdigit());
        // A link is neither a folder nor a file here: it is not followed.
        if build && name != own && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            forget_build(&entry.path(), || {});
        }
    }
}

/// How a copy that is not whole yet is named: these, around random letters.
#[cfg(windows)]
const PARTIAL: (&str, &str) = (".tauminus-guard-", ".partial");
#[cfg(windows)]
const PARTIAL_RANDOM: usize = 8;

/// Whether `name` is that of a copy [`installed_helper`] did not finish.
#[cfg(windows)]
fn partial(name: &str) -> bool {
    name.strip_prefix(PARTIAL.0)
        .and_then(|rest| rest.strip_suffix(PARTIAL.1))
        .is_some_and(|random| {
            random.len() == PARTIAL_RANDOM && random.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// Removes the copy in `build`, the console host beside it and a partial one,
/// then the folder if that left it empty. The folder and those above it are
/// held, as no link, while its files go: nothing can move it or put another
/// folder or a link in its place, so what such a change would put there is
/// never touched. `held` runs once they are held: a test tries that change
/// there.
#[cfg(windows)]
fn forget_build(build: &Path, held: impl FnOnce()) {
    let Ok(pinned) = tauminus_guard::windows_image::PinnedFolder::pin(build) else {
        return;
    };
    held();
    let Ok(entries) = std::fs::read_dir(build) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let ours = name == "tauminus-guard.exe"
            || partial(name)
            || console_host::pins().any(|(_, pinned)| {
                Path::new(pinned)
                    .file_name()
                    .is_some_and(|file| file == name)
            });
        if ours && entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    // Let go, `build` may be something else by now: removing a folder
    // removes only an empty one, and removing a link leaves where it leads.
    drop(pinned);
    let _ = std::fs::remove_dir(build);
}

/// Tests start no process that outlives them, and leave the keychain alone.
#[cfg(test)]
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

/// How releases are told apart and offered, on every system.
#[cfg(test)]
mod release_tests {
    use tauminus_app::SessionSummary;
    use tauminus_domain::agent_helper::HELPER_VERSION;
    use tauminus_domain::{HostId, SessionId, SessionMeta};

    use super::{kept_of, release, releases, renews};

    #[test]
    fn kept_terminals_are_counted_by_release_and_the_old_ones_come_first() {
        let one = |id, keeper: Option<&str>| SessionSummary {
            id: SessionId::new(id),
            meta: SessionMeta::local(),
            outlives: keeper.is_some(),
            keeper: keeper.map(str::to_owned),
            end: None,
            seen: false,
        };
        let all = [
            one(1, Some(HELPER_VERSION)),
            one(2, Some("0.0.1")),
            one(3, None),
            one(4, Some("0.0.1")),
            one(5, Some("99.0.0")),
        ];
        let got = |renews| -> Vec<_> {
            releases(&all, None, renews)
                .into_iter()
                .map(|one| (one.version, one.terminals, one.older, one.updatable))
                .collect()
        };
        let want = |renews| {
            [
                ("0.0.1", 2, true, renews),
                (HELPER_VERSION, 1, false, false),
                ("99.0.0", 1, false, false),
            ]
            .map(|(v, n, older, updatable)| (v.to_owned(), n, older, updatable))
        };
        assert_eq!(got(true), want(true));
        // Older, yet kept as it is until its terminal ends.
        assert_eq!(got(false), want(false));
        let host = HostId::parse("0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(releases(&all, Some(&host), true), []);
    }

    #[test]
    fn only_the_holders_of_this_computer_on_windows_keep_their_release() {
        let host = HostId::parse("0123456789abcdef0123456789abcdef").unwrap();
        assert!(renews(Some(&host)));
        assert_eq!(renews(None), cfg!(unix));
    }

    #[test]
    fn a_release_is_named_by_the_hash_of_its_file() {
        let hash = "00ff".repeat(16);
        assert_eq!(release(&hash).unwrap().sha256[..3], [0, 255, 0]);
        assert_eq!(release("00ff"), None);
        assert_eq!(release(&"zz".repeat(32)), None);
    }

    /// What the panel offers: the older holders of a host can update, those
    /// of this computer only where it is not Windows.
    #[test]
    fn older_holders_update_where_their_system_lets_them() {
        let host = HostId::parse("0123456789abcdef0123456789abcdef").unwrap();
        let older = |id, host: Option<&HostId>| SessionSummary {
            id: SessionId::new(id),
            meta: SessionMeta {
                opened_from: host.cloned(),
                ..SessionMeta::local()
            },
            outlives: true,
            keeper: Some("0.0.1".to_owned()),
            end: None,
            seen: false,
        };
        let all = [older(1, None), older(2, Some(&host))];
        let offered = |host| -> Vec<_> {
            kept_of(&all, host)
                .into_iter()
                .map(|one| (one.version, one.older, one.updatable))
                .collect()
        };
        let older = |updatable| vec![("0.0.1".to_owned(), true, updatable)];
        assert_eq!(offered(None), older(!cfg!(windows)));
        assert_eq!(offered(Some(&host)), older(true));
    }
}

#[cfg(all(unix, test))]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use tauminus_app::agents::AgentSessions;
    use tauminus_app::held::Looks;
    use tauminus_app::ports::{HeldNote, KeptSession, KeptShells, KeptState, TerminalStream};
    use tauminus_app::{LocalShells, SessionConfig, SessionManager};
    use tauminus_domain::SessionKind;
    use tauminus_domain::hold::{Rgb, Upgrade};
    use tauminus_domain::{SessionId, TerminalSize};
    use tauminus_pty::{IntegratedPtyLauncher, ShellIntegration};

    use super::{Kept, TerminalLooks, key_in_file};

    #[test]
    fn the_history_setting_is_what_a_holder_may_keep() {
        use tauminus_domain::hold::Launch;
        use tauminus_domain::settings::{DefaultValue, Kind, Registry, Value};
        let registry = Registry::builtin();
        let def = registry.get(super::HISTORY_SETTING).unwrap();
        let bytes = |mib| super::history_bytes(Some(&Value::Int(mib)));
        let Kind::Int { min, max } = def.kind else {
            panic!("a number of MiB");
        };
        assert_eq!(def.default, DefaultValue::Int(1));
        assert_eq!(
            (bytes(min), bytes(max)),
            (Launch::HISTORY, Launch::MAX_HISTORY)
        );
        assert_eq!(bytes(3), 3 << 20);
        assert_eq!(super::history_bytes(None), Launch::HISTORY);
        assert_eq!(
            (bytes(-1), bytes(i64::MAX)),
            (Launch::HISTORY, Launch::HISTORY)
        );
    }

    /// Cannot say which sessions there are for the first `fails` times.
    struct Shaky {
        fails: u32,
        asked: AtomicU32,
    }

    impl KeptShells for Shaky {
        fn list(&self) -> Result<Vec<KeptSession>, String> {
            let asked = self.asked.fetch_add(1, Ordering::Relaxed);
            if asked < self.fails {
                return Err("no list".into());
            }
            let id = SessionId::new(7);
            let state = KeptState::Ended { code: Some(3) };
            Ok(vec![KeptSession { id, state }])
        }

        fn attach(&self, _: SessionId) -> Result<(HeldNote, TerminalSize, TerminalStream), String> {
            Err("nothing runs".into())
        }

        fn forget(&self, _: SessionId) {}

        fn set_looks(&self, _: &Looks) {}

        fn release(&self) -> Result<Upgrade, String> {
            Err("no release".into())
        }
    }

    #[test]
    fn a_page_is_not_told_that_there_are_no_sessions_when_nobody_could_look() {
        tauri::async_runtime::block_on(async {
            for (fails, first, asked) in [(0, true, 1), (2, true, 3), (3, false, 3)] {
                let shaky = Arc::new(Shaky {
                    fails,
                    asked: AtomicU32::new(0),
                });
                let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
                let plain = IntegratedPtyLauncher::new(ShellIntegration::new(PathBuf::new()));
                let shells = LocalShells::new(Arc::new(plain), Arc::clone(&sessions));
                let kept = Arc::new(Kept::new(
                    Some(Arc::clone(&shaky) as _),
                    Arc::new(|| Err("no key".into())),
                    None,
                ));
                let screens = Arc::new(tauminus_agents::AgentScreens::new(
                    tauminus_agents::rules::RuleBook::built_in(),
                    tauri::async_runtime::handle().inner().clone(),
                ));
                let agents = Arc::new(AgentSessions::new(
                    Arc::clone(&sessions),
                    crate::agents::now,
                ));
                kept.look(shells, agents, screens);
                assert_eq!(kept.known(None).await, first, "{fails} failures");
                // Nothing keeps these, and nobody has to look for them.
                for kind in [SessionKind::Telnet, SessionKind::Serial, SessionKind::Mosh] {
                    assert!(kept.known(Some(kind)).await);
                }
                assert_eq!(shaky.asked.load(Ordering::Relaxed), asked);
                assert_eq!(sessions.list().len(), usize::from(first));
                // Asked again, it looks again, and only until it knows.
                if !first {
                    // The hosts are not what could not be listed, and nobody
                    // looks here again for them.
                    assert!(kept.known(Some(SessionKind::Ssh)).await);
                    assert_eq!(sessions.list().len(), 0);
                }
                assert!(kept.known(Some(SessionKind::Local)).await);
                assert!(kept.known(None).await);
                let last = if first { asked } else { asked + 1 };
                assert_eq!(shaky.asked.load(Ordering::Relaxed), last);
                assert_eq!(sessions.list().len(), 1);
            }
        });
    }

    #[test]
    fn colours_are_read_and_anything_else_is_left_out() {
        let text = |text: &str| Some(text.to_owned());
        let looks = Looks::from(TerminalLooks {
            foreground: text("#e8E8e8"),
            background: text("#fFf"),
            cursor: text("#+12"),
            palette: ["#000000", "#010203", "red", "#ffffff"]
                .map(Into::into)
                .into(),
        });
        let expected = Looks {
            foreground: Some(Rgb(0xe8, 0xe8, 0xe8)),
            background: Some(Rgb(0xff, 0xff, 0xff)),
            cursor: None,
            palette: vec![Rgb(0, 0, 0), Rgb(1, 2, 3)],
        };
        assert_eq!(looks, expected);
        for odd in ["#", "#12", "#1234", "#12345", "#12345678"] {
            assert_eq!(super::colour(odd), None, "{odd}");
        }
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

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// The resource folder in the repository, which holds the console host as
    /// the installed one does.
    fn shipped() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
    }

    /// Each file of the console host, as its copy is named, with its pin.
    fn console_host_files() -> Vec<(&'static str, &'static str)> {
        console_host::pins()
            .map(|(digest, name)| (digest, name.rsplit('/').next().unwrap()))
            .collect()
    }

    /// A resource folder of its own, with a copy of each shipped file.
    fn resources_in(root: &Path) -> PathBuf {
        let resources = root.join("resources");
        for (_, name) in console_host::pins() {
            let to = resources.join(console_host::FOLDER).join(name);
            std::fs::create_dir_all(to.parent().unwrap()).unwrap();
            std::fs::copy(shipped().join(console_host::FOLDER).join(name), to).unwrap();
        }
        resources
    }

    /// The warnings logged while `run` runs on this thread.
    fn warnings_of(run: impl FnOnce()) -> String {
        #[derive(Clone, Default)]
        struct Log(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        let bytes = log.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    /// The console host goes beside the copy of the helper, pinned as it is,
    /// and stays when the app's own files go. A changed one is made again.
    #[test]
    fn the_console_host_goes_beside_the_copy_and_stays_without_the_app() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("tauminus-guard.exe");
        std::fs::write(&source, b"a helper").unwrap();
        let digest = tauminus_app::ports::sha256_hex(b"a helper");
        // As Tauri gives it.
        let resources = std::fs::canonicalize(resources_in(root.path())).unwrap();
        let folder = root.path().join("holder");
        let pinned = std::sync::Mutex::new(None);
        let mut copy = PathBuf::new();
        let log = warnings_of(|| {
            copy = installed_helper(&source, &digest, &resources, &folder, &pinned).unwrap();
        });
        assert_eq!(log, "");
        let build = copy.parent().unwrap();
        for (pin, name) in console_host_files() {
            let file = build.join(name);
            let bytes = std::fs::read(&file).unwrap();
            assert_eq!(tauminus_app::ports::sha256_hex(&bytes), pin, "{name}");
            // While the app runs, nobody replaces or removes it.
            assert!(std::fs::write(&file, b"another").is_err(), "{name}");
            assert!(std::fs::remove_file(&file).is_err(), "{name}");
        }
        // Nor the package it was checked against, which the next holder's
        // choice rests on.
        for (_, name) in console_host::pins() {
            let file = resources.join(console_host::FOLDER).join(name);
            assert!(std::fs::write(&file, b"another").is_err(), "{name}");
            assert!(std::fs::remove_file(&file).is_err(), "{name}");
        }
        // The copies stay when the app goes, and the next app uses them.
        drop(pinned);
        for (_, name) in console_host_files() {
            assert!(build.join(name).is_file(), "{name}");
        }
        let pinned = std::sync::Mutex::new(None);
        let log = warnings_of(|| {
            installed_helper(&source, &digest, &resources, &folder, &pinned).unwrap();
        });
        assert_eq!(log, "");
        assert!(std::fs::remove_file(build.join("OpenConsole.exe")).is_err());
        drop(pinned);
        // A changed copy is made again.
        std::fs::write(build.join("conpty.dll"), b"broken").unwrap();
        resources_in(root.path());
        let pinned = std::sync::Mutex::new(None);
        installed_helper(&source, &digest, &resources, &folder, &pinned).unwrap();
        for (pin, name) in console_host_files() {
            let bytes = std::fs::read(build.join(name)).unwrap();
            assert_eq!(tauminus_app::ports::sha256_hex(&bytes), pin, "{name}");
        }
    }

    /// Without the console host, or with a changed one, the holders still run,
    /// in the one built into Windows, and the log says so once.
    #[test]
    fn a_console_host_that_cannot_be_placed_is_logged_once() {
        for (name, missing) in [("conpty.dll", true), ("OpenConsole.exe", false)] {
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("tauminus-guard.exe");
            std::fs::write(&source, b"a helper").unwrap();
            let digest = tauminus_app::ports::sha256_hex(b"a helper");
            let resources = resources_in(root.path());
            let (_, pinned_name) = console_host::pins()
                .find(|(_, pinned)| pinned.ends_with(name))
                .unwrap();
            let file = resources.join(console_host::FOLDER).join(pinned_name);
            if missing {
                std::fs::remove_file(&file).unwrap();
            } else {
                std::fs::write(&file, b"another program").unwrap();
            }
            let folder = root.path().join("holder");
            let pinned = std::sync::Mutex::new(None);
            let log = warnings_of(|| {
                for _ in 0..3 {
                    let copy = installed_helper(&source, &digest, &resources, &folder, &pinned);
                    assert!(copy.is_some());
                }
            });
            assert_eq!(log.matches("built into Windows").count(), 1, "{log}");
            assert!(log.contains(name), "{log}");
            let build = real_folder(&folder)
                .unwrap()
                .join(build_folder(&digest, false).unwrap());
            assert!(build.join("tauminus-guard.exe").is_file(), "{name}");
            assert!(!build.join(name).exists(), "{name} was placed");
        }
    }

    /// A package that lost or changed a file since an earlier start gets new
    /// holders with no host beside them, also over a good copy that start left.
    #[test]
    fn a_package_broken_since_an_earlier_start_is_not_replaced_by_its_copy() {
        let pinned_name = |end: &str| {
            console_host::pins()
                .map(|(_, name)| name)
                .find(|name| name.ends_with(end))
                .unwrap()
        };
        let (dll, exe) = (pinned_name("conpty.dll"), pinned_name("OpenConsole.exe"));
        let cases: [(&str, &[&str], bool); 5] = [
            ("conpty.dll missing", &[dll], true),
            ("OpenConsole.exe missing", &[exe], true),
            ("conpty.dll changed", &[dll], false),
            ("OpenConsole.exe changed", &[exe], false),
            ("both gone", &[dll, exe], true),
        ];
        for (case, broken, missing) in cases {
            for cached in [false, true] {
                let case = format!("{case}, cached: {cached}");
                let root = tempfile::tempdir().unwrap();
                let source = root.path().join("tauminus-guard.exe");
                std::fs::write(&source, b"a helper").unwrap();
                let digest = tauminus_app::ports::sha256_hex(b"a helper");
                let resources = resources_in(root.path());
                let folder = root.path().join("holder");
                let mut running = Vec::new();
                let mut earlier = None;
                if cached {
                    // An earlier start with the whole package, and a holder
                    // of it that still runs and holds its console host.
                    let pinned = std::sync::Mutex::new(None);
                    let copy = installed_helper(&source, &digest, &resources, &folder, &pinned);
                    let build = copy.unwrap().parent().unwrap().to_owned();
                    for (_, name) in console_host_files() {
                        use std::os::windows::fs::OpenOptionsExt as _;
                        const FILE_SHARE_READ: u32 = 1;
                        let file = std::fs::File::options()
                            .read(true)
                            .share_mode(FILE_SHARE_READ)
                            .open(build.join(name));
                        running.push(file.unwrap());
                    }
                    earlier = Some(build);
                }
                for name in broken {
                    let file = resources.join(console_host::FOLDER).join(name);
                    if missing {
                        std::fs::remove_file(&file).unwrap();
                    } else {
                        std::fs::write(&file, b"another program").unwrap();
                    }
                }
                let pinned = std::sync::Mutex::new(None);
                let mut copy = None;
                let log = warnings_of(|| {
                    for _ in 0..2 {
                        copy = installed_helper(&source, &digest, &resources, &folder, &pinned);
                    }
                });
                let copy = copy.unwrap_or_else(|| panic!("{case}: no helper"));
                assert_eq!(
                    log.matches("built into Windows").count(),
                    1,
                    "{case}: {log}"
                );
                let named = Path::new(broken[0]).file_name().unwrap().to_str().unwrap();
                assert!(log.contains(named), "{case}: {log}");
                // Nothing beside the new holders' helper would host them.
                let build = copy.parent().unwrap();
                for (_, name) in console_host_files() {
                    assert!(!build.join(name).exists(), "{case}: {name} beside {copy:?}");
                }
                if let Some(earlier) = earlier {
                    for (pin, name) in console_host_files() {
                        let bytes = std::fs::read(earlier.join(name)).unwrap();
                        let kept = tauminus_app::ports::sha256_hex(&bytes);
                        assert_eq!(kept, pin, "{case}: the running holder's {name}");
                    }
                }
                drop((pinned, running));
            }
        }
    }

    /// An older build's console host goes with its helper, and one that a
    /// holder still holds stays.
    #[test]
    fn an_old_builds_console_host_goes_unless_a_holder_holds_it() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("holder");
        let build = |id: &str| {
            let build = folder.join(id);
            std::fs::create_dir_all(&build).unwrap();
            for name in ["tauminus-guard.exe", "conpty.dll", "OpenConsole.exe"] {
                std::fs::write(build.join(name), b"old").unwrap();
            }
            build
        };
        let older = build("0123456789abcdef");
        let busy = build("fedcba9876543210");
        // Held as a holder holds its files: they cannot be deleted.
        let held: Vec<std::fs::File> = ["conpty.dll", "OpenConsole.exe"]
            .map(|name| {
                use std::os::windows::fs::OpenOptionsExt as _;
                const FILE_SHARE_READ: u32 = 1;
                std::fs::File::options()
                    .read(true)
                    .share_mode(FILE_SHARE_READ)
                    .open(busy.join(name))
                    .unwrap()
            })
            .into();
        forget_other_builds(&folder, "00000000000000aa");
        assert!(!older.exists());
        assert!(busy.join("conpty.dll").exists() && busy.join("OpenConsole.exe").exists());
        drop(held);
        forget_other_builds(&folder, "00000000000000aa");
        assert!(!busy.exists());
    }

    #[test]
    fn terminals_opened_together_share_the_first_copy() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("tauminus-guard.exe");
        std::fs::write(&source, b"a helper").unwrap();
        let digest = tauminus_app::ports::sha256_hex(b"a helper");
        let folder = root.path().join("holder");
        let pinned = std::sync::Mutex::new(None);
        let found: Vec<Option<PathBuf>> = std::thread::scope(|scope| {
            let calls: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| installed_helper(&source, &digest, &shipped(), &folder, &pinned))
                })
                .collect();
            calls.into_iter().map(|call| call.join().unwrap()).collect()
        });
        let copy = real_folder(&folder)
            .unwrap()
            .join(&digest[..16])
            .join("tauminus-guard.exe");
        assert!(
            found
                .iter()
                .all(|one| one.as_deref() == Some(copy.as_path())),
            "{found:?}"
        );
    }

    /// A junction above the folder, as when the profile was moved to another
    /// drive: the copy is pinned where the folder really is.
    #[test]
    fn a_junction_above_the_folder_is_followed() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("tauminus-guard.exe");
        std::fs::write(&source, b"a helper").unwrap();
        let digest = tauminus_app::ports::sha256_hex(b"a helper");
        let real = root.path().join("moved");
        std::fs::create_dir(&real).unwrap();
        let link = root.path().join("local");
        let made = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let pinned = std::sync::Mutex::new(None);
        let copy =
            installed_helper(&source, &digest, &shipped(), &link.join("holder"), &pinned).unwrap();
        let expected = real_folder(&real.join("holder"))
            .unwrap()
            .join(&digest[..16])
            .join("tauminus-guard.exe");
        assert_eq!(copy, expected);
        assert_eq!(std::fs::read(&copy).unwrap(), b"a helper");
    }

    /// A junction at the folder itself: nothing is pinned, and what is where
    /// it leads stays, also a folder named like a build.
    #[test]
    fn a_junction_at_the_folder_is_refused_and_what_it_leads_to_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("tauminus-guard.exe");
        std::fs::write(&source, b"a helper").unwrap();
        let digest = tauminus_app::ports::sha256_hex(b"a helper");
        let elsewhere = root.path().join("elsewhere");
        let fixture = elsewhere.join("0123456789abcdef").join("fixture.txt");
        std::fs::create_dir_all(fixture.parent().unwrap()).unwrap();
        std::fs::write(&fixture, b"kept").unwrap();
        let link = root.path().join("holder");
        let made = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&elsewhere)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let pinned = std::sync::Mutex::new(None);
        assert_eq!(
            installed_helper(&source, &digest, &shipped(), &link, &pinned),
            None
        );
        assert_eq!(std::fs::read(&fixture).unwrap(), b"kept");
        assert!(!elsewhere.join(&digest[..16]).exists());
    }

    /// A junction at the build's own folder: nothing is written where it
    /// leads, and nothing is pinned.
    #[test]
    fn a_junction_at_the_builds_folder_is_refused_and_what_it_leads_to_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("tauminus-guard.exe");
        std::fs::write(&source, b"a helper").unwrap();
        let digest = tauminus_app::ports::sha256_hex(b"a helper");
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let fixture = elsewhere.join("tauminus-guard.exe");
        std::fs::write(&fixture, b"keep").unwrap();
        let folder = root.path().join("holder");
        std::fs::create_dir(&folder).unwrap();
        let link = folder.join(&digest[..16]);
        let made = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&elsewhere)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let pinned = std::sync::Mutex::new(None);
        assert_eq!(
            installed_helper(&source, &digest, &shipped(), &folder, &pinned),
            None
        );
        assert_eq!(std::fs::read(&fixture).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 1);
    }

    /// An old build's folder that something tries to move away, and put a
    /// junction in its place, while it is cleaned up: the change fails, the
    /// old copy goes, and what the junction would lead to stays.
    #[test]
    fn an_old_build_changed_during_cleanup_leaves_what_would_replace_it() {
        let root = tempfile::tempdir().unwrap();
        let build = root.path().join("holder").join("0123456789abcdef");
        std::fs::create_dir_all(&build).unwrap();
        std::fs::write(build.join("tauminus-guard.exe"), b"old").unwrap();
        let elsewhere = root.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let fixture = elsewhere.join("tauminus-guard.exe");
        std::fs::write(&fixture, b"keep").unwrap();
        let mut moved = None;
        forget_build(&build, || {
            moved = Some(std::fs::rename(&build, root.path().join("moved")));
            if moved.as_ref().is_some_and(Result::is_ok) {
                let made = std::process::Command::new("cmd.exe")
                    .args(["/d", "/c", "mklink", "/J"])
                    .arg(&build)
                    .arg(&elsewhere)
                    .stdout(std::process::Stdio::null())
                    .status()
                    .unwrap();
                assert!(made.success());
            }
        });
        assert_eq!(std::fs::read(&fixture).unwrap(), b"keep");
        assert!(moved.unwrap().is_err(), "the folder was moved while held");
        assert!(!build.exists());
    }

    #[test]
    fn the_helper_runs_from_a_pinned_copy_of_its_own_build() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("bundle").join("tauminus-guard.exe");
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::write(&source, b"a helper").unwrap();
        let digest = tauminus_app::ports::sha256_hex(b"a helper");
        let folder = root.path().join("holder");
        let pinned = std::sync::Mutex::new(None);
        let copy = installed_helper(&source, &digest, &shipped(), &folder, &pinned).unwrap();
        let real = real_folder(&folder).unwrap();
        assert_eq!(copy, real.join(&digest[..16]).join("tauminus-guard.exe"));
        assert_eq!(std::fs::read(&copy).unwrap(), b"a helper");
        // While the app runs, nobody replaces it.
        assert!(std::fs::write(&copy, b"another").is_err());
        assert_eq!(
            installed_helper(&source, &digest, &shipped(), &folder, &pinned),
            Some(copy.clone())
        );
        // An update's own app finds it, and the bundle can go.
        drop(pinned);
        std::fs::remove_file(&source).unwrap();
        let pinned = std::sync::Mutex::new(None);
        assert_eq!(
            installed_helper(&source, &digest, &shipped(), &folder, &pinned),
            Some(copy.clone())
        );
        drop(pinned);
        // A broken copy is made again, from a bundle that is right.
        std::fs::write(&copy, b"broken").unwrap();
        std::fs::write(&source, b"a helper").unwrap();
        let pinned = std::sync::Mutex::new(None);
        assert_eq!(
            installed_helper(&source, &digest, &shipped(), &folder, &pinned),
            Some(copy.clone())
        );
        assert_eq!(std::fs::read(&copy).unwrap(), b"a helper");
        drop(pinned);
        // An older build's copy goes, unless a holder runs from it.
        let older = folder.join("0123456789abcdef");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::write(older.join("tauminus-guard.exe"), b"old").unwrap();
        let busy = folder.join("fedcba9876543210");
        std::fs::create_dir_all(&busy).unwrap();
        let running = busy.join("tauminus-guard.exe");
        std::fs::write(&running, b"old").unwrap();
        // Open as a running program's file is: it cannot be deleted.
        let in_use = {
            use std::os::windows::fs::OpenOptionsExt as _;
            const FILE_SHARE_READ: u32 = 1;
            std::fs::File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(&running)
                .unwrap()
        };
        std::fs::write(folder.join("key"), b"kept").unwrap();
        // A folder named like a build, with something else in it.
        let foreign = folder.join("00000000000000aa");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("tauminus-guard.exe"), b"old").unwrap();
        std::fs::write(foreign.join("notes.txt"), b"kept").unwrap();
        // One with notes that look like a partial copy, and one with a
        // partial copy of its own.
        let noted = folder.join("0123456789abcdee");
        std::fs::create_dir_all(&noted).unwrap();
        std::fs::write(noted.join("tauminus-guard.exe"), b"old").unwrap();
        std::fs::write(noted.join(".tmp-notes.txt"), b"kept").unwrap();
        std::fs::write(noted.join(".tauminus-guard-notes.partial"), b"kept").unwrap();
        let unfinished = folder.join("0123456789abcded");
        std::fs::create_dir_all(&unfinished).unwrap();
        std::fs::write(unfinished.join("tauminus-guard.exe"), b"old").unwrap();
        std::fs::write(unfinished.join(".tauminus-guard-Ab3dE6gH.partial"), b"half").unwrap();
        let pinned = std::sync::Mutex::new(None);
        assert_eq!(
            installed_helper(&source, &digest, &shipped(), &folder, &pinned),
            Some(copy.clone())
        );
        assert!(!older.exists() && running.exists() && folder.join("key").exists());
        assert!(foreign.join("notes.txt").exists());
        assert!(!noted.join("tauminus-guard.exe").exists());
        assert!(noted.join(".tmp-notes.txt").exists());
        assert!(noted.join(".tauminus-guard-notes.partial").exists());
        assert!(!unfinished.exists());
        drop((in_use, pinned));
        // Nothing is made from a bundle that is not the build's.
        let other = std::sync::Mutex::new(None);
        let wrong = tauminus_app::ports::sha256_hex(b"something else");
        assert_eq!(
            installed_helper(&source, &wrong, &shipped(), &folder, &other),
            None
        );
    }
}
