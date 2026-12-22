// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The agent CLI catalog as the backend reports it in a host inventory, for the
// fake clients. It mirrors `crates/tauminus-domain/src/agent_product.rs` and
// `product_support` in `crates/tauminus-agents/src/capability.rs`: ids, names,
// command names, launch adapters and probe groups as the catalog has them, and
// each product's native support per system as its vendor states it.

import type { AgentProductView, SupportView } from "./bindings.ts";

/** A host's system as the catalog's platform support goes; `null` before a check found one. */
export type FakeSystem = "windows" | "macos" | "linux" | null;

type Os = "yes" | "no" | "unknown";

interface Entry {
  id: string;
  name: string;
  commands: string[];
  windows: Os;
  macos: Os;
  linux: Os;
  launchId?: string;
  probeGroup?: string;
  status?: AgentProductView["statusSources"];
}

const CATALOG: readonly Entry[] = [
  {
    id: "claude-code",
    name: "Claude Code",
    commands: ["claude"],
    windows: "yes",
    macos: "yes",
    linux: "yes",
    launchId: "claude-code",
    probeGroup: "claude",
    status: ["screen", "osc7501", "hook"],
  },
  {
    id: "codex",
    name: "Codex",
    commands: ["codex"],
    windows: "yes",
    macos: "yes",
    linux: "yes",
    launchId: "codex",
    probeGroup: "codex",
    status: ["screen", "osc7501"],
  },
  { id: "hermes", name: "Hermes Agent", commands: ["hermes"], ...all("yes") },
  { id: "pi", name: "Pi", commands: ["pi"], ...all("yes") },
  { id: "omp", name: "Oh My Pi", commands: ["omp", "pi"], ...all("yes") },
  {
    id: "opencode",
    name: "OpenCode",
    commands: ["opencode", "opencode2"],
    ...all("yes"),
    launchId: "opencode",
    probeGroup: "opencode",
  },
  {
    id: "gemini-cli",
    name: "Gemini CLI",
    commands: ["gemini"],
    ...all("yes"),
    launchId: "gemini-cli",
    probeGroup: "gemini",
  },
  {
    id: "cursor",
    name: "Cursor CLI",
    commands: ["cursor-agent", "agent"],
    windows: "unknown",
    macos: "yes",
    linux: "yes",
  },
  { id: "copilot-cli", name: "GitHub Copilot CLI", commands: ["copilot"], ...all("yes") },
  { id: "qwen-code", name: "Qwen Code", commands: ["qwen"], ...all("yes") },
  { id: "kiro-cli", name: "Kiro CLI", commands: ["kiro-cli"], ...all("yes") },
  { id: "goose", name: "Goose", commands: ["goose"], ...all("yes") },
  { id: "aider", name: "Aider", commands: ["aider"], ...all("yes") },
  { id: "amp", name: "Amp", commands: ["amp"], windows: "unknown", macos: "yes", linux: "yes" },
  { id: "cline", name: "Cline", commands: ["cline"], ...all("unknown") },
  { id: "kilo", name: "Kilo CLI", commands: ["kilo", "kilocode"], ...all("yes") },
  { id: "crush", name: "Crush", commands: ["crush"], ...all("yes") },
  { id: "auggie", name: "Auggie", commands: ["auggie"], windows: "no", macos: "yes", linux: "yes" },
];

function all(os: Os): { windows: Os; macos: Os; linux: Os } {
  return { windows: os, macos: os, linux: os };
}

const AVAILABLE: SupportView = { state: "available" };
const unavailable = (reason: string): SupportView => ({ state: "unavailable", reason });

const SYSTEM_NAME = { windows: "Windows", macos: "macOS", linux: "Linux" } as const;

function platform(entry: Entry, system: FakeSystem): SupportView {
  if (system === null) {
    return entry.windows === "yes" && entry.macos === "yes" && entry.linux === "yes"
      ? AVAILABLE
      : { state: "limited", reason: "not on every system: it depends on the host" };
  }
  const os = entry[system];
  if (os === "yes") return AVAILABLE;
  if (os === "no") {
    return unavailable(
      system === "windows"
        ? "its vendor does not support Windows; WSL is a Linux host"
        : `its vendor does not support ${SYSTEM_NAME[system]}`,
    );
  }
  return unavailable(
    system === "windows"
      ? "its vendor does not state native Windows support"
      : `its vendor does not state ${SYSTEM_NAME[system]} support`,
  );
}

/** Every catalog product on a host running `system`, in catalog order. */
export function fakeAgentProducts(system: FakeSystem): AgentProductView[] {
  return CATALOG.map((entry) => ({
    id: entry.id,
    name: entry.name,
    commands: [...entry.commands],
    platform: platform(entry, system),
    statusSources: entry.status ? [...entry.status] : null,
    statusNote: entry.status ? null : "not measured for this agent yet",
    launch: entry.launchId
      ? AVAILABLE
      : unavailable("Tauminus recognizes this agent but cannot start it"),
    launchId: entry.launchId ?? null,
    probeGroup: entry.probeGroup ?? null,
    update: entry.launchId
      ? AVAILABLE
      : unavailable("Tauminus does not compare this agent with its releases"),
  }));
}
