// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Mutex;

use tauminus_domain::{ChangeState, Label, LineKind, ProjectOrigin};

use super::*;
use crate::ports::BoxFuture;

type Matcher = Box<dyn Fn(&[String]) -> bool + Send + Sync>;

/// Answers each call with the first scripted reply whose matcher accepts
/// its argv, and records every request.
#[derive(Default)]
struct FakeExec {
    replies: Mutex<Vec<(Matcher, Result<ExecOutput, ExecError>)>>,
    calls: Mutex<Vec<ExecRequest>>,
}

impl FakeExec {
    fn on(
        &self,
        matcher: impl Fn(&[String]) -> bool + Send + Sync + 'static,
        reply: Result<ExecOutput, ExecError>,
    ) {
        self.replies
            .lock()
            .unwrap()
            .push((Box::new(matcher), reply));
    }

    fn calls(&self) -> Vec<ExecRequest> {
        self.calls.lock().unwrap().clone()
    }

    /// The git subcommand of each call, the word after `-C <dir>`.
    fn subcommands(&self) -> Vec<String> {
        self.calls().iter().map(|r| subcommand(&r.argv)).collect()
    }
}

impl HostExec for FakeExec {
    fn run<'a>(
        &'a self,
        _host: &'a HostRef,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        let reply = self
            .replies
            .lock()
            .unwrap()
            .iter()
            .find(|(m, _)| m(&request.argv))
            .map_or_else(
                || Err(ExecError::Spawn(format!("unscripted: {:?}", request.argv))),
                |(_, r)| r.clone(),
            );
        self.calls.lock().unwrap().push(request);
        Box::pin(async move { reply })
    }
}

fn subcommand(argv: &[String]) -> String {
    let at = argv.iter().position(|a| a == "-C").expect("git -C");
    argv[at + 2].clone()
}

fn has(words: &'static [&'static str]) -> impl Fn(&[String]) -> bool + Send + Sync {
    move |argv: &[String]| words.iter().all(|w| argv.iter().any(|a| a == w))
}

#[expect(clippy::unnecessary_wraps, reason = "a scripted reply is a Result")]
fn out(code: i32, stdout: &[u8]) -> Result<ExecOutput, ExecError> {
    Ok(ExecOutput {
        code: Some(code),
        stdout: stdout.to_vec(),
        truncated: false,
        stderr: Vec::new(),
    })
}

#[expect(clippy::unnecessary_wraps, reason = "a scripted reply is a Result")]
fn failed(code: i32, stderr: &[u8]) -> Result<ExecOutput, ExecError> {
    Ok(ExecOutput {
        code: Some(code),
        stdout: Vec::new(),
        truncated: false,
        stderr: stderr.to_vec(),
    })
}

const FOLDER: &str = "/srv/app/web";
const ROOT: &str = "/srv/app";

fn project_id() -> ProjectId {
    ProjectId::parse("p1").unwrap()
}

fn rig() -> (Arc<FakeExec>, GitChanges) {
    let exec = Arc::new(FakeExec::default());
    let project = Project {
        id: project_id(),
        host: HostRef::Local,
        path: HostPath::parse(OsFamily::Posix, FOLDER).unwrap(),
        name: Label::parse("web").unwrap(),
        origin: ProjectOrigin::Manual,
        order: 0,
    };
    let find: FindProject = Arc::new(move |id| {
        if *id == project.id {
            Ok(project.clone())
        } else {
            Err(tauminus_domain::ProjectError::NoSuch(id.clone()).into())
        }
    });
    let changes = GitChanges::new(Arc::clone(&exec) as Arc<dyn HostExec>, find);
    (exec, changes)
}

/// A rig whose folder is in the repository at [`ROOT`], with a first commit.
fn repo_rig() -> (Arc<FakeExec>, GitChanges) {
    let (exec, changes) = rig();
    exec.on(
        has(&["--show-toplevel"]),
        out(0, format!("{ROOT}\n").as_bytes()),
    );
    exec.on(has(&["--verify"]), out(0, b"0123abcd\n"));
    (exec, changes)
}

