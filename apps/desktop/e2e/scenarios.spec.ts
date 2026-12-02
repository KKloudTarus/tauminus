// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Every scenario in `scenarios.ts` boots the app into the state it names,
// without a request to anything but the dev server, and is listed in the README.

import { readFileSync } from "node:fs";

import { expect, test } from "./fixtures.ts";
import { SCENARIOS, SCENARIO_NAMES } from "./scenarios.ts";

for (const name of SCENARIO_NAMES) {
  test.describe(name, () => {
    test.use({ scenario: name });

    test("boots into its state without a network call", async ({ page, app }) => {
      const outside: string[] = [];
      page.on("request", (request) => {
        const { protocol, hostname } = new URL(request.url());
        if (protocol.startsWith("http") && hostname !== "localhost") outside.push(request.url());
      });
      await app.open();
      await SCENARIOS[name].verify(app);
      expect(outside).toEqual([]);
    });
  });
}

test("the README lists every scenario", () => {
  const readme = readFileSync(new URL("README.md", import.meta.url), "utf8");
  for (const name of SCENARIO_NAMES) expect(readme, name).toContain(`\`${name}\``);
});
