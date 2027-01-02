// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_domain::HostId;
use tauminus_domain::agent_product::{AgentProduct, Key};
use tauminus_domain::agent_status::ScreenReport;

use super::*;

fn matched(set: &RuleSet, title: &str, screen: &str) -> Option<(String, Option<ScreenReport>)> {
    let input = Input {
        screen,
        title,
        progress: "",
    };
    set.evaluate(input)
        .map(|rule| (rule.name().to_owned(), rule.report()))
}

fn built_in(agent: &str) -> Arc<RuleSet> {
    RuleBook::built_in()
        .rules_for(&HostRef::Local, agent)
        .unwrap()
        .0
}

#[test]
fn the_built_in_sets_parse_one_for_each_product_with_screen_rules() {
    let sets: Vec<RuleSet> = BUILT_IN
        .iter()
        .map(|src| RuleSet::parse(src).unwrap())
        .collect();
    let with_rules: Vec<&str> = AgentProduct::ALL
        .into_iter()
        .filter_map(|product| product.key(Key::RuleSet))
        .collect();
    let agents: Vec<&str> = sets.iter().map(RuleSet::agent).collect();
    assert_eq!(agents, with_rules);
    assert_eq!(sets.len(), 13);
    // The 83 upstream rules, five for Claude Code, two for Gemini and one for OpenCode.
    assert_eq!(sets.iter().map(|set| set.rules().len()).sum::<usize>(), 91);
    assert!(
        RuleBook::built_in()
            .rules_for(&HostRef::Local, "aider")
            .is_none()
    );
}

#[test]
fn the_built_in_sets_hold_under_a_quarter_of_the_budget() {
    for src in BUILT_IN {
        let set = RuleSet::parse(src).unwrap();
        let held = set.manifest.regex_bytes();
        assert!(held < SET_SIZE / 4, "{}: {held}", set.agent());
    }
}

/// The CLIs of the acceptance table have no recording: their rules on a
/// prompt and a running turn.
#[test]
fn gemini_and_copilot_read_their_prompt_and_their_work() {
    let needs_input = Some(ScreenReport::NeedsInput(None));
    for (agent, screen, report) in [
        (
            "gemini-cli",
            "│ Allow execution of: ping?\n│ 1. Yes, allow once\n",
            needs_input,
        ),
        (
            "gemini-cli",
            "⠋ Thinking (esc to cancel, 3s)\n",
            Some(ScreenReport::Working),
        ),
        (
            "copilot-cli",
            "Do you want to run this command?\n↑↓ to navigate · Enter to select · Esc to cancel\n",
            needs_input,
        ),
        (
            "copilot-cli",
            "◎ Running ping (Esc to cancel)\n",
            Some(ScreenReport::Working),
        ),
    ] {
        let found = matched(&built_in(agent), "", screen);
        assert_eq!(found.and_then(|found| found.1), report, "{agent}: {screen}");
    }
}

#[test]
fn prompt_words_in_an_answer_are_not_a_request_for_input() {
    let book = RuleBook::built_in();
    for (agent, answer) in [
        ("gemini-cli", "Do you want to proceed?\n1. Yes 2. No"),
        ("gemini-cli", "Waiting for user confirmation? Yes."),
        ("gemini-cli", "❯ Yesterday we allowed access"),
        ("claude-code", "Do you want to proceed?\n1. Yes 2. No"),
        ("claude-code", "The process is waiting for permission."),
        (
            "claude-code",
            "Run a dynamic workflow? Press Esc to cancel.",
        ),
        (
            "claude-code",
            "Bash command\nDo you want to proceed?\n1. Yes 2. No",
        ),
        ("codex", "Would you like to continue? Yes."),
        ("codex", "The dialog asks: Allow command?"),
        (
            "codex",
            "Press enter to confirm or esc to cancel the change.",
        ),
        (
            "codex",
            "Folder access: Do you trust the contents of this directory?",
        ),
        ("amp", "Run this command? It is waiting for approval."),
        ("cline", "You can let Cline use this tool."),
        ("hermes", "Skill setup requires a sudo password."),
        ("hermes", "Type your answer and press Enter."),
        (
            "hermes",
            "For a dangerous action, choose Show full command.",
        ),
        (
            "kiro-cli",
            "Use arrows to navigate, Enter to submit and Esc to cancel.",
        ),
        ("qwen-code", "Apply this change? Yes, allow once."),
    ] {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        let report = matched(&set, "", answer).and_then(|found| found.1);
        assert!(
            !matches!(report, Some(ScreenReport::NeedsInput(_))),
            "{agent}: {answer}"
        );
    }
}

