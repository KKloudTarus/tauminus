// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";
import { render } from "vitest-browser-react";

import type { ForwardSpec } from "@/ipc/index.ts";

import { newRow, ruleRow } from "@/features/forwards/rules.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";

import {
  EditorDialog,
  type HostDraft,
  envEntry,
  envList,
  guardFields,
  hostFieldsFor,
  savedForwards,
  sessionFields,
  sessionSettingsFor,
  withEdits,
  withGuard,
  withHiddenSaved,
  withSession,
} from "./HostEditor.tsx";
import { HostsStore } from "./hosts-store.ts";

const snippet = (id: string) => ({ id, name: id, folder: null, body: "true", variables: [] });

/** `withSession` over nothing, with only an environment drafted. */
const withEnv = (env: string) =>
  withSession({}, { forwardAgent: "inherit", history: "inherit", encoding: "inherit", env });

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
    ).toBe('"=x" has no name before =');
  });

  it("refuses what the backend's EnvVar and env_list refuse, at the line", () => {
    expect(withEnv("A-B=x")).toMatch(/^"A-B" must be 1 to 64 letters/u);
    expect(withEnv("TERM=xterm\nTERM=vt100")).toBe('"TERM" is listed twice');
  });
});

/** `count` distinct `NAME=value` lines. */
const vars = (count: number) => Array.from({ length: count }, (_, n) => `V${n}=x`);

describe("envList", () => {
  it("takes up to 32 lines with distinct names, in their order", () => {
    expect(envList(vars(32))).toHaveLength(32);
    expect(envList(["B=2", "A=1"])).toEqual([
      { name: "B", value: "2" },
      { name: "A", value: "1" },
    ]);
    expect(envList([])).toEqual([]);
  });

  it("counts every line, as the backend counts the list before it removes repeats", () => {
    expect(envList(vars(33))).toBe("At most 32 environment variables");
    // 33 lines naming 32 variables: still too many, and the count comes first.
    expect(envList([...vars(32), "V0=y"])).toBe("At most 32 environment variables");
    expect(envList([...vars(32), "BAD"])).toBe("At most 32 environment variables");
  });

  it("refuses a name listed twice, after the first line it cannot read", () => {
    expect(envList(["TERM=xterm", "LANG=C", "TERM=vt100"])).toBe('"TERM" is listed twice');
    expect(envList([" TERM =a", "TERM=b"])).toBe('"TERM" is listed twice');
    // Names differ by case, as the backend compares them.
    expect(envList(["term=a", "TERM=b"])).toHaveLength(2);
    expect(envList(["TERM=a", "TERM=a", "LA"])).toBe('"LA" is not NAME=value');
  });
});

