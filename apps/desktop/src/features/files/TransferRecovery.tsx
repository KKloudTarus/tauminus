// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState } from "react";
import type { TransferRecoveryView } from "@/ipc/index.ts";
import type { FilesStore } from "./files-store.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";

export function TransferRecovery({
  store,
  hostNames,
  queueState,
}: {
  store: FilesStore;
  hostNames: ReadonlyMap<string, string>;
  queueState: string;
}) {
  const [records, setRecords] = useState<TransferRecoveryView[]>([]);
  const [error, setError] = useState("");
  useEffect(() => {
    let live = true;
    void store.transferRecovery().then(
      (items) => {
        if (live) {
          setRecords(items);
          setError("");
        }
      },
      (err: unknown) => {
        if (live) setError(messageOf(err));
      },
    );
    return () => {
      live = false;
    };
    // oxlint-disable-next-line react/exhaustive-effect-dependencies -- Queue cleanup can settle a journal and host edits can change its attribution while this store stays mounted.
  }, [store, queueState, hostNames]);
  if (error) return <p role="alert">Could not read transfer recovery records. {error}</p>;
  if (!records.length) return null;
  return (
    <section aria-label="Interrupted replacements">
      <h3>Interrupted replacements</h3>
      <ul>
        {records.map((item) => {
          if (item.kind === "more")
            return (
              <li key={item.directory}>
                More records may be in <code>{item.directory}</code>.
              </li>
            );
          if (item.kind === "unreadable")
            return (
              <li key={item.record}>
                Could not read the recovery record at <code>{item.record}</code>.
              </li>
            );
          const status = item.published
            ? "Publication was confirmed."
            : "Publication was not confirmed.";
          if (item.kind === "unavailableHost")
            return (
              <li key={item.record}>
                {status} The recorded account could not be verified.
                {item.host && (
                  <>
                    {" "}
                    Recorded host ID <code>{item.host}</code>.
                  </>
                )}{" "}
                Destination <code>{item.destination}</code>. Recorded original location{" "}
                <code>{item.original}</code>. Recovery record at <code>{item.record}</code>.
              </li>
            );
          const host =
            item.kind === "local" ? "This computer" : (hostNames.get(item.host) ?? item.host);
          return (
            <li key={JSON.stringify([host, item.original])}>
              <strong>{host}</strong> {status} Destination <code>{item.destination}</code>. Recorded
              original location <code>{item.original}</code>.
            </li>
          );
        })}
      </ul>
    </section>
  );
}
