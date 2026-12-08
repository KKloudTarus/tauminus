// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { beforeEach, expect, it, onTestFinished, vi } from "vitest";

import { type AgentRowView, type AgentStartView, applyAgentEvent } from "./agents.ts";
import {
  connectFakeQuestion,
  FakeAgents,
  fakeAgents,
  HOOKS_TRACKED,
  MAX_ATTACHED,
  NOTHING_TRACKED,
} from "./fake-agents.ts";
import type { SeedAgentQuestion } from "./fake-seed.ts";

const request: AgentStartView = {
  hostId: "web",
  cli: "claude-code",
  args: [],
  projectId: "shop",
  folder: "/srv/shop",
  executable: null,
};

let agents: FakeAgents;
let rows: Map<string, AgentRowView>;

function seedPhoneQuestion(): SeedAgentQuestion {
  const key = { hostId: "phone", instance: "tmux:1:1", runtimeId: "$20" };
  const question: SeedAgentQuestion = {
    key,
    cli: "codex",
    pane: 20,
    project: "demo",
    text: "Publish?",
    keys: [["y", "Publish"]],
  };
  fakeAgents.restore(key, question.cli, question.pane);
  onTestFinished(() => fakeAgents.remove(key));
  fakeAgents.report(key, { activity: "needsInput" });
  return question;
}

it("acknowledges the offered answer only on its current fixture stream after the write succeeds", async () => {
  const question = seedPhoneQuestion();
  const { key } = question;
  const oldWrite = vi.fn<(input: string) => Promise<void>>().mockResolvedValue(undefined);
  const write = vi.fn<(input: string) => Promise<void>>().mockResolvedValue(undefined);
  const output = vi.fn<(bytes: Uint8Array) => void>();
  const retired = connectFakeQuestion(question, { id: 1, write: oldWrite }, output);
  const answer = connectFakeQuestion(question, { id: 2, write }, output);

  await expect(retired(key, "1", "y")).rejects.toMatchObject({ code: "not_allowed" });
  await expect(answer({ ...key, runtimeId: "$21" }, "1", "y")).rejects.toMatchObject({
    code: "not_allowed",
  });
  await expect(answer(key, "0", "y")).rejects.toMatchObject({ code: "not_allowed" });
  await expect(answer(key, "1", "n")).rejects.toMatchObject({ code: "not_allowed" });
  expect(oldWrite).not.toHaveBeenCalled();
  expect(write).not.toHaveBeenCalled();

  write.mockRejectedValueOnce(new Error("stream closed"));
  await expect(answer(key, "1", "y")).rejects.toThrow("stream closed");
  expect(output).not.toHaveBeenCalled();
  const delivered = answer(key, "1", "y");
  await expect(answer(key, "1", "y")).rejects.toMatchObject({ code: "not_allowed" });
  await delivered;
  await expect(answer(key, "1", "y")).rejects.toMatchObject({ code: "not_allowed" });
  expect(write.mock.calls).toEqual([["y"], ["y"]]);
  expect(output).toHaveBeenCalledExactlyOnceWith(
    new TextEncoder().encode("\r\nAnswer received: Publish\r\n"),
  );
});

it("preserves a lost link before attach and while an accepted answer is in flight", async () => {
  const question = seedPhoneQuestion();
  const { key } = question;
  const row = () =>
    fakeAgents
      .rows()
      .find((agent) => agent.key.runtimeId === key.runtimeId && agent.key.hostId === key.hostId);
  const output = vi.fn<(bytes: Uint8Array) => void>();
  let release: (() => void) | undefined;
  const pending = new Promise<void>((resolve) => {
    release = resolve;
  });
  const write = vi.fn<(input: string) => Promise<void>>().mockReturnValue(pending);
  fakeAgents.loseLink(key.hostId);
  const stale = connectFakeQuestion(question, { id: 1, write }, output);
  await expect(stale(key, "1", "y")).rejects.toMatchObject({ code: "not_allowed" });
  expect(row()).toMatchObject({ activity: "needsInput", stale: true });
  expect(write).not.toHaveBeenCalled();

  fakeAgents.report(key, { activity: "needsInput" });
  const answer = connectFakeQuestion(question, { id: 2, write }, output);
  const sent = answer(key, "1", "y");
  fakeAgents.loseLink(key.hostId);
  release?.();
  await sent;
  expect(write).toHaveBeenCalledExactlyOnceWith("y");
  expect(row()).toMatchObject({ activity: "needsInput", stale: true, answers: { session: "2" } });
  expect(output).not.toHaveBeenCalled();
});

beforeEach(async () => {
  agents = new FakeAgents();
  rows = new Map();
  await agents.list((event) => {
    rows = applyAgentEvent(rows, event);
  });
});

it("keeps two sessions of one agent in one project as two rows", async () => {
  agents.trackHooks("web");
  const first = await agents.start(request);
  const second = await agents.start(request);
  expect(first).not.toEqual(second);
  expect(rows.size).toBe(2);
  expect([...rows.values()].map((row) => row.activity)).toEqual(["starting", "starting"]);
});

it("marks a host's rows stale on a lost link and removes none", async () => {
  const web = await agents.start(request);
  const db = await agents.start({ ...request, hostId: "db" });
  agents.loseLink("web");
  expect(rows.size).toBe(2);
  const stale = Object.fromEntries([...rows.values()].map((row) => [row.key.hostId, row.stale]));
  expect(stale).toEqual({ web: true, db: false });
  agents.report(web, { activity: "idle" });
  agents.detach(db);
  expect(rows.size).toBe(2);
  expect([...rows.values()].map((row) => row.stale)).toEqual([false, true]);
});

it("lists a session as Unknown where nothing reports status, and says so", async () => {
  await agents.start(request);
  const [row] = rows.values();
  expect(row?.activity).toBe("unknown");
  expect(row?.tracked).toBe(NOTHING_TRACKED);
  agents.trackHooks("web");
  expect([...rows.values()][0]?.tracked).toBe(HOOKS_TRACKED);
});

it("refuses the 65th attached stream with the cap while detached rows are unlimited", async () => {
  const keys = await Promise.all(
    Array.from({ length: MAX_ATTACHED + 10 }, () => agents.start(request)),
  );
  for (const key of keys.slice(0, MAX_ATTACHED)) agents.attach(key);
  const next = keys[MAX_ATTACHED];
  if (!next) throw new Error("a key past the cap");
  expect(() => {
    agents.attach(next);
  }).toThrow(expect.objectContaining({ code: "limit_reached" }));
  expect(rows.size).toBe(MAX_ATTACHED + 10);
});

it("sends nothing more to a listener that stopped", async () => {
  let events = 0;
  const stop = await agents.list(() => {
    events += 1;
  });
  await agents.start(request);
  stop();
  await agents.start(request);
  expect(events).toBe(2);
  expect(rows.size).toBe(2);
});

it("resumes only a session with a conversation, in a new row", async () => {
  const key = await agents.start(request);
  await expect(agents.resume(key)).rejects.toMatchObject({ code: "not_allowed" });
  agents.report(key, { conversation: "c0ffee" });
  const resumed = await agents.resume(key);
  expect(rows.size).toBe(2);
  expect([...rows.values()].find((row) => row.key.runtimeId === resumed.runtimeId)).toMatchObject({
    conversation: "c0ffee",
    projectId: "shop",
  });
});
