// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";
import { render } from "vitest-browser-react";

import { fakeHosts } from "@/ipc/fake-hosts.ts";

import {
  EditorDialog,
  guardFields,
  sessionFields,
  sessionSettingsFor,
  withEdits,
  withGuard,
  withSession,
} from "./HostEditor.tsx";
import { HostsStore } from "./hosts-store.ts";

const snippet = (id: string) => ({ id, name: id, folder: null, body: "true", variables: [] });

describe("withEdits", () => {
  it("keeps what the form does not show", () => {
    const base = {
      route: { kind: "proxyCommand", command: "nc %h %p" } as const,
      methods: ["agent", "password"] as ("agent" | "password")[],
      identitiesOnly: true,
    };
    const edited = withEdits(base, { user: "deploy", port: "2222", jumps: "" });
    expect(edited).toMatchObject({ ...base, user: "deploy", port: 2222, jumps: null });
  });

  it("keeps a file list set empty, Add host's vault key alone, through an edit", () => {
    const fields = { user: "", port: "", jumps: "" };
    const chosen = { identity: "ops", identitiesOnly: true, identityFiles: [] };
    expect(withEdits(chosen, { ...fields, identityFiles: " " })).toMatchObject(chosen);
    // A list with files that the user empties inherits, as before.
    expect(
      withEdits({ identityFiles: ["~/.ssh/a"] }, { ...fields, identityFiles: "" }).identityFiles,
    ).toBeNull();
    expect(withEdits({}, { ...fields, identityFiles: "" }).identityFiles).toBeNull();
    expect(withEdits(chosen, { ...fields, identityFiles: "~/.ssh/b" }).identityFiles).toEqual([
      "~/.ssh/b",
    ]);
  });

  it("maps blank fields to inherit and the direct box to no jump hosts", () => {
    expect(withEdits({ user: "old" }, { user: " ", port: "", jumps: "a, b" })).toMatchObject({
      user: null,
      port: null,
      jumps: ["a", "b"],
    });
    expect(withEdits({}, { user: "", port: "", jumps: "a", direct: true }).jumps).toEqual([]);
    // A blank agent inherits; one not shown keeps what was set.
    const base = { identityAgent: "none" };
    const fields = { user: "", port: "", jumps: "" };
    expect(withEdits(base, { ...fields, identityAgent: " " }).identityAgent).toBeNull();
    expect(withEdits(base, { ...fields, identityAgent: " ~/a.sock " }).identityAgent).toBe(
      "~/a.sock",
    );
    expect(withEdits(base, fields).identityAgent).toBe("none");
  });
});

describe("withGuard", () => {
  it("round-trips the guard settings and drops an empty one", () => {
    const guard = { enabled: false, allow: ["ls *"], deny: ["reboot", "rm -rf /x, y"] };
    expect(withGuard({ user: "u" }, guardFields(guard))).toEqual({ user: "u", guard });
    expect(withGuard({ guard }, guardFields(null))).toEqual({ guard: null });
    expect(withGuard({}, { enabled: "on", allow: "  \n a \n\n", deny: "" }).guard).toEqual({
      enabled: true,
      allow: ["a"],
      deny: [],
    });
  });
});

describe("withSession", () => {
  it("round-trips agent forwarding and the environment", () => {
    const settings = {
      forwardAgent: true,
      history: false,
      encoding: "Shift_JIS" as const,
      env: [
        { name: "LANG", value: "C.UTF-8" },
        { name: "MOTD", value: "a=b c" },
      ],
    };
    expect(withSession({ user: "u" }, sessionFields(settings))).toEqual({ user: "u", ...settings });
    expect(withSession(settings, sessionFields({}))).toEqual({
      forwardAgent: null,
      history: null,
      encoding: null,
      env: null,
    });
  });

  it("keeps spaces at the end of a value and takes CRLF lines", () => {
    const result = withSession(
      {},
      {
        forwardAgent: "inherit",
        history: "inherit",
        encoding: "inherit",
        env: "X=a \r\nY=b=c\r\n",
      },
    );
    expect(result).toMatchObject({
      env: [
        { name: "X", value: "a " },
        { name: "Y", value: "b=c" },
      ],
    });
  });

  it("reports a line that is not NAME=value", () => {
    expect(
      withSession(
        {},
        {
          forwardAgent: "inherit",
          history: "inherit",
          encoding: "inherit",
          env: "LANG",
        },
      ),
    ).toBe('"LANG" is not NAME=value');
    expect(
      withSession(
        {},
        {
          forwardAgent: "inherit",
          history: "inherit",
          encoding: "inherit",
          env: "=x",
        },
      ),
    ).toMatch(/not NAME=value/);
  });
});

describe("sessionSettingsFor", () => {
  it("shows each Session setting for the protocols whose connect reads it", () => {
    expect(sessionSettingsFor("ssh")).toEqual({
      forwardAgent: true,
      env: true,
      encoding: true,
      history: true,
    });
    expect(sessionSettingsFor("telnet")).toEqual({
      forwardAgent: false,
      env: false,
      encoding: true,
      history: true,
    });
    expect(sessionSettingsFor("mosh")).toEqual({
      forwardAgent: false,
      env: false,
      encoding: false,
      history: true,
    });
    // A group's hosts may use any protocol.
    expect(sessionSettingsFor(undefined)).toEqual(sessionSettingsFor("ssh"));
  });
});

