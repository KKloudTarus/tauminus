// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The primitives in the app's real stylesheet and a real window, on the
// gallery page (design-gallery.html, dev server only). Reduced motion uses
// the real media query, which a Vitest component test cannot switch.

import { type Page, expect, test } from "@playwright/test";

const GALLERY = "/design-gallery.html";

/** Infinite animations running anywhere in the document, with the properties they change. */
async function repeating(page: Page) {
  return page.evaluate(() =>
    document
      .getAnimations()
      .filter((a) => a.effect?.getTiming().iterations === Infinity)
      .map((a) => {
        const keyframes = a.effect instanceof KeyframeEffect ? a.effect.getKeyframes() : [];
        const skip = new Set(["offset", "easing", "composite", "computedOffset"]);
        return {
          name: a instanceof CSSAnimation ? a.animationName : "",
          props: [...new Set(keyframes.flatMap((k) => Object.keys(k).filter((p) => !skip.has(p))))],
        };
      }),
  );
}

test("the busy spinner is the only repeating animation, turns by transform and is 16 px or less", async ({
  page,
}) => {
  await page.goto(GALLERY);
  const found = await repeating(page);
  expect(found.length).toBeGreaterThanOrEqual(2);
  for (const animation of found) {
    expect(animation.name).toBe("tm-spin");
    expect(animation.props).toEqual(["transform"]);
  }
  // The wrapper is measured: the arc inside is turning, so its own box swells.
  const box = await page
    .getByRole("button", { name: "Saving" })
    .locator(".tm-spinner")
    .boundingBox();
  expect(box?.width).toBeLessThanOrEqual(16);
  expect(box?.height).toBeLessThanOrEqual(16);
  await expect(page.getByRole("button", { name: "Saving" })).toHaveAttribute("aria-busy", "true");
  await expect(page.getByRole("button", { name: "Saving" })).toContainText("Saving");
});

test("under prefers-reduced-motion the spinner stops, a static mark shows and the text is the same", async ({
  page,
}) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await page.goto(GALLERY);
  expect(await repeating(page)).toEqual([]);
  const button = page.getByRole("button", { name: "Saving" });
  await expect(button.locator(".tm-spinner-arc")).toBeHidden();
  await expect(button.locator(".tm-spinner-mark")).toBeVisible();
  await expect(button).toContainText("Saving");
  const pill = page.locator(".tm-pill-busy");
  await expect(pill.locator(".tm-spinner-mark")).toBeVisible();
  await expect(pill).toContainText("Saving");
});

test("data-motion=reduced does the same without the media query", async ({ page }) => {
  await page.goto(GALLERY);
  await page.evaluate(() => document.documentElement.setAttribute("data-motion", "reduced"));
  expect(await repeating(page)).toEqual([]);
  await expect(
    page.getByRole("button", { name: "Saving" }).locator(".tm-spinner-mark"),
  ).toBeVisible();
});

for (const [size, width] of [
  ["sm", 440],
  ["md", 540],
  ["lg", 900],
  ["palette", 600],
] as const) {
  test(`Dialog ${size} is ${width} px wide`, async ({ page }) => {
    await page.goto(GALLERY);
    await page.getByRole("button", { name: `Open ${size}` }).click();
    const dialog = page.getByRole("dialog", { name: `Dialog ${size}` });
    await expect(dialog).toBeVisible();
    const box = await dialog.boundingBox();
    expect(Math.round(box?.width ?? 0)).toBe(width);
    await expect(page.getByLabel("Name", { exact: true })).toBeFocused();
  });
}

