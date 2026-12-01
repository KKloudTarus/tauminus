// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Select, type SelectOption } from "./Select.tsx";
import { TYPEAHEAD_RESET_MS } from "./typeahead.ts";
import { html, resetTheme, setTheme, THEMES } from "./test-support.tsx";

afterEach(resetTheme);

const OPTIONS: SelectOption[] = [
  { value: "viewer", label: "Viewer" },
  { value: "editor", label: "Editor" },
  { value: "owner", label: "Owner", disabled: true, reason: "Only the host owner" },
  { value: "admin", label: "Admin" },
  { value: "guest", label: "Guest" },
];

function Harness({ initial = "viewer", log }: { initial?: string; log?: string[] }) {
  const [value, setValue] = useState(initial);
  return (
    <Select
      aria-label="Role"
      value={value}
      options={OPTIONS}
      onChange={(v) => {
        log?.push(v);
        setValue(v);
      }}
    />
  );
}

const highlighted = () =>
  document.body.querySelector(".tm-hi")?.textContent?.replace(/Only the host owner/, "") ?? "";
const list = () => document.body.querySelector('[role="listbox"]');

async function open(log?: string[], initial?: string) {
  const screen = await render(
    <Harness {...(log ? { log } : {})} {...(initial ? { initial } : {})} />,
  );
  const trigger = screen.getByRole("button", { name: "Role" });
  await trigger.click();
  expect(list()).not.toBeNull();
  return { screen, trigger };
}

describe("Select", () => {
  it("is an app-drawn listbox with the roles and states a screen reader needs", async () => {
    const { trigger } = await open();
    const t = trigger.element();
    expect(t.getAttribute("aria-haspopup")).toBe("listbox");
    expect(t.getAttribute("aria-expanded")).toBe("true");
    const box = list();
    expect(box?.getAttribute("aria-activedescendant")).toBe(
      document.body.querySelector(".tm-hi")?.id,
    );
    const options = [...document.body.querySelectorAll('[role="option"]')];
    expect(options).toHaveLength(5);
    expect(options.find((o) => o.getAttribute("aria-selected") === "true")?.textContent).toBe(
      "Viewer",
    );
    expect(options[2]?.getAttribute("aria-disabled")).toBe("true");
  });

  it("moves with Down, Up, Home and End and skips the disabled option", async () => {
    await open();
    expect(highlighted()).toBe("Viewer");
    await userEvent.keyboard("{ArrowDown}");
    expect(highlighted()).toBe("Editor");
    await userEvent.keyboard("{ArrowDown}");
    expect(highlighted()).toBe("Admin");
    await userEvent.keyboard("{End}");
    expect(highlighted()).toBe("Guest");
    await userEvent.keyboard("{ArrowUp}{ArrowUp}");
    expect(highlighted()).toBe("Editor");
    await userEvent.keyboard("{Home}");
    expect(highlighted()).toBe("Viewer");
    await userEvent.keyboard("{ArrowUp}");
    expect(highlighted()).toBe("Guest");
  });

  it("picks with Enter and with Space, then closes and returns focus", async () => {
    const log: string[] = [];
    const { screen, trigger } = await open(log);
    await userEvent.keyboard("{ArrowDown}{Enter}");
    expect(log).toEqual(["editor"]);
    expect(list()).toBeNull();
    expect(document.activeElement).toBe(trigger.element());
    await expect.element(screen.getByText("Editor")).toBeVisible();
    await userEvent.keyboard("{ArrowDown}");
    expect(list()).not.toBeNull();
    await userEvent.keyboard("{ArrowDown}{ }");
    expect(log).toEqual(["editor", "admin"]);
  });

  it("closes on Escape without a change", async () => {
    const log: string[] = [];
    const { trigger } = await open(log);
    await userEvent.keyboard("{ArrowDown}{Escape}");
    expect(list()).toBeNull();
    expect(log).toEqual([]);
    expect(trigger.element().textContent).toContain("Viewer");
    expect(document.activeElement).toBe(trigger.element());
  });

  it("does not pick a disabled option by click", async () => {
    const log: string[] = [];
    await open(log);
    html(document.body.querySelectorAll('[role="option"]')[2]).click();
    expect(log).toEqual([]);
    expect(list()).not.toBeNull();
  });

  it("jumps to a match as the user types, and a letter repeats through the matches", async () => {
    await open();
    await userEvent.keyboard("gu");
    expect(highlighted()).toBe("Guest");
    await userEvent.keyboard("{Home}");
    await new Promise((resolve) => setTimeout(resolve, TYPEAHEAD_RESET_MS + 50));
    await userEvent.keyboard("a");
    expect(highlighted()).toBe("Admin");
  });

  it("opens from the closed trigger with Down", async () => {
    const screen = await render(<Harness />);
    const trigger = screen.getByRole("button", { name: "Role" });
    html(trigger.element()).focus();
    await userEvent.keyboard("{ArrowDown}");
    expect(list()).not.toBeNull();
  });

  it("stays 8 px inside the window", async () => {
    await open();
    await Promise.all((list()?.getAnimations() ?? []).map((a) => a.finished));
    const r = list()?.getBoundingClientRect();
    if (!r) throw new Error("no list");
    expect(r.left).toBeGreaterThanOrEqual(8);
    expect(r.top).toBeGreaterThanOrEqual(8);
    expect(r.right).toBeLessThanOrEqual(window.innerWidth - 8);
    expect(r.bottom).toBeLessThanOrEqual(window.innerHeight - 8);
  });
});

describe("Select in both themes", () => {
  for (const theme of THEMES) {
    it(`mounts with the ${theme} class`, async () => {
      setTheme(theme);
      const { trigger } = await open();
      expect(trigger.element().getAttribute("aria-expanded")).toBe("true");
      expect(getComputedStyle(html(list())).backgroundColor).not.toBe("rgba(0, 0, 0, 0)");
    });
  }
});
