// SPDX-FileCopyrightText: Herdr contributors
// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: Apache-2.0
//
// The engine's cases are herdr's, src/detect/manifest/tests.rs at fc0f99a5,
// without those of its remote and cached files; the limits' are ours.

use std::fmt::Write as _;

use super::*;

fn manifest(rules: &str) -> Manifest {
    Manifest::parse(&format!("id = \"codex\"\n{rules}")).unwrap()
}

fn refused(rules: &str) -> RuleSetError {
    Manifest::parse(&format!("id = \"codex\"\n{rules}")).unwrap_err()
}

fn screen(text: &str) -> Input<'_> {
    Input {
        screen: text,
        ..Input::default()
    }
}

fn matched<'a>(manifest: &'a Manifest, input: Input<'_>) -> Option<&'a str> {
    manifest.matching(input).map(Rule::name)
}

#[test]
fn rule_semantics_apply_gates_priority_and_line_regex() {
    let set = manifest(
        r#"
[[rules]]
id = "low_contains"
state = "idle"
priority = 1
contains = ["match"]

[[rules]]
id = "high_nested_gates"
state = "working"
priority = 10
contains = ["MATCH"]
all = [
  { any = [{ regex = ["w[io]n"] }, { contains = ["fallback"] }] },
]
not = [
  { contains = ["blocked"] },
]

[[rules]]
id = "line_regex"
state = "blocked"
priority = 20
line_regex = ["^exact line$"]
"#,
    );
    for (text, rule) in [
        ("match win", Some("high_nested_gates")),
        ("Match win blocked", Some("low_contains")),
        ("before\nexact line\nafter", Some("line_regex")),
        ("an exact line", None),
    ] {
        assert_eq!(matched(&set, screen(text)), rule, "{text}");
    }
}

#[test]
fn a_tie_takes_the_first_rule_in_the_file() {
    let set = manifest(
        r#"
[[rules]]
id = "first"
state = "idle"
contains = ["a"]

[[rules]]
id = "second"
state = "working"
contains = ["a"]
"#,
    );
    assert_eq!(matched(&set, screen("a")), Some("first"));
}

// A synthetic terminal protocol: live controls may precede a named divider
// and an optional panel, but a newer prompt or output makes them historical.
#[test]
fn end_anchored_footer_gates_allow_only_auxiliary_tail() {
    let set = manifest(
        r"
[[rules]]
id = 'live_controls'
state = 'blocked'
region = 'whole_recent'
regex = ['(?i)(?:^|\n)controls:\s+(?:confirm-marker|select-marker\s+navigate-marker)\s+cancel-marker[ \t]*\n---[^\n]*(?:\npanel: \d+(?:\nrow: [^\n]+)+(?:\n… \+\d+ pending)?)?(?:\n[ \t]*)*\z']
",
    );
    let footer = "controls: select-marker navigate-marker cancel-marker";
    for tail in [
        "--- name",
        "--- name\npanel: 5\nrow: active\nrow: pending\nrow: done\n",
        "--- name\npanel: 5\nrow: active\nrow: done\n… +3 pending",
    ] {
        let live = format!("old output\n{footer}\n{tail}");
        assert!(matched(&set, screen(&live)).is_some(), "{tail}");
        for later in [
            "new output",
            "prompt:",
            "--- next\nprompt:",
            "prompt: continue…",
            "working: processing…",
            "…ordinary output",
            "finished…",
            "… +2 arbitrary words",
        ] {
            let text = format!("{live}\n{later}");
            assert!(matched(&set, screen(&text)).is_none(), "{text}");
        }
    }
    for tail in [
        "--- name\n… +2 pending",
        "--- name\nrow: active",
        "--- name\npanel: 5",
        "--- name\npanel: 5\nrow: active\n  working: processing…",
        "--- name\npanel: 5\nrow: active\n  prompt: continue…",
    ] {
        let text = format!("{footer}\n{tail}");
        assert!(matched(&set, screen(&text)).is_none(), "{text}");
    }
    for controls in [
        "controls: confirm-marker cancel-marker",
        "controls: select-marker\nnavigate-marker cancel-marker",
        "controls:\nselect-marker\nnavigate-marker\ncancel-marker",
    ] {
        let text = format!("{controls}\n--- name");
        assert!(matched(&set, screen(&text)).is_some(), "{text}");
    }
    for controls in [
        "controls: select-marker cancel-marker",
        "controls: navigate-marker cancel-marker",
        "controls: confirm-marker",
        "controls: select-marker unrelated navigate-marker cancel-marker",
        "controls: select-marker\nprompt: navigate-marker cancel-marker",
    ] {
        let text = format!("confirm-marker navigate-marker\n{controls}\n--- name");
        assert!(matched(&set, screen(&text)).is_none(), "{text}");
    }
}

