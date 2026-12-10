// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import {
  ShareStore,
  TEAM,
  inviteMatches,
  newShare,
  resolveInvitee,
  shareAct,
  shareLine,
  shareMark,
  sharingStatus,
} from "./share.ts";

describe("share", () => {
  it("finds team members by name or email with accents ignored", () => {
    expect(inviteMatches("thao", TEAM, []).map((m) => m.name)).toEqual(["Thảo"]);
    expect(inviteMatches("TRAN", TEAM, []).map((m) => m.name)).toEqual(["Minh"]);
    expect(inviteMatches("", TEAM, ["Linh"]).map((m) => m.name)).toEqual(["Minh", "Quang", "Thảo"]);
  });

  it("refuses an email outside the team, a name taken twice and a name that matches none", () => {
    expect(resolveInvitee("someone@else.org", TEAM, [])).toEqual({
      error: "Not on this team. Send them the link instead.",
    });
    expect(resolveInvitee("Linh", TEAM, ["Linh"])).toEqual({ error: "Linh is already invited" });
    expect(resolveInvitee("zz", TEAM, [])).toEqual({ error: "No team member matches “zz”" });
    expect(resolveInvitee("  ", TEAM, [])).toBeNull();
    expect(resolveInvitee("quang@example.com", TEAM, [])).toEqual({ member: TEAM[2] });
  });

  it("hands control over on a request and takes it back", () => {
    let s = shareAct(newShare("pane-1"), { t: "invite", name: "Linh", role: "control" });
    expect(shareLine(s)).toBe("Linh is viewing");
    s = shareAct(s, { t: "request", name: "Linh" });
    expect(shareMark([s])).toEqual({
      viewers: 1,
      pending: true,
      tip: "Linh is viewing. Linh requested control.",
    });
    s = shareAct(s, { t: "allow", name: "Linh" });
    expect(s.controller).toBe("Linh");
    expect(shareLine(s)).toBe("Linh has control");
    s = shareAct(s, { t: "take-back" });
    s = shareAct(s, { t: "end" });
    expect(s.active).toBe(false);
    expect(s.ended).toBe("Sharing ended. 1 participant disconnected");
    expect(shareMark([s])).toBeNull();
  });

  it("keeps the shares of a window and counts the live ones", () => {
    const store = new ShareStore();
    let calls = 0;
    store.subscribe(() => calls++);
    store.start("pane-1", { scope: "start", linkExpiry: "7d" });
    store.start("pane-2", { scope: "now", linkExpiry: "1h" });
    expect(store.get("pane-1")).toMatchObject({ scope: "start", linkExpiry: "7d", active: true });
    store.act("pane-2", { t: "end" });
    expect(store.active()).toEqual(["pane-1"]);
    expect(sharingStatus(store.active().length)).toBe("Sharing 1 session");
    expect(calls).toBe(3);
  });
});