const STATUS: &[u8] = b"# branch.oid (initial)\0# branch.head main\0\
1 M. N... 100644 100644 100644 aaaa bbbb src/a b.rs\0\
? new\nline.txt\0";

#[tokio::test]
async fn status_runs_in_the_root_and_parses_entries() {
    let (exec, changes) = repo_rig();
    exec.on(has(&["status"]), out(0, STATUS));
    let status = changes.status(&project_id()).await.unwrap();
    assert_eq!(status.branch.head.as_deref(), Some("main"));
    let entries: Vec<_> = status
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.state, e.staged))
        .collect();
    assert_eq!(
        entries,
        [
            ("src/a b.rs", ChangeState::Modified, true),
            ("new\nline.txt", ChangeState::Untracked, false),
        ]
    );
    let calls = exec.calls();
    // The repository is found from the folder, then status runs in its root.
    assert!(calls[0].argv.contains(&FOLDER.to_owned()));
    let status_call = calls.last().unwrap();
    let at = status_call.argv.iter().position(|a| a == "-C").unwrap();
    assert_eq!(status_call.argv[at + 1], ROOT);
    assert!(
        status_call
            .argv
            .contains(&"--untracked-files=all".to_owned())
    );
}

#[tokio::test]
async fn status_and_diff_run_only_read_commands_without_optional_locks() {
    let (exec, changes) = repo_rig();
    exec.on(has(&["status"]), out(0, STATUS));
    exec.on(has(&["diff"]), out(0, b""));
    changes.status(&project_id()).await.unwrap();
    changes
        .diff(&project_id(), "src/a b.rs", false)
        .await
        .unwrap();
    for call in exec.calls() {
        let sub = subcommand(&call.argv);
        assert!(
            ["rev-parse", "status", "diff"].contains(&sub.as_str()),
            "{sub} is not a read"
        );
        assert!(call.argv.contains(&"--no-optional-locks".to_owned()));
        assert!(call.argv.contains(&"core.hooksPath=/dev/null".to_owned()));
        assert!(call.argv.contains(&"core.fsmonitor=false".to_owned()));
        assert!(
            call.env
                .contains(&("GIT_OPTIONAL_LOCKS".to_owned(), "0".to_owned()))
        );
        assert!(call.env_remove.contains(&"GIT_DIR".to_owned()));
        assert_eq!(call.stderr, STDERR_CAP);
    }
    let diff = exec.calls().into_iter().last().unwrap();
    for word in ["--no-ext-diff", "--no-textconv", "HEAD"] {
        assert!(diff.argv.contains(&word.to_owned()), "{word}");
    }
}

#[tokio::test]
async fn a_folder_without_git_is_not_a_repository() {
    let (exec, changes) = rig();
    exec.on(
        has(&["--show-toplevel"]),
        failed(
            128,
            b"fatal: not a git repository (or any of the parent directories): .git\n",
        ),
    );
    assert!(matches!(
        changes.status(&project_id()).await,
        Err(GitError::NotARepository)
    ));
    assert_eq!(exec.subcommands(), ["rev-parse"]);
}

#[tokio::test]
async fn a_root_that_does_not_hold_the_folder_is_refused() {
    let (exec, changes) = rig();
    exec.on(has(&["--show-toplevel"]), out(0, b"/elsewhere\n"));
    assert!(matches!(
        changes.status(&project_id()).await,
        Err(GitError::RootElsewhere(root)) if root == "/elsewhere"
    ));
}