#[test]
fn paired_alternatives_require_complete_gates_at_bottom_buffer() {
    let set = manifest(
        r#"
[[rules]]
id = "paired"
state = "blocked"
region = "bottom_non_empty_lines(3)"
visible_blocker = true
any = [
  { all = [
    { contains = ["alpha heading"] },
    { regex = ['alpha\s+control\s*\z'] },
  ] },
  { all = [
    { contains = ["beta heading"] },
    { regex = ['beta\s+control\s*\z'] },
  ] },
]
"#,
    );
    for text in [
        "alpha heading\nalpha control",
        "beta heading\nbeta\ncontrol",
    ] {
        assert_eq!(matched(&set, screen(text)), Some("paired"), "{text}");
    }
    for text in [
        "alpha heading\nbeta control",
        "beta heading\nalpha control",
        "beta control",
        "beta heading",
        "beta heading\nbeta control\nnewer content",
        "beta heading\nfiller one\nfiller two\nbeta control",
    ] {
        assert_eq!(matched(&set, screen(text)), None, "{text}");
    }
}

#[test]
fn osc_regions_use_separate_inputs_and_share_rule_priority() {
    let set = manifest(
        r#"
[[rules]]
id = "screen"
state = "idle"
priority = 10
region = "whole_recent"
contains = ["screen-marker"]

[[rules]]
id = "title"
state = "working"
priority = 20
region = "osc_title"
regex = ['^title-marker$']

[[rules]]
id = "progress"
state = "blocked"
priority = 30
region = "osc_progress"
regex = ['^progress-marker$']
"#,
    );
    for (text, title, progress, rule) in [
        ("screen-marker", "", "", "screen"),
        ("screen-marker", "title-marker", "", "title"),
        (
            "screen-marker",
            "title-marker",
            "progress-marker",
            "progress",
        ),
        (
            "screen-marker title-marker progress-marker",
            "",
            "",
            "screen",
        ),
    ] {
        let input = Input {
            screen: text,
            title,
            progress,
        };
        assert_eq!(matched(&set, input), Some(rule));
    }
    let swapped = Input {
        screen: "",
        title: "progress-marker",
        progress: "title-marker",
    };
    assert_eq!(matched(&set, swapped), None);
}

#[test]
fn a_skip_rule_wins_and_reports_nothing() {
    let set = manifest(
        r#"
[[rules]]
id = "activity"
state = "working"
priority = 10
visible_working = true
contains = ["activity-marker"]

[[rules]]
id = "overlay"
state = "unknown"
priority = 20
skip_state_update = true
contains = ["overlay-marker"]
"#,
    );
    let found = set
        .matching(screen("activity-marker overlay-marker"))
        .unwrap();
    assert_eq!((found.name(), found.report()), ("overlay", None));
}

