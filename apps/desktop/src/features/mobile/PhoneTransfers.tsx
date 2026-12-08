// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import type { Workbench } from "@/app/workbench.ts";
import { Button } from "@/design/Button.tsx";
import { SftpPage } from "@/features/files/SftpPage.tsx";
import { sharedQueue } from "@/features/files/shared-queue.ts";
import { Transfers } from "@/features/files/TransferQueue.tsx";
import { PromptDialog } from "@/features/ssh/PromptDialog.tsx";
import type { FilesClient, TransferView } from "@/ipc/index.ts";
import "@/features/files/sftp.css";

export function PhoneTransfers({ shell, host }: { shell: Workbench; host: string }) {
  if (!shell.files) return <p>File transfers unavailable.</p>;
  return <Queue client={shell.files} shell={shell} host={host} />;
}
function Queue({ client, shell, host }: { client: FilesClient; shell: Workbench; host: string }) {
  const queue = useMemo(
    () => sharedQueue(client, (retry) => shell.hostActions.unlockVaultThen(retry)),
    [client, shell],
  );
  const { transfers, queueRead, prompt, error } = useSyncExternalStore(
    queue.subscribe,
    queue.getSnapshot,
  );
  const { view } = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const links = useSyncExternalStore(shell.subscribe, () => shell.getState().hostLinks);
  const names = useMemo(
    () => new Map(view.hosts.map((item) => [item.id, item.label])),
    [view.hosts],
  );
  const [expanded, setExpanded] = useState(true);
  const [browse, setBrowse] = useState<{ row?: TransferView }>();
  useEffect(() => {
    if (browse) return undefined;
    const stop = queue.watchQueue(expanded);
    return () => {
      queue.dismissPrompts();
      stop();
    };
  }, [queue, expanded, browse]);
  if (browse)
    return (
      <>
        <Button onClick={() => setBrowse(undefined)}>Back to transfers</Button>
        <SftpPage
          client={client}
          shell={shell}
          target={host}
          hosts={view.hosts}
          links={links}
          compact
          initialReveal={browse.row}
        />
      </>
    );
  return (
    <div className="phone-transfer-queue">
      <Transfers
        transfers={transfers}
        queueRead={queueRead}
        store={queue}
        expanded={expanded}
        toggle={() => setExpanded(!expanded)}
        reveal={(row) => setBrowse({ row })}
        hostNames={names}
      />
      {error && <p role="alert">{error}</p>}
      <Button onClick={() => setBrowse({})}>New transfer</Button>
      {prompt && (
        <PromptDialog key={prompt.instance} prompt={prompt.prompt} onAnswer={prompt.answer} />
      )}
    </div>
  );
}
