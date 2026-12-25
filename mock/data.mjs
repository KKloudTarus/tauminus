// One set of sample data for every mock screen: project "shop", one orchestrating agent, its workers.
const E = "\x1b[", d = (s) => `${E}2m${s}${E}22m`, b = (s) => `${E}1m${s}${E}22m`, c = (n, s) => `${E}${n}m${s}${E}39m`;
const lines = (...l) => l.join("\r\n");
const box = (t, w = 84) => lines(d("╭" + "─".repeat(w) + "╮"), `${d("│")} ${t}${" ".repeat(Math.max(0, w - 1 - t.replace(/\x1b\[[0-9;]*m/g, "").length))}${d("│")}`, d("╰" + "─".repeat(w) + "╯"));
export const now = Date.now(); const min = (n) => now - n * 60000;
export const openerScreen = lines("",
  ` ${b("The cart total shows 19.989999. Find out why, fix it and make sure the tests pass.")}`, "",
  ` I found the cause: cart.js adds prices as floats. I will hand the fix and the test`,
  ` run to two workers and review the result.`, "",
  ` ${c(36, "$")} tauminus start codex --worktree=fix-cart-rounding "Fix cart rounding in cart.js"`,
  `   ${d("opened 7c1e4b  Codex  worktree fix-cart-rounding")}`, "",
  ` ${c(36, "$")} tauminus start claude --headless "Check the cart tests"`,
  `   ${d("opened b20f93  Claude Code  headless")}`, "",
  ` ${c(36, "$")} tauminus wait`,
  `   ${d("7c1e4b  asking   3m")}`,
  `   ${d("b20f93  working  2m")}`, "",
  ` ${c(36, "$")} tauminus read b20f93`,
  `   ${d("working 2m")}`,
  `   ${d("Running test/cart.test.js. 14 of 22 tests done, 1 failing: rounds half up.")}`, "",
  ` Codex is waiting for your answer. I will continue when it ends its turn.`, "",
  ` ${d("Build  claude-opus-5-6  ")}${c(33, "■■■■")}${d("  esc interrupt")}`);
export const workerScreen = lines("",
  ` ${b(">_ OpenAI Codex")} ${d("(v0.179.0)")}`, ` ${d("model:     gpt-6.3-astra medium")}`, ` ${d("directory: C:\\work\\shop\\.worktrees\\fix-cart-rounding")}`, "",
  ` ${d("›")} Fix cart rounding in cart.js`, "",
  ` ${d("•")} The total is summed in floats. I will add the prices in cents and format once.`, "",
  ` ${d("•")} ${b("Edited")} src/cart.js ${c(32, "+4")} ${c(31, "-2")}`,
  `     ${c(31, "12 -  return items.reduce((sum, item) => sum + item.price * item.qty, 0);")}`,
  `     ${c(32, "12 +  const cents = items.reduce((sum, item) =>")}`,
  `     ${c(32, "13 +    sum + Math.round(item.price * 100) * item.qty, 0);")}`,
  `     ${c(32, "14 +  return cents / 100;")}`, "",
  ` ${b("Would you like to run the following command?")}`, "",
  `   ${c(36, "$")} npm test -- cart`, "",
  ` ${c(36, "› 1. Yes, proceed (y)")}`, `   2. Yes, and don't ask again for commands that start with npm test (p)`, `   3. No, and tell Codex what to do differently (esc)`, "",
  ` ${d("Press enter to confirm or esc to cancel")}`);
export const outputScreen = lines("",
  ` ${d("Task")}  Check the cart tests`, "",
  ` I will run the cart tests first, then look at any failure.`, "",
  ` ${c(36, "Bash")}  npm test -- cart`, `   ${d("PASS  adds items")}`, `   ${d("PASS  removes items")}`, `   ${c(31, "FAIL  rounds half up")}`, `   ${d("      expected 19.99, received 19.989999")}`, "",
  ` ${c(36, "Read")}  test/cart.test.js`, "",
  ` One test fails, and it fails for the reason in the task: the total is summed in`, ` floats. The test itself is right. I am checking the other rounding cases now.`);
const key = (r) => ({ hostId: null, instance: "e2e", runtimeId: r }), T = String(now);
const t = (m) => ({ changedMs: min(m), confirmedMs: min(m) });
export const headless = { key: key("b20f93"), cli: "claude-code", projectId: "project-1", activity: "working", inputKind: null, result: null, startOrder: "0000000000000000000z9", ...t(2),
  call: { id: "b20f93", openedBy: "a1", openedByName: "Cart total", headless: true, task: "Check the cart tests", startedMs: min(2) } };
