// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { Checkbox, Radio, RadioGroup, Switch } from "./Controls.tsx";
import { Field, TextInput } from "./Field.tsx";
import { Pill } from "./Pill.tsx";
import { Sheet } from "./Sheet.tsx";
import { html, resetTheme, setTheme, THEMES } from "./test-support.tsx";
import { ToastProvider, useToast } from "./Toast.tsx";

afterEach(resetTheme);

function Toggle({ reason, disabled }: { reason?: string; disabled?: boolean }) {
  const [on, setOn] = useState(false);
  return (
    <Switch
      checked={on}
      onChange={setOn}
      label="Reconnect on start"
      {...(reason ? { reason } : {})}
      {...(disabled ? { disabled } : {})}
    />
  );
}

describe("Field", () => {
  it("ties label, hint and error to the control", async () => {
    const screen = await render(
      <Field label="Host name" hint="Shown in the sidebar" error="Name is required">
        {(control) => <TextInput {...control} />}
      </Field>,
    );
    const input = screen.getByLabelText("Host name");
    await expect.element(input).toHaveAttribute("aria-invalid", "true");
    const described = (input.element().getAttribute("aria-describedby") ?? "").split(" ");
    expect(described.map((id) => document.getElementById(id)?.textContent)).toEqual([
      "Shown in the sidebar",
      "Name is required",
    ]);
    await expect.element(screen.getByRole("alert")).toHaveTextContent("Name is required");
  });

  it("marks nothing invalid without an error", async () => {
    const screen = await render(
      <Field label="Host name">{(control) => <TextInput {...control} />}</Field>,
    );
    expect(screen.getByLabelText("Host name").element().hasAttribute("aria-invalid")).toBe(false);
  });
});

describe("Switch", () => {
  it("is a switch that Space and Enter toggle", async () => {
    const screen = await render(<Toggle />);
    const sw = screen.getByRole("switch", { name: "Reconnect on start" });
    await expect.element(sw).toHaveAttribute("aria-checked", "false");
    html(sw.element()).focus();
    await userEvent.keyboard("{ }");
    await expect.element(sw).toHaveAttribute("aria-checked", "true");
    await userEvent.keyboard("{Enter}");
    await expect.element(sw).toHaveAttribute("aria-checked", "false");
  });

  it("stays focusable and unchanged when unavailable, and keeps its reason", async () => {
    const screen = await render(<Toggle disabled reason="Managed by your team" />);
    const sw = screen.getByRole("switch");
    html(sw.element()).focus();
    await userEvent.keyboard("{ }");
    await expect.element(sw).toHaveAttribute("aria-checked", "false");
    await expect.element(sw).toHaveAttribute("aria-disabled", "true");
    expect(sw.element().getAttribute("data-reason")).toBe("Managed by your team");
    expect(document.activeElement).toBe(sw.element());
  });
});

describe("Checkbox and Radio", () => {
  it("toggles a checkbox and shows the indeterminate state", async () => {
    const screen = await render(
      <>
        <Checkbox label="Remember" />
        <Checkbox label="All" indeterminate />
      </>,
    );
    const box = screen.getByRole("checkbox", { name: "Remember" });
    await box.click();
    await expect.element(box).toBeChecked();
    const all = html(screen.getByRole("checkbox", { name: "All" }).element());
    expect(all instanceof HTMLInputElement && all.indeterminate).toBe(true);
  });

  it("moves a radio group with the arrow keys", async () => {
    const screen = await render(
      <RadioGroup label="Authentication">
        <Radio name="auth" value="key" label="Key" defaultChecked />
        <Radio name="auth" value="password" label="Password" />
        <Radio name="auth" value="agent" label="Agent" />
      </RadioGroup>,
    );
    await expect.element(screen.getByRole("radiogroup", { name: "Authentication" })).toBeVisible();
    html(screen.getByRole("radio", { name: "Key" }).element()).focus();
    await userEvent.keyboard("{ArrowDown}");
    await expect.element(screen.getByRole("radio", { name: "Password" })).toBeChecked();
    await userEvent.keyboard("{ArrowDown}{ArrowDown}");
    await expect.element(screen.getByRole("radio", { name: "Key" })).toBeChecked();
  });
});

describe("Pill", () => {
  it("states the status in text and shows the busy mark with it", async () => {
    const screen = await render(
      <>
        <Pill tone="ok">Saved</Pill>
        <Pill tone="busy">Saving</Pill>
      </>,
    );
    await expect.element(screen.getByText("Saved")).toBeVisible();
    const busy = screen.getByText("Saving").element();
    expect(busy.querySelector(".tm-spinner")).not.toBeNull();
    expect(busy.querySelector(".tm-spinner")?.getBoundingClientRect().width).toBeLessThanOrEqual(
      16,
    );
  });
});

