// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
import { expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { userEvent } from "vitest/browser";
import { FakeGitClient } from "@/ipc/fake-git.ts";
import { FakeProjectFilesClient } from "@/ipc/fake-project-files.ts";
import { notifyGitRefresh } from "@/ipc/git-refresh.ts";
import { ChangesPanel } from "./ChangesPanel.tsx";
const stable = () => {};
async function setup(git = new FakeGitClient()) {
  const toast = vi.fn<(text: string) => void>();
  const open = vi.fn<(path: string, scope: string) => void>();
  const reveal = vi.fn<(path: string) => void>();
  const view = await render(
    <ChangesPanel
      project="p"
      projectRoot="/demo"
      git={git}
      onUnavailable={stable}
      toast={toast}
      open={open}
      reveal={reveal}
    />,
  );
  return { git, view, toast, open, reveal };
}
it("groups real status entries, identifies conflicts, and moves an unversioned row into Staged", async () => {
  const { view, open } = await setup();
  await expect
    .element(view.getByText("Resolve", { exact: true }))
    .toHaveAttribute("title", "Resolve the conflict markers, then stage");
  expect(
    [...document.querySelectorAll(".changes-panel section")].map((e) =>
      e.getAttribute("aria-label"),
    ),
  ).toEqual(["Merge conflicts", "Staged", "Changes", "Unversioned files"]);
  expect(document.querySelector('[aria-label="Merge conflicts"] input')).toBeNull();
  await expect.element(view.getByLabelText("conflicted", { exact: true })).toHaveTextContent("U");
  await view.getByRole("checkbox", { name: "Stage new notes.txt", exact: true }).click();
  await expect
    .element(view.getByRole("checkbox", { name: "Unstage new notes.txt", exact: true }))
    .toBeChecked();
  await view.getByTitle("new notes.txt", { exact: true }).click();
  expect(open).toHaveBeenCalledWith("new notes.txt", "staged");
  expect(document.querySelector(".changes-panel")?.textContent).not.toMatch(/discard|revert/iu);
});
it("requires staged files and a message, then commits with Ctrl+Enter", async () => {
  const git = new FakeGitClient();
  await git.stage("p", ["conflict.txt"]);
  await git.unstage("p", ["conflict.txt", "new name.txt"]);
  const toast = vi.fn<(text: string) => void>();
  const view = await render(
    <ChangesPanel
      project="p"
      projectRoot="/demo"
      git={git}
      onUnavailable={stable}
      toast={toast}
      open={stable}
      reveal={stable}
    />,
  );
  await expect.element(view.getByText("Stage at least one file")).toBeVisible();
  await view.getByRole("checkbox", { name: "Stage new notes.txt", exact: true }).click();
  await expect.element(view.getByText("Write a commit message")).toBeVisible();
  await view.getByRole("textbox").fill("First line\nDetails");
  await userEvent.keyboard("{Control>}{Enter}{/Control}");
  await vi.waitFor(() =>
    expect(toast).toHaveBeenCalledWith("Committed 1 file to main: First line"),
  );
  await expect.element(view.getByText("Stage at least one file")).toBeVisible();
});
it("refreshes for a successful project file save and project command end", async () => {
  const { git, view } = await setup();
  await expect.element(view.getByText("Resolve", { exact: true })).toBeVisible();
  const status = vi.spyOn(git, "status");
  const files = new FakeProjectFilesClient();
  await files.write("p", "hello", "saved");
  await vi.waitFor(() => expect(status).toHaveBeenCalledWith("p", "editorSaved"));
  notifyGitRefresh("other", "commandEnded");
  notifyGitRefresh("p", "commandEnded");
  await vi.waitFor(() => expect(status).toHaveBeenCalledWith("p", "commandEnded"));
  expect(status).toHaveBeenCalledTimes(2);
});
it.each([false, true])(
  "automatically totals 33 text files with binary present = %s",
  async (binary) => {
    const git = new FakeGitClient();
    const status = await git.status("p", "manual");
    const paths = Array.from({ length: 33 }, (_, i) => "file" + i);
    if (binary) paths.push("photo.png");
    status.entries = paths.map((path) => ({
      path,
      state: "modified",
      staged: false,
      exactPath: true,
      origPath: null,
    }));
    vi.spyOn(git, "status").mockResolvedValue(status);
    let active = 0,
      peak = 0;
    vi.spyOn(git, "diff").mockImplementation(async (_, path) => {
      peak = Math.max(peak, ++active);
      await new Promise((resolve) => setTimeout(resolve, 1));
      active--;
      const stats = { additions: 3, deletions: 1, binary: path === "photo.png" };
      return {
        path,
        origPath: null,
        content: stats.binary ? { kind: "binary", stats } : { kind: "patch", hunks: [], stats },
      };
    });
    const { view } = await setup(git);
    const total = "+99 \u221233" + (binary ? " (partial)" : "");
    await expect
      .element(
        view
          .getByRole("region", { name: "Changes", exact: true })
          .getByText(total, { exact: true }),
      )
      .toBeVisible();
    await expect
      .element(
        view.getByText("main \u00b7 " + paths.length + " changed files \u00b7 " + total, {
          exact: true,
        }),
      )
      .toBeVisible();
    expect(peak).toBeLessThanOrEqual(2);
    expect(view.getByRole("button", { name: /photo.png.*Unavailable/u }).elements()).toHaveLength(
      binary ? 1 : 0,
    );
  },
);

it("keeps unknown counts and partial selections honest on a truncated status", async () => {
  const git = new FakeGitClient();
  const status = await git.status("p", "manual");
  status.entries = [
    { path: "lossy", state: "modified", staged: false, exactPath: false, origPath: null },
  ];
  status.truncated = true;
  vi.spyOn(git, "status").mockResolvedValue(status);
  const diff = vi.spyOn(git, "diff");
  const { view } = await setup(git);
  await expect.element(view.getByRole("button", { name: "Stage all" })).toBeDisabled();
  await expect
    .element(view.getByText("main \u00b7 1 changed files \u00b7 Unavailable"))
    .toBeVisible();
  expect(diff).not.toHaveBeenCalled();
});

const entry = (path: string) => ({
  path,
  exactPath: true,
  origPath: null,
  staged: false,
  state: "modified" as const,
});
it("publishes completed group and row counts while another group is still counting", async () => {
  const git = new FakeGitClient();
  const status = await git.status("p", "manual");
  vi.spyOn(git, "status").mockResolvedValue({
    ...status,
    entries: [entry("fast"), { ...entry("slow"), staged: true }],
  });
  let finish!: () => void;
  const pending = new Promise<void>((resolve) => {
    finish = resolve;
  });
  vi.spyOn(git, "diff").mockImplementation(async (_, path) => {
    if (path === "slow") await pending;
    return {
      path,
      origPath: null,
      content: { kind: "patch", hunks: [], stats: { additions: 3, deletions: 1, binary: false } },
    };
  });
  const { view } = await setup(git);
  try {
    await expect.element(view.getByRole("button", { name: /fast.*\+3/u })).toBeVisible();
    await expect
      .element(view.getByText("main \u00b7 2 changed files \u00b7 +3 \u22121 (counting...)"))
      .toBeVisible();
    expect(
      view
        .getByRole("region", { name: "Changes", exact: true })
        .getByText("+3 \u22121", { exact: true })
        .elements(),
    ).toHaveLength(2);
  } finally {
    finish();
  }
  await expect
    .element(view.getByText("main \u00b7 2 changed files \u00b7 +6 \u22122"))
    .toBeVisible();
});

it.each([
  { stale: false, truncated: false, expected: "+0 \u22120" },
  { stale: false, truncated: true, expected: "Unavailable" },
  { stale: true, truncated: false, expected: "Unavailable" },
])(
  "reports empty totals when stale=$stale, truncated=$truncated",
  async ({ stale, truncated, expected }) => {
    const git = new FakeGitClient();
    const status = await git.status("p", "manual");
    vi.spyOn(git, "status").mockResolvedValue({ ...status, entries: [], stale, truncated });
    const diff = vi.spyOn(git, "diff");
    const { view } = await setup(git);
    await expect
      .element(view.getByText("main \u00b7 0 changed files \u00b7 " + expected))
      .toBeVisible();
    expect(view.getByText("Working tree clean").elements()).toHaveLength(
      stale || truncated ? 0 : 1,
    );
    expect(diff).not.toHaveBeenCalled();
  },
);

it("drops obsolete diff work and counts the replacement snapshot after Refresh", async () => {
  const git = new FakeGitClient();
  const status = await git.status("p", "manual");
  vi.spyOn(git, "status")
    .mockResolvedValueOnce({ ...status, entries: ["old1", "old2", "obsolete"].map(entry) })
    .mockResolvedValue({ ...status, entries: [entry("current")] });
  let finish!: () => void;
  const pending = new Promise<void>((resolve) => {
    finish = resolve;
  });
  const diff = vi.spyOn(git, "diff").mockImplementation(async (_, path) => {
    if (path !== "current") await pending;
    return {
      path,
      origPath: null,
      content: {
        kind: "tooLarge",
        limitBytes: 100,
        stats: { additions: path === "current" ? 4 : 99, deletions: 0, binary: false },
      },
    };
  });
  const { view } = await setup(git);
  await vi.waitFor(() => expect(diff).toHaveBeenCalledTimes(2));
  await view.getByRole("button", { name: "Refresh" }).click();
  await expect.element(view.getByTitle("current")).toBeVisible();
  expect(diff).toHaveBeenCalledTimes(2);
  finish();
  await expect
    .element(view.getByText("main \u00b7 1 changed files \u00b7 +4 \u22120"))
    .toBeVisible();
  expect(diff.mock.calls.map(([, path]) => path)).toEqual(["old1", "old2", "current"]);
});

it("retains commit feedback after closing the panel using the host receipt", async () => {
  const git = new FakeGitClient();
  await git.stage("p", ["conflict.txt"]);
  let finish!: (value: Awaited<ReturnType<typeof git.commit>>) => void;
  const commit = vi.spyOn(git, "commit").mockImplementation(
    () =>
      new Promise((resolve) => {
        finish = resolve;
      }),
  );
  const toast = vi.fn<(message: string) => void>();
  const view = await render(
    <ChangesPanel
      git={git}
      project="p"
      projectRoot="/demo"
      onUnavailable={stable}
      toast={toast}
      open={stable}
      reveal={stable}
    />,
  );
  await view.getByRole("textbox").fill("receipt");
  await view.getByRole("button", { name: /^Commit/ }).click();
  await vi.waitFor(() => expect(commit).toHaveBeenCalledOnce());
  await view.unmount();
  finish({ summary: "receipt", branch: "published", fileCount: 9 });
  await vi.waitFor(() =>
    expect(toast).toHaveBeenCalledWith("Committed 9 files to published: receipt"),
  );
});

it("derives each group checkbox from its rows when a path has both index and working changes", async () => {
  const git = new FakeGitClient();
  const status = await git.status("p", "manual");
  const base = { path: "both.txt", origPath: null, exactPath: true, state: "modified" as const };
  status.entries = [
    { ...base, staged: true },
    { ...base, staged: false },
    { ...base, path: "other", staged: false },
  ];
  vi.spyOn(git, "status").mockResolvedValue(status);
  const view = await render(
    <ChangesPanel
      git={git}
      project="p"
      projectRoot="/demo"
      onUnavailable={stable}
      toast={stable}
      open={stable}
      reveal={stable}
    />,
  );
  const staged = view.getByRole("checkbox", { name: "Unstage Staged", exact: true });
  const changes = view.getByRole("checkbox", { name: "Stage Changes", exact: true });
  await expect.element(staged).toBeChecked();
  await expect.element(changes).not.toBeChecked();
  expect(staged.element()).toHaveProperty("indeterminate", false);
  expect(changes.element()).toHaveProperty("indeterminate", false);
  await expect.element(view.getByRole("checkbox", { name: "Unstage both.txt" })).toBeChecked();
  await expect
    .element(view.getByRole("checkbox", { name: "Stage both.txt", exact: true }))
    .not.toBeChecked();
});
