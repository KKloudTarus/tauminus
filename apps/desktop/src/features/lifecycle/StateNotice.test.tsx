// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { expect, it, vi } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { fakeStateNotice } from "@/ipc/fake-state-notice.ts";
import type { StateNoticeView } from "@/ipc/index.ts";

import { StateNotice } from "./StateNotice.tsx";

const FOLDER = "C:\\Users\\me\\AppData\\Roaming\\tauminus";
const SET_ASIDE: Extract<StateNoticeView, { kind: "setAside" }> = {
  kind: "setAside",
  missing: [],
  warnings: [],
  generation: "displayed-notice",
  folder: FOLDER,
  files: ["state.db.broken-20261225", "state.db.broken-20261225-wal"],
};
const UNAVAILABLE: Extract<StateNoticeView, { kind: "unavailable" }> = {
  kind: "unavailable",
  folder: FOLDER,
  reason: "the damaged workspace file could not be set aside: access denied",
  canStartEmpty: true,
};

const dialog = () => page.getByRole("dialog");

it("announces archive warnings before a long list and does not initially focus dismissal", async () => {
  const previous = [window.innerWidth, window.innerHeight] as const;
  await page.viewport(480, 320);
  try {
    const notice = {
      ...SET_ASIDE,
      warnings: ["A preserved database is missing at this path."],
      files: Array.from({ length: 64 }, (_, index) => `state.db.broken-${index}`),
    };
    const client = fakeStateNotice(notice);
    const dismiss = vi.spyOn(client, "dismiss");
    await render(<StateNotice client={client} onQuit={() => {}} />);
    await expect.element(dialog()).toHaveAccessibleDescription("Some files need attention");
    const button = dialog().getByRole("button", { name: "Don't show again" });
    expect(document.activeElement).not.toBe(button.element());
    await userEvent.keyboard("{Enter}");
    expect(dismiss).not.toHaveBeenCalled();
    await expect.element(dialog().getByText(FOLDER)).toBeVisible();
    await expect.element(dialog().getByText(notice.files[0]!)).toBeVisible();
  } finally {
    await page.viewport(...previous);
  }
});

it.each([
  [1200, 760],
  [480, 320],
])("scrolls a refreshed generation back to its folder at %ix%i", async (width, height) => {
  const previous = [window.innerWidth, window.innerHeight] as const;
  await page.viewport(width, height);
  try {
    const first = {
      ...SET_ASIDE,
      files: Array.from(
        { length: 32 },
        (_, index) => `state.db.broken-20261228T${String(index).padStart(6, "0")}Z`,
      ),
    };
    const changed = {
      ...first,
      generation: "new-generation",
      files: ["state.db.broken-changed-first", ...first.files.slice(1)],
    };
    const client = fakeStateNotice(first);
    vi.spyOn(client, "read").mockResolvedValueOnce(first).mockResolvedValue(changed);
    vi.spyOn(client, "dismiss").mockRejectedValueOnce(new Error("The workspace notice changed"));
    await render(<StateNotice client={client} onQuit={() => {}} />);
    await expect.element(dialog()).toBeVisible();
    const body = dialog().element().querySelector<HTMLElement>(".tm-dialog-body")!;
    body.scrollTop = body.scrollHeight;
    await dialog().getByRole("button", { name: "Don't show again" }).click();
    await dialog().getByRole("button", { name: "Read current notice" }).click();
    await expect.element(dialog().getByText(changed.files[0]!)).toBeVisible();
    await expect.poll(() => body.scrollTop).toBe(0);
    for (const text of [FOLDER, changed.files[0]!]) {
      const item = dialog().getByText(text).element().getBoundingClientRect();
      const bounds = body.getBoundingClientRect();
      expect(item.top).toBeGreaterThanOrEqual(bounds.top);
      expect(item.bottom).toBeLessThanOrEqual(bounds.bottom);
    }
    expect(dialog().element().contains(document.activeElement)).toBe(true);
  } finally {
    await page.viewport(...previous);
  }
});

