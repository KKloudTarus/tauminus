// SPDX-FileCopyrightText: Herdr contributors
// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: Apache-2.0
//
// Adapted from herdr (https://github.com/herdrdev/herdr) at
// fc0f99a5c54e40e60270c4f91c20ebaef03bb924, src/detect/manifest.rs.
// The changes are listed in ../rules/UPSTREAM.md.

//! The screen rule file format (ADR 0037): rules over named regions of the
//! screen, its title and its progress, each a tree of gates, chosen by
//! priority.
//!
//! ```toml
//! id = "claude-code"
//! version = "1"
//!
//! [[rules]]
//! id = "permission"
//! state = "blocked"            # or "starting", "working", "idle", "unknown"
//! kind = "permission"          # or "question", "sign-in"; only with blocked
//! priority = 30
//! region = "bottom_non_empty_lines(8)"
//! contains = ["do you want to proceed?"]
//! line_regex = ['^\s*❯\s*1\. Yes']
//! not = [{ contains = ["? for shortcuts"] }]
//! ```
//!
//! A gate matches when all of its `contains` (ignoring case), `regex`,
//! `line_regex` (some one line each) and `all` match, one of `any` matches
//! when it has some, and none of `not` does. Patterns are the `regex` crate's,
//! without multi-line mode unless they ask for it.
//!
//! The matching rule with the highest priority wins, and the first in the
//! file among equals. A rule of state `unknown` reports nothing and leaves
//! the last report standing.
//!
//! # Limits
//!
//! A file holds at most [`MAX_RULES`] rules, [`MAX_GATES`] gates nested at
//! most [`MAX_GATE_DEPTH`] deep and [`MAX_MATCHERS`] matchers, a matcher at
//! most [`MAX_PATTERN`] characters. Each pattern compiles under a program
//! limit of [`REGEX_SIZE`] bytes, and the compiled patterns of one file hold
//! at most [`SET_SIZE`] bytes together. Each pattern's lazy DFA cache grows
//! to at most [`REGEX_SIZE`] while it matches. Evaluation is linear in the
//! text read, for each matcher.

use std::cmp::{Ordering, Reverse};
use std::ops::Range;

use regex_automata::meta::Regex;
use regex_automata::util::syntax;
use serde::Deserialize;
use tauminus_domain::agent_status::{InputKind, ScreenReport};
use toml::Spanned;

pub const MAX_RULES: usize = 64;
/// Characters in one matcher, before compiling.
pub const MAX_PATTERN: usize = 512;
/// Bytes in a rule or agent name.
pub const MAX_NAME: usize = 64;
/// How deep gates may nest under a rule.
pub const MAX_GATE_DEPTH: usize = 8;
/// Gates in one file, the rules' own included.
pub const MAX_GATES: usize = 512;
/// `contains`, `regex` and `line_regex` entries of one gate.
pub const MAX_GATE_MATCHERS: usize = 32;
/// Matchers in one file.
pub const MAX_MATCHERS: usize = 1024;
/// Compiled program and lazy DFA cache limit of one pattern.
pub const REGEX_SIZE: usize = 256 * 1024;
/// Heap bytes the compiled patterns of one file hold together, as
/// `meta::Regex::memory_usage` counts them.
pub const SET_SIZE: usize = 4 * 1024 * 1024;
/// The engine a file may ask for with `min_engine_version`.
pub const ENGINE_VERSION: u32 = 4;
/// Parts of a version and digits in one, so that no file can take the last
/// version and block every later update.
const MAX_VERSION_PARTS: usize = 4;
const MAX_VERSION_DIGITS: usize = 8;
/// How deep groups and repeats may nest in a pattern.
const NEST_LIMIT: u32 = 32;

/// What the rules read: the visible rows joined with `\n` (trailing blanks
/// and empty rows cut), the title and the progress report.
#[derive(Debug, Clone, Copy, Default)]
pub struct Input<'a> {
    pub screen: &'a str,
    pub title: &'a str,
    pub progress: &'a str,
}

