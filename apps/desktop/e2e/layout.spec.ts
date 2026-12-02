// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Layout across window sizes: the frame's three modes, the phone drawer,
// dialogs that fit the window, touch target sizes, and the theme switch.

import { expect, test } from "./fixtures.ts";
import { VIEWPORTS } from "./pages/frame.ts";

const PROMPT_HOST = /^prompt alice@prompt\.test/;

test.describe("the frame's modes", () => {
  // The frame docks the sidebar at 256 + 520 px and the Inspector at 320 more.
  test("follow the width of the window", async ({ app }) => {
    await app.open();
    for (const [width, mode] of [
      [1200, "wide"],
      [1096, "wide"],
      [1095, "medium"],
      [776, "medium"],
      [775, "narrow"],
      [390, "narrow"],
    ] as const) {
      // oxlint-disable-next-line no-await-in-loop -- each width settles before the next
      await app.page.setViewportSize({ width, height: VIEWPORTS.wide.height });
      // oxlint-disable-next-line no-await-in-loop -- each width settles before the next
      await expect(app.frame.root, `${width} px`).toHaveAttribute("data-frame-mode", mode);
    }
  });

  test("dock the sidebar when it fits and open it as a sheet when it does not", async ({ app }) => {
    for (const mode of ["wide", "medium"] as const) {
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await app.frame.resize(mode);
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await app.open();
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await expect(app.frame.sidebar, mode).toBeVisible();
      // oxlint-disable-next-line no-await-in-loop -- one window size at a time
      await expect(app.frame.sidebarSheet, mode).toHaveCount(0);
    }
    await app.frame.resize("narrow");
    await expect(app.frame.sidebar).toHaveCount(0);
    await app.frame.sidebarToggle.click();
    await expect(app.frame.sidebarSheet).toBeVisible();
  });
});

