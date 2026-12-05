// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Saving (ADR 0041, #178): auto save and its policy, the pill, one write at a
// time, conflicts, a gone file, CannotReplace and Save as. The fake answers
// as inspector_write does; the backend's own checks are tested in Rust.

import "@/app/styles.css";
import { afterEach, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";
import { page, userEvent } from "vitest/browser";

import { SessionCommandError } from "@/ipc/sessions.ts";

import { AUTO_SAVE_DELAY_MS, FAILED_SAVE } from "./save-state.ts";
import {
  Mounted,
  SOURCE,
  disposeShells,
  fixture,
  mod,
  textbox,
  toEnd,
  viewOf,
} from "./test-support.tsx";

afterEach(disposeShells);

/** Longer than the auto save delay, so a save that was due has started. */
const pastDelay = () => new Promise((resolve) => setTimeout(resolve, AUTO_SAVE_DELAY_MS + 300));

/** The save button as it reads when saving is by hand while auto save is on. */
const manualSave = () => page.getByRole("button", { name: /^Manual save/u });

/** The conflict dialog for `name` on This computer. */
const conflict = (name: string) =>
  page.getByRole("dialog", { name: `${name} changed on This computer` });

const pill = (text: string | RegExp) =>
  page
    .getByRole("region", { name: /^Editor: / })
    .getByText(text, { exact: typeof text === "string" });

it("saves by itself 900 ms after typing stops, as an automatic save", async () => {
  const f = await fixture(undefined, { autoSave: true });
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  await expect.element(pill("Unsaved")).toBeVisible();
  // No Save button while auto save runs; Ctrl+S still saves.
  await expect
    .element(page.getByRole("button", { name: /^Save(?! and)/u }))
    .not.toBeInTheDocument();
  await expect.poll(() => f.text("notes.txt"), { timeout: 3000 }).toBe("list ()");
  await expect.element(pill(/^Saved \d\d:\d\d$/u)).toBeVisible();
  expect(f.client.write).toHaveBeenCalledTimes(1);
  expect(vi.mocked(f.client.write).mock.calls[0]?.[4]).toMatchObject({ auto: true });
});

it("a pending auto save does not write when the host becomes guarded during the delay", async () => {
  const f = await fixture(undefined, { autoSave: true });
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  // The host turns guarded while the 900 ms run.
  f.settings.hostManual = "web is guarded, so it saves by hand.";
  await pastDelay();
  expect(f.client.write).not.toHaveBeenCalled();
  expect(await f.text("notes.txt")).toBe("list (");
  await expect.element(pill("Unsaved")).toBeVisible();
  await expect.element(manualSave()).toBeVisible();
  const editor = page.getByRole("region", { name: "Editor: notes.txt" });
  await expect
    .element(editor.getByLabelText("Editor status"))
    .toMatchTextContent("web is guarded, so it saves by hand.");

  // The backend has the last word: a host it finds guarded refuses the save.
  f.settings.hostManual = undefined;
  vi.mocked(f.client.write).mockRejectedValueOnce(
    new SessionCommandError({
      code: "not_allowed",
      message: "Auto save is off on a guarded host. Save by hand",
    }),
  );
  await userEvent.keyboard("!");
  await expect
    .element(editor.getByRole("alert"))
    .toMatchTextContent("Auto save is off on a guarded host. Save by hand. Your edits are kept.");
  expect(await f.text("notes.txt")).toBe("list (");
  expect((await viewOf("notes.txt")).state.doc.toString()).toBe("list ()!");
});

it("a production host shows Manual save and never auto saves", async () => {
  const f = await fixture(undefined, {
    autoSave: true,
    hostManual: "db is a production host, so it never auto saves.",
  });
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await expect.element(manualSave()).toBeVisible();
  await userEvent.keyboard(")");
  await pastDelay();
  expect(f.client.write).not.toHaveBeenCalled();
  await expect.element(pill("Unsaved")).toBeVisible();
  // Saving is by hand: the button says so, and Ctrl+S writes as a manual save.
  await expect.element(manualSave()).toBeEnabled();
  const editor = page.getByRole("region", { name: "Editor: notes.txt" });
  await expect
    .element(editor.getByLabelText("Editor status"))
    .toMatchTextContent("db is a production host, so it never auto saves.");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.poll(() => f.text("notes.txt")).toBe("list ()");
  expect(vi.mocked(f.client.write).mock.calls[0]?.[4]).toMatchObject({ auto: false });
  await expect.element(pill(/^Saved \d\d:\d\d$/u)).toBeVisible();
  await expect.element(manualSave()).toBeDisabled();

  // The host loses the tag: the host list says so, and auto save is back.
  f.settings.hostManual = undefined;
  f.policyChanged();
  await expect.element(manualSave()).not.toBeInTheDocument();
  await expect
    .element(page.getByRole("button", { name: /^Save(?! and)/u }))
    .not.toBeInTheDocument();
});

it("a failed save shows the host's error, keeps the text and stops auto save until a manual save succeeds", async () => {
  const f = await fixture(undefined, { autoSave: true });
  await render(<Mounted f={f} />);
  vi.mocked(f.client.write).mockRejectedValueOnce(
    new SessionCommandError({ code: "not_allowed", message: "Permission denied (os error 13)" }),
  );
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  const editor = page.getByRole("region", { name: "Editor: notes.txt" });
  await expect
    .element(editor.getByRole("alert"))
    .toMatchTextContent("Permission denied (os error 13). Your edits are kept.");
  await expect.element(pill("Not saved")).toBeVisible();
  await expect.element(manualSave()).toBeVisible();
  await expect.element(editor.getByLabelText("Editor status")).toMatchTextContent(FAILED_SAVE);
  expect(f.client.write).toHaveBeenCalledTimes(1);

  // More typing writes nothing by itself now.
  await userEvent.keyboard("!");
  await pastDelay();
  expect(f.client.write).toHaveBeenCalledTimes(1);
  expect(await f.text("notes.txt")).toBe("list (");

  // A save by hand that succeeds turns auto save back on.
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.poll(() => f.text("notes.txt")).toBe("list ()!");
  await expect.element(pill(/^Saved \d\d:\d\d$/u)).toBeVisible();
  await expect.element(manualSave()).not.toBeInTheDocument();
  await expect.element(editor.getByRole("alert")).not.toBeInTheDocument();
  await userEvent.keyboard("?");
  await expect.poll(() => f.text("notes.txt"), { timeout: 3000 }).toBe("list ()!?");
  expect(vi.mocked(f.client.write).mock.calls[2]?.[4]).toMatchObject({ auto: true });
});

it("no second write starts while one is in flight for the same file", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  const releases: (() => void)[] = [];
  vi.mocked(f.client.write).mockImplementation(
    (project, _scope, path, text, options) =>
      new Promise((resolve) => {
        releases.push(() => resolve(f.files.save(project, path, text, options.expected)));
      }),
  );
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.element(pill("Saving")).toBeVisible();
  // More text, and two more saves asked for, while the first writes.
  await userEvent.keyboard(" more");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  expect(f.client.write).toHaveBeenCalledTimes(1);
  expect(vi.mocked(f.client.write).mock.calls[0]?.[3]).toBe("list ()");

  // When it returns, one more write takes the text as it is then.
  releases[0]?.();
  await expect.poll(() => vi.mocked(f.client.write).mock.calls.length).toBe(2);
  expect(vi.mocked(f.client.write).mock.calls[1]?.[3]).toBe("list () more");
  await expect.element(pill("Saving")).toBeVisible();
  releases[1]?.();
  await expect.element(pill(/^Saved \d\d:\d\d$/u)).toBeVisible();
  expect(f.client.write).toHaveBeenCalledTimes(2);
  expect(await f.text("notes.txt")).toBe("list () more");
});

