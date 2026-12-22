// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The capability matrix (spec 9.1-R5, ADR 0036): per agent CLI, what
//! Tauminus can use of it on a host. A missing capability is unavailable with
//! its reason, never faked. The values are what this build supports, measured
//! in spike `M5-01` for Claude Code and Codex on POSIX hosts (ADR 0037); the
//! other CLIs, and Claude Code hooks on a Windows host, are not measured yet.

use tauminus_domain::OsFamily;
use tauminus_domain::agent_launch::AgentCli;
use tauminus_domain::agent_product::{AgentProduct, Fact, Os, Permit, Platform};
use tauminus_domain::agent_status::Source;

/// Whether a capability can be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Available,
    /// Available on some hosts only, for a host whose OS is not known yet.
    /// The reason names the condition.
    Limited(&'static str),
    /// The CLI has it, and it runs only after the user's yes.
    NeedsConsent(&'static str),
    Unavailable(&'static str),
}

/// What Tauminus can use of one agent CLI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    pub cli: AgentCli,
    /// Starting it in a terminal with a launch plan.
    pub launch: Support,
    /// The strongest status source a launch has without anyone's yes. With
    /// [`Source::Process`] alone, the status stays Unknown for the whole run
    /// (ADR 0037).
    pub status: Source,
    /// What limits the status source: why it is not the agent's own
    /// hooks, or what the hooks need.
    pub status_note: Option<&'static str>,
    /// Structured events for a chat view (ADR 0036, spec 28).
    pub structured: Support,
    /// Resuming a conversation by its own reference (spec 9.1).
    pub resume: Support,
    /// A hook that runs before each tool call and can block it (ADR 0038).
    pub pre_tool_hook: Support,
}

const NOT_MEASURED: &str = "not measured for this agent yet";
const CUSTOM: &str = "a custom command is not a known agent";

/// What can be used of `cli` on a host of `family`, or on any host when the
/// family is not known yet: then a capability that depends on it is
/// [`Support::Limited`]. O(1).
#[must_use]
pub fn capabilities(cli: AgentCli, family: Option<OsFamily>) -> Capabilities {
    match cli {
        AgentCli::ClaudeCode => claude_code(family),
        AgentCli::Codex => Capabilities {
            cli,
            launch: Support::Available,
            status: Source::Osc7501,
            status_note: Some(
                "Codex runs per-run hooks only with a flag that needs your yes for this host and folder",
            ),
            structured: Support::Available,
            resume: Support::Available,
            pre_tool_hook: Support::NeedsConsent(
                "Codex runs per-run hooks only with --dangerously-bypass-hook-trust, which also runs the hooks of your user and project settings",
            ),
        },
        AgentCli::OpenCode | AgentCli::GeminiCli => Capabilities {
            cli,
            launch: Support::Available,
            status: Source::Process,
            status_note: Some("no hook, status report or screen rule is known for this agent yet"),
            structured: Support::Unavailable(NOT_MEASURED),
            resume: Support::Unavailable(NOT_MEASURED),
            pre_tool_hook: Support::Unavailable(NOT_MEASURED),
        },
        AgentCli::Custom => Capabilities {
            cli,
            launch: Support::Available,
            status: Source::Process,
            status_note: Some("a custom command reports nothing but its process"),
            structured: Support::Unavailable(CUSTOM),
            resume: Support::Unavailable(CUSTOM),
            pre_tool_hook: Support::Unavailable(CUSTOM),
        },
    }
}

/// Claude Code takes its hooks through `--settings` on a POSIX host only:
/// on a Windows host they are not measured, so a launch there plans none.
fn claude_code(family: Option<OsFamily>) -> Capabilities {
    let (status, status_note, pre_tool_hook) = match family {
        Some(OsFamily::Posix) => (
            Source::Hook,
            "hooks report only once the status hook is installed on the host; until then, OSC 7501 and screen rules",
            Support::Available,
        ),
        Some(OsFamily::Windows) => (
            Source::Osc7501,
            "hooks on a Windows host are not measured yet, so OSC 7501 and screen rules report",
            Support::Unavailable("not measured on a Windows host yet"),
        ),
        None => (
            Source::Hook,
            "hooks report on a POSIX host only, once the status hook is installed there; otherwise OSC 7501 and screen rules",
            Support::Limited("POSIX hosts only; not measured on a Windows host yet"),
        ),
    };
    Capabilities {
        cli: AgentCli::ClaudeCode,
        launch: Support::Available,
        status,
        status_note: Some(status_note),
        structured: Support::Available,
        resume: Support::Available,
        pre_tool_hook,
    }
}

/// Every agent's capabilities on a host of `family`, in [`AgentCli::ALL`]
/// order.
#[must_use]
pub fn matrix(family: Option<OsFamily>) -> [Capabilities; AgentCli::ALL.len()] {
    AgentCli::ALL.map(|cli| capabilities(cli, family))
}

/// What Tauminus can tell and do about one catalog product on a host (#1059),
/// each fact apart: whether its vendor supports the host's system, which
/// status sources Tauminus reads from it, whether Tauminus can launch it and
/// whether it compares a copy with its releases. Nothing here is a grant, and
/// none of it comes from what a host has installed: that is the inventory's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProductSupport {
    pub product: AgentProduct,
    /// Native support on the host's system, as the vendor states it.
    pub platform: Support,
    /// The status sources read beyond the process, or why none is known.
    pub status: Result<&'static [Source], &'static str>,
    /// Starting it in a terminal: only a product with a launch adapter.
    pub launch: Support,
    /// Comparing an installed copy with its release channel.
    pub update: Support,
}