/// Where a rule looks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Region {
    /// The title from OSC 0 or OSC 2.
    Title,
    /// The last progress report, the text after `OSC 9 ;`, such as `4;0;`.
    Progress,
    Whole,
    BottomLines(usize),
    BottomNonEmptyLines(usize),
    TopNonEmptyLines(usize),
    AfterLastPromptMarker,
    BeforeCurrentPromptMarker,
    WholeWithoutCurrentPromptMarker,
    CurrentPromptBlockMarker,
    AfterCurrentPromptBlockMarker,
    PromptBoxBody,
    AbovePromptBox,
    LastNonEmptyAbovePromptBox,
    AfterLastHorizontalRule,
}

impl Region {
    fn parse(spec: &str) -> Option<Self> {
        let spec = spec.trim();
        Some(match spec {
            "osc_title" => Self::Title,
            "osc_progress" => Self::Progress,
            "whole_recent" => Self::Whole,
            "after_last_prompt_marker" => Self::AfterLastPromptMarker,
            "before_current_prompt_marker" => Self::BeforeCurrentPromptMarker,
            "whole_recent_without_current_prompt_marker" => Self::WholeWithoutCurrentPromptMarker,
            "current_prompt_block_marker" => Self::CurrentPromptBlockMarker,
            "after_current_prompt_block_marker" => Self::AfterCurrentPromptBlockMarker,
            "prompt_box_body" => Self::PromptBoxBody,
            "above_prompt_box" => Self::AbovePromptBox,
            "last_non_empty_above_prompt_box" => Self::LastNonEmptyAbovePromptBox,
            "after_last_horizontal_rule" => Self::AfterLastHorizontalRule,
            _ => {
                let (name, count) = spec.strip_suffix(')')?.split_once('(')?;
                if count.starts_with('0') || !count.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let count = usize::from(count.parse::<u16>().ok()?);
                match name {
                    "bottom_lines" => Self::BottomLines(count),
                    "bottom_non_empty_lines" => Self::BottomNonEmptyLines(count),
                    "top_non_empty_lines" => Self::TopNonEmptyLines(count),
                    _ => return None,
                }
            }
        })
    }

    /// The part of `input` the region names. O(n) for n bytes of screen.
    pub(crate) fn of(self, input: Input<'_>) -> &str {
        let screen = input.screen;
        match self {
            Self::Title => input.title,
            Self::Progress => input.progress,
            Self::Whole => screen,
            Self::BottomLines(count) => bottom_lines(screen, count),
            Self::BottomNonEmptyLines(count) => bottom_non_empty_lines(screen, count),
            Self::TopNonEmptyLines(count) => top_non_empty_lines(screen, count),
            Self::AfterLastPromptMarker => after_last_prompt_marker(screen),
            Self::BeforeCurrentPromptMarker => before_current_prompt_marker(screen),
            Self::WholeWithoutCurrentPromptMarker => {
                let lines: Vec<&str> = screen.lines().collect();
                if current_prompt_index(&lines).is_some() {
                    ""
                } else {
                    screen
                }
            }
            Self::CurrentPromptBlockMarker => current_prompt_block_marker(screen),
            Self::AfterCurrentPromptBlockMarker => after_current_prompt_block_marker(screen),
            Self::PromptBoxBody => prompt_box_body(screen),
            Self::AbovePromptBox => above_prompt_box(screen),
            Self::LastNonEmptyAbovePromptBox => above_prompt_box(screen)
                .lines()
                .rev()
                .find(|line| !line.trim().is_empty())
                .unwrap_or(""),
            Self::AfterLastHorizontalRule => after_last_horizontal_rule(screen),
        }
    }
}

/// One rule of a file.
#[derive(Debug, Clone)]
pub struct Rule {
    name: String,
    region: Region,
    priority: i32,
    report: Option<ScreenReport>,
    gate: Gate,
}

impl Rule {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn region(&self) -> Region {
        self.region
    }

    pub fn priority(&self) -> i32 {
        self.priority
    }

    /// `None` for a rule that only holds the last report.
    pub fn report(&self) -> Option<ScreenReport> {
        self.report
    }
}

