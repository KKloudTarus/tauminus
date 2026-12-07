// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { describe, expect, it } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import {
  CHECK_FAILED_REASON,
  FakeGuard,
  NOEXEC_REASON,
  SHA256,
  UNCHECKED_REASON,
  VERSION,
  WINDOWS_REASON,
} from "@/ipc/fake-guard.ts";
import type { GuardHelperStatusView } from "@/ipc/index.ts";

import { GuardHelperSection, helperAction, helperSize } from "./GuardHelper.tsx";

const HOST = "web-id";
const PATH = `/home/dev/.local/share/tauminus/guard/${VERSION}/tauminus-guard`;

async function section(guard: FakeGuard, label = "web") {
  const view = await render(
    <GuardHelperSection client={() => Promise.resolve(guard)} hostId={HOST} label={label} />,
  );
  return { view, part: view.getByRole("region", { name: "Guard helper" }) };
}

async function helper(guard: FakeGuard) {
  return (await guard.helperStatus(HOST)).helper;
}

describe("GuardHelperSection", () => {
  it("installs a missing helper from the offer it shows and then shows it installed", async () => {
    const guard = new FakeGuard();
    const { view, part } = await section(guard);
    await expect.element(part).toMatchTextContent("The guard helper is not installed");
    await part.getByRole("button", { name: "Install helper" }).click();
    const dialog = view.getByRole("dialog", { name: "Install guard helper on web" });
    // The offer: host, account, path, version, size, digest and the steps.
    const facts = dialog.getByRole("definition");
    await expect.element(facts.nth(0)).toMatchTextContent("web");
    await expect.element(facts.nth(1)).toMatchTextContent("1000");
    await expect.element(facts.nth(2)).toMatchTextContent(PATH);
    await expect.element(facts.nth(3)).toMatchTextContent(VERSION);
    await expect.element(facts.nth(4)).toMatchTextContent(helperSize(2_000_000));
    await expect.element(facts.nth(5)).toMatchTextContent(SHA256);
    await expect.element(dialog.getByLabelText("Steps")).toMatchTextContent(`rename `);
    expect(dialog.getByRole("textbox").elements()).toHaveLength(0);
    expect(guard.written).toEqual([]);
    await dialog.getByRole("button", { name: "Install helper" }).click();
    await expect.element(dialog).toMatchTextContent(`Guard helper ${VERSION} is installed.`);
    expect(guard.written).toEqual([HOST]);
    expect(guard.consents.map((consent) => consent.path)).toEqual([PATH]);
    await dialog.getByRole("button", { name: "Done" }).click();
    await expect.element(dialog).not.toBeInTheDocument();
    await expect.element(part).toMatchTextContent(`Version ${VERSION} is installed at ${PATH}.`);
    expect(part.getByRole("button").elements()).toHaveLength(0);
  });

  it("asks for the typed host name when the offer needs it and sends it", async () => {
    const guard = new FakeGuard();
    guard.setHost(HOST, { confirmName: "prod-web" });
    const { view, part } = await section(guard, "prod-web");
    await part.getByRole("button", { name: "Install helper" }).click();
    const dialog = view.getByRole("dialog", { name: "Install guard helper on prod-web" });
    const confirm = dialog.getByRole("button", { name: "Install helper" });
    await expect.element(confirm).toHaveAttribute("aria-disabled", "true");
    await confirm.click({ force: true });
    const field = dialog.getByLabelText("Type prod-web to confirm");
    await userEvent.fill(field, "prod-we");
    await expect.element(confirm).toHaveAttribute("aria-disabled", "true");
    expect(guard.consents).toEqual([]);
    await userEvent.fill(field, "prod-web");
    await expect.element(confirm).not.toHaveAttribute("aria-disabled");
    await confirm.click();
    // The fake refuses an install whose typed name is not the host's.
    await expect.element(dialog).toMatchTextContent(`Guard helper ${VERSION} is installed.`);
    expect(guard.written).toEqual([HOST]);
  });

  it("updates an older helper", async () => {
    const guard = new FakeGuard();
    guard.setHost(HOST, { older: "0.4.0" });
    const { view, part } = await section(guard);
    await expect.element(part).toMatchTextContent(`the host has 0.4.0`);
    expect(part.getByRole("button", { name: "Install helper" }).elements()).toHaveLength(0);
    await part.getByRole("button", { name: "Update helper" }).click();
    const dialog = view.getByRole("dialog", { name: "Update guard helper on web" });
    await dialog.getByRole("button", { name: "Update helper" }).click();
    await expect.element(dialog).toMatchTextContent(`Guard helper ${VERSION} is installed.`);
    await dialog.getByRole("button", { name: "Done" }).click();
    await expect.element(part).toMatchTextContent(`Version ${VERSION} is installed`);
  });

  it("offers the install again for a helper that fails its check", async () => {
    const guard = new FakeGuard();
    guard.setHost(HOST, { checkFailed: true });
    const { view, part } = await section(guard);
    await expect.element(part).toMatchTextContent(CHECK_FAILED_REASON);
    await part.getByRole("button", { name: "Install helper again" }).click();
    const dialog = view.getByRole("dialog", { name: "Install guard helper on web" });
    await dialog.getByRole("button", { name: "Install helper" }).click();
    await expect.element(dialog).toMatchTextContent(`Guard helper ${VERSION} is installed.`);
  });

  it("gives only the reason on a Windows host", async () => {
    const guard = new FakeGuard();
    guard.setHost(HOST, { windows: true });
    const { part } = await section(guard);
    await expect.element(part).toMatchTextContent(WINDOWS_REASON);
    expect(part.getByRole("button").elements()).toHaveLength(0);
  });

  it("gives only the reason once an install found the home noexec, though an offer is kept", async () => {
    const guard = new FakeGuard();
    guard.setHost(HOST, { noExec: true });
    const { view, part } = await section(guard);
    await part.getByRole("button", { name: "Install helper" }).click();
    const dialog = view.getByRole("dialog", { name: "Install guard helper on web" });
    await dialog.getByRole("button", { name: "Install helper" }).click();
    await expect.element(dialog.getByRole("alert")).toMatchTextContent(NOEXEC_REASON);
    // Nothing to review again: the reason is all there is.
    expect(dialog.getByRole("button", { name: "Review again" }).elements()).toHaveLength(0);
    await dialog.getByRole("button", { name: "Done" }).click();
    await expect.element(part).toMatchTextContent(NOEXEC_REASON);
    expect(part.getByRole("button").elements()).toHaveLength(0);
    const after = await helper(guard);
    expect(after.state === "unavailable" && after.offer !== null).toBe(true);
  });

  it("reads a host whose files could not be read again on Check again", async () => {
    const guard = new FakeGuard();
    guard.setHost(HOST, { unchecked: true });
    const { part } = await section(guard);
    await expect.element(part).toMatchTextContent(UNCHECKED_REASON);
    guard.setHost(HOST, { unchecked: false });
    await part.getByRole("button", { name: "Check again" }).click();
    await expect.element(part.getByRole("button", { name: "Install helper" })).toBeVisible();
  });

  it("reviews again when the offer no longer matches, and installs the new one", async () => {
    const guard = new FakeGuard();
    const { view, part } = await section(guard);
    await part.getByRole("button", { name: "Install helper" }).click();
    const dialog = view.getByRole("dialog", { name: "Install guard helper on web" });
    await expect.element(dialog.getByRole("button", { name: "Install helper" })).toBeVisible();
    guard.changePolicy(HOST);
    await dialog.getByRole("button", { name: "Install helper" }).click();
    await expect.element(dialog.getByRole("alert")).toMatchTextContent("no longer matches");
    expect(guard.written).toEqual([]);
    await dialog.getByRole("button", { name: "Review again" }).click();
    await dialog.getByRole("button", { name: "Install helper" }).click();
    await expect.element(dialog).toMatchTextContent(`Guard helper ${VERSION} is installed.`);
    expect(guard.written).toEqual([HOST]);
  });

  it("reports a corrupted upload and offers the review again", async () => {
    const guard = new FakeGuard();
    guard.corruptNextUpload();
    const { view, part } = await section(guard);
    await part.getByRole("button", { name: "Install helper" }).click();
    const dialog = view.getByRole("dialog", { name: "Install guard helper on web" });
    await dialog.getByRole("button", { name: "Install helper" }).click();
    await expect.element(dialog.getByRole("alert")).toMatchTextContent("It was removed.");
    await dialog.getByRole("button", { name: "Review again" }).click();
    await dialog.getByRole("button", { name: "Install helper" }).click();
    await expect.element(dialog).toMatchTextContent(`Guard helper ${VERSION} is installed.`);
  });
});

