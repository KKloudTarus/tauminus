// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { Button } from "@/design/Button.tsx";
import { messageOf } from "./hosts-store.ts";

type IssuePage = [[string, string][], boolean];

export function ProjectIssuePicker({
  load,
  choose,
  disabled,
}: {
  load: (page: number) => Promise<IssuePage>;
  choose: (url: string) => void;
  disabled: boolean;
}) {
  const [result, setResult] = useState<{ page: number; issues: IssuePage }>();
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string>();
  async function show(page: number) {
    setLoading(true);
    setError(undefined);
    try {
      setResult({ page, issues: await load(page) });
    } catch (cause) {
      setError(messageOf(cause));
    } finally {
      setLoading(false);
    }
  }
  return (
    <fieldset disabled={disabled || loading}>
      <legend>GitHub issues</legend>
      <Button type="button" onClick={() => void show(result?.page ?? 1)}>
        {result ? "Refresh issues" : "List open issues"}
      </Button>
      {loading && <output>Reading GitHub issues...</output>}
      {error && <p role="alert">{error}</p>}
      {result && !error && (
        <>
          {result.issues[0].length ? (
            <ul>
              {result.issues[0].map(([url, title]) => (
                <li key={url}>
                  <Button type="button" onClick={() => choose(url)}>
                    #{url.slice(url.lastIndexOf("/") + 1)} {title}
                  </Button>
                </li>
              ))}
            </ul>
          ) : (
            <p>No open issues on this page.</p>
          )}
          {result.page > 1 && (
            <Button type="button" onClick={() => void show(result.page - 1)}>
              Previous page
            </Button>
          )}
          {result.issues[1] && (
            <Button type="button" onClick={() => void show(result.page + 1)}>
              Next page
            </Button>
          )}
        </>
      )}
    </fieldset>
  );
}
