// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { describe, expect, it } from "vitest";

import { type FakeRule, MAX_PATH, addressPath, fakePreview, reportUrl } from "./fake-preview.ts";
import type { PreviewEventSpec } from "./preview.ts";

const bounds = { x: 10, y: 20, width: 800, height: 600 };

const web: FakeRule = {
  project: "p1",
  running: true,
  local: true,
  prod: false,
  destination: "dev-box:3000",
};

function setup(table: Record<string, FakeRule>) {
  const events: PreviewEventSpec[] = [];
  const client = fakePreview((rule) => table[rule]);
  const open = (
    project: string,
    rule = "web",
    extra: Partial<Parameters<typeof client.open>[0]> = {},
  ) =>
    client.open({ project, rule, bounds, confirmProd: false, allowWrites: false, ...extra }, (e) =>
      events.push(e),
    );
  return { client, events, open };
}

describe("the fake preview", () => {
  it("opens a running local rule on a loopback origin of its own", async () => {
    const { client, open } = setup({ web });
    const opened = await open("p1");
    expect(opened).toEqual({ id: "1", origin: "http://127.0.0.1:41001" });
    expect(client.views()).toHaveLength(1);
  });

  it("a rule that is not Active has no preview and says why", async () => {
    const { open } = setup({ web: { ...web, running: false } });
    await expect(open("p1")).rejects.toMatchObject({
      code: "not_allowed",
      message: "Tunnel not running",
    });
    await expect(open("p1", "nope")).rejects.toMatchObject({ message: "Tunnel not running" });
  });

  it("only a local rule of the project has a preview", async () => {
    const { open } = setup({
      web,
      remote: { ...web, local: false },
      other: { ...web, project: "p2" },
    });
    await expect(open("p1", "remote")).rejects.toMatchObject({ code: "unsupported" });
    await expect(open("p1", "other")).rejects.toMatchObject({ code: "not_allowed" });
  });

  it("keeps one view per project and eight in all", async () => {
    // Each rule belongs to the project of its own name.
    const world = fakePreview((rule) => ({ ...web, project: rule }));
    const open = (project: string) =>
      world.open(
        { project, rule: project, bounds, confirmProd: false, allowWrites: false },
        () => {},
      );
    await open("p1");
    await expect(open("p1")).rejects.toMatchObject({ code: "limit_reached" });
    // oxlint-disable-next-line no-await-in-loop -- ids follow the order of opening
    for (let n = 2; n <= 8; n += 1) await open(`p${n}`);
    await expect(open("p9")).rejects.toMatchObject({
      code: "limit_reached",
      message: expect.stringContaining("8"),
    });
    expect(await world.close("3")).toBe(true);
    // A freed slot is reused, an id is not.
    expect((await open("p9")).id).toBe("9");
    expect(await world.close("9")).toBe(true);
    expect(await world.close("9")).toBe(false);
  });

  it("a prod host asks first and then passes reads only until writes are allowed", async () => {
    const { client, open } = setup({ web: { ...web, prod: true } });
    await expect(open("p1")).rejects.toMatchObject({ code: "needs_confirmation" });
    await open("p1", "web", { confirmProd: true });
    expect(client.views()[0]?.readOnly).toBe(true);
    await client.close("1");
    await open("p1", "web", { confirmProd: true, allowWrites: true });
    expect(client.views()[0]?.readOnly).toBe(false);
  });

  it("loads paths and the two allowed origins, and blocks and reports the rest", async () => {
    const { client, events, open } = setup({ web });
    const { id, origin } = await open("p1");
    await client.navigate(id, "/docs?x=1");
    expect(client.views()[0]?.path).toBe("/docs?x=1");
    await client.navigate(id, `${origin}/a#b`);
    expect(client.views()[0]?.path).toBe("/a#b");
    await client.navigate(id, "http://dev-box:3000/c");
    expect(client.views()[0]?.path).toBe("/c");

    const outside = [
      "http://internal.example/",
      "https://dev-box:3000/",
      "http://localhost:3000/",
      "http://[::1]:3000/",
      "http://127.0.0.1:41001@evil.test/",
      "file:///etc/passwd",
      "javascript:alert(1)",
      "//evil.test/x",
    ];
    for (const url of outside) {
      // oxlint-disable-next-line no-await-in-loop -- each refusal is reported in order
      await expect(client.navigate(id, url)).rejects.toMatchObject({
        code: "invalid_argument",
        message: "outside this preview",
      });
    }
    expect(client.views()[0]?.path).toBe("/c");
    expect(events).toHaveLength(outside.length);
    expect(events[0]).toEqual({
      kind: "blocked",
      url: "http://internal.example/",
      suppressed: 0,
    });
  });

  it("reports each failure class to its tab", async () => {
    const { client, events, open } = setup({ web });
    const { id } = await open("p1");
    for (const failure of [
      "tunnelNotRunning",
      "dnsError",
      "tlsError",
      "serviceNotResponding",
      "remoteUnknown",
    ] as const) {
      client.fail(id, failure);
    }
    expect(events.map((e) => (e.kind === "failed" ? e.class : e.kind))).toEqual([
      "tunnelNotRunning",
      "dnsError",
      "tlsError",
      "serviceNotResponding",
      "remoteUnknown",
    ]);
    expect(events[0]).toMatchObject({ message: "Tunnel not running" });
    expect(events[4]).toMatchObject({
      message: expect.stringContaining("cause is not known over SSH"),
    });
  });

  it("closing frees the view and reports nothing more", async () => {
    const { client, events, open } = setup({ web });
    const { id } = await open("p1");
    expect(await client.close(id)).toBe(true);
    expect(client.views()).toHaveLength(0);
    await expect(client.reload(id)).rejects.toMatchObject({ code: "not_found" });
    expect(events).toHaveLength(0);
  });

  it("reload and place reach the view", async () => {
    const { client, open } = setup({ web });
    const { id } = await open("p1");
    await client.reload(id);
    await client.place(id, { x: 0, y: 0, width: 10, height: 10 });
    expect(client.views()[0]).toMatchObject({ reloads: 1, bounds: { width: 10 } });
  });
});

