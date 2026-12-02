// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { E2E_SEED_KEY, type FakeHostsSeed, e2eHostsSeed, fakeHosts } from "./fake-hosts.ts";

const SEED: FakeHostsSeed = {
  groups: [{ name: "Production" }, { name: "Blue", parent: "Production" }],
  hosts: [
    {
      label: "prod-web",
      address: "prod-web-1.internal",
      user: "deploy",
      group: "Blue",
      tags: ["Prod"],
    },
    { label: "pi-lab", address: "192.168.1.42" },
  ],
};

/** A storage that holds `text` under the seed's key, or nothing. */
function storing(text: string | null): Pick<Storage, "getItem"> {
  return { getItem: (key) => (key === E2E_SEED_KEY ? text : null) };
}

describe("fakeHosts seed", () => {
  it("starts empty without a seed", async () => {
    const view = await fakeHosts().list();
    expect(view.groups).toEqual([]);
    expect(view.hosts).toEqual([]);
  });

  it("starts with the seeded groups, a group under its parent and a host in its group", async () => {
    const view = await fakeHosts(SEED).list();
    const production = view.groups.find((g) => g.name === "Production");
    const blue = view.groups.find((g) => g.name === "Blue");
    expect(production?.parent).toBeNull();
    expect(blue?.parent).toBe(production?.id);
    const web = view.hosts.find((h) => h.label === "prod-web");
    expect(web?.group).toBe(blue?.id);
    expect(web?.target?.destination).toMatchObject({ user: "deploy", host: "prod-web-1.internal" });
    expect(web?.tags).toEqual(["prod"]);
    // The prod tag turns the guard on, as for a host saved in the editor.
    expect(web?.guarded).toBe(true);
    expect(view.hosts.find((h) => h.label === "pi-lab")?.group).toBeNull();
  });

  it("keeps a seeded host editable like any other", async () => {
    const client = fakeHosts(SEED);
    const before = await client.list();
    const web = before.hosts.find((h) => h.label === "prod-web");
    expect(web).toBeDefined();
    const after = await client.deleteHost(web?.id ?? "");
    expect(after.hosts.map((h) => h.label)).toEqual(["pi-lab"]);
  });
});

describe("e2eHostsSeed", () => {
  it("reads the hosts a test left in storage", () => {
    expect(e2eHostsSeed(storing(JSON.stringify({ hosts: SEED })))).toEqual(SEED);
  });

  it("is undefined when nothing was seeded", () => {
    expect(e2eHostsSeed(storing(null))).toBeUndefined();
  });

  it.each([
    "not json",
    "null",
    "[]",
    "{}",
    '{"projects":{}}',
    '{"hosts":5}',
    '{"hosts":{"hosts":"web"}}',
  ])("is undefined for %s", (text) => {
    expect(e2eHostsSeed(storing(text))).toBeUndefined();
  });
});
