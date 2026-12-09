// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useMemo, useState } from "react";
import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { Field, TextInput } from "@/design/Field.tsx";
import { Select } from "@/design/Select.tsx";
import { GitDiffTab } from "@/features/inspector/GitDiffTab.tsx";
import type { GitClient, GitStatusEntryView, GitStatusView } from "@/ipc/git.ts";
import type { ProjectView, TaskCheckoutSelection, TaskWorktreeView } from "@/ipc/projects.ts";
import { messageOf } from "./hosts-store.ts";
import type { ProjectsStore } from "./projects-store.ts";

type Reads = Pick<ProjectsStore, "taskStatus" | "taskDiff" | "taskPullRequestText">;

function CheckoutResult({
  reads,
  selection,
  base,
}: {
  reads: Reads;
  selection: TaskCheckoutSelection;
  base: string;
}) {
  const [status, setStatus] = useState<GitStatusView>();
  const [statusError, setStatusError] = useState<string>();
  const [committed, setCommitted] = useState<string>();
  const [commitError, setCommitError] = useState<string>();
  const [file, setFile] = useState<GitStatusEntryView>();
  const git = useMemo<Pick<GitClient, "diff">>(
    () => ({
      diff: (_projectId, path, scope) => reads.taskDiff(selection, path, scope ?? "head"),
    }),
    [reads, selection],
  );
  useEffect(() => {
    let current = true;
    void reads.taskStatus(selection).then(
      (value) => {
        if (current) setStatus(value);
      },
      (error: unknown) => {
        if (current) setStatusError(messageOf(error));
      },
    );
    if (base)
      void reads.taskPullRequestText(selection, base).then(
        (value) => {
          if (current) setCommitted(value);
        },
        (error: unknown) => {
          if (current) setCommitError(messageOf(error));
        },
      );
    return () => {
      current = false;
    };
  }, [reads, selection, base]);
  return (
    <section aria-label={selection.branch}>
      <h3>{selection.branch}</h3>
      <code className="break-all">{selection.path}</code>
      {statusError ? (
        <p role="alert">{statusError}</p>
      ) : !status ? (
        <output>Reading worktree…</output>
      ) : (
        <>
          {status.branch.oid && (
            <p>
              HEAD <code>{status.branch.oid}</code>
            </p>
          )}
          {status.stale && <output>Cached status</output>}
          {status.truncated && <output>Git returned a partial list of changes.</output>}
          {!status.truncated && !status.entries.length && <p>No working tree or staged changes.</p>}
          <ul>
            {status.entries.map((entry) => (
              <li key={JSON.stringify([entry.path, entry.staged])}>
                <Button
                  size="sm"
                  disabled={!entry.exactPath}
                  aria-pressed={file === entry}
                  onClick={() => setFile(entry)}
                >
                  {entry.path} · {entry.staged ? "Staged" : "Working tree"} · {entry.state}
                </Button>
              </li>
            ))}
          </ul>
          {file && (
            <GitDiffTab
              key={JSON.stringify([file.path, file.staged])}
              git={git}
              project={selection.projectId}
              path={file.path}
              scope={file.staged ? "staged" : "unstaged"}
            />
          )}
        </>
      )}
      {base && (
        <div>
          <h4>Committed changes against {base}</h4>
          {commitError ? (
            <p role="alert">{commitError}</p>
          ) : committed === undefined ? (
            <output>Reading committed changes…</output>
          ) : (
            <pre className="whitespace-pre-wrap break-all">{committed}</pre>
          )}
        </div>
      )}
    </section>
  );
}

export function CompareTaskWorktrees({
  project,
  entries,
  reads,
  onClose,
}: {
  project: Pick<ProjectView, "id" | "path">;
  entries: readonly TaskWorktreeView[];
  reads: Reads;
  onClose: () => void;
}) {
  const choices = useMemo(
    () =>
      entries.flatMap((entry) =>
        entry.identity
          ? [
              {
                projectId: project.id,
                projectPath: project.path,
                path: entry.path,
                branch: entry.branch,
                identity: entry.identity,
              },
            ]
          : [],
      ),
    [project.id, project.path, entries],
  );
  const [keys, setKeys] = useState(() =>
    choices.slice(0, 2).map((choice) => JSON.stringify(choice)),
  );
  const [input, setInput] = useState("");
  const [comparison, setComparison] = useState({ base: "", revision: 0 });
  return (
    <Dialog
      title="Compare task worktrees"
      size="lg"
      onClose={onClose}
      footer={<Button onClick={onClose}>Close</Button>}
    >
      <form
        onSubmit={(event) => {
          event.preventDefault();
          setComparison({ base: input.trim(), revision: comparison.revision + 1 });
        }}
      >
        <Field
          label="Base branch for committed changes"
          hint="Leave empty to compare working trees."
        >
          {(control) => (
            <TextInput
              {...control}
              value={input}
              onChange={(event) => setInput(event.target.value)}
              maxLength={255}
            />
          )}
        </Field>
        <Button type="submit">Refresh comparison</Button>
      </form>
      <div className="grid gap-4 md:grid-cols-2">
        {keys.map((key, index) => {
          const selected = choices.find((entry) => JSON.stringify(entry) === key);
          return (
            <div className="min-w-0" key={index === 0 ? "first" : "second"}>
              <Field label={index === 0 ? "First worktree" : "Second worktree"}>
                {(control) => (
                  <Select
                    {...control}
                    value={key}
                    options={choices
                      .map((choice) => ({ value: JSON.stringify(choice), label: choice.branch }))
                      .filter((choice) => choice.value !== keys[1 - index])}
                    onChange={(next) =>
                      setKeys((prev) => prev.map((value, i) => (i === index ? next : value)))
                    }
                  />
                )}
              </Field>
              {!selected && (
                <p role="alert">The selected checkout changed. Choose a worktree again.</p>
              )}
              {selected && (
                <CheckoutResult
                  key={JSON.stringify([selected, comparison])}
                  selection={selected}
                  reads={reads}
                  base={comparison.base}
                />
              )}
            </div>
          );
        })}
      </div>
    </Dialog>
  );
}
