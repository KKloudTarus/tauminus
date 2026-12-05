// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "./inspector.css";
import { useSyncExternalStore } from "react";
import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { Workspace } from "@/features/workspace/workspace.ts";
import { FakeGitClient } from "@/ipc/fake-git.ts";
import type { GitDiffView } from "@/ipc/git.ts";
import { ChangesPanel } from "./ChangesPanel.tsx";
import { GitDiffTab } from "./GitDiffTab.tsx";

it("reads again on reopening the active diff and ignores an older response", async () => {
  const git = new FakeGitClient();
  const workspace = new Workspace(() => {
    throw new Error("Diff must not create a terminal");
  });
  const project = { id: "p", host: null, path: "/demo" };
  const reopen = () => workspace.openDiff(project, "README.md", "staged");
  let first!: (diff: GitDiffView) => void;
  const diff = vi
    .spyOn(git, "diff")
    .mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          first = resolve;
        }),
    )
    .mockResolvedValueOnce({ path: "README.md", origPath: null, content: { kind: "empty" } });
  function ActiveDiff() {
    const snapshot = useSyncExternalStore(workspace.subscribe, workspace.getSnapshot);
    const tab = snapshot.tabs.find((t) => t.id === snapshot.activeTabId)!;
    return (
      <GitDiffTab
        key={JSON.stringify([tab.id, tab.diff!.revision])}
        git={git}
        project={tab.project}
        path={tab.diff!.path}
        scope={tab.diff!.scope}
      />
    );
  }
  reopen();
  const original = workspace.activeTab?.id;
  const view = await render(<ActiveDiff />);
  await vi.waitFor(() => expect(diff).toHaveBeenCalledTimes(1));
  reopen();
  await expect.element(view.getByText("No staged changes. The index matches HEAD.")).toBeVisible();
  expect(workspace.getSnapshot().tabs.map((tab) => tab.id)).toEqual([original]);
  expect(diff.mock.calls).toEqual([
    ["p", "README.md", "staged"],
    ["p", "README.md", "staged"],
  ]);
  first({ path: "README.md", origPath: null, content: { kind: "conflicted" } });
  await new Promise((resolve) => setTimeout(resolve, 0));
  await expect.element(view.getByText("No staged changes. The index matches HEAD.")).toBeVisible();
  expect(view.getByText("Merge conflict.").query()).toBeNull();
  await view.unmount();
  workspace.dispose();
});

it("shows host coordinates across two hunks and switches at the width of the diff", async () => {
  const git = new FakeGitClient();
  const hunks = [
    { old: 3, next: 4 },
    { old: 41, next: 53 },
  ].map(({ old, next }) => ({
    header: "@@ -" + old + ",2 +" + next + ",2 @@",
    oldStart: old,
    newStart: next,
    oldCount: 2,
    newCount: 2,
    lines: [
      { kind: "context" as const, oldLine: old, newLine: next, text: "shared\r", noNewline: false },
      {
        kind: "deletion" as const,
        oldLine: old + 1,
        newLine: null,
        text: "before",
        noNewline: false,
      },
      {
        kind: "addition" as const,
        oldLine: null,
        newLine: next + 1,
        text: "after",
        noNewline: false,
      },
    ],
  }));
  const readDiff = vi.spyOn(git, "diff").mockResolvedValue({
    path: "code.ts",
    origPath: null,
    content: { kind: "patch", hunks, stats: { additions: 2, deletions: 2, binary: false } },
  });
  const renderAt = (width: number) => (
    <div style={{ width }}>
      <GitDiffTab git={git} project="p" path="code.ts" />
    </div>
  );
  const view = await render(renderAt(840));
  await vi.waitFor(() => expect(document.querySelectorAll(".cm-mergeView")).toHaveLength(2), {
    timeout: 10000,
  });
  for (const n of [3, 4, 5, 41, 42, 53, 54])
    expect(
      [...document.querySelectorAll(".cm-lineNumbers .cm-gutterElement")].some(
        (el) => el.textContent === String(n),
      ),
    ).toBe(true);
  await expect.element(view.getByText("+2 \u22122")).toBeVisible();
  await view.rerender(renderAt(720));
  await vi.waitFor(() => expect(document.querySelectorAll(".cm-deletedChunk")).toHaveLength(2));
  expect(document.querySelectorAll('[contenteditable="true"]')).toHaveLength(0);
  expect(document.querySelectorAll(".cm-mergeView")).toHaveLength(0);
  await expect.element(view.getByText(hunks[1]!.header, { exact: true })).toBeVisible();
  expect(document.querySelectorAll(".diff-coordinates")[1]?.textContent).toContain("41\t53");
  expect(document.querySelectorAll(".diff-coordinates")[1]?.textContent).toContain("42\t");
  expect(
    [...document.querySelectorAll(".cm-deletedChunk")].every(
      (el) => !el.textContent.includes("shared"),
    ),
  ).toBe(true);
  expect(readDiff).toHaveBeenCalledOnce();
});

