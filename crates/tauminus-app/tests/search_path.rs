// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Reading the user's `PATH` takes nothing from the time of the check before an
//! elevated launch (ADR 0054). In a process of its own: the `PATH` is read once
//! for the whole process.

use std::sync::Arc;
use std::time::Duration;

use tauminus_app::ports::{BoxFuture, ExecError, ExecOutput, ExecRequest, HostExec};
use tauminus_app::preflight::{HostBindings, InventoryStore, Preflight};
use tauminus_app::search_path;
use tauminus_app::state::StateError;
use tauminus_domain::HostRef;
use tauminus_domain::agent_launch::AgentCli;
use tauminus_domain::preflight::{CheckStatus, HostInventory};

/// This computer, where a command waits for the `PATH` and then takes a while.
struct Slow;

impl HostExec for Slow {
    fn run<'a>(
        &'a self,
        _: &'a HostRef,
        _: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutput, ExecError>> {
        Box::pin(async {
            search_path::settled().await;
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(ExecOutput {
                code: Some(0),
                post_pin_error: None,
                stdout: b"found\tcodex\t/bin/codex\tcodex-cli 0.175.0\tyes\tno\n".to_vec(),
                stderr: Vec::new(),
                truncated: false,
                stopped_at_cap: false,
            })
        })
    }
}

impl InventoryStore for Slow {
    fn get<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async { Ok(HostInventory::default()) })
    }

    fn put<'a>(
        &'a self,
        _: &'a HostRef,
        _: &'a HostInventory,
        _: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async { Ok(()) })
    }
}

impl HostBindings for Slow {
    fn current<'a>(&'a self, _: &'a HostRef) -> BoxFuture<'a, Result<Option<String>, String>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test(start_paused = true)]
async fn an_agent_is_checked_in_its_own_time_after_the_path_is_known() {
    let reading = search_path::begin(Duration::from_secs(13));
    let preflight = Preflight::new(Arc::new(Slow), Arc::new(Slow), Arc::new(Slow));
    let (checked, ()) = tokio::join!(preflight.local_agent_probe(AgentCli::Codex), async {
        tokio::time::sleep(Duration::from_secs(12)).await;
        reading.found("/from/files:/bin".into());
    });
    let checked = checked.unwrap();
    let codex = checked.probe("codex").unwrap();
    assert_eq!(codex.status, CheckStatus::Found, "{codex:?}");
}
