// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useState } from "react";
import { Button } from "@/design/Button.tsx";
import { messageOf } from "./hosts-store.ts";

type Page = [string, [string, string][], string | null];

export function LinearIssuePicker({
  load,
  choose,
  disabled,
}: {
  load: (provider: string | null, after: string | null) => Promise<Page>;
  choose: (url: string, provider: string) => void;
  disabled: boolean;
}) {
  const [page, setPage] = useState<Page>();
  const [history, setHistory] = useState<(string | null)[]>([null]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string>();
  const show = async (cursors: (string | null)[], expectedProject: string | null) => {
    setLoading(true);
    setError(undefined);
    try {
      const result = await load(expectedProject, cursors.at(-1) ?? null);
      setPage(result);
      setHistory(cursors);
    } catch (cause) {
      setPage(undefined);
      setHistory([null]);
      setError(messageOf(cause));
    } finally {
      setLoading(false);
    }
  };
  return (
    <fieldset disabled={disabled || loading}>
      <legend>Linear issues</legend>
      <Button type="button" onClick={() => void show(history, page?.[0] ?? null)}>
        {page ? "Refresh Linear issues" : "List Linear issues"}
      </Button>
      {loading && <output>Reading Linear issues...</output>}
      {error && <p role="alert">{error}</p>}
      {page && (
        <>
          {page[1].length > 0 ? (
            <ul>
              {page[1].map(([url, title]) => (
                <li key={url}>
                  <Button type="button" onClick={() => choose(url, page[0])}>
                    {url.slice(url.lastIndexOf("/") + 1)} {title}
                  </Button>
                </li>
              ))}
            </ul>
          ) : (
            <p>No open Linear issues on this page.</p>
          )}
          {history.length > 1 && (
            <Button type="button" onClick={() => void show(history.slice(0, -1), page[0])}>
              Previous Linear page
            </Button>
          )}
          {page[2] !== null && (
            <Button type="button" onClick={() => void show([...history, page[2]], page[0])}>
              Next Linear page
            </Button>
          )}
        </>
      )}
    </fieldset>
  );
}
