// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useLocalModes } from "./LocalAgentDefault.tsx";
import { useEffect, useState } from "react";
import { ProductIcon } from "@/design/BrandMark.tsx";
import { AgentMark, Refresh } from "@/design/icons.tsx";
import { Button } from "@/design/index.ts";
import type { AgentsClient } from "@/ipc/agents.ts";
import type { InventoryView } from "@/ipc/index.ts";

import type { AgentInventoryCheck } from "./use-agent-inventory.ts";

type Capability = Awaited<ReturnType<AgentsClient["capabilities"]>>[number];
type Source = Capability["status"];
type AgentsView = NonNullable<InventoryView["agents"]>;
type AgentProductView = InventoryView["products"][number];
type ProbeView = InventoryView["probes"][number];
type Install = AgentsView["installs"][number];

const SOURCE_LABEL: Record<Source, string> = {
  hook: "hook events",
  osc7501: "OSC 7501 marks",
  screen: "the terminal screen",
  process: "process presence",
};

const SOURCE_KIND: Record<string, string> = {
  npm: "npm",
  homebrewFormula: "Homebrew",
  homebrewCask: "Homebrew cask",
  pypi: "PyPI",
  winget: "WinGet",
};

const EVIDENCE: Record<string, string> = {
  entryPoint: "Identified by the file its package or installer puts in place",
  installPath: "Identified by the folder its installer uses",
  fileMetadata: "Identified by the program's version information",
  versionCommand: "Identified by its own version check",
};

const TARGET: Record<string, string> = {
  missing: "Its target is missing",
  denied: "Its target cannot be read",
  unknown: "Its target was not followed",
};

/** One row: a catalog product, or an install that only its command name ties to one. */
interface Row {
  key: string;
  name: string;
  product?: AgentProductView;
  probe?: ProbeView;
  installs: Install[];
  /** Products an unconfirmed install's command name could be. */
  candidates?: string[];
}

/** The command a path runs, without the extension Windows finds it by. */
function commandOf(path: string): string {
  const file = path.split(/[\\/]/u).at(-1) ?? path;
  return file.replace(/\.(exe|com|cmd|bat|ps1)$/iu, "").toLowerCase() || path;
}

/**
 * The rows of a host's agent CLIs, in catalog order: every product Tauminus
 * can launch, every other product with an install, then one row per command
 * name that only its name ties to a product, with every install of that name
 * (a `.cmd` and a `.ps1` beside it are two). A product is listed as not found
 * only when no install, confirmed or not, could be it.
 */
function rows(inventory: InventoryView | undefined): { listed: Row[]; absent: string[] } {
  const products = inventory?.products ?? [];
  const installs = inventory?.agents?.installs ?? [];
  const unconfirmed = installs.filter((install) => install.product === null);
  const maybe = new Set(unconfirmed.flatMap((install) => install.candidates));
  const listed: Row[] = [];
  const absent: string[] = [];
  for (const product of products) {
    const mine = installs.filter((install) => install.product === product.id);
    const probe = product.probeGroup
      ? inventory?.probes.find((p) => p.group === product.probeGroup)
      : undefined;
    if (product.launchId !== null || mine.length > 0) {
      listed.push({
        key: product.id,
        name: product.name,
        product,
        ...(probe ? { probe } : {}),
        installs: mine,
      });
    } else if (!maybe.has(product.id)) absent.push(product.name);
  }
  const nameOf = (id: string) => products.find((p) => p.id === id)?.name ?? id;
  const byCommand = new Map<string, Install[]>();
  for (const install of unconfirmed) {
    const command = commandOf(install.paths[0] ?? "");
    byCommand.set(command, [...(byCommand.get(command) ?? []), install]);
  }
  for (const [command, group] of byCommand) {
    const candidates = [...new Set(group.flatMap((install) => install.candidates))];
    listed.push({
      key: "unconfirmed:" + command,
      name: command,
      installs: group,
      candidates: candidates.map(nameOf),
    });
  }
  return { listed, absent };
}