it("reloads the active diff after a commit and preserves unstaged changes", async () => {
  const git = new FakeGitClient();
  await git.stage("p", ["conflict.txt"]);
  const noop = vi.fn<() => void>();
  const view = await render(
    <>
      <GitDiffTab git={git} project="p" path="new name.txt" />
      <GitDiffTab git={git} project="p" path="README.md" scope="unstaged" />
      <ChangesPanel
        git={git}
        project="p"
        projectRoot="/demo"
        toast={noop}
        open={noop}
        reveal={noop}
        onUnavailable={noop}
      />
    </>,
  );
  await vi.waitFor(() =>
    expect(document.querySelectorAll(".cm-editor").length).toBeGreaterThanOrEqual(2),
  );
  await view.getByRole("textbox", { name: /Commit message/ }).fill("Publish staged change");
  await view.getByRole("button", { name: /^Commit/ }).click();
  await expect
    .element(
      view
        .getByRole("region", { name: "Diff for new name.txt" })
        .getByText("No changes. It matches HEAD."),
    )
    .toBeVisible();
  await expect
    .element(
      view
        .getByRole("region", { name: "Diff for README.md" })
        .getByText("Updated content", { exact: true }),
    )
    .toBeVisible();
});

it("mounts only nearby hunk editors and reaches the final coordinates of a long patch", async () => {
  const git = new FakeGitClient();
  const hunks = Array.from({ length: 128 }, (_, i) => ({
    header: "@@ " + i + " @@",
    oldStart: i * 10 + 1,
    newStart: i * 10 + 1,
    oldCount: 1,
    newCount: 1,
    lines: [
      {
        kind: "deletion" as const,
        oldLine: i * 10 + 1,
        newLine: null,
        text: "old " + i,
        noNewline: false,
      },
      {
        kind: "addition" as const,
        oldLine: null,
        newLine: i * 10 + 1,
        text: "new " + i,
        noNewline: false,
      },
    ],
  }));
  vi.spyOn(git, "diff").mockResolvedValue({
    path: "long.ts",
    origPath: null,
    content: { kind: "patch", hunks, stats: { binary: false, additions: 128, deletions: 128 } },
  });
  const view = await render(
    <div style={{ height: 320, width: 840 }}>
      <GitDiffTab git={git} project="p" path="long.ts" />
    </div>,
  );
  await expect.element(view.getByText("new 0", { exact: true })).toBeVisible();
  const panel = view.getByRole("region", { name: "Diff for long.ts" }).element();
  expect(panel.querySelectorAll(".cm-editor").length).toBeLessThan(64);
  panel.scrollTop = panel.scrollHeight;
  await expect.element(view.getByText("new 127", { exact: true })).toBeVisible();
  expect(panel.querySelectorAll(".cm-editor").length).toBeLessThan(64);
  expect(
    panel.querySelector(".git-diff-body section:last-child .cm-lineNumbers")?.textContent,
  ).toContain("1271");
});

