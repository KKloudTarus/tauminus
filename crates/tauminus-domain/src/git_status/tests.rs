// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;

const OID: &str = "0123456789abcdef0123456789abcdef01234567";

/// Joins records as `git status -z` writes them: each one NUL-terminated.
fn z(records: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for record in records {
        out.extend_from_slice(record);
        out.push(0);
    }
    out
}

fn ordinary(xy: &str, path: &str) -> Vec<u8> {
    format!("1 {xy} N... 100644 100644 100644 {OID} {OID} {path}").into_bytes()
}

fn entry(path: &str, state: ChangeState, staged: bool) -> GitEntry {
    GitEntry {
        path: path.to_owned(),
        state,
        staged,
        source: None,
    }
}

#[test]
fn branch_header_reads_head_upstream_and_counts() {
    let out = z(&[
        format!("# branch.oid {OID}").as_bytes(),
        b"# branch.head main",
        b"# branch.upstream origin/main",
        b"# branch.ab +2 -3",
    ]);
    let status = parse_status(&out).unwrap();
    assert_eq!(
        status.branch,
        GitBranch {
            head: Some("main".to_owned()),
            oid: Some(OID.to_owned()),
            upstream: Some("origin/main".to_owned()),
            ahead: 2,
            behind: 3,
        }
    );
    assert_eq!(status.entries, []);
}

#[test]
fn detached_head_and_first_commit_have_no_name_or_oid() {
    let out = z(&[b"# branch.oid (initial)", b"# branch.head (detached)"]);
    let branch = parse_status(&out).unwrap().branch;
    assert_eq!(branch.head, None);
    assert_eq!(branch.oid, None);
}

#[test]
fn unknown_branch_keys_are_skipped() {
    let out = z(&[b"# branch.head main", b"# stash 3", b"# branch.future x"]);
    assert_eq!(
        parse_status(&out).unwrap().branch.head.as_deref(),
        Some("main")
    );
}

#[test]
fn a_path_changed_on_both_sides_has_two_entries() {
    let out = z(&[&ordinary("MM", "src/lib.rs"), &ordinary(".D", "old.txt")]);
    let status = parse_status(&out).unwrap();
    assert_eq!(
        status.entries,
        [
            entry("src/lib.rs", ChangeState::Modified, true),
            entry("src/lib.rs", ChangeState::Modified, false),
            entry("old.txt", ChangeState::Deleted, false),
        ]
    );
    assert!(status.has_staged());
}

#[test]
fn added_and_type_changed_paths_are_read() {
    let out = z(&[&ordinary("A.", "new.rs"), &ordinary(".T", "link")]);
    assert_eq!(
        parse_status(&out).unwrap().entries,
        [
            entry("new.rs", ChangeState::Added, true),
            entry("link", ChangeState::Modified, false),
        ]
    );
}

#[test]
fn rename_keeps_its_source_on_the_staged_side_only() {
    let record =
        format!("2 RM N... 100644 100644 100644 {OID} {OID} R87 docs/new name.md").into_bytes();
    let out = z(&[&record, b"docs/old name.md"]);
    assert_eq!(
        parse_status(&out).unwrap().entries,
        [
            GitEntry {
                path: "docs/new name.md".to_owned(),
                state: ChangeState::Renamed,
                staged: true,
                source: Some("docs/old name.md".to_owned()),
            },
            entry("docs/new name.md", ChangeState::Modified, false),
        ]
    );
}

#[test]
fn rename_without_its_source_record_is_malformed() {
    let record = format!("2 R. N... 100644 100644 100644 {OID} {OID} R100 b").into_bytes();
    assert_eq!(
        parse_status(&z(&[&record])),
        Err(GitStatusError::Malformed("rename without its source"))
    );
}

#[test]
fn unmerged_path_is_one_conflicted_entry() {
    let record =
        format!("u UU N... 100644 100644 100644 100644 {OID} {OID} {OID} src/main.rs").into_bytes();
    let status = parse_status(&z(&[&record])).unwrap();
    assert_eq!(
        status.entries,
        [entry("src/main.rs", ChangeState::Conflicted, false)]
    );
    assert!(!status.has_staged());
}

#[test]
fn untracked_paths_keep_spaces_newlines_and_quotes() {
    let out = z(&[
        b"? notes/to do.txt",
        b"? line\nbreak.txt",
        b"? \"quoted\" name",
    ]);
    assert_eq!(
        parse_status(&out).unwrap().entries,
        [
            entry("notes/to do.txt", ChangeState::Untracked, false),
            entry("line\nbreak.txt", ChangeState::Untracked, false),
            entry("\"quoted\" name", ChangeState::Untracked, false),
        ]
    );
}

#[test]
fn ordinary_path_with_spaces_and_newline_is_kept_whole() {
    let out = z(&[&ordinary(".M", "a b\nc d.txt")]);
    assert_eq!(
        parse_status(&out).unwrap().entries,
        [entry("a b\nc d.txt", ChangeState::Modified, false)]
    );
}

#[test]
fn ignored_records_are_skipped() {
    let out = z(&[b"! target/", b"? kept"]);
    assert_eq!(
        parse_status(&out).unwrap().entries,
        [entry("kept", ChangeState::Untracked, false)]
    );
}