it.each([
  [1200, 760],
  [480, 320],
])(
  "keeps the folder and first name visible above a partial warning at %ix%i",
  async (width, height) => {
    const previous = [window.innerWidth, window.innerHeight] as const;
    await page.viewport(width, height);
    try {
      const first = {
        ...SET_ASIDE,
        files: Array.from(
          { length: 32 },
          (_, index) => `state.db.broken-20261228T${String(index).padStart(6, "0")}Z`,
        ),
      };
      const warning =
        "Committed changes may be missing: state.db.broken-changed-first could not be verified with state.db.broken-changed-first-wal. Keep the surviving files together for recovery. These WAL files were kept separately and were not paired with this database: state.db.broken-20261226-wal, state.db.broken-20261227-wal.";
      const changed = {
        ...first,
        generation: "new-generation",
        warnings: [warning],
        files: [
          "state.db.broken-changed-first",
          "state.db.broken-changed-first-wal",
          "state.db.broken-20261226-wal",
          "state.db.broken-20261227-wal",
        ],
      };
      const client = fakeStateNotice(first);
      vi.spyOn(client, "read").mockResolvedValueOnce(first).mockResolvedValue(changed);
      vi.spyOn(client, "dismiss").mockRejectedValueOnce(new Error("The workspace notice changed"));
      await render(<StateNotice client={client} onQuit={() => {}} />);
      await expect.element(dialog()).toBeVisible();
      const body = dialog().element().querySelector<HTMLElement>(".tm-dialog-body")!;
      body.scrollTop = body.scrollHeight;
      await dialog().getByRole("button", { name: "Don't show again" }).click();
      await dialog().getByRole("button", { name: "Read current notice" }).click();
      await expect.element(dialog().getByRole("note")).toHaveTextContent(warning);
      await expect.poll(() => body.scrollTop).toBe(0);
      const folder = dialog().getByText(FOLDER).element().getBoundingClientRect();
      const name = dialog().getByText(changed.files[0]!).element().getBoundingClientRect();
      const note = dialog().getByRole("note").element().getBoundingClientRect();
      const bounds = body.getBoundingClientRect();
      for (const item of [folder, name]) {
        expect(item.top).toBeGreaterThanOrEqual(bounds.top);
        expect(item.bottom).toBeLessThanOrEqual(bounds.bottom);
      }
      expect(folder.bottom).toBeLessThanOrEqual(name.top + 1);
      expect(name.bottom).toBeLessThanOrEqual(note.top);
      expect(dialog().element().contains(document.activeElement)).toBe(true);
    } finally {
      await page.viewport(...previous);
    }
  },
);

it.each([
  [1200, 760],
  [480, 320],
])("moves focus to the warnings of a refreshed generation at %ix%i", async (width, height) => {
  const previous = [window.innerWidth, window.innerHeight] as const;
  await page.viewport(width, height);
  try {
    const first = {
      ...SET_ASIDE,
      generation: "first-generation",
      warnings: ["An earlier warning."],
      files: Array.from(
        { length: 32 },
        (_, index) => `state.db.broken-20261228T${String(index).padStart(6, "0")}Z`,
      ),
    };
    const warning =
      "Committed changes may be missing: state.db.broken-changed-first could not be verified with state.db.broken-changed-first-wal. Keep the surviving files together for recovery.";
    const changed = {
      ...first,
      generation: "new-generation",
      warnings: [warning],
      files: ["state.db.broken-changed-first", ...first.files.slice(1)],
    };
    const client = fakeStateNotice(first);
    vi.spyOn(client, "read").mockResolvedValueOnce(first).mockResolvedValue(changed);
    const dismiss = vi
      .spyOn(client, "dismiss")
      .mockRejectedValueOnce(new Error("The workspace notice changed"));
    await render(<StateNotice client={client} onQuit={() => {}} />);
    await expect.element(dialog()).toBeVisible();
    const body = dialog().element().querySelector<HTMLElement>(".tm-dialog-body")!;
    body.scrollTop = body.scrollHeight;
    await dialog().getByRole("button", { name: "Don't show again" }).click();
    await dialog().getByRole("button", { name: "Read current notice" }).click();
    await expect.element(dialog().getByRole("note")).toHaveTextContent(warning);
    await expect.element(dialog()).toHaveAccessibleDescription("Some files need attention");
    const button = dialog().getByRole("button", { name: "Don't show again" });
    expect(document.activeElement).not.toBe(button.element());
    await userEvent.keyboard("{Enter}");
    expect(dismiss).toHaveBeenCalledTimes(1);
    await expect.poll(() => body.scrollTop).toBe(0);
    const folder = dialog().getByText(FOLDER).element().getBoundingClientRect();
    const name = dialog().getByText(changed.files[0]!).element().getBoundingClientRect();
    const bounds = body.getBoundingClientRect();
    for (const item of [folder, name]) {
      expect(item.top).toBeGreaterThanOrEqual(bounds.top);
      expect(item.bottom).toBeLessThanOrEqual(bounds.bottom);
    }
  } finally {
    await page.viewport(...previous);
  }
});

