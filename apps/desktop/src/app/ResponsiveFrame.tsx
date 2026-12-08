// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { createPortal } from "react-dom";
import { type ReactNode, useLayoutEffect, useState, useSyncExternalStore } from "react";

import { Button } from "@/design/Button.tsx";
import type { GitClient } from "@/ipc/git.ts";
import { PhoneScreen } from "@/features/mobile/PhoneScreen.tsx";
import { AgentsList, useOpenRow } from "@/features/agents/AgentsRegion.tsx";
import { Frame, FrameContext, Mount, slotHost, type FrameProps } from "./Frame.tsx";
import { PhoneFrame, type PhoneTab } from "./PhoneFrame.tsx";
import { phoneLayout, watchPhoneLayout } from "./phone-layout.ts";
import type { AppShell } from "./shell.ts";

interface ResponsiveFrameProps extends FrameProps {
  git?: GitClient | undefined;
  shell: AppShell;
}

export function ResponsiveFrame({ shell, git, ...desktop }: ResponsiveFrameProps) {
  const phone = useSyncExternalStore(watchPhoneLayout, phoneLayout);
  const [hostSlot] = useState(slotHost);
  const hostView = <Mount host={hostSlot} className="flex h-full min-h-0 w-full flex-1 flex-col" />;
  const dismissHosts = () => {
    desktop.onNavSheetChange(false);
    desktop.onDismiss?.();
  };
  return (
    <>
      {phone ? (
        <PhoneWorkspace
          git={git}
          shell={shell}
          hosts={hostView}
          hostSlot={hostSlot}
          frame={desktop}
        />
      ) : (
        <Frame {...desktop} sidebar={hostView} />
      )}
      {createPortal(
        <FrameContext
          value={{
            mode: phone ? "narrow" : shell.getState().frameMode,
            phone,
            dismiss: dismissHosts,
          }}
        >
          {desktop.sidebar}
        </FrameContext>,
        hostSlot,
      )}
    </>
  );
}

function PhoneWorkspace({
  shell,
  git,
  frame,
  hosts,
  hostSlot,
}: {
  shell: AppShell;
  git?: GitClient | undefined;
  frame: FrameProps;
  hosts: ReactNode;
  hostSlot: HTMLElement;
}) {
  const [tab, setTab] = useState<PhoneTab>("Terminal");
  const active = frame.navSheet ? "Hosts" : tab === "Hosts" ? "Terminal" : tab;
  const go = (next: PhoneTab) => {
    if (shell.getState().tabLauncher) shell.closeTabLauncher(false);
    shell.setPhoneTerminalVisible(next === "Terminal");
    frame.onNavSheetChange(next === "Hosts");
    shell.closeStart(false);
    setTab(next);
  };
  const needsInput = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () => {
    const list = shell.agentSessions?.getSnapshot();
    return list?.loaded && !list.error ? list.needsInput : undefined;
  });
  const launcherOpen = useSyncExternalStore(shell.subscribe, () => !!shell.getState().tabLauncher);
  useLayoutEffect(() => {
    shell.setFrameMode("narrow", "phone");
    if (hostSlot.querySelector("dialog[open]")) shell.setNavSheet(true);
    return () => {
      if (!phoneLayout()) {
        if (shell.getState().tabLauncher) shell.closeTabLauncher(false);
        shell.selectDeviceLayout("desktop");
        shell.setPhoneTerminalVisible(true);
      }
    };
  }, [hostSlot, shell]);
  useLayoutEffect(() => {
    shell.setPhoneTerminalVisible(active === "Terminal" && !launcherOpen);
  }, [active, launcherOpen, shell]);
  const dismiss = () => go("Terminal");
  const { open, opening, dialog } = useOpenRow(shell, dismiss);
  let body = frame.children;
  if (frame.cover) body = frame.cover;
  else if (active === "Hosts") body = hosts;
  else if (active === "Agents")
    body = shell.agentSessions ? (
      <>
        <AgentsList
          store={shell.agentSessions}
          shell={shell}
          open={(row) => void open(row)}
          opening={opening}
        />
        {dialog}
      </>
    ) : (
      <p className="p-4">Agent sessions unavailable</p>
    );
  else if (active === "More")
    body = (
      <div className="flex flex-col items-start gap-2 p-4">
        <Button onClick={() => shell.openHostTools(shell.focusedHost()?.id ?? null)}>
          Host tools
        </Button>
        <Button onClick={() => shell.commands.run("app.settings")}>Settings</Button>
        <Button onClick={() => shell.commands.run("app.startScreen")}>Start</Button>
        <Button onClick={frame.onSearch}>Search commands</Button>
      </div>
    );
  return (
    <FrameContext value={{ mode: "narrow", dismiss, inspectorVisible: false }}>
      <PhoneFrame active={active} needsInput={needsInput} onNavigate={go}>
        <PhoneScreen
          screen={frame.cover ? "Start" : active}
          shell={shell}
          git={git}
          onSearch={frame.onSearch}
          onBack={go}
        >
          {frame.banner}
          {body}
        </PhoneScreen>
      </PhoneFrame>
    </FrameContext>
  );
}

const noSubscribe = () => () => {};