describe("a stale id", () => {
  it("is refused and never touches the preview that replaced it", async () => {
    const { client, open } = setup({ web });
    const old = await open("p1");
    expect(await client.close(old.id)).toBe(true);
    const fresh = await open("p1");
    expect(fresh.id).not.toBe(old.id);
    await expect(client.navigate(old.id, "/x")).rejects.toMatchObject({ code: "not_found" });
    await expect(client.reload(old.id)).rejects.toMatchObject({ code: "not_found" });
    await expect(client.place(old.id, bounds)).rejects.toMatchObject({ code: "not_found" });
    expect(await client.close(old.id)).toBe(false);
    expect(client.views()).toHaveLength(1);
    expect(client.views()[0]).toMatchObject({ id: fresh.id, path: "/", reloads: 0 });
  });
});

describe("an unavailable platform", () => {
  it("says why and refuses to open", async () => {
    const client = fakePreview(() => web, "engine checks not run");
    expect(await client.availability()).toEqual({
      available: false,
      reason: "engine checks not run",
    });
    await expect(
      client.open(
        { project: "p1", rule: "web", bounds, confirmProd: false, allowWrites: false },
        () => {},
      ),
    ).rejects.toMatchObject({ code: "unsupported_platform" });
    expect(await fakePreview(() => web).availability()).toEqual({ available: true, reason: null });
  });
});

describe("addressPath", () => {
  const origin = "http://127.0.0.1:41001";
  it("refuses a path that is too long or holds a space or backslash", () => {
    expect(addressPath(origin, "d:1", `/${"a".repeat(MAX_PATH)}`)).toBeNull();
    expect(addressPath(origin, "d:1", "/a b")).toBeNull();
    expect(addressPath(origin, "d:1", "/a\\b")).toBeNull();
    expect(addressPath(origin, "d:80", "http://d")).toBe("/");
  });
});