test.describe("on a phone", () => {
  test.use({ viewport: VIEWPORTS.narrow });

  test.beforeEach(async ({ app }) => {
    await app.open();
  });

  test("stacks a host key prompt that sits in half a phone", async ({ app, page }) => {
    await app.frame.sidebarToggle.click();
    await app.hosts.importConfig();
    await app.hosts.host(PROMPT_HOST).click();
    await app.dialogs.signIn("alice", "prompt.test");
    await expect(app.terminal.focusedScreen).toContainText("Welcome to prompt.test");
    await app.terminal.split();
    const fingerprint = app.dialogs.fingerprint;
    await expect(fingerprint).toBeVisible();
    const label = page.getByText("Fingerprint", { exact: true });
    const [code, term] = await Promise.all([fingerprint.boundingBox(), label.boundingBox()]);
    if (!code || !term) throw new Error("no fingerprint on screen");
    // Label above value, so the 50-character fingerprint gets the whole width.
    expect(code.y).toBeGreaterThan(term.y + term.height - 1);
    expect(Math.abs(code.x - term.x)).toBeLessThan(1.5);
    const widths = await Promise.all(
      ["Cancel", "Trust once", "Trust and remember"].map(async (name) => {
        const box = await page.getByRole("button", { name, exact: true }).boundingBox();
        return Math.round(box?.width ?? 0);
      }),
    );
    expect(new Set(widths).size).toBe(1);
    await app.frame.expectNoSideScroll();
  });

  test("starts on the terminal and opens the hosts as a drawer", async ({ app }) => {
    await expect(app.frame.sidebar).toHaveCount(0);
    await expect(app.frame.sidebarToggle).toHaveAttribute("aria-pressed", "false");
    await app.frame.expectNoSideScroll();

    await app.frame.sidebarToggle.click();
    await expect(app.frame.sidebar).toBeVisible();
    const box = await app.frame.sidebar.boundingBox();
    // The drawer leaves a strip of the terminal to tap away.
    expect(box?.width).toBeLessThanOrEqual(VIEWPORTS.narrow.width - 48);
    await app.frame.expectNoSideScroll();

    await app.frame.sidebarSheet.getByRole("button", { name: "Close", exact: true }).click();
    await expect(app.frame.sidebar).toHaveCount(0);
  });

  test("keeps keys out of the terminal the drawer covers", async ({ app, page }) => {
    await app.frame.sidebarToggle.click();
    const search = app.frame.sidebar.getByRole("searchbox", { name: "Search hosts" });
    await expect(search).toBeFocused();
    await page.keyboard.type("zz");
    await expect(search).toHaveValue("zz");
    await expect(app.terminal.focusedScreen).not.toContainText("zz");

    await page.keyboard.press("Escape");
    // The first Escape only clears the query; the drawer stays.
    await expect(search).toHaveValue("");
    await expect(app.frame.sidebar).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(app.frame.sidebar).toHaveCount(0);
    // Focus returns to the terminal a frame after the drawer goes.
    await expect(app.terminal.input).toBeFocused();
    await app.terminal.type("echo back");
    await expect(app.terminal.focusedScreen).toContainText("echo back");
  });

  test("closes the drawer on connect, and Escape in its dialogs leaves it open", async ({
    app,
    page,
  }) => {
    await app.frame.sidebarToggle.click();
    await app.hosts.importConfig();

    await app.hosts.newHostButton.click();
    await expect(app.hosts.editor).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(app.hosts.editor).toHaveCount(0);
    await expect(app.frame.sidebar).toBeVisible();

    // Focus returns to the button that opened the editor, and a focused
    // button shows its tooltip at once. The first Escape hides the tooltip
    // and goes no further (docs/design.md), so the drawer needs a second.
    await page.keyboard.press("Escape");
    await expect(page.getByRole("tooltip")).toHaveCount(0);
    await page.keyboard.press("Escape");
    await expect(app.frame.sidebar).toHaveCount(0);

    await app.frame.sidebarToggle.click();
    await app.hosts.host(PROMPT_HOST).click();
    await expect(app.frame.sidebar).toHaveCount(0);
    await expect(app.dialogs.trustOnce).toBeVisible();
  });

  test("shows dialogs as sheets along the bottom edge", async ({ app, page }) => {
    await app.frame.sidebarToggle.click();
    await app.hosts.newHostButton.click();
    const editor = app.hosts.editor;
    // Measure the resting sheet, not its opening animation.
    await page.waitForFunction(() => document.getAnimations().length === 0);
    const box = await editor.boundingBox();
    expect(box?.width).toBe(VIEWPORTS.narrow.width);
    expect(Math.round((box?.y ?? 0) + (box?.height ?? 0))).toBe(VIEWPORTS.narrow.height);
    await expect(editor.getByRole("button", { name: "Save" })).toBeInViewport();
  });
});

test("hides the docked hosts in a narrow window and brings them back", async ({ app }) => {
  await app.open();
  await expect(app.frame.sidebar).toBeVisible();
  await app.frame.resize("narrow");
  await expect(app.frame.sidebar).toHaveCount(0);
  await app.frame.resize("wide");
  await expect(app.frame.sidebar).toBeVisible();
});

test("keeps the saved host-list choice through a narrow window", async ({ app, page }) => {
  await app.open();
  await expect(app.frame.sidebar).toBeVisible();
  await app.frame.resize("narrow");
  await expect(app.frame.sidebar).toHaveCount(0);
  await app.frame.sidebarToggle.click();
  await app.hosts.importConfig();
  await app.hosts.host(PROMPT_HOST).click();
  await expect(app.frame.sidebar).toHaveCount(0);
  // Quit while narrow, start again wide: the list is open, as last chosen there.
  await page.reload();
  await app.frame.resize("wide");
  await expect(app.frame.sidebar).toBeVisible();
});

test("names groups as written, whatever their typeface", async ({ app, page }) => {
  await app.open();
  await app.hosts.importConfig();
  // The engine's own accessibility tree, which applies text-transform; the
  // role queries in other tests read the DOM and would not notice.
  const cdp = await page.context().newCDPSession(page);
  const { nodes } = (await cdp.send("Accessibility.getFullAXTree")) as {
    nodes: { role?: { value?: string }; name?: { value?: string } }[];
  };
  const buttons = nodes.filter((node) => node.role?.value === "button");
  const names = buttons.map((node) => node.name?.value);
  expect(names).toContain("SSH config");
  expect(names).not.toContain("SSH CONFIG");
});