#[test]
fn screen_regions_extract_structure_without_classifying_agent_state() {
    for (text, spec, expected) in [
        ("old\n\nnew\n", "bottom_lines(2)", "\nnew\n"),
        (
            "before\n› input\nafter\n",
            "after_last_prompt_marker",
            "after\n",
        ),
        (
            "before\n› input\nafter\n",
            "before_current_prompt_marker",
            "before\n",
        ),
        (
            "before\n› input\nafter\n",
            "whole_recent_without_current_prompt_marker",
            "",
        ),
        (
            "no marker\n",
            "whole_recent_without_current_prompt_marker",
            "no marker\n",
        ),
        (
            "• old\n■ latest\n› input\n",
            "current_prompt_block_marker",
            "■ latest",
        ),
        (
            "• old\n■ latest\n› input\n",
            "after_current_prompt_block_marker",
            "■ latest\n› input\n",
        ),
        ("› old\n• new\n", "current_prompt_block_marker", ""),
        (
            "above\n\n───\nbody\n───\nfooter\n",
            "above_prompt_box",
            "above\n\n",
        ),
        (
            "above\n\n───\nbody\n───\nfooter\n",
            "last_non_empty_above_prompt_box",
            "above",
        ),
        (
            "above\n───\nbody\n───\nfooter\n",
            "prompt_box_body",
            "body\n",
        ),
        (
            "above\n───\nbody\n───\nfooter\n",
            "after_last_horizontal_rule",
            "footer\n",
        ),
        (
            "marker\nold\n\nmiddle\nmarker\nnew\n",
            "bottom_non_empty_lines(2)",
            "marker\nnew\n",
        ),
        (
            "\nmarker\nold\n\nmiddle\nmarker\nnew\n",
            "top_non_empty_lines(2)",
            "\nmarker\nold\n",
        ),
    ] {
        let region = Region::parse(spec).unwrap();
        assert_eq!(region.of(screen(text)), expected, "region={spec}");
    }
}

#[test]
fn a_counted_region_needs_a_canonical_positive_bounded_count() {
    for name in ["bottom_non_empty_lines", "top_non_empty_lines"] {
        assert!(Region::parse(&format!("{name}(1)")).is_some());
        assert!(Region::parse(&format!("{name}({})", u16::MAX)).is_some());
        for count in ["0", "01", "+1", "65536", "999999999999999999999999"] {
            assert!(
                Region::parse(&format!("{name}({count})")).is_none(),
                "{count}"
            );
        }
    }
}

#[test]
fn top_non_empty_lines_requires_engine_three_when_declared() {
    let rule = r#"
[[rules]]
id = "background"
state = "working"
region = " top_non_empty_lines(1) "
contains = ["active"]
"#;
    let error = refused(&format!("min_engine_version = 2\n{rule}"));
    assert_eq!((error.line, error.problem), (2, Problem::TopLinesEngine));
    manifest(&format!("min_engine_version = 3\n{rule}"));
    manifest(rule);
}

#[test]
fn a_declared_engine_must_support_starting() {
    let rule = r#"
[[rules]]
id = "restart"
state = "starting"
contains = ["restarting"]
"#;
    let error = refused(&format!("min_engine_version = 3\n{rule}"));
    assert_eq!((error.line, error.problem), (2, Problem::StartingEngine));
    manifest(&format!("min_engine_version = 4\n{rule}"));
    manifest(rule);
}

#[test]
fn unknown_fields_regions_and_regexes_are_refused() {
    for rules in [
        "[[rules]]\nid = \"typo\"\nstate = \"working\"\ncontain = [\"Working\"]\n",
        "[[rules]]\nid = \"empty\"\nstate = \"working\"\n",
        "[[rules]]\nid = \"bad_region\"\nregion = \"after_last_promt_marker\"\ncontains = [\"x\"]\n",
        "[[rules]]\nid = \"bad_regex\"\nstate = \"working\"\nregex = [\"[\"]\n",
        "[[rules]]\nid = \"nested\"\nstate = \"working\"\nany = [{ line_regex = [\"[\"] }]\n",
        "[[rules]]\nid = \"bare\"\nnot = [{ contains = [\"x\"] }]\n",
        "[[rules]]\nid = \"empty_not\"\ncontains = [\"x\"]\nnot = [{}]\n",
        "[[rules]]\nid = \"state\"\nstate = \"completed\"\ncontains = [\"x\"]\n",
    ] {
        refused(rules);
    }
}

