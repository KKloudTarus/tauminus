// Sample data for calls across computers: This computer, host build, host staging, project "shop" on each.
import * as E from "./data.mjs"; export { now } from "./data.mjs";
const e = "\x1b[", d = (s) => `${e}2m${s}${e}22m`, b = (s) => `${e}1m${s}${e}22m`, c = (n, s) => `${e}${n}m${s}${e}39m`, lines = (...l) => l.join("\r\n"), $ = c(36, "$");
const min = (n) => E.now - n * 60000, t = (m) => ({ changedMs: min(m), confirmedMs: min(m) });
const head = lines("", ` ${b("Claude Code")} ${d("v2.1.355  C:\\work\\shop")}`, "",
  ` ${d(">")} ${b("The cart tests pass here but fail on Linux. Find out why.")}`, "",
  ` I cannot reproduce it on Windows. I will ask an agent on build to run the tests there.`, "",
  ` ${$} tauminus hosts`,
  `   ${d("build    claude codex opencode   shop  /srv/shop")}`, `   ${d("staging  codex                   shop  /srv/shop")}`, "",
  ` ${$} tauminus start codex --on build:/srv/shop "Run the cart tests, find why they fail"`, `   ${d("7c1e4b09 opening")}`, "",
  ` ${$} tauminus start claude --headless --on build:/srv/shop "List locale and time zone"`, `   ${d("b20f93d1 opening")}`, "",
  ` ${$} tauminus wait 7c1e4b09`);
const opener = head + "\r\n" + lines(`   ${d("[tauminus from 7c1e4b09 on build]")}`, `   ${d("asking 1m")}`, "",
  ` Codex on build asks before it runs a command. Answer it there and I will continue.`, "", ` ${d(">")} `);
const lost = head + "\r\n" + lines(`   ${c(33, "lost contact with build")}`, `   ${d("7c1e4b09 may still be running. Try again when build is connected.")}`, "",
  ` The link to build dropped. I will not start the task again. Meanwhile I am reading`, ` the date code in cart.js here.`, "", ` ${d(">")} `);
const worker = lines("", ` ${b(">_ OpenAI Codex")} ${d("(v0.179.0)")}`, ` ${d("model:     gpt-6.3-astra medium")}`, ` ${d("directory: /srv/shop")}`, "",
  ` ${d("›")} ${d("[tauminus from 19a627af on desktop]")}`, `   Run the cart tests, find why they fail`, "",
  ` ${d("•")} ${b("Ran")} git rev-parse --short HEAD`, `   ${d("└ daf34fa")}`, "",
  ` ${d("•")} ${b("Ran")} npm test -- cart`, `   ${d("└ 21 passed,")} ${c(31, "1 failed")}${d(": delivery date is one day early")}`, "",
  ` ${d("•")} The fixture has no time zone, and build runs in UTC. I want to confirm that.`, "",
  ` ${b("Would you like to run the following command?")}`, "", `   ${$} TZ=Asia/Ho_Chi_Minh npm test -- cart`, "",
  ` ${c(36, "› 1. Yes, proceed (y)")}`, `   2. No, and tell Codex what to do differently (esc)`, "", ` ${d("Press enter to confirm or esc to cancel")}`);
const release = lines("", ` ${b("Prepare release 1.5.0 and check the Windows installer too.")}`, "",
  ` The Linux packages are built. The installer needs a Windows machine, so I will`, ` ask an agent on This computer.`, "",
  ` ${$} tauminus start claude --headless --on 'desktop:C:\\work\\shop' "Build the installer"`, `   ${d("e6c21577 opening")}`, "",
  ` ${$} tauminus wait e6c21577`, `   ${d("still running")}`, "", ` ${d("Build  claude-opus-5-6  ")}${c(33, "■■■■")}${d("  esc interrupt")}`);
const key = (hostId, r) => ({ hostId, instance: "e2e", runtimeId: r });
const say = (after, text, patch, to) => ({ after, text: "\r\n" + text, patch, to }), prompt = lines("", "", ` ${d("›")} `);
const told = (text, then) => lines("", ` ${c(33, "[tauminus from 7c1e4b09 on build]")}`, ` finished`, ` ${text}`, "", ` ${then}`, "", ` ${d(">")} `);
const answer = "The fixture had no time zone. It now uses the shop's zone and all 22 tests pass.";
export const headless = { key: key("build", "b20f93d1"), cli: "claude-code", projectId: "project-2", activity: "working", inputKind: null, result: null, startOrder: "0000000000000000000z9", ...t(1),
  call: { id: "b20f93d1", openedBy: "a1", openedByName: "Cart fails on Linux", headless: true, task: "List locale and time zone", startedMs: min(1) } };
export const others = [{ key: key(null, "e6c21577"), cli: "claude-code", projectId: "project-1", activity: "working", inputKind: null, result: null, startOrder: "0000000000000000000z8", ...t(2),
  call: { id: "e6c21577", openedBy: "a2", openedByName: "Release 1.5.0", headless: true, task: "Build the installer", startedMs: min(2) } }];
