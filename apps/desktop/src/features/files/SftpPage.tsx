// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useEffectEvent, useMemo, useState, useSyncExternalStore } from "react";
import type { AppShell } from "@/app/shell.ts";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import type { FilesClient, HostView } from "@/ipc/index.ts";
import type { LinkView } from "@/ipc/index.ts";
import { FilesStore } from "./files-store.ts";
import { FilePane } from "./SftpPane.tsx";
import { copySelection, type Location } from "./sftp-copy.ts";
import { Transfers } from "./TransferQueue.tsx";
import "./sftp.css";

export type PaneName = "Source" | "Destination";
function useLocation(
  client: FilesClient,
  shell: Pick<AppShell, "unlockVaultThen">,
  host: string,
  link: LinkView | undefined,
) {
  const store = useMemo(
    () => new FilesStore(client, host, (retry) => shell.unlockVaultThen(retry)),
    [client, host, shell],
  );
  const snapshot = useSyncExternalStore(store.subscribe, store.getSnapshot);
  const connected = link?.kind === "connected";
  useEffect(() => {
    if (!host) void store.openLocal();
    else if (connected) void store.open();
    return () => store.close();
  }, [store, host, connected]);
  const which = host ? "remote" : "local";
  const side = snapshot[which];
  return {
    host,
    store,
    snapshot,
    which,
    side,
    ready: snapshot.status === "open" && Boolean(side.path),
    location: { host, session: store.session, path: side.path },
    connect: () => {
      void store.open();
    },
    connection: !host
      ? "This computer"
      : snapshot.status === "open"
        ? "Connected"
        : !link || link.kind === "idle"
          ? "Not connected"
          : link.kind,
  } as const;
}
export type PaneModel = ReturnType<typeof useLocation>;

