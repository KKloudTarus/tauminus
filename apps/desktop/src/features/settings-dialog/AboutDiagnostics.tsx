// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState, useSyncExternalStore } from "react";
import { Button } from "@/design/index.ts";
import type { AppShell } from "@/app/shell.ts";
import type { HostView } from "@/ipc/index.ts";
import type { UpdatesState } from "@/features/updates/updates-store.ts";

const EMPTY_UPDATE: Pick<UpdatesState, "current"> = {};
const emptyUpdate = () => EMPTY_UPDATE;
const noWatch = () => () => {};
const support = "https://github.com/KKloudTarus/tauminus";

function environment(agent: string): string {
  if (agent.includes("Windows")) return "Windows";
  if (agent.includes("Macintosh")) return "macOS";
  if (agent.includes("Linux")) return "Linux";
  return "Unknown platform";
}

/** Select public fields from the local model. Free-form labels and credentials never enter the text. */
export function diagnostics(
  version: string,
  platform: string,
  hosts: readonly Pick<HostView, "protocol">[] | undefined,
  identities: number | undefined,
): string {
  return [
    `Tauminus ${version}, build ${TAUMINUS_BUILD_REVISION}`,
    `Environment: ${platform}`,
    hosts === undefined
      ? "Hosts: Unknown"
      : `Hosts: ${hosts.length} (${hosts.filter((host) => host.protocol === "ssh").length} SSH)`,
    `Identities: ${identities ?? "Unknown"}`,
    "User names, addresses, paths and secrets removed.",
  ].join("\n");
}

export function AboutDiagnostics({ shell }: { shell: AppShell }) {
  const [visible, setVisible] = useState(false);
  const [folder, setFolder] = useState("");
  const [message, setMessage] = useState("");
  const [checkedVault, setCheckedVault] = useState<AppShell["vault"]>();
  const update = useSyncExternalStore(
    shell.updates?.subscribe ?? noWatch,
    shell.updates?.getSnapshot ?? emptyUpdate,
  );
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const vault = useSyncExternalStore(shell.vault.subscribe, shell.vault.getSnapshot);
  const platform = environment(navigator.userAgent);
  const version = update.current ?? "version unavailable";
  const report = diagnostics(
    version,
    platform,
    hosts.status === "ready" ? hosts.view.hosts : undefined,
    checkedVault === shell.vault && vault.status?.unlocked ? vault.identities.length : undefined,
  );
  useEffect(() => {
    let current = true;
    void shell.updates?.loadVersion();
    // An idle lock can have happened since the last window focus.
    const checked = () => {
      if (current) setCheckedVault(shell.vault);
    };
    void shell.vault.refresh().then(checked, checked);
    void shell.history?.storage().then(
      (path) => {
        if (current) setFolder(path);
      },
      () => {},
    );
    return () => {
      current = false;
    };
  }, [shell]);
  const copy = async (value: string, success: string) => {
    try {
      await shell.writeClipboardText(value);
      setMessage(success);
    } catch {
      setMessage("Clipboard unavailable. Select the text to copy it manually.");
    }
  };
  return (
    <section className="tm-set-about" aria-label="About Tauminus">
      <dl>
        <dt>Version</dt>
        <dd>
          Tauminus {version}, build {TAUMINUS_BUILD_REVISION}
        </dd>
        <dt>Environment</dt>
        <dd>{platform}</dd>
        <dt>Data folder</dt>
        <dd>
          <code>{folder || "Unavailable"}</code>
        </dd>
      </dl>
      <div className="tm-set-row">
        <div className="tm-set-text">
          <h3 className="tm-set-label">Support</h3>
          <p className="tm-set-desc">Documentation and the issue tracker.</p>
        </div>
        <div className="tm-set-ctl">
          <Button
            size="sm"
            onClick={() => void copy(support + "#readme", "Documentation link copied.")}
          >
            Copy docs link
          </Button>
          <Button
            size="sm"
            onClick={() => void copy(support + "/issues", "Issue tracker link copied.")}
          >
            Copy issues link
          </Button>
        </div>
      </div>
      <div className="tm-set-row">
        <div className="tm-set-text">
          <h3 className="tm-set-label">Diagnostics</h3>
          <p>Addresses, user names and secrets are removed. Logs are never sent automatically.</p>
        </div>
        <div className="tm-set-ctl">
          <Button size="sm" aria-expanded={visible} onClick={() => setVisible(!visible)}>
            {visible ? "Hide" : "View"} diagnostics
          </Button>
          <Button size="sm" onClick={() => void copy(report, "Diagnostics copied.")}>
            Copy diagnostics
          </Button>
        </div>
      </div>
      {visible && (
        <pre className="tm-set-notes-body" aria-label="Diagnostics">
          {report}
        </pre>
      )}
      <output>{message}</output>
    </section>
  );
}
