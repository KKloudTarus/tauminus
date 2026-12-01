// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The appearance attributes on the root element, read from computed styles in
// a real engine, so a selector that matches nothing cannot pass.

import { type Page, expect, test } from "@playwright/test";

const sidebar = (page: Page) => page.getByRole("complementary", { name: "Hosts" });

async function openDialog(page: Page) {
  await sidebar(page).getByRole("button", { name: "New host" }).click();
  const dialog = page.getByRole("dialog", { name: "New host" });
  await expect(dialog).toBeVisible();
  return dialog;
}

test("reduced motion shortens the dialog animation and the field transition", async ({ page }) => {
  await page.goto("/");
  await page.evaluate(() => document.documentElement.setAttribute("data-motion", "reduced"));
  const dialog = await openDialog(page);
  const durations = await dialog.evaluate((panel) => {
    const field = panel.querySelector(".field");
    if (!field) throw new Error("the dialog has no field");
    return {
      panel: getComputedStyle(panel).animationDuration,
      field: getComputedStyle(field).transitionDuration.split(", "),
    };
  });
  expect(durations.panel).toBe("0.001s");
  expect(durations.field).toEqual(["0.001s", "0.001s"]);
});

test("motion keeps its default duration without the attribute", async ({ page }) => {
  await page.goto("/");
  const dialog = await openDialog(page);
  const panel = await dialog.evaluate((el) => getComputedStyle(el).animationDuration);
  expect(panel).toBe("0.18s");
});

test("density and size change the rendered control", async ({ page }) => {
  await page.goto("/");
  const dialog = await openDialog(page);
  const save = dialog.getByRole("button", { name: "Save" });
  const height = () => save.evaluate((el) => el.getBoundingClientRect().height);
  const base = await height();
  await page.evaluate(() => document.documentElement.setAttribute("data-density", "comfortable"));
  expect(await height()).toBeGreaterThan(base);
  await page.evaluate(() => document.documentElement.setAttribute("data-density", "compact"));
  expect(await height()).toBeLessThan(base);
  const root = () => page.evaluate(() => getComputedStyle(document.documentElement).fontSize);
  expect(await root()).toBe("16px");
  await page.evaluate(() => document.documentElement.setAttribute("data-ui-size", "large"));
  expect(await root()).toBe("17px");
});

test("Tailwind transition utilities follow the motion setting", async ({ page }) => {
  await page.goto("/");
  const duration = () =>
    page.evaluate(() => {
      const probe = document.createElement("div");
      probe.className = "transition-transform";
      document.body.append(probe);
      const value = getComputedStyle(probe).transitionDuration;
      probe.remove();
      return value;
    });
  expect(await duration()).toBe("0.12s");
  await page.evaluate(() => document.documentElement.setAttribute("data-motion", "reduced"));
  expect(await duration()).toBe("0.001s");
});
