// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import type { AnswerSpec, PromptKind } from "@/ipc/index.ts";

import { PromptDialog } from "./PromptDialog.tsx";

const PASSWORD: PromptKind = { kind: "password", endpoint: "me@dev" };
const TWO_FIELDS: PromptKind = {
  kind: "keyboardInteractive",
  endpoint: "me@dev",
  name: "",
  instructions: "",
  fields: [
    { text: "PIN", echo: false },
    { text: "Token", echo: true },
  ],
};

const inputs = () => Array.from(document.querySelectorAll<HTMLInputElement>("dialog input"));

it.each([
  { kind: "password", endpoint: "synthetic.test" },
  { kind: "passphrase", keyPath: "/synthetic/key" },
  { kind: "securityKeyPin", keyPath: "/synthetic/key" },
  TWO_FIELDS,
] satisfies PromptKind[])("starts a distinct $kind question with empty fields", async (prompt) => {
  const first: PromptKind = { ...prompt };
  const asked = await render(
    <PromptDialog prompt={first} onAnswer={vi.fn<(answer: AnswerSpec) => void>()} />,
  );
  await vi.waitFor(() => expect(document.activeElement).toBe(inputs()[0]));
  await userEvent.keyboard("dummy");
  expect(inputs()[0]!.value).toBe("dummy");
  const replacement: PromptKind =
    prompt.kind === "keyboardInteractive"
      ? { ...prompt, fields: [{ text: "Another response", echo: false }] }
      : { ...prompt };
  await asked.rerender(
    <PromptDialog prompt={replacement} onAnswer={vi.fn<(answer: AnswerSpec) => void>()} />,
  );
  expect(inputs().map((input) => input.value)).toEqual([""]);
  await vi.waitFor(() => expect(document.activeElement).toBe(inputs()[0]));
  await asked.unmount();
});

it.each([
  ["a password", PASSWORD, "dummy", ["dummy"]],
  ["the answers to a server", TWO_FIELDS, "1234{Tab}dummy", ["1234", "dummy"]],
] as const)(
  "leaves nothing of %s in the fields once it is gone",
  async (_, prompt, keys, typed) => {
    const asked = await render(<PromptDialog prompt={prompt} onAnswer={vi.fn<() => void>()} />);
    const fields = Array.from(document.querySelectorAll<HTMLInputElement>("dialog input"));
    await vi.waitFor(() => expect(document.activeElement).toBe(fields[0]));
    await userEvent.keyboard(keys);
    expect(fields.map((field) => field.value)).toEqual(typed);
    // The last one goes while it has the keyboard.
    await asked.unmount();
    const left = () => fields.flatMap((field) => [field.value, field.getAttribute("value") ?? ""]);
    await vi.waitFor(() => expect(left().join("")).toBe(""));
  },
);

it.each(["Continue", "Cancel", "Escape"])(
  "forgets the draft after %s with the same question retained",
  async (action) => {
    const prompt: PromptKind = { kind: "password", endpoint: "synthetic.test" };
    const answered = vi.fn<(answer: AnswerSpec) => void>();
    const asked = await render(<PromptDialog prompt={prompt} onAnswer={answered} />);
    await asked.getByLabelText("Password", { exact: true }).fill("dummy");
    if (action === "Escape") await userEvent.keyboard("{Escape}");
    else await asked.getByRole("button", { name: action, exact: true }).click();
    expect(answered).toHaveBeenCalledExactlyOnceWith(
      action === "Continue" ? { kind: "secret", value: "dummy" } : { kind: "cancel" },
    );
    await asked.unmount();
    const again = await render(
      <PromptDialog prompt={prompt} onAnswer={vi.fn<(answer: AnswerSpec) => void>()} />,
    );
    await expect.element(again.getByLabelText("Password", { exact: true })).toHaveValue("");
    await again.unmount();
  },
);