describe("envEntry", () => {
  // The cases of `environment_variables_are_validated` in tauminus-domain.
  it("takes a line as EnvVar::parse takes its name and value", () => {
    expect(envEntry("LC_ALL=C.UTF-8")).toEqual({ name: "LC_ALL", value: "C.UTF-8" });
    expect(envEntry("_X1=a\tb")).toEqual({ name: "_X1", value: "a\tb" });
    expect(envEntry(" LANG =C")).toEqual({ name: "LANG", value: "C" });
    const names = ["", " ", "1X", "A-B", "A B", "A".repeat(65)];
    expect(names.filter((name) => typeof envEntry(`${name}=v`) !== "string")).toEqual([]);
    expect(envEntry(`${"A".repeat(64)}=v`)).toBeTypeOf("object");
    const values = ["a\u001b[31m", "a\u007f", "v".repeat(1025)];
    expect(values.filter((value) => typeof envEntry(`X=${value}`) !== "string")).toEqual([]);
    expect(envEntry(`X=${"v".repeat(1024)}`)).toBeTypeOf("object");
    expect(envEntry("LANG")).toBe('"LANG" is not NAME=value');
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

const web: ForwardSpec = {
  id: "f1",
  label: "web",
  kind: "local",
  bind: "loopback",
  port: 8080,
  toHost: "dev-box",
  toPort: 3000,
  autoStart: false,
};

describe("hostFieldsFor", () => {
  it("hides sign-in, forwards and startup for Telnet only", () => {
    expect(hostFieldsFor("telnet")).toMatchObject({
      signIn: false,
      forwards: false,
      startup: false,
    });
    for (const protocol of ["ssh", "mosh"] as const) {
      expect(hostFieldsFor(protocol)).toEqual({
        signIn: true,
        forwards: true,
        startup: true,
        session: sessionSettingsFor(protocol),
      });
    }
  });
});

describe("withHiddenSaved", () => {
  const saved: HostDraft = {
    user: "alice",
    jumps: "bastion",
    direct: false,
    identityFiles: "~/.ssh/id_work",
    identityAgent: "",
    identity: "",
    session: {
      forwardAgent: "on",
      history: "inherit",
      encoding: "UTF-8",
      env: "TERM=vt100\nLANG=C",
    },
    startup: ["tmux", "env"],
  };

  /** The environment a Mosh host saves from a draft with `env`. */
  const hide = (env: string) =>
    withHiddenSaved({ ...saved, session: { ...saved.session, env } }, saved, hostFieldsFor("mosh"))
      .session.env;

  it("keeps every field a protocol shows as drafted", () => {
    const draft: HostDraft = { ...saved, user: "bob", session: { ...saved.session, env: "BAD" } };
    expect(withHiddenSaved(draft, saved, hostFieldsFor("ssh"))).toEqual(draft);
  });

  it("puts hidden fields back as saved, keeping only what the draft cleared", () => {
    const draft: HostDraft = {
      ...saved,
      user: "bob",
      jumps: " ",
      identityAgent: "~/agent.sock",
      identity: "vault-key",
      session: { forwardAgent: "off", history: "on", encoding: "Big5", env: "TERM=xterm\nFOO" },
      startup: ["env", "new"],
    };
    expect(withHiddenSaved(draft, saved, hostFieldsFor("telnet"))).toEqual({
      ...saved,
      // Clearing is kept, so a host can leave its jump hosts behind for Telnet.
      jumps: " ",
      session: { forwardAgent: "on", history: "on", encoding: "Big5", env: "TERM=vt100\nLANG=C" },
      startup: ["env"],
    });
    expect(withHiddenSaved(draft, saved, hostFieldsFor("mosh")).session).toEqual({
      forwardAgent: "on",
      history: "on",
      encoding: "UTF-8",
      // The unfinished FOO line may stand where LANG was, so every saved line stays.
      env: "TERM=vt100\nLANG=C",
    });
  });

  it("drops a hidden environment line only when every drafted line is finished", () => {
    // LANG=C replaced by an unfinished LA, an empty name, a name the backend
    // refuses, or a list it refuses: every saved value wins.
    const drafts = [
      "TERM=vt100\nLA",
      "=C\nTERM=xterm",
      "TERM=vt100\n =C",
      "1A=x",
      "A-B=x",
      // A repeated name, which the backend refuses for the whole list.
      "TERM=vt100\nTERM=xterm",
      // 33 lines, more than the backend takes.
      Array.from({ length: 33 }, (_, n) => (n === 0 ? "LANG=C" : `V${n}=x`)).join("\n"),
    ];
    expect(drafts.map(hide)).toEqual(drafts.map(() => "TERM=vt100\nLANG=C"));
    // Every line finished: LANG was deleted, and TERM keeps its saved value.
    expect(hide("TERM=xterm\n\nFOO=1")).toBe("TERM=vt100");
    expect(hide("")).toBe("");
  });
});

describe("savedForwards", () => {
  it("keeps the saved rules the draft lists, as saved, and drops new ones", () => {
    const api: ForwardSpec = { ...web, id: "f2", label: "api" };
    const rows = [{ ...ruleRow(web), label: "" }, newRow("local")];
    expect(savedForwards(rows, [web, api])).toEqual([web]);
  });
});

/** The summary of the `<details>` section an element sits in. */
function sectionOf(element: Element): string | null | undefined {
  return element.closest("details")?.querySelector("summary")?.textContent;
}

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

  it("saves after a switch to Telnet with an empty new forward rule, keeping saved rules", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "dev",
      address: "dev.lan",
      settings: { user: "alice" },
      forwards: [web],
    });
    const store = new HostsStore(client);
    await store.load();
    let closed = false;
    const first = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => (closed = true)}
      />,
    );
    await first.getByRole("button", { name: "Add Local (-L)" }).click();
    await first.getByLabelText("User (blank inherits)").fill("bob");
    await first.getByRole("combobox", { name: "Protocol" }).selectOptions("telnet");
    await first.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    const saved = store.getSnapshot().view.hosts[0]!;
    expect(saved.protocol).toBe("telnet");
    expect(saved.forwards).toEqual([web]);
    expect(saved.settings.user).toBe("alice");
    await first.unmount();

    const second = await render(
      <EditorDialog store={store} editing={{ kind: "host", host: saved }} onClose={() => {}} />,
    );
    await second.getByRole("combobox", { name: "Protocol" }).selectOptions("ssh");
    await expect.element(second.getByLabelText("Rule name")).toHaveValue("web");
    expect(second.getByLabelText("Rule name").elements()).toHaveLength(1);
    await expect.element(second.getByLabelText("User (blank inherits)")).toHaveValue("alice");
  });

  it("saves after a switch to Mosh with an incomplete environment line", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "dev",
      address: "dev.lan",
      settings: { env: [{ name: "TERM", value: "vt100" }] },
    });
    const store = new HostsStore(client);
    await store.load();
    let closed = false;
    const first = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => (closed = true)}
      />,
    );
    await first.getByText("Session", { exact: true }).click();
    await first
      .getByRole("textbox", { name: /^Environment variables/u })
      .fill("TERM=vt100\nBROKEN");
    await first.getByRole("combobox", { name: "Protocol" }).selectOptions("mosh");
    await first.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    const saved = store.getSnapshot().view.hosts[0]!;
    expect(saved.protocol).toBe("mosh");
    expect(saved.settings.env).toEqual([{ name: "TERM", value: "vt100" }]);
    await first.unmount();

    const second = await render(
      <EditorDialog store={store} editing={{ kind: "host", host: saved }} onClose={() => {}} />,
    );
    await second.getByRole("combobox", { name: "Protocol" }).selectOptions("ssh");
    await second.getByText("Session", { exact: true }).click();
    await expect
      .element(second.getByRole("textbox", { name: /^Environment variables/u }))
      .toHaveValue("TERM=vt100");
  });

  // Unfinished, an empty name (LANG replaced by one space), names the backend
  // refuses, and a name listed twice, which it refuses for the whole list.
  it.each(["LA", " =C.UTF-8", "1A=x", "A-B=x", "TERM=xterm\nTERM=vt100"])(
    "keeps a saved environment line replaced by %j after a switch to Mosh",
    async (draft) => {
      const client = fakeHosts();
      await client.saveHost({
        label: "dev",
        address: "dev.lan",
        settings: { env: [{ name: "LANG", value: "C.UTF-8" }] },
      });
      const store = new HostsStore(client);
      await store.load();
      let closed = false;
      const first = await render(
        <EditorDialog
          store={store}
          editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
          onClose={() => (closed = true)}
        />,
      );
      await first.getByText("Session", { exact: true }).click();
      const env = first.getByRole("textbox", { name: /^Environment variables/u });
      await expect.element(env).toHaveValue("LANG=C.UTF-8");
      await env.fill(draft);
      await first.getByRole("combobox", { name: "Protocol" }).selectOptions("mosh");
      await first.getByRole("button", { name: "Save" }).click();
      await expect.poll(() => closed).toBe(true);
      const saved = store.getSnapshot().view.hosts[0]!;
      expect(saved.protocol).toBe("mosh");
      expect(saved.settings.env).toEqual([{ name: "LANG", value: "C.UTF-8" }]);
      await first.unmount();

      const second = await render(
        <EditorDialog store={store} editing={{ kind: "host", host: saved }} onClose={() => {}} />,
      );
      await second.getByRole("combobox", { name: "Protocol" }).selectOptions("ssh");
      await second.getByText("Session", { exact: true }).click();
      await expect
        .element(second.getByRole("textbox", { name: /^Environment variables/u }))
        .toHaveValue("LANG=C.UTF-8");
    },
  );

  it("shows a forward rule's error in its section and clears it with the rule", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const store = new HostsStore(client);
    await store.load();
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => {}}
      />,
    );
    await screen.getByText("Port forwarding", { exact: true }).click();
    await screen.getByRole("button", { name: "Add Local (-L)" }).click();
    await screen.getByRole("button", { name: "Save" }).click();
    const rule = screen.getByRole("alert");
    await expect.element(rule).toHaveTextContent("Give rule 1 a name");
    expect(sectionOf(rule.element())).toBe("Port forwarding (1)");

    // Closed with the same error showing: the next Save opens it again.
    const name = screen.getByLabelText("Rule name");
    await screen.getByText("Port forwarding (1)", { exact: true }).click();
    await expect.element(name).not.toBeVisible();
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.element(name).toBeVisible();
    await expect.element(name).toHaveFocus();
    await expect.element(screen.getByRole("alert")).toHaveTextContent("Give rule 1 a name");
    await screen.getByRole("button", { name: "Remove rule" }).click();
    expect(screen.getByRole("alert").query()).toBeNull();
  });

  it("shows a later rule's error at the field it names", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const store = new HostsStore(client);
    await store.load();
    let closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => (closed = true)}
      />,
    );
    await screen.getByText("Port forwarding", { exact: true }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    const names = screen.getByLabelText("Rule name");
    await names.nth(0).fill("proxy");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent("Give rule 2 a name");
    const second = names.nth(1);
    await expect.element(second).toHaveAttribute("aria-invalid", "true");
    await expect.element(second).toHaveAttribute("aria-describedby", alert.element().id);
    await expect.element(second).toHaveFocus();
    await expect.element(names.nth(0)).not.toHaveAttribute("aria-invalid");
    // The message sits in the second rule's box, right under its name row.
    const rule = second.element().closest("fieldset");
    expect(rule?.contains(alert.element())).toBe(true);
    expect(rule).not.toBe(names.nth(0).element().closest("fieldset"));

    // The listening and destination ports name the field in their own rows.
    await second.fill("tunnel");
    await screen.getByRole("button", { name: "Add Local (-L)" }).click();
    await names.nth(2).fill("db");
    await screen.getByRole("button", { name: "Save" }).click();
    const listen = screen.getByLabelText("Listen port").nth(2);
    await expect.element(listen).toHaveAttribute("aria-invalid", "true");
    await expect.element(listen).toHaveFocus();
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent("db: the listening port must be 0 to 65535");
    await listen.fill("15432");
    await screen.getByRole("button", { name: "Save" }).click();
    const host = screen.getByRole("textbox", { name: "Destination, as the server sees it" });
    const destination = screen.getByRole("textbox", { name: "Destination port" });
    await expect.element(destination).toHaveAttribute("aria-invalid", "true");
    await expect.element(destination).toHaveFocus();
    await expect.element(host).not.toHaveAttribute("aria-invalid");
    await expect
      .element(screen.getByRole("alert"))
      .toHaveTextContent("db: the destination port must be 1 to 65535");
    expect(closed).toBe(false);
  });

  it("shows a listen address the backend refuses at the later rule's field", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const store = new HostsStore(client);
    await store.load();
    let closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => (closed = true)}
      />,
    );
    await screen.getByText("Port forwarding", { exact: true }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    await screen.getByRole("button", { name: "Add SOCKS (-D)" }).click();
    await screen.getByLabelText("Rule name").nth(0).fill("proxy");
    await screen.getByLabelText("Rule name").nth(1).fill("tunnel");
    await screen.getByLabelText("Listen on this machine").nth(1).selectOptions("custom");
    const address = screen.getByLabelText("Listen address").nth(1);
    await address.fill("server.example");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect
      .element(alert)
      .toHaveTextContent("tunnel: listen on an IP address, as 192.168.1.5, not a host name");
    await expect.element(address).toHaveAttribute("aria-invalid", "true");
    await expect.element(address).toHaveAttribute("aria-describedby", alert.element().id);
    await expect.element(address).toHaveFocus();
    expect(address.element().closest("fieldset")?.contains(alert.element())).toBe(true);
    await expect
      .element(screen.getByLabelText("Listen address").nth(0))
      .not.toHaveAttribute("aria-invalid");

    // localhost is one of the words the backend takes, so the rules save.
    await address.fill("localhost");
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.poll(() => closed).toBe(true);
    expect(store.getSnapshot().view.hosts[0]!.forwards?.map((rule) => rule.bind)).toEqual([
      "loopback",
      "localhost",
    ]);
  });

  it("stops adding forward rules at the backend's 64", async () => {
    const client = fakeHosts();
    const forwards = Array.from({ length: 64 }, (_, n) => ({
      ...web,
      id: `f${n}`,
      label: `r${n}`,
    }));
    await client.saveHost({ label: "dev", address: "dev.lan", forwards });
    const store = new HostsStore(client);
    await store.load();
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => {}}
      />,
    );
    for (const name of ["Add Local (-L)", "Add Remote (-R)", "Add SOCKS (-D)"]) {
      expect(screen.getByRole("button", { name }).element()).toHaveProperty("disabled", true);
    }
    await expect.element(screen.getByText(/A host keeps at most 64 rules\./u)).toBeInTheDocument();
    await screen.getByRole("button", { name: "Remove rule" }).nth(0).click();
    await expect.element(screen.getByRole("button", { name: "Add Local (-L)" })).toBeEnabled();
  });

  it("opens the Session section at a bad environment line", async () => {
    const client = fakeHosts();
    await client.saveHost({ label: "dev", address: "dev.lan" });
    const store = new HostsStore(client);
    await store.load();
    let closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => (closed = true)}
      />,
    );
    const session = screen.getByText("Session", { exact: true });
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    await session.click();
    await env.fill("BROKEN");
    // Closed again before Save: the error opens it and focuses the field.
    await session.click();
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent('"BROKEN" is not NAME=value');
    await expect.element(env).toBeVisible();
    await expect.element(env).toHaveAttribute("aria-invalid", "true");
    await expect.element(env).toHaveFocus();
    expect(sectionOf(alert.element())).toBe("Session");

    // Closed with the same error showing: the next Save opens it again.
    await session.click();
    // Hidden fields leave the accessibility tree, so the role locator finds none.
    await expect.poll(() => env.query()).toBeNull();
    await screen.getByRole("button", { name: "Save" }).click();
    await expect.element(env).toBeVisible();
    await expect.element(env).toHaveFocus();
    expect(closed).toBe(false);
  });

  it("shows a name listed twice at Environment variables and saves nothing", async () => {
    const client = fakeHosts();
    await client.saveHost({
      label: "dev",
      address: "dev.lan",
      settings: { env: [{ name: "LANG", value: "C.UTF-8" }] },
    });
    const store = new HostsStore(client);
    await store.load();
    let closed = false;
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "host", host: store.getSnapshot().view.hosts[0]! }}
        onClose={() => (closed = true)}
      />,
    );
    await screen.getByText("Session", { exact: true }).click();
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    await env.fill("TERM=xterm\nTERM=vt100");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent('"TERM" is listed twice');
    expect(sectionOf(alert.element())).toBe("Session");
    await expect.element(env).toHaveAttribute("aria-invalid", "true");
    await expect.element(env).toHaveFocus();
    expect(closed).toBe(false);
    expect(store.getSnapshot().view.hosts[0]!.settings.env).toEqual([
      { name: "LANG", value: "C.UTF-8" },
    ]);
  });

  it("opens a group's Session section again on each failed save", async () => {
    const store = new HostsStore(fakeHosts());
    await store.load();
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "group", group: undefined }}
        onClose={() => {}}
      />,
    );
    await screen.getByLabelText("Name").fill("Ops");
    const session = screen.getByText("Session", { exact: true });
    const env = screen.getByRole("textbox", { name: /^Environment variables/u });
    await session.click();
    await env.fill("BROKEN");
    // Collapse, then Save with the same bad line: the section opens every time.
    const collapseAndSave = async () => {
      await session.click();
      // Hidden fields leave the accessibility tree, so the role locator finds none.
      await expect.poll(() => env.query()).toBeNull();
      await screen.getByRole("button", { name: "Save" }).click();
      await expect.element(env).toBeVisible();
      await expect.element(env).toHaveFocus();
      await expect
        .element(screen.getByRole("alert"))
        .toHaveTextContent('"BROKEN" is not NAME=value');
    };
    await collapseAndSave();
    await collapseAndSave();
    expect(store.getSnapshot().view.groups).toHaveLength(0);
  });

  it("shows a group's bad port at its field", async () => {
    const store = new HostsStore(fakeHosts());
    await store.load();
    const screen = await render(
      <EditorDialog
        store={store}
        editing={{ kind: "group", group: undefined }}
        onClose={() => {}}
      />,
    );
    await screen.getByLabelText("Name").fill("Ops");
    const field = screen.getByRole("textbox", { name: /^Port/u });
    await field.fill("22a");
    await screen.getByRole("button", { name: "Save" }).click();
    const alert = screen.getByRole("alert");
    await expect.element(alert).toHaveTextContent("Port must be 1 to 65535");
    await expect.element(field).toHaveAttribute("aria-invalid", "true");
    expect(alert.element().closest("label")?.contains(field.element())).toBe(true);
    expect(store.getSnapshot().view.groups).toHaveLength(0);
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