it.each([
  [1200, 760],
  [480, 320],
])(
  "shows an appended file beside the folder on refresh and keeps Enter safe at %ix%i",
  async (width, height) => {
    const previous = [window.innerWidth, window.innerHeight] as const;
    await page.viewport(width, height);
    try {
      const files = Array.from(
        { length: 32 },
        (_, index) => `state.db.broken-20261228T${String(index).padStart(6, "0")}Z`,
      );
      const appended = "state.db.broken-20261229T999999Z";
      const first = { ...SET_ASIDE, files };
      const changed = { ...first, generation: "new-generation", files: [...files, appended] };
      const client = fakeStateNotice(first);
      vi.spyOn(client, "read").mockResolvedValueOnce(first).mockResolvedValue(changed);
      const dismiss = vi
        .spyOn(client, "dismiss")
        .mockRejectedValueOnce(new Error("The workspace notice changed"));
      await render(<StateNotice client={client} onQuit={() => {}} />);
      await expect.element(dialog()).toBeVisible();
      const body = dialog().element().querySelector<HTMLElement>(".tm-dialog-body")!;
      body.scrollTop = body.scrollHeight;
      await dialog().getByRole("button", { name: "Don't show again" }).click();
      await dialog().getByRole("button", { name: "Read current notice" }).click();
      await expect.element(dialog().getByText(appended)).toBeVisible();
      expect(dismiss).toHaveBeenCalledTimes(1);
      expect(dialog().element().contains(document.activeElement)).toBe(true);
      expect(document.activeElement).not.toBe(
        dialog().getByRole("button", { name: "Don't show again" }).element(),
      );
      await userEvent.keyboard("{Enter}");
      expect(dismiss).toHaveBeenCalledTimes(1);
      await expect.poll(() => body.scrollTop).toBe(0);
      const bounds = body.getBoundingClientRect();
      for (const text of [FOLDER, appended]) {
        const item = dialog().getByText(text).element().getBoundingClientRect();
        expect(item.top).toBeGreaterThanOrEqual(bounds.top);
        expect(item.bottom).toBeLessThanOrEqual(bounds.bottom);
      }
    } finally {
      await page.viewport(...previous);
    }
  },
);

