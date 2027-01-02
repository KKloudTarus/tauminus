// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Screen rules (ADR 0037, spec 2.3-R1, 2.3-R5, 2.3-R6): per agent, one
//! versioned rule file in the format of [`crate::manifest`], naming what the
//! screen, the title and the progress report show. Screen rules report
//! activity only, so a rule cannot name a result (2.3-R5).
//!
//! The built-in files are in `rules/`; `rules/UPSTREAM.md` says where they
//! come from.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use tauminus_domain::HostRef;

use crate::manifest::Manifest;
pub use crate::manifest::{
    Input, MAX_PATTERN, MAX_RULES, Problem, REGEX_SIZE, Region, Rule, RuleSetError, SET_SIZE,
    Version,
};

/// The product a rule file's agent name means: some files use the CLI's own
/// short name.
fn agent_of(name: &str) -> &str {
    match name {
        "claude" => "claude-code",
        "gemini" => "gemini-cli",
        "copilot" | "github-copilot" => "copilot-cli",
        "kiro" => "kiro-cli",
        "qwen" => "qwen-code",
        other => other,
    }
}

/// One agent's screen rules, checked and compiled.
#[derive(Debug, Clone)]
pub struct RuleSet {
    agent: String,
    manifest: Manifest,
}

impl RuleSet {
    /// Reads and checks a rule file, as [`Manifest::parse`].
    pub fn parse(src: &str) -> Result<Self, RuleSetError> {
        let manifest = Manifest::parse(src)?;
        Ok(Self {
            agent: agent_of(&manifest.id).to_owned(),
            manifest,
        })
    }

    /// A user's file for `agent`. One with nothing in it, or only comments,
    /// turns the agent's rules off.
    pub fn parse_for(agent: &str, src: &str) -> Result<Self, RuleSetError> {
        if toml::from_str::<toml::Table>(src).is_ok_and(|table| table.is_empty()) {
            return Ok(Self {
                agent: agent_of(agent).to_owned(),
                manifest: Manifest::default(),
            });
        }
        Self::parse(src)
    }

    pub fn agent(&self) -> &str {
        &self.agent
    }

    pub fn version(&self) -> &str {
        self.manifest.version.as_str()
    }

    pub fn rules(&self) -> &[Rule] {
        &self.manifest.rules
    }

    /// The rule that matches, as [`Manifest::matching`].
    pub fn evaluate(&self, input: Input<'_>) -> Option<&Rule> {
        self.manifest.matching(input)
    }
}

/// The rule sets in use: one base set per agent, and per host overrides that
/// replace one agent's set on one host.
#[derive(Debug, Clone, Default)]
pub struct RuleBook {
    base: HashMap<String, Arc<RuleSet>>,
    overrides: HashMap<HostRef, HashMap<String, Arc<RuleSet>>>,
}

/// The rule sets that ship with Tauminus, in catalog order. An agent with
/// none shows Unknown from its screen until an update or an override adds one.
pub const BUILT_IN: [&str; 13] = [
    include_str!("../rules/claude.toml"),
    include_str!("../rules/codex.toml"),
    include_str!("../rules/hermes.toml"),
    include_str!("../rules/pi.toml"),
    include_str!("../rules/opencode.toml"),
    include_str!("../rules/gemini.toml"),
    include_str!("../rules/cursor.toml"),
    include_str!("../rules/github-copilot.toml"),
    include_str!("../rules/qwen.toml"),
    include_str!("../rules/kiro.toml"),
    include_str!("../rules/amp.toml"),
    include_str!("../rules/cline.toml"),
    include_str!("../rules/kilo.toml"),
];