#[test]
fn a_visible_choice_or_input_control_still_requests_input() {
    let book = RuleBook::built_in();
    for (agent, prompt) in [
        ("gemini-cli", "Do you want to proceed?\n❯ 1. Yes\n  2. No"),
        (
            "gemini-cli",
            "Waiting for user confirmation\n  1. Yes\n❯ 2. No",
        ),
        ("claude-code", "Do you want to proceed?\n❯ 1. Yes\n  2. No"),
        (
            "claude-code",
            "Run a dynamic workflow?\n❯ Yes\nEsc to cancel",
        ),
        ("codex", "Would you like to continue?\n❯ Yes\n  No"),
        ("codex", "Allow command? [y/n]"),
        (
            "codex",
            "› 1. Yes\n  2. No\nPress enter to confirm or esc to cancel",
        ),
        (
            "codex",
            "Folder access\nDo you trust the contents of this directory?\n› 1. Yes",
        ),
        ("amp", "Run this command?\n❯ Approve\n  Deny with feedback"),
        ("cline", "Let Cline use this tool?\n❯ Yes\n  No"),
        ("hermes", "Sudo password: "),
        (
            "hermes",
            "Hermes needs your input\n▸ Option A\n↑/↓ select · Enter confirm",
        ),
        (
            "hermes",
            "Dangerous command\n▸ 1. Allow once\nEnter confirm",
        ),
        (
            "kiro-cli",
            "↑↓ to navigate · Enter to submit · Esc to cancel",
        ),
        ("qwen-code", "Apply this change?\n❯ 1. Yes, allow once"),
    ] {
        let (set, _) = book.rules_for(&HostRef::Local, agent).unwrap();
        let report = matched(&set, "", prompt).and_then(|found| found.1);
        assert!(
            matches!(report, Some(ScreenReport::NeedsInput(_))),
            "{agent}: {prompt}"
        );
    }
}

#[test]
fn only_the_codex_status_prefix_reads_action_required_in_the_title() {
    let set = built_in("codex");
    // As the permission replay sets it.
    for title in [
        "[ ! ] Action Required | Run touch probe.txt | work-codex",
        "[ . ] Action Required | Run touch probe.txt | work-codex",
    ] {
        assert_eq!(
            matched(&set, title, ""),
            Some((
                "osc_title_blocked".to_owned(),
                Some(ScreenReport::NeedsInput(None))
            )),
            "{title}"
        );
    }
    // A task summary that holds the words, idle and working.
    for title in [
        "Fix the Action Required banner | work-codex",
        "Action Required banner | work-codex",
        "[ ! ] Action Required banner | work-codex",
    ] {
        let found = matched(&set, title, "").and_then(|found| found.1);
        assert_eq!(found, Some(ScreenReport::Idle), "{title}");
    }
    let working = matched(&set, "⠇ Fix the Action Required banner | work-codex", "");
    assert_eq!(working.unwrap().1, Some(ScreenReport::Working));
}

// The book.

fn host(id: &str) -> HostRef {
    HostRef::Saved(HostId::parse(id).unwrap())
}

fn agent_set(agent: &str, version: u32, pattern: &str) -> String {
    format!(
        "id = \"{agent}\"\nversion = \"{version}\"\n[[rules]]\nid = \"only\"\nstate = \"working\"\nregex = ['{pattern}']\n"
    )
}

#[test]
fn a_files_short_agent_name_means_the_product() {
    for (name, product) in [
        ("claude", "claude-code"),
        ("claude-code", "claude-code"),
        ("gemini", "gemini-cli"),
        ("copilot", "copilot-cli"),
        ("github-copilot", "copilot-cli"),
        ("kiro", "kiro-cli"),
        ("qwen", "qwen-code"),
        ("codex", "codex"),
    ] {
        let set = RuleSet::parse(&agent_set(name, 1, "x")).unwrap();
        assert_eq!(set.agent(), product);
        // An override under either name is that product's.
        let mut book = RuleBook::built_in();
        book.set_override(host("a"), product, &agent_set(name, 1, "x"))
            .unwrap();
        assert!(book.rules_for(&host("a"), product).unwrap().1);
    }
}