it.each([
  [1200, 760],
  [480, 320],
])(
  "shows a rewritten file named by a new warning beside the folder on refresh at %ix%i",
  async (width, height) => {
    const previous = [window.innerWidth, window.innerHeight] as const;
    await page.viewport(width, height);
    try {
      const files = Array.from(
        { length: 32 },
        (_, index) => `state.db.broken-20261228T${String(index).padStart(6, "0")}Z`,
      );
      const rewritten = files[30]!;
      const warning = `Committed changes may be missing: ${rewritten} could not be verified with ${rewritten}-wal. Keep the surviving files together for recovery.`;
      const first = { ...SET_ASIDE, files };
      const changed = { ...first, generation: "new-generation", warnings: [warning] };
      const client = fakeStateNotice(first);
      vi.spyOn(client, "read").mockResolvedValueOnce(first).mockResolvedValue(changed);
      const dismiss = vi
        .spyOn(client, "dismiss")
        .mockRejectedValueOnce(new Error("The workspace notice changed"));
      await render(<StateNotice client={client} onQuit={() => {}} />);
      await expect.element(dialog()).toBeVisible();
      const body = dialog().element().querySelector<HTMLElement>(".tm-dialog-body")!;
      body.scrollTop = body.scrollHeight;
      await dialog().getByRole("button", { name: "Don't show again" }).click();
      await dialog().getByRole("button", { name: "Read current notice" }).click();
      await expect.element(dialog().getByRole("note")).toHaveTextContent(warning);
      expect(dismiss).toHaveBeenCalledTimes(1);
      await userEvent.keyboard("{Enter}");
      expect(dismiss).toHaveBeenCalledTimes(1);
      await expect.poll(() => body.scrollTop).toBe(0);
      const kept = dialog().getByRole("list", { name: "Files kept" });
      await expect.element(kept.getByRole("listitem").first()).toHaveTextContent(rewritten);
      const bounds = body.getBoundingClientRect();
      for (const text of [FOLDER, rewritten]) {
        const item = dialog().getByText(text).element().getBoundingClientRect();
        expect(item.top).toBeGreaterThanOrEqual(bounds.top);
        expect(item.bottom).toBeLessThanOrEqual(bounds.bottom);
      }
    } finally {
      await page.viewport(...previous);
    }
  },
);

it("does not treat a database prefix as changed for a WAL warning", async () => {
  const files = Array.from({ length: 32 }, (_, index) =>
    index === 5
      ? "state.db.broken-20261228T000005Z"
      : index === 28
        ? "state.db.broken-20261228T000005Z-wal"
        : `state.db.broken-20261228T${String(index).padStart(6, "0")}Z`,
  );
  const wal = files[28]!;
  const warning = `Committed changes may be missing: ${wal} could not be verified as the original. Keep the surviving files together for recovery.`;
  const first = { ...SET_ASIDE, files };
  const changed = { ...first, generation: "new-generation", warnings: [warning] };
  const client = fakeStateNotice(first);
  vi.spyOn(client, "read").mockResolvedValueOnce(first).mockResolvedValue(changed);
  vi.spyOn(client, "dismiss").mockRejectedValueOnce(new Error("The workspace notice changed"));
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog()).toBeVisible();
  await dialog().getByRole("button", { name: "Don't show again" }).click();
  await dialog().getByRole("button", { name: "Read current notice" }).click();
  const kept = dialog().getByRole("list", { name: "Files kept" });
  await expect.element(kept.getByRole("listitem").first()).toHaveTextContent(wal);
  expect(kept.getByRole("listitem").first().element().textContent).toBe(wal);
});

it.each([
  [1200, 760],
  [480, 320],
])(
  "shows a newly missing first file beside the folder on refresh at %ix%i",
  async (width, height) => {
    const previous = [window.innerWidth, window.innerHeight] as const;
    await page.viewport(width, height);
    try {
      const files = Array.from(
        { length: 32 },
        (_, index) => `state.db.broken-20261228T${String(index).padStart(6, "0")}Z`,
      );
      const first = { ...SET_ASIDE, files };
      const changed = { ...first, generation: "new-generation", missing: [files[0]!] };
      const client = fakeStateNotice(first);
      vi.spyOn(client, "read").mockResolvedValueOnce(first).mockResolvedValue(changed);
      const dismiss = vi
        .spyOn(client, "dismiss")
        .mockRejectedValueOnce(new Error("The workspace notice changed"));
      await render(<StateNotice client={client} onQuit={() => {}} />);
      await expect.element(dialog()).toBeVisible();
      const body = dialog().element().querySelector<HTMLElement>(".tm-dialog-body")!;
      body.scrollTop = body.scrollHeight;
      await dialog().getByRole("button", { name: "Don't show again" }).click();
      await dialog().getByRole("button", { name: "Read current notice" }).click();
      await expect.element(dialog().getByText(`${files[0]} (missing at this path)`)).toBeVisible();
      expect(dismiss).toHaveBeenCalledTimes(1);
      expect(dialog().element().contains(document.activeElement)).toBe(true);
      await userEvent.keyboard("{Enter}");
      expect(dismiss).toHaveBeenCalledTimes(1);
      await expect.poll(() => body.scrollTop).toBe(0);
      const bounds = body.getBoundingClientRect();
      for (const text of [FOLDER, `${files[0]} (missing at this path)`]) {
        const item = dialog().getByText(text).element().getBoundingClientRect();
        expect(item.top).toBeGreaterThanOrEqual(bounds.top);
        expect(item.bottom).toBeLessThanOrEqual(bounds.bottom);
      }
    } finally {
      await page.viewport(...previous);
    }
  },
);