export function AgentInventory({
  local,
  label,
  check,
  agents,
  online,
}: {
  local: boolean;
  label: string;
  check: AgentInventoryCheck;
  agents?: (() => Promise<AgentsClient>) | undefined;
  online: boolean;
}) {
  const modes = useLocalModes(local ? agents : undefined, check);
  const { inventory, error, busy, rescan } = check;
  const os = inventory?.probes.find((probe) => probe.group === "os" && probe.status === "found")
    ?.data[0]?.name;
  const family =
    os && /windows/iu.test(os)
      ? "windows"
      : os && /^(linux|darwin|freebsd|openbsd|netbsd|sunos)$/iu.test(os)
        ? "posix"
        : undefined;
  const [capabilities, setCapabilities] = useState<
    Awaited<ReturnType<AgentsClient["capabilities"]>>
  >([]);
  const [capabilityError, setCapabilityError] = useState(false);
  useEffect(() => {
    let active = true;
    void agents?.()
      .then((agentsClient) => agentsClient.capabilities(family))
      .then(
        (list) => {
          if (active) setCapabilities(list);
        },
        () => {
          if (active) setCapabilityError(true);
        },
      );
    return () => {
      active = false;
    };
  }, [agents, family]);
  const { listed, absent } = rows(inventory);
  const launchable = listed.filter((row) => row.probe);
  // A launch adapter no product names (a custom command), and every adapter
  // before the host's inventory lists the catalog: its status source is
  // known without a check, so it is listed on its own.
  const adapters = new Set(listed.map((row) => row.product?.launchId).filter(Boolean));
  const unprobed = capabilities.filter((row) => !adapters.has(row.id));
  const checked = launchable.length > 0 || Boolean(inventory?.agents);
  const needsConnection = !online && !checked;
  const concluded =
    inventory?.agents?.status === "found" || inventory?.agents?.status === "notFound";
  return (
    <>
      <section aria-label="Agent CLIs" className="tm-set-block">
        <div className="tm-set-subhead">
          <h3 className="tm-set-gh">
            Agent CLIs <span className="tm-set-desc">· {label}</span>
          </h3>
          <Button
            size="sm"
            icon={<Refresh />}
            busy={busy}
            disabled={!online}
            {...(!online ? { reason: "The host is offline" } : {})}
            onClick={rescan}
          >
            Rescan
          </Button>
        </div>
        {!busy && !needsConnection && error && (
          <p role="alert" className="tm-set-error">
            {error}
          </p>
        )}
        {!busy && needsConnection && (
          <p className="tm-set-desc">Connect to {label} to check installed agent CLIs.</p>
        )}
        {online && !busy && !error && !checked && (
          <p className="tm-set-desc">Not checked yet. Rescan only reads; nothing is installed.</p>
        )}
        {capabilityError && (
          <p role="alert" className="tm-set-error">
            Could not read agent status sources.
          </p>
        )}
        {!needsConnection && (listed.length > 0 || unprobed.length > 0) && (
          <ul className="tm-set-agents">
            {listed
              .filter((row) => checked || !row.product?.launchId)
              .map((row) => (
                <AgentRow
                  key={row.key}
                  row={row}
                  local={local}
                  capability={capabilities.find((c) => c.id === row.product?.launchId)}
                  agentsStatus={inventory?.agents ?? null}
                />
              ))}
            {(checked ? unprobed : capabilities).map((row) => (
              <li key={row.id}>
                <div>
                  <span className="tm-set-agent-name">
                    <ProductIcon product={row.id} fallback={<AgentMark />} />
                    <strong data-tip={sourceTip(row)}>{row.name}</strong>
                  </span>
                </div>
              </li>
            ))}
          </ul>
        )}
        {!needsConnection && concluded && absent.length > 0 && (
          <details className="tm-set-agents-more">
            <summary>{absent.length} more not found</summary>
            <p className="tm-set-desc">{absent.join(", ")}</p>
          </details>
        )}
      </section>
      {local && modes && (
        <section aria-label="Launch permissions" className="tm-set-block">
          <h3 className="tm-set-gh">
            Launch permissions <span className="tm-set-desc">· This computer</span>
          </h3>
          <div className="tm-set-rows">
            {modes.header}
            {launchable.map((row) => (row.probe ? modes.row(row.probe.group, row.name) : null))}
            {modes.footer}
          </div>
        </section>
      )}
    </>
  );
}

