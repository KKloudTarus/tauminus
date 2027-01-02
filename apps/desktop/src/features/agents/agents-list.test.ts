// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { readFileSync } from "node:fs";

import { describe, expect, it } from "vitest";

import { AGENT_PRODUCTS } from "@/ipc/agent-products-fixture.ts";
import { fakeStartOrder } from "@/ipc/fake-agents.ts";
import type { AgentRowView } from "@/ipc/agents.ts";
import { attentionCount } from "./live-runs.ts";

import {
  AGENT_GROUPS,
  attentionCountLabel,
  attentionRows,
  cancelRefusal,
  CLIS_WITH_STATUS,
  displayStatus,
  groupByHost,
  groupRows,
  inputKindText,
  isInProgress,
  type StatusRow,
  statusLabel,
  statusName,
} from "./agents-list.ts";

const BASE_KEY = { hostId: null, instance: "plain:1" };

function row(runtimeId: string, patch: Partial<AgentRowView> = {}): AgentRowView {
  return {
    key: { ...BASE_KEY, runtimeId },
    cli: "claude-code",
    projectId: null,
    activity: "idle",
    inputKind: null,
    question: null,
    askedMs: null,
    result: null,
    source: null,
    stale: false,
    changedMs: 0,
    confirmedMs: 0,
    attached: false,
    unseen: false,
    resultSerial: "0",
    cancelReport: 0,
    conversation: null,
    tracked: "test",
    startOrder: fakeStartOrder(0),
    ...patch,
  };
}

function ids(rows: readonly AgentRowView[]): string[] {
  return rows.map((each) => each.key.runtimeId);
}

it("classifies current and stale activities for cancellation and the running list", () => {
  for (const [activity, progress, freshRefusal, staleRefusal] of [
    ["starting", true, undefined, "stale"],
    ["working", true, undefined, "stale"],
    ["needsInput", false, undefined, "stale"],
    ["idle", false, "idle", "idle"],
    ["unknown", false, "unknown", "unknown"],
  ] as const) {
    expect(isInProgress({ activity })).toBe(progress);
    expect(cancelRefusal({ activity, stale: false })).toBe(freshRefusal);
    expect(cancelRefusal({ activity, stale: true })).toBe(staleRefusal);
  }
});

type Patch = Partial<AgentRowView> & { cancelling?: true };

/** Each row of the table: what it matches, then the group, word and tooltip. */
const TABLE: readonly [number, Patch, string, string, string][] = [
  [1, { activity: "needsInput", stale: true }, "unknown", "Unknown", "Needs input (last known)"],
  [2, { activity: "needsInput" }, "attention", "Needs input", "Needs input"],
  [
    2,
    { activity: "needsInput", inputKind: "permission", cancelling: true },
    "attention",
    "Needs input",
    "Needs input: permission",
  ],
  [
    2,
    { activity: "needsInput", inputKind: "question", result: "failed", unseen: true },
    "attention",
    "Needs input",
    "Needs input: question",
  ],
  [
    2,
    { activity: "needsInput", inputKind: "signIn" },
    "attention",
    "Needs input",
    "Needs input: sign-in",
  ],
  [3, { activity: "idle", cancelling: true }, "working", "Working", "Cancelling…"],
  [
    3,
    { activity: "working", result: "failed", unseen: true, cancelling: true },
    "working",
    "Working",
    "Cancelling…",
  ],
  [4, { activity: "starting", result: "failed", unseen: true }, "working", "Working", "Starting"],
  [4, { activity: "working", result: "completed", unseen: true }, "working", "Working", "Working"],
  [5, { result: "failed", unseen: true }, "attention", "Failed", "Failed"],
  [5, { result: "interrupted", unseen: true }, "attention", "Failed", "Stopped unexpectedly"],
  [
    5,
    { activity: "unknown", result: "interrupted", unseen: true },
    "attention",
    "Failed",
    "Stopped unexpectedly",
  ],
  [6, { result: "completed", unseen: true }, "done", "Done", "Completed"],
  [
    6,
    { activity: "unknown", result: "unconfirmed", unseen: true },
    "done",
    "Done",
    "Finished. The CLI did not report a result",
  ],
  [7, {}, "idle", "Idle", "Idle"],
  [7, { result: "completed" }, "idle", "Idle", "Idle"],
  [7, { result: "failed" }, "idle", "Idle", "Idle"],
  [7, { result: "interrupted" }, "idle", "Idle", "Idle"],
  [7, { result: "unconfirmed" }, "idle", "Idle", "Idle"],
  [7, { result: "cancelled" }, "idle", "Idle", "Idle"],
  [8, { activity: "unknown" }, "unknown", "Unknown", "No status report yet"],
  [8, { activity: "unknown", result: "failed" }, "unknown", "Unknown", "No status report yet"],
];