it("blocks closing a refreshing notice while dismissal is running", async () => {
  const client = fakeStateNotice(SET_ASIDE);
  let reject!: (error: Error) => void;
  const pending = new Promise<void>((_, no) => {
    reject = no;
  });
  vi.spyOn(client, "dismiss").mockReturnValueOnce(pending);
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await dialog().getByRole("button", { name: "Don't show again" }).click();
  await expect.element(dialog().getByRole("button", { name: "Close", exact: true })).toBeDisabled();
  await userEvent.keyboard("{Escape}");
  await expect.element(dialog()).toBeVisible();
  reject(new Error("the notice changed"));
  await expect.element(dialog().getByRole("alert")).toHaveTextContent("the notice changed");
});

it("marks names missing at this path apart from files kept", async () => {
  const missingName = "state.db.broken-20261225-wal";
  const notice = { ...SET_ASIDE, missing: [missingName] };
  const client = fakeStateNotice(notice);
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect
    .element(dialog().getByRole("list", { name: "Files kept" }))
    .toHaveTextContent(SET_ASIDE.files[0]);
  await expect
    .element(dialog().getByRole("list", { name: "Files kept" }))
    .not.toHaveTextContent(missingName);
  await expect
    .element(dialog().getByRole("list", { name: "Files missing at this path" }))
    .toHaveTextContent(`${missingName} (missing at this path)`);
  await expect.element(dialog().getByText(/surviving files are in this folder/)).toBeVisible();
});

it("keeps the missing-commit warning until the notice is dismissed", async () => {
  const warning =
    "Committed changes may be missing: state.db.broken-20261225 could not be verified with state.db.broken-20261225-wal.";
  const notice = { ...SET_ASIDE, warnings: [warning] };
  const client = fakeStateNotice(notice);
  const first = await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog().getByRole("note")).toHaveTextContent(warning);
  await userEvent.keyboard("{Escape}");
  await first.unmount();
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog().getByRole("note")).toHaveTextContent(warning);
  await dialog().getByRole("button", { name: "Don't show again" }).click();
  expect(await client.read()).toBeNull();
});

it("shows nothing after a healthy start", async () => {
  const client = fakeStateNotice(null);
  const read = vi.spyOn(client, "read");
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await vi.waitFor(() => expect(read).toHaveBeenCalled());
  await expect.element(dialog()).not.toBeInTheDocument();
});

it("says a damaged file was kept and where, and does not come back once dismissed", async () => {
  const client = fakeStateNotice(SET_ASIDE);
  const first = await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog().getByText(/Nothing was deleted/)).toBeVisible();
  await expect.element(dialog().getByText(FOLDER)).toBeVisible();
  await expect
    .element(dialog().getByRole("list", { name: "Files kept" }))
    .toHaveTextContent(SET_ASIDE.files.join(""));

  await dialog().getByRole("button", { name: "Don't show again" }).click();
  await expect.element(dialog()).not.toBeInTheDocument();
  await first.unmount();

  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog()).not.toBeInTheDocument();
  expect(await client.read()).toBeNull();
});