#[test]
fn an_empty_override_can_be_set_read_and_cleared_under_either_name() {
    let mut book = RuleBook::built_in();
    let host = host("a");
    let names = ["gemini", "gemini-cli"];
    let base = book.rules_for(&host, "gemini-cli").unwrap().0;
    for set_as in names {
        for clear_as in names {
            assert_eq!(
                book.set_override(host.clone(), set_as, ""),
                Ok(Change::Added)
            );
            for name in names {
                let (set, overridden) = book.rules_for(&host, name).unwrap();
                assert!(overridden && set.rules().is_empty());
            }
            assert!(book.clear_override(&host, clear_as));
            for name in names {
                let (set, overridden) = book.rules_for(&host, name).unwrap();
                assert!(!overridden && Arc::ptr_eq(&base, &set));
            }
        }
    }
}

#[test]
fn a_host_override_replaces_only_the_named_agents_rules() {
    let mut book = RuleBook::built_in();
    let base_claude = book.rules_for(&host("a"), "claude-code").unwrap().0;
    let base_codex = book.rules_for(&host("a"), "codex").unwrap().0;
    let change = book
        .set_override(
            host("a"),
            "claude-code",
            &agent_set("claude-code", 1, "mine"),
        )
        .unwrap();
    assert_eq!(change, Change::Added);
    let (on_a, overridden) = book.rules_for(&host("a"), "claude-code").unwrap();
    assert!(overridden);
    assert_eq!(on_a.rules()[0].name(), "only");
    // The other agent on the same host, and the same agent elsewhere, keep
    // the base set.
    let (codex, overridden) = book.rules_for(&host("a"), "codex").unwrap();
    assert!(!overridden && Arc::ptr_eq(&codex, &base_codex));
    let (elsewhere, overridden) = book.rules_for(&host("b"), "claude-code").unwrap();
    assert!(!overridden && Arc::ptr_eq(&elsewhere, &base_claude));
    let (local, _) = book.rules_for(&HostRef::Local, "claude-code").unwrap();
    assert!(Arc::ptr_eq(&local, &base_claude));
    // Replacing and clearing.
    let change = book
        .set_override(
            host("a"),
            "claude-code",
            &agent_set("claude-code", 1, "again"),
        )
        .unwrap();
    assert_eq!(change, Change::Replaced);
    assert!(book.clear_override(&host("a"), "claude-code"));
    assert!(!book.clear_override(&host("a"), "claude-code"));
    let (back, overridden) = book.rules_for(&host("a"), "claude-code").unwrap();
    assert!(!overridden && Arc::ptr_eq(&back, &base_claude));
}

#[test]
fn an_override_may_add_rules_for_an_agent_with_no_base_set() {
    let mut book = RuleBook::built_in();
    assert!(book.rules_for(&host("a"), "aider").is_none());
    book.set_override(host("a"), "aider", &agent_set("aider", 1, "x"))
        .unwrap();
    assert!(book.rules_for(&host("a"), "aider").unwrap().1);
    assert!(book.rules_for(&host("b"), "aider").is_none());
}

#[test]
fn an_override_for_another_agent_than_its_file_names_is_refused() {
    let mut book = RuleBook::built_in();
    let error = book
        .set_override(host("a"), "codex", &agent_set("claude-code", 1, "x"))
        .unwrap_err();
    assert_eq!(
        error,
        RuleBookError::WrongAgent {
            expected: "codex".into(),
            found: "claude-code".into()
        }
    );
    assert!(!book.rules_for(&host("a"), "codex").unwrap().1);
    assert!(!book.rules_for(&host("a"), "claude-code").unwrap().1);
}

#[test]
fn an_invalid_override_keeps_the_previous_one() {
    let mut book = RuleBook::built_in();
    book.set_override(host("a"), "codex", &agent_set("codex", 1, "first"))
        .unwrap();
    let error = book
        .set_override(host("a"), "codex", &agent_set("codex", 2, "(bad"))
        .unwrap_err();
    let RuleBookError::Invalid(error) = error else {
        panic!("{error}");
    };
    assert_eq!(error.line, 6);
    let (set, overridden) = book.rules_for(&host("a"), "codex").unwrap();
    assert!(overridden);
    assert_eq!(set.version(), "1");
}

