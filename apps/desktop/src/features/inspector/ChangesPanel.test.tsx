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
async function setup() {
  const git = new FakeGitClient();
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
it("bounds diff reads on a large status and never stages an inexact or partial selection", async () => {
  const git = new FakeGitClient();
  const status = await git.status("p", "manual");
  status.entries = Array.from({ length: 400 }, (_, i) => ({
    path: "folder/file" + i,
    state: "modified",
    staged: false,
    exactPath: i !== 0,
    origPath: null,
  }));
  status.truncated = true;
  vi.spyOn(git, "status").mockResolvedValue(status);
  const diff = vi.spyOn(git, "diff").mockResolvedValue({
    path: "x",
    origPath: null,
    content: { kind: "patch", stats: { additions: 3, deletions: 1, binary: false }, hunks: [] },
  });
  const view = await render(
    <ChangesPanel
      project="p"
      projectRoot="/demo/folder"
      git={git}
      onUnavailable={stable}
      toast={stable}
      open={stable}
      reveal={stable}
    />,
  );
  await expect.element(view.getByRole("button", { name: "Stage all", exact: true })).toBeDisabled();
  await vi.waitFor(() => expect(diff).toHaveBeenCalledTimes(32));
  expect(
    view.getByText("+3 " + String.fromCharCode(8722) + "1", { exact: true }).elements().length,
  ).toBe(32);
  await view.getByRole("button", { name: "Load more line counts" }).click();
  await vi.waitFor(() => expect(diff).toHaveBeenCalledTimes(64));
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
