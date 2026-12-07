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
  OS_LOOKUP,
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

  it("lists the backend's steps in order with their transport and their case", async () => {
    const guard = new FakeGuard();
    const state = await helper(guard);
    const steps = state.state === "unavailable" ? (state.offer?.steps ?? []) : [];
    expect(steps.length).toBeGreaterThan(0);
    const { view, part } = await section(guard);
    await part.getByRole("button", { name: "Install helper" }).click();
    const dialog = view.getByRole("dialog", { name: "Install guard helper on web" });
    const list = dialog.getByRole("list", { name: "Steps" });
    const items = list.getByRole("listitem");
    await expect.element(items.nth(steps.length - 1)).toBeInTheDocument();
    expect(items.elements()).toHaveLength(steps.length);
    // Each item is the offer's step at the same place: its transport, its
    // action and, for a step that runs only in some case, that case.
    for (const [index, step] of steps.entries()) {
      const text = items.nth(index).element().textContent ?? "";
      expect(text).toBe(
        `${step.transport === "sftp" ? "SFTP" : "SSH exec"} ${step.action}${step.when ?? ""}`,
      );
    }
    const texts = items.elements().map((item) => item.textContent ?? "");
    const partial = `${PATH}.partial-<16 random hex>`;
    // The SSH exec lines: the conditional removal of an earlier partial and of
    // a file an earlier install moved aside, the adapter's system lookup, the
    // run of the partial before the link and the run of the published file
    // after it.
    const rm = texts.findIndex((text) => text.startsWith("SSH exec rm -f -- "));
    expect(texts[rm]).toContain("an earlier install left");
    expect(texts[rm + 1]).toMatch(/^SSH exec rm -f -- \S+\.failed-<seconds>-<16 hex>/);
    expect(texts[rm + 1]).toContain("an earlier install moved aside");
    const lookup = texts.indexOf(`SSH exec ${OS_LOOKUP}`);
    const create = texts.findIndex((text) => text.startsWith("SFTP create "));
    const first = texts.indexOf(`SSH exec ${partial} version`);
    // The publish is a link the server refuses while anything is at the path.
    const link = texts.findIndex((text) =>
      text.startsWith(`SFTP hardlink@openssh.com ${partial} ${PATH}`),
    );
    expect(texts[link + 1]?.startsWith(`SFTP remove ${partial}right after the link`)).toBe(true);
    const last = texts.indexOf(`SSH exec ${PATH} version`);
    expect([rm, lookup, create, first, link, last].every((at) => at >= 0)).toBe(true);
    expect(rm + 1 < lookup && lookup < create && create < first).toBe(true);
    expect(first < link && link < last).toBe(true);
    // The read-only lookups are listed apart, and said to be a summary.
    await expect.element(dialog).toMatchTextContent("These lookups change nothing");
    const lookups = dialog.getByRole("list", { name: "Read-only lookups" }).getByRole("listitem");
    await expect.element(lookups.nth(0)).toMatchTextContent("SSH exec uname -sm");
    await expect.element(dialog).not.toMatchTextContent("No shell command");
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
    lookups: [],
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
