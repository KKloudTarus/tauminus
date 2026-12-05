// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Alpine and any multicall layout (`BusyBox`, toybox, uutils coreutils) are manual only (ADR 0043,
//! amended): the layouts multiply the trust surface of the privileged recovery, so the plan runs
//! nothing, names the reason and shows the manual command.

use super::*;

const ALPINE: &str = "uid\t0\t\nuser\troot\t\nos\tLinux\t\nmanager\tapk\t/sbin/apk\ntool\tenv\t/usr/bin/env\ntool\tsh\t/usr/bin/dash\ntool\tps\t/usr/bin/ps\ntool\tawk\t/usr/bin/mawk\ntool\tid\t/usr/bin/id\ntool\tmkfifo\t/usr/bin/mkfifo\ntool\trm\t/usr/bin/rm\nsudo\tnone\t\n";

/// The read of a host whose basic tools are applets of one binary: nothing but the account and
/// the fact that the layout is multicall.
const MULTICALL: &str = "multicall\tbusybox\t\nbootstrap\tbad\t\nuid\t65534\t\nuser\tunknown\t\nos\tOther\t\nsudo\tnone\t\n";

#[tokio::test]
async fn a_host_whose_only_manager_is_apk_gets_the_manual_command_and_nothing_runs() {
    for (name, facts) in [
        ("root", ALPINE.to_owned()),
        (
            "a user with a passwordless sudo",
            ALPINE.replace("uid\t0", "uid\t1000").replace(
                "sudo\tnone",
                "tool\tsudo\t/usr/bin/sudo\ntool\ttrue\t/usr/bin/true\nsudo\tyes",
            ),
        ),
    ] {
        let r = rig(&facts).checked().await;
        let before = locked(&r.host.seen).len();
        let refused = r.plan().await.unwrap_err();
        assert_eq!(refused.refusal, Refusal::AlpineManual, "{name}");
        assert_eq!(
            refused.manual.as_deref(),
            Some("sudo apk add tmux"),
            "{name}"
        );
        assert!(refused.refusal.message().contains("Alpine"), "{name}");
        // Planning sent the read of the host and no command of the manager.
        let after: Vec<Seen> = locked(&r.host.seen)[before..].to_vec();
        assert_eq!(after, vec![Seen::Facts], "{name}");
        assert_eq!(r.host.steps_run().len(), 0, "{name}");
        assert_eq!(r.installs.status(&r.web).phase, PhaseName::Idle, "{name}");
    }
}

#[tokio::test]
async fn a_multicall_host_gets_the_manual_way_and_nothing_runs() {
    let r = rig(MULTICALL).checked().await;
    let before = locked(&r.host.seen).len();
    let refused = r.plan().await.unwrap_err();
    assert_eq!(refused.refusal, Refusal::AlpineManual);
    assert!(refused.manual.is_some());
    let after: Vec<Seen> = locked(&r.host.seen)[before..].to_vec();
    assert_eq!(after, vec![Seen::Facts]);
    assert_eq!(r.host.steps_run().len(), 0);
}
