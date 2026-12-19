// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { Button } from "@/design/Button.tsx";
import { Field, TextInput, Textarea } from "@/design/Field.tsx";
import { ChevronDown, ChevronRight, GitChanges } from "@/design/icons.tsx";

import "./pull-request-draft.css";

/** Mounted per checkout and head. The comparison reads committed Git objects only. */
export function PullRequestDraft({
  compare,
  disabled = false,
}: {
  disabled?: boolean;
  compare: (base: string) => Promise<string>;
}) {
  const [open, setOpen] = useState(false);
  const [base, setBase] = useState("");
  const [text, setText] = useState<string>();
  const [pending, setPending] = useState(false);
  const [error, setError] = useState("");
  const generate = async () => {
    if (pending || !base.trim()) return;
    setPending(true);
    setError("");
    try {
      setText(await compare(base.trim()));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not compare the branches");
    } finally {
      setPending(false);
    }
  };
  return (
    <fieldset disabled={disabled} aria-label="Pull request draft" className="tm-pr-draft">
      <Button
        variant="ghost"
        size="sm"
        icon={<GitChanges />}
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        Draft pull request {open ? <ChevronDown /> : <ChevronRight />}
      </Button>
      {open && (
        <>
          <Field label="Base branch">
            {(control) => (
              <TextInput
                {...control}
                value={base}
                placeholder="main or refs/remotes/origin/main"
                disabled={pending || text !== undefined}
                onChange={(e) => setBase(e.target.value)}
              />
            )}
          </Field>
          {text === undefined ? (
            <Button
              variant="primary"
              size="sm"
              reason={pending ? "Comparing branches" : "Enter a base branch"}
              disabled={!base.trim() || pending}
              onClick={() => void generate()}
            >
              Generate from committed changes
            </Button>
          ) : (
            <>
              <Field label="Pull request description">
                {(control) => (
                  <Textarea
                    {...control}
                    value={text}
                    rows={8}
                    onChange={(e) => setText(e.target.value)}
                  />
                )}
              </Field>
              <Button size="sm" onClick={() => setText(undefined)}>
                Discard draft and compare again
              </Button>
            </>
          )}
          {pending && <output>Comparing branches…</output>}
          {error && <p role="alert">{error}</p>}
        </>
      )}
    </fieldset>
  );
}