it("keeps the notice for the next start when it is only closed", async () => {
  const client = fakeStateNotice(SET_ASIDE);
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog()).toBeVisible();
  await userEvent.keyboard("{Escape}");
  await expect.element(dialog()).not.toBeInTheDocument();
  expect(await client.read()).toEqual(SET_ASIDE);
});

it("stays open with the reason when the dismissal is not saved", async () => {
  const client = fakeStateNotice(SET_ASIDE);
  vi.spyOn(client, "dismiss").mockRejectedValueOnce(new Error("the disk is full"));
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await dialog().getByRole("button", { name: "Don't show again" }).click();
  await expect.element(dialog().getByRole("alert")).toHaveTextContent("the disk is full");
});

it("says why a file could not be set aside, starts empty when asked and then asks to quit", async () => {
  const client = fakeStateNotice(UNAVAILABLE);
  const onQuit = vi.fn<() => void>();
  await render(<StateNotice client={client} onQuit={onQuit} />);
  await expect.element(dialog().getByText(`Reason: ${UNAVAILABLE.reason}`)).toBeVisible();
  await expect.element(dialog().getByText(FOLDER)).toBeVisible();

  await dialog().getByRole("button", { name: "Start empty" }).click();
  await expect.element(dialog().getByText(/Quit Tauminus and open it again/)).toBeVisible();
  await dialog().getByRole("button", { name: "Quit Tauminus" }).click();
  expect(onQuit).toHaveBeenCalledOnce();
  await expect.element(dialog()).not.toBeInTheDocument();
});

it("shows why starting empty failed and lets the user try again", async () => {
  const client = fakeStateNotice(UNAVAILABLE);
  vi.spyOn(client, "startEmpty").mockRejectedValueOnce(new Error("access denied again"));
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await dialog().getByRole("button", { name: "Start empty" }).click();
  await expect.element(dialog().getByRole("alert")).toHaveTextContent("access denied again");
  await dialog().getByRole("button", { name: "Start empty" }).click();
  await expect.element(dialog().getByText(/Quit Tauminus and open it again/)).toBeVisible();
});

it("shows restart instructions after a successful reset without depending on a second read", async () => {
  const client = fakeStateNotice(UNAVAILABLE);
  const read = vi
    .spyOn(client, "read")
    .mockResolvedValueOnce(UNAVAILABLE)
    .mockRejectedValueOnce(new Error("the notice could not be refreshed"));
  const reset = vi.spyOn(client, "startEmpty");
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await dialog().getByRole("button", { name: "Start empty" }).click();
  await expect.element(dialog().getByText(/Quit Tauminus and open it again/)).toBeVisible();
  await expect.element(dialog().getByRole("button", { name: "Quit Tauminus" })).toHaveFocus();
  await expect
    .element(dialog().getByRole("button", { name: "Start empty" }))
    .not.toBeInTheDocument();
  expect(reset).toHaveBeenCalledOnce();
  expect(read).toHaveBeenCalledOnce();
});

it("focuses Quit after starting empty with the keyboard", async () => {
  await render(<StateNotice client={fakeStateNotice(UNAVAILABLE)} onQuit={() => {}} />);
  const start = dialog().getByRole("button", { name: "Start empty" });
  await expect.element(start).toBeVisible();
  start.element().focus();
  await userEvent.keyboard("{Enter}");
  await expect.element(dialog().getByRole("button", { name: "Quit Tauminus" })).toHaveFocus();
});

it.each([
  [SET_ASIDE, "Don't show again"],
  [UNAVAILABLE, "Continue without saving"],
] as const)("focuses the new action after retrying into %j", async (notice, action) => {
  const client = fakeStateNotice(notice);
  vi.spyOn(client, "read").mockRejectedValueOnce(new Error("temporarily unreadable"));
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog().getByRole("button", { name: "Try again" })).toHaveFocus();
  await userEvent.keyboard("{Enter}");
  await expect.element(dialog().getByRole("button", { name: action })).toHaveFocus();
});