function AgentRow({
  row,
  local,
  capability,
  agentsStatus,
}: {
  row: Row;
  local: boolean;
  capability: Capability | undefined;
  agentsStatus: AgentsView | null;
}) {
  const { product, probe, installs } = row;
  const item = probe?.data[0];
  const state = rowState(row, agentsStatus);
  const version =
    installs.find((install) => install.version)?.version ??
    item?.version?.replace(/^[A-Za-z-]+\s+/u, "") ??
    null;
  const tip = capability
    ? sourceTip(capability)
    : product
      ? productTip(product)
      : row.candidates?.length
        ? "Only its name matched. It could be " +
          row.candidates.join(" or ") +
          ", or another program."
        : undefined;
  const summary = (
    <span className="tm-set-agent-summary">
      <span className="tm-set-agent-name">
        <ProductIcon product={product?.id} fallback={<AgentMark />} />
        <strong data-tip={tip}>{row.name}</strong>
        {version ? <span className="tm-set-desc">{version}</span> : null}
      </span>
      <span data-tone={state.tone} data-tip={state.tip}>
        {state.text}
      </span>
    </span>
  );
  const paths = probe?.status === "found" ? probe.data.filter((entry) => entry.path) : [];
  const platform =
    product && product.platform.state !== "available" ? product.platform.reason : null;
  const open = installs.length > 0 || paths.length > 0;
  return (
    <li>
      {open ? (
        <details>
          <summary>{summary}</summary>
          {installs.length > 0
            ? installs.map((install) => (
                <InstallDetails key={install.paths.join("\n")} install={install} />
              ))
            : paths.map((entry) => (
                <code key={entry.path} className="wrap-anywhere">
                  {entry.path}
                </code>
              ))}
          {platform && <p className="tm-set-desc">Not supported here: {platform}.</p>}
          {item && (
            <p className="tm-set-desc">
              {item.signedIn === "signedIn"
                ? "Signed in"
                : item.signedIn === "signedOut"
                  ? "Signed out"
                  : "Sign-in unknown"}
            </p>
          )}
          {product && product.launchId === null && (
            <p className="tm-set-desc">Detected only. Tauminus does not start or control it.</p>
          )}
          {local && probe?.group === "opencode" && item && (
            <details>
              <summary>Configure permissions</summary>
              <p className="tm-set-desc">
                Review the permission schema for OpenCode {item.version ?? "on this device"} before
                editing opencode.json or opencode.jsonc in your project. Choose ask, allow or deny
                per action where supported. Keep existing restrictions and restart OpenCode.
                Tauminus leaves the configuration unchanged.
              </p>
            </details>
          )}
        </details>
      ) : (
        summary
      )}
    </li>
  );
}

/** One installation: every `PATH` entry to it, the first the one a shell runs, and its facts. */
function InstallDetails({ install }: { install: Install }) {
  const facts = [
    install.version ? "Version " + install.version : "Version unknown",
    install.source
      ? install.source.kind === "vendor"
        ? "Vendor installer"
        : [SOURCE_KIND[install.source.kind] ?? install.source.kind, install.source.name]
            .filter(Boolean)
            .join(" ")
      : "Source unknown",
  ];
  const note = TARGET[install.state];
  return (
    <div className="tm-set-agent-install" data-stale={install.stale || undefined}>
      {install.paths.map((path) => (
        <code key={path} className="wrap-anywhere">
          {path}
        </code>
      ))}
      <p
        className="tm-set-desc"
        data-tip={install.evidence ? EVIDENCE[install.evidence] : undefined}
      >
        {facts.join(" · ")}
        {note ? " · " + note : ""}
        {install.stale ? " · Not seen by the last check" : ""}
      </p>
    </div>
  );
}

function rowState(
  row: Row,
  agents: AgentsView | null,
): { text: string; tone: "ok" | "off" | "bad" | "warn"; tip?: string } {
  const { probe, installs } = row;
  if (installs.length > 0) {
    if (row.candidates) return { text: "Unconfirmed", tone: "off" };
    const why = agents?.reason ?? undefined;
    if (installs.every((install) => install.stale)) {
      return { text: "Stale", tone: "warn", ...(why ? { tip: why } : {}) };
    }
    if (installs.every((install) => install.state === "missing")) {
      return { text: "Target missing", tone: "bad" };
    }
    return {
      text: installs.length > 1 ? `${installs.length} installs` : "Found",
      tone: "ok",
    };
  }
  const reason = probe?.reason ?? undefined;
  const withReason = reason ? { tip: reason } : {};
  if (!probe) return { text: "Not checked", tone: "off" };
  if (probe.status === "notFound") return { text: "Not installed", tone: "off", ...withReason };
  if (probe.status === "failed") return { text: "Check failed", tone: "bad", ...withReason };
  if (probe.status === "unsupported") return { text: "Unavailable", tone: "off", ...withReason };
  return probe.data[0] ? { text: "Found", tone: "ok" } : { text: "Not checked", tone: "off" };
}

function sourceTip(source: Capability) {
  const label = "Status from " + SOURCE_LABEL[source.status];
  return source.statusNote ? label + ". " + source.statusNote : label;
}

function productTip(product: AgentProductView) {
  const sources = product.statusSources;
  if (!sources?.length) {
    return (
      "Status from " + SOURCE_LABEL.process + (product.statusNote ? ": " + product.statusNote : "")
    );
  }
  return "Status from " + sources.map((s) => SOURCE_LABEL[s]).join(", ");
}