#[test]
fn a_refusal_names_its_line() {
    let rule = "[[rules]]\nid = \"a\"\nstate = \"idle\"\ncontains = [\"x\"]\n";
    let cases = [
        ("regex = ['(unclosed']\n", 6, None),
        (
            "region = \"middle\"\n",
            6,
            Some(Problem::Region("middle".into())),
        ),
        (
            "kind = \"question\"\n",
            6,
            Some(Problem::KindOutsideBlocked),
        ),
        ("all = [\n  { regex = ['[z-a]'] },\n]\n", 7, None),
        ("any = [\n  {},\n]\n", 7, Some(Problem::NoPositiveMatcher)),
    ];
    for (added, line, problem) in cases {
        let error = refused(&format!("{rule}{added}"));
        assert_eq!(error.line, line, "{added}: {error}");
        match problem {
            Some(problem) => assert_eq!(error.problem, problem),
            None => assert!(matches!(error.problem, Problem::Pattern(_)), "{error}"),
        }
    }
    let error = refused(&format!("{rule}{rule}"));
    assert_eq!(
        (error.line, error.problem),
        (7, Problem::Duplicate("a".into()))
    );
    let error = refused("[[rules]]\nid = \"Bad Name\"\ncontains = [\"x\"]\n");
    assert_eq!((error.line, error.problem), (3, Problem::RuleName));
    let error = Manifest::parse("id = \"Bad Name\"\n").unwrap_err();
    assert_eq!((error.line, error.problem), (1, Problem::AgentName));
    let error = Manifest::parse("id = \"a\"\nversion = \n").unwrap_err();
    assert_eq!(error.line, 2);
}

#[test]
fn a_skip_rule_must_stay_neutral() {
    for rules in [
        "[[rules]]\nid = \"a\"\nstate = \"idle\"\nskip_state_update = true\ncontains = [\"m\"]\n",
        "[[rules]]\nid = \"a\"\nstate = \"unknown\"\nskip_state_update = true\nvisible_blocker = true\ncontains = [\"m\"]\n",
    ] {
        assert_eq!(refused(rules).problem, Problem::SkipState);
    }
}