export const others = [
  { key: key("4d8a10"), cli: "opencode", projectId: "project-1", activity: "idle", result: "completed", unseen: true, ...t(6), call: { id: "4d8a10", openedBy: "run:r1", openedByName: "release", headless: true, task: "List the changes since v1.4.0", startedMs: min(6) } },
  { key: key("e6c215"), cli: "codex", projectId: "project-1", activity: "idle", result: "failed", unseen: true, ...t(4), call: { id: "e6c215", openedBy: "run:r1", openedByName: "release", headless: true, task: "Draft the release notes", startedMs: min(4) } },
  { key: key("Update the README"), cli: "codex", projectId: "project-1", activity: "idle", result: "completed", unseen: true, ...t(24) },
];
export const launches = [
  { cli: "opencode", title: "Cart total", screen: openerScreen, patch: { activity: "working", ...t(5), projectId: "project-1", call: { id: "a1", openedBy: null, startedMs: min(5) } } },
  { cli: "codex", title: "Fix cart rounding", screen: workerScreen, patch: { activity: "needsInput", inputKind: "permission", ...t(3), projectId: "project-1", call: { id: "7c1e4b", openedBy: "a1", openedByName: "Cart total", task: "Fix cart rounding", branch: "fix-cart-rounding", startedMs: min(3) } } },
];
const say = (after, text, patch, to) => ({ after, text: "\r\n" + text, patch, to });
const prompt = lines("", "", ` ${d("›")} `);
const told = (text, then) => lines("", ` ${c(33, "[tauminus from 7c1e4b]")} Codex finished its turn.`, `   ${d(text)}`, "", ` ${then}`);
// The user approves the command, Codex finishes, and the agent that opened it is told.
launches[1].reply = [
  say(100, lines("", ` ${c(32, "✔")} You approved this command`, "", ` ${d("•")} ${b("Running")} npm test -- cart`), { activity: "working", inputKind: null }),
  say(2600, lines("", ` ${d("•")} ${b("Ran")} npm test -- cart`, `   ${d("└ 22 passed, 0 failed")}`, "", ` ${d("•")} The cart total is now summed in cents, and all 22 cart tests pass.`) + prompt, { activity: "idle", result: "completed" }),
  say(2900, told("The cart total is now summed in cents, and all 22 cart tests pass.", "The fix is ready. I will review the change in its worktree."), undefined, "opencode"),
];
// The user types another message into the worker's own tab.
launches[1].next = [
  say(100, lines("", ` ${d("•")} ${b("Working")} ${d("(esc to interrupt)")}`), { activity: "working", result: null }),
  say(2600, lines("", ` ${d("•")} Done. I updated test/cart.test.js and ran the cart tests again: 23 passed.`) + prompt, { activity: "idle", result: "completed" }),
  say(2900, told("Done. I updated test/cart.test.js and ran the cart tests again: 23 passed.", "Codex added a test after your message. I will include it in the review."), undefined, "opencode"),
];
export const outputs = {
  "Check the cart tests": outputScreen,
  "List the changes since v1.4.0": lines("", ` ${d("Task")}  List the changes since v1.4.0`, "", ` ${c(36, "$")} git log --oneline v1.4.0..HEAD`, `   ${d("a41c0de Add coupon codes to the cart")}`, `   ${d("77b1e02 Show delivery time at checkout")}`, `   ${d("0c9d3fa Load product images later")}`, "", ` Three changes since v1.4.0: coupon codes, delivery time at checkout and faster`, ` product pages.`),
  "Draft the release notes": lines("", ` ${d("Task")}  Draft the release notes`, "", ` ${c(31, "Error:")} You've hit your usage limit. Try again later.`),
};
export const base = { groups: [], hosts: [], projects: [{ host: null, name: "shop", path: "C:\\work\\shop" }], home: "C:\\Users\\demo", files: ["package.json", "README.md", "cart.js", "cart.test.js"].map((name) => ({ project: "project-1", name, bytes: [10] })) };
const mute = (x) => `<span style="color:var(--tm-muted)">${x}</span>`, ask = "[tauminus from Settings]\n  Reply with the word OK. Do not use any tools.";
export const calls = { installed: true, on: { "claude-code": "2.1.355", codex: "0.179.0", opencode: true }, screens: {
  Codex: `\n<b>&gt;_ OpenAI Codex</b> ${mute("(v0.179.0)\nmodel:     gpt-6.3-astra medium\ndirectory: C:\\work\\shop")}\n\n${mute("›")} ${ask}\n\n${mute("•")} OK\n\n${mute("› Ask Codex to do anything\n\n  100% context left")}`,
  "Claude Code": `\n<b>Claude Code</b> ${mute("v2.1.355\nC:\\work\\shop")}\n\n${mute(">")} ${ask}\n\n● OK\n\n${mute("> ")}`,
  OpenCode: `\n<b>OpenCode</b> ${mute("2.6.3  C:\\work\\shop")}\n\n  ${ask}\n\n  OK\n\n${mute("  Build  esc interrupt")}`,
} };

// The same agents without open terminals, for the phone layout.
export const phone = [
  { key: key("Cart total"), cli: "opencode", ...launches[0].patch, inputKind: null, result: null, startOrder: "0000000000000000000z1" },
  { key: key("Fix cart rounding"), cli: "codex", ...launches[1].patch, result: null, startOrder: "0000000000000000000z2" },
  headless, others[2],
];
