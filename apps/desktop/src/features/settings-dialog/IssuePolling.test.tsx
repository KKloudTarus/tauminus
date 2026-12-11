// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { Workbench } from "@/app/workbench.ts";
import { watchIssues } from "@/features/agents/issue-polling.ts";
import { fakeSessionsOver } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { polling } from "@/ipc/polling.ts";
import { IssuePolling } from "./IssuePolling.tsx";

const shells: Workbench[] = [];
afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
  for (const shell of shells.splice(0)) shell.dispose();
});

async function localProject() {
  const projects = fakeProjects({ home: "/home/me", folders: [{ host: null, path: "/work" }] });
  const sessions = fakeSessionsOver(projects);
  const shell = new Workbench({
    sessions,
    projects,
    hosts: fakeHosts(),
    vault: fakeVault(),
    userAgent: "test",
    storage: undefined,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(shell);
  const { added } = await shell.projects.add({ path: "/work", name: "Work" });
  return { shell, id: added.id, sessions };
}

it.each([
  ["GitHub", "github", "GitHub owner/repository", "org/work"],
  ["Linear", "linear", "Linear project UUID", "12345678-1234-4234-8234-123456789abc"],
] as const)(
  "enables and stops %s polling on the user's action",
  async (name, provider, label, source) => {
    const { shell, id } = await localProject();
    vi.spyOn(polling, "target").mockResolvedValue(null);
    const configure = vi.spyOn(polling, "configure").mockResolvedValue(null);
    const screen = await render(<IssuePolling shell={shell} />);
    const group = screen.getByRole("group", { name, exact: true });
    const enable = group.getByRole("button", { name: `Enable ${name} polling` });
    await expect.element(enable).toBeDisabled();
    await expect
      .element(enable)
      .toHaveAccessibleDescription(
        /issue reference and author ID.*last checked position.*CLI stays signed in/s,
      );
    await group.getByLabelText(label).fill(source);
    await group.getByRole("combobox").selectOptions(id);
    expect(configure).not.toHaveBeenCalled();
    await enable.click();
    expect(configure).toHaveBeenCalledExactlyOnceWith(provider, { source, projectId: id });
    await group.getByRole("button", { name: `Stop ${name} polling` }).click();
    expect(configure).toHaveBeenLastCalledWith(provider, null);
  },
);

it("keeps an uncertain issue pending until the user explicitly skips that attempt", async () => {
  const { shell, id } = await localProject();
  const target = { projectId: id, source: "org/work" };
  const read = vi
    .spyOn(polling, "target")
    .mockImplementation(async (provider) =>
      provider === "github"
        ? { ...target, recovery: { attemptId: "original", label: "org/work#2" } }
        : null,
    );
  const skip = vi.spyOn(polling, "skipUncertain").mockResolvedValue(null);
  const configure = vi.spyOn(polling, "configure");
  const screen = await render(<IssuePolling shell={shell} />);
  const group = screen.getByRole("group", { name: "GitHub", exact: true });
  await expect.element(group.getByText(/agent started for org\/work#2/)).toBeVisible();
  expect(skip).not.toHaveBeenCalled();
  read.mockResolvedValue(target);
  await group.getByRole("button", { name: "Skip interrupted issue and continue" }).click();
  expect(skip).toHaveBeenCalledExactlyOnceWith("github", "original");
  expect(configure).not.toHaveBeenCalled();
  await expect.element(group.getByRole("status")).not.toBeInTheDocument();
  await expect.element(group.getByRole("button", { name: "Stop GitHub polling" })).toBeEnabled();
});

it("lets the user refresh after the initial subscription read fails", async () => {
  const { shell, id } = await localProject();
  const read = vi.spyOn(polling, "target").mockRejectedValue(new Error("Read failed"));
  const configure = vi.spyOn(polling, "configure");
  const screen = await render(<IssuePolling shell={shell} />);
  const group = screen.getByRole("group", { name: "GitHub", exact: true });
  await expect.element(group.getByRole("alert")).toHaveTextContent("Read failed");
  read.mockResolvedValue({ source: "org/work", projectId: id });
  await group.getByRole("button", { name: "Refresh GitHub subscription" }).click();
  await expect.element(group.getByRole("button", { name: "Stop GitHub polling" })).toBeEnabled();
  await expect.element(group.getByRole("alert")).not.toBeInTheDocument();
  expect(configure).not.toHaveBeenCalled();
});

it("removes an acknowledged skip even when the subscription read fails", async () => {
  const { shell, id } = await localProject();
  const target = { source: "org/work", projectId: id };
  const read = vi.spyOn(polling, "target").mockResolvedValue({
    ...target,
    recovery: { attemptId: "original", label: "org/work#2" },
  });
  const skip = vi.spyOn(polling, "skipUncertain").mockResolvedValue(null);
  const screen = await render(<IssuePolling shell={shell} />);
  const group = screen.getByRole("group", { name: "GitHub", exact: true });
  const action = group.getByRole("button", { name: "Skip interrupted issue and continue" });
  await expect.element(action).toBeEnabled();
  let rejectRead!: (reason: Error) => void;
  const pendingRead = new Promise<never>((_, reject) => {
    rejectRead = reject;
  });
  read.mockReturnValueOnce(pendingRead).mockResolvedValue(target);
  await action.click();
  await expect.element(action).not.toBeInTheDocument();
  rejectRead(new Error("Read failed"));
  await expect.element(group.getByRole("alert")).toHaveTextContent("Read failed");
  await expect.element(action).not.toBeInTheDocument();
  await group.getByRole("button", { name: "Refresh GitHub subscription" }).click();
  await expect.element(group.getByRole("button", { name: "Stop GitHub polling" })).toBeEnabled();
  await expect.element(group.getByRole("alert")).not.toBeInTheDocument();
  expect(skip).toHaveBeenCalledExactlyOnceWith("github", "original");
});

it("opens both providers' foreground sessions once when their polls complete together", async () => {
  const { shell, id, sessions } = await localProject();
  const receiver = vi.spyOn(sessions, "open");
  const read = vi.spyOn(polling, "next").mockImplementation(async (provider) => ({
    projectId: id,
    folder: "/work",
    label: provider === "github" ? "org/work#2" : "APP-2",
    ticket: { provider, id: provider },
  }));
  const open = vi.spyOn(shell.tabs, "openPlainAgent");
  vi.useFakeTimers();
  const stop = watchIssues(shell);
  try {
    await vi.advanceTimersByTimeAsync(0);
    expect(open).toHaveBeenCalledWith(
      {
        hostId: null,
        projectId: id,
        folder: "/work",
        pollTicket: { provider: "github", id: "github" },
        cli: "claude-code",
        args: [],
        executable: null,
      },
      "GitHub · org/work#2",
      "This computer",
    );
    await vi.advanceTimersByTimeAsync(60_000);
    expect(read).toHaveBeenCalledTimes(4);
    expect(open).toHaveBeenCalledTimes(2);
    expect(receiver.mock.calls.map(([spec]) => spec.kind)).toEqual(["plain-agent", "plain-agent"]);
  } finally {
    stop();
  }
  await vi.advanceTimersByTimeAsync(60_000);
  expect(read).toHaveBeenCalledTimes(4);
});

it("retries an unclaimed issue in the same pane after its launcher is repaired", async () => {
  const { shell, id, sessions } = await localProject();
  const receiver = vi
    .spyOn(sessions, "open")
    .mockRejectedValueOnce(new Error("Host Tools inventory unavailable"))
    .mockRejectedValueOnce(new Error("Host Tools inventory unavailable"));
  vi.spyOn(polling, "next").mockImplementation(async (provider) =>
    provider === "linear"
      ? null
      : {
          projectId: id,
          folder: "/work",
          label: "org/work#2",
          ticket: { provider, id: "same" },
        },
  );
  const openTab = vi.spyOn(shell.tabs, "openPlainAgent");
  vi.useFakeTimers();
  const stop = watchIssues(shell);
  try {
    await vi.advanceTimersByTimeAsync(0);
    await vi.advanceTimersByTimeAsync(60_000);
    await vi.advanceTimersByTimeAsync(60_000);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(openTab).toHaveBeenCalledTimes(1);
    expect(receiver).toHaveBeenCalledTimes(3);
    await receiver.mock.results[2]!.value;
    await expect
      .poll(() => shell.workspace.terminal(shell.workspace.activeTab!.focused)?.getStatus().kind)
      .toBe("running");
  } finally {
    stop();
  }
});

it("recovers a pending issue after its failed pane is closed", async () => {
  const { shell, id, sessions } = await localProject();
  const launches = vi.spyOn(sessions, "open").mockRejectedValueOnce(new Error("Missing agent"));
  let sequence = 1;
  vi.spyOn(polling, "next").mockImplementation(async (provider) =>
    provider !== "github"
      ? null
      : {
          projectId: id,
          folder: "/work",
          label: `org/work#${sequence}`,
          ticket: { provider, id: String(sequence) },
        },
  );
  const tabs = vi.spyOn(shell.tabs, "openPlainAgent");
  vi.useFakeTimers();
  const stop = watchIssues(shell);
  try {
    await vi.advanceTimersByTimeAsync(0);
    const failed = shell.workspace.activeTab!;
    await expect
      .poll(() => shell.workspace.terminal(failed.focused)?.getStatus().kind)
      .toBe("failed");
    shell.workspace.closeTab(failed.id);
    await vi.advanceTimersByTimeAsync(60_000);
    await launches.mock.results[1]!.value;
    await vi.advanceTimersByTimeAsync(60_000);
    expect(tabs).toHaveBeenCalledTimes(2);
    sequence = 2;
    await vi.advanceTimersByTimeAsync(60_000);
    await launches.mock.results[2]!.value;
    expect(tabs).toHaveBeenCalledTimes(3);
    expect(launches).toHaveBeenCalledTimes(3);
  } finally {
    stop();
  }
});
