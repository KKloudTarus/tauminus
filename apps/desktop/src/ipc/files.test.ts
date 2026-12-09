// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { tauriFiles, withFileAccess, type FilesClient } from "./files.ts";
import { fakeFiles } from "./fake-files.ts";
import { commands } from "./bindings.ts";

const requests = [{ session: null, paths: ["/notes"], access: "read" as const }];

describe("transfer plan release", () => {
  beforeEach(() => {
    vi.useFakeTimers();
  });
  afterEach(() => {
    vi.useRealTimers();
  });

  it.each(["before", "after"] as const)(
    "preserves the queued job when release loses its reply %s application",
    async (when) => {
      const client = fakeFiles();
      let active = false;
      let releases = 0;
      client.authorize = vi.fn<NonNullable<FilesClient["authorize"]>>(async (_session, paths) => {
        if (paths.length) active = true;
        else {
          releases++;
          if (releases === 1 && when === "before") throw new Error("release unavailable");
          active = false;
          if (releases === 1) throw new Error("release reply lost");
        }
        return 17;
      });
      const enqueue = vi.fn<() => Promise<number>>().mockResolvedValue(42);
      await expect(withFileAccess(client, requests, enqueue)).resolves.toBe(42);
      expect(enqueue).toHaveBeenCalledOnce();
      await vi.advanceTimersByTimeAsync(1000);
      expect(releases).toBe(2);
      expect(active).toBe(false);
    },
  );

  it.each(["success", "error"])(
    "retires the plan after two pre-dispatch failures and preserves the original %s",
    async (outcome) => {
      const client = fakeFiles();
      const live = new Set<number>();
      const lookup = (id: number) => {
        if (!live.has(id)) throw new Error("This transfer selection has ended");
        return id;
      };
      let releases = 0;
      const authorize = vi.fn<NonNullable<FilesClient["authorize"]>>(
        async (_session, paths, _access, plan) => {
          if (paths.length) {
            live.add(17);
            return 17;
          }
          if (++releases <= 2) throw new Error("release unavailable");
          live.delete(plan!);
          return plan!;
        },
      );
      client.authorize = authorize;
      const failure = new Error("destination unavailable");
      const enqueue = vi.fn<() => Promise<number>>();
      if (outcome === "success") enqueue.mockResolvedValue(42);
      else enqueue.mockRejectedValue(failure);
      const action = withFileAccess(client, requests, enqueue);
      const result = await action.catch((error: unknown) => error);
      expect(result).toBe(outcome === "success" ? 42 : failure);
      expect(lookup(17)).toBe(17);
      await vi.advanceTimersByTimeAsync(1000);
      expect(releases).toBe(2);
      expect(live.has(17)).toBe(true);
      await vi.advanceTimersByTimeAsync(2000);
      expect(() => lookup(17)).toThrow("This transfer selection has ended");
      expect(enqueue).toHaveBeenCalledOnce();
      expect(releases).toBe(3);
      expect(vi.getTimerCount()).toBe(0);
    },
  );

  it("bounds pending releases and admits fresh work once their replies arrive", async () => {
    const client = fakeFiles();
    let next = 0;
    const releases: (() => void)[] = [];
    client.authorize = async (_session, paths, _access, plan) => {
      if (paths.length) return ++next;
      return new Promise<number>((resolve) => releases.push(() => resolve(plan!)));
    };
    const enqueue = vi.fn<() => Promise<number>>().mockResolvedValue(42);
    await Promise.all(Array.from({ length: 64 }, () => withFileAccess(client, requests, enqueue)));
    await expect(withFileAccess(client, requests, enqueue)).rejects.toMatchObject({
      code: "limit_reached",
    });
    expect(next).toBe(64);
    expect(enqueue).toHaveBeenCalledTimes(64);
    for (const release of releases.splice(0)) release();
    await vi.advanceTimersByTimeAsync(0);
    await expect(withFileAccess(client, requests, enqueue)).resolves.toBe(42);
    releases[0]!();
  });
});

it("retires a plan and reports an unconfirmed transfer when its receipt stays unavailable", async () => {
  vi.useFakeTimers();
  try {
    const authorize = vi
      .spyOn(commands, "transferAuthorize")
      .mockResolvedValue({ status: "ok", data: 17 });
    const queued = vi.spyOn(commands, "transferLocal").mockResolvedValue({
      status: "error",
      error: { code: "unconfirmed", message: "Lost native response" },
    });
    const receipt = vi
      .spyOn(commands, "transferReceipt")
      .mockResolvedValue({ status: "ok", data: null });
    const outcome = tauriFiles.localCopy("/notes", "/dest").catch((cause: unknown) => cause);
    await vi.advanceTimersByTimeAsync(1500);
    expect(await outcome).toMatchObject({
      code: "unconfirmed",
      message: expect.stringContaining("transfer queue"),
    });
    expect(queued).toHaveBeenCalledOnce();
    expect(receipt.mock.calls.map((call) => call[2])).toEqual([false, false, false, true]);
    expect(authorize.mock.calls.at(-1)).toEqual([null, [], "read", 17]);
  } finally {
    vi.restoreAllMocks();
    vi.useRealTimers();
  }
});
