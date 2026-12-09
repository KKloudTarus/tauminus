// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { readFileSync } from "node:fs";
import { expect, test } from "@playwright/test";

test.use({ hasTouch: true });

test("a tap picks a button without activating it, and the next tap reaches the page", async ({
  page,
}) => {
  const [hook, collector] = ["design-input.js", "design-pick.js"].map((file) =>
    readFileSync(new URL("../src-tauri/src/preview/" + file, import.meta.url), "utf8"),
  );
  if (!hook || !collector) throw new Error("Missing picker fixture scripts");
  await page.addInitScript({ content: hook });
  const url = "http://127.0.0.1:29350/pick";
  await page.route(url, (r) =>
    r.fulfill({
      contentType: "text/html",
      body: `<button>Inspect control</button><output></output><script>
      const log = document.querySelector("output");
      for (const type of ["touchstart","touchend","pointerdown","click"]) {
        window.addEventListener(type, () => { log.textContent += type + " "; }, true);
      }
    </script>`,
    }),
  );
  await page.goto(url);
  const button = page.getByRole("button", { name: "Inspect control" });
  const picked = page.evaluate<string>(
    "(() => {" + collector + "\nreturn pickDesignElement(location.origin);})()",
  );
  await page.waitForFunction("typeof globalThis.cancelDesignPick === 'function'");
  await button.tap();
  expect(await picked).toContain("Inspect control");
  const events = page.getByRole("status");
  await expect(events).toHaveText("");
  await button.tap();
  await expect
    .poll(async () => ((await events.textContent()) ?? "").trim().split(/\s+/).toSorted())
    .toEqual(["click", "pointerdown", "touchend", "touchstart"]);
});