export const launches = [
  { cli: "claude-code", title: "Cart fails on Linux", screen: opener, lostScreen: lost, patch: { activity: "working", ...t(4), projectId: "project-1", call: { id: "a1", openedBy: null, startedMs: min(4) } } },
  { cli: "codex", host: "build", title: "Run the cart tests", screen: worker, patch: { activity: "needsInput", inputKind: "permission", ...t(1), projectId: "project-2", on: "build", call: { id: "7c1e4b09", openedBy: "a1", openedByName: "Cart fails on Linux", task: "Run the cart tests", startedMs: min(3) } },
    // Two ways: the worker asks its opener, gets the answer and finishes.
    reply: [say(100, lines("", ` ${c(32, "✔")} You approved this command`, "", ` ${d("•")} ${b("Running")} TZ=Asia/Ho_Chi_Minh npm test -- cart`), { activity: "working", inputKind: null }),
      say(1700, lines("", ` ${d("•")} ${b("Ran")} npm test -- cart`, `   ${d("└ 22 passed, 0 failed")}`, "", ` ${d("•")} The zone is the cause. I will ask which one the fixture should use.`, "", ` ${d("•")} ${b("Ran")} tauminus send 19a627af "Fixture in UTC or in the shop's zone?"`, `   ${d("└ delivered")}`)),
      say(2000, lines("", ` ${c(33, "[tauminus from 7c1e4b09 on build]")}`, ` Fixture in UTC or in the shop's zone?`, "", ` ${$} tauminus send 7c1e4b09 "The shop's zone, as cart.js does."`, `   ${d("delivered")}`), undefined, "claude-code"),
      say(2900, lines("", "", ` ${d("›")} ${d("[tauminus from 19a627af on desktop]")}`, `   The shop's zone, as cart.js does.`, "", ` ${d("•")} ${b("Edited")} test/cart.test.js ${c(32, "+1")} ${c(31, "-1")}`)),
      say(4000, lines("", ` ${d("•")} ${b("Ran")} npm test -- cart`, `   ${d("└ 22 passed, 0 failed")}`, "", ` ${d("•")} ${answer}`) + prompt, { activity: "idle", result: "completed" }),
      say(4300, told(answer, "I will review the change on build before it is pushed."), undefined, "claude-code")],
    next: [say(100, lines("", ` ${d("•")} ${b("Working")} ${d("(esc to interrupt)")}`), { activity: "working", result: null }), say(2600, lines("", ` ${d("•")} Done. I ran the cart tests again: 22 passed.`) + prompt, { activity: "idle", result: "completed" }),
      say(2900, told("Done. I ran the cart tests again: 22 passed.", "Codex checked it again on Linux."), undefined, "claude-code")] },
  { cli: "opencode", host: "build", title: "Release 1.5.0", screen: release, patch: { activity: "working", ...t(6), projectId: "project-2", on: "build", call: { id: "a2", openedBy: null, startedMs: min(6) } } },
];
export const outputs = { "List locale and time zone": lines("", ` ${d("Task")}  List locale and time zone`, "", ` ${c(36, "Bash")}  timedatectl show -p Timezone; locale | head -1`, `   ${d("Timezone=Etc/UTC")}`, `   ${d("LANG=C.UTF-8")}`, "", ` build runs in UTC with the C locale. I am checking the container image as well.`),
  "Build the installer": lines("", ` ${d("Task")}  Build the installer`, "", ` ${c(36, "Bash")}  npm run dist -- --win`, `   ${d("building target=nsis file=dist\\shop-1.5.0-setup.exe")}`) };
export const base = { ...E.base, files: ["project-1", "project-2"].flatMap((project) => E.base.files.map((f) => ({ ...f, project }))), hosts: [{ id: "build", label: "build", address: "build.example", username: "dev", tags: [] }, { id: "staging", label: "staging", address: "staging.example", username: "dev", tags: [] }],
  projects: [{ host: null, name: "shop", path: "C:\\work\\shop" }, { host: "build", name: "shop", path: "/srv/shop" }, { host: "staging", name: "shop", path: "/srv/shop" }] };
export const calls = { ...E.calls, access: { build: { "This computer": true, build: true }, staging: { "This computer": true } } };
export const extra = { quiet: true };
export const phone = [
  { key: key(null, "Cart fails on Linux"), cli: "claude-code", ...launches[0].patch, inputKind: null, result: null, startOrder: "0000000000000000000z1" },
  { key: key("build", "Run the cart tests"), cli: "codex", ...launches[1].patch, result: null, startOrder: "0000000000000000000z2" }, headless,
  { key: key("build", "Release 1.5.0"), cli: "opencode", ...launches[2].patch, inputKind: null, result: null, startOrder: "0000000000000000000z3" }, others[0],
];