export function SftpPage({
  client,
  shell,
  target,
  hosts,
  links,
  compact,
}: {
  client: FilesClient;
  shell: Pick<AppShell, "unlockVaultThen">;
  target: string;
  hosts: readonly Pick<HostView, "id" | "label" | "protocol">[];
  links: ReadonlyMap<string, LinkView>;
  compact: boolean;
}) {
  const [sourceHost, setSourceHost] = useState("");
  const [destinationHost, setDestinationHost] = useState(target);
  const source = useLocation(client, shell, sourceHost, links.get(sourceHost));
  const destination = useLocation(client, shell, destinationHost, links.get(destinationHost));
  const [step, setStep] = useState<PaneName>("Source");
  const [replace, setReplace] = useState(false);
  const [groups, setGroups] = useState<
    { ids: number[]; name: PaneName; store: FilesStore; path: string }[]
  >([]);
  const queue = useMemo(
    () => new FilesStore(client, "", (retry) => shell.unlockVaultThen(retry)),
    [client, shell],
  );
  const transferRows = useSyncExternalStore(queue.subscribe, queue.getSnapshot).transfers;
  useEffect(() => {
    void queue.openQueue();
    return () => queue.close();
  }, [queue]);
  const [errors, setErrors] = useState<
    Partial<Record<PaneName, { host: string; path: string; message: string }>>
  >({});
  const [working, setWorking] = useState(false);

  const perform = async (
    name: PaneName,
    run: (to: Location, ids: number[], created: () => void) => Promise<void>,
  ) => {
    const to = name === "Source" ? source : destination;
    if (working || !to.ready) return;
    const current = to.store.currentFolder(to.which);
    setWorking(true);
    const ids: number[] = [];
    let created = false;
    setErrors((before) => ({ ...before, [name]: undefined }));
    to.store.setPaneError(to.which, undefined);
    try {
      await run(to.location, ids, () => {
        created = true;
      });
    } catch (error) {
      if (
        to.store.getSnapshot().status === "open" &&
        to.store.getSnapshot()[to.which].path === to.side.path
      )
        setErrors((before) => ({
          ...before,
          [name]: { host: to.host, path: to.side.path, message: messageOf(error) },
        }));
    } finally {
      if (ids.length)
        setGroups((prev) => [...prev, { ids, name, store: to.store, path: to.side.path }]);
      setWorking(false);
      if ((ids.length || created) && current()) {
        if (to.host) void to.store.goRemote(to.side.path);
        else void to.store.goLocal(to.side.path);
      }
      void queue.refreshQueue();
      void source.store.refreshQueue();
      void destination.store.refreshQueue();
    }
  };
  const copy = (name: PaneName, names?: readonly string[]) => {
    const from = name === "Destination" ? source : destination;
    if (!from.ready) return;
    const selected = names ? new Set(names) : from.side.selected;
    const entries = from.side.entries.filter((entry) => selected.has(entry.name));
    void perform(name, (to, ids, created) =>
      copySelection(client, from.location, to, entries, replace, ids, created),
    );
  };
  const upload = (name: PaneName, paths: readonly string[]) =>
    !paths.length
      ? Promise.resolve()
      : perform(name, async (to, ids, created) => {
          for (const path of paths) {
            const at = /^[A-Za-z]:|^\\\\/.test(path)
              ? Math.max(path.lastIndexOf("/"), path.lastIndexOf("\\"))
              : path.lastIndexOf("/");
            if (at < 0) throw new Error("The file picker returned an invalid path.");
            const parent =
              at === 0 || (at === 2 && path[1] === ":") ? path.slice(0, at + 1) : path.slice(0, at);
            // oxlint-disable-next-line no-await-in-loop -- each parent must be read before its child is queued.
            const listing = await client.localList(parent);
            const entry = listing.entries.find((item) => item.name === path.slice(at + 1));
            if (!entry) throw new Error("The selected file is missing.");
            // oxlint-disable-next-line no-await-in-loop -- retain the user's queue order.
            await copySelection(
              client,
              { host: "", path: listing.path },
              to,
              [entry],
              replace,
              ids,
              created,
            );
          }
        });
  const drop = useEffectEvent(
    async (name: PaneName, paths: readonly string[], error?: string | null) => {
      const model = name === "Source" ? source : destination;
      await upload(name, paths);
      if (error)
        setErrors((before) => ({
          ...before,
          [name]: {
            host: model.host,
            path: model.side.path,
            message: [before[name]?.message, error].filter(Boolean).join(" "),
          },
        }));
    },
  );

  useEffect(() => {
    void client.onDrop(({ paths, x, y, error }) => {
      if (x === null || y === null) return;
      const pane = document.elementFromPoint(x, y)?.closest<HTMLElement>("[data-sftp-pane]")
        ?.dataset["sftpPane"];
      if (pane === "Source" || pane === "Destination") void drop(pane, paths, error);
    });
    return () => {
      void client.onDrop(() => {});
    };
  }, [client]);
  const pane = (name: PaneName, model: PaneModel, setHost: (id: string) => void) => {
    const operation = errors[name];
    const failure = groups
      .filter((group) => group.store === model.store && group.path === model.side.path)
      .flatMap((group) => group.ids)
      .map((id) => transferRows.find((row) => row.id === id)?.status)
      .find((status) => status?.kind === "failed");
    return (
      <FilePane
        key={name + model.host}
        name={name}
        model={model}
        hosts={hosts}
        links={links}
        setHost={setHost}
        client={client}
        failure={[
          operation?.host === model.host && operation.path === model.side.path
            ? operation.message
            : undefined,
          failure?.kind === "failed" ? failure.reason : undefined,
        ]
          .filter(Boolean)
          .join(" ")}
        onCopy={(names) => copy(name, names)}
        onPick={async (folder) => {
          try {
            const current = model.store.currentFolder(model.which);
            const paths = await client.pick(folder);
            if (current() && paths.length) await upload(name, paths);
          } catch (error) {
            model.store.setPaneError(model.which, messageOf(error));
          }
        }}
      />
    );
  };
  return (
    <div className="sftp-page">
      {compact && (
        <div className="sftp-actions">
          <button type="button" className="btn" onClick={() => setStep("Source")}>
            Choose source
          </button>
          <button type="button" className="btn" onClick={() => setStep("Destination")}>
            Choose destination
          </button>
        </div>
      )}
      <div className="sftp-panes">
        {(!compact || step === "Source") && pane("Source", source, setSourceHost)}
        {(!compact || step === "Destination") && (
          <div className="sftp-arrows">
            <button
              className="btn"
              type="button"
              aria-label="Copy selected to Destination"
              disabled={
                !source.ready || !destination.ready || !source.side.selected.size || working
              }
              onClick={() => copy("Destination")}
            >
              {compact ? "Send" : "→"}
            </button>
            {!compact && (
              <button
                className="btn"
                type="button"
                aria-label="Copy selected to Source"
                disabled={
                  !source.ready || !destination.ready || !destination.side.selected.size || working
                }
                onClick={() => copy("Source")}
              >
                ←
              </button>
            )}
          </div>
        )}
        {(!compact || step === "Destination") &&
          pane("Destination", destination, setDestinationHost)}
      </div>
      <label>
        <input
          type="checkbox"
          checked={replace}
          disabled={!sourceHost && !destinationHost}
          onChange={(event) => setReplace(event.target.checked)}
        />{" "}
        Replace files of the same name
      </label>
      {groups
        .filter(
          (group) =>
            group.ids.length > 1 &&
            group.ids.some((id) => transferRows.some((row) => row.id === id)),
        )
        .map((group) => (
          <div key={group.ids[0]} className="sftp-actions">
            <span>
              {group.ids.length} items → {group.path}
            </span>
            <button className="btn" type="button" onClick={() => void queue.cancelGroup(group.ids)}>
              Cancel group
            </button>
          </div>
        ))}
      <Transfers transfers={transferRows} store={queue} />
      {[source, destination].map(
        (model) =>
          model.snapshot.prompt && (
            <PromptDialog
              key={model === source ? "source" : "destination"}
              prompt={model.snapshot.prompt.prompt}
              onAnswer={model.snapshot.prompt.answer}
            />
          ),
      )}
    </div>
  );
}