describe("reportUrl", () => {
  it("is clean and at most 200 bytes", () => {
    const rlo = String.fromCharCode(0x202e);
    const nul = String.fromCharCode(0);
    const shown = reportUrl(`http://x/${rlo}${"é".repeat(300)}${nul}`);
    expect(new TextEncoder().encode(shown).length).toBeLessThanOrEqual(200);
    expect(shown.includes(rlo)).toBe(false);
    expect(shown.includes(nul)).toBe(false);
  });

  it("keeps scheme, host, port and path only", () => {
    expect(reportUrl("http://localhost:3000/a/b?token=s3cret#frag")).toBe(
      "http://localhost:3000/a/b",
    );
    expect(reportUrl("http://user:pw@host:80/p")).toBe("http://host:80/p");
    expect(reportUrl("https://a@b@host/p?q")).toBe("https://host/p");
    expect(reportUrl("http://host/p@q")).toBe("http://host/p@q");
    expect(reportUrl("about:blank")).toBe("about:blank");
    // A query that starts after the cut is never looked at.
    expect(reportUrl(`http://x/${"p".repeat(300)}?secret=1`)).toBe(`http://x/${"p".repeat(191)}`);
  });

  it("drops a userinfo of any length, around the display limit and past the scan cap", () => {
    for (const len of [1, 150, 198, 199, 200, 201, 202, 250, 1000, 8000, 8189, 8190, 9000]) {
      const secret = "Q9".repeat(len).slice(0, len);
      const shown = reportUrl(`http://${secret}@host.test:8080/p/a-t-h?x=1#f`);
      expect(new TextEncoder().encode(shown).length).toBeLessThanOrEqual(200);
      expect(shown).not.toContain("Q9Q9");
      expect(shown).toBe(
        len + "http://@host.test:8080/p/a-t-h".length < 8192
          ? "http://host.test:8080/p/a-t-h"
          : "[omitted]",
      );
    }
  });

  it("treats an @ as userinfo only inside the authority", () => {
    const table: [string, string][] = [
      ["http://host/a@b@c", "http://host/a@b@c"],
      ["http://host?u=a@b", "http://host"],
      ["http://host#a@b", "http://host"],
      ["http://a@b@c@host/p", "http://host/p"],
      ["http://a%40b/p", "http://a%40b/p"],
      ["http://a%40b@host/p", "http://host/p"],
      ["http://good\\@evil/p", "http://good\\@evil/p"],
      ["http://u@good\\p@q", "http://good\\p@q"],
      ["http://[::1]:3000/x", "http://[::1]:3000/x"],
      ["http://u:p@[2001:db8::1]:80/x?q", "http://[2001:db8::1]:80/x"],
      ["http://@host/p", "http://host/p"],
      ["data:text/html,<a>x@y</a>", "data:text/html,<a>x@y</a>"],
      ["javascript:alert(1)//@x", "javascript:alert(1)//@x"],
      ["/just/a/path?q=1", "/just/a/path"],
      ["host:3000/x", "host:3000/x"],
      ["user:pw@host/x", "host/x"],
      ["//u:pw@host/x", "//host/x"],
      ["mailto:a@b.test", "b.test"],
    ];
    for (const [url, shown] of table) expect(reportUrl(url)).toBe(shown);
  });

  it("omits an authority whose end is not found, and cuts a multibyte char whole", () => {
    const blob = "a".repeat(1 << 20);
    expect(reportUrl(`http://${blob}`)).toBe("[omitted]");
    expect(reportUrl(`data:${blob}`)).toBe("[omitted]");
    expect(reportUrl(blob)).toBe("[omitted]");
    for (const ch of ["é", "€", "😀"]) {
      for (let pad = 0; pad < 4; pad++) {
        const shown = reportUrl(`http://h/${"p".repeat(190 + pad)}${ch.repeat(40)}`);
        expect(new TextEncoder().encode(shown).length).toBeLessThanOrEqual(200);
        expect(shown).not.toContain("\uFFFD");
      }
    }
  });

  it("never lets a 4 character piece of a generated userinfo through", () => {
    let seed = 0x9e3779b9;
    const below = (n: number) => {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      return (seed >>> 0) % n;
    };
    const alphabet = "QXZ0189WKJV";
    const lens = [1, 4, 5, 50, 195, 199, 200, 201, 260, 3000, 8200];
    const befores = ["http://", "https://", "//", "", "x-app+v1://", "ws://"];
    for (let i = 0; i < 600; i++) {
      const len = lens[below(lens.length)] ?? 1;
      let secret = "";
      for (let k = 0; k < len; k++) secret += alphabet[below(alphabet.length)];
      const before = befores[below(befores.length)] ?? "";
      const host = "h".repeat([1, 20, 190, 400][below(4)] ?? 1);
      const path = `/${"p".repeat([0, 10, 190, 400][below(4)] ?? 0)}`;
      const tail = ["", "?q=1", "#f", "?q=1#f"][below(4)] ?? "";
      const half = Math.floor(len / 2);
      for (const url of [
        `${before}${secret}@${host}:80${path}${tail}`,
        `${before}${secret.slice(0, half)}:${secret.slice(half)}@${host}/x`,
      ]) {
        const shown = reportUrl(url);
        let leaked = "";
        for (let at = 0; at + 4 <= secret.length && !leaked; at++) {
          if (shown.includes(secret.slice(at, at + 4))) leaked = secret.slice(at, at + 4);
        }
        expect(leaked).toBe("");
      }
    }
  });
  it("normalizes as the engine does and redacts or omits", () => {
    const table: [string, string][] = [
      ["  https://u:p@h/", "https://h/"],
      ["\u0009https://u:p@h/", "https://h/"],
      ["\u000ahttps://u:p@h/", "https://h/"],
      ["\u0000https://u:p@h/", "https://h/"],
      ["\u0001\u001f https://u:p@h/", "https://h/"],
      ["\u000d\u000a\u0009 https://u:p@h/", "https://h/"],
      ["https://u:p@h/  \u000a", "https://h/"],
      ["https://u:p@h/\u0009", "https://h/"],
      ["ht\u0009tps://u:p@h/", "https://h/"],
      ["https://us\u000aer:pw@h/", "https://h/"],
      ["https://u:p\u000d@h/", "https://h/"],
      ["https://u:p@h\u0009/x?t=1#f", "https://h/x"],
      [" http://h:80/p?q", "http://h:80/p"],
      ["ht\u0000tps://u:p@h/", "[omitted]"],
      ["ht tps://u:p@h/", "[omitted]"],
      ["(https://u:p@h/", "[omitted]"],
      ["1http://u:p@h/", "[omitted]"],
      ["foo@bar", "[omitted]"],
      ["/a@b", "[omitted]"],
      ["user:pw@host/x", "host/x"],
      [" user:pw@host/x", "host/x"],
      ["https:u:p@h/x", "h/x"],
      ["https:/u:p@h/x", "https:/h/x"],
      ["https:\\\\u:p@h/x", "https:\\\\h/x"],
      ["https:////u:p@h/x", "https:////h/x"],
      ["https:/ /u:p@h", "[omitted]"],
      ["\\\\u:p@h/x", "\\\\h/x"],
      ["/\\u:p@h/x", "/\\h/x"],
      ["//u:p@h/x", "//h/x"],
      ["just/a/path?q=1", "just/a/path"],
      ["host.test:80/x", "host.test:80/x"],
      ["   ", ""],
      ["", ""],
    ];
    for (const [url, shown] of table) expect(reportUrl(url)).toBe(shown);
  });

  it("reads a scheme of any length and omits everything past the budget", () => {
    for (const len of [1, 32, 33, 64, 200, 4000]) {
      const scheme = "a".repeat(len);
      for (const lead of ["", " ", "\t\n"]) {
        const expected = new TextDecoder().decode(
          new TextEncoder().encode(`${scheme}://h/x`).slice(0, 200),
        );
        expect(reportUrl(`${lead}${scheme}://u:p@h/x?t=1`)).toBe(expected);
      }
    }
    const host = "h".repeat(9000);
    for (const lead of ["", " ", "\t\n\r"]) {
      for (const url of [
        `${lead}https://u:p@${host}/x`,
        `${lead}https:u:p@${host}/x`,
        `${lead}//u:p@${host}/x`,
        `${lead}${host}`,
        `${lead}${"\t".repeat(4000)}https://u:p@${host}`,
      ]) {
        expect(reportUrl(url)).toBe("[omitted]");
      }
    }
    expect(reportUrl(" ".repeat(1 << 20))).toBe("[omitted]");
  });

  it("never lets a piece of a userinfo through, whatever surrounds it", () => {
    let seed = 0x2545f491;
    const below = (n: number) => {
      seed ^= seed << 13;
      seed ^= seed >>> 17;
      seed ^= seed << 5;
      return (seed >>> 0) % n;
    };
    const secrets = "QXZ0189WKJV";
    const leads = [
      "",
      " ",
      "\t",
      "\n",
      "\r\n",
      "\u0000",
      "\u0001\u001f ",
      "  \t\n ",
      "\u000b\u000c",
    ];
    const sprinkle = (text: string) => {
      let out = "";
      for (const ch of text) {
        if (below(7) === 0) out += ["\t", "\n", "\r"][below(3)] ?? "";
        out += ch;
      }
      return out;
    };
    for (let i = 0; i < 800; i++) {
      const len = [1, 4, 5, 50, 195, 199, 200, 201, 300][below(9)] ?? 1;
      let secret = "";
      for (let k = 0; k < len; k++) secret += secrets[below(secrets.length)];
      const schemeLen = [1, 5, 32, 33, 64, 200][below(6)] ?? 1;
      const letters = "abcdefghijklmnop";
      let scheme = "";
      for (let k = 0; k < schemeLen; k++) scheme += letters[(k + below(16)) % 16];
      const s = sprinkle(secret);
      const sc = sprinkle(scheme);
      const lead = leads[below(leads.length)] ?? "";
      const trail = ["", " ", "\n", "\t \r"][below(4)] ?? "";
      const host = "h".repeat([1, 20, 190][below(3)] ?? 1);
      const forms = [
        `${sc}://${s}@${host}/x?q=1#f`,
        `${sc}:${s}@${host}/x`,
        `${sc}:/\\${s}@${host}`,
        `//${s}@${host}/x`,
        `\\\\${s}@${host}/x`,
        `${sc}:////${s}:${s}@${host}/x`,
        `${s}@${host}/x`,
        `${sc}://${s}:${s}@${host}`,
      ];
      const shown = reportUrl(`${lead}${forms[below(forms.length)] ?? ""}${trail}`);
      expect(new TextEncoder().encode(shown).length).toBeLessThanOrEqual(200);
      let leaked = "";
      for (let at = 0; at + 4 <= secret.length && !leaked; at++) {
        if (shown.includes(secret.slice(at, at + 4))) leaked = secret.slice(at, at + 4);
      }
      expect(leaked).toBe("");
    }
  });
});
