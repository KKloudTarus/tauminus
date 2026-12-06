// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { beforeEach, expect, it } from "vitest";

import { FakeGuard, MAX_HELD, MAX_STREAMS, SHA256, WINDOWS_REASON } from "./fake-guard.ts";
import {
  type ApprovalView,
  type GuardApprovalEventView,
  type InstallOfferView,
  installRequest,
  replyTo,
} from "./guard.ts";

const AGENT = "0123456789abcdef0123456789abcdef";
const call = { agent: AGENT, cwd: "/srv", command: "rm -rf build" };

let guard: FakeGuard;
let events: GuardApprovalEventView[];

async function offer(hostId = "web"): Promise<InstallOfferView> {
  const status = await guard.helperStatus(hostId);
  if (status.helper.state !== "unavailable" || status.helper.offer === null) {
    throw new Error("no offer");
  }
  return status.helper.offer;
}

async function installed(hostId = "web"): Promise<void> {
  const result = await guard.installHelper(installRequest(hostId, await offer(hostId)));
  expect(result.installed).toBe(true);
}

function requests(): ApprovalView[] {
  return events.flatMap((event) => (event.kind === "request" ? [event.approval] : []));
}

beforeEach(async () => {
  guard = new FakeGuard();
  events = [];
  await guard.approvals((event) => events.push(event));
});

it("offers the install of a host with no helper, with the reason and the action", async () => {
  const status = await guard.helperStatus("web");
  expect(status.broker).toEqual({ state: "none" });
  expect(status.helper).toMatchObject({
    state: "unavailable",
    code: "not-installed",
    action: "install",
  });
  expect(await offer()).toMatchObject({ sha256: SHA256, update: false, confirmName: null });
});

it("offers an update when an older helper is there, and keeps the older one", async () => {
  guard.setHost("web", { older: "0.4.0" });
  const status = await guard.helperStatus("web");
  expect(status.helper).toMatchObject({ code: "too-old", action: "update" });
  expect((await offer()).update).toBe(true);
});

it("records the consent before the first byte is written, and writes nothing without it", async () => {
  expect(guard.consents).toEqual([]);
  const result = await guard.installHelper(installRequest("web", await offer()));
  expect(result).toMatchObject({ installed: true, kind: "installed" });
  expect(guard.consents).toHaveLength(1);
  expect(guard.consents[0]).toMatchObject({ hostId: "web", sha256: SHA256, version: "0.5.0" });
  expect(guard.written).toEqual(["web"]);
  expect(guard.consentedBeforeWrite).toEqual([true]);
  expect((await guard.helperStatus("web")).helper.state).toBe("installed");
});

it("refuses an install that is not what the user saw, and writes and records nothing", async () => {
  const shown = await offer();
  const changes = [
    { sha256: "cd".repeat(32) },
    { version: "9.9.9" },
    { account: "0" },
    { path: "/tmp/x" },
    { policyRevision: "99" },
  ];
  const results = await Promise.all(
    changes.map((change) => guard.installHelper({ ...installRequest("web", shown), ...change })),
  );
  for (const result of results) {
    expect(result).toMatchObject({ installed: false, kind: "rejected" });
  }
  expect(guard.consents).toEqual([]);
  expect(guard.written).toEqual([]);
});

it("asks for the typed host name of a guarded host", async () => {
  guard.setHost("web", { confirmName: "web" });
  const shown = await offer();
  expect(shown.confirmName).toBe("web");
  const results = await Promise.all(
    [null, "db", "WEB"].map((typed) => guard.installHelper(installRequest("web", shown, typed))),
  );
  expect(results.map((result) => result.kind)).toEqual(["rejected", "rejected", "rejected"]);
  expect(guard.written).toEqual([]);
  expect((await guard.installHelper(installRequest("web", shown, "web"))).installed).toBe(true);
});

it("removes an upload whose checksum differs and reports it", async () => {
  guard.corruptNextUpload();
  const result = await guard.installHelper(installRequest("web", await offer()));
  expect(result).toMatchObject({ installed: false, kind: "corrupted" });
  expect(result.message).toContain("corrupted");
  expect(guard.written).toEqual([]);
  expect((await guard.helperStatus("web")).helper.state).toBe("unavailable");
  // The next install is clean.
  expect((await guard.installHelper(installRequest("web", await offer()))).installed).toBe(true);
});

it("reports a noexec home as unsupported with the reason", async () => {
  guard.setHost("web", { noExec: true });
  const result = await guard.installHelper(installRequest("web", await offer()));
  expect(result).toMatchObject({ installed: false, kind: "noExec" });
  expect(result.message).toContain("noexec");
  expect(guard.written).toEqual([]);
});

