// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The Agents list model: the fixed groups of spec 9.2, the one table of what
// a status looks like, and the order inside a group. Pure, with no UI, so the
// sidebar, the rail flyout, the tabs and the mobile view share it.

import { type AgentRowView, agentKeyId } from "@/ipc/agents.ts";

/** The groups of the Agents list, in the order they show (spec 9.2-R2). */
type AgentGroupId = "attention" | "done" | "working" | "idle" | "unknown";

/** One group's heading and the colour token its heading uses (9.2-R3). */
interface AgentGroup {
  readonly id: AgentGroupId;
  readonly heading: string;
  /** A design token name; the view resolves it, so no colour is chosen here. */
  readonly colourToken: string;
}

/**
 * Every group, in the order they show. A session sits in the group
 * {@link displayStatus} names (9.2-R2); empty groups are hidden by {@link groupRows}.
 */
export const AGENT_GROUPS: readonly AgentGroup[] = [
  { id: "attention", heading: "Needs input", colourToken: "--tm-status-attention" },
  { id: "done", heading: "Done", colourToken: "--tm-status-done" },
  { id: "working", heading: "Working", colourToken: "--tm-status-working" },
  { id: "idle", heading: "Idle", colourToken: "--tm-status-idle" },
  { id: "unknown", heading: "Unknown", colourToken: "--tm-status-unknown" },
];

/** A backend row with the requesting device's pending cancel, when present. */
export type ListedAgent = AgentRowView & {
  readonly cancelling?: true;
  readonly workers?: ListedAgent[];
};

/** What the table reads of a run, started from the app or found in a terminal. */
export type StatusRow = Pick<
  ListedAgent,
  "activity" | "result" | "unseen" | "stale" | "inputKind" | "cancelling" | "call"
> & { readonly cli?: string | null; readonly cliId?: string };

export function isInProgress(row: Pick<AgentRowView, "activity">): boolean {
  return row.activity === "starting" || row.activity === "working";
}

/** Matches AgentState::can_cancel while retaining the reason the UI displays. */
export function cancelRefusal(
  row: Pick<AgentRowView, "activity" | "stale">,
): "unknown" | "idle" | "stale" | undefined {
  switch (row.activity) {
    case "starting":
    case "working":
    case "needsInput":
      return row.stale ? "stale" : undefined;
    case "idle":
    case "unknown":
      return row.activity;
    default: {
      const unreachable: never = row.activity;
      return unreachable;
    }
  }
}

/** Every word a status can carry (9.2-R5). */
export type StatusWord = "Needs input" | "Failed" | "Done" | "Working" | "Idle" | "Unknown";

/** What a status looks like everywhere: its group and colour, its word and its tooltip. */
interface DisplayStatus {
  readonly group: AgentGroupId;
  readonly word: StatusWord;
  readonly tip: string;
}

/** The CLIs whose status a report or a rule gives; the others have none. */
export const CLIS_WITH_STATUS: ReadonlySet<string> = new Set([
  "claude-code",
  "codex",
  "hermes",
  "pi",
  "opencode",
  "gemini-cli",
  "cursor",
  "copilot-cli",
  "qwen-code",
  "kiro-cli",
  "amp",
  "cline",
  "kilo",
]);

const UNSEEN_RESULT: Partial<Record<NonNullable<AgentRowView["result"]>, DisplayStatus>> = {
  failed: { group: "attention", word: "Failed", tip: "Failed" },
  interrupted: { group: "attention", word: "Failed", tip: "Stopped unexpectedly" },
  completed: { group: "done", word: "Done", tip: "Completed" },
  unconfirmed: { group: "done", word: "Done", tip: "Finished. The CLI did not report a result" },
};

/**
 * The status table of spec 9.2: the first matching row wins. Nothing else
 * decides what a status looks like. O(1).
 */
