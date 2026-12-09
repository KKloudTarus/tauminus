// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { page } from "vitest/browser";
import { render } from "vitest-browser-react";
import type { GitStatusView } from "@/ipc/git.ts";
import type { ProjectsClient, TaskCheckoutSelection } from "@/ipc/projects.ts";
import { CompareTaskWorktrees } from "./CompareTaskWorktrees.tsx";

const project = { id: "notes", path: "/notes" };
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
function receiver() {
  return {
    taskStatus: vi.fn<ProjectsClient["taskStatus"]>(async (s) => status(s)),
    taskDiff: vi.fn<ProjectsClient["taskDiff"]>(async (s, path) => ({
      path,
      origPath: null,
      metadata: [s.identity],
      content: { kind: "empty" },
    })),
    taskPullRequestText: vi.fn<ProjectsClient["taskPullRequestText"]>(
      async (s, base) => s.branch + " compared with " + base,
    ),
  };
}

it("compares the two selected checkouts and reads each file from its own checkout and index", async () => {
  const reads = receiver();
  await render(
    <CompareTaskWorktrees
      entries={[first, second]}
      project={project}
      reads={reads}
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
  await expect.element(left.getByText("task/first compared with main")).toBeVisible();
  await expect.element(right.getByText("task/second compared with main")).toBeVisible();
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
  const props = { project, reads, onClose: () => {} };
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