const NO_ADAPTER: &str = "Tauminus recognizes this agent but cannot start it";
const NO_RELEASE_CHECK: &str = "Tauminus does not compare this agent with its releases";

/// What [`ProductSupport`] says of `product` on a host running `platform`,
/// or on any host when the system is not known yet: then a fact that
/// depends on it is [`Support::Limited`]. O(1).
#[must_use]
pub fn product_support(product: AgentProduct, platform: Option<Platform>) -> ProductSupport {
    let profile = product.profile();
    let family = platform.map(|p| match p {
        Platform::Windows => OsFamily::Windows,
        Platform::MacOs | Platform::Linux => OsFamily::Posix,
    });
    let launch = match profile.launch {
        Some(cli) if profile.permits.launch == Permit::Supported => {
            capabilities(cli, family).launch
        }
        _ => Support::Unavailable(NO_ADAPTER),
    };
    let update =
        if profile.permits.update == Permit::Supported && profile.keys.release_package.is_some() {
            Support::Available
        } else {
            Support::Unavailable(NO_RELEASE_CHECK)
        };
    ProductSupport {
        product,
        platform: platform_support(product, platform),
        status: match profile.status {
            Fact::Known(sources) => Ok(sources),
            Fact::Unknown => Err(NOT_MEASURED),
        },
        launch,
        update,
    }
}

/// Every catalog product's [`ProductSupport`], in catalog order.
#[must_use]
pub fn catalog_support(platform: Option<Platform>) -> [ProductSupport; AgentProduct::ALL.len()] {
    AgentProduct::ALL.map(|product| product_support(product, platform))
}

fn platform_support(product: AgentProduct, platform: Option<Platform>) -> Support {
    let Some(platform) = platform else {
        return if Platform::ALL
            .into_iter()
            .all(|p| product.on(p) == Os::Supported)
        {
            Support::Available
        } else {
            Support::Limited("not on every system: it depends on the host")
        };
    };
    match (product.on(platform), platform) {
        (Os::Supported, _) => Support::Available,
        (Os::Unsupported, Platform::Windows) => {
            Support::Unavailable("its vendor does not support Windows; WSL is a Linux host")
        }
        (Os::Unsupported, Platform::MacOs) => {
            Support::Unavailable("its vendor does not support macOS")
        }
        (Os::Unsupported, Platform::Linux) => {
            Support::Unavailable("its vendor does not support Linux")
        }
        (Os::Unknown, Platform::Windows) => {
            Support::Unavailable("its vendor does not state native Windows support")
        }
        (Os::Unknown, Platform::MacOs) => {
            Support::Unavailable("its vendor does not state macOS support")
        }
        (Os::Unknown, Platform::Linux) => {
            Support::Unavailable("its vendor does not state Linux support")
        }
    }
}

#[cfg(test)]
mod tests {
    use tauminus_domain::agent_product::{AgentProduct, Fact, Key, Permit};

    use super::*;
    use crate::launch::supervised_args;
    use crate::rules::{BUILT_IN, RuleSet};

    const FAMILIES: [Option<OsFamily>; 3] = [None, Some(OsFamily::Posix), Some(OsFamily::Windows)];

