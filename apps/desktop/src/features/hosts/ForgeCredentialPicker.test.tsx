// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { describe, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type { IdentityView } from "@/ipc/vault.ts";

import { ForgeCredentialPicker } from "./ForgeCredentialPicker.tsx";

const SECRET = "ghp_fixturePickerToken";

async function identities(): Promise<IdentityView[]> {
  const vault = fakeVault();
  await vault.create("fixture master");
  await vault.saveIdentity({ name: "GitHub bot", password: SECRET });
  await vault.saveIdentity({ name: "Key only", user: "ops" });
  return vault.identities();
}

describe("ForgeCredentialPicker", () => {
  it("lists vault records with a password by name and saves the chosen id", async () => {
    const records = await identities();
    const bot = records.find((r) => r.name === "GitHub bot")!;
    const choose = vi.fn<(record: string) => Promise<void>>().mockResolvedValue();
    await render(
      <ForgeCredentialPicker
        service="github"
        value=""
        identities={records}
        unlocked
        choose={choose}
        unlock={vi.fn<() => void>()}
      />,
    );
    const trigger = page.getByRole("button", { name: "GitHub sign-in" });
    await expect.element(trigger).toHaveTextContent("Signed-in GitHub CLI");
    await trigger.click();
    const options = [...document.body.querySelectorAll('[role="option"]')].map(
      (o) => o.textContent,
    );
    expect(options).toEqual(["Signed-in GitHub CLI", "GitHub bot"]);
    await page.getByRole("option", { name: "GitHub bot" }).click();
    expect(choose).toHaveBeenCalledExactlyOnceWith(bot.id);
    expect(document.body.textContent).not.toContain(SECRET);
  });

  it("goes back to the CLI's own sign-in", async () => {
    const records = await identities();
    const bot = records.find((r) => r.name === "GitHub bot")!;
    const choose = vi.fn<(record: string) => Promise<void>>().mockResolvedValue();
    await render(
      <ForgeCredentialPicker
        service="linear"
        value={bot.id}
        identities={records}
        unlocked
        choose={choose}
        unlock={vi.fn<() => void>()}
      />,
    );
    const trigger = page.getByRole("button", { name: "Linear sign-in" });
    await expect.element(trigger).toHaveTextContent("GitHub bot");
    await trigger.click();
    await page.getByRole("option", { name: "Signed-in Linear CLI" }).click();
    expect(choose).toHaveBeenCalledExactlyOnceWith("");
  });

  it("offers an unlock when the chosen record waits behind a locked vault", async () => {
    const unlock = vi.fn<() => void>();
    await render(
      <ForgeCredentialPicker
        service="github"
        value="identity1"
        identities={[]}
        unlocked={false}
        choose={vi.fn<(record: string) => Promise<void>>()}
        unlock={unlock}
      />,
    );
    await expect
      .element(page.getByRole("button", { name: "GitHub sign-in" }))
      .toHaveTextContent("Vault record, vault locked");
    await page.getByRole("button", { name: "Unlock the vault" }).click();
    expect(unlock).toHaveBeenCalledOnce();
  });

  it("shows a failed save and keeps the choice", async () => {
    const records = await identities();
    const choose = vi
      .fn<(record: string) => Promise<void>>()
      .mockRejectedValue(new Error("this device's settings are unavailable"));
    await render(
      <ForgeCredentialPicker
        service="github"
        value=""
        identities={records}
        unlocked
        choose={choose}
        unlock={vi.fn<() => void>()}
      />,
    );
    await page.getByRole("button", { name: "GitHub sign-in" }).click();
    await page.getByRole("option", { name: "GitHub bot" }).click();
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent("this device's settings are unavailable");
  });

  it("is stored as a device setting the fake registry knows", async () => {
    const settings = fakeSettings();
    const views = await settings.set("forge.githubCredential", "identity1");
    const view = views.find((v) => v.id === "forge.githubCredential");
    expect(view?.device).toBe(true);
    expect(view?.value).toEqual({ text: "identity1" });
    await expect(settings.set("forge.linearCredential", "not an id!")).rejects.toThrow(
      "forge.linearCredential",
    );
  });
});
