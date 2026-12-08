// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import type { ReactNode } from "react";
import { AgentMark, More, Server, TerminalMark } from "@/design/icons.tsx";

const destinations = [
  { name: "Terminal", icon: TerminalMark },
  { name: "Agents", icon: AgentMark },
  { name: "Hosts", icon: Server },
  { name: "More", icon: More },
] as const;

export type PhoneTab = (typeof destinations)[number]["name"];

interface PhoneFrameProps {
  active: PhoneTab;
  header: ReactNode;
  status?: ReactNode;
  children: ReactNode;
  /** Unknown while the agent list is opening or unavailable. */
  needsInput: number | undefined;
  onNavigate: (tab: PhoneTab) => void;
}

export function PhoneFrame({
  active,
  header,
  status,
  children,
  needsInput,
  onNavigate,
}: PhoneFrameProps) {
  return (
    <div className="tm-phone-frame">
      <header className="tm-phone-header">{header}</header>
      <main className="tm-phone-main" aria-label={active}>
        {children}
      </main>
      <footer className="tm-phone-status" aria-label="Status bar">
        {status}
      </footer>
      <nav aria-label="Workspace views" className="tm-phone-nav">
        {destinations.map(({ name, icon: Icon }) => {
          const count = name === "Agents" ? needsInput : undefined;
          return (
            <button
              key={name}
              type="button"
              aria-label={count ? `Agents, ${count} need input` : name}
              aria-current={active === name ? "page" : undefined}
              onClick={() => onNavigate(name)}
            >
              <span className="tm-phone-nav-mark" aria-hidden>
                <Icon size={24} weight={active === name ? "bold" : "regular"} />
                {count !== undefined && count > 0 && (
                  <span className="tm-phone-count">{count}</span>
                )}
              </span>
              {name}
            </button>
          );
        })}
      </nav>
    </div>
  );
}
