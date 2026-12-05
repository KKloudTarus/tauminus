// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host's Import from SSH config mode (spec 4.4-R2): the aliases of
// `~/.ssh/config`, read once with `ssh -G`, each with what importing it
// would do. The user chooses some; the import saves them without
// connecting (spec 20-R5), from the reading the user saw.

import { type ReactNode, useCallback, useEffect, useId, useRef, useState } from "react";

import type { AppShell } from "@/app/shell.ts";
import { Button } from "@/design/Button.tsx";
import { Checkbox } from "@/design/Controls.tsx";
import { Warning } from "@/design/icons.tsx";
import type { ImportResult, SshConfigPreview } from "@/ipc/index.ts";

import {
  configBlocked,
  configIdentity,
  configTarget,
  hostCount,
  importedMessage,
  partialImport,
} from "./add-host.ts";
import { messageOf } from "./hosts-store.ts";

/** Skips an import lists by name; the rest are counted. */
const LISTED_SKIPS = 10;

/** What the mode shows: its body and its footer's buttons. */
export interface ModeView {
  body: ReactNode;
  footer: ReactNode;
}

/** Absent while the config is being read. */
type Reading = { kind: "read"; preview: SshConfigPreview } | { kind: "failed"; message: string };

/**
 * The mode's state and view. It reads the config the first time the mode
 * shows, and keeps the reading and the choice while another mode shows.
 */
