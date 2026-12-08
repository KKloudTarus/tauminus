// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { createPortal } from "react-dom";
import { type ReactNode, useLayoutEffect, useState, useSyncExternalStore } from "react";

import { PhoneMore, type PhoneMoreContext } from "@/features/mobile/PhoneMore.tsx";
import { PhoneScreenHeader } from "@/features/mobile/PhoneScreen.tsx";
import { AgentsList, useOpenRow } from "@/features/agents/AgentsRegion.tsx";
import { Frame, FrameContext, Mount, slotHost, type FrameProps } from "./Frame.tsx";
import { PhoneFrame, type PhoneTab } from "./PhoneFrame.tsx";
import { phoneLayout, watchPhoneLayout } from "./phone-layout.ts";
import type { Workbench } from "./workbench.ts";

interface ResponsiveFrameProps extends FrameProps, PhoneMoreContext {
  phoneTab: PhoneTab;
  setPhoneTab: (tab: PhoneTab) => void;
  shell: Workbench;
}

export function ResponsiveFrame({
  shell,
  phoneTab,
  setPhoneTab,
  project,
  store,
  editor,
  ...desktop
}: ResponsiveFrameProps) {
  const phone = useSyncExternalStore(watchPhoneLayout, phoneLayout);
  const [hostSlot] = useState(slotHost);
  const hostView = (
    <Mount
      host={hostSlot}
      className={phone ? "flex w-full flex-col" : "flex h-full min-h-0 w-full flex-1 flex-col"}
    />
  );
  const dismissHosts = () => {
    desktop.onNavSheetChange(false);
    desktop.onDismiss?.();
  };
  return (
    <>
      {phone ? (
        <PhoneWorkspace
          tab={phoneTab}
          setTab={setPhoneTab}
          project={project}
          store={store}
          editor={editor}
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
  tab,
  setTab,
  project,
  store,
  editor,
  shell,
  frame,
  hosts,
  hostSlot,
}: {
  shell: Workbench;
  frame: FrameProps;
  hosts: ReactNode;
  hostSlot: HTMLElement;
  tab: PhoneTab;
  setTab: (tab: PhoneTab) => void;
} & PhoneMoreContext) {
  const active = frame.navSheet ? "Hosts" : tab === "Hosts" ? "Terminal" : tab;
  const go = (next: PhoneTab) => {
    shell.agentActivity.setPhoneTerminalVisible(next === "Terminal");
    frame.onNavSheetChange(next === "Hosts");
    shell.savedWorkspaces.closeStart(false);
    setTab(next);
  };
  const needsInput = useSyncExternalStore(shell.agentSessions?.subscribe ?? noSubscribe, () => {
    const list = shell.agentSessions?.getSnapshot();
    return list?.loaded && !list.error ? list.needsInput : undefined;
  });
  const activeTab = useSyncExternalStore(
    shell.workspace.subscribe,
    () => shell.workspace.activeTab?.id,
  );
  const title = useSyncExternalStore(shell.tabNames.subscribe, () =>
    activeTab ? shell.tabNames.nameOf(activeTab) : "",
  );
  useLayoutEffect(() => {
    shell.windowLayout.setFrameMode("narrow", "phone");
    if (hostSlot.querySelector("dialog[open]")) shell.windowLayout.setNavSheet(true);
    return () => {
      if (!phoneLayout()) {
        shell.windowLayout.selectDeviceLayout("desktop");
        shell.agentActivity.setPhoneTerminalVisible(true);
      }
    };
  }, [hostSlot, shell]);
  useLayoutEffect(() => {
    shell.agentActivity.setPhoneTerminalVisible(active === "Terminal");
  }, [active, shell]);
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
    return (
      <FrameContext value={{ mode: "narrow", phone: true, dismiss, inspectorVisible: false }}>
        <PhoneMore
          shell={shell}
          project={project}
          store={store}
          editor={editor}
          status={frame.statusExtra}
          needsInput={needsInput}
          onNavigate={go}
          onTerminal={dismiss}
          banner={frame.banner}
        />
      </FrameContext>
    );
  return (
    <FrameContext value={{ mode: "narrow", phone: true, dismiss, inspectorVisible: false }}>
      <PhoneFrame
        active={active}
        screen={frame.cover ? "Start" : active}
        status={frame.statusExtra}
        needsInput={needsInput}
        onNavigate={go}
        header={
          <PhoneScreenHeader
            screen={frame.cover ? "Start" : active}
            shell={shell}
            title={title}
            onSearch={frame.onSearch}
            onBack={go}
          />
        }
      >
        {frame.banner}
        {body}
      </PhoneFrame>
    </FrameContext>
  );
}

const noSubscribe = () => () => {};
