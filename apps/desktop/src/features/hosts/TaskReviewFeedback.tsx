// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useRef, useState } from "react";
import type { Workbench } from "@/app/workbench.ts";
import { Button } from "@/design/Button.tsx";
import { Field, TextInput } from "@/design/Field.tsx";
import type { ProjectAgentTarget } from "@/features/inspector/diff-note-delivery.ts";
import { SendNotesDialog } from "@/features/inspector/SendNotesDialog.tsx";
import { visibleText } from "@/features/terminal/visible-text.ts";
import type { TaskCheckoutSelection } from "@/ipc/projects.ts";
import { messageOf } from "./hosts-store.ts";

export function TaskReviewFeedback({
  shell,
  selection,
  head,
}: {
  shell: Workbench;
  selection: TaskCheckoutSelection;
  head: string;
}) {
  const [input, setInput] = useState("");
  const [preview, setPreview] = useState<{ payload: string; targets: ProjectAgentTarget[] }>();
  const [pending, setPending] = useState(false);
  const [canCancelPending, setCanCancelPending] = useState(true);
  const [message, setMessage] = useState("");
  const generation = useRef(0);
  useEffect(
    () => () => {
      generation.current++;
    },
    [],
  );
  const currentProject = () =>
    shell.projects
      .getSnapshot()
      .projects.some(
        (project) =>
          project.id === selection.projectId &&
          project.path === selection.projectPath &&
          project.host === null,
      );
  const read = async () =>
    visibleText(await shell.projects.taskReviewFeedback(selection, head, input.trim()), Infinity);
  const load = async () => {
    const request = ++generation.current;
    setPending(true);
    setMessage("");
    try {
      const payload = await read();
      if (request !== generation.current || !currentProject()) return;
      if (payload)
        setPreview({
          payload,
          targets: shell.diffNotes.targets(selection.projectId, undefined, selection.path),
        });
      else setMessage("No failing checks or review comments for this commit.");
    } catch (failure) {
      if (request === generation.current) setMessage(messageOf(failure));
    } finally {
      if (request === generation.current) setPending(false);
    }
  };
  const close = () => {
    generation.current++;
    setPreview(undefined);
  };
  return (
    <section>
      <Field label="GitHub pull request">
        {(control) => (
          <TextInput
            {...control}
            value={input}
            placeholder="PR number or GitHub URL"
            maxLength={2048}
            onChange={(event) => {
              close();
              setPending(false);
              setMessage("");
              setInput(event.target.value);
            }}
          />
        )}
      </Field>
      <Button
        type="button"
        disabled={!input.trim() || pending}
        busy={pending}
        onClick={() => void load()}
      >
        Load review feedback
      </Button>
      {message && <output>{message}</output>}
      {preview && (
        <SendNotesDialog
          title="Send GitHub review feedback"
          formatted={preview.payload}
          canCancelPending={canCancelPending}
          targets={preview.targets}
          onClose={close}
          onSent={() => {
            close();
            setMessage("Feedback pasted into the selected agent.");
          }}
          onSend={async (pane, confirmation) => {
            const request = generation.current;
            const invalid = () =>
              request !== generation.current || !currentProject()
                ? "The task or pull request changed. Load its feedback again."
                : undefined;
            const target = preview.targets.find((candidate) => candidate.paneId === pane);
            if (!target || invalid())
              return { ok: false, reason: "The task or agent changed. Load feedback again." };
            try {
              return await shell.agentContext.sendAgentContext(
                selection.projectId,
                target,
                preview.payload,
                confirmation,
                {
                  checkout: selection.path,
                  sourceProblem: invalid,
                  verifySource: async () => {
                    setCanCancelPending(true);
                    const feedback = await read();
                    const changed = invalid();
                    if (changed) return changed;
                    if (feedback !== preview.payload)
                      return "Review feedback changed. Close the preview and load it again.";
                    // The next synchronous target check hands the bytes to the native receiver.
                    setCanCancelPending(false);
                    return undefined;
                  },
                },
              );
            } finally {
              if (request === generation.current) setCanCancelPending(true);
            }
          }}
        />
      )}
    </section>
  );
}