#[test]
fn a_file_past_its_limits_is_refused() {
    let rule = |n: usize| format!("[[rules]]\nid = \"r{n}\"\ncontains = [\"ready\"]\n");
    let many: String = (0..=MAX_RULES).map(rule).collect();
    assert_eq!(refused(&many).problem, Problem::TooManyRules);
    let most: String = (0..MAX_RULES).map(rule).collect();
    manifest(&most);

    let mut deep = String::from("{ contains = [\"9\"] }");
    for n in (1..=MAX_GATE_DEPTH).rev() {
        deep = format!("{{ contains = [\"{n}\"], all = [{deep}] }}");
    }
    let nested = format!("[[rules]]\nid = \"deep\"\ncontains = [\"x\"]\nall = [{deep}]\n");
    assert_eq!(refused(&nested).problem, Problem::TooDeep);

    let gates = vec!["{ contains = [\"x\"] }"; MAX_GATES].join(", ");
    let wide = format!("[[rules]]\nid = \"wide\"\nany = [{gates}]\n");
    assert_eq!(refused(&wide).problem, Problem::TooManyGates);

    let matchers = (0..=MAX_GATE_MATCHERS)
        .map(|n| format!("\"m{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let crowded = format!("[[rules]]\nid = \"many\"\ncontains = [{matchers}]\n");
    assert_eq!(refused(&crowded).problem, Problem::TooManyMatchers);
    let mut all = String::new();
    for n in 0..=MAX_MATCHERS / MAX_GATE_MATCHERS {
        let full = vec!["\"m\""; MAX_GATE_MATCHERS].join(", ");
        writeln!(all, "[[rules]]\nid = \"r{n}\"\ncontains = [{full}]").unwrap();
    }
    assert_eq!(refused(&all).problem, Problem::TooManyMatchers);
}

#[test]
fn a_long_or_empty_matcher_is_refused() {
    for key in ["contains", "regex", "line_regex"] {
        let of = |pattern: &str| format!("[[rules]]\nid = \"a\"\n{key} = ['{pattern}']\n");
        // Characters count, not bytes.
        manifest(&of(&"界".repeat(MAX_PATTERN)));
        let error = refused(&of(&"界".repeat(MAX_PATTERN + 1)));
        assert_eq!(error.problem, Problem::PatternTooLong(MAX_PATTERN + 1));
        assert_eq!(error.line, 4);
        assert_eq!(refused(&of("")).problem, Problem::EmptyPattern);
    }
}

#[test]
fn a_pattern_over_the_regex_size_limit_is_refused() {
    // Under the length limit, and compiles to far more than the size limit.
    let pattern = "\\w{1000}".repeat(31);
    assert!(pattern.len() <= MAX_PATTERN);
    let error = refused(&format!(
        "[[rules]]\nid = \"huge\"\nregex = ['{pattern}']\n"
    ));
    let Problem::Pattern(message) = &error.problem else {
        panic!("{error}");
    };
    assert!(message.contains("size limit"), "{message}");
    let deep = format!("{}a{}", "(".repeat(40), ")".repeat(40));
    let error = refused(&format!("[[rules]]\nid = \"deep\"\nregex = ['{deep}']\n"));
    assert!(matches!(error.problem, Problem::Pattern(_)), "{error}");
}

#[test]
fn patterns_past_the_set_budget_are_refused_at_the_one_that_crosses_it() {
    // Each compiles under the per-pattern limit; together they pass the
    // set's budget before the last rule.
    let rule =
        |n: usize, pattern: &str| format!("[[rules]]\nid = \"r{n}\"\nregex = ['{pattern}']\n");
    let (pattern, one) = (1..=64)
        .map(|n| format!("\\w{{{n}}}"))
        .map(|pattern| (manifest(&rule(0, &pattern)).regex_bytes(), pattern))
        .find(|(one, _)| one * MAX_RULES > SET_SIZE)
        .map(|(one, pattern)| (pattern, one))
        .unwrap();
    assert!(one < REGEX_SIZE, "{one}");
    let src: String = (0..MAX_RULES).map(|n| rule(n, &pattern)).collect();
    let error = refused(&src);
    assert_eq!(error.problem, Problem::SetTooBig);
    // Three lines a rule, after the `id` line.
    assert_eq!(error.line, 4 + 3 * (SET_SIZE / one));
}

#[test]
fn versions_are_bounded_and_compared_as_numbers() {
    let version = |v: &str| Version::parse(v).unwrap();
    assert!(version("2026.10.11.1") > version("2026.9.30.4"));
    assert!(version("2") > version("1.99999999"));
    assert_eq!(version("1"), version("1.0.0"));
    for bad in ["", "1.", "a", "-1", "1.2.3.4.5", "123456789"] {
        assert!(Version::parse(bad).is_none(), "{bad}");
    }
    let error = Manifest::parse("id = \"a\"\nversion = \"x\"\n").unwrap_err();
    assert_eq!(
        (error.line, error.problem),
        (2, Problem::Version("x".into()))
    );
    let error = Manifest::parse("id = \"a\"\nmin_engine_version = 5\n").unwrap_err();
    assert_eq!((error.line, error.problem), (2, Problem::Engine(5)));
}
