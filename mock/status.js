// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
// The rules of the plan as plain functions. mock/index.html and check.mjs run them.

const MAX_WAITING = 16;

export function newRun(cli, extra = {}) {
  return {
    cli, activity: "unknown", kind: null, result: null, serial: 0, seen: 0, turn: false,
    stale: false, cancelling: false, root: null, waiting: [], ...extra,
  };
}

function finish(run, result, activity) {
  run.turn = false;
  run.activity = activity;
  run.kind = null;
  run.result = result;
  run.serial += 1;
}

/** One root-level state, from OSC 7501 or a screen rule. */
function step(run, state, kind) {
  run.stale = false;
  if (state === "working") Object.assign(run, { activity: "working", kind: null, turn: true });
  else if (state === "blocked") Object.assign(run, { activity: "needsInput", kind: kind ?? null });
  else if (state === "done") finish(run, "completed", "idle");
  else if (state === "error") finish(run, "failed", "idle");
  else if (state === "idle") run.turn ? finish(run, "unconfirmed", "idle") : Object.assign(run, { activity: "idle", kind: null });
  else if (state === "clear") run.turn ? finish(run, "unconfirmed", "unknown") : Object.assign(run, { activity: "unknown", kind: null });
}

/** One OSC 7501 record. A child (with an id) only counts while it waits. */
export function report(run, { state, kind, id }) {
  if (id !== undefined) {
    const had = run.waiting.length;
    run.waiting = run.waiting.filter((child) => child.id !== id);
    if (state === "blocked" && run.waiting.length < MAX_WAITING) run.waiting.push({ id, kind: kind ?? null });
    if (run.waiting.length > 0) step(run, "blocked", run.waiting[0].kind);
    else if (had > 0) step(run, run.root?.state ?? "clear", run.root?.kind);
    return run;
  }
  // The same state again is not a change, so a repeated `done` is not a second result.
  if (state !== "clear" && run.root?.state === state && run.root.kind === kind) return run;
  run.root = state === "clear" ? null : { state, kind };
  if (run.waiting.length === 0 || state === "clear") step(run, state, kind);
  if (state === "clear") run.waiting = [];
  return run;
}

export const screen = (run, state, kind) => (step(run, state, kind), run);
export const view = (run) => ((run.seen = run.serial), run);
export const unseen = (run) => run.result !== null && run.result !== "cancelled" && run.serial > run.seen;

export const GROUPS = [
  { id: "attention", heading: "Needs input" },
  { id: "done", heading: "Done" },
  { id: "working", heading: "Working" },
  { id: "idle", heading: "Idle" },
  { id: "unknown", heading: "Unknown" },
];
const KIND = { permission: "permission", question: "question", auth: "sign-in" };

/** First matching row wins; the numbers are the rows of the table in the plan. */
export function displayStatus(run) {
  const { activity, result } = run;
  if (activity === "needsInput" && run.stale) return { group: "unknown", word: "Unknown", tip: "Needs input (last known)" }; // 1
  if (activity === "needsInput") return { group: "attention", word: "Needs input", tip: run.kind ? `Needs input: ${KIND[run.kind]}` : "Needs input" }; // 2
  if (run.cancelling) return { group: "working", word: "Working", tip: "Cancelling…" }; // 3
  if (activity === "starting" || activity === "working") return { group: "working", word: "Working", tip: activity === "starting" ? "Starting" : "Working" }; // 4
  if (unseen(run) && (result === "failed" || result === "interrupted")) return { group: "attention", word: "Failed", tip: result === "failed" ? "Failed" : "Stopped unexpectedly" }; // 5
  if (unseen(run) && (result === "completed" || result === "unconfirmed")) return { group: "done", word: "Done", tip: result === "completed" ? "Completed" : "Finished. The CLI did not report a result" }; // 6
  if (activity === "idle") return { group: "idle", word: "Idle", tip: "Idle" }; // 7
  return { group: "unknown", word: "Unknown", tip: run.noRules ? "No status rules for this CLI" : "No status report yet" }; // 8
}

/** The one number every surface shows. */
export const attentionCount = (runs) => runs.filter((run) => displayStatus(run).group === "attention").length;
