// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Every ordering, up to depth 5, of the starts, stops and ends of the tasks of
//! one host, through the real `Hub`: a smaller link incarnation changes
//! nothing, a larger one replaces, and what a replaced task made is dropped.

use super::support::{AGENT, key};
use crate::guard_broker::hub::{Hub, Reservation};
use tauminus_domain::HostId;

// -- the slots of the hosts --

#[derive(Debug, Clone, Copy)]
enum Op {
    Start(u64),
    StopAny,
    StopSome(u64),
    EndOldestTask,
    EndNewestTask,
    DeliverNewest,
    DeliverOldest,
}

const OPS: [Op; 9] = [
    Op::Start(1),
    Op::Start(2),
    Op::Start(3),
    Op::StopAny,
    Op::StopSome(1),
    Op::StopSome(2),
    Op::EndOldestTask,
    Op::EndNewestTask,
    Op::DeliverNewest,
];

fn approval(run: u64, id: u64) -> crate::guard_broker::core::Approval {
    crate::guard_broker::core::Approval {
        id: crate::guard_broker::core::ApprovalId { run, id },
        revision: 1,
        agent: key(AGENT),
        session: None,
        cwd: "/".to_owned(),
        command: "rm -rf x".to_owned(),
        findings: Vec::new(),
    }
}

struct World {
    hub: Hub,
    host: HostId,
    /// (task, incarnation, run) of every reservation made, oldest first.
    tasks: Vec<(u64, u64, u64)>,
    /// The incarnation the slot should have, `None` for no slot.
    slot: Option<(u64, u64)>,
    next_task: u64,
}

impl World {
    fn apply(&mut self, op: Op) {
        match op {
            Op::Start(incarnation) => {
                self.next_task += 1;
                let task = self.next_task;
                let existing = self.slot;
                match self.hub.reserve(&self.host, incarnation, task) {
                    Reservation::Made(_) => {
                        assert!(
                            existing.is_none_or(|(have, _)| have <= incarnation),
                            "a smaller incarnation replaced a larger one"
                        );
                        // `run` is the task's own number here.
                        self.hub.set_state(
                            &self.host,
                            task,
                            task,
                            crate::guard_broker::BrokerState::Starting,
                        );
                        self.slot = Some((incarnation, task));
                        self.tasks.push((task, incarnation, task));
                    }
                    Reservation::Stale => {
                        assert!(existing.unwrap().0 > incarnation);
                    }
                    Reservation::Running => {
                        assert_eq!(existing.unwrap().0, incarnation);
                    }
                    Reservation::TooMany => unreachable!(),
                }
            }
            Op::StopAny => {
                let removed = self.hub.remove(&self.host, None).is_some();
                assert_eq!(removed, self.slot.is_some());
                self.slot = None;
            }
            Op::StopSome(incarnation) => {
                let removed = self.hub.remove(&self.host, Some(incarnation)).is_some();
                let expected = self.slot.is_some_and(|(have, _)| have <= incarnation);
                assert_eq!(
                    removed, expected,
                    "a stop from an older link removed a newer one"
                );
                if removed {
                    self.slot = None;
                }
            }
            Op::EndOldestTask | Op::EndNewestTask => {
                let Some((task, _, _)) = (if matches!(op, Op::EndOldestTask) {
                    self.tasks.first()
                } else {
                    self.tasks.last()
                })
                .copied() else {
                    return;
                };
                self.hub.end_task(&self.host, task);
                if self.slot.is_some_and(|(_, current)| current == task) {
                    self.slot = None;
                }
            }
            Op::DeliverNewest | Op::DeliverOldest => {
                let Some((task, _, run)) = (if matches!(op, Op::DeliverOldest) {
                    self.tasks.first()
                } else {
                    self.tasks.last()
                })
                .copied() else {
                    return;
                };
                let before = self.hub.pending_count();
                self.hub
                    .deliver(&self.host, task, approval(run, before as u64 + 1));
                let current = self.slot.is_some_and(|(_, t)| t == task);
                assert_eq!(
                    self.hub.pending_count(),
                    before + usize::from(current),
                    "an approval of a replaced task was applied"
                );
            }
        }
        assert_eq!(
            self.hub.incarnation_of(&self.host),
            self.slot.map(|(i, _)| i)
        );
        if self.slot.is_none() {
            assert_eq!(self.hub.slot_count(), 0);
            assert_eq!(self.hub.pending_count(), 0, "approvals outlived their slot");
        }
    }
}

fn walk_hub(ops: &[Op], depth: usize, path: &mut Vec<Op>, count: &mut u64) {
    // Re-run the path from an empty world: the hub is not cloneable.
    let mut world = World {
        hub: Hub::default(),
        host: HostId::parse("web").unwrap(),
        tasks: Vec::new(),
        slot: None,
        next_task: 0,
    };
    for op in path.iter() {
        world.apply(*op);
    }
    *count += 1;
    if depth == 0 {
        return;
    }
    for op in ops {
        path.push(*op);
        walk_hub(ops, depth - 1, path, count);
        path.pop();
    }
}

#[test]
fn every_ordering_of_the_slots_up_to_depth_5_keeps_the_newest_incarnation() {
    let mut count = 0;
    let mut ops = OPS.to_vec();
    ops.push(Op::DeliverOldest);
    walk_hub(&ops, 5, &mut Vec::new(), &mut count);
    // 10^0 + ... + 10^5.
    assert_eq!(count, 111_111);
}