#[derive(Debug, Clone, Default)]
struct Gate {
    all: Vec<Gate>,
    any: Vec<Gate>,
    not: Vec<Gate>,
    contains: Vec<String>,
    regex: Vec<Regex>,
    line_regex: Vec<Regex>,
}

impl Gate {
    fn matches(&self, text: &str, lower: &str) -> bool {
        self.contains.iter().all(|needle| lower.contains(needle))
            && self.regex.iter().all(|regex| regex.is_match(text))
            && self
                .line_regex
                .iter()
                .all(|regex| text.lines().any(|line| regex.is_match(line)))
            && self.all.iter().all(|gate| gate.matches(text, lower))
            && (self.any.is_empty() || self.any.iter().any(|gate| gate.matches(text, lower)))
            && !self.not.iter().any(|gate| gate.matches(text, lower))
    }

    #[cfg(test)]
    fn regexes(&self) -> usize {
        self.regex
            .iter()
            .chain(&self.line_regex)
            .map(Regex::memory_usage)
            .chain(
                [&self.all, &self.any, &self.not]
                    .into_iter()
                    .flatten()
                    .map(Gate::regexes),
            )
            .sum()
    }
}

/// A dotted version, compared part by part as numbers.
#[derive(Debug, Clone)]
pub struct Version(String);

impl Version {
    fn parse(value: &str) -> Option<Self> {
        let parts = value.split('.');
        let ok = parts.clone().count() <= MAX_VERSION_PARTS
            && parts.into_iter().all(|part| {
                (1..=MAX_VERSION_DIGITS).contains(&part.len())
                    && part.bytes().all(|b| b.is_ascii_digit())
            });
        ok.then(|| Self(value.to_owned()))
    }

