// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import { fakeSettings } from "@/ipc/fake-settings.ts";
import type { SettingsClient } from "@/ipc/settings.ts";

import { SettingsStorage, migrateLegacyKeys, openSettingsStorage } from "./settings-storage.ts";

function memory(initial: Record<string, string> = {}): Storage {
  const data = new Map(Object.entries(initial));
  return {
    get length() {
      return data.size;
    },
    key: (i: number) => [...data.keys()][i] ?? null,
    getItem: (k: string) => data.get(k) ?? null,
    setItem: (k: string, v: string) => void data.set(k, v),
    removeItem: (k: string) => void data.delete(k),
    clear: () => data.clear(),
  };
}

const LEGACY = {
  "tauminus.theme": "dark",
  "tauminus.keymap": '{"tab.new":"Ctrl+T"}',
  "tauminus.sidebar": "0",
  "tauminus.updates.auto": "0",
  "tauminus.updates.last": "1700000000000",
  "tauminus.vault.idleMinutes": "30",
};

const left = (s: Storage) => Object.keys(LEGACY).filter((k) => s.getItem(k) !== null);

describe("legacy key migration", () => {
  it("leaves no legacy key in storage and keeps every value", async () => {
    const base = memory({ ...LEGACY, "tauminus.workspaces": "{}" });
    const client = fakeSettings();
    const storage = await openSettingsStorage(base, client);
    expect(left(base)).toEqual([]);
    // Not a setting: untouched.
    expect(base.getItem("tauminus.workspaces")).toBe("{}");
    for (const [key, text] of Object.entries(LEGACY)) expect(storage?.getItem(key)).toBe(text);
  });

  it("is idempotent when the keys survive a stop before deletion", async () => {
    const client = fakeSettings();
    const first = await migrateLegacyKeys(memory(LEGACY), client);
    // The keys are back, as if the webview stopped before it removed them.
    const base = memory(LEGACY);
    await client.set("appearance.theme", "light");
    const second = await migrateLegacyKeys(base, client);
    expect(second).toEqual(first);
    expect(left(base)).toEqual([]);
    const storage = new SettingsStorage(base, client, await client.list());
    expect(storage.getItem("tauminus.theme")).toBe("light");
  });

  it("keeps and reports a legacy value that changed after the import", async () => {
    const client = fakeSettings();
    await migrateLegacyKeys(memory(LEGACY), client);
    const base = memory({ ...LEGACY, "tauminus.theme": "light" });
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    const report = await migrateLegacyKeys(base, client);
    expect(report.kept.map((k) => k.key)).toEqual(["tauminus.theme"]);
    expect(base.getItem("tauminus.theme")).toBe("light");
    expect(left(base)).toEqual(["tauminus.theme"]);
    const storage = new SettingsStorage(base, client, await client.list());
    expect(storage.getItem("tauminus.theme")).toBe("dark");
    expect(warn).toHaveBeenCalled();
    warn.mockRestore();
  });

  it("deletes nothing when the backend fails", async () => {
    const base = memory(LEGACY);
    const client: SettingsClient = {
      ...fakeSettings(),
      importLegacy: () => Promise.reject(new Error("store failed")),
    };
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    expect(await openSettingsStorage(base, client)).toBe(base);
    expect(left(base)).toHaveLength(6);
    warn.mockRestore();
  });
});

describe("settings storage", () => {
  it("reads a default as absent and writes through to the store", async () => {
    const base = memory();
    const client = fakeSettings();
    const storage = new SettingsStorage(base, client, await client.list());
    expect(storage.getItem("tauminus.sidebar")).toBeNull();
    storage.setItem("tauminus.sidebar", "0");
    expect(storage.getItem("tauminus.sidebar")).toBe("0");
    await Promise.resolve();
    const view = (await client.list()).find((v) => v.id === "layout.sidebarOpen");
    expect(view?.value).toEqual({ bool: false });
    expect(base.getItem("tauminus.sidebar")).toBeNull();
  });

  it("passes other keys to the browser storage and ignores a value that does not fit", async () => {
    const base = memory();
    const client = fakeSettings();
    const storage = new SettingsStorage(base, client, await client.list());
    storage.setItem("tauminus.workspaces", "x");
    expect(base.getItem("tauminus.workspaces")).toBe("x");
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    storage.setItem("tauminus.theme", "purple");
    expect(storage.getItem("tauminus.theme")).toBeNull();
    warn.mockRestore();
  });

  it("falls back to what it knew when the backend refuses a write", async () => {
    const client: SettingsClient = {
      ...fakeSettings(),
      set: () => Promise.reject(new Error("no")),
    };
    const storage = new SettingsStorage(memory(), client, await client.list());
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    storage.setItem("tauminus.theme", "dark");
    expect(storage.getItem("tauminus.theme")).toBe("dark");
    await new Promise((r) => setTimeout(r, 0));
    expect(storage.getItem("tauminus.theme")).toBeNull();
    warn.mockRestore();
  });
});
