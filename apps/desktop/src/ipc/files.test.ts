// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";
import { withFileAccess, type FilesClient } from "./files.ts";
import { fakeFiles } from "./fake-files.ts";

const requests = [{ session: null, paths: ["/notes"], access: "read" as const }];

describe("transfer plan release", () => {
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
      expect(releases).toBe(2);
      expect(active).toBe(false);
    },
  );

  it("preserves the action error when cleanup is unavailable", async () => {
    const client = fakeFiles();
    const authorize = vi.fn<NonNullable<FilesClient["authorize"]>>(async (_session, paths) => {
      if (!paths.length) throw new Error("release unavailable");
      return 17;
    });
    client.authorize = authorize;
    const failure = new Error("destination unavailable");
    const enqueue = vi.fn<() => Promise<number>>().mockRejectedValue(failure);
    await expect(withFileAccess(client, requests, enqueue)).rejects.toBe(failure);
    expect(enqueue).toHaveBeenCalledOnce();
    expect(authorize).toHaveBeenCalledTimes(3);
  });
});