/** The same run as one found in a terminal: no managed field, its CLI as `cliId`. */
function observed(patch: Patch): StatusRow {
  const { activity, result, unseen, stale, inputKind, cli } = row("x", patch);
  const found: StatusRow = { activity, result, unseen, stale, inputKind, cliId: cli! };
  return patch.cancelling ? { ...found, cancelling: true } : found;
}

describe("displayStatus", () => {
  it.each(TABLE)("row %i: %o", (_, patch, group, word, tip) => {
    for (const run of [row("x", patch), observed(patch)])
      expect(displayStatus(run)).toEqual({ group, word, tip });
  });

  it("says when no rule reads the CLI", () => {
    for (const run of [
      row("x", { activity: "unknown", cli: "aider" }),
      row("x", { activity: "unknown", cli: "custom" }),
      row("x", { activity: "unknown", cli: null }),
      observed({ activity: "unknown", cli: "goose" }),
    ])
      expect(displayStatus(run).tip).toBe("No status rules for this CLI");
  });

  it("knows every catalog product that has a status source, and no other", () => {
    for (const products of Object.values(AGENT_PRODUCTS)) {
      const sourced = products.filter((product) => (product.statusSources?.length ?? 0) > 0);
      expect([...CLIS_WITH_STATUS].toSorted()).toEqual(sourced.map(({ id }) => id).toSorted());
    }
  });

  it("names a row by its word, and a mark always by the word first", () => {
    const names: [Patch, string, string][] = [
      [
        { activity: "needsInput", inputKind: "question" },
        "Needs input: question",
        "Needs input: question",
      ],
      [{ activity: "needsInput", stale: true }, "Unknown", "Unknown. Needs input (last known)"],
      [{ activity: "idle", cancelling: true }, "Cancelling…", "Working. Cancelling…"],
      [{ activity: "starting" }, "Working", "Working. Starting"],
      [{ result: "failed", unseen: true }, "Failed", "Failed"],
      [{ result: "interrupted", unseen: true }, "Failed", "Failed. Stopped unexpectedly"],
      [{ result: "completed", unseen: true }, "Done", "Done. Completed"],
      [{ activity: "working", result: "failed" }, "Working", "Working"],
    ];
    for (const [patch, label, name] of names) {
      expect(statusLabel(row("x", patch))).toBe(label);
      expect(statusName(row("x", patch))).toBe(name);
    }
  });
});

describe("AGENT_GROUPS", () => {
  it("lists the groups in order with their heading and colour token", () => {
    expect(AGENT_GROUPS.map((group) => [group.id, group.heading, group.colourToken])).toEqual([
      ["attention", "Needs input", "--tm-status-attention"],
      ["done", "Done", "--tm-status-done"],
      ["working", "Working", "--tm-status-working"],
      ["idle", "Idle", "--tm-status-idle"],
      ["unknown", "Unknown", "--tm-status-unknown"],
    ]);
  });
});

describe("inputKindText", () => {
  it("reads each Needs input kind, and nothing without one", () => {
    expect(inputKindText("permission")).toBe("permission");
    expect(inputKindText("question")).toBe("question");
    expect(inputKindText("signIn")).toBe("sign-in");
    expect(inputKindText(null)).toBeNull();
  });
});