it.each(["unified", "split"])(
  "preserves Git's exact blank and newline-only records in %s mode",
  async (mode) => {
    const git = new FakeGitClient();
    const hunks = [
      {
        header: "@@ -0,0 +1 @@",
        oldStart: 0,
        newStart: 1,
        oldCount: 0,
        newCount: 1,
        lines: [
          { kind: "addition" as const, oldLine: null, newLine: 1, text: "", noNewline: false },
        ],
      },
      {
        header: "@@ -4 +3,0 @@",
        oldStart: 4,
        newStart: 3,
        oldCount: 1,
        newCount: 0,
        lines: [
          { kind: "deletion" as const, oldLine: 4, newLine: null, text: "", noNewline: false },
        ],
      },
      {
        header: "@@ -7 +7 @@",
        oldStart: 7,
        newStart: 7,
        oldCount: 1,
        newCount: 1,
        lines: [
          {
            kind: "deletion" as const,
            oldLine: 7,
            newLine: null,
            text: "const oldValue = 1;",
            noNewline: true,
          },
          {
            kind: "addition" as const,
            oldLine: null,
            newLine: 7,
            text: "const newValue = 2;",
            noNewline: false,
          },
        ],
      },
    ];
    vi.spyOn(git, "diff").mockResolvedValue({
      path: "a.ts",
      origPath: null,
      content: { kind: "patch", hunks, stats: { binary: false, additions: 2, deletions: 2 } },
    });
    const view = await render(
      <div style={{ width: mode === "split" ? 820 : 640, height: 500 }}>
        <GitDiffTab git={git} project="p" path="a.ts" />
      </div>,
    );
    const panel = view.getByRole("region", { name: "Diff for a.ts" }).element();
    await vi.waitFor(() =>
      expect(
        panel.querySelectorAll(mode === "split" ? ".diff-exact.split" : ".diff-exact:not(.split)"),
      ).toHaveLength(3),
    );
    expect(
      [...panel.querySelectorAll(".diff-record")].map((row) => [
        row.className,
        row.querySelector(".diff-coordinate")?.textContent,
        row.querySelector("code")?.textContent,
      ]),
    ).toEqual([
      ["diff-record addition", mode === "split" ? "1" : "\t1", ""],
      ["diff-record deletion", mode === "split" ? "4" : "4\t", ""],
      ["diff-record deletion", mode === "split" ? "7" : "7\t", "const oldValue = 1;"],
      ["diff-record addition", mode === "split" ? "7" : "\t7", "const newValue = 2;"],
    ]);
    expect(
      [...panel.querySelectorAll(".diff-record code span")].filter(
        (el) => el.textContent === "const",
      ),
    ).toHaveLength(2);
    expect(panel.querySelectorAll("small")).toHaveLength(1);
    expect(
      panel.querySelector("small")?.previousElementSibling?.classList.contains("deletion"),
    ).toBe(true);
  },
);

it("refreshes an open staged deletion after an external commit and keeps connection failures visible", async () => {
  const git = new FakeGitClient();
  const before = await git.status("p", "manual");
  const path = "removed.txt";
  let committed = false;
  let offline = false;
  let projectRemoved = false;
  const entry = { path, state: "deleted" as const, origPath: null, exactPath: true, staged: true };
  vi.spyOn(git, "status").mockImplementation(async () => ({
    ...before,
    entries: committed ? [] : [entry],
    branch: { ...before.branch, oid: committed ? "2222222" : before.branch.oid },
  }));
  vi.spyOn(git, "diff").mockImplementation(async () => {
    if (projectRemoved) throw Object.assign(new Error("Project removed"), { code: "not_found" });
    if (offline) throw Object.assign(new Error("Connection lost"), { code: "connect_failed" });
    if (committed) throw Object.assign(new Error("File absent"), { code: "git_file_absent" });
    return {
      path,
      origPath: null,
      metadata: ["deleted file mode 100644"],
      content: { kind: "patch", hunks: [], stats: { additions: 0, deletions: 1, binary: false } },
    };
  });
  const noop = vi.fn<() => void>();
  const view = await render(
    <>
      <ChangesPanel
        git={git}
        project="p"
        projectRoot="/demo"
        toast={noop}
        open={noop}
        reveal={noop}
        onUnavailable={noop}
      />
      <GitDiffTab git={git} project="p" path={path} scope="staged" />
    </>,
  );
  await expect.element(view.getByText("deleted file mode 100644")).toBeVisible();
  committed = true;
  await view.getByRole("button", { name: "Refresh" }).click();
  await expect.element(view.getByText("Working tree clean")).toBeVisible();
  await expect.element(view.getByText("No staged changes. The index matches HEAD.")).toBeVisible();
  offline = true;
  await view.getByRole("button", { name: "Refresh" }).click();
  await expect.element(view.getByRole("alert")).toHaveTextContent("Connection lost");
  offline = false;
  projectRemoved = true;
  await view.getByRole("button", { name: "Refresh" }).click();
  await expect.element(view.getByRole("alert")).toHaveTextContent("Project removed");
  await view.unmount();
  projectRemoved = false;
  // The backend has verified literal absence in status, the index and the worktree.
  // A saved diff may first mount after another tab has committed the deletion.
  const restored = await render(<GitDiffTab git={git} project="p" path={path} scope="staged" />);
  await expect
    .element(restored.getByText("No staged changes. The index matches HEAD."))
    .toBeVisible();
  await restored.unmount();
});