export function useSshConfigImport({
  shell,
  shown,
  onClose,
}: {
  shell: AppShell;
  /** Whether this mode is the one shown. */
  shown: boolean;
  onClose: () => void;
}): ModeView {
  const [reading, setReading] = useState<Reading>();
  const [chosen, setChosen] = useState<ReadonlySet<number>>(new Set());
  const [importing, setImporting] = useState(false);
  const [report, setReport] = useState<{ result: ImportResult; chosen: number }>();
  const rowId = useId();
  // The reading asked last: an answer to an earlier one changes nothing.
  const asked = useRef(0);
  // Whether the dialog is still open: an answer that comes after it closed
  // changes nothing. Set on mount, not only at first, as a remount sets it
  // again (React's Strict Mode mounts twice).
  const alive = useRef(false);
  useEffect(() => {
    alive.current = true;
    return () => {
      alive.current = false;
    };
  }, []);

  const start = useCallback(() => {
    const mine = ++asked.current;
    shell.hosts.sshConfigPreview().then(
      (preview) => mine === asked.current && setReading({ kind: "read", preview }),
      (error: unknown) =>
        mine === asked.current && setReading({ kind: "failed", message: messageOf(error) }),
    );
  }, [shell]);
  // Read the first time the mode shows, and not again until asked.
  const started = useRef(false);
  useEffect(() => {
    if (!shown || started.current) return;
    started.current = true;
    start();
  }, [shown, start]);
  const readAgain = () => {
    setReading(undefined);
    setChosen(new Set());
    setReport(undefined);
    start();
  };

  const preview = reading?.kind === "read" ? reading.preview : undefined;
  const picked = preview
    ? [...chosen].filter((at) => preview.hosts[at] && !configBlocked(preview.hosts[at]))
    : [];

  const importChosen = async () => {
    if (!preview || picked.length === 0 || importing) return;
    const mine = asked.current;
    setImporting(true);
    try {
      const done = await shell.hosts.importSshConfig(preview.token, picked);
      if (!alive.current || mine !== asked.current) return;
      if (done.result.skippedCount === 0) {
        shell.toast(importedMessage(done.result.added));
        onClose();
        return;
      }
      // Some were not saved: the dialog stays and says which, and why.
      setReading({ kind: "read", preview: done.preview });
      setChosen(new Set());
      setReport({ result: done.result, chosen: picked.length });
    } catch (error) {
      if (mine === asked.current) setReading({ kind: "failed", message: messageOf(error) });
    } finally {
      if (mine === asked.current) setImporting(false);
    }
  };

  const toggle = (at: number, on: boolean) =>
    setChosen((all) => {
      const next = new Set(all);
      if (on) next.add(at);
      else next.delete(at);
      return next;
    });

  const body = (
    <div>
      <p className="m-0 text-xs text-muted">
        Each alias is read with <code>ssh -G</code>, as ssh reads it: Match exec lines in your
        config run too. Nothing connects, and an import only saves.
      </p>
      {report && <Report result={report.result} chosen={report.chosen} />}
      {reading === undefined && (
        <output className="mt-3 block text-sm text-muted">Reading ~/.ssh/config…</output>
      )}
      {reading?.kind === "failed" && (
        <div
          role="alert"
          className="mt-3 flex gap-2 rounded-md border border-danger-line bg-danger-bg px-3 py-2 text-sm"
        >
          <Warning className="mt-0.5 size-4 shrink-0 text-danger" aria-hidden />
          <div className="min-w-0">
            <strong>Could not read ~/.ssh/config</strong>
            <p className="mt-1 mb-0 break-words">{reading.message}</p>
            <Button size="sm" className="mt-2" onClick={readAgain}>
              Read again
            </Button>
          </div>
        </div>
      )}
      {preview && (
        <>
          <p className="mt-3 mb-1 text-xs text-muted">
            {hostCount(preview.total)} in ~/.ssh/config on This computer
            {preview.total > preview.hosts.length &&
              `; the first ${preview.hosts.length.toLocaleString("en")} are listed`}
          </p>
          {preview.hosts.length === 0 ? (
            <p className="m-0 text-sm">~/.ssh/config names no hosts.</p>
          ) : (
            <ul aria-label="Hosts in ~/.ssh/config" className="m-0 list-none p-0">
              {preview.hosts.map((host, at) => {
                const blocked = configBlocked(host);
                const identity = configIdentity(host);
                return (
                  <li
                    // oxlint-disable-next-line react/no-array-index-key -- aliases may repeat; a reading never reorders
                    key={at}
                    className="flex items-center gap-2 border-b border-line py-1.5"
                  >
                    <Checkbox
                      className="min-w-0 flex-1"
                      checked={!blocked && chosen.has(at)}
                      disabled={blocked !== undefined || importing}
                      // Why it cannot be chosen is the text beside it.
                      aria-describedby={blocked === undefined ? undefined : `${rowId}-${at}`}
                      onChange={(event) => toggle(at, event.target.checked)}
                      label={
                        <span className="flex min-w-0 flex-col">
                          <span className="font-mono text-sm break-all">{configTarget(host)}</span>
                          {identity && (
                            <small className="font-mono text-[11px] break-all text-muted">
                              {identity}
                            </small>
                          )}
                        </span>
                      }
                    />
                    {blocked !== undefined && (
                      <small
                        id={`${rowId}-${at}`}
                        className={
                          host.state.kind === "problem"
                            ? "max-w-[45%] text-right text-xs break-words text-danger"
                            : "shrink-0 text-xs text-muted"
                        }
                      >
                        {blocked}
                      </small>
                    )}
                  </li>
                );
              })}
            </ul>
          )}
        </>
      )}
    </div>
  );

  const footer = (
    <>
      <Button disabled={importing} onClick={onClose}>
        Cancel
      </Button>
      <Button
        variant="primary"
        disabled={picked.length === 0}
        reason="Select at least one host that is not added yet"
        busy={importing}
        onClick={() => void importChosen()}
      >
        {`Import selected${picked.length > 0 ? ` (${picked.length})` : ""}`}
      </Button>
    </>
  );
  return { body, footer };
}

/** What an import that skipped some of the chosen hosts did, and why each was skipped. */
function Report({ result, chosen }: { result: ImportResult; chosen: number }) {
  const unlisted = result.skippedCount - Math.min(result.skipped.length, LISTED_SKIPS);
  return (
    <div
      role="alert"
      className="mt-3 flex gap-2 rounded-md border border-warn-line bg-warn-bg px-3 py-2 text-sm"
    >
      <Warning className="mt-0.5 size-4 shrink-0 text-warn" aria-hidden />
      <div className="min-w-0">
        <strong>{partialImport(result, chosen)}</strong>
        <ul aria-label="Skipped hosts" className="mt-1 mb-0 pl-4">
          {result.skipped.slice(0, LISTED_SKIPS).map((skip, at) => (
            // oxlint-disable-next-line react/no-array-index-key -- aliases may repeat
            <li key={at} className="break-words">
              <span className="font-mono">{skip.alias}</span>: {skip.reason}
            </li>
          ))}
          {unlisted > 0 && <li>and {unlisted} more</li>}
        </ul>
      </div>
    </div>
  );
}
