// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { EMPTY, TYPEAHEAD_RESET_MS, typeaheadMatch, typeaheadPush } from "./typeahead.ts";

const labels = ["Viewer", "Editor", "Owner", "Admin", "Auditor", "Guest"];
const none = labels.map(() => false);

describe("typeaheadPush", () => {
  it("builds a word and starts over after a pause", () => {
    const a = typeaheadPush(EMPTY, "A", 1000);
    const ad = typeaheadPush(a, "d", 1000 + TYPEAHEAD_RESET_MS);
    expect(ad.text).toBe("ad");
    expect(typeaheadPush(ad, "g", 1000 + 2 * TYPEAHEAD_RESET_MS + 1).text).toBe("g");
  });
});

describe("typeaheadMatch", () => {
  it("finds the first option with the prefix, starting at the current one", () => {
    expect(typeaheadMatch(labels, none, 0, "ad")).toBe(3);
    expect(typeaheadMatch(labels, none, 3, "ad")).toBe(3);
    expect(typeaheadMatch(labels, none, 4, "ad")).toBe(3);
  });

  it("cycles through options that share a first letter when one letter repeats", () => {
    expect(typeaheadMatch(labels, none, 0, "a")).toBe(3);
    expect(typeaheadMatch(labels, none, 3, "a")).toBe(4);
    expect(typeaheadMatch(labels, none, 4, "a")).toBe(3);
    expect(typeaheadMatch(labels, none, 3, "aa")).toBe(4);
  });

  it("skips disabled options and returns -1 for no match", () => {
    const off = labels.map((l) => l === "Admin");
    expect(typeaheadMatch(labels, off, 0, "a")).toBe(4);
    expect(typeaheadMatch(labels, none, 0, "zz")).toBe(-1);
    expect(typeaheadMatch([], [], 0, "a")).toBe(-1);
    expect(typeaheadMatch(labels, none, 0, "")).toBe(-1);
  });
});
