// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! WSL choices are discovered without launching a distribution.

/// An installed distribution, distinct from a native shell executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslDistro {
    pub name: String,
    pub default: bool,
}

/// Validates a selector against a fresh inventory and keeps the name as one argument.
#[must_use]
pub fn launch_args(name: &str, installed: &[WslDistro]) -> Option<Vec<String>> {
    installed
        .iter()
        .any(|distro| distro.name == name)
        .then(|| vec!["--distribution".into(), name.to_owned()])
}

fn offered(entries: Vec<(String, u32, bool)>) -> Vec<WslDistro> {
    let mut distros: Vec<_> = entries
        .into_iter()
        .filter_map(|(name, state, default)| {
            let lower = name.to_ascii_lowercase();
            let helper = matches!(
                lower.as_str(),
                "docker-desktop"
                    | "docker-desktop-data"
                    | "rancher-desktop"
                    | "rancher-desktop-data"
            ) || lower.starts_with("podman-machine-");
            (state == 1 && !name.is_empty() && !helper).then_some(WslDistro { name, default })
        })
        .collect();
    distros.sort_by(|a, b| b.default.cmp(&a.default).then_with(|| a.name.cmp(&b.name)));
    distros.dedup_by(|a, b| a.name == b.name);
    distros
}

/// Enumerates the user's installed distributions without running wsl.exe.
#[must_use]
pub fn installed() -> Vec<WslDistro> {
    #[cfg(windows)]
    {
        use winreg::{RegKey, enums::HKEY_CURRENT_USER};
        let Ok(root) = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Lxss")
        else {
            return Vec::new();
        };
        let default: String = root.get_value("DefaultDistribution").unwrap_or_default();
        let entries = root
            .enum_keys()
            .filter_map(Result::ok)
            .filter_map(|id| {
                let key = root.open_subkey(&id).ok()?;
                let name: String = key.get_value("DistributionName").ok()?;
                let state: u32 = key.get_value("State").ok()?;
                Some((name, state, id.eq_ignore_ascii_case(&default)))
            })
            .collect();
        offered(entries)
    }
    #[cfg(not(windows))]
    {
        offered(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_user_distributions_keep_exact_names_and_default_order() {
        let entries = vec![
            ("Ubuntu Work".into(), 1, false),
            ("研究 Linux".into(), 1, true),
            ("docker-desktop".into(), 1, false),
            ("docker-desktop-data".into(), 1, false),
            ("rancher-desktop".into(), 1, false),
            ("rancher-desktop-data".into(), 1, false),
            ("podman-machine-default".into(), 1, false),
            ("Installing".into(), 0, false),
        ];
        assert_eq!(
            offered(entries),
            vec![
                WslDistro {
                    name: "研究 Linux".into(),
                    default: true
                },
                WslDistro {
                    name: "Ubuntu Work".into(),
                    default: false
                },
            ]
        );
    }

    #[test]
    fn no_installations_offer_no_distribution() {
        assert_eq!(offered(Vec::new()), Vec::<WslDistro>::new());
    }

    #[test]
    fn a_launch_requires_a_fresh_exact_name_and_preserves_one_argument() {
        let rows = offered(vec![("Ubuntu Work 研究".into(), 1, true)]);
        assert_eq!(
            launch_args("Ubuntu Work 研究", &rows),
            Some(vec!["--distribution".into(), "Ubuntu Work 研究".into()])
        );
        assert!(launch_args("Ubuntu Work 研究", &[]).is_none());
        assert!(launch_args("ubuntu work 研究", &rows).is_none());
        assert!(launch_args("docker-desktop", &rows).is_none());
    }
}