function Notifier() {
  const toast = useToast();
  return (
    <>
      <button type="button" onClick={() => toast("Copied host name")}>
        Copy
      </button>
      <button type="button" onClick={() => toast("Could not connect", { kind: "error" })}>
        Fail
      </button>
      <button
        type="button"
        onClick={() => toast("Host removed", { action: { label: "Undo", run: () => undefined } })}
      >
        Remove
      </button>
    </>
  );
}

describe("Toast", () => {
  it("announces a message politely and an error as an alert, and dismisses", async () => {
    const screen = await render(
      <ToastProvider>
        <Notifier />
      </ToastProvider>,
    );
    await screen.getByRole("button", { name: "Copy" }).click();
    await expect.element(screen.getByRole("status")).toHaveTextContent("Copied host name");
    await screen.getByRole("button", { name: "Fail" }).click();
    await expect.element(screen.getByRole("alert")).toHaveTextContent("Could not connect");
    await screen.getByRole("button", { name: "Dismiss" }).first().click();
    await expect.element(screen.getByText("Copied host name")).not.toBeInTheDocument();
    await expect.element(screen.getByRole("region", { name: "Notifications" })).toBeVisible();
  });

  it("runs an action and closes", async () => {
    const screen = await render(
      <ToastProvider>
        <Notifier />
      </ToastProvider>,
    );
    await screen.getByRole("button", { name: "Remove" }).click();
    await screen.getByRole("button", { name: "Undo" }).click();
    await expect.element(screen.getByText("Host removed")).not.toBeInTheDocument();
  });
});

function SheetHarness() {
  const [open, setOpen] = useState(false);
  return (
    <>
      <button type="button" onClick={() => setOpen(true)}>
        Hosts
      </button>
      {open ? (
        <Sheet label="Hosts" onClose={() => setOpen(false)}>
          <button type="button">dev-box</button>
        </Sheet>
      ) : null}
    </>
  );
}

describe("Sheet", () => {
  it("takes focus, wraps Tab, closes on Escape and the scrim, and returns focus", async () => {
    const screen = await render(<SheetHarness />);
    const opener = screen.getByRole("button", { name: "Hosts" });
    await opener.click();
    const sheet = screen.getByRole("dialog", { name: "Hosts" });
    await expect.element(sheet).toBeVisible();
    expect(sheet.element().contains(document.activeElement)).toBe(true);
    await userEvent.keyboard("{Tab}{Tab}{Tab}");
    expect(sheet.element().contains(document.activeElement)).toBe(true);
    await userEvent.keyboard("{Escape}");
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
    expect(document.activeElement).toBe(opener.element());
    await opener.click();
    const scrim = document.body.querySelector<HTMLElement>(".tm-sheet-scrim");
    scrim?.dispatchEvent(new PointerEvent("pointerdown", { bubbles: true }));
    await expect.element(screen.getByRole("dialog")).not.toBeInTheDocument();
  });
});

describe("control primitives in both themes", () => {
  for (const theme of THEMES) {
    it(`mount with the ${theme} class and expose their roles and states`, async () => {
      setTheme(theme);
      const screen = await render(
        <ToastProvider>
          <Field label="Name" error="Required">
            {(control) => <TextInput {...control} />}
          </Field>
          <Switch checked label="Sync" onChange={() => undefined} />
          <Checkbox label="Remember" defaultChecked />
          <RadioGroup label="Auth">
            <Radio name="a" value="1" label="Key" defaultChecked />
          </RadioGroup>
          <Pill tone="warn">Unsaved</Pill>
          <Notifier />
        </ToastProvider>,
      );
      await screen.getByRole("button", { name: "Copy" }).click();
      await expect.element(screen.getByLabelText("Name")).toHaveAttribute("aria-invalid", "true");
      await expect
        .element(screen.getByRole("switch", { name: "Sync" }))
        .toHaveAttribute("aria-checked", "true");
      await expect.element(screen.getByRole("checkbox", { name: "Remember" })).toBeChecked();
      await expect.element(screen.getByRole("radio", { name: "Key" })).toBeChecked();
      await expect.element(screen.getByText("Unsaved")).toBeVisible();
      await expect.element(screen.getByRole("status")).toBeVisible();
      const root = getComputedStyle(document.documentElement);
      expect(root.colorScheme).toBe(theme);
      const on = getComputedStyle(screen.getByRole("switch").element()).backgroundColor;
      expect(on).not.toBe("rgba(0, 0, 0, 0)");
    });
  }

  for (const theme of THEMES) {
    it(`Sheet mounts with the ${theme} class`, async () => {
      setTheme(theme);
      const screen = await render(
        <Sheet label="Hosts" onClose={() => undefined}>
          <button type="button">dev-box</button>
        </Sheet>,
      );
      await expect.element(screen.getByRole("dialog", { name: "Hosts" })).toBeVisible();
    });
  }
});
