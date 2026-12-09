// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import type { GitClient } from "@/ipc/git.ts";

/** Mounted per checkout and head. The comparison reads committed Git objects only. */
export function PullRequestDraft({ git, project }: { git: GitClient; project: string }) {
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
      setText(await git.pullRequestText(project, base.trim()));
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : "Could not compare the branches");
    } finally {
      setPending(false);
    }
  };
  return (
    <fieldset aria-label="Pull request draft">
      <button aria-expanded={open} onClick={() => setOpen(!open)}>
        Draft pull request
      </button>
      {open && (
        <>
          <label>
            Base branch
            <input
              value={base}
              placeholder="main or refs/remotes/origin/main"
              disabled={pending || text !== undefined}
              onChange={(e) => setBase(e.target.value)}
            />
          </label>
          {text === undefined ? (
            <button disabled={!base.trim() || pending} onClick={() => void generate()}>
              Generate from committed changes
            </button>
          ) : (
            <>
              <label>
                Pull request description
                <textarea value={text} rows={8} onChange={(e) => setText(e.target.value)} />
              </label>
              <button onClick={() => setText(undefined)}>Discard draft and compare again</button>
            </>
          )}
          {pending && <output>Comparing branches…</output>}
          {error && <p role="alert">{error}</p>}
        </>
      )}
    </fieldset>
  );
}