describe("groupRows", () => {
  it("keeps asking workers in launch order under one idle root in both modes", () => {
    const opener = row("parent");
    const worker = (id: string, order: number) =>
      row(id, {
        activity: "needsInput",
        unseen: order === 2,
        startOrder: fakeStartOrder(order),
        call: {
          session: id,
          openedBy: opener.key,
          state: "asking",
          headless: false,
          firstLine: null,
          startedMs: null,
          stoppedMs: null,
          branch: null,
          hasHeld: false,
          error: null,
        },
      });
    const first = worker("first", 1);
    const second = worker("second", 2);
    const rows = [second, opener, first];
    expect(groupRows(rows).map((group) => group.id)).toEqual(["idle"]);
    for (const groups of [groupRows(rows), groupByHost(rows, () => "Local")]) {
      expect(groups).toHaveLength(1);
      expect(ids(groups[0]!.rows)).toEqual(["parent"]);
      expect(groups[0]!.rows[0]!.workers).toEqual([first, second]);
    }
    expect(attentionCount(rows, [])).toBe(2);
    expect(groupRows([first])[0]!.rows).toEqual([first]);
  });

  it("regroups 15 sessions without changing identity or acknowledging unseen results", () => {
    const rows = [null, "web", "db"].flatMap((hostId) =>
      (["needsInput", "working", "idle", "idle", "unknown"] as const).map((activity, i) =>
        row(String(i), {
          activity,
          key: { ...BASE_KEY, hostId, runtimeId: String(i) },
          result: i === 2 ? "completed" : null,
          // The second idle row is seen and stays Idle.
          unseen: i === 2,
        }),
      ),
    );
    const before = groupRows(rows);
    const hosts = groupByHost(rows, () => "same label");
    expect(before.map((g) => [g.id, g.rows.length])).toEqual(
      ["attention", "done", "working", "idle", "unknown"].map((id) => [id, 3]),
    );
    expect(hosts.map((g) => g.rows.length)).toEqual([5, 5, 5]);
    expect(new Set(hosts.flatMap((g) => g.rows))).toEqual(new Set(rows));
    expect(hosts.every((g) => g.rows[0]?.unseen)).toBe(true);
    expect(groupRows(rows)).toEqual(before);
  });
  it("keeps the order inside a group when a row is reported without a status change", () => {
    const a = row("a", { activity: "working", startOrder: fakeStartOrder(1) });
    const b = row("b", { activity: "working", startOrder: fakeStartOrder(2) });
    const c = row("c", { activity: "working", startOrder: fakeStartOrder(3) });
    expect(groupRows([a, b, c]).map((group) => ids(group.rows))).toEqual([["a", "b", "c"]]);

    const changed = { ...b, changedMs: 99, stale: true };
    expect(groupRows([changed, c, a]).map((group) => ids(group.rows))).toEqual([["a", "b", "c"]]);
  });

  it("hides empty groups and puts unseen rows first, then the oldest start", () => {
    const a = row("a", { startOrder: fakeStartOrder(1) });
    const b = row("b", { result: "completed", unseen: true, startOrder: fakeStartOrder(4) });
    const c = row("c", { result: "completed", startOrder: fakeStartOrder(2) });
    const d = row("d", { activity: "unknown", startOrder: fakeStartOrder(3) });

    const groups = groupRows([d, c, b, a]);
    expect(groups.map((group) => group.id)).toEqual(["done", "idle", "unknown"]);
    expect(ids(groups[0]!.rows)).toEqual(["b"]);
    expect(ids(groups[1]!.rows)).toEqual(["a", "c"]);
    expect(ids(groups[2]!.rows)).toEqual(["d"]);
  });

  it("sorts by the backend's start order, whatever order the rows arrive in", () => {
    // The newer session first, as a snapshot read from a map may list them.
    const newer = row("$9", { activity: "working", startOrder: fakeStartOrder(7) });
    const older = row("$2", { activity: "working", startOrder: fakeStartOrder(3) });
    expect(groupRows([newer, older]).map((group) => ids(group.rows))).toEqual([["$2", "$9"]]);
    expect(groupRows([older, newer]).map((group) => ids(group.rows))).toEqual([["$2", "$9"]]);
  });

  it("orders rows of an equal start order by their key, the same way every time", () => {
    const b = row("b", { startOrder: fakeStartOrder(5) });
    const a = row("a", { startOrder: fakeStartOrder(5) });
    expect(groupRows([b, a]).map((group) => ids(group.rows))).toEqual([["a", "b"]]);
    expect(groupRows([a, b]).map((group) => ids(group.rows))).toEqual([["a", "b"]]);
  });

  it("shows no group when there are no rows", () => {
    expect(groupRows([])).toEqual([]);
  });
});

describe("attentionCountLabel", () => {
  it("agrees the verb with the count", () => {
    expect(attentionCountLabel(0)).toBe("Nothing needs attention");
    expect(attentionCountLabel(1)).toBe("1 needs attention");
    expect(attentionCountLabel(2)).toBe("2 need attention");
  });
});

describe("attentionRows", () => {
  it("lists what needs attention, a failed turn included, oldest first", () => {
    const rows = [
      row("a", { activity: "needsInput", changedMs: 2 }),
      row("b", { result: "failed", unseen: true, changedMs: 1 }),
      row("c", { activity: "working" }),
      row("d", { activity: "needsInput", stale: true }),
    ];
    expect(ids(attentionRows(rows))).toEqual(["b", "a"]);
  });
});

/**
 * The records three real CLIs sent (`mock/recordings.js` of the status EPIC),
 * the row each leaves and the word it must read. The observer's test
 * `the_recorded_cli_sequences_leave_the_listed_rows` holds the rows.
 */
interface Sequence {
  cli: string;
  name: string;
  steps: {
    at: number;
    note: string;
    want: string;
    row: Pick<AgentRowView, "activity" | "inputKind" | "result" | "unseen">;
  }[];
}

const SEQUENCES: Sequence[] = JSON.parse(
  readFileSync(
    new URL("../../../../../crates/tauminus-app/src/observer/cli-sequences.json", import.meta.url),
    "utf8",
  ),
);

describe.each(SEQUENCES)("the sequence of $name", ({ cli, steps }) => {
  it("reads the listed word at each step, and Idle once viewed", () => {
    for (const { at, note, row: shown, want } of steps)
      expect(displayStatus({ ...shown, cliId: cli, stale: false }).word, `${at}s ${note}`).toBe(
        want,
      );
    const viewed = { ...steps.at(-1)!.row, unseen: false, cliId: cli, stale: false };
    expect(displayStatus(viewed).word).toBe("Idle");
  });
});