export function displayStatus(row: StatusRow): DisplayStatus {
  const { activity } = row;
  // `cliId` marks a run found in a terminal. A started agent's own Working or
  // Idle report draws no attention, so it keeps its word with a still mark.
  if (row.stale && (row.cliId !== undefined || activity === "needsInput" || row.unseen)) {
    const tip = activity === "needsInput" ? "Needs input (last known)" : "Last known";
    return { group: "unknown", word: "Unknown", tip };
  }
  if (activity === "needsInput") {
    const kind = inputKindText(row.inputKind);
    const tip = kind === null ? "Needs input" : `Needs input: ${kind}`;
    return { group: "attention", word: "Needs input", tip };
  }
  if (row.cancelling) return { group: "working", word: "Working", tip: "Cancelling…" };
  if (activity === "starting" || activity === "working") {
    const tip = activity === "starting" || row.call?.state === "opening" ? "Starting" : "Working";
    return { group: "working", word: "Working", tip };
  }
  // `unseen` is never set for a cancel, or without a result.
  const unseen = row.unseen && row.result !== null ? UNSEEN_RESULT[row.result] : undefined;
  if (unseen) return unseen;
  if (activity === "idle") return { group: "idle", word: "Idle", tip: "Idle" };
  const cli = row.cliId ?? row.cli;
  const tip =
    cli === undefined || (cli !== null && CLIS_WITH_STATUS.has(cli))
      ? "No status report yet"
      : "No status rules for this CLI";
  return { group: "unknown", word: "Unknown", tip };
}

/** A row's status in its accessible name: the word, with what waits or cancels. */
export function statusLabel(row: StatusRow): string {
  const { word, tip } = displayStatus(row);
  return word === "Needs input" || (word === "Working" && row.cancelling) ? tip : word;
}

/** A status mark's accessible name: always the word, then what its tooltip adds. */
export function statusName(row: StatusRow): string {
  const { word, tip } = displayStatus(row);
  return tip.startsWith(word) ? tip : `${word}. ${tip}`;
}

const INPUT_KIND_TEXT: Record<NonNullable<AgentRowView["inputKind"]>, string> = {
  permission: "permission",
  question: "question",
  signIn: "sign-in",
};

/** The readable form of a Needs input kind, or `null` without one (9.2-R6). */
export function inputKindText(kind: AgentRowView["inputKind"]): string | null {
  return kind === null ? null : INPUT_KIND_TEXT[kind];
}

/** The readable name of an agent CLI, as the launcher lists it; "Agent" when none. */
const CLI_NAME: Record<string, string> = {
  "claude-code": "Claude Code",
  codex: "Codex",
  opencode: "OpenCode",
  "gemini-cli": "Gemini CLI",
  custom: "Custom",
  // The other ids the local PTY recognizes (ADR 0051), as its tab mark names them.
  hermes: "Hermes",
  omp: "oh-my-pi",
  pi: "Pi",
  cursor: "Cursor",
};

/** The readable name of the CLI `cli` runs, or the raw id when it is not known. */
export function cliName(cli: string | null): string {
  if (cli === null) return "Agent";
  return CLI_NAME[cli] ?? cli;
}

/** One non-empty group with its rows, sorted by {@link groupRows}. */
export interface AgentGroupRows extends AgentGroup {
  readonly rows: ListedAgent[];
}

/** The fields the list sorts rows by: unseen first, then oldest start (9.2-R8). */
interface OrderedRow {
  readonly unseen: boolean;
  readonly startOrder: string;
}

/**
 * Unseen first, then the oldest start: the backend's `startOrder`, which it
 * gives a run once and never changes, so the order holds whatever order a
 * snapshot lists the rows in (9.2-R8). Equal orders fall back to `keyOf`. O(1).
 */
export function compareRunOrder<T extends OrderedRow>(
  a: T,
  b: T,
  keyOf: (row: T) => string,
): number {
  if (a.unseen !== b.unseen) return a.unseen ? -1 : 1;
  return launchOrder(a, b, keyOf);
}