#[test]
fn an_invalid_update_keeps_the_previous_set() {
    let mut book = RuleBook::built_in();
    let before = book.rules_for(&HostRef::Local, "codex").unwrap().0;
    let error = book.update(&agent_set("codex", 9999, "[")).unwrap_err();
    let RuleBookError::Invalid(error) = error else {
        panic!("{error}");
    };
    assert_eq!(error.line, 6);
    assert!(Arc::ptr_eq(
        &book.rules_for(&HostRef::Local, "codex").unwrap().0,
        &before
    ));
}

#[test]
fn an_update_must_be_newer_than_the_active_set() {
    let mut book = RuleBook::built_in();
    let active = built_in("codex").version().to_owned();
    for version in [1, 2025] {
        let error = book.update(&agent_set("codex", version, "x")).unwrap_err();
        assert_eq!(
            error,
            RuleBookError::NotNewer {
                agent: "codex".into(),
                active: active.clone(),
                offered: version.to_string()
            }
        );
    }
    let set = book.update(&agent_set("codex", 2027, "x")).unwrap();
    assert_eq!(set.version(), "2027");
    assert_eq!(
        book.rules_for(&HostRef::Local, "codex")
            .unwrap()
            .0
            .version(),
        "2027"
    );
    // The same version again is not newer.
    assert!(book.update(&agent_set("codex", 2027, "x")).is_err());
    // An agent with no set takes any version.
    assert!(book.update(&agent_set("aider", 1, "x")).is_ok());
}

#[test]
fn an_update_with_no_rules_is_refused() {
    let mut book = RuleBook::built_in();
    let before = book.rules_for(&HostRef::Local, "codex").unwrap().0;
    let empty = "id = \"codex\"\nversion = \"9999\"\n";
    assert_eq!(
        book.update(empty).unwrap_err(),
        RuleBookError::NoRules {
            agent: "codex".into(),
            version: "9999".into()
        }
    );
    assert!(Arc::ptr_eq(
        &book.rules_for(&HostRef::Local, "codex").unwrap().0,
        &before
    ));
    // A new agent cannot be added empty either.
    assert!(book.update(&empty.replace("codex", "aider")).is_err());
    assert!(book.rules_for(&HostRef::Local, "aider").is_none());
}

#[test]
fn an_empty_override_turns_one_agents_rules_off_on_one_host() {
    for empty in ["", "\n# nothing here\n", "id = \"codex\"\n"] {
        let mut book = RuleBook::built_in();
        book.set_override(host("a"), "codex", empty).unwrap();
        let (set, overridden) = book.rules_for(&host("a"), "codex").unwrap();
        assert!(overridden);
        assert!(set.rules().is_empty());
        assert!(
            !book
                .rules_for(&host("b"), "codex")
                .unwrap()
                .0
                .rules()
                .is_empty()
        );
    }
    // A broken file is not an empty one.
    let mut book = RuleBook::built_in();
    assert!(book.set_override(host("a"), "codex", "id = ").is_err());
    assert!(!book.rules_for(&host("a"), "codex").unwrap().1);
}

#[test]
fn books_share_built_in_rules_but_not_updates_or_host_overrides() {
    let mut book = RuleBook::built_in();
    let other = RuleBook::built_in();
    let original = book.rules_for(&host("a"), "codex").unwrap().0;
    let shared = other.rules_for(&host("a"), "codex").unwrap().0;
    assert!(Arc::ptr_eq(&original, &shared));

    book.set_override(host("a"), "codex", "").unwrap();
    book.update(&agent_set("codex", 5000, "new")).unwrap();
    for id in ["a", "b"] {
        let (set, overridden) = other.rules_for(&host(id), "codex").unwrap();
        assert!(!overridden);
        assert!(Arc::ptr_eq(&original, &set));
    }
}

#[test]
fn an_update_reaches_hosts_without_an_override_only() {
    let mut book = RuleBook::built_in();
    book.set_override(host("a"), "codex", &agent_set("codex", 1, "mine"))
        .unwrap();
    book.update(&agent_set("codex", 5000, "new")).unwrap();
    assert_eq!(
        book.rules_for(&host("a"), "codex").unwrap().0.version(),
        "1"
    );
    assert_eq!(
        book.rules_for(&host("b"), "codex").unwrap().0.version(),
        "5000"
    );
}
