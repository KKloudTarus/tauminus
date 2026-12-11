// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Windows PATH discovery shared by local shell launches and the launcher.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauminus_app::ports::{FoundShell, ShellFinder};
use tauminus_domain::preflight::HostInventory;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::preflight::{LAUNCH_CHECK_BUDGET, PreflightState, ShellChecks, runnable_here};

struct Snapshot {
    profiles: Vec<FoundShell>,
    finished: Instant,
}

#[derive(Clone)]
struct Scan {
    result: watch::Receiver<Option<Arc<Snapshot>>>,
    previous: Option<Arc<Snapshot>>,
}

pub(crate) struct WindowsShells {
    finder: Arc<dyn ShellFinder>,
    scan: Mutex<Option<Scan>>,
    checks: Arc<ShellChecks>,
}

// A launcher click and its following opens can share the result. A newly installed
// shell becomes visible on a later lookup without restarting the desktop.
const REUSE: Duration = Duration::from_secs(5);

impl WindowsShells {
    pub(crate) fn new(finder: Arc<dyn ShellFinder>) -> Self {
        Self {
            finder,
            scan: Mutex::new(None),
            checks: Arc::new(ShellChecks::new(4)),
        }
    }

    fn shared_scan(&self) -> Scan {
        let mut current = self
            .scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = if let Some(scan) = current.as_ref() {
            match &*scan.result.borrow() {
                Some(snapshot) if snapshot.finished.elapsed() >= REUSE => {
                    Some(Arc::clone(snapshot))
                }
                None if scan.result.has_changed().is_err() => scan.previous.clone(),
                _ => return scan.clone(),
            }
        } else {
            None
        };
        let (sender, result) = watch::channel(None);
        let finder = Arc::clone(&self.finder);
        // The scan owns the sender until the filesystem returns. A caller timing
        // out cannot release the single flight or start another blocking thread.
        tokio::task::spawn_blocking(move || {
            let profiles = finder.shells();
            let _ = sender.send(Some(Arc::new(Snapshot {
                profiles,
                finished: Instant::now(),
            })));
        });
        let scan = Scan { result, previous };
        *current = Some(scan.clone());
        scan
    }

    async fn native_until(&self, deadline: Instant) -> Vec<FoundShell> {
        let Scan {
            mut result,
            previous,
        } = self.shared_scan();
        let fresh = async {
            let ready = tokio::time::timeout_at(deadline, result.wait_for(Option::is_some)).await;
            ready.ok()?.ok()?.clone()
        };
        let cached = async {
            let Some(snapshot) = previous else {
                return Vec::new();
            };
            let paths = snapshot.profiles.iter().map(|s| s.path.clone()).collect();
            let check: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(runnable_here);
            let runnable = self.checks.run(paths, &check, deadline).await;
            snapshot
                .profiles
                .iter()
                .zip(runnable)
                .filter(|(_, valid)| *valid)
                .map(|(shell, _)| shell.clone())
                .collect()
        };
        tokio::pin!(fresh, cached);
        tokio::select! {
            biased;
            current = &mut fresh => match current {
                Some(snapshot) => snapshot.profiles.clone(),
                None => cached.await,
            },
            verified = &mut cached => fresh.await.map_or(verified, |snapshot| snapshot.profiles.clone()),
        }
    }

    pub(crate) async fn profiles(&self, preflight: &PreflightState) -> Vec<FoundShell> {
        let deadline = Instant::now() + LAUNCH_CHECK_BUDGET;
        let (inventory, native) =
            tokio::join!(preflight.local_for_launch(), self.native_until(deadline));
        merge(inventory.as_ref(), &native)
    }
}

