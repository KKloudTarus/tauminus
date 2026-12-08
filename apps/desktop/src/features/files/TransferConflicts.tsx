// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useId, useState } from "react";
import { Button } from "@/design/Button.tsx";
import { Radio, RadioGroup } from "@/design/Controls.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import type { ConflictChoice, CopyConflict, Picked } from "./sftp-copy.ts";
import { sizeText } from "./transfer-text.ts";

const choices = [
  ["replace", "Replace"],
  ["skip", "Skip"],
  ["keepBoth", "Keep both"],
] as const;

function details(entry: Picked, newer: boolean) {
  return [
    entry.kind === "dir"
      ? "Folder"
      : entry.size == null
        ? "Size unavailable"
        : sizeText(entry.size),
    entry.modified == null ? "Date unavailable" : new Date(entry.modified * 1000).toLocaleString(),
    newer ? "newer" : undefined,
  ]
    .filter(Boolean)
    .join(" · ");
}

export function TransferConflicts({
  conflicts,
  host,
  path,
  finish,
}: {
  conflicts: readonly CopyConflict[];
  host: string;
  path: string;
  finish: (choices?: ReadonlyMap<number, ConflictChoice>) => void;
}) {
  const group = useId();
  const [selected, setSelected] = useState<ReadonlyMap<number, ConflictChoice>>(new Map());
  return (
    <Dialog
      title="Resolve name conflicts"
      description={`Destination: ${host} · ${path}`}
      size="lg"
      destructive
      onClose={() => finish()}
      footer={
        <>
          <Button data-autofocus onClick={() => finish()}>
            Cancel
          </Button>
          <Button
            variant="primary"
            disabled={selected.size !== conflicts.length}
            onClick={() => finish(selected)}
          >
            Continue
          </Button>
        </>
      }
    >
      <div className="sftp-actions" aria-label="Apply to all conflicts">
        {choices.map(([choice, label]) => (
          <Button
            key={choice}
            disabled={choice === "replace" && conflicts.some((conflict) => !conflict.canReplace)}
            onClick={() => setSelected(new Map(conflicts.map(({ index }) => [index, choice])))}
          >
            {label} all
          </Button>
        ))}
      </div>
      <ul aria-label="Name conflicts" className="grid gap-3">
        {conflicts.map(({ index, incoming, existing, canReplace }) => {
          const incomingTime = incoming.modified;
          const existingTime = existing.modified;
          const dates = incomingTime != null && existingTime != null;
          return (
            <li key={index} className="border-t border-current/10 py-2">
              <p className="break-all font-medium">{incoming.name}</p>
              <p>Incoming: {details(incoming, dates && incomingTime > existingTime)}</p>
              <p>Existing: {details(existing, dates && existingTime > incomingTime)}</p>
              <RadioGroup label={`What to do with ${incoming.name}`}>
                {choices.map(([choice, label]) => (
                  <Radio
                    key={choice}
                    name={`${group}-${index}`}
                    value={choice}
                    label={label}
                    checked={selected.get(index) === choice}
                    disabled={choice === "replace" && !canReplace}
                    {...(choice === "replace" && !canReplace
                      ? {
                          reason:
                            existing.kind !== "file" || incoming.kind !== "file"
                              ? "Replace requires two regular files."
                              : !existing.digest || existing.size == null
                                ? "The destination file's contents could not be verified."
                                : "Another selected file already uses this destination.",
                        }
                      : {})}
                    onChange={() => setSelected((previous) => new Map(previous).set(index, choice))}
                  />
                ))}
              </RadioGroup>
            </li>
          );
        })}
      </ul>
    </Dialog>
  );
}
