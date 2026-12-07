// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState } from "react";
import type { AppShell } from "@/app/shell.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import { paneIds } from "@/features/workspace/layout.ts";

type Scope = "tab" | "host" | "all";
const labels = { tab: "This tab", host: "This host", all: "Everything on this computer" } as const;

export function HistoryStorage({
  shell,
  hostId,
}: {
  shell: AppShell;
  hostId?: string | undefined;
}) {
  const history = shell.history;
  const recordings = shell.recordings;
  const [origin] = useState(() => {
    const tab = shell.workspace.activeTab;
    const host = hostId ?? shell.focusedHost()?.id ?? null;
    const label =
      shell.hosts.getSnapshot().view.hosts.find((item) => item.id === host)?.label ??
      "This computer";
    const sessions = tab ? paneIds(tab.root).map((id) => shell.historySession(id)) : [];
    return {
      host,
      label,
      tab: tab?.name || (tab ? shell.tabNames.getSnapshot().get(tab.id) : undefined),
      sessions,
    };
  });
  const [scope, setScope] = useState<Scope>("tab");
  const [location, setLocation] = useState("");
  const [sessionIds, setSessionIds] = useState<readonly string[]>([]);
  const [confirmation, setConfirmation] = useState<{ scope: Scope; logs: readonly string[] }>();
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  useEffect(() => {
    let current = true;
    void history?.storage().then(
      (path) => {
        if (current) setLocation(path);
      },
      (reason: unknown) => {
        if (current) setMessage(messageOf(reason));
      },
    );
    void Promise.all(origin.sessions).then(
      (ids) => {
        if (current) setSessionIds([...new Set(ids.filter((id): id is string => id !== null))]);
      },
      (reason: unknown) => {
        if (current) setMessage(messageOf(reason));
      },
    );
    return () => {
      current = false;
    };
  }, [history, origin]);

  const target =
    scope === "tab"
      ? `This tab (${origin.tab ?? "terminal"})`
      : scope === "host"
        ? `This host (${origin.label})`
        : labels.all;
  const prepare = async () => {
    if (!history || (scope === "tab" && !sessionIds.length)) return;
    setBusy(true);
    setMessage("");
    try {
      const logs = (await recordings?.list()) ?? [];
      setConfirmation({
        scope,
        logs: logs
          .filter(
            (log) =>
              scope === "all" ||
              (scope === "host"
                ? log.host === origin.host
                : log.session !== null && sessionIds.includes(log.session)),
          )
          .map((log) => log.id),
      });
    } catch (error) {
      setMessage(messageOf(error));
    } finally {
      setBusy(false);
    }
  };
  const remove = async () => {
    if (!confirmation || !history) return;
    setBusy(true);
    let commands = 0;
    let logs = 0;
    try {
      if (confirmation.scope === "tab") {
        for (const session of sessionIds) {
          // oxlint-disable-next-line no-await-in-loop -- stop on the first failed deletion and report completed scopes.
          commands += await history.clearSession(session);
        }
      } else {
        commands = await history.clear(confirmation.scope === "host" ? (origin.host ?? "") : null);
      }
      for (const id of confirmation.logs) {
        // oxlint-disable-next-line no-await-in-loop -- later recordings stay intact if removing this one fails.
        await recordings!.remove(id);
        logs++;
      }
      setMessage(
        `Deleted ${commands} command${commands === 1 ? "" : "s"} and ${logs} recording${logs === 1 ? "" : "s"}.`,
      );
    } catch (error) {
      setMessage(
        `Deleted ${commands} command${commands === 1 ? "" : "s"} and ${logs} recording${logs === 1 ? "" : "s"}. ${messageOf(error)}`,
      );
    } finally {
      setBusy(false);
      setConfirmation(undefined);
    }
  };

  return (
    <section aria-label="History storage" className="tm-set-section">
      <h3>Storage</h3>
      {location && (
        <p>
          Storage location <code>{location}</code>
        </p>
      )}
      {recordings && (
        <button
          className="btn"
          onClick={() => shell.openTerminalTools("Session logs", origin.host)}
        >
          Export one log...
        </button>
      )}
      <label>
        Delete scope{" "}
        <select
          className="field"
          value={scope}
          disabled={busy || !!confirmation}
          onChange={(event) => {
            const next = event.target.value;
            if (next === "tab" || next === "host" || next === "all") setScope(next);
          }}
        >
          {(["tab", "host", "all"] as const).map((item) => (
            <option key={item} value={item}>
              {labels[item]}
            </option>
          ))}
        </select>
      </label>
      {confirmation ? (
        <fieldset aria-label="Confirm deletion">
          <p>
            Delete command history and {confirmation.logs.length} recordings for {target}?
          </p>
          <button className="btn btn-danger" disabled={busy} onClick={() => void remove()}>
            Delete for {target}
          </button>
          <button className="btn" disabled={busy} onClick={() => setConfirmation(undefined)}>
            Cancel
          </button>
        </fieldset>
      ) : (
        <button
          className="btn btn-danger"
          disabled={busy || !history || (scope === "tab" && !sessionIds.length)}
          onClick={() => void prepare()}
        >
          Delete history and recordings...
        </button>
      )}
      <output aria-live="polite">{message}</output>
    </section>
  );
}