#[tokio::test]
async fn git_missing_and_unreachable_hosts_are_told_apart() {
    let (exec, changes) = rig();
    exec.on(
        has(&["--show-toplevel"]),
        Err(ExecError::Spawn("git: not found".into())),
    );
    assert!(matches!(
        changes.status(&project_id()).await,
        Err(GitError::GitMissing(_))
    ));
    let (exec, changes) = rig();
    exec.on(
        has(&["--show-toplevel"]),
        Err(ExecError::Unreachable("down".into())),
    );
    assert!(matches!(
        changes.status(&project_id()).await,
        Err(GitError::Unreachable(_))
    ));
    let (exec, changes) = rig();
    exec.on(has(&["--show-toplevel"]), Err(ExecError::TimedOut));
    assert!(matches!(
        changes.status(&project_id()).await,
        Err(GitError::TimedOut)
    ));
}

#[tokio::test]
async fn a_failed_command_returns_its_stderr_capped_at_4_kib() {
    let (exec, changes) = repo_rig();
    let mut long = b"fatal: index.lock exists\n".to_vec();
    long.resize(STDERR_CAP * 2, b'x');
    exec.on(has(&["add"]), failed(128, &long));
    let Err(GitError::Failed { code, stderr }) =
        changes.stage(&project_id(), &["a.rs".to_owned()]).await
    else {
        panic!("expected a failure");
    };
    assert_eq!(code, Some(128));
    assert_eq!(stderr.len(), STDERR_CAP);
    assert!(stderr.starts_with("fatal: index.lock exists"));
}

#[tokio::test]
async fn a_status_cut_at_its_cap_is_too_large() {
    let (exec, changes) = repo_rig();
    exec.on(
        has(&["status"]),
        Ok(ExecOutput {
            code: Some(0),
            stdout: b"? a\0".to_vec(),
            truncated: true,
            stderr: Vec::new(),
        }),
    );
    assert!(matches!(
        changes.status(&project_id()).await,
        Err(GitError::Status(GitStatusError::TooLarge))
    ));
    let status = exec.calls().into_iter().last().unwrap();
    assert_eq!(status.max_output, MAX_STATUS_BYTES);
}

#[tokio::test]
async fn diff_returns_hunks_with_line_numbers() {
    let (exec, changes) = repo_rig();
    exec.on(
        has(&["diff"]),
        out(
            0,
            b"diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -4 +4 @@\n-old\n+new\n",
        ),
    );
    let FileDiff::Text {
        hunks,
        added,
        removed,
    } = changes.diff(&project_id(), "a", false).await.unwrap()
    else {
        panic!("expected a text diff");
    };
    assert_eq!((added, removed), (1, 1));
    assert_eq!(hunks[0].lines[0].kind, LineKind::Removed);
    assert_eq!(hunks[0].lines[0].old, Some(4));
    assert_eq!(hunks[0].lines[1].new, Some(4));
}

#[tokio::test]
async fn a_diff_above_2_mib_returns_too_large_with_its_stats() {
    let (exec, changes) = repo_rig();
    exec.on(has(&["--numstat"]), out(0, b"120000\t3\tbig.json\0"));
    exec.on(
        has(&["diff"]),
        Ok(ExecOutput {
            code: Some(0),
            stdout: vec![b'+'; MAX_DIFF_BYTES + 1],
            truncated: true,
            stderr: Vec::new(),
        }),
    );
    assert_eq!(
        changes
            .diff(&project_id(), "big.json", false)
            .await
            .unwrap(),
        FileDiff::TooLarge {
            added: Some(120_000),
            removed: Some(3)
        }
    );
    let diff = exec
        .calls()
        .into_iter()
        .find(|c| subcommand(&c.argv) == "diff")
        .unwrap();
    assert_eq!(diff.max_output, MAX_DIFF_BYTES + 1);
}

#[tokio::test]
async fn a_binary_file_returns_a_marker_not_bytes() {
    let (exec, changes) = repo_rig();
    exec.on(
        has(&["diff"]),
        out(
            0,
            b"diff --git a/logo.png b/logo.png\nBinary files a/logo.png and b/logo.png differ\n",
        ),
    );
    assert_eq!(
        changes
            .diff(&project_id(), "logo.png", false)
            .await
            .unwrap(),
        FileDiff::Binary
    );
}