test("marks the focused pane only once a tab is split", async ({ app }) => {
  await app.open();
  const ring = () => app.terminal.focusedPane.evaluate((el) => getComputedStyle(el).boxShadow);
  expect(await ring()).toBe("none");
  await app.terminal.split();
  await expect(app.terminal.panes).toHaveCount(2);
  await expect.poll(ring).not.toBe("none");
});

test.describe("on a touch screen", () => {
  test.use({ viewport: VIEWPORTS.medium, hasTouch: true, isMobile: true });

  test("gives buttons and fields 40 px targets", async ({ app, page }) => {
    await app.open();
    await app.hosts.importConfig();
    const names = [
      "Hide sidebar",
      "New tab",
      "Search commands",
      "Edit prompt",
      "Files on prompt",
      "Edit group SSH config",
      "Dismiss",
    ];
    const boxes = await Promise.all(
      names.map((name) => page.getByRole("button", { name, exact: true }).boundingBox()),
    );
    for (const [index, box] of boxes.entries()) {
      expect(box?.height, names[index]).toBeGreaterThanOrEqual(40);
      expect(box?.width, names[index]).toBeGreaterThanOrEqual(40);
    }
  });
});

test("switches the theme from the palette, terminal included", async ({ app, page }) => {
  await page.addInitScript(() => localStorage.setItem("tauminus.theme", "system"));
  await page.emulateMedia({ colorScheme: "dark" });
  await app.open();
  await expect.poll(() => app.terminal.background()).toBe("rgb(14, 15, 19)");

  const cycle = async () => {
    await app.frame.searchButton.click();
    await app.palette.input.fill("Switch theme");
    await app.palette.input.press("Enter");
  };
  await cycle();
  await expect(page.locator("html")).toHaveClass(/\blight\b/u);
  await expect.poll(() => app.terminal.background()).toBe("rgb(255, 255, 255)");

  await cycle();
  await expect(page.locator("html")).toHaveClass(/\bdark\b/u);
  await expect.poll(() => app.terminal.background()).toBe("rgb(14, 15, 19)");
});

test("shows code as typed, without ligatures", async ({ app, page }) => {
  await app.open();
  await app.hosts.importConfig();
  await app.hosts.host(PROMPT_HOST).click();
  const fingerprint = app.dialogs.fingerprint;
  await expect(fingerprint).toBeVisible();
  const ligatures = (locator: typeof fingerprint) =>
    locator.evaluate((element) => getComputedStyle(element).fontVariantLigatures);
  expect(await ligatures(fingerprint)).toBe("none");
  expect(await ligatures(page.locator(".xterm").first())).toBe("none");
});

test("follows the system theme when the OS switches", async ({ app, page }) => {
  await page.addInitScript(() => localStorage.setItem("tauminus.theme", "system"));
  await page.emulateMedia({ colorScheme: "dark" });
  await app.open();
  await expect.poll(() => app.terminal.background()).toBe("rgb(14, 15, 19)");
  await page.emulateMedia({ colorScheme: "light" });
  await expect.poll(() => app.terminal.background()).toBe("rgb(255, 255, 255)");
});

for (const [command, name] of [
  ["Snippets", "Snippets"],
  ["Highlight sets and triggers", "Highlight sets"],
  ["Workspaces", "Workspaces"],
] as const) {
  test(`a dialog opened from the palette keeps focus: ${name}`, async ({ app, page }) => {
    await app.open();
    await expect(app.terminal.input).toBeFocused();
    await app.palette.run(command);
    const dialog = app.dialogs.dialog(name);
    await expect(dialog).toBeVisible();
    // The palette hands focus back to the terminal as it closes; the dialog must win.
    await page.waitForTimeout(100);
    expect(await dialog.evaluate((el) => el.contains(document.activeElement))).toBe(true);
    await page.keyboard.press("Escape");
    await expect(dialog).toHaveCount(0);
  });
}