/// Whether an override added a set or replaced one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    Added,
    Replaced,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuleBookError {
    #[error(transparent)]
    Invalid(#[from] RuleSetError),
    #[error("rule set {offered} for {agent} is not newer than {active}")]
    NotNewer {
        agent: String,
        active: String,
        offered: String,
    },
    #[error("the file is for {found}, not {expected}")]
    WrongAgent { expected: String, found: String },
    /// An update with no rules would silence the agent's screen on every
    /// host. A host override may be empty: see [`RuleBook::set_override`].
    #[error("rule set {version} for {agent} has no rules")]
    NoRules { agent: String, version: String },
}

impl RuleBook {
    /// A book holding the built-in sets.
    ///
    /// # Panics
    ///
    /// If a built-in set is invalid, which a test rules out.
    pub fn built_in() -> Self {
        static BOOK: LazyLock<RuleBook> = LazyLock::new(|| {
            let mut book = RuleBook::default();
            for src in BUILT_IN {
                let set = RuleSet::parse(src).expect("built-in rule sets are valid");
                book.base.insert(set.agent.clone(), Arc::new(set));
            }
            book
        });
        BOOK.clone()
    }

    /// Replaces an agent's base set with a newer version, or adds one for
    /// an agent with none. A set with no rules is refused. A refused file
    /// leaves the active set in place.
    pub fn update(&mut self, src: &str) -> Result<Arc<RuleSet>, RuleBookError> {
        self.update_with(RuleSet::parse(src)?)
    }

    /// [`Self::update`] with a set parsed already, so a caller holding the
    /// book behind a lock parses outside it. O(1) expected.
    pub fn update_with(&mut self, set: RuleSet) -> Result<Arc<RuleSet>, RuleBookError> {
        if set.rules().is_empty() {
            return Err(RuleBookError::NoRules {
                version: set.version().to_owned(),
                agent: set.agent,
            });
        }
        if let Some(active) = self.base.get(&set.agent)
            && set.manifest.version <= active.manifest.version
        {
            return Err(RuleBookError::NotNewer {
                active: active.version().to_owned(),
                offered: set.version().to_owned(),
                agent: set.agent,
            });
        }
        let set = Arc::new(set);
        self.base.insert(set.agent.clone(), Arc::clone(&set));
        Ok(set)
    }

    /// Makes `src` the rule set of `agent` on `host`, in place of the base
    /// set, whatever its version: the user chose it. Other agents and other
    /// hosts keep theirs. An agent with no base set may get one this way. A
    /// set with no rules is accepted: it is how a user turns screen rules
    /// off for one agent on one host, and the pane then reports nothing
    /// from its screen. A refused file leaves the active override, if any,
    /// in place.
    pub fn set_override(
        &mut self,
        host: HostRef,
        agent: &str,
        src: &str,
    ) -> Result<Change, RuleBookError> {
        self.set_override_with(host, agent, RuleSet::parse_for(agent, src)?)
    }

    /// [`Self::set_override`] with a set parsed already. O(1) expected.
    pub fn set_override_with(
        &mut self,
        host: HostRef,
        agent: &str,
        set: RuleSet,
    ) -> Result<Change, RuleBookError> {
        if set.agent != agent_of(agent) {
            return Err(RuleBookError::WrongAgent {
                expected: agent.to_owned(),
                found: set.agent,
            });
        }
        let previous = self
            .overrides
            .entry(host)
            .or_default()
            .insert(set.agent.clone(), Arc::new(set));
        Ok(if previous.is_some() {
            Change::Replaced
        } else {
            Change::Added
        })
    }

    /// Drops the override of `agent` on `host`; the base set applies again.
    /// Returns whether there was one.
    pub fn clear_override(&mut self, host: &HostRef, agent: &str) -> bool {
        let Some(sets) = self.overrides.get_mut(host) else {
            return false;
        };
        let removed = sets.remove(agent_of(agent)).is_some();
        if sets.is_empty() {
            self.overrides.remove(host);
        }
        removed
    }

    /// The set that applies to `agent` on `host`, and whether it is an
    /// override. O(1) expected.
    pub fn rules_for(&self, host: &HostRef, agent: &str) -> Option<(Arc<RuleSet>, bool)> {
        let agent = agent_of(agent);
        if let Some(set) = self.overrides.get(host).and_then(|sets| sets.get(agent)) {
            return Some((Arc::clone(set), true));
        }
        self.base.get(agent).map(|set| (Arc::clone(set), false))
    }
}

#[cfg(test)]
mod tests;