it("an external edit of the same size is caught and stops the save, and Overwrite approves it", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  // Another tool writes six bytes, as many as the file had.
  await f.files.write("p", "notes.txt", "LIST (");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  const editor = page.getByRole("region", { name: "Editor: notes.txt" });
  await expect
    .element(editor.getByRole("alert"))
    .toMatchTextContent(
      "notes.txt changed on This computer since it was opened or last saved. Your edits are kept.",
    );
  await expect.element(pill("Not saved")).toBeVisible();
  expect(await f.text("notes.txt")).toBe("LIST (");
  expect((await viewOf("notes.txt")).state.doc.toString()).toBe("list ()");
  // The dialog asks, with Keep editing first: Overwrite cannot be undone.
  await expect
    .element(conflict("notes.txt").getByRole("button", { name: "Keep editing" }))
    .toHaveFocus();

  // Keep editing leaves the conflict: the text goes on, and Resolve… asks again.
  await userEvent.keyboard("{Escape}");
  await expect.element(conflict("notes.txt")).not.toBeInTheDocument();
  await expect.element(textbox("notes.txt")).toHaveFocus();
  await expect.element(pill("Not saved")).toBeVisible();
  await editor.getByRole("button", { name: "Resolve…" }).click();
  await conflict("notes.txt").getByRole("button", { name: "Overwrite" }).click();
  await expect.poll(() => f.text("notes.txt")).toBe("list ()");
  await expect.element(conflict("notes.txt")).not.toBeInTheDocument();
  await expect.element(editor.getByRole("alert")).not.toBeInTheDocument();
  await expect.element(pill(/^Saved \d\d:\d\d$/u)).toBeVisible();
});

