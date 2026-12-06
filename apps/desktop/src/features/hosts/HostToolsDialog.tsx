// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useId, useState, useSyncExternalStore } from "react";

import type { AppShell } from "@/app/shell.ts";
import { Dialog } from "@/design/Dialog.tsx";
import type { InventoryView, PreflightClient } from "@/ipc/preflight.ts";

import { HostForm } from "./HostEditor.tsx";
import { describeLink } from "./HostLinkStatus.tsx";
import { isProd } from "./hosts-store.ts";
import { rescanReason } from "./inventory-store.ts";

const noSubscribe = () => () => {};

function HostEnvironment({
  client,
  host,
}: {
  client: PreflightClient | undefined;
  host: string | null;
}) {
  const [inventory, setInventory] = useState<InventoryView>();
  const [failure, setFailure] = useState<string>();
  useEffect(() => {
    let current = true;
    void client?.get(host).then(
      (view) => {
        if (current) setInventory(view);
      },
      (error: unknown) => {
        if (current) setFailure(error instanceof Error ? error.message : String(error));
      },
    );
    return () => {
      current = false;
    };
  }, [client, host]);
  return (
    <dl>
      {(["shells", "runtimes"] as const).map((group) => {
        const probe = inventory?.probes.find((item) => item.group === group);
        const facts = probe?.data.map((fact) => fact.version || fact.name).join(", ");
        return (
          <div key={group}>
            <dt>{group === "shells" ? "Shells" : "Runtimes"}</dt>
            <dd>
              {facts ||
                probe?.reason ||
                failure ||
                (probe?.status === "found" || probe?.status === "notFound"
                  ? "None found"
                  : "Not checked")}
            </dd>
          </div>
        );
      })}
    </dl>
  );
}

const sections = ["Hosts", "SFTP", "Keys & vaults", "Tunnels", "Terminal tools"] as const;
type Section = (typeof sections)[number];
const commands = {
  "Keys & vaults": ["vault.open"],
  Tunnels: ["forwards.open"],
  "Terminal tools": [
    "snippets.open",
    "history.open",
    "recordings.open",
    "triggers.open",
    "captures.open",
  ],
} as const;

