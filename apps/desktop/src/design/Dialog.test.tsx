// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ReactNode, useState } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Button } from "./Button.tsx";
import { Dialog, type DialogSize } from "./Dialog.tsx";
import { TextInput } from "./Field.tsx";
import { html, resetTheme, setTheme, THEMES, token } from "./test-support.tsx";

afterEach(resetTheme);

function Harness({
  dirty = false,
  size,
  body,
  footer,
}: {
  dirty?: boolean;
  size?: DialogSize;
  body?: ReactNode;
  footer?: ReactNode;
}) {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Open it
      </button>
      {open ? (
        <Dialog
          title="New host"
          {...(size ? { size } : {})}
          dirty={dirty}
          onClose={() => setOpen(false)}
          footer={
            footer ?? (
              <>
                <Button>Cancel</Button>
                <Button variant="primary">Save</Button>
              </>
            )
          }
        >
          {body ?? <TextInput aria-label="Name" defaultValue="" />}
        </Dialog>
      ) : null}
    </>
  );
}

const active = () => document.activeElement;

describe("Dialog focus", () => {
  it("focuses data-autofocus before the first field", async () => {
    const screen = await render(
      <Harness
        body={
          <>
            <TextInput aria-label="Name" />
            <input aria-label="Marked" data-autofocus />
          </>
        }
      />,
    );
    await screen.getByRole("button", { name: "Open it" }).click();
    await expect.element(screen.getByRole("dialog", { name: "New host" })).toBeVisible();
    expect(active()?.getAttribute("aria-label")).toBe("Marked");
  });

  it("focuses the first field when nothing is marked", async () => {
    const screen = await render(<Harness body={<TextInput aria-label="Name" />} />);
    await screen.getByRole("button", { name: "Open it" }).click();
    expect(active()?.getAttribute("aria-label")).toBe("Name");
  });

  it("focuses the primary button when the body has no field", async () => {
    const screen = await render(<Harness body={<p>Delete this host?</p>} />);
    await screen.getByRole("button", { name: "Open it" }).click();
    expect(active()?.textContent).toBe("Save");
  });

  it("wraps Tab and Shift+Tab inside the dialog and returns focus to the opener", async () => {
    const screen = await render(<Harness />);
    const opener = screen.getByRole("button", { name: "Open it" });
    await opener.click();
    // Order: Close, Name, Cancel, Save. Focus starts on Name.
    const names = () =>
      active()?.getAttribute("aria-label") ?? (active()?.textContent ?? "").trim();
    expect(names()).toBe("Name");
    await userEvent.keyboard("{Tab}");
    expect(names()).toBe("Cancel");
    await userEvent.keyboard("{Tab}");
    expect(names()).toBe("Save");
    await userEvent.keyboard("{Tab}");
    expect(names()).toBe("Close");
    await userEvent.keyboard("{Shift>}{Tab}{/Shift}");
    expect(names()).toBe("Save");
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
    expect(active()).toBe(opener.element());
  });

  it("does not let focus leave to the page behind", async () => {
    const screen = await render(<Harness />);
    await screen.getByRole("button", { name: "Open it" }).click();
    html(screen.getByRole("button", { name: "Open it" }).element()).focus();
    expect(screen.getByRole("dialog").element().contains(active())).toBe(true);
  });
});

const ask = async (how: "escape" | "scrim" | "close") => {
  const screen = await render(<Harness dirty />);
  await screen.getByRole("button", { name: "Open it" }).click();
  await userEvent.type(screen.getByLabelText("Name"), "web-1");
  if (how === "escape") await userEvent.keyboard("{Escape}");
  else if (how === "scrim") {
    const scrim = document.body.querySelector<HTMLElement>(".tm-scrim");
    if (!scrim) throw new Error("no scrim");
    await page.elementLocator(scrim).click({ position: { x: 4, y: 4 } });
  } else await screen.getByRole("button", { name: "Close" }).click();
  return screen;
};

describe("dirty Dialog", () => {
  for (const how of ["escape", "scrim", "close"] as const) {
    it(`asks Keep editing or Discard on ${how}, in the same dialog`, async () => {
      const screen = await ask(how);
      await expect.element(screen.getByRole("button", { name: "Keep editing" })).toBeVisible();
      await expect.element(screen.getByRole("button", { name: "Discard" })).toBeVisible();
      expect(document.body.querySelectorAll('[role="dialog"]')).toHaveLength(1);
      expect(active()?.textContent).toBe("Keep editing");
    });
  }

  it("keeps the typed text on Keep editing and closes on Discard", async () => {
    const screen = await ask("escape");
    await screen.getByRole("button", { name: "Keep editing" }).click();
    await expect.element(screen.getByLabelText("Name")).toHaveValue("web-1");
    expect(active()?.getAttribute("aria-label")).toBe("Name");
    await userEvent.keyboard("{Escape}");
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByLabelText("Name")).toHaveValue("web-1");
    await userEvent.keyboard("{Escape}");
    await screen.getByRole("button", { name: "Discard" }).click();
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });

  it("closes at once when nothing changed", async () => {
    const screen = await render(<Harness />);
    await screen.getByRole("button", { name: "Open it" }).click();
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });
});

describe("Dialog sizes", () => {
  const sizes: [DialogSize, number][] = [
    ["sm", 440],
    ["md", 540],
    ["lg", 900],
    ["palette", 600],
  ];
  for (const [size, width] of sizes) {
    it(`${size} sets its width to ${width} px`, async () => {
      await page.viewport(1280, 900);
      const screen = await render(<Harness size={size} />);
      await screen.getByRole("button", { name: "Open it" }).click();
      const dialog = screen.getByRole("dialog").element();
      expect(getComputedStyle(dialog).getPropertyValue("--tm-dlg-w")).toBe(`${width}px`);
    });
  }
});

describe("Dialog in both themes", () => {
  for (const theme of THEMES) {
    it(`mounts with the ${theme} class`, async () => {
      setTheme(theme);
      const light = token("--tm-elev");
      const screen = await render(<Harness />);
      await screen.getByRole("button", { name: "Open it" }).click();
      const dialog = screen.getByRole("dialog", { name: "New host" });
      await expect.element(dialog).toHaveAttribute("aria-modal", "true");
      expect(getComputedStyle(dialog.element()).backgroundColor).not.toBe("rgba(0, 0, 0, 0)");
      expect(getComputedStyle(document.documentElement).colorScheme).toBe(theme);
      expect(light).not.toBe("");
    });
  }
});