/** The label of the action `state` offers, or null. */
const label = (state: GuardHelperStatusView["helper"]) => helperAction(state)?.label ?? null;

describe("helperAction", () => {
  const offer = {
    version: VERSION,
    sha256: SHA256,
    size: 1,
    account: "1000",
    path: PATH,
    steps: [],
    confirmRequired: false,
    digest: "d",
    update: false,
  };
  const unavailable = (
    code: string,
    action: "install" | "update" | "retry" | null,
    withOffer = true,
  ): GuardHelperStatusView["helper"] => ({
    state: "unavailable",
    code,
    reason: code,
    action,
    offer: withOffer ? offer : null,
  });

  it("follows the backend's action for every status, never the offer alone", () => {
    expect(label(unavailable("not-installed", "install"))).toBe("Install helper");
    expect(label(unavailable("too-old", "update"))).toBe("Update helper");
    expect(label(unavailable("check-failed", "install"))).toBe("Install helper again");
    expect(label(unavailable("no-exec", null))).toBeNull();
    expect(label(unavailable("windows-host", null, false))).toBeNull();
    expect(label(unavailable("unsafe-folder", null, false))).toBeNull();
    expect(label(unavailable("unchecked", null, false))).toBe("Check again");
    expect(label(unavailable("needs-attention", "retry", false))).toBe("Check again");
    // An install with nothing to confirm is no install.
    expect(label(unavailable("not-installed", "install", false))).toBeNull();
    expect(label({ state: "installed", path: PATH, version: VERSION })).toBeNull();
  });
});