#[tokio::test]
async fn an_untracked_file_or_one_before_the_first_commit_shows_as_new() {
    let (exec, changes) = repo_rig();
    exec.on(has(&["--no-index"]), out(1, b"@@ -0,0 +1 @@\n+hi\n"));
    let diff = changes.diff(&project_id(), "new.txt", true).await.unwrap();
    assert!(matches!(diff, FileDiff::Text { added: 1, .. }));
    let last = exec.calls().into_iter().last().unwrap();
    let dash = last.argv.iter().position(|a| a == "--").unwrap();
    assert_eq!(last.argv[dash + 1..], ["/dev/null", "new.txt"]);

    let (exec, changes) = rig();
    exec.on(
        has(&["--show-toplevel"]),
        out(0, format!("{ROOT}\n").as_bytes()),
    );
    exec.on(has(&["--verify"]), failed(1, b""));
    exec.on(has(&["--no-index"]), out(1, b"@@ -0,0 +1 @@\n+hi\n"));
    changes
        .diff(&project_id(), "staged.txt", false)
        .await
        .unwrap();
    assert!(
        exec.calls()
            .last()
            .unwrap()
            .argv
            .contains(&"--no-index".to_owned())
    );
}

#[tokio::test]
async fn paths_go_after_a_double_dash_as_literal_arguments() {
    let (exec, changes) = repo_rig();
    exec.on(has(&["add"]), out(0, b""));
    exec.on(has(&["reset"]), out(0, b""));
    exec.on(has(&["--name-status"]), out(0, b""));
    let paths = vec![
        "-rf".to_owned(),
        ":(glob)*".to_owned(),
        "$(touch pwned) a;b.txt".to_owned(),
    ];
    changes.stage(&project_id(), &paths).await.unwrap();
    changes.unstage(&project_id(), &paths).await.unwrap();
    for call in exec
        .calls()
        .iter()
        .filter(|c| !["rev-parse", "diff"].contains(&subcommand(&c.argv).as_str()))
    {
        assert!(call.argv.contains(&"--literal-pathspecs".to_owned()));
        let dash = call.argv.iter().position(|a| a == "--").unwrap();
        assert_eq!(call.argv[dash + 1..], paths[..]);
        // Write commands take locks as git normally does.
        assert!(!call.argv.contains(&"--no-optional-locks".to_owned()));
    }
    assert_eq!(
        exec.subcommands(),
        [
            "rev-parse",
            "add",
            "rev-parse",
            "rev-parse",
            "diff",
            "reset"
        ]
    );
}

#[tokio::test]
async fn paths_outside_the_repository_are_refused_before_git_runs() {
    let (exec, changes) = repo_rig();
    for bad in [
        "",
        "/etc/passwd",
        "../up",
        "a/../../b",
        "C:/x",
        "\\\\server\\x",
        "nul\0byte",
    ] {
        assert!(
            matches!(
                changes.stage(&project_id(), &[bad.to_owned()]).await,
                Err(GitError::BadPath(_))
            ),
            "{bad:?}"
        );
    }
    assert!(matches!(
        changes.stage(&project_id(), &[]).await,
        Err(GitError::NoPaths)
    ));
    assert!(matches!(
        changes.diff(&project_id(), "../x", false).await,
        Err(GitError::BadPath(_))
    ));
    assert_eq!(exec.calls(), Vec::<ExecRequest>::new());
}

#[tokio::test]
async fn commit_without_a_message_or_staged_files_is_refused_with_the_reason() {
    let (exec, changes) = repo_rig();
    // The index matches HEAD: nothing staged.
    exec.on(has(&["--cached", "--quiet"]), out(0, b""));
    assert!(matches!(
        changes.commit(&project_id(), "  \n\t").await,
        Err(GitError::EmptyMessage)
    ));
    assert!(matches!(
        changes
            .commit(&project_id(), &"x".repeat(MAX_MESSAGE + 1))
            .await,
        Err(GitError::MessageTooLong)
    ));
    assert!(matches!(
        changes.commit(&project_id(), "fix\0x").await,
        Err(GitError::BadMessage)
    ));
    assert!(matches!(
        changes.commit(&project_id(), "fix: the thing").await,
        Err(GitError::NothingStaged)
    ));
    assert!(!exec.subcommands().contains(&"commit".to_owned()));
    // The staged check reads the index only, never the whole status.
    assert!(!exec.subcommands().contains(&"status".to_owned()));
}