it("Overwrite approves the file Compare showed, when it changed again after the conflict", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  await f.files.write("p", "notes.txt", "theirs 1\n");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  const dialog = conflict("notes.txt");
  await expect.element(dialog.getByRole("button", { name: "Overwrite" })).toBeVisible();
  // Changed once more after the conflict; Compare reads it as it is now.
  await f.files.write("p", "notes.txt", "theirs 2, longer\n");
  await dialog.getByRole("button", { name: "Compare" }).click();
  await expect
    .element(dialog.getByRole("region", { name: /^Compare: / }))
    .toMatchTextContent(/theirs 2, longer/u);
  await dialog.getByRole("button", { name: "Overwrite" }).click();
  await expect.poll(() => f.text("notes.txt")).toBe("list ()");
  await expect.element(dialog).not.toBeInTheDocument();
});

it("Reload takes the file as one undoable change, and Compare shows both sides", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("// mine");
  await f.files.write("p", "src/app.ts", `${SOURCE}// theirs`);
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  const editor = page.getByRole("region", { name: "Editor: src/app.ts" });
  const dialog = conflict("app.ts");
  await dialog.getByRole("button", { name: "Compare" }).click();
  const compare = dialog.getByRole("region", { name: /^Compare: app\.ts on This computer/u });
  // The file on the left, the edits on the right; nothing written.
  await expect.element(compare).toMatchTextContent(/theirs[\s\S]*mine/u);
  await expect
    .element(dialog.getByRole("button", { name: "Compare" }))
    .toHaveAttribute("aria-pressed", "true");
  expect(await f.text("src/app.ts")).toBe(`${SOURCE}// theirs`);

  await dialog.getByRole("button", { name: "Reload" }).click();
  await expect.element(dialog).not.toBeInTheDocument();
  await expect.element(editor.getByRole("alert")).not.toBeInTheDocument();
  await expect.element(pill("Saved")).toBeVisible();
  const view = await toEnd("src/app.ts");
  expect(view.state.doc.toString()).toBe(`${SOURCE}// theirs`);
  // Undo brings the edits back, as unsaved text over the reloaded file.
  await userEvent.keyboard(`{${mod()}>}z{/${mod()}}`);
  expect(view.state.doc.toString()).toBe(`${SOURCE}// mine`);
  await expect.element(pill("Unsaved")).toBeVisible();
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  await expect.poll(() => f.text("src/app.ts")).toBe(`${SOURCE}// mine`);
});

it("a file gone from the host is not recreated by a save, only by Recreate", async () => {
  const f = await fixture(undefined, { autoSave: true });
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await f.files.rename("p", "notes.txt", "moved.txt", false);
  await userEvent.keyboard(")");
  const editor = page.getByRole("region", { name: "Editor: notes.txt" });
  await expect
    .element(editor.getByRole("alert"))
    .toMatchTextContent("The file is gone from This computer. Recreate it, or Save as a new path.");
  expect(await f.text("notes.txt").catch(() => "missing")).toBe("missing");
  await editor.getByRole("button", { name: "Recreate" }).click();
  await expect.poll(() => f.text("notes.txt")).toBe("list ()");
  await expect.element(pill(/^Saved \d\d:\d\d$/u)).toBeVisible();
});

it("on CannotReplace the original file and the editor text both survive and Save as is offered", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  vi.mocked(f.client.write).mockRejectedValueOnce(
    new SessionCommandError({
      code: "cannot_replace",
      message: "The server cannot replace a file without removing it first.",
    }),
  );
  f.store.open(f.request("src/app.ts"));
  await toEnd("src/app.ts");
  await userEvent.keyboard("// kept");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  const editor = page.getByRole("region", { name: "Editor: src/app.ts" });
  await expect
    .element(editor.getByRole("alert"))
    .toMatchTextContent(
      "The server cannot replace a file without removing it first. Your edits are kept.",
    );
  expect(await f.text("src/app.ts")).toBe(SOURCE);
  expect((await viewOf("src/app.ts")).state.doc.toString()).toBe(`${SOURCE}// kept`);

  await editor.getByRole("button", { name: "Save as…" }).click();
  const name = editor.getByRole("textbox", { name: "Save as name" });
  await expect.element(name).toHaveFocus();
  await name.fill("app.copy.ts");
  await editor.getByRole("button", { name: "Save", exact: true }).click();
  // The text is in a new file beside it; the original is as it was.
  await expect.poll(() => f.text("src/app.copy.ts")).toBe(`${SOURCE}// kept`);
  expect(await f.text("src/app.ts")).toBe(SOURCE);
  const moved = page.getByRole("region", { name: "Editor: src/app.copy.ts" });
  await expect.element(moved).toBeVisible();
  await expect.element(moved.getByRole("alert")).not.toBeInTheDocument();
  await expect.element(pill(/^Saved \d\d:\d\d$/u)).toBeVisible();
  // It goes on editing the new file, undo history and all.
  expect((await viewOf("src/app.copy.ts")).state.doc.toString()).toBe(`${SOURCE}// kept`);
});