it("offers no fresh start for a file that is only in use", async () => {
  const client = fakeStateNotice({ ...UNAVAILABLE, canStartEmpty: false });
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog().getByText(/tries again/)).toBeVisible();
  await expect
    .element(dialog().getByRole("button", { name: "Start empty" }))
    .not.toBeInTheDocument();
});

it("stays open while it starts empty, so a failure is not lost", async () => {
  const client = fakeStateNotice(UNAVAILABLE);
  let fail!: (reason: Error) => void;
  const pending = new Promise<void>((_, reject) => {
    fail = reject;
  });
  vi.spyOn(client, "startEmpty").mockReturnValueOnce(pending);
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await dialog().getByRole("button", { name: "Start empty" }).click();
  await expect.element(dialog().getByRole("button", { name: "Close", exact: true })).toBeDisabled();
  await expect
    .element(dialog().getByRole("button", { name: "Continue without saving" }))
    .toBeDisabled();
  await userEvent.keyboard("{Escape}");
  fail(new Error("access denied"));
  await expect.element(dialog().getByRole("alert")).toHaveTextContent("access denied");
});

it("says when the notice could not be read and reads it again on request", async () => {
  const client = fakeStateNotice(SET_ASIDE);
  vi.spyOn(client, "read")
    .mockRejectedValueOnce(new Error("the record is not readable"))
    .mockRejectedValueOnce(new Error("still not readable"));
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await expect.element(dialog().getByRole("alert")).toHaveTextContent("the record is not readable");
  await dialog().getByRole("button", { name: "Try again" }).click();
  await expect.element(dialog().getByRole("alert")).toHaveTextContent("still not readable");
  await dialog().getByRole("button", { name: "Try again" }).click();
  await expect.element(dialog().getByText(FOLDER)).toBeVisible();
});

it("keeps a pending notice retry open until its result can be shown", async () => {
  const client = fakeStateNotice(SET_ASIDE);
  let fail!: (reason: Error) => void;
  const pending = new Promise<StateNoticeView | null>((_, reject) => {
    fail = reject;
  });
  vi.spyOn(client, "read")
    .mockRejectedValueOnce(new Error("the record is not readable"))
    .mockReturnValueOnce(pending);
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await dialog().getByRole("button", { name: "Try again" }).click();
  await expect.element(dialog().getByRole("button", { name: "Try again" })).toBeDisabled();
  await userEvent.keyboard("{Escape}");
  await expect.element(dialog()).toBeVisible();
  fail(new Error("still not readable"));
  await expect.element(dialog().getByRole("alert")).toHaveTextContent("still not readable");
});

it("reads a changed notice before allowing its generation to be dismissed", async () => {
  const newer = { ...SET_ASIDE, generation: "unseen-notice", files: ["state.db.broken-newer"] };
  const client = fakeStateNotice(newer);
  vi.spyOn(client, "read").mockResolvedValueOnce(SET_ASIDE);
  const dismiss = vi.spyOn(client, "dismiss");
  await render(<StateNotice client={client} onQuit={() => {}} />);
  await dialog().getByRole("button", { name: "Don't show again" }).click();
  await expect
    .element(dialog().getByRole("alert"))
    .toHaveTextContent("The workspace notice changed");
  expect(dismiss).toHaveBeenCalledExactlyOnceWith(SET_ASIDE.generation);
  expect(await client.read()).toEqual(newer);
  await dialog().getByRole("button", { name: "Read current notice" }).click();
  await expect
    .element(dialog().getByRole("list", { name: "Files kept" }))
    .toHaveTextContent(newer.files.join(""));
  expect(dismiss).toHaveBeenCalledTimes(1);
  await dialog().getByRole("button", { name: "Don't show again" }).click();
  expect(dismiss).toHaveBeenLastCalledWith(newer.generation);
  await expect.element(dialog()).not.toBeInTheDocument();
});

