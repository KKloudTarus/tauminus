// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";

import type {
  CloudMachineAsk,
  CloudMachineScope,
  CloudMachinesClient,
  CloudMachineView,
} from "@/ipc/cloud-machines.ts";
import { type ProjectView, SessionCommandError } from "@/ipc/index.ts";
import { CloudMachinesDialog } from "./CloudMachinesDialog.tsx";
import { CloudMachinesStore } from "./cloud-machines-store.ts";

const scope = { profile: "fixture", account: "012345678901", region: "us-east-1" };
const local: ProjectView = {
  id: "project-1",
  name: "Docs",
  path: "/work/docs",
  host: null,
  hostKnown: true,
  home: false,
  order: 0,
  origin: { kind: "manual" },
};
const machine: CloudMachineView = {
  scope,
  worktree: local.id,
  instanceId: "i-01234567",
  clientToken: "receipt-1",
  expiresAt: 2_100_000_000,
  address: "192.0.2.5",
};
const pin = {
  configPath: "/fixtures/pinned ssh/config",
  address: "192.0.2.5",
  hostKey: "ssh-ed25519 fixture",
};
const cancelled = new SessionCommandError({ code: "cancelled", message: "Cancelled" });

function fixture() {
  return {
    scopes: vi.fn<CloudMachinesClient["scopes"]>(async (): Promise<CloudMachineScope[]> => [scope]),
    list: vi.fn<CloudMachinesClient["list"]>(
      async (_scope: CloudMachineScope): Promise<CloudMachineView[]> => [],
    ),
    create: vi.fn<CloudMachinesClient["create"]>(async (_ask: CloudMachineAsk) => machine),
    terminate: vi.fn<CloudMachinesClient["terminate"]>(async (_machine: CloudMachineView) => {}),
    ssh: vi.fn<CloudMachinesClient["ssh"]>(async (_machine: CloudMachineView) => pin),
  } satisfies CloudMachinesClient;
}

async function show(client: CloudMachinesClient) {
  const store = new CloudMachinesStore(client);
  const notify = vi.fn<(message: string) => void>();
  await store.startup(notify);
  await render(
    <CloudMachinesDialog
      store={store}
      projects={[local, { ...local, id: "remote", name: "Remote", host: "host-1" }]}
      onClose={() => {}}
    />,
  );
  return notify;
}
const button = (name: string) => page.getByRole("button", { name, exact: true });

it("reviews a billable launch for the selected local project and keeps the form after cancellation", async () => {
  const client = fixture();
  client.create.mockRejectedValueOnce(cancelled);
  await show(client);
  await button("New EC2 machine").click();
  await expect.element(page.getByText("Launch one billable", { exact: false })).toBeVisible();
  await expect.element(page.getByText(/stopped or fails to boot/u)).toBeVisible();
  await expect.element(page.getByText(/retain EBS volumes after termination/u)).toBeVisible();
  await expect.element(page.getByText("tauminus:worktree", { exact: true })).toBeVisible();
  await expect
    .element(page.getByText(/cloud-init, systemd and an Ed25519 SSH host key/u))
    .toBeVisible();
  await button("Local worktree").click();
  expect(page.getByRole("option", { name: /Remote/u }).elements()).toHaveLength(0);
  await page.getByRole("option", { name: /Docs/u }).click();
  await page.getByLabelText("AWS CLI profile", { exact: true }).fill(scope.profile);
  await page.getByLabelText("AWS account ID", { exact: true }).fill(scope.account);
  await page.getByLabelText("AWS region", { exact: true }).fill(scope.region);
  await page.getByLabelText("Linux AMI ID", { exact: true }).fill("ami-12345678");
  await page.getByLabelText("Instance type", { exact: true }).fill("t3.micro");
  await page.getByLabelText("Subnet ID", { exact: true }).fill("subnet-12345678");
  await page.getByLabelText("Security group ID", { exact: true }).fill("sg-12345678");
  await page.getByLabelText("Existing EC2 key pair name", { exact: true }).fill("dev-key");
  await page.getByLabelText("Expiry (hours)", { exact: true }).fill("25");
  await button("Review launch").click();
  expect(client.create).not.toHaveBeenCalled();
  await page.getByLabelText("Expiry (hours)", { exact: true }).fill("2");
  await button("Review launch").click();
  await expect.element(page.getByText("Cancelled.", { exact: true })).toBeVisible();
  expect(client.create).toHaveBeenCalledExactlyOnceWith({
    scope,
    worktree: local.id,
    imageId: "ami-12345678",
    instanceType: "t3.micro",
    subnetId: "subnet-12345678",
    securityGroupId: "sg-12345678",
    keyName: "dev-key",
    ttlHours: 2,
  });
  await button("Review launch").click();
  await expect.element(page.getByText(machine.instanceId, { exact: true })).toBeVisible();
  expect(client.ssh).not.toHaveBeenCalled();
  expect(client.terminate).not.toHaveBeenCalled();
});

