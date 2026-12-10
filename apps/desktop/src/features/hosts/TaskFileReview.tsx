// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { Workbench } from "@/app/workbench.ts";
import { Button } from "@/design/Button.tsx";
import { Field, Textarea } from "@/design/Field.tsx";
import { GitDiffTab } from "@/features/inspector/GitDiffTab.tsx";
import { SendNotesDialog } from "@/features/inspector/SendNotesDialog.tsx";
import type { DiffNoteAnchor } from "@/features/inspector/diff-editor.ts";
import type { ProjectAgentTarget } from "@/features/inspector/diff-note-delivery.ts";
import { visibleText } from "@/features/terminal/visible-text.ts";
import { diffNoteByteLength, MAX_DIFF_NOTE_BYTES } from "@/ipc/diff-notes.ts";
import type { GitClient, GitDiffScopeSpec, GitDiffView } from "@/ipc/git.ts";
import type { TaskCheckoutSelection } from "@/ipc/projects.ts";

/** A task note is drafted against the selected checkout and line, never the parent project's notes. */
export function TaskFileReview({
  shell,
  selection,
  path,
  scope,
  head,
  comparison,
}: {
  shell: Workbench;
  selection: TaskCheckoutSelection;
  path: string;
  scope: GitDiffScopeSpec;
  head: string | null;
  comparison?: { base: string; mergeBase: string; file: GitDiffView };
}) {
  const committedFile = comparison?.file;
  const git = useMemo<Pick<GitClient, "diff">>(
    () => ({
      diff: (_id, file, side) =>
        committedFile
          ? Promise.resolve(committedFile)
          : shell.projects.taskDiff(selection, file, side ?? scope),
    }),
    [shell.projects, selection, scope, committedFile],
  );
  const [anchor, setAnchor] = useState<DiffNoteAnchor>();
  const [body, setBody] = useState("");
  const [preview, setPreview] = useState<{ payload: string; targets: ProjectAgentTarget[] }>();
  const [canCancel, setCanCancel] = useState(true);
  const [sent, setSent] = useState(false);
  const generation = useRef(0);
  const opener = useRef<HTMLButtonElement | null>(null);
  const input = useRef<HTMLTextAreaElement>(null);
  useLayoutEffect(
    () => () => {
      generation.current++;
    },
    [],
  );
  useLayoutEffect(() => {
    if (anchor && !preview) input.current?.focus();
  }, [anchor, preview]);
  const start = useCallback((line: DiffNoteAnchor, trigger: HTMLButtonElement) => {
    generation.current++;
    opener.current = trigger;
    setSent(false);
    setBody("");
    setPreview(undefined);
    setAnchor(line);
  }, []);
  const close = () => {
    generation.current++;
    setPreview(undefined);
    setCanCancel(true);
  };
  const stop = () => {
    close();
    setAnchor(undefined);
    if (opener.current?.isConnected) opener.current.focus();
  };
  const tooLarge =
    anchor && diffNoteByteLength({ path, quoted: anchor.quoted, body }) > MAX_DIFF_NOTE_BYTES;
  return (
    <>
      <GitDiffTab
        git={git}
        project={selection.projectId}
        path={path}
        scope={scope}
        {...(comparison ? { comparisonLabel: comparison.base + " to " + selection.branch } : {})}
        {...(head ? { onAddLineNote: start } : {})}
      />
      {anchor && (
        <section aria-label="Task line note">
          <p>
            <code>
              {visibleText(path)} · {anchor.side === "old" ? "Old" : "New"} line {anchor.startLine}
            </code>
          </p>
          <pre>{visibleText(anchor.quoted, Infinity)}</pre>
          <Field label="Line note">
            {(control) => (
              <Textarea
                {...control}
                ref={input}
                value={body}
                maxLength={MAX_DIFF_NOTE_BYTES}
                onChange={(e) => setBody(e.target.value)}
              />
            )}
          </Field>
          {tooLarge && <p role="alert">The note and quoted line exceed 4 KiB.</p>}
          <Button onClick={stop}>Discard note</Button>
          <Button
            disabled={Boolean(tooLarge) || !body.trim()}
            onClick={() => {
              const payload = visibleText(
                [
                  comparison
                    ? selection.branch + " (" + comparison.mergeBase + "..." + head + ")"
                    : selection.branch + " (" + scope + ")",
                  path +
                    ":" +
                    (anchor.side === "old" ? "old " : "") +
                    "L" +
                    String(anchor.startLine),
                  "> " + anchor.quoted,
                  body.trim(),
                ].join("\n"),
                Infinity,
              );
              setPreview({
                payload,
                targets: shell.diffNotes.targets(selection.projectId, undefined, selection),
              });
            }}
          >
            Review line note
          </Button>
        </section>
      )}
      {sent && <output>Line note pasted into the selected agent.</output>}
      {preview && anchor && (
        <SendNotesDialog
          title="Send task line note"
          formatted={preview.payload}
          targets={preview.targets}
          canCancelPending={canCancel}
          onClose={close}
          onSent={() => {
            stop();
            setSent(true);
          }}
          onSend={async (pane, confirmation) => {
            const request = generation.current;
            const changed = () =>
              request !== generation.current ? "The selected note changed." : undefined;
            const target = preview.targets.find((t) => t.paneId === pane);
            if (!target) return { ok: false, reason: "The selected agent session changed." };
            try {
              return await shell.agentContext.sendAgentContext(
                selection.projectId,
                target,
                preview.payload,
                confirmation,
                {
                  checkout: selection,
                  sourceProblem: changed,
                  verifySource: async () => {
                    setCanCancel(true);
                    let diff: GitDiffView | undefined;
                    let currentHead: string | null;
                    if (comparison) {
                      const [ancestor, tip, files] = await shell.projects.taskCommittedDiff(
                        selection,
                        comparison.base,
                      );
                      currentHead = tip;
                      if (ancestor === comparison.mergeBase)
                        diff = files.find((file) => file.path === path);
                    } else {
                      diff = await shell.projects.taskDiff(selection, path, scope);
                      const status = await shell.projects.taskStatus(selection);
                      currentHead =
                        status.stale || status.branch.name !== selection.branch
                          ? null
                          : status.branch.oid;
                    }
                    if (
                      changed() ||
                      !diff ||
                      currentHead !== head ||
                      !matchesLine(diff, path, anchor)
                    )
                      return "The reviewed checkout or line changed. Review the diff again.";
                    setCanCancel(false);
                    return undefined;
                  },
                },
              );
            } finally {
              if (request === generation.current) setCanCancel(true);
            }
          }}
        />
      )}
    </>
  );
}

function matchesLine(diff: GitDiffView, path: string, anchor: DiffNoteAnchor): boolean {
  return (
    diff.path === path &&
    diff.content.kind === "patch" &&
    diff.content.hunks.some((hunk) =>
      hunk.lines.some(
        (line) =>
          (anchor.side === "old" ? line.oldLine : line.newLine) === anchor.startLine &&
          line.text.replaceAll("\r\n", "\n").replaceAll("\r", "") === anchor.quoted,
      ),
    )
  );
}