test("Dialog keeps focus, asks before discarding and returns focus to the opener", async ({
  page,
}) => {
  await page.goto(GALLERY);
  const opener = page.getByRole("button", { name: "Open md" });
  await opener.click();
  await page.getByLabel("Name", { exact: true }).fill("web-1");
  await page.keyboard.press("Escape");
  await expect(page.getByRole("button", { name: "Keep editing" })).toBeFocused();
  await page.getByRole("button", { name: "Keep editing" }).click();
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("web-1");
  await page.mouse.click(4, 4);
  await expect(page.getByRole("button", { name: "Discard" })).toBeVisible();
  await page.getByRole("button", { name: "Discard" }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(opener).toBeFocused();
});

test("a tooltip waits 350 ms on hover, shows a disabled control's reason, and shows at once on focus", async ({
  page,
}) => {
  await page.goto(GALLERY);
  const upload = page.getByRole("button", { name: /Upload/ });
  const started = Date.now();
  await upload.hover();
  const tip = page.getByRole("tooltip");
  await expect(tip).toBeVisible();
  expect(Date.now() - started).toBeGreaterThanOrEqual(340);
  await expect(tip).toHaveText("Upload. Connect the host first");
  await page.mouse.move(600, 600);
  await expect(tip).toHaveCount(0);
  await page.getByRole("button", { name: "More actions" }).focus();
  await page.keyboard.press("Shift+Tab");
  await page.keyboard.press("Tab");
  await expect(page.getByRole("tooltip")).toContainText("More actions");
  await expect(page.getByRole("tooltip")).toContainText("Ctrl+M");
});

test("Menu opens at the pointer and stays 8 px inside the window", async ({ page }) => {
  await page.goto(GALLERY);
  const row = page.getByTestId("row");
  await row.click({ button: "right", position: { x: 20, y: 10 } });
  const menu = page.getByRole("menu", { name: "dev-box actions" });
  await expect(menu).toBeVisible();
  await page.keyboard.press("Escape");
  await expect(row).toBeFocused();
  const view = page.viewportSize() ?? { width: 0, height: 0 };
  await page.evaluate(
    ({ x, y }) =>
      document.querySelector('[data-testid="row"]')?.dispatchEvent(
        new MouseEvent("contextmenu", {
          bubbles: true,
          cancelable: true,
          clientX: x,
          clientY: y,
        }),
      ),
    { x: view.width - 2, y: view.height - 2 },
  );
  await expect(menu).toBeVisible();
  await page.waitForTimeout(250);
  const box = await menu.boundingBox();
  expect((box?.x ?? 0) + (box?.width ?? 0)).toBeLessThanOrEqual(view.width - 8);
  expect((box?.y ?? 0) + (box?.height ?? 0)).toBeLessThanOrEqual(view.height - 8);
  await expect(page.getByRole("menuitem", { name: /New terminal/ })).toContainText(
    "dev-box is disconnected",
  );
});

test("Select works by keyboard in the app stylesheet", async ({ page }) => {
  await page.goto(GALLERY);
  const select = page.getByRole("button", { name: "Role" });
  await select.focus();
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Enter");
  await expect(select).toContainText("Admin");
  await page.keyboard.press("ArrowDown");
  await page.keyboard.press("Escape");
  await expect(select).toContainText("Admin");
  await expect(page.getByRole("listbox")).toHaveCount(0);
});

/** Switches the root class and returns the Plain button's text color, after toggling the switch. */
async function paint(page: Page, theme: "light" | "dark"): Promise<string> {
  await page.evaluate((t) => {
    document.documentElement.classList.remove("light", "dark");
    document.documentElement.classList.add(t);
  }, theme);
  const sw = page.getByRole("switch", { name: "Reconnect on start" });
  await sw.click();
  await expect(sw).toHaveAttribute("aria-checked", "true");
  await sw.click();
  await expect(sw).toHaveAttribute("aria-checked", "false");
  return page.getByRole("button", { name: "Plain" }).evaluate((el) => getComputedStyle(el).color);
}

test("both themes paint the primitives from tokens", async ({ page }) => {
  await page.goto(GALLERY);
  const light = await paint(page, "light");
  const dark = await paint(page, "dark");
  expect(light).not.toBe(dark);
});
