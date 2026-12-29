// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it, vi } from "vitest";
import { userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import type { PromptKind } from "@/ipc/index.ts";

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