it("says on a Windows host that agents are unavailable on guarded hosts and why", async () => {
  guard.setHost("pc", { windows: true });
  const status = await guard.helperStatus("pc");
  expect(status.helper).toMatchObject({
    state: "unavailable",
    code: "windows-host",
    reason: WINDOWS_REASON,
    action: null,
    offer: null,
  });
  expect(WINDOWS_REASON).toContain("guarded Windows host");
  const result = await guard.installHelper({
    hostId: "pc",
    version: "0.5.0",
    sha256: SHA256,
    account: "1000",
    path: "/x",
    policyRevision: "1",
    confirmName: null,
  });
  expect(result).toMatchObject({ installed: false, kind: "rejected" });
  expect(guard.written).toEqual([]);
});

it("holds nothing without a live broker", async () => {
  expect(() => guard.hold("web", call)).toThrow("the broker is not live");
  await installed();
  expect(() => guard.hold("web", call)).toThrow("the broker is not live");
});

it("delivers a request once to each listener, and a late one hears what waits", async () => {
  await installed();
  guard.startBroker("web");
  const held = guard.hold("web", call);
  expect(requests()).toEqual([held]);
  const late: GuardApprovalEventView[] = [];
  await guard.approvals((event) => late.push(event));
  expect(late).toEqual([{ kind: "request", approval: held }]);
  guard.hold("web", call);
  expect(requests()).toHaveLength(2);
  expect(late).toHaveLength(2);
});

it("answers a call once and refuses a reply for an id that names nothing", async () => {
  await installed();
  guard.startBroker("web");
  const held = guard.hold("web", call);
  await Promise.all(
    [
      { ...replyTo(held, "allow"), id: "77" },
      { ...replyTo(held, "allow"), run: "999" },
      { ...replyTo(held, "allow"), hostId: "db" },
    ].map((unknown) => expect(guard.reply(unknown)).rejects.toMatchObject({ code: "not_found" })),
  );
  expect(guard.answers).toEqual([]);
  await expect(guard.reply({ ...replyTo(held, "allow"), revision: "2" })).rejects.toMatchObject({
    code: "not_allowed",
  });
  await guard.reply(replyTo(held, "deny"));
  expect(guard.answers).toHaveLength(1);
  await expect(guard.reply(replyTo(held, "deny"))).rejects.toMatchObject({ code: "not_found" });
  expect(events.at(-1)).toMatchObject({ kind: "withdrawn", reason: "answered" });
});

it("denies the held call on a policy change and tells the agent to ask again", async () => {
  await installed();
  guard.startBroker("web");
  const held = guard.hold("web", call);
  guard.changePolicy("web");
  expect(events.at(-1)).toEqual({
    kind: "withdrawn",
    hostId: "web",
    run: held.run,
    id: held.id,
    reason: "policy changed, ask again",
  });
  await expect(guard.reply(replyTo(held, "allow"))).rejects.toMatchObject({ code: "not_found" });
  expect(guard.answers).toEqual([]);
  // A call under the new revision carries it.
  const fresh = guard.hold("web", call);
  expect(fresh.revision).toBe("2");
});

it("withdraws every call when the channel closes and replays nothing on a new one", async () => {
  await installed();
  guard.startBroker("web");
  const held = guard.hold("web", call);
  guard.loseLink("web");
  expect(events.at(-1)).toMatchObject({ kind: "withdrawn", reason: "guard link lost" });
  expect(() => guard.hold("web", call)).toThrow("the broker is not live");
  await expect(guard.reply(replyTo(held, "allow"))).rejects.toMatchObject({ code: "not_found" });
  const before = requests().length;
  guard.startBroker("web");
  // The old call is not shown again, and its id names nothing on the new run.
  expect(requests()).toHaveLength(before);
  const late: GuardApprovalEventView[] = [];
  await guard.approvals((event) => late.push(event));
  expect(late).toEqual([]);
  await expect(guard.reply(replyTo(held, "allow"))).rejects.toMatchObject({ code: "not_found" });
  const fresh = guard.hold("web", call);
  expect(fresh.run).not.toBe(held.run);
});

it("holds at most 16 calls per host and caps the subscriptions", async () => {
  await installed();
  guard.startBroker("web");
  for (let n = 0; n < MAX_HELD; n += 1) guard.hold("web", call);
  expect(() => guard.hold("web", call)).toThrow("16 calls already wait");
  const streams = new FakeGuard();
  await Promise.all(Array.from({ length: MAX_STREAMS }, () => streams.approvals(() => undefined)));
  await expect(streams.approvals(() => undefined)).rejects.toMatchObject({
    code: "limit_reached",
  });
});

it("tells every listener when the backend drops the subscriptions", async () => {
  guard.dropListeners();
  expect(events.at(-1)).toEqual({ kind: "closed" });
  await installed();
  guard.startBroker("web");
  guard.hold("web", call);
  // The dropped listener hears nothing more.
  expect(events.filter((event) => event.kind === "request")).toHaveLength(0);
});