describe("EditorDialog", () => {
  it("turns the prod guard on with a deny pattern", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "db", address: "db.internal" });
    const store = new HostsStore(client);
    await store.load();
    const host = store.getSnapshot().view.hosts[0]!;
    expect(host.guarded).toBe(false);
    let closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host }}
        onClose={() => (closed = true)}
      />,
    );
    await screen.getByText("Prod guard").click();
    await screen
      .getByRole("combobox", { name: "Check commands before they run" })
      .selectOptions("on");
    await screen.getByLabelText(/Always ask before/).fill("systemctl stop *");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    const saved = store.getSnapshot().view.hosts[0]!;
    expect(saved.guarded).toBe(true);
    expect(saved.settings.guard).toEqual({ enabled: true, allow: [], deny: ["systemctl stop *"] });
  });

  it("orders startup snippets, and keeps them when the library is not loaded", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "db", address: "db.internal", startup: ["tmux"] });
    const store = new HostsStore(client);
    await store.load();
    const host = store.getSnapshot().view.hosts[0]!;

    // Without the library the field is not shown, and the save keeps them.
    let closed = false;
    const blind = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host }}
        onClose={() => (closed = true)}
      />,
    );
    await expect.element(blind.getByText("Startup snippets")).not.toBeInTheDocument();
    await blind.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    expect(store.getSnapshot().view.hosts[0]!.startup).toEqual(["tmux"]);
    await blind.unmount();

    closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        snippets={[snippet("tmux"), snippet("env")]}
        onClose={() => (closed = true)}
      />,
    );
    await screen.getByRole("combobox", { name: "Add" }).selectOptions("env");
    await screen.getByRole("button", { name: "Run env earlier" }).click();
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    expect(store.getSnapshot().view.hosts[0]!.startup).toEqual(["env", "tmux"]);
  });

  it("keeps a Telnet host's character set and history, with their inherited values", async () => {
    const client = fakeHosts();
    const ops = await client.saveGroup({
      name: "Ops",
      settings: { encoding: "UTF-8", history: false, env: [{ name: "LANG", value: "C" }] },
    });
    const opsId = ops.groups.find((g) => g.name === "Ops")!.id;
    await client.saveHost({
      label: "switch",
      address: "10.0.0.2",
      protocol: "telnet",
      group: opsId,
      settings: { env: [{ name: "TERM", value: "vt100" }] },
      forwards: [
        {
          id: "f1",
          label: "web",
          kind: "local",
          bind: "loopback",
          port: 8080,
          toHost: "dev-box",
          toPort: 3000,
          autoStart: false,
        },
      ],
    });
    const store = new HostsStore(client);
    await store.load();
    const host = store.getSnapshot().view.hosts[0]!;
    let closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host }}
        onClose={() => (closed = true)}
      />,
    );
    await screen.getByText("Session", { exact: true }).click();
    const history = screen.getByRole("combobox", { name: "Record commands in the history" });
    const encoding = screen.getByRole("combobox", { name: "Character set" });
    await expect.element(encoding).toBeVisible();
    const chosen = (select: typeof history) =>
      select.element().querySelector("option:checked")?.textContent;
    expect(chosen(history)).toBe("Inherited from Ops: Off");
    expect(chosen(encoding)).toBe("Inherited from Ops: UTF-8");
    // Telnet connects without SSH: its agent, environment and forwards are not offered.
    for (const absent of [
      screen.getByRole("combobox", { name: "Forward the SSH agent (ssh -A)" }),
      screen.getByRole("textbox", { name: /^Environment variables/u }),
      screen.getByRole("list", { name: "Inherited environment variables" }),
      screen.getByText(/^Port forwarding/u),
      screen.getByLabelText(/^Jump hosts/u),
    ]) {
      expect(absent.query()).toBeNull();
    }
    await encoding.selectOptions("windows-1252");
    await history.selectOptions("on");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    const saved = store.getSnapshot().view.hosts[0]!;
    expect(saved.settings).toMatchObject({
      encoding: "windows-1252",
      history: true,
      // What the form hides stays as saved.
      env: [{ name: "TERM", value: "vt100" }],
    });
    expect(saved.forwards.map((rule) => rule.id)).toEqual(["f1"]);
  });

  it("offers a Mosh host only the history, and says why", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "laptop", address: "laptop.lan", protocol: "mosh" });
    const store = new HostsStore(client);
    await store.load();
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => {}}
      />,
    );
    await screen.getByText("Session", { exact: true }).click();
    await expect
      .element(screen.getByRole("combobox", { name: "Record commands in the history" }))
      .toBeVisible();
    await expect.element(screen.getByText(/A Mosh terminal is always UTF-8/u)).toBeVisible();
    for (const absent of [
      screen.getByRole("combobox", { name: "Character set" }),
      screen.getByRole("combobox", { name: "Forward the SSH agent (ssh -A)" }),
      screen.getByRole("textbox", { name: /^Environment variables/u }),
    ]) {
      expect(absent.query()).toBeNull();
    }
    // Forwards still run over SSH for a Mosh host.
    await expect.element(screen.getByText(/^Port forwarding/u)).toBeVisible();
  });

  it("saves an edit without dropping the route or methods", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "legacy",
      address: "legacy.internal",
      settings: { route: { kind: "proxyCommand", command: "nc %h %p" }, methods: ["agent"] },
    });
    const store = new HostsStore(client);
    await store.load();
    const host = store.getSnapshot().view.hosts[0]!;
    let closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host }}
        onClose={() => (closed = true)}
      />,
    );
    await expect.element(screen.getByText(/Connects through ProxyCommand nc %h %p/)).toBeVisible();
    await screen.getByLabelText("Port").fill("2200");
    await screen.getByLabelText(/Agent socket/).fill("~/secretive/socket.ssh");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    const saved = store.getSnapshot().view.hosts[0]!;
    expect(saved.settings).toMatchObject({
      port: 2200,
      identityAgent: "~/secretive/socket.ssh",
      route: { kind: "proxyCommand", command: "nc %h %p" },
      methods: ["agent"],
    });
  });
});