    fn parts(&self) -> [u32; MAX_VERSION_PARTS] {
        let mut out = [0; MAX_VERSION_PARTS];
        for (slot, part) in out.iter_mut().zip(self.0.split('.')) {
            *slot = part.parse().unwrap_or(0);
        }
        out
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for Version {
    fn default() -> Self {
        Self("0".to_owned())
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.parts().cmp(&other.parts())
    }
}

/// One rule file, checked and compiled. The default has no rules.
#[derive(Debug, Clone, Default)]
pub struct Manifest {
    pub(crate) id: String,
    pub(crate) version: Version,
    /// Highest priority first; file order within a priority.
    pub(crate) rules: Vec<Rule>,
}

impl Manifest {
    /// Reads and checks a rule file. Every refusal names the line it is
    /// about. O(n) for n bytes plus the cost of compiling each pattern,
    /// bounded by [`REGEX_SIZE`].
    pub fn parse(src: &str) -> Result<Self, RuleSetError> {
        let file: FileSpec = toml::from_str(src).map_err(|error| RuleSetError {
            line: error.span().map_or(1, |span| line_of(src, &span)),
            problem: Problem::Syntax(error.message().trim().to_owned()),
        })?;
        let at = |span: Range<usize>, problem| RuleSetError {
            line: line_of(src, &span),
            problem,
        };
        let id = file.id.get_ref();
        if !valid_name(id, b"-") {
            return Err(at(file.id.span(), Problem::AgentName));
        }
        let version = match &file.version {
            None => Version::default(),
            Some(given) => Version::parse(given.get_ref())
                .ok_or_else(|| at(given.span(), Problem::Version(given.get_ref().clone())))?,
        };
        if let Some(engine) = &file.min_engine_version
            && *engine.get_ref() > ENGINE_VERSION
        {
            return Err(at(engine.span(), Problem::Engine(*engine.get_ref())));
        }
        if file.rules.len() > MAX_RULES {
            return Err(at(file.rules[MAX_RULES].span(), Problem::TooManyRules));
        }
        let mut limits = Limits {
            gates: 0,
            matchers: 0,
            budget: SET_SIZE,
        };
        let mut rules: Vec<Rule> = Vec::with_capacity(file.rules.len());
        for spec in file.rules {
            let span = spec.span();
            let spec = spec.into_inner();
            let name = spec.id.get_ref();
            if !valid_name(name, b"-_") {
                return Err(at(spec.id.span(), Problem::RuleName));
            }
            if rules.iter().any(|rule| rule.name == *name) {
                return Err(at(spec.id.span(), Problem::Duplicate(name.clone())));
            }
            let region = match &spec.region {
                None => Region::Whole,
                Some(region) => Region::parse(region.get_ref())
                    .ok_or_else(|| at(region.span(), Problem::Region(region.get_ref().clone())))?,
            };
            if matches!(region, Region::TopNonEmptyLines(_))
                && let Some(engine) = &file.min_engine_version
                && *engine.get_ref() < 3
            {
                return Err(at(engine.span(), Problem::TopLinesEngine));
            }
            if spec.state == Some(State::Starting)
                && let Some(engine) = &file.min_engine_version
                && *engine.get_ref() < 4
            {
                return Err(at(engine.span(), Problem::StartingEngine));
            }
            let report = report(&spec)
                .map_err(|(span, problem)| at(span.unwrap_or_else(|| spec.id.span()), problem))?;
            let gate = GateSpec {
                all: spec.all,
                any: spec.any,
                not: spec.not,
                contains: spec.contains,
                regex: spec.regex,
                line_regex: spec.line_regex,
            };
            if !gate.has_positive() {
                return Err(at(span, Problem::NoPositiveMatcher));
            }
            let gate = gate
                .compile(0, &mut limits)
                .map_err(|(place, problem)| at(place.unwrap_or_else(|| span.clone()), problem))?;
            rules.push(Rule {
                name: name.clone(),
                region,
                priority: spec.priority,
                report,
                gate,
            });
        }
        // Stable: file order stays within a priority.
        rules.sort_by_key(|rule| Reverse(rule.priority));
        Ok(Self {
            id: id.clone(),
            version,
            rules,
        })
    }

    /// The rule that matches `input`: the first in priority order. O(R * G *
    /// n) for R rules of G matchers over n bytes of screen.
    pub fn matching(&self, input: Input<'_>) -> Option<&Rule> {
        // Rules share regions, so each is lowered once.
        let mut lowered: Vec<(Region, String)> = Vec::new();
        self.rules.iter().find(|rule| {
            let text = rule.region.of(input);
            let at = lowered
                .iter()
                .position(|(region, _)| *region == rule.region)
                .unwrap_or_else(|| {
                    lowered.push((rule.region, text.to_lowercase()));
                    lowered.len() - 1
                });
            rule.gate.matches(text, &lowered[at].1)
        })
    }

    /// Heap bytes the compiled patterns hold.
    #[cfg(test)]
    pub(crate) fn regex_bytes(&self) -> usize {
        self.rules.iter().map(|rule| rule.gate.regexes()).sum()
    }
}

/// A rule file refused, and the line that says why.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {problem}")]
pub struct RuleSetError {
    /// 1 for the first line of the file.
    pub line: usize,
    pub problem: Problem,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Problem {
    #[error("{0}")]
    Syntax(String),
    #[error("the agent name must be 1 to {MAX_NAME} of a to z, 0 to 9 and -")]
    AgentName,
    #[error("a rule name must be 1 to {MAX_NAME} of a to z, 0 to 9, - and _")]
    RuleName,
    #[error("rule `{0}` is named twice")]
    Duplicate(String),
    #[error("a rule set holds at most {MAX_RULES} rules")]
    TooManyRules,
    #[error("unknown region `{0}`")]
    Region(String),
    #[error("top_non_empty_lines needs min_engine_version of at least 3 when declared")]
    TopLinesEngine,
    #[error("starting needs min_engine_version of at least 4 when declared")]
    StartingEngine,
    #[error("kind must be `permission`, `question` or `sign-in`, not `{0}`")]
    Kind(String),
    #[error("kind only applies to `blocked`")]
    KindOutsideBlocked,
    #[error("skip_state_update needs state `unknown` and no visible flag")]
    SkipState,
    #[error("a rule or gate needs something to match")]
    NoPositiveMatcher,
    #[error("gates nest at most {MAX_GATE_DEPTH} deep")]
    TooDeep,
    #[error("a rule set holds at most {MAX_GATES} gates")]
    TooManyGates,
    #[error(
        "a gate holds at most {MAX_GATE_MATCHERS} matchers and a rule set at most {MAX_MATCHERS}"
    )]
    TooManyMatchers,
    #[error("an empty pattern matches every screen")]
    EmptyPattern,
    #[error("a pattern holds at most {MAX_PATTERN} characters, this one {0}")]
    PatternTooLong(usize),
    #[error("invalid pattern: {0}")]
    Pattern(String),
    #[error("the set's patterns compile to more than {SET_SIZE} bytes together")]
    SetTooBig,
    #[error(
        "version must be up to {MAX_VERSION_PARTS} numbers of {MAX_VERSION_DIGITS} digits joined by dots, not `{0}`"
    )]
    Version(String),
    #[error("the file needs rule engine {0}; this build has {ENGINE_VERSION}")]
    Engine(u32),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileSpec {
    id: Spanned<String>,
    version: Option<Spanned<String>>,
    min_engine_version: Option<Spanned<u32>>,
    #[serde(rename = "updated_at")]
    _updated_at: Option<String>,
    #[serde(default, rename = "aliases")]
    _aliases: Vec<String>,
    #[serde(default)]
    rules: Vec<Spanned<RuleSpec>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(clippy::struct_excessive_bools, reason = "the upstream format's flags")]