it("Save as validates the name and writes a sibling file, the only save a read-only file has", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("locked.txt"));
  const editor = page.getByRole("region", { name: "Editor: locked.txt" });
  await expect.element(editor.getByRole("note")).toMatchTextContent("Read-only");
  // Ctrl+S in a read-only file opens Save as.
  await toEnd("locked.txt");
  await userEvent.keyboard(`{${mod()}>}s{/${mod()}}`);
  const name = editor.getByRole("textbox", { name: "Save as name" });
  await expect.element(name).toHaveValue("locked.txt");
  const save = editor.getByRole("button", { name: "Save", exact: true });

  await save.click();
  await expect
    .element(editor.getByText("That is this file's name. Choose a new one."))
    .toBeVisible();
  const refused = async (bad: string, why: string) => {
    await name.fill(bad);
    await save.click();
    await expect.element(editor.getByRole("alert")).toMatchTextContent(why);
  };
  await refused("", "A name is required.");
  await refused("sub/name.txt", "The name contains forbidden characters.");
  await refused("..", "The name contains forbidden characters.");
  // A name taken in the folder: the backend refuses, and nothing is replaced.
  await name.fill("notes.txt");
  await save.click();
  await expect.element(editor.getByText("That name already exists.")).toBeVisible();
  expect(await f.text("notes.txt")).toBe("list (");
  expect(f.client.write).toHaveBeenCalledTimes(1);
  expect(vi.mocked(f.client.write).mock.calls[0]?.[4]).toMatchObject({ expected: null });

  await name.fill("unlocked.txt");
  await save.click();
  await expect.poll(() => f.text("unlocked.txt")).toBe("fixed\n");
  expect(await f.text("locked.txt")).toBe("fixed\n");
  // The copy opens, editable.
  await expect.element(textbox("unlocked.txt")).toHaveAttribute("contenteditable", "true");
  await expect.element(pill("Saved")).toBeVisible();
});

it("Escape leaves Save as and goes back to the text", async () => {
  const f = await fixture();
  await render(<Mounted f={f} />);
  f.store.open(f.request("locked.txt"));
  const editor = page.getByRole("region", { name: "Editor: locked.txt" });
  await editor.getByRole("button", { name: "Save as…" }).click();
  await expect.element(editor.getByRole("textbox", { name: "Save as name" })).toHaveFocus();
  await userEvent.keyboard("{Escape}");
  await expect
    .element(editor.getByRole("textbox", { name: "Save as name" }))
    .not.toBeInTheDocument();
  await expect.element(textbox("locked.txt")).toHaveFocus();
  await expect.element(editor).toBeVisible();
});

it("saves unsaved text by itself once it may, when the guard goes or auto save turns on, without another edit", async () => {
  const f = await fixture(undefined, {
    autoSave: true,
    hostManual: "web is guarded, so it saves by hand.",
  });
  await render(<Mounted f={f} />);
  f.store.open(f.request("notes.txt"));
  await toEnd("notes.txt");
  await userEvent.keyboard(")");
  await pastDelay();
  expect(f.client.write).not.toHaveBeenCalled();
  await expect.element(manualSave()).toBeVisible();

  // The guard goes: the host list says so, and the text saves after the delay.
  f.settings.hostManual = undefined;
  f.policyChanged();
  await expect.element(manualSave()).not.toBeInTheDocument();
  await expect.poll(() => f.text("notes.txt"), { timeout: 3000 }).toBe("list ()");
  expect(vi.mocked(f.client.write).mock.calls[0]?.[4]).toMatchObject({ auto: true });

  // Auto save off, more text, then on again: turning it on saves the text.
  f.settings.autoSave = false;
  f.policyChanged();
  await userEvent.keyboard("!");
  await pastDelay();
  expect(f.client.write).toHaveBeenCalledTimes(1);
  await expect.element(pill("Unsaved")).toBeVisible();
  f.settings.autoSave = true;
  f.policyChanged();
  await expect.poll(() => f.text("notes.txt"), { timeout: 3000 }).toBe("list ()!");
  expect(vi.mocked(f.client.write).mock.calls[1]?.[4]).toMatchObject({ auto: true });
});
