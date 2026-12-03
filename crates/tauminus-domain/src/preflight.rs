// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Last known host facts, kept separately from the outcome of the latest check.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Found,
    NotFound,
    Unsupported,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    Unknown,
    SignedIn,
    SignedOut,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Discovery {
    pub name: String,
    pub path: String,
    pub version: Option<String>,
    pub signed_in: SignIn,
    pub login: bool,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub group: String,
    pub status: CheckStatus,
    pub reason: Option<String>,
    pub checked_ms: i64,
    pub observed_ms: Option<i64>,
    /// Last successful facts, retained when the latest check fails.
    pub data: Vec<Discovery>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostInventory {
    pub probes: Vec<ProbeResult>,
    /// An executable selected from a successful shell discovery.
    pub default_shell: Option<String>,
    pub host_binding: Option<String>,
}

impl HostInventory {
    pub fn probe(&self, group: &str) -> Option<&ProbeResult> {
        self.probes.iter().find(|p| p.group == group)
    }

    pub fn shell(&self, path: &str) -> Option<&Discovery> {
        let shells = self.probe("shells")?;
        if !matches!(shells.status, CheckStatus::Found | CheckStatus::Failed) {
            return None;
        }
        shells.data.iter().find(|shell| shell.path == path)
    }

    /// Required tmux control-mode capabilities came in 3.2. An unparseable
    /// version is a failed capability check, never proof of compatibility.
    pub fn tmux_control(&self) -> Capability {
        let Some(probe) = self.probe("runtimes") else {
            return Self::capability(false, false, "runtime has not been checked");
        };
        if probe.status != CheckStatus::Found {
            return Self::capability(
                false,
                false,
                probe.reason.as_deref().unwrap_or("runtime check failed"),
            );
        }
        let Some(tmux) = probe.data.iter().find(|d| d.name == "tmux") else {
            return Self::capability(false, false, "tmux is not installed");
        };
        let version = tmux
            .version
            .as_deref()
            .unwrap_or("")
            .trim()
            .strip_prefix("tmux ")
            .unwrap_or("");
        let Some(version) = crate::TmuxVersion::parse(version) else {
            return Self::capability(false, false, "tmux version check is unavailable");
        };
        let compatible = version >= crate::TmuxVersion::MIN;
        Self::capability(
            true,
            compatible,
            "tmux control mode requires tmux 3.2 or later",
        )
    }

    /// Herdr has no safe background session-list probe (ADR 0044). Installed
    /// binaries can be reported without pretending the optional scan is available.
    pub fn herdr_background_sessions(&self) -> Capability {
        Self::capability(
            false,
            false,
            "Herdr session discovery requires an explicit rescan",
        )
    }

    /// Compatibility is decided per capability. Optional gaps never block a runtime.
    pub fn capability(required: bool, available: bool, reason: &str) -> Capability {
        Capability {
            enabled: available,
            needs_update: required && !available,
            reason: (!available).then(|| reason.to_owned()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capability {
    pub enabled: bool,
    pub needs_update: bool,
    pub reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_capability_gap_only_requires_update_when_required() {
        let optional = HostInventory::capability(false, false, "no structured events");
        assert!(!optional.enabled && !optional.needs_update);
        assert_eq!(optional.reason.as_deref(), Some("no structured events"));
        assert!(HostInventory::capability(true, false, "no control mode").needs_update);
    }
}

#[cfg(test)]
mod runtime_tests {
    use super::*;
    #[test]
    fn old_tmux_needs_update_but_optional_herdr_scan_only_disables_itself() {
        let mut inventory = HostInventory::default();
        inventory.probes.push(ProbeResult {
            group: "runtimes".into(),
            status: CheckStatus::Found,
            reason: None,
            checked_ms: 0,
            observed_ms: Some(0),
            data: vec![Discovery {
                name: "tmux".into(),
                path: "/bin/tmux".into(),
                version: Some("tmux 3.1".into()),
                signed_in: SignIn::Unknown,
                login: false,
                args: vec![],
            }],
        });
        assert!(inventory.tmux_control().needs_update);
        inventory.probes[0].data[0].version = Some("tmux 3.6a".into());
        assert!(inventory.tmux_control().enabled);
        let optional = inventory.herdr_background_sessions();
        assert!(!optional.enabled && !optional.needs_update && optional.reason.is_some());
    }
}