struct RuleSpec {
    id: Spanned<String>,
    state: Option<State>,
    kind: Option<Spanned<String>>,
    #[serde(default)]
    priority: i32,
    region: Option<Spanned<String>>,
    #[serde(default)]
    visible_idle: bool,
    #[serde(default)]
    visible_blocker: bool,
    #[serde(default)]
    visible_working: bool,
    #[serde(default)]
    skip_state_update: bool,
    #[serde(default)]
    all: Vec<Spanned<GateSpec>>,
    #[serde(default)]
    any: Vec<Spanned<GateSpec>>,
    #[serde(default)]
    not: Vec<Spanned<GateSpec>>,
    #[serde(default)]
    contains: Vec<Spanned<String>>,
    #[serde(default)]
    regex: Vec<Spanned<String>>,
    #[serde(default)]
    line_regex: Vec<Spanned<String>>,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum State {
    Starting,
    Idle,
    Working,
    Blocked,
    Unknown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GateSpec {
    #[serde(default)]
    all: Vec<Spanned<GateSpec>>,
    #[serde(default)]
    any: Vec<Spanned<GateSpec>>,
    #[serde(default)]
    not: Vec<Spanned<GateSpec>>,
    #[serde(default)]
    contains: Vec<Spanned<String>>,
    #[serde(default)]
    regex: Vec<Spanned<String>>,
    #[serde(default)]
    line_regex: Vec<Spanned<String>>,
}

/// What is left of the file's limits.
struct Limits {
    gates: usize,
    matchers: usize,
    budget: usize,
}

/// Where a gate was refused; `None` for the enclosing rule.
type Refused = (Option<Range<usize>>, Problem);

impl GateSpec {
    fn has_positive(&self) -> bool {
        !(self.contains.is_empty()
            && self.regex.is_empty()
            && self.line_regex.is_empty()
            && self.all.is_empty()
            && self.any.is_empty())
    }

    fn compile(self, depth: usize, limits: &mut Limits) -> Result<Gate, Refused> {
        if depth > MAX_GATE_DEPTH {
            return Err((None, Problem::TooDeep));
        }
        limits.gates += 1;
        if limits.gates > MAX_GATES {
            return Err((None, Problem::TooManyGates));
        }
        let own = self.contains.len() + self.regex.len() + self.line_regex.len();
        limits.matchers += own;
        if own > MAX_GATE_MATCHERS || limits.matchers > MAX_MATCHERS {
            return Err((None, Problem::TooManyMatchers));
        }
        let mut gate = Gate::default();
        for needle in &self.contains {
            bounded(needle.get_ref()).map_err(|problem| (Some(needle.span()), problem))?;
            gate.contains.push(needle.get_ref().to_lowercase());
        }
        for (sources, compiled) in [
            (&self.regex, &mut gate.regex),
            (&self.line_regex, &mut gate.line_regex),
        ] {
            for source in sources {
                compiled.push(
                    compile(source.get_ref(), &mut limits.budget)
                        .map_err(|problem| (Some(source.span()), problem))?,
                );
            }
        }
        for (nested, compiled, negated) in [
            (self.all, &mut gate.all, false),
            (self.any, &mut gate.any, false),
            (self.not, &mut gate.not, true),
        ] {
            for spec in nested {
                let span = spec.span();
                let spec = spec.into_inner();
                // A `not` gate may hold only a `not` of its own.
                if !spec.has_positive() && (!negated || spec.not.is_empty()) {
                    return Err((Some(span), Problem::NoPositiveMatcher));
                }
                compiled.push(
                    spec.compile(depth + 1, limits)
                        .map_err(|(place, problem)| (place.or(Some(span)), problem))?,
                );
            }
        }
        Ok(gate)
    }
}

type ReportRefused = (Option<Range<usize>>, Problem);

fn report(spec: &RuleSpec) -> Result<Option<ScreenReport>, ReportRefused> {
    let state = spec.state.unwrap_or(State::Unknown);
    if spec.skip_state_update
        && (state != State::Unknown
            || spec.visible_idle
            || spec.visible_blocker
            || spec.visible_working)
    {
        return Err((None, Problem::SkipState));
    }
    let kind = match &spec.kind {
        None => None,
        Some(kind) if state != State::Blocked => {
            return Err((Some(kind.span()), Problem::KindOutsideBlocked));
        }
        Some(kind) => Some(match kind.get_ref().as_str() {
            "permission" => InputKind::Permission,
            "question" => InputKind::Question,
            "sign-in" => InputKind::SignIn,
            other => return Err((Some(kind.span()), Problem::Kind(other.to_owned()))),
        }),
    };
    Ok(match state {
        State::Starting => Some(ScreenReport::Starting),
        State::Idle => Some(ScreenReport::Idle),
        State::Working => Some(ScreenReport::Working),
        State::Blocked => Some(ScreenReport::NeedsInput(kind)),
        State::Unknown => None,
    })
}

fn bounded(pattern: &str) -> Result<(), Problem> {
    if pattern.is_empty() {
        return Err(Problem::EmptyPattern);
    }
    let chars = pattern.chars().count();
    if chars > MAX_PATTERN {
        return Err(Problem::PatternTooLong(chars));
    }
    Ok(())
}

/// Compiles one pattern and takes its heap bytes off `budget`. O(P) for
/// a pattern of P bytes, bounded by [`REGEX_SIZE`].
fn compile(pattern: &str, budget: &mut usize) -> Result<Regex, Problem> {
    bounded(pattern)?;
    let regex = Regex::builder()
        .syntax(syntax::Config::new().nest_limit(NEST_LIMIT))
        .configure(
            Regex::config()
                .nfa_size_limit(Some(REGEX_SIZE))
                .onepass_size_limit(Some(REGEX_SIZE))
                .hybrid_cache_capacity(REGEX_SIZE),
        )
        .build(pattern)
        .map_err(|error| {
            Problem::Pattern(match (error.size_limit(), error.syntax_error()) {
                (Some(limit), _) => format!("compiles past the size limit of {limit} bytes"),
                (None, Some(syntax)) => one_line(&syntax.to_string()),
                (None, None) => one_line(&error.to_string()),
            })
        })?;
    *budget = budget
        .checked_sub(regex.memory_usage())
        .ok_or(Problem::SetTooBig)?;
    Ok(regex)
}

/// The regex crate's message spans several lines with a caret drawing; the
/// last line says what is wrong.
fn one_line(message: &str) -> String {
    message
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or(message)
        .trim_start_matches("error: ")
        .to_owned()
}

fn valid_name(name: &str, marks: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || marks.contains(&b))
}

/// The 1-based line holding byte `span.start` of `src`.
fn line_of(src: &str, span: &Range<usize>) -> usize {
    let end = span.start.min(src.len());
    src.as_bytes()[..end].split(|&b| b == b'\n').count()
}

/// The byte `lines[index]` of `content` starts at.
fn line_start(content: &str, lines: &[&str], index: usize) -> usize {
    lines[..index.min(lines.len())]
        .iter()
        .map(|line| line.len() + 1)
        .sum::<usize>()
        .min(content.len())
}

fn from_line<'a>(content: &'a str, lines: &[&str], index: usize) -> &'a str {
    &content[line_start(content, lines, index)..]
}

