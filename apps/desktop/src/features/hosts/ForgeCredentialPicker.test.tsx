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
  await vault.saveIdentity({ name: "Project bot", password: "ghp_fixtureOther" });
  await vault.saveIdentity({ name: "Key only", user: "ops" });
  return vault.identities();
}

const byName = (records: IdentityView[], name: string) =>
  records.find((record) => record.name === name)!.id;

function mocks() {
  return {
    chooseProject: vi.fn<(record: string | null) => Promise<void>>().mockResolvedValue(),
    chooseDevice: vi.fn<(record: string) => Promise<void>>().mockResolvedValue(),
    unlock: vi.fn<() => void>(),
  };
}

const options = () =>
  [...document.body.querySelectorAll('[role="option"]')].map((o) => o.textContent);

describe("ForgeCredentialPicker", () => {
  it("sets the project's own record from records with a password, by name", async () => {
    const records = await identities();
    const m = mocks();
    await render(
      <ForgeCredentialPicker
        service="github"
        project={null}
        device=""
        identities={records}
        unlocked
        {...m}
      />,
    );
    const trigger = page.getByRole("button", { name: "GitHub sign-in for this project" });
    await expect.element(trigger).toHaveTextContent("Use the default for this device");
    await expect
      .element(page.getByText(/The default for this device is the signed-in GitHub CLI\./u))
      .toBeVisible();
    await trigger.click();
    expect(options()).toEqual(["Use the default for this device", "GitHub bot", "Project bot"]);
    await page.getByRole("option", { name: "Project bot" }).click();
    expect(m.chooseProject).toHaveBeenCalledExactlyOnceWith(byName(records, "Project bot"));
    expect(m.chooseDevice).not.toHaveBeenCalled();
    expect(document.body.textContent).not.toContain(SECRET);
  });

  it("goes back to the default for this device", async () => {
    const records = await identities();
    const m = mocks();
    await render(
      <ForgeCredentialPicker
        service="linear"
        project={byName(records, "Project bot")}
        device={byName(records, "GitHub bot")}
        identities={records}
        unlocked
        {...m}
      />,
    );
    await expect
      .element(page.getByText(/The default for this device is GitHub bot\./u))
      .toBeVisible();
    const trigger = page.getByRole("button", { name: "Linear sign-in for this project" });
    await expect.element(trigger).toHaveTextContent("Project bot");
    await trigger.click();
    await page.getByRole("option", { name: "Use the default for this device" }).click();
    expect(m.chooseProject).toHaveBeenCalledExactlyOnceWith(null);
  });

  it("sets this device's default apart from the project's choice", async () => {
    const records = await identities();
    const m = mocks();
    await render(
      <ForgeCredentialPicker
        service="github"
        project={null}
        device={byName(records, "GitHub bot")}
        identities={records}
        unlocked
        {...m}
      />,
    );
    const trigger = page.getByRole("button", { name: "GitHub default for this device" });
    await trigger.click();
    expect(options()).toEqual(["Signed-in GitHub CLI", "GitHub bot", "Project bot"]);
    await page.getByRole("option", { name: "Signed-in GitHub CLI" }).click();
    expect(m.chooseDevice).toHaveBeenCalledExactlyOnceWith("");
    expect(m.chooseProject).not.toHaveBeenCalled();
  });

  it("offers an unlock when the record in use waits behind a locked vault", async () => {
    const m = mocks();
    await render(
      <ForgeCredentialPicker
        service="github"
        project="identity1"
        device=""
        identities={[]}
        unlocked={false}
        {...m}
      />,
    );
    await expect
      .element(page.getByRole("button", { name: "GitHub sign-in for this project" }))
      .toHaveTextContent("Vault record, vault locked");
    await page.getByRole("button", { name: "Unlock the vault" }).click();
    expect(m.unlock).toHaveBeenCalledOnce();
  });

  it("shows a failed save", async () => {
    const records = await identities();
    const m = mocks();
    m.chooseProject.mockRejectedValue(new Error("this device's state file is unavailable"));
    await render(
      <ForgeCredentialPicker
        service="github"
        project={null}
        device=""
        identities={records}
        unlocked
        {...m}
      />,
    );
    await page.getByRole("button", { name: "GitHub sign-in for this project" }).click();
    await page.getByRole("option", { name: "GitHub bot" }).click();
    await expect
      .element(page.getByRole("alert"))
      .toHaveTextContent("this device's state file is unavailable");
  });

  it("waits for the project's choice before it can be changed", async () => {
    await render(
      <ForgeCredentialPicker
        service="github"
        project={undefined}
        device=""
        identities={await identities()}
        unlocked
        {...mocks()}
      />,
    );
    await expect
      .element(page.getByRole("button", { name: "GitHub sign-in for this project" }))
      .toHaveAttribute("aria-disabled", "true");
  });

  it("keeps a project's choice per project and service in the fake vault", async () => {
    const vault = fakeVault();
    await vault.setProjectForgeCredential("api", "github", "identity1");
    expect(await vault.projectForgeCredential("api", "github")).toEqual({
      credentialRecord: "identity1",
      deviceCredentialRecord: null,
    });
    expect((await vault.projectForgeCredential("web", "github")).credentialRecord).toBeNull();
    expect((await vault.projectForgeCredential("api", "linear")).credentialRecord).toBeNull();
    await vault.setProjectForgeCredential("api", "github", null);
    expect((await vault.projectForgeCredential("api", "github")).credentialRecord).toBeNull();
  });

  it("stores this device's default as a device setting the fake registry knows", async () => {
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
