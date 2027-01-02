// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import type { CommandLineClient } from "@/ipc/command-line.ts";
import { fakeCommandLine } from "@/ipc/fake-command-line.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";

import { CommandLine } from "./CommandLine.tsx";
import { SettingsDialog } from "./SettingsDialog.tsx";

const row = async (client: CommandLineClient) => {
  const open = async () => client;
  return render(<CommandLine client={open} />);
};

it("installs and removes the command and says where it stands", async () => {
  const screen = await row(fakeCommandLine({ warning: "Add /home/u/.local/bin to your PATH." }));
  await expect.element(screen.getByText("Not installed")).toBeVisible();
  expect(screen.getByText(/to your PATH/).query()).toBeNull();
  await screen.getByRole("button", { name: "Install", exact: true }).click();
  await expect.element(screen.getByText("Installed", { exact: true })).toBeVisible();
  await expect.element(screen.getByText("Add /home/u/.local/bin to your PATH.")).toBeVisible();
  await screen.getByRole("button", { name: "Remove", exact: true }).click();
  await expect.element(screen.getByText("Not installed")).toBeVisible();
  expect(screen.getByRole("alert").query()).toBeNull();
});

it("shows why an install failed and stays as it was", async () => {
  const screen = await row(fakeCommandLine({ refuse: "it is not Tauminus's" }));
  await screen.getByRole("button", { name: "Install", exact: true }).click();
  await expect
    .element(screen.getByRole("alert"))
    .toHaveTextContent("Could not install: it is not Tauminus's");
  await expect.element(screen.getByText("Not installed")).toBeVisible();
});

it.each([
  ["Install", "runs", false, "Installed", "Remove"],
  ["Remove", "runs", true, "Not installed", "Install"],
  ["Remove", "ended", true, "Not installed", "Install"],
])(
  "a row opened again after %s %s shows how it ended",
  async (action, when, installed, status, next) => {
    const fake = fakeCommandLine({ installed });
    const gate: { open?: () => void } = {};
    const opened = new Promise<void>((resolve) => {
      gate.open = resolve;
    });
    const later = (change: CommandLineClient["install"]) => async () => {
      await opened;
      return change();
    };
    const client = {
      status: () => fake.status(),
      install: later(() => fake.install()),
      remove: later(async () => ({ ...(await fake.remove()), warning: "The link stays." })),
    };
    const first = await row(client);
    await first.getByRole("button", { name: action, exact: true }).click();
    await first.unmount();
    if (when === "ended") {
      gate.open?.();
      await vi.waitUntil(async () => (await fake.status()).installed !== installed);
    }
    const again = await row(client);
    gate.open?.();
    await expect.element(again.getByText(status, { exact: true })).toBeVisible();
    await expect.element(again.getByRole("button", { name: next, exact: true })).toBeEnabled();
    const warning = again.getByText("The link stays.").query();
    expect(warning?.checkVisibility() ?? false).toBe(action === "Remove");
    // It is told once.
    await again.unmount();
    const third = await row(client);
    await expect.element(third.getByText(status, { exact: true })).toBeVisible();
    expect(third.getByText("The link stays.").query()).toBeNull();
  },
);

it.each([true, false])(
  "refreshes after a failed remove (status available: %s)",
  async (available) => {
    const fake = fakeCommandLine({ installed: true });
    let removed = false;
    const screen = await row({
      ...fake,
      status: async () => {
        if (removed && !available) throw new Error("cannot read");
        return fake.status();
      },
      remove: async () => {
        await fake.remove();
        removed = true;
        throw new Error("Path changed");
      },
    });
    await screen.getByRole("button", { name: "Remove" }).click();
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent("Could not remove: Path changed");
    const status = screen.getByText("Not installed").query();
    expect(status?.checkVisibility() ?? false).toBe(available);
    expect(screen.getByRole("button").query()?.textContent).toBe(available ? "Install" : undefined);
  },
);

const open = async () => fakeCommandLine();

it.each([
  ["this computer", undefined, true],
  ["a saved host", "web", false],
])("shows the row for %s only where it belongs", async (_name, host, shown) => {
  const screen = await render(
    <SettingsDialog
      client={fakeSettings()}
      hosts={[{ id: "web", name: "web" }]}
      host={host}
      group="agents"
      commandLine={open}
      onClose={() => undefined}
    />,
  );
  await expect.element(screen.getByText("Custom command and launch arguments")).toBeVisible();
  await expect
    .poll(() => screen.getByRole("region", { name: "Command line" }).query() !== null)
    .toBe(shown);
});