export function HostToolsDialog({
  shell,
  initialHost,
  initialEdit = false,
  onClose,
}: {
  shell: AppShell;
  initialHost: string | null;
  initialEdit?: boolean;
  onClose: () => void;
}) {
  const { view, status, error } = useSyncExternalStore(
    shell.hosts.subscribe,
    shell.hosts.getSnapshot,
  );
  const { projects } = useSyncExternalStore(shell.projects.subscribe, shell.projects.getSnapshot);
  const { hostLinks } = useSyncExternalStore(shell.subscribe, shell.getState);
  const [target, setTarget] = useState(initialHost ?? "");
  const [editing, setEditing] = useState<"add" | "edit" | undefined>(
    initialEdit ? "edit" : undefined,
  );
  const titleId = useId();
  const vault = useSyncExternalStore(shell.vault.subscribe, shell.vault.getSnapshot);
  const snippets = useSyncExternalStore(shell.snippets?.subscribe ?? noSubscribe, () =>
    shell.snippets?.getSnapshot(),
  );
  const triggers = useSyncExternalStore(shell.triggers?.subscribe ?? noSubscribe, () =>
    shell.triggers?.getSnapshot(),
  );
  const [tag, setTag] = useState("");
  const [section, setSection] = useState<Section>("Hosts");
  const [message, setMessage] = useState("");
  const host = view.hosts.find((item) => item.id === target);
  const missing = Boolean(target) && !host;
  const listed = view.hosts.filter((item) => !tag || item.tags.includes(tag));
  const tags = [...new Set(view.hosts.flatMap((item) => item.tags))].toSorted();
  const link = host ? hostLinks.get(host.id) : undefined;
  const scanning = useSyncExternalStore(shell.inventory?.subscribe ?? noSubscribe, () =>
    host ? (shell.inventory?.state(host.id).scanning ?? false) : false,
  );
  const scanReason =
    shell.inventory && host?.protocol === "ssh"
      ? rescanReason(link, scanning)
      : "Available for saved SSH hosts";
  const connection = host ? describeLink(link) : missing ? "Saved host unavailable" : "Local";
  const changeTarget = (id: string) => {
    setTarget(id);
    setEditing(undefined);
    setMessage("");
  };
  const openTerminal = async () => {
    const result = host ? shell.connectHost(host) : await shell.newLocalTerminal();
    if (result.ok) onClose();
    else setMessage(result.reason);
  };
  const browse = () => {
    if (host) {
      onClose();
      shell.openFiles(host);
    }
  };
  if (editing && (editing === "add" || host)) {
    return (
      <Dialog size="lg" title="Host tools" onClose={onClose}>
        <HostForm
          store={shell.hosts}
          host={editing === "edit" ? host : undefined}
          identities={vault.identities}
          snippets={snippets?.loaded ? snippets.snippets : undefined}
          highlightSets={triggers?.loaded ? triggers.sets : undefined}
          titleId={titleId}
          onDone={() => setEditing(undefined)}
        />
      </Dialog>
    );
  }
  return (
    <Dialog size="lg" title="Host tools" onClose={onClose}>
      <div className="flex flex-wrap items-end gap-3 border-b border-line p-3">
        <label>
          Filter by tag
          <select
            className="field"
            value={tag}
            onChange={(event) => {
              const value = event.target.value;
              setTag(value);
              if (host && value && !host.tags.includes(value)) changeTarget("");
            }}
          >
            <option value="">All tags</option>
            {tags.map((item) => (
              <option key={item}>{item}</option>
            ))}
          </select>
        </label>
        <label>
          Target host
          <select
            className="field"
            value={target}
            onChange={(event) => changeTarget(event.target.value)}
          >
            <option value="">This computer</option>
            {missing && (
              <option value={target} disabled>
                Saved host unavailable
              </option>
            )}
            {listed.map((item) => (
              <option key={item.id} value={item.id}>
                {item.label}
                {isProd(item) ? " (production)" : ""}
              </option>
            ))}
          </select>
        </label>
        {host && isProd(host) && (
          <span className="rounded border border-warn px-2 text-warn">Production</span>
        )}
        <span>{connection}</span>
      </div>
      <div className="flex flex-col gap-4 p-3 sm:flex-row">
        <nav aria-label="Host tools sections" className="flex flex-wrap gap-1 sm:flex-col">
          {sections.map((item) => (
            <button
              type="button"
              className="btn"
              aria-current={section === item ? "page" : undefined}
              key={item}
              onClick={() => {
                setSection(item);
                setMessage("");
              }}
            >
              {item}
            </button>
          ))}
        </nav>
        <section className="min-w-0 flex-1 space-y-3" aria-label={section}>
          {section === "Hosts" && (
            <>
              <button className="btn" type="button" onClick={() => setEditing("add")}>
                Add host
              </button>
              {host && (
                <button className="btn" type="button" onClick={() => setEditing("edit")}>
                  Edit host
                </button>
              )}
              <h3>{host?.label ?? (missing ? "Saved host unavailable" : "This computer")}</h3>
              {host && (
                <dl>
                  <dt>Address</dt>
                  <dd>{host.address}</dd>
                  <dt>Protocol</dt>
                  <dd>{host.protocol.toUpperCase()}</dd>
                  <dt>Identity</dt>
                  <dd>
                    {vault.identities.find((identity) => identity.id === host.settings.identity)
                      ?.name ?? (host.settings.identity ? "Saved identity" : "Host defaults")}
                  </dd>
                </dl>
              )}
              {!missing && (
                <>
                  <HostEnvironment key={target} client={shell.preflight} host={host?.id ?? null} />
                  <h4>Projects</h4>
                  <ul>
                    {projects
                      .filter((p) => p.host === (host?.id ?? null))
                      .map((p) => (
                        <li key={p.id}>{p.name}</li>
                      ))}
                  </ul>
                  <button
                    className="btn"
                    type="button"
                    disabled={link?.kind === "disabled"}
                    onClick={() => void openTerminal()}
                  >
                    Open terminal
                  </button>
                  {host && (
                    <button
                      type="button"
                      className="btn"
                      disabled={scanReason !== undefined}
                      title={scanReason}
                      onClick={() => void shell.inventory?.scan(host.id, { label: host.label })}
                    >
                      Rescan sessions
                    </button>
                  )}
                </>
              )}
            </>
          )}
          {(section === "SFTP" || (section === "Hosts" && host)) && (
            <button
              type="button"
              className="btn"
              disabled={!host || host.protocol === "telnet" || !shell.files}
              onClick={browse}
            >
              Browse files
            </button>
          )}
          {section !== "Hosts" &&
            section !== "SFTP" &&
            commands[section].map((id) => {
              const command = shell.commands.get(id);
              if (!command) return null;
              const reason = shell.commands.unavailableReason(id);
              return (
                <button
                  key={id}
                  type="button"
                  className="btn"
                  title={reason}
                  disabled={reason !== undefined}
                  onClick={() => {
                    onClose();
                    shell.commands.run(id);
                  }}
                >
                  {command.label}
                </button>
              );
            })}
          <output aria-live="polite">{message || (status === "failed" ? error : "")}</output>
        </section>
      </div>
    </Dialog>
  );
}
