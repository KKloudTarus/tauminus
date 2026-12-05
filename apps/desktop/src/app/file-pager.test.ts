// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { expect, it } from "vitest";
import { filePagerCommand } from "./file-pager.ts";

function script(path: string): string {
  return Buffer.from(filePagerCommand(path, true).split(" ").at(-1)!, "base64").toString("utf16le");
}

it("passes typographic apostrophes as filename data to the fixed Windows pager", () => {
  const filename = "O\u2019Brien.bin";
  const first = script(filename);
  const data = Buffer.from(filename).toString("base64");
  expect(first).toContain(data);
  expect(first).not.toContain(filename);
  expect(first.replace(data, "FILE")).toBe(
    script("other.bin").replace(Buffer.from("other.bin").toString("base64"), "FILE"),
  );
});