#[test]
fn a_path_that_is_not_utf8_is_counted_not_kept() {
    let out = z(&[b"? caf\xe9.txt", b"? ok.txt"]);
    let status = parse_status(&out).unwrap();
    assert_eq!(status.skipped, 1);
    assert_eq!(
        status.entries,
        [entry("ok.txt", ChangeState::Untracked, false)]
    );
}

#[test]
fn entries_past_the_cap_are_dropped_and_reported() {
    let records: Vec<Vec<u8>> = (0..=MAX_STATUS_ENTRIES)
        .map(|i| format!("? f{i}").into_bytes())
        .collect();
    let refs: Vec<&[u8]> = records.iter().map(Vec::as_slice).collect();
    let status = parse_status(&z(&refs)).unwrap();
    assert_eq!(status.entries.len(), MAX_STATUS_ENTRIES);
    assert!(status.truncated);
}

#[test]
fn output_over_the_byte_cap_is_refused() {
    let out = vec![b'?'; MAX_STATUS_BYTES + 1];
    assert_eq!(parse_status(&out), Err(GitStatusError::TooLarge));
}

#[test]
fn unknown_or_short_records_are_malformed() {
    assert_eq!(
        parse_status(&z(&[b"x what"])),
        Err(GitStatusError::Malformed("unknown record"))
    );
    assert_eq!(
        parse_status(&z(&[b"1 M. N..."])),
        Err(GitStatusError::Malformed("ordinary change"))
    );
    assert_eq!(
        parse_status(&z(&[b"# branch.ab 2 3"])),
        Err(GitStatusError::Malformed("branch.ab"))
    );
}

const DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,3 +1,4 @@ fn main() {
 one
-two
+deux
+trois
 three
@@ -10 +11,0 @@
-gone
\\ No newline at end of file
";

#[test]
fn diff_lines_carry_old_and_new_numbers() {
    let FileDiff::Text {
        hunks,
        added,
        removed,
    } = parse_diff(DIFF.as_bytes()).unwrap()
    else {
        panic!("expected a text diff");
    };
    assert_eq!((added, removed), (2, 2));
    assert_eq!(hunks.len(), 2);
    let first = &hunks[0];
    assert_eq!(
        (
            first.old_start,
            first.old_count,
            first.new_start,
            first.new_count
        ),
        (1, 3, 1, 4)
    );
    assert_eq!(first.section, "fn main() {");
    let numbers: Vec<_> = first
        .lines
        .iter()
        .map(|l| (l.kind, l.old, l.new, l.text.as_str()))
        .collect();
    assert_eq!(
        numbers,
        [
            (LineKind::Context, Some(1), Some(1), "one"),
            (LineKind::Removed, Some(2), None, "two"),
            (LineKind::Added, None, Some(2), "deux"),
            (LineKind::Added, None, Some(3), "trois"),
            (LineKind::Context, Some(3), Some(4), "three"),
        ]
    );
    let second = &hunks[1];
    assert_eq!((second.old_count, second.new_count), (1, 0));
    assert_eq!(second.lines[0].old, Some(10));
    assert!(second.lines[0].no_newline);
}

#[test]
fn binary_file_is_a_marker_without_bytes() {
    let out = b"diff --git a/logo.png b/logo.png\nindex 1..2 100644\nBinary files a/logo.png and b/logo.png differ\n";
    assert_eq!(parse_diff(out), Ok(FileDiff::Binary));
    let patch = b"diff --git a/x b/x\nGIT binary patch\nliteral 3\nabc\n";
    assert_eq!(parse_diff(patch), Ok(FileDiff::Binary));
}

#[test]
fn diff_over_the_cap_is_too_large() {
    let out = vec![b' '; MAX_DIFF_BYTES + 1];
    assert_eq!(
        parse_diff(&out),
        Ok(FileDiff::TooLarge {
            added: None,
            removed: None
        })
    );
}

#[test]
fn empty_diff_has_no_hunks() {
    assert_eq!(
        parse_diff(b""),
        Ok(FileDiff::Text {
            hunks: Vec::new(),
            added: 0,
            removed: 0
        })
    );
}

#[test]
fn crlf_and_invalid_utf8_lines_are_shown() {
    let out = b"@@ -1 +1 @@\r\n-caf\xe9\r\n+cafe\r\n";
    let FileDiff::Text { hunks, .. } = parse_diff(out).unwrap() else {
        panic!("expected a text diff");
    };
    assert_eq!(hunks[0].lines[0].text, "caf\u{fffd}");
    assert_eq!(hunks[0].lines[1].text, "cafe");
}

#[test]
fn malformed_hunk_header_or_stray_line_is_an_error() {
    assert_eq!(parse_diff(b"@@ -x +1 @@\n"), Err(DiffError::BadHunk));
    assert_eq!(parse_diff(b"@@ -1 +1 @@\n?what\n"), Err(DiffError::Stray));
}

#[test]
fn numstat_reads_counts_and_binary_dashes() {
    assert_eq!(
        parse_numstat(b"12\t3\tsrc/lib.rs\0"),
        Some((Some(12), Some(3)))
    );
    assert_eq!(parse_numstat(b"-\t-\tlogo.png\0"), Some((None, None)));
    assert_eq!(
        parse_numstat(b"4\t0\t\0old\0new\0"),
        Some((Some(4), Some(0)))
    );
    assert_eq!(parse_numstat(b""), None);
}
