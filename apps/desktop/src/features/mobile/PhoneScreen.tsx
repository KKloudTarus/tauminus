// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type ReactNode, useSyncExternalStore } from "react";
import type { GitClient } from "@/ipc/git.ts";
import type { AppShell } from "@/app/shell.ts";
import { IconButton } from "@/design/Button.tsx";
import { Search } from "@/design/icons.tsx";
import { useTabRefs } from "@/features/hosts/host-nodes.ts";
import { connectionOf } from "@/features/hosts/host-status.ts";
import { unlistedHosts } from "@/features/hosts/host-tree.ts";
import { PhoneTerminal } from "./PhoneTerminal.tsx";
import { PhoneHeader, PhoneListScreen } from "./PhoneHeader.tsx";
import type { MainScreen, PhoneRoute } from "./phone-routes.ts";

const noSubscribe = () => () => {};

function HostsScreen({ shell, children }: { shell: AppShell; children: ReactNode }) {
  const state = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const links = useSyncExternalStore(shell.subscribe, () => shell.getState().hostLinks);
  const { tabRefs } = useTabRefs(shell);
  const saved = state.view.hosts;
  const unlisted = unlistedHosts(new Set(saved.map((host) => host.id)), tabRefs);
  // This computer is the first row. A deleted host with open tabs still has a row.
  const hosts = state.status === "ready" ? 1 + saved.length + unlisted.length : undefined;
  const connections = saved.map((host) => connectionOf(links.get(host.id)));
  const connected =
    hosts !== undefined && !unlisted.length && connections.every(Boolean)
      ? 1 + connections.filter((connection) => connection?.kind === "connected").length
      : undefined;
  return (
    <PhoneListScreen header={{ screen: "Hosts", hosts, connected, onAdd: () => shell.addHost() }}>
      {children}
    </PhoneListScreen>
  );
}

function AgentsScreen({ shell, children }: { shell: AppShell; children: ReactNode }) {
  const state = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () =>
    shell.agentSessions?.getSnapshot(),
  );
  const groups = state?.loaded && state.error === undefined ? state.groups : undefined;
  return <PhoneListScreen header={{ screen: "Agents", groups }}>{children}</PhoneListScreen>;
}

export function PhoneScreen({
  screen,
  shell,
  git,
  onSearch,
  onBack,
  children,
}: {
  screen: PhoneRoute;
  shell: AppShell;
  git?: GitClient | undefined;
  onSearch: () => void;
  onBack: (parent: MainScreen) => void;
  children: ReactNode;
}) {
  if (screen === "Terminal")
    return (
      <PhoneTerminal shell={shell} git={git} onSearch={onSearch}>
        {children}
      </PhoneTerminal>
    );
  if (screen === "Hosts") return <HostsScreen shell={shell}>{children}</HostsScreen>;
  if (screen === "Agents") return <AgentsScreen shell={shell}>{children}</AgentsScreen>;
  if (screen === "More") return <PhoneListScreen header={{ screen }}>{children}</PhoneListScreen>;
  const search = <IconButton label="Search commands" icon={<Search />} onClick={onSearch} />;
  return (
    <>
      <header className="tm-phone-screen-banner">
        <PhoneHeader screen={screen} onBack={onBack} trailing={search} />
      </header>
      {screen === "Start" ? (
        <div className="tm-phone-main">{children}</div>
      ) : (
        <main aria-label={screen} className="tm-phone-main">
          {children}
        </main>
      )}
    </>
  );
}
