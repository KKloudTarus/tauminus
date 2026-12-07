// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useRef, useState, useSyncExternalStore } from "react";
import type { AppShell } from "@/app/shell.ts";
import { Button } from "@/design/Button.tsx";
import { ruleKey } from "@/features/forwards/forwards-store.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import type { ProjectTree } from "./inspector-store.ts";
import type { ForwardSpec } from "@/ipc/index.ts";
import type { ListeningService } from "@/ipc/inspector.ts";

const endpoint = (ip: string, port: number) =>
  (ip.includes(":") ? "[" + ip + "]" : ip) + ":" + port;
function destination(ip: string) {
  if (ip === "*" || ip === "0.0.0.0") return "127.0.0.1";
  return ip === "::" ? "::1" : ip;
}

export function ProjectPorts({
  shell,
  tree,
  scans,
}: {
  shell: AppShell;
  tree: ProjectTree;
  scans: WeakMap<ProjectTree, ListeningService[]>;
}) {
  const { project, client } = tree;
  const store = shell.forwards;
  const { view } = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const { tabs } = useSyncExternalStore(shell.workspace.subscribe, shell.workspace.getSnapshot);
  const state = useSyncExternalStore(store?.subscribe ?? (() => () => {}), () =>
    store?.getSnapshot(),
  );
  const host = view.hosts.find((item) => item.id === project.host);
  const rules = host?.forwards.filter((r) => r.project === project.id && r.id) ?? [];
  const [scan, setScan] = useState(() => scans.get(tree));
  const active = useRef(false);
  useEffect(() => {
    active.current = true;
    return () => {
      active.current = false;
    };
  }, []);
  const [scanError, setScanError] = useState("");
  const [scanning, setScanning] = useState(false);
  const [message, setMessage] = useState("");
  const [pending, setPending] = useState(false);
  useEffect(() => store?.watch(), [store]);
  const scanPorts = async () => {
    if (!client.scanPorts || scanning) return;
    setScanning(true);
    setScanError("");
    setScan(undefined);
    scans.delete(tree);
    try {
      const result = await client.scanPorts(project.id);
      if (active.current) {
        scans.set(tree, result);
        setScan(result);
      }
    } catch (error) {
      setScanError(messageOf(error));
    } finally {
      setScanning(false);
    }
  };
  const changes = async (action: () => Promise<void>) => {
    if (pending) return;
    setPending(true);
    setMessage("");
    try {
      await action();
    } catch (error) {
      setMessage(messageOf(error));
    } finally {
      setPending(false);
    }
  };
  const forward = async (item: ListeningService) => {
    if (!host || !store) return;
    const toHost = destination(item.address);
    const id = crypto.randomUUID();
    const rule: ForwardSpec = {
      id,
      project: project.id,
      label: item.process || "Port " + item.port,
      kind: "local",
      bind: "loopback",
      port: item.port,
      toHost,
      toPort: item.port,
    };
    await shell.hosts.editForward(host.id, { kind: "add", rule });
    await store.start(host.id, id);
  };
  const canForward = !!host && host.protocol !== "telnet" && !!store;
  return (
    <section
      className="inspector-ports inspector-note inspector-scroll"
      aria-label="Project services"
    >
      <h3>Project services</h3>
      <p>
        {project.name} ·{" "}
        {host?.label ?? (project.host ? "Saved host unavailable" : "This computer")}
      </p>
      {rules.length === 0 && <p>No services declared</p>}
      <Button
        size="sm"
        disabled={!canForward}
        onClick={() => shell.openHostTools(project.host, false, "Tunnels", project.id)}
      >
        Add forward
      </Button>
      {!canForward && <p>Forwarding needs a saved SSH host.</p>}
      <ul>
        {rules.map((rule) => {
          const id = rule.id!;
          const key = ruleKey(host!.id, id);
          const row = state?.running.get(key);
          const running = row?.port != null;
          const starting = store?.isStarting(host!.id, id) ?? false;
          const shape = row?.running ?? rule;
          const bind = endpoint(
            shape.bind === "loopback" ? "localhost" : shape.bind === "any" ? "*" : shape.bind,
            row?.port ?? shape.port,
          );
          const dest = endpoint(shape.toHost ?? "localhost", shape.toPort ?? 0);
          const conflict = row?.failure?.kind === "portInUse" ? row.failure : undefined;
          const preview =
            running &&
            tabs.find(
              (t) =>
                t.kind === "preview" &&
                t.project === project.id &&
                t.host === host!.id &&
                t.previewRule === id,
            );
          const error = state?.errors.get(key) ?? row?.failure?.message ?? row?.ended;
          return (
            <li key={id} aria-label={rule.label}>
              <strong>{rule.label}</strong>
              <div>
                {shape.kind === "dynamic"
                  ? "SOCKS via " + host!.label
                  : "Remote · " + (shape.kind === "remote" ? bind : dest)}
              </div>
              <div>Local · {shape.kind === "remote" ? dest : bind}</div>
              <span>
                {running
                  ? "Forwarding"
                  : starting
                    ? "Starting"
                    : conflict
                      ? "Port in use"
                      : error
                        ? "Error"
                        : "Stopped"}
              </span>
              {error && <p role="alert">{error}</p>}
              {preview && (
                <Button size="sm" onClick={() => shell.workspace.activateTab(preview.id)}>
                  Open
                </Button>
              )}
              <Button
                size="sm"
                disabled={pending || !canForward}
                onClick={() => void changes(() => store!.toggle(host!.id, id))}
              >
                {running || starting ? "Stop" : "Start"}
              </Button>
              {conflict && (
                <Button size="sm" onClick={() => shell.openHostTools(host!.id, false, "Tunnels")}>
                  Choose another port
                </Button>
              )}
            </li>
          );
        })}
      </ul>
      <Button
        size="sm"
        disabled={scanning || !client.scanPorts || (!!project.host && !canForward)}
        onClick={() => void scanPorts()}
      >
        {scanError ? "Retry" : "Scan ports"}
      </Button>
      {scanning && <output>Reading listening ports…</output>}
      {scanError && <p role="alert">{scanError}</p>}
      {scan &&
        (scan.length === 0 ? (
          <p>No listening ports found.</p>
        ) : (
          <ul aria-label="Listening ports">
            {scan.map((item) => {
              const linked = rules.some(
                (r) =>
                  r.kind === "local" &&
                  r.toPort === item.port &&
                  destination(r.toHost ?? "localhost") === destination(item.address),
              );
              return (
                <li key={endpoint(item.address, item.port)}>
                  {item.process && <strong>{item.process} </strong>}
                  {endpoint(item.address, item.port)}
                  {canForward && (
                    <Button
                      size="sm"
                      disabled={pending || linked}
                      onClick={() => void changes(() => forward(item))}
                    >
                      {linked ? "Added" : "Forward"}
                    </Button>
                  )}
                </li>
              );
            })}
          </ul>
        ))}
      {message && <p role="alert">{message}</p>}
      {state?.prompt && (
        <PromptDialog prompt={state.prompt.prompt} onAnswer={state.prompt.answer} />
      )}
    </section>
  );
}
