// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The `tauminus` command on this computer's PATH (#1187). A saved host has no
// such row: the app provides the helper for the agents that run there.

import { useEffect, useState } from "react";

import { TerminalMark } from "@/design/icons.tsx";
import { Button } from "@/design/index.ts";
import type { CommandLineClient, CommandLineView } from "@/ipc/command-line.ts";

import { Item, SectionHead } from "./parts.tsx";

const reason = (error: unknown) => (error instanceof Error ? error.message : String(error));

type Action = "install" | "remove";

/** The change in progress, for a row mounted while it runs. */
const pending = new WeakMap<
  CommandLineClient,
  { action: Action; done: Promise<CommandLineView> }
>();

export function CommandLine({ client }: { client: () => Promise<CommandLineClient> }) {
  const [view, setView] = useState<CommandLineView>();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  useEffect(() => {
    let current = true;
    client()
      .then(async (c) => {
        const change = pending.get(c);
        await change?.done.catch((e: unknown) => {
          if (current) setError(`Could not ${change.action}: ${reason(e)}`);
        });
        return c.status();
      })
      .then(
        (next) => {
          if (current) setView(next);
        },
        (e: unknown) => {
          if (current) setError(`Could not check: ${reason(e)}`);
        },
      );
    return () => {
      current = false;
    };
  }, [client]);
  const change = async (action: Action) => {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      const c = await client();
      const done = c[action]().finally(() => pending.delete(c));
      pending.set(c, { action, done });
      setView(await done);
    } catch (e) {
      setError(`Could not ${action}: ${reason(e)}`);
    } finally {
      setBusy(false);
    }
  };
  return (
    <section aria-label="Command line">
      <SectionHead title="Command line · This computer" />
      <ul className="tm-set-items">
        <Item
          icon={<TerminalMark />}
          name="tauminus command"
          sub={view?.warning ?? undefined}
          tip={view?.warning ?? undefined}
          status={
            view && (
              <output className="tm-set-meta">
                {view.installed ? "Installed" : "Not installed"}
              </output>
            )
          }
          actions={
            view && (
              <Button
                size="sm"
                disabled={busy}
                onClick={() => void change(view.installed ? "remove" : "install")}
              >
                {view.installed ? "Remove" : "Install"}
              </Button>
            )
          }
        />
      </ul>
      {error && (
        <p role="alert" className="tm-set-error">
          {error}
        </p>
      )}
    </section>
  );
}
