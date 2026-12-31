// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The `tauminus` command on this computer's PATH (#1187). A saved host has no
// such row: the app provides the helper for the agents that run there.

import { useEffect, useRef, useState } from "react";

import { TerminalMark } from "@/design/icons.tsx";
import { Button } from "@/design/index.ts";
import type { CommandLineClient, CommandLineView } from "@/ipc/command-line.ts";

import { Item, SectionHead } from "./parts.tsx";

const reason = (error: unknown) => (error instanceof Error ? error.message : String(error));

type Action = "install" | "remove";

type Result = { view?: CommandLineView | undefined; error: string };

/** The last change, until a mounted row shows how it ended. */
const pending = new WeakMap<CommandLineClient, Promise<Result>>();

async function load(client: CommandLineClient): Promise<Result> {
  const last = await pending.get(client);
  if (!last) return { view: await client.status(), error: "" };
  // Its warning is told only once, and the rest may have changed since.
  const now = await client.status().catch(() => last.view);
  return {
    view: now && { ...now, warning: now.warning ?? last.view?.warning ?? null },
    error: last.error,
  };
}

async function run(client: CommandLineClient, action: Action): Promise<Result> {
  try {
    return { view: await client[action](), error: "" };
  } catch (e) {
    // Remove can fail after deleting the copy.
    const view = await client.status().catch(() => undefined);
    return { view, error: `Could not ${action}: ${reason(e)}` };
  }
}

export function CommandLine({ client }: { client: () => Promise<CommandLineClient> }) {
  const [{ view, error }, setResult] = useState<Result>({ error: "" });
  const [busy, setBusy] = useState(false);
  const mounted = useRef(false);
  useEffect(() => {
    let current = true;
    mounted.current = true;
    client()
      .then(async (c) => {
        const next = await load(c);
        if (!current) return;
        pending.delete(c);
        setResult(next);
      })
      .catch((e: unknown) => {
        if (current) setResult({ error: `Could not check: ${reason(e)}` });
      });
    return () => {
      current = false;
      mounted.current = false;
    };
  }, [client]);
  const change = async (action: Action) => {
    if (busy) return;
    setBusy(true);
    setResult({ view, error: "" });
    try {
      const c = await client();
      const done = run(c, action);
      pending.set(c, done);
      const next = await done;
      if (!mounted.current) return;
      pending.delete(c);
      setResult(next);
    } catch (e) {
      setResult({ error: `Could not ${action}: ${reason(e)}` });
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
