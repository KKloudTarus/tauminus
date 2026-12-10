// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { Workbench } from "@/app/workbench.ts";
import { fakeSessions } from "@/ipc/fake.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import { afterEach, expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";
import type { GitStatusView } from "@/ipc/git.ts";
import type { TaskCheckoutSelection } from "@/ipc/projects.ts";
import { CompareTaskWorktrees } from "./CompareTaskWorktrees.tsx";

const project = { id: "notes", path: "/notes", host: null };
const tree = (name: string) => ({
  branch: "task/" + name,
  path: "/notes-task-" + name,
  identity: "instance-" + name,
});
const first = tree("first"),
  second = tree("second");
const selection = (entry: typeof first) => ({
  projectId: project.id,
  projectPath: project.path,
  ...entry,
});
const status = (s: TaskCheckoutSelection): GitStatusView => ({
  repoRoot: s.path,
  branch: { name: s.branch, oid: s.identity, upstream: null, detached: false, ahead: 0, behind: 0 },
  entries: [
    {
      path: "notes.txt",
      origPath: null,
      state: "modified",
      staged: s.identity === first.identity,
      exactPath: true,
    },
  ],
  stale: false,
  truncated: false,
});
const shells: Workbench[] = [];
afterEach(() => {
  for (const shell of shells.splice(0)) shell.dispose();
});
function receiver() {
  const shell = new Workbench({
    sessions: fakeSessions,
    hosts: fakeHosts(),
    vault: fakeVault(),
    userAgent: navigator.userAgent,
    root: document.documentElement,
    clipboard: undefined,
    storage: undefined,
  });
  shells.push(shell);
  const taskStatus = vi
    .spyOn(shell.projects, "taskStatus")
    .mockImplementation(async (s) => status(s));
  const taskDiff = vi.spyOn(shell.projects, "taskDiff").mockImplementation(async (s, path) => ({
    path,
    origPath: null,
    metadata: [s.identity],
    content: { kind: "empty" },
  }));
  vi.spyOn(shell.projects, "taskCommittedDiff").mockImplementation(async (s, base) => [
    "ancestor",
    s.identity,
    [
      {
        path: "notes.txt",
        origPath: null,
        content: {
          kind: "patch",
          stats: { additions: 1, deletions: 1, binary: false },
          hunks: [
            {
              header: "@@ -1 +1 @@",
              oldStart: 1,
              newStart: 1,
              oldCount: 1,
              newCount: 1,
              lines: [
                { kind: "deletion", oldLine: 1, newLine: null, noNewline: false, text: base },
                { kind: "addition", oldLine: null, newLine: 1, noNewline: false, text: s.branch },
              ],
            },
          ],
        },
      },
    ],
  ]);
  return { shell, taskStatus, taskDiff };
}

it("shows the distinct committed patches of two clean checkouts", async () => {
  const reads = receiver();
  reads.taskStatus.mockImplementation(async (s) => ({ ...status(s), entries: [] }));
  await render(
    <CompareTaskWorktrees
      entries={[first, second]}
      project={project}
      shell={reads.shell}
      onClose={() => {}}
    />,
  );
  await page.getByRole("textbox", { name: "Base branch for committed changes" }).fill("main");
  await page.getByRole("button", { name: "Refresh comparison" }).click();
  await Promise.all(
    [first, second].map(async (entry) => {
      const pane = page.getByRole("region", { name: entry.branch });
      await expect.element(pane.getByText("No working tree or staged changes.")).toBeVisible();
      await expect
        .element(pane.getByRole("button", { name: "Add note on line 1", exact: true }))
        .toBeVisible();
    }),
  );
});

it("compares the two selected checkouts and reads each file from its own checkout and index", async () => {
  const reads = receiver();
  await render(
    <CompareTaskWorktrees
      entries={[first, second]}
      project={project}
      shell={reads.shell}
      onClose={() => {}}
    />,
  );
  const left = page.getByRole("region", { name: first.branch }),
    right = page.getByRole("region", { name: second.branch });
  await left.getByRole("button", { name: /notes.txt.*Staged/ }).click();
  await right.getByRole("button", { name: /notes.txt.*Working tree/ }).click();
  await vi.waitFor(() =>
    expect(reads.taskDiff.mock.calls).toEqual([
      [selection(first), "notes.txt", "staged"],
      [selection(second), "notes.txt", "unstaged"],
    ]),
  );
  await page.getByRole("textbox", { name: "Base branch for committed changes" }).fill("main");
  await page.getByRole("button", { name: "Refresh comparison" }).click();
  await expect
    .element(left.getByRole("button", { name: "Add note on line 1", exact: true }))
    .toBeVisible();
  await expect
    .element(right.getByRole("button", { name: "Add note on line 1", exact: true }))
    .toBeVisible();
});

it("discards late status and requires a new selection for the replacement at the same path", async () => {
  const reads = receiver();
  let finish!: (value: GitStatusView) => void;
  reads.taskStatus.mockImplementationOnce(
    () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
  );
  const props = { project, shell: reads.shell, onClose: () => {} };
  const view = await render(<CompareTaskWorktrees {...props} entries={[first, second]} />);
  await vi.waitFor(() => expect(reads.taskStatus).toHaveBeenCalledWith(selection(first)));
  const replacement = { ...first, identity: "replacement" };
  await view.rerender(<CompareTaskWorktrees {...props} entries={[replacement, second]} />);
  finish(status(selection(first)));
  await expect
    .element(page.getByRole("alert"))
    .toHaveTextContent("The selected checkout changed. Choose a worktree again.");
  expect(reads.taskStatus).not.toHaveBeenCalledWith(selection(replacement));
  expect(page.getByRole("region", { name: first.branch }).elements()).toHaveLength(0);
  await page.getByRole("button", { name: "First worktree" }).click();
  await page.getByRole("option", { name: first.branch }).click();
  await expect
    .element(page.getByRole("region", { name: first.branch }).getByText("replacement"))
    .toBeVisible();
  expect(reads.taskStatus).toHaveBeenCalledWith(selection(replacement));
});