function launchOrder<T extends OrderedRow>(a: T, b: T, keyOf: (row: T) => string): number {
  if (a.startOrder !== b.startOrder) return a.startOrder < b.startOrder ? -1 : 1;
  const keyA = keyOf(a);
  const keyB = keyOf(b);
  return keyA < keyB ? -1 : keyA > keyB ? 1 : 0;
}

function compareRows(a: AgentRowView, b: AgentRowView): number {
  return compareRunOrder(a, b, (row) => agentKeyId(row.key));
}

export function compareWorkers(a: ListedAgent, b: ListedAgent): number {
  return launchOrder(a, b, (row) => agentKeyId(row.key));
}

/** Keep the stream rows flat. Only the groups own the parent/worker links. */
function roots(rows: readonly ListedAgent[]): ListedAgent[] {
  const byKey = new Map(rows.map((row) => [agentKeyId(row.key), row]));
  const children = new Map<ListedAgent, ListedAgent[]>();
  const top: ListedAgent[] = [];
  for (const row of rows) {
    const by = row.call?.openedBy;
    const parent = by && typeof by !== "string" ? byKey.get(agentKeyId(by)) : undefined;
    if (!parent) top.push(row);
    else {
      const workers = children.get(parent);
      if (workers) workers.push(row);
      else children.set(parent, [row]);
    }
  }
  function family(row: ListedAgent): ListedAgent {
    const workers = children.get(row);
    return workers ? { ...row, workers: workers.toSorted(compareWorkers).map(family) } : row;
  }
  return top.map(family);
}

/**
 * The non-empty groups in fixed order, each row sorted unseen first and
 * then by oldest start (9.2-R8). A row reported again without a change of
 * group or unseen mark keeps its place. O(n log n) for n rows.
 */
export function groupRows(rows: readonly ListedAgent[]): AgentGroupRows[] {
  const byGroup: Record<AgentGroupId, ListedAgent[]> = {
    attention: [],
    done: [],
    working: [],
    idle: [],
    unknown: [],
  };
  for (const row of roots(rows).toSorted(compareRows)) byGroup[displayStatus(row).group].push(row);
  return AGENT_GROUPS.flatMap((group) => {
    const members = byGroup[group.id];
    return members.length === 0 ? [] : [{ ...group, rows: members }];
  });
}

/** Host identity survives a rename. Unseen changes reorder rows only inside their host. */
export function groupByHost(rows: readonly ListedAgent[], label: (host: string | null) => string) {
  const hosts = new Map<string | null, ListedAgent[]>();
  for (const row of roots(rows)) {
    const id = row.key.hostId;
    const members = hosts.get(id);
    if (members) members.push(row);
    else hosts.set(id, [row]);
  }
  return Array.from(hosts, ([host, members]) => ({
    id: host === null ? "local" : "host-" + encodeURIComponent(host),
    heading: label(host),
    colourToken: "--tm-muted",
    rows: members.toSorted(compareRows),
  }));
}

/** The host gave the text its own time; otherwise use the status transition. */
export function questionTime(row: ListedAgent): number | null {
  const time = row.askedMs ?? row.changedMs;
  // Date has a narrower range than a host's integer millisecond counter.
  return time !== null && Number.isFinite(new Date(time).getTime()) ? time : null;
}

/** Missing times sort last. Equal times retain their order in the snapshot. */
export function attentionRows(rows: readonly ListedAgent[]): ListedAgent[] {
  return rows
    .filter((row) => displayStatus(row).group === "attention")
    .toSorted((a, b) => (questionTime(a) ?? Infinity) - (questionTime(b) ?? Infinity));
}

/** How many agents need attention, in words, the same wherever it is shown or read out. */
export function attentionCountLabel(count: number): string {
  if (count === 0) return "Nothing needs attention";
  return `${count} ${count === 1 ? "needs" : "need"} attention`;
}