fn merge(inventory: Option<&HostInventory>, native: &[FoundShell]) -> Vec<FoundShell> {
    let saved = inventory.and_then(|i| i.default_shell.as_deref());
    let mut profiles: Vec<_> = inventory
        .into_iter()
        .flat_map(HostInventory::launch_shells)
        .map(|s| FoundShell {
            name: s.name.clone(),
            path: s.path.clone(),
            args: s.args.clone(),
            default: saved == Some(s.path.as_str()),
        })
        .collect();
    let configured = profiles.iter().any(|s| s.default);
    for shell in native {
        let default = !configured && shell.default;
        if let Some(existing) = profiles
            .iter_mut()
            .find(|s| s.path.eq_ignore_ascii_case(&shell.path))
        {
            existing.default |= default;
        } else {
            profiles.push(FoundShell {
                default,
                ..shell.clone()
            });
        }
    }
    if !profiles.iter().any(|s| s.default) && !profiles.is_empty() {
        // A slow native scan leaves the already validated inventory usable. Keep
        // the Windows PowerShell priority even when the probe tags CMD as login.
        let login = inventory.and_then(HostInventory::default_launch);
        let at = ["pwsh.exe", "powershell.exe"]
            .into_iter()
            .find_map(|name| {
                profiles.iter().position(|s| {
                    s.path
                        .rsplit(['\\', '/'])
                        .next()
                        .is_some_and(|file| file.eq_ignore_ascii_case(name))
                })
            })
            .or_else(|| {
                profiles
                    .iter()
                    .position(|s| login.is_some_and(|l| s.path == l.path))
            })
            .unwrap_or(0);
        profiles[at].default = true;
    }
    profiles.sort_by_key(|s| !s.default);
    profiles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn a_blocked_refresh_keeps_only_native_profiles_that_are_still_runnable() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Refresh {
            first: Vec<FoundShell>,
            calls: AtomicUsize,
            release: Mutex<std::sync::mpsc::Receiver<()>>,
        }
        impl ShellFinder for Refresh {
            fn shells(&self) -> Vec<FoundShell> {
                if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return self.first.clone();
                }
                let _ = self.release.lock().unwrap().recv();
                Vec::new()
            }
        }
        let removed =
            std::env::temp_dir().join(format!("tauminus-removed-shell-{}.exe", std::process::id()));
        std::fs::write(&removed, []).unwrap();
        let native = FoundShell {
            name: "pwsh".into(),
            path: std::env::current_exe().unwrap().to_str().unwrap().into(),
            args: Vec::new(),
            default: true,
        };
        let gone = FoundShell {
            path: removed.to_str().unwrap().into(),
            default: false,
            ..native.clone()
        };
        let (release, wait) = std::sync::mpsc::channel();
        let finder = Arc::new(Refresh {
            first: vec![native.clone(), gone.clone()],
            calls: AtomicUsize::new(0),
            release: Mutex::new(wait),
        });
        let handle = WindowsShells::new(finder.clone());
        assert_eq!(
            handle
                .native_until(Instant::now() + LAUNCH_CHECK_BUDGET)
                .await,
            [native.clone(), gone]
        );
        std::fs::remove_file(removed).unwrap();
        tokio::time::sleep(REUSE).await;
        for _ in 0..2 {
            let profiles = handle
                .native_until(Instant::now() + LAUNCH_CHECK_BUDGET)
                .await;
            assert_eq!(profiles, [native.clone()]);
        }
        assert_eq!(finder.calls.load(Ordering::SeqCst), 2);
        drop(release);
    }

    #[tokio::test(start_paused = true)]
    async fn callers_leave_the_shared_scan_at_their_deadline() {
        struct Blocked(std::sync::Mutex<std::sync::mpsc::Receiver<()>>);
        impl ShellFinder for Blocked {
            fn shells(&self) -> Vec<FoundShell> {
                let _ = self.0.lock().unwrap().recv();
                Vec::new()
            }
        }
        let (release, wait) = std::sync::mpsc::channel();
        let shells = Arc::new(WindowsShells::new(Arc::new(Blocked(Mutex::new(wait)))));
        let start = Instant::now();
        let first = Arc::clone(&shells);
        let pending =
            tokio::spawn(async move { first.native_until(start + LAUNCH_CHECK_BUDGET).await });
        tokio::task::yield_now().await;
        tokio::time::advance(LAUNCH_CHECK_BUDGET - Duration::from_millis(1)).await;
        assert!(!pending.is_finished());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(pending.await.unwrap().is_empty());
        assert_eq!(start.elapsed(), LAUNCH_CHECK_BUDGET);
        drop(release);
    }
}
