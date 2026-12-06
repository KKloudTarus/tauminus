// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import type { ForwardSpec } from "@/ipc/index.ts";

import { newRow, ruleRow } from "@/features/forwards/rules.ts";

import {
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
} from "./host-edit.ts";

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