it("keeps successful scope results alongside scan failures and uses the selected instance receipt", async () => {
  const other = { ...scope, region: "us-west-2" };
  const target = { ...machine, scope: other, clientToken: "other-receipt" };
  const denied = { ...scope, account: "111111111111" };
  const client = fixture();
  let terminating = false;
  client.scopes.mockResolvedValue([scope, denied, other]);
  client.list.mockImplementation(async (checked) => {
    if (checked.account === denied.account) throw new Error("Account unavailable");
    return checked.region === scope.region ? [machine] : terminating ? [] : [target];
  });
  client.terminate.mockRejectedValueOnce(cancelled).mockImplementation(async () => {
    terminating = true;
  });
  const notify = await show(client);
  expect(notify).toHaveBeenCalledExactlyOnceWith(
    "2 tagged EC2 instances found. Some AWS inventory checks failed. Open Worktree machines in the Hosts menu to review.",
  );
  await expect
    .element(page.getByRole("alert"))
    .toHaveTextContent("111111111111 · us-east-1 · fixture: Account unavailable");
  const second = page.getByRole("listitem").filter({ hasText: "us-west-2" });
  await second.getByRole("button", { name: "Review termination" }).click();
  await expect.element(page.getByText("Cancelled.", { exact: true })).toBeVisible();
  expect(client.terminate).toHaveBeenCalledExactlyOnceWith(target);
  await expect.element(second).toBeVisible();
  await second.getByRole("button", { name: "Review termination" }).click();
  await expect
    .element(page.getByText(`EC2 accepted termination for ${machine.instanceId}.`))
    .toBeVisible();
  await expect.element(second).not.toBeInTheDocument();
  await expect.element(page.getByRole("listitem").filter({ hasText: "us-east-1" })).toBeVisible();
});

it("counts one instance across AWS profile aliases and cleans up with its successful scope", async () => {
  const alias = { ...scope, profile: "alias" };
  const client = fixture();
  client.scopes.mockResolvedValue([scope, alias]);
  client.list.mockImplementation(async (listed) => [{ ...machine, scope: listed }]);
  client.terminate.mockRejectedValueOnce(cancelled);
  const notify = await show(client);
  expect(notify).toHaveBeenCalledExactlyOnceWith(
    "1 tagged EC2 instance found. Open Worktree machines in the Hosts menu to review.",
  );
  expect(page.getByRole("listitem").elements()).toHaveLength(1);
  await button("Review termination").click();
  expect(client.terminate).toHaveBeenCalledExactlyOnceWith(machine);
  await expect.element(page.getByText("Cancelled.", { exact: true })).toBeVisible();
});

it("only displays a pinned SSH config after the selected instance's console check succeeds", async () => {
  const client = fixture();
  client.list.mockResolvedValue([machine]);
  client.ssh.mockRejectedValueOnce(new Error("Console key not ready"));
  await show(client);
  expect(client.ssh).not.toHaveBeenCalled();
  await button("Prepare pinned SSH").click();
  await expect.element(page.getByRole("alert")).toHaveTextContent("Console key not ready");
  expect(page.getByText(pin.configPath).elements()).toHaveLength(0);
  await button("Prepare pinned SSH").click();
  expect(client.ssh).toHaveBeenCalledWith(machine);
  await expect.element(page.getByText(pin.configPath)).toBeVisible();
  await expect.element(page.getByText(pin.hostKey)).toBeVisible();
  client.list.mockResolvedValue([{ ...machine, clientToken: "replacement", address: null }]);
  await button("Refresh inventory").click();
  await expect.element(page.getByText(pin.configPath)).not.toBeInTheDocument();
  await expect.element(button("Prepare pinned SSH")).toHaveAttribute("aria-disabled", "true");
});

it("finds tagged instances in a user-specified scope with no saved scope", async () => {
  const client = fixture();
  client.scopes.mockResolvedValue([]);
  client.list.mockResolvedValue([machine]);
  await show(client);
  expect(client.list).not.toHaveBeenCalled();
  await page.getByText("Check another AWS account or region").click();
  await page.getByLabelText("AWS CLI profile").fill(scope.profile);
  await page.getByLabelText("AWS account ID").fill(scope.account);
  await page.getByLabelText("AWS region").fill(scope.region);
  await button("Find tagged instances").click();
  expect(client.list).toHaveBeenCalledExactlyOnceWith(scope);
  await expect.element(page.getByText(machine.instanceId, { exact: true })).toBeVisible();
  expect(client.create).not.toHaveBeenCalled();
  expect(client.terminate).not.toHaveBeenCalled();
});