fn bottom_lines(content: &str, count: usize) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    from_line(content, &lines, lines.len().saturating_sub(count))
}

fn bottom_non_empty_lines(content: &str, count: usize) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    lines
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, line)| !line.trim().is_empty())
        .take(count)
        .last()
        .map_or("", |(index, _)| from_line(content, &lines, index))
}

fn top_non_empty_lines(content: &str, count: usize) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .take(count)
        .last()
        .map_or("", |(index, _)| {
            &content[..line_start(content, &lines, index + 1)]
        })
}

/// Codex's composer row.
fn prompt_line(line: &str) -> bool {
    line == "›" || line.starts_with("› ")
}

/// A row that starts one of Codex's transcript blocks.
fn block_marker_line(line: &str) -> bool {
    line.starts_with(['•', '■', '✗', '✓'])
}

/// The composer row, when no transcript block comes after it.
fn current_prompt_index(lines: &[&str]) -> Option<usize> {
    let prompt = lines.iter().rposition(|line| prompt_line(line))?;
    (!lines[prompt + 1..]
        .iter()
        .any(|line| block_marker_line(line)))
    .then_some(prompt)
}

fn after_last_prompt_marker(content: &str) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    lines
        .iter()
        .rposition(|line| prompt_line(line))
        .map_or(content, |index| from_line(content, &lines, index + 1))
}