it.each([false, true])(
  "keeps keyboard focus inside the notice while refreshing it (read fails: %s)",
  async (fails) => {
    const newer = { ...SET_ASIDE, generation: "newer", files: ["state.db.broken-newer"] };
    const client = fakeStateNotice(newer);
    let resolve!: (notice: StateNoticeView | null) => void;
    let reject!: (error: Error) => void;
    const pending = new Promise<StateNoticeView | null>((yes, no) => {
      resolve = yes;
      reject = no;
    });
    vi.spyOn(client, "read").mockResolvedValueOnce(SET_ASIDE).mockReturnValueOnce(pending);
    await render(<StateNotice client={client} onQuit={() => {}} />);
    const primary = dialog().getByRole("button", { name: "Don't show again" });
    await primary.click();
    await expect
      .element(dialog().getByRole("alert"))
      .toHaveTextContent("The workspace notice changed");
    await userEvent.keyboard("{Shift>}{Tab}{/Shift}");
    await expect
      .element(dialog().getByRole("button", { name: "Read current notice" }))
      .toHaveFocus();
    await userEvent.keyboard("{Enter}");
    await expect.element(primary).toHaveFocus();
    if (fails) reject(new Error("the retry failed"));
    else resolve(newer);
    await expect.element(primary).not.toBeDisabled();
    const outcome = fails
      ? dialog().getByRole("alert")
      : dialog().getByText("state.db.broken-newer");
    await expect.element(outcome).toBeVisible();
    await expect
      .element(outcome)
      .toHaveTextContent(fails ? "the retry failed" : "state.db.broken-newer");
    // A refreshed generation moves focus to its non-action text; a failed
    // refresh keeps the primary action focused inside the dialog.
    expect(dialog().element().contains(document.activeElement)).toBe(true);
    expect(document.activeElement === primary.element()).toBe(fails);
  },
);

it.each([
  [1200, 760, "dismiss"],
  [480, 320, "dismiss"],
  [1200, 760, "startEmpty"],
  [480, 320, "startEmpty"],
] as const)(
  "shows the entire command error without more input at %ix%i after %s",
  async (width, height, command) => {
    const previous = [window.innerWidth, window.innerHeight] as const;
    await page.viewport(width, height);
    try {
      const notice: StateNoticeView =
        command === "dismiss"
          ? {
              ...SET_ASIDE,
              files: Array.from(
                { length: 32 },
                (_, i) => `state.db.broken-20261228T0000${String(i).padStart(2, "0")}Z`,
              ),
            }
          : { ...UNAVAILABLE, reason: "The original workspace could not be moved. ".repeat(24) };
      const client = fakeStateNotice(notice);
      const message =
        command === "dismiss"
          ? "The workspace notice changed; read the current notice before dismissing it."
          : "The workspace files changed; quit and restart Tauminus to review them before choosing Start empty again.";
      if (command === "dismiss")
        vi.spyOn(client, "dismiss").mockRejectedValueOnce(new Error(message));
      else vi.spyOn(client, "startEmpty").mockRejectedValueOnce(new Error(message));
      await render(<StateNotice client={client} onQuit={() => {}} />);
      const body = dialog().element().querySelector<HTMLElement>(".tm-dialog-body")!;
      body.scrollTop = command === "dismiss" ? body.scrollHeight : 0;
      await dialog()
        .getByRole("button", {
          name: command === "dismiss" ? "Don't show again" : "Start empty",
          exact: true,
        })
        .click();
      const alert = dialog().getByRole("alert");
      await expect.element(alert).toHaveTextContent(message);
      await expect
        .poll(() => {
          const bounds = body.getBoundingClientRect();
          const error = alert.element().getBoundingClientRect();
          return (
            error.top >= Math.max(0, bounds.top) - 1 &&
            error.bottom <= Math.min(window.innerHeight, bounds.bottom) + 1
          );
        })
        .toBe(true);
      expect(dialog().element().contains(document.activeElement)).toBe(true);
    } finally {
      await page.viewport(...previous);
    }
  },
);
