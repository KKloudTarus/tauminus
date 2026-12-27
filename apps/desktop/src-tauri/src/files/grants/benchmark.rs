// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The mixed-load runner owns one loopback SFTP session and two exact paths.
//! This entire module is absent without `bench-mixed-profile`. Selections
//! still go through the normal canonical-path and pinned-handle checks.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauminus_app::Login;
use tauminus_domain::Route;

use super::{TransferAccess, local_path, remote_path};

pub(super) struct FixtureGrants {
    destination: Option<PathBuf>,
    source: Mutex<Option<FixtureSession>>,
}

struct FixtureSession {
    id: u32,
    path: String,
    live: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Default for FixtureGrants {
    fn default() -> Self {
        Self::for_profile(
            std::env::var_os("TAUMINUS_BENCH_PROFILE")
                .as_deref()
                .map(Path::new),
        )
    }
}

impl FixtureGrants {
    pub(super) fn session(&self) -> Option<u32> {
        self.source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|source| source.live.load(std::sync::atomic::Ordering::Acquire))
            .map(|source| source.id)
    }

    pub(super) fn for_profile(root: Option<&Path>) -> Self {
        let destination = root
            .and_then(|root| crate::bench_profile_paths(root).ok())
            .and_then(|paths| paths.downloads)
            .and_then(|path| local_path(path.to_str()?).ok());
        Self {
            destination,
            source: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(super) fn observe(&self, id: u32, login: &Login, home: &str) {
        self.observe_live(
            id,
            login,
            home,
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
    }

    pub(super) fn observe_live(
        &self,
        id: u32,
        login: &Login,
        home: &str,
        live: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) {
        if self.destination.is_none()
            || login.host.as_str() != "mixed-sftp"
            || login.target.destination.host.as_str() != "127.0.0.1"
            || !login.target.jumps.is_empty()
            || login.target.route != Route::Direct
            || remote_path(home).is_err()
        {
            return;
        }
        let source = format!("{}/source/payload.bin", home.trim_end_matches('/'));
        *self
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(FixtureSession {
            id,
            path: source,
            live,
        });
    }

    pub(super) fn approves(
        &self,
        id: Option<u32>,
        access: TransferAccess,
        paths: &[String],
    ) -> bool {
        let [path] = paths else {
            return false;
        };
        let source = self
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(source) = source.as_ref() else {
            return false;
        };
        if !source.live.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        match (id, access) {
            (Some(id), TransferAccess::Read) => id == source.id && path == &source.path,
            (None, TransferAccess::Write) => self.destination.as_ref().is_some_and(|expected| {
                local_path(path).is_ok_and(|selected| &selected == expected)
            }),
            _ => false,
        }
    }

    pub(super) fn clear(&self, id: Option<u32>) {
        let mut source = self
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if id.is_none() || source.as_ref().is_some_and(|source| Some(source.id) == id) {
            *source = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture_login;
    use super::*;

    fn root() -> PathBuf {
        std::env::temp_dir().join("tauminus-mixed-consent-test")
    }

    fn fixture() -> FixtureGrants {
        let fixture = FixtureGrants::for_profile(Some(&root()));
        fixture.observe(7, &fixture_login("mixed-sftp", "127.0.0.1"), "/fixture");
        fixture
    }

    #[test]
    fn only_the_fixture_file_and_destination_are_preapproved() {
        let fixture = fixture();
        assert!(fixture.approves(
            Some(7),
            TransferAccess::Read,
            &["/fixture/source/payload.bin".into()]
        ));
        assert!(fixture.approves(
            None,
            TransferAccess::Write,
            &[root().join("home/received").display().to_string()]
        ));
        assert!(!fixture.approves(
            None,
            TransferAccess::Read,
            &[root().join("home/received").display().to_string()]
        ));
        for path in ["home", "home/received-other", "home/received/payload.bin"] {
            assert!(!fixture.approves(
                None,
                TransferAccess::Write,
                &[root().join(path).display().to_string()]
            ));
        }
        for (id, access, path) in [
            (Some(8), TransferAccess::Read, "/fixture/source/payload.bin"),
            (
                Some(7),
                TransferAccess::Write,
                "/fixture/source/payload.bin",
            ),
            (Some(7), TransferAccess::Read, "/fixture/source"),
            (Some(7), TransferAccess::Read, "/fixture/source/other.bin"),
            (
                Some(7),
                TransferAccess::Read,
                "/fixture/source/payload.bin/child",
            ),
            (None, TransferAccess::Read, "/fixture/source/payload.bin"),
            (None, TransferAccess::Write, "/unrelated"),
        ] {
            assert!(
                !fixture.approves(id, access, &[path.into()]),
                "{id:?} {access:?} {path}"
            );
        }
        assert!(!fixture.approves(Some(7), TransferAccess::Read, &[]));
        assert!(!fixture.approves(
            Some(7),
            TransferAccess::Read,
            &["/fixture/source/payload.bin".into(), "/other".into()]
        ));
    }

    #[test]
    fn another_host_or_route_cannot_register_a_fixture() {
        let cases = [
            fixture_login("other", "127.0.0.1"),
            fixture_login("mixed-sftp", "remote.example"),
            {
                let mut login = fixture_login("mixed-sftp", "127.0.0.1");
                login.target.route = Route::ProxyCommand("proxy".into());
                login
            },
            {
                let mut login = fixture_login("mixed-sftp", "127.0.0.1");
                login.target.jumps.push(login.target.destination.clone());
                login
            },
        ];
        for login in cases {
            let fixture = FixtureGrants::for_profile(Some(&root()));
            fixture.observe(7, &login, "/fixture");
            assert!(!fixture.approves(
                Some(7),
                TransferAccess::Read,
                &["/fixture/source/payload.bin".into()]
            ));
        }
    }

    #[test]
    fn missing_or_invalid_profile_never_preapproves_a_path() {
        for root in [
            None,
            Some(Path::new("relative/tauminus-mixed-test")),
            Some(Path::new("/ordinary-profile")),
        ] {
            let fixture = FixtureGrants::for_profile(root);
            fixture.observe(7, &fixture_login("mixed-sftp", "127.0.0.1"), "/fixture");
            assert!(!fixture.approves(
                Some(7),
                TransferAccess::Read,
                &["/fixture/source/payload.bin".into()]
            ));
        }
    }

    #[test]
    fn closing_the_fixture_or_reloading_removes_its_approvals() {
        let fixture = fixture();
        let paths = ["/fixture/source/payload.bin".into()];
        fixture.clear(Some(8));
        assert!(fixture.approves(Some(7), TransferAccess::Read, &paths));
        fixture.clear(Some(7));
        assert!(!fixture.approves(Some(7), TransferAccess::Read, &paths));
        assert!(!fixture.approves(
            None,
            TransferAccess::Write,
            &[root().join("home/received").display().to_string()]
        ));
        fixture.observe(9, &fixture_login("mixed-sftp", "127.0.0.1"), "/");
        assert!(fixture.approves(
            Some(9),
            TransferAccess::Read,
            &["/source/payload.bin".into()]
        ));
        fixture.clear(None);
        assert!(!fixture.approves(
            Some(9),
            TransferAccess::Read,
            &["/source/payload.bin".into()]
        ));
    }
}
