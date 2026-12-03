// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it, vi } from "vitest";

import type { AgentCapabilitiesView } from "./bindings.ts";

const rows = vi.hoisted((): AgentCapabilitiesView[] => [
  {
    id: "custom",
    name: "Custom command",
    launch: { state: "available" },
    status: "process",
    statusNote: "a custom command reports nothing but its process",
    structured: { state: "unavailable", reason: "a custom command is not a known agent" },
    resume: { state: "unavailable", reason: "a custom command is not a known agent" },
    preToolHook: { state: "unavailable", reason: "a custom command is not a known agent" },
  },
]);
const agentCapabilities = vi.hoisted(() =>
  vi.fn<() => Promise<AgentCapabilitiesView[]>>(() => Promise.resolve(rows)),
);

vi.mock("./bindings.ts", () => ({ commands: { agentCapabilities } }));

const { tauriAgents } = await import("./agents.ts");

describe("tauriAgents", () => {
  it("reads the capability matrix from the backend as it is", async () => {
    await expect(tauriAgents.capabilities()).resolves.toEqual(rows);
    expect(agentCapabilities).toHaveBeenCalledTimes(1);
  });
});