    /// Each product's facts stand apart: a detection-only product is never
    /// launchable or compared with its releases, a launchable one has the
    /// matrix's launch support, and an unsupported or unstated system is
    /// unavailable with its reason, never inferred from anything installed.
    #[test]
    fn product_support_keeps_platform_status_launch_and_update_apart() {
        let systems = [
            None,
            Some(Platform::Windows),
            Some(Platform::MacOs),
            Some(Platform::Linux),
        ];
        for platform in systems {
            let rows = catalog_support(platform);
            assert_eq!(rows.len(), AgentProduct::ALL.len());
            for (row, product) in rows.iter().zip(AgentProduct::ALL) {
                assert_eq!(row.product, product);
                let profile = product.profile();
                if let Some(cli) = profile.launch {
                    let family = platform.map(|p| {
                        if p == Platform::Windows {
                            OsFamily::Windows
                        } else {
                            OsFamily::Posix
                        }
                    });
                    assert_eq!(row.launch, capabilities(cli, family).launch, "{product:?}");
                } else {
                    assert_eq!(row.launch, Support::Unavailable(NO_ADAPTER), "{product:?}");
                    assert_eq!(row.update, Support::Unavailable(NO_RELEASE_CHECK));
                }
                assert_eq!(row.status.is_ok(), profile.status.known().is_some());
                match (platform, row.platform) {
                    (Some(p), Support::Available) => assert_eq!(product.on(p), Os::Supported),
                    (Some(p), Support::Unavailable(reason)) => {
                        assert_ne!(product.on(p), Os::Supported);
                        assert!(reason.starts_with("its vendor"), "{reason}");
                    }
                    (None, Support::Available | Support::Limited(_)) => {}
                    (_, other) => panic!("{product:?} {platform:?}: {other:?}"),
                }
            }
        }
        let auggie = product_support(AgentProduct::Auggie, Some(Platform::Windows));
        assert!(matches!(auggie.platform, Support::Unavailable(r) if r.contains("WSL")));
        let claude = product_support(AgentProduct::ClaudeCode, None);
        assert_eq!(claude.platform, Support::Available);
        assert_eq!(claude.update, Support::Available);
        assert_eq!(
            product_support(AgentProduct::Cline, None).platform,
            Support::Limited("not on every system: it depends on the host")
        );
    }

    /// The catalog's permits are declarations this test holds the matrix and
    /// the launch adapter to: what they use must be permitted, so turning a
    /// permit off fails this test until the code stops using it.
    #[test]
    fn the_matrix_and_launch_adapter_stay_inside_the_catalog_permits() {
        for cli in AgentCli::ALL {
            let Some(product) = AgentProduct::for_cli(cli) else {
                assert_eq!(cli, AgentCli::Custom);
                continue;
            };
            let permits = product.profile().permits;
            for family in FAMILIES {
                let caps = capabilities(cli, family);
                if !matches!(caps.launch, Support::Unavailable(_)) {
                    assert_eq!(permits.launch, Permit::Supported, "{cli:?}");
                }
                if !matches!(caps.pre_tool_hook, Support::Unavailable(_)) {
                    assert_eq!(permits.hooks, Permit::Supported, "{cli:?}");
                }
            }
            if !supervised_args(cli).is_empty() {
                assert_eq!(permits.supervised, Permit::Supported, "{cli:?}");
            }
        }
    }

    /// Every status source a launch can have beyond its process is one the
    /// catalog lists for the product, and a product with a built-in screen
    /// rule set lists screen rules.
    #[test]
    fn status_sources_and_rule_sets_agree_with_the_catalog() {
        for cli in AgentCli::ALL {
            let Some(product) = AgentProduct::for_cli(cli) else {
                continue;
            };
            let listed = product.profile().status.known().unwrap_or_default();
            for family in FAMILIES {
                let status = capabilities(cli, family).status;
                assert!(
                    status == Source::Process || listed.contains(&status),
                    "{cli:?} {family:?}"
                );
            }
        }
        let mut rule_sets = Vec::new();
        for src in BUILT_IN {
            let set = RuleSet::parse(src).unwrap();
            let product = AgentProduct::from_key(Key::RuleSet, set.agent())
                .unwrap_or_else(|| panic!("{} has no product", set.agent()));
            assert!(
                matches!(product.profile().status, Fact::Known(s) if s.contains(&Source::Screen)),
                "{product:?}"
            );
            // A launched pane's screen tap is keyed by its adapter's id.
            if product.profile().launch.is_some() {
                assert_eq!(product.key(Key::LaunchAdapter), Some(set.agent()));
            }
            rule_sets.push(product);
        }
        let with_screen: Vec<_> = AgentProduct::ALL
            .into_iter()
            .filter(|p| matches!(p.profile().status, Fact::Known(s) if s.contains(&Source::Screen)))
            .collect();
        assert_eq!(rule_sets, with_screen);
    }
}