#[tokio::test]
async fn unstaging_a_rename_resets_its_old_path_too() {
    let (exec, changes) = repo_rig();
    exec.on(
        has(&["--name-status"]),
        out(0, b"R100\0old name.txt\0new name.txt\0R090\0a\0b\0"),
    );
    exec.on(has(&["reset"]), out(0, b""));
    changes
        .unstage(&project_id(), &["new name.txt".to_owned()])
        .await
        .unwrap();
    let reset = exec.calls().into_iter().last().unwrap();
    let dash = reset.argv.iter().position(|a| a == "--").unwrap();
    assert_eq!(reset.argv[dash + 1..], ["new name.txt", "old name.txt"]);
}

#[tokio::test]
async fn an_unreadable_untracked_file_is_a_failure_not_an_empty_diff() {
    let (exec, changes) = repo_rig();
    exec.on(
        has(&["--no-index"]),
        failed(1, b"error: Could not access 'gone.txt'"),
    );
    let Err(GitError::Failed { stderr, .. }) = changes.diff(&project_id(), "gone.txt", true).await
    else {
        panic!("expected a failure");
    };
    assert!(stderr.contains("Could not access"));
}

#[tokio::test]
async fn a_missing_project_folder_is_a_folder_problem() {
    let (exec, changes) = rig();
    exec.on(
        has(&["--show-toplevel"]),
        failed(
            128,
            b"fatal: cannot change to '/srv/app/web': No such file or directory",
        ),
    );
    assert!(matches!(
        changes.status(&project_id()).await,
        Err(GitError::Project(ProjectsError::Folder(
            FolderProblem::Missing
        )))
    ));
}

#[tokio::test]
async fn commit_with_staged_files_runs_the_users_hooks() {
    let (exec, changes) = repo_rig();
    exec.on(has(&["--cached", "--quiet"]), out(1, b""));
    exec.on(has(&["commit"]), out(0, b""));
    changes
        .commit(&project_id(), "feat: add a b; $(not run)")
        .await
        .unwrap();
    let commit = exec.calls().into_iter().last().unwrap();
    let at = commit.argv.iter().position(|a| a == "-m").unwrap();
    assert_eq!(commit.argv[at + 1], "feat: add a b; $(not run)");
    assert!(!commit.argv.iter().any(|a| a.starts_with("core.hooksPath")));
    assert!(commit.argv.contains(&"core.fsmonitor=false".to_owned()));
}

#[test]
fn refresh_waits_for_quiet_time_and_fires_once_per_project() {
    let start = Instant::now();
    let a = ProjectId::parse("a").unwrap();
    let b = ProjectId::parse("b").unwrap();
    let mut debounce = RefreshDebounce::default();
    assert_eq!(debounce.next(), None);
    debounce.notify(a.clone(), start);
    debounce.notify(b.clone(), start + Duration::from_millis(100));
    // A second change of `a` restarts its quiet time.
    debounce.notify(a.clone(), start + Duration::from_millis(300));
    assert_eq!(debounce.next(), Some(start + Duration::from_millis(600)));
    assert_eq!(debounce.take_due(start + Duration::from_millis(599)), []);
    assert_eq!(debounce.take_due(start + Duration::from_millis(600)), [b]);
    assert_eq!(debounce.take_due(start + Duration::from_millis(799)), []);
    assert_eq!(debounce.take_due(start + Duration::from_millis(800)), [a]);
    assert_eq!(debounce.next(), None);
}