fn before_current_prompt_marker(content: &str) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    current_prompt_index(&lines).map_or(content, |index| {
        &content[..line_start(content, &lines, index)]
    })
}

fn current_prompt_block_marker(content: &str) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    current_prompt_index(&lines)
        .and_then(|prompt| {
            lines[..prompt]
                .iter()
                .rev()
                .find(|line| block_marker_line(line))
        })
        .copied()
        .unwrap_or("")
}

fn after_current_prompt_block_marker(content: &str) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    current_prompt_index(&lines)
        .and_then(|prompt| {
            lines[..prompt]
                .iter()
                .rposition(|line| block_marker_line(line))
        })
        .map_or("", |block| from_line(content, &lines, block))
}

fn horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    let rest = trimmed.trim_start_matches('─');
    let drawn = (trimmed.len() - rest.len()) / '─'.len_utf8();
    drawn > 0 && (rest.trim_start().is_empty() || drawn >= 3)
}

/// The upper of the two rules around the input box.
fn prompt_box_top(lines: &[&str]) -> Option<usize> {
    (0..lines.len())
        .rev()
        .filter(|&index| horizontal_rule(lines[index]))
        .nth(1)
}

fn prompt_box_body(content: &str) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    let Some(top) = prompt_box_top(&lines) else {
        return "";
    };
    let end = lines[top + 1..]
        .iter()
        .position(|line| horizontal_rule(line))
        .map_or(lines.len(), |at| top + 1 + at);
    &content[line_start(content, &lines, top + 1)..line_start(content, &lines, end)]
}

fn above_prompt_box(content: &str) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    prompt_box_top(&lines).map_or(content, |top| &content[..line_start(content, &lines, top)])
}

fn after_last_horizontal_rule(content: &str) -> &str {
    let lines: Vec<&str> = content.lines().collect();
    lines
        .iter()
        .rposition(|line| horizontal_rule(line))
        .map_or(content, |rule| from_line(content, &lines, rule + 1))
}

#[cfg(test)]
mod tests;
