// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The discovered sessions of each saved host as tree rows (spec 6.3, 6.4,
// ADR 0044). The backend places every session: a project that takes it, or
// the reason it waits. This module only sorts what the last scan left into
// the rows the tree draws:
//
//   - a session a project takes is a proposed row under that project;
//   - every other session is a row in the host's Unassigned group, with its
//     reason. The group lists sessions that wait. It is not a project.
//
// What is shown is bounded: a host's rows are cut at MAX_SESSION_ROWS and the
// rest are counted, so a host that lists thousands of sessions costs the tree
// no more than 256 rows. Names and reasons come from the host or carry its
// path text, so control and bidi characters are shown as `<U+XXXX>` and long
// text is cut (`visibleText`).
//
// A session that is open as a tab is the tab's, not a row's: it is left out
// here, and the tab stays where it is. Nothing here is stored.
//
// Cost: O(S + P) per host for S sessions and P projects of the host.

import { visibleText } from "@/features/terminal/visible-text.ts";
import type { ProjectView, SessionInventoryView } from "@/ipc/index.ts";

import { type InventorySnapshot, sessionKey } from "./inventory-store.ts";

/** Most session rows one host shows; the rest are counted. */
export const MAX_SESSION_ROWS = 256;
/** Most characters of a session name that are shown. */
const MAX_NAME = 64;
/** Most characters of a reason that are shown. */
const MAX_REASON = 160;

/** One discovered session as a row. `reason` is set when it is unassigned. */
export interface SessionRef {
  /** The session's identity on its host: host, server instance and id. Never its name. */
  readonly key: string;
  readonly host: string;
  readonly runtime: "tmux" | "herdr";
  readonly instance: string;
  readonly id: string;
  /** The creation second the runtime reported; `null` when it did not say. */
  readonly witness: number | null;
  readonly name: string;
  readonly windows: number;
  readonly reason?: string | undefined;
}

/** What one host's session rows are. */
export interface HostSessions {
  /** Proposed sessions by the id of the project that takes them. */
  readonly proposed: ReadonlyMap<string, readonly SessionRef[]>;
  /** Sessions no project takes, in scan order. */
  readonly unassigned: readonly SessionRef[];
  /** Sessions the cap left out. */
  readonly more: number;
}

/** The session rows of each host by its id. A host with none is not in it. */
export type SessionIndex = ReadonlyMap<string, HostSessions>;

const text = (value: string, max: number) => visibleText(value, max).replace(/[\n\t]/g, " ");

function refOf(
  host: string,
  session: SessionInventoryView["sessions"][number],
  reason?: string,
): SessionRef {
  return {
    key: sessionKey(host, session.instance, session.id),
    host,
    runtime: session.runtime === "herdr" ? "herdr" : "tmux",
    instance: session.instance,
    id: session.id,
    witness: session.witness,
    name: text(session.name, MAX_NAME),
    windows: session.windows.length,
    ...(reason === undefined ? {} : { reason: text(reason, MAX_REASON) }),
  };
}

/** The words for a session whose project is no longer one the host lists. */
export const PROJECT_GONE = "The project that took this session is not in the list";

/**
 * Sorts one host's sessions into proposed rows and the Unassigned group.
 * `open` holds the keys of the sessions that are open as tabs: they are left
 * out. A session a project takes that the host's project list does not hold
 * (removed since the scan) waits in Unassigned with that reason. O(S).
 */
export function hostSessions(
  host: string,
  view: SessionInventoryView,
  projects: ReadonlySet<string>,
  open: ReadonlySet<string>,
  cap = MAX_SESSION_ROWS,
): HostSessions | undefined {
  const proposed = new Map<string, SessionRef[]>();
  const unassigned: SessionRef[] = [];
  let shown = 0;
  let more = 0;
  for (const session of view.sessions) {
    if (open.has(sessionKey(host, session.instance, session.id))) continue;
    if (shown >= cap) {
      more += 1;
      continue;
    }
    const { placement } = session;
    if (placement.kind === "project" && projects.has(placement.projectId)) {
      const list = proposed.get(placement.projectId);
      const ref = refOf(host, session);
      if (list) list.push(ref);
      else proposed.set(placement.projectId, [ref]);
    } else {
      unassigned.push(
        refOf(host, session, placement.kind === "project" ? PROJECT_GONE : placement.reason),
      );
    }
    shown += 1;
  }
  return proposed.size === 0 && unassigned.length === 0 && more === 0
    ? undefined
    : { proposed, unassigned, more };
}

/**
 * The session rows of every host the inventory knows. `projects` are the
 * projects the tree lists; `ready` says the list was read (before that no
 * session can be placed, so none is shown). `open` is the set of session keys
 * that are open as tabs. O(S + P).
 */
export function indexSessions(
  inventory: InventorySnapshot,
  projects: readonly ProjectView[],
  open: ReadonlySet<string>,
  ready: boolean,
  cap = MAX_SESSION_ROWS,
): SessionIndex {
  const index = new Map<string, HostSessions>();
  if (!ready) return index;
  const byHost = new Map<string, Set<string>>();
  for (const project of projects) {
    if (project.host === null) continue;
    const ids = byHost.get(project.host);
    if (ids) ids.add(project.id);
    else byHost.set(project.host, new Set([project.id]));
  }
  for (const [host, state] of inventory) {
    if (!state.view) continue;
    const rows = hostSessions(host, state.view, byHost.get(host) ?? new Set(), open, cap);
    if (rows) index.set(host, rows);
  }
  return index;
}
