// node check.mjs: replays the recordings and pins the display table.
import assert from "node:assert/strict";
import { attentionCount, displayStatus, newRun, report, view } from "./status.js";
import { RECORDINGS } from "./recordings.js";
let checks = 0;
const word = (run, want, why) => { assert.equal(displayStatus(run).word, want, why); checks += 1; };
for (const { cli, steps } of RECORDINGS) {
  const run = newRun(cli);
  for (const s of steps) word(report(run, s.r), s.want, `${cli} ${s.at}s ${s.note}`);
  word(view(run), "Idle", `${cli}: a viewed result is Idle`);
}
const turn = (end) => report(report(newRun("x"), { state: "working" }), { state: end });
word(turn("error"), "Failed", "row 5");
word(view(turn("error")), "Idle", "a viewed failure is Idle");
word(newRun("x", { activity: "needsInput", stale: true }), "Unknown", "row 1");
word(newRun("x", { activity: "working", cancelling: true }), "Working", "row 3");
word(newRun("x", { activity: "starting" }), "Working", "row 4");
word(newRun("x"), "Unknown", "row 8");
assert.equal(attentionCount([turn("error"), turn("done"), report(newRun("x"), { state: "blocked" })]), 2);
assert.equal(report(turn("done"), { state: "done" }).serial, 1, "done twice is one result");
assert.equal(report(report(newRun("x"), { state: "blocked" }), { state: "idle" }).result, null, "a trust question leaves no result");
checks += 2;
console.log(`${checks + 1} checks passed`);
