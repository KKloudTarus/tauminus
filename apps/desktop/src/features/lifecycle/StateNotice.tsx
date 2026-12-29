// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useLayoutEffect, useRef, useState } from "react";

import { Button } from "@/design/Button.tsx";
import { Dialog } from "@/design/Dialog.tsx";
import { Warning } from "@/design/icons.tsx";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import type { StateNoticeClient, StateNoticeView } from "@/ipc/index.ts";

interface StateNoticeProps {
  client: StateNoticeClient;
  /** Asks to quit, with the usual confirmation. */
  onQuit: () => void;
}

const TITLES: Record<StateNoticeView["kind"], string> = {
  setAside: "Your saved workspace could not be read",
  unavailable: "Your saved workspace could not be opened",
  restartNeeded: "Open Tauminus again to start empty",
};

/**
 * Says at launch that `state.db` was damaged and set aside, or could not be
 * opened (ADR 0042). Closing it hides it for this window only; a file set
 * aside is reported at each start until the user dismisses the notice.
 */
export function StateNotice({ client, onQuit }: StateNoticeProps) {
  const [notice, setNotice] = useState<StateNoticeView | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string>();
  const [loadFailed, setLoadFailed] = useState(false);
  const primary = useRef<HTMLButtonElement>(null);
  const alertRef = useRef<HTMLParagraphElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const screen = loadFailed ? "loadFailed" : notice?.kind;
  const generation = notice?.kind === "setAside" ? notice.generation : undefined;
  const hasWarnings = notice?.kind === "setAside" && notice.warnings.length > 0;

  // The dialog remains mounted when an action replaces its contents. Keep
  // keyboard focus on the new action instead of the button that was removed.
  // Warnings come first, again for each notice that has some.
  const warned = hasWarnings ? generation : undefined;
  useLayoutEffect(() => {
    if (screen) (warned === undefined ? primary.current : contentRef.current)?.focus();
  }, [screen, warned]);

  useLayoutEffect(() => {
    if (error !== undefined) alertRef.current?.scrollIntoView({ block: "nearest" });
  }, [error]);

  useLayoutEffect(() => {
    if (generation !== undefined) contentRef.current?.scrollIntoView({ block: "start" });
  }, [generation]);

  useEffect(() => {
    let current = true;
    client.read().then(
      (next) => {
        if (current) setNotice(next);
      },
      (failure: unknown) => {
        if (current) {
          setLoadFailed(true);
          setError(messageOf(failure));
        }
      },
    );
    return () => {
      current = false;
    };
  }, [client]);

  if (!notice && !loadFailed) return null;

  const close = () => {
    setNotice(null);
    setLoadFailed(false);
  };
  const act = async (action: () => Promise<void>, noticeAfter?: StateNoticeView) => {
    // Refresh removes its own error action. Transfer focus before that button
    // disappears, even when the replacement notice has the same screen kind.
    primary.current?.focus();
    setBusy(true);
    setError(undefined);
    try {
      await action();
      setNotice(noticeAfter ?? (await client.read()));
      setLoadFailed(false);
    } catch (failure) {
      setError(messageOf(failure));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Dialog
      title={notice ? TITLES[notice.kind] : "Your saved workspace notice could not be read"}
      description={hasWarnings ? "Some files need attention" : undefined}
      icon={<Warning />}
      dismissBlocked={busy ? "Wait for the current command to finish" : undefined}
      onClose={() => {
        // A failure of the running command must still have a place to show.
        if (!busy) close();
      }}
      footer={
        <>
          {loadFailed && (
            <Button
              ref={primary}
              variant="primary"
              busy={busy}
              data-autofocus
              onClick={() => void act(async () => {})}
            >
              Try again
            </Button>
          )}
          {error && notice?.kind === "setAside" && (
            <Button busy={busy} onClick={() => void act(async () => {})}>
              Read current notice
            </Button>
          )}
          {notice?.kind === "setAside" && (
            <Button
              ref={primary}
              variant="primary"
              busy={busy}
              data-autofocus={hasWarnings ? undefined : true}
              onClick={() => void act(() => client.dismiss(notice.generation))}
            >
              Don't show again
            </Button>
          )}
          {notice?.kind === "unavailable" && (
            <>
              {notice.canStartEmpty && (
                <Button
                  busy={busy}
                  onClick={() => void act(() => client.startEmpty(), { kind: "restartNeeded" })}
                >
                  Start empty
                </Button>
              )}
              <Button
                ref={primary}
                variant="primary"
                disabled={busy}
                data-autofocus
                onClick={close}
              >
                Continue without saving
              </Button>
            </>
          )}
          {notice?.kind === "restartNeeded" && (
            <Button
              ref={primary}
              variant="primary"
              data-autofocus
              onClick={() => {
                close();
                onQuit();
              }}
            >
              Quit Tauminus
            </Button>
          )}
        </>
      }
    >
      <div
        ref={contentRef}
        tabIndex={hasWarnings ? -1 : undefined}
        data-autofocus={hasWarnings ? true : undefined}
        className="space-y-3 text-[13px]"
      >
        {notice && <NoticeBody notice={notice} />}
        {error !== undefined && (
          <p ref={alertRef} role="alert" className="break-words text-danger">
            {error}
          </p>
        )}
      </div>
    </Dialog>
  );
}

function NoticeBody({ notice }: { notice: StateNoticeView }) {
  if (notice.kind === "restartNeeded") {
    return (
      <p>
        The old file was set aside and nothing was deleted. Quit Tauminus and open it again to use
        the empty workspace. Until then, tabs and device settings are not saved.
      </p>
    );
  }
  if (notice.kind === "setAside") {
    const missing = new Set(notice.missing ?? []);
    const kept = notice.files.filter((file) => !missing.has(file));
    const gone = notice.files.filter((file) => missing.has(file));
    return (
      <>
        <p>
          The file with your tabs and device settings was damaged or could not be used, so Tauminus
          started with an empty one. Nothing was deleted:{" "}
          {gone.length === 0
            ? "the old file is in this folder."
            : "the surviving files are in this folder; names marked missing are no longer at these paths."}
        </p>
        <Folder path={notice.folder} />
        {kept.length > 0 && (
          <ul aria-label="Files kept" className="space-y-1">
            {kept.map((file) => (
              <li key={file} className="select-text break-all font-mono text-[12px]">
                {file}
              </li>
            ))}
          </ul>
        )}
        {gone.length > 0 && (
          <ul aria-label="Files missing at this path" className="space-y-1">
            {gone.map((file) => (
              <li key={file} className="select-text break-all font-mono text-[12px]">
                {file} (missing at this path)
              </li>
            ))}
          </ul>
        )}
        {notice.warnings.map((warning) => (
          <p key={warning} role="note" className="select-text break-words">
            {warning}
          </p>
        ))}
      </>
    );
  }
  return (
    <>
      <p>
        Tabs and device settings are not saved in this window. The file was left in this folder:
      </p>
      <Folder path={notice.folder} />
      <p className="select-text break-words">Reason: {notice.reason}</p>
      <p>
        {notice.canStartEmpty
          ? "Start empty sets the file aside and makes a new one. It deletes nothing."
          : "Tauminus tries again the next time it starts."}
      </p>
    </>
  );
}

function Folder({ path }: { path: string }) {
  return <p className="select-text break-all font-mono text-[12px]">{path}</p>;
}
