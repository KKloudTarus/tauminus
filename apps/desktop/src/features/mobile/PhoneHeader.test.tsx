// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { afterEach, describe, expect, it, vi } from "vitest";
import { render } from "vitest-browser-react";

import { groupRows, type ListedAgent } from "@/features/agents/agents-list.ts";
import { fakeStartOrder } from "@/ipc/fake-agents.ts";
import { PhoneHeader, PhoneListScreen } from "./PhoneHeader.tsx";
import type { MainScreen, SubScreen } from "./phone-routes.ts";

function agent(
  id: string,
  activity: ListedAgent["activity"],
  result: ListedAgent["result"],
): ListedAgent {
  return {
    key: { hostId: null, instance: "local", runtimeId: id },
    cli: "codex",
    projectId: null,
    activity,
    result,
    inputKind: null,
    question: null,
    askedMs: null,
    source: null,
    stale: false,
    changedMs: 0,
    confirmedMs: 0,
    attached: false,
    unseen: false,
    resultSerial: "0",
    cancelReport: 0,
    conversation: null,
    tracked: "test",
    pane: null,
    startOrder: fakeStartOrder(0),
  };
}

afterEach(() => {
  document.documentElement.removeAttribute("data-motion");
});

describe("Phone screen headers", () => {
  it("keeps the terminal compact", async () => {
    const view = await render(<PhoneHeader screen="Terminal" title="Build shell" />);
    const title = view.getByRole("heading", { name: "Build shell" }).element();
    expect(getComputedStyle(title).fontSize).toBe("16px");
    expect(title.closest(".tm-screen-head")?.getBoundingClientRect().height).toBe(56);
  });

  it.each([
    ["Agents", <PhoneHeader key="Agents" screen="Agents" collapsed={false} groups={[]} />],
    [
      "Hosts",
      <PhoneHeader
        key="Hosts"
        screen="Hosts"
        collapsed={false}
        hosts={0}
        connected={0}
        onAdd={() => {}}
      />,
    ],
    ["More", <PhoneHeader key="More" screen="More" collapsed={false} />],
  ] as const)("gives %s a large title", async (name, header) => {
    const view = await render(header);
    const title = view.getByRole("heading", { name }).element();
    expect(getComputedStyle(title).fontSize).toBe("28px");
  });

  it("uses the list's actual groups, including failed idle agents", async () => {
    const groups = groupRows([
      agent("a", "idle", "failed"),
      agent("b", "needsInput", null),
      agent("c", "working", null),
    ]);
    const view = await render(<PhoneHeader screen="Agents" groups={groups} collapsed={false} />);
    await expect.element(view.getByText("2 need attention")).toBeVisible();
    await expect.element(view.getByText("1 running")).toBeVisible();
    await view.rerender(
      <PhoneHeader
        screen="Agents"
        groups={groupRows([agent("c", "idle", null)])}
        collapsed={false}
      />,
    );
    expect(view.getByText("1 running").query()).toBeNull();
  });

  it("collapses after 40 px of actual scrolling and reopens on the way back", async () => {
    const view = await render(
      <div style={{ display: "grid", height: 200 }}>
        <PhoneListScreen header={{ screen: "Hosts", hosts: 2, connected: 1, onAdd: () => {} }}>
          <div style={{ height: 168 }}>List end</div>
        </PhoneListScreen>
      </div>,
    );
    const heading = view.getByRole("heading", { name: "Hosts" }).element();
    const header = heading.closest(".tm-screen-head")!;
    const list = heading.closest(".tm-phone-list-screen")!;
    const initialRange = list.scrollHeight - list.clientHeight;
    expect(initialRange).toBeGreaterThan(40);
    list.scrollTop = 40;
    await new Promise<void>((done) => requestAnimationFrame(() => done()));
    expect(header.getAttribute("data-collapsed")).toBe("false");
    list.scrollTop = 41;
    await expect.poll(() => header.getAttribute("data-collapsed")).toBe("true");
    expect(list.scrollTop).toBe(41);
    expect(list.scrollHeight - list.clientHeight).toBe(initialRange);
    list.scrollTop = 39;
    await expect.poll(() => header.getAttribute("data-collapsed")).toBe("false");
  });

  it("sizes the centred title bar and the Add host target, and opens the supplied action", async () => {
    document.documentElement.setAttribute("data-motion", "reduced");
    const add = vi.fn<() => void>();
    const view = await render(
      <PhoneHeader screen="Hosts" hosts={3} connected={1} onAdd={add} collapsed={false} />,
    );
    await expect.element(view.getByText("3 hosts, 1 connected")).toBeVisible();
    const action = view.getByRole("button", { name: "Add host" });
    expect(action.element().getBoundingClientRect().width).toBeGreaterThanOrEqual(44);
    expect(action.element().getBoundingClientRect().height).toBeGreaterThanOrEqual(44);
    await action.click();
    expect(add).toHaveBeenCalledTimes(1);
    await view.rerender(
      <PhoneHeader screen="Hosts" hosts={3} connected={1} onAdd={add} collapsed />,
    );
    const heading = view.getByRole("heading", { name: "Hosts" }).element();
    const rect = heading.getBoundingClientRect();
    const bar = heading.closest(".tm-screen-head")!.getBoundingClientRect();
    expect(bar.height).toBe(52);
    expect(Math.abs((rect.left + rect.right - bar.left - bar.right) / 2)).toBeLessThanOrEqual(1);
    expect(getComputedStyle(heading).transitionDuration).toBe("0s");
  });

  it.each(
    Object.entries({
      Terminal: ["New tab", "Tabs", "Compose"],
      Agents: ["Needs input"],
      Hosts: ["Host settings"],
      More: [
        "Files",
        "Changes",
        "Ports",
        "Transfers",
        "Preview",
        "Host tools",
        "Settings",
        "Session sharing",
        "Start",
      ],
    } satisfies Record<MainScreen, SubScreen[]>).flatMap(([parent, screens]) =>
      screens.map((screen) => ({ screen, parent })),
    ),
  )("returns from $screen via a named, touch-sized back action", async ({ screen, parent }) => {
    const back = vi.fn<(parent: MainScreen) => void>();
    const view = await render(<PhoneHeader screen={screen} onBack={back} />);
    const button = view.getByRole("button", { name: `Back to ${parent}` });
    const rect = button.element().getBoundingClientRect();
    expect(rect.width).toBeGreaterThanOrEqual(44);
    expect(rect.height).toBeGreaterThanOrEqual(44);
    expect(button.element().closest(".tm-screen-head")?.getBoundingClientRect().height).toBe(52);
    await button.click();
    expect(back).toHaveBeenCalledWith(parent);
  });
});
