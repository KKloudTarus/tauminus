// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import "@/app/styles.css";

import { afterEach, describe, expect, it } from "vitest";
import { page, userEvent } from "vitest/browser";
import { render } from "vitest-browser-react";

import { AppShell } from "@/app/shell.ts";
import { FAKE_FINGERPRINT, FAKE_PASSWORD, fakeSessionsOver } from "@/ipc/fake.ts";
import { FAKE_NEW_FINGERPRINT } from "@/ipc/fake-host-test.ts";
import { fakeHosts } from "@/ipc/fake-hosts.ts";
import { fakeLayout } from "@/ipc/fake-layout.ts";
import { fakeProjects } from "@/ipc/fake-projects.ts";
import { fakeSettings } from "@/ipc/fake-settings.ts";
import { fakeVault } from "@/ipc/fake-vault.ts";
import type {
  AnswerSpec,
  HostInput,
  HostView,
  HostsClient,
  IdentityView,
  PromptKind,
  SettingsClient,
} from "@/ipc/index.ts";

import { AddHostDialog } from "./AddHostDialog.tsx";

const shells: AppShell[] = [];
afterEach(() => {
  for (const made of shells.splice(0)) made.dispose();
});

const WORK: IdentityView = {
  id: "work",
  name: "Work key",
  user: null,
  hasPassword: false,
  hasKey: true,
  publicKey: "ssh-ed25519 AAAA",
  sync: false,
  references: {},
};

interface Setup {
  app: AppShell;
  settings: SettingsClient;
  /** Each host_test call's host, in order. */
  tried: HostInput[];
  toasts: string[];
  closed: string[];
}

async function setup(
  options: {
    saved?: HostInput;
    wrap?: (client: HostsClient) => HostsClient;
  } = {},
): Promise<Setup> {
  const hosts = fakeHosts();
  if (options.saved) await hosts.saveHost(options.saved);
  const tried: HostInput[] = [];
  const counted: HostsClient = {
    ...hosts,
    test: (host, limits, replace, ask) => {
      tried.push(host);
      return hosts.test(host, limits, replace, ask);
    },
  };
  const settings = fakeSettings();
  const projects = fakeProjects({ home: "/home/me", folders: [{ host: null, path: "/home/me" }] });
  const app = new AppShell({
    sessions: fakeSessionsOver(projects),
    projects,
    hosts: options.wrap ? options.wrap(counted) : counted,
    layout: fakeLayout(),
    vault: fakeVault(),
    settings,
    userAgent: "test",
    storage: localStorage,
    root: document.documentElement,
    clipboard: undefined,
  });
  shells.push(app);
  await app.hosts.load();
  const toasts: string[] = [];
  app.onToast((message) => toasts.push(message));
  return { app, settings, tried, toasts, closed: [] };
}

function open(
  made: Setup,
  options: { identities?: readonly IdentityView[]; host?: HostView } = {},
) {
  return render(
    <AddHostDialog
      shell={made.app}
      identities={options.identities ?? []}
      {...(options.host && { host: options.host })}
      onClose={() => made.closed.push("closed")}
    />,
  );
}

const field = (name: string) => page.getByRole("textbox", { name, exact: true });
const button = (name: string) => page.getByRole("button", { name, exact: true });
const connectButton = () => button("Connect & check environment");
const savedHosts = (made: Setup) => made.app.hosts.getSnapshot().view.hosts;

/** Fills the form through Quick connect. */
async function quick(text: string) {
  await field("Quick connect").fill(text);
}

describe("Add host, Connection", () => {
  it("fills host, port, user and name from Quick connect, each still editable", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@[2001:db8::7]:2222");
    await expect.element(field("Host name or IP")).toHaveValue("2001:db8::7");
    await expect.element(field("Port")).toHaveValue("2222");
    await expect.element(field("User name")).toHaveValue("vinh");
    await expect.element(field("Name")).toHaveValue("2001:db8::7");
    await field("Name").fill("lab");
    await quick("vinh@[2001:db8::8]:2222");
    await expect.element(field("Host name or IP")).toHaveValue("2001:db8::8");
    await expect.element(field("Name")).toHaveValue("lab");
  });

  it("shows a field's error after it is left or the form is sent, not while typing", async () => {
    const made = await setup();
    await open(made);
    await expect.element(field("Host name or IP")).not.toHaveAttribute("aria-invalid");
    await field("Port").fill("70000");
    await expect.element(page.getByText("Port must be 1 to 65535")).not.toBeInTheDocument();
    await field("User name").click();
    await expect.element(page.getByText("Port must be 1 to 65535")).toBeVisible();
    await expect.element(field("Host name or IP")).not.toHaveAttribute("aria-invalid");
    await connectButton().click();
    await expect.element(page.getByText("Enter a host name or IP address")).toBeVisible();
    await expect.element(field("Host name or IP")).toHaveAttribute("aria-invalid", "true");
    await expect.element(page.getByText("Enter the user name to log in as")).toBeVisible();
    expect(made.tried).toEqual([]);
  });

  it("stays on Connection with every entry kept when the host does not answer", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@offline.test");
    await connectButton().click();
    await expect.element(page.getByText("Host unreachable")).toBeVisible();
    await expect.element(page.getByText(/did not answer within 15 s/)).toBeVisible();
    await expect.element(page.getByText(/Your entries are kept/)).toBeVisible();
    await expect.element(field("Host name or IP")).toHaveValue("offline.test");
    await expect.element(field("User name")).toHaveValue("vinh");
    const steps = page.getByRole("list", { name: "Add host steps" });
    await expect
      .element(steps.getByRole("listitem").filter({ hasText: "Connection" }))
      .toHaveAttribute("aria-current", "step");
    await expect.element(button("Connect again")).toBeVisible();
    expect(savedHosts(made)).toEqual([]);
  });

  it("sends the connect timeout Advanced sets with the try", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@offline.test");
    await button("Advanced").click();
    await field("Connect timeout (s)").fill("40");
    await connectButton().click();
    await expect.element(page.getByText(/did not answer within 40 s/)).toBeVisible();
  });

  it("offers another identity or the agent after a refused key, and never switches by itself", async () => {
    const made = await setup();
    await open(made, { identities: [WORK] });
    await quick("vinh@auth.test");
    // Sign in with a key file, which auth.test refuses.
    await page.getByRole("button", { name: "Identity" }).click();
    await page.getByRole("option", { name: "Key file on this computer" }).click();
    await connectButton().click();
    await button("Trust and continue").click();
    await expect.element(page.getByText("Authentication failed")).toBeVisible();
    await expect.element(page.getByText("Try another identity:")).toBeVisible();
    await expect.element(field("Key file")).toHaveValue("~/.ssh/id_ed25519");
    expect(made.tried).toHaveLength(1);
    await button("SSH agent").click();
    // Picking one changes the form and waits for the user to connect again.
    await expect.element(page.getByText(/Uses keys loaded in the SSH agent/)).toBeVisible();
    await expect.element(page.getByText("Authentication failed")).not.toBeInTheDocument();
    expect(made.tried).toHaveLength(1);
    await connectButton().click();
    await button("Trust and continue").click();
    await expect.poll(() => savedHosts(made).map((h) => h.label)).toEqual(["auth"]);
    expect(savedHosts(made)[0]?.settings.methods).toEqual(["agent"]);
  });

  it("saves without connecting, with the limits Advanced set as the host's own", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@build.internal");
    await button("Advanced").click();
    await field("Keepalive (s)").fill("0");
    await field("Connect timeout (s)").fill("45");
    await button("Save host").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toEqual([]);
    const [host] = savedHosts(made);
    expect(host).toMatchObject({ label: "build", address: "build.internal" });
    expect(host?.settings).toMatchObject({ user: "vinh", port: 22 });
    const overrides = await made.settings.overrides();
    expect(overrides).toEqual([
      {
        host: host?.id,
        values: expect.arrayContaining([
          { id: "connections.timeout", value: 45 },
          { id: "connections.keepalive", value: 0 },
        ]),
      },
    ]);
    expect(made.toasts).toEqual(["Saved build. Connect to run preflight."]);
  });

  it("shows an imported ProxyCommand read-only, with no way to add one", async () => {
    const made = await setup({
      saved: {
        label: "edge",
        address: "edge.internal",
        tags: [],
        settings: { route: { kind: "proxyCommand", command: "cloudflared access ssh %h" } },
      },
    });
    const [host] = savedHosts(made);
    if (!host) throw new Error("no host");
    await open(made, { host });
    await expect.element(field("Proxy command")).toHaveValue("cloudflared access ssh %h");
    await expect.element(field("Proxy command")).toHaveAttribute("readonly");
    await expect.element(field("Jump host / proxy")).not.toBeInTheDocument();
  });
});

describe("Add host, Verify identity", () => {
  it("shows a first key to compare, then signs in and saves the host", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@prompt.test");
    await connectButton().click();
    const steps = page.getByRole("list", { name: "Add host steps" });
    await expect
      .element(steps.getByRole("listitem").filter({ hasText: "Verify identity" }))
      .toHaveAttribute("aria-current", "step");
    await expect.element(page.getByText(/First connection to/)).toBeVisible();
    await expect
      .element(page.getByTestId("host-key-fingerprint"))
      .toHaveTextContent(FAKE_FINGERPRINT);
    await expect.element(button("Trust and continue")).toHaveFocus();
    await button("Trust and continue").click();
    // The password the host asks for comes in the prompt, never in the host.
    await userEvent.keyboard(`${FAKE_PASSWORD}{Enter}`);
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(savedHosts(made).map((h) => h.label)).toEqual(["prompt"]);
    expect(JSON.stringify(savedHosts(made))).not.toContain(FAKE_PASSWORD);
    expect(made.toasts).toEqual(["Saved prompt. Connect to run preflight."]);
  });

  it("goes back to Connection, with nothing saved, when the user does not trust the key", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@prompt.test");
    await connectButton().click();
    await button("Back").click();
    await expect.element(field("Host name or IP")).toHaveValue("prompt.test");
    await expect.element(page.getByRole("alert")).not.toBeInTheDocument();
    expect(savedHosts(made)).toEqual([]);
    expect(made.closed).toEqual([]);
  });

  it("shows the saved and presented keys of a changed key, with Cancel first", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await expect.element(page.getByText("Host key changed for changed.test")).toBeVisible();
    await expect
      .element(page.getByTestId("saved-host-key"))
      .toHaveTextContent(`ssh-ed25519 ${FAKE_FINGERPRINT}`);
    await expect
      .element(page.getByTestId("presented-host-key"))
      .toHaveTextContent(`ssh-ed25519 ${FAKE_NEW_FINGERPRINT}`);
    await expect.element(button("Cancel")).toHaveFocus();
    // Enter on the focused Cancel closes; nothing is replaced or saved.
    await userEvent.keyboard("{Enter}");
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toHaveLength(1);
    expect(savedHosts(made)).toEqual([]);
  });

  it("replaces the changed key only on the danger button, for that key, then saves", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@changed.test");
    await connectButton().click();
    await button("Replace saved key and continue").click();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(made.tried).toHaveLength(2);
    expect(savedHosts(made).map((h) => h.label)).toEqual(["changed"]);
  });

  it("never replaces a key saved outside Tauminus, and says how to remove it", async () => {
    const made = await setup();
    await open(made);
    await quick("vinh@changed-ssh.test");
    await connectButton().click();
    const replace = button("Replace saved key and continue");
    await expect.element(replace).toHaveAttribute("aria-disabled", "true");
    await expect.element(replace).toHaveAccessibleDescription(/never edits/);
    await expect.element(page.getByText(/ssh-keygen -R/)).toBeVisible();
    await replace.click({ force: true });
    expect(made.tried).toHaveLength(1);
    await button("Back").click();
    await expect.element(field("Host name or IP")).toHaveValue("changed-ssh.test");
  });

  const SECRET: AnswerSpec = { kind: "secret", value: "typed" };
  const QUESTIONS: { prompt: PromptKind; title: string; label: string; answer: AnswerSpec }[] = [
    {
      prompt: { kind: "password", endpoint: "vinh@slow.test" },
      title: "Password for vinh@slow.test",
      label: "Password",
      answer: SECRET,
    },
    {
      prompt: { kind: "passphrase", keyPath: "~/.ssh/id_ed25519" },
      title: "Passphrase for key",
      label: "Passphrase",
      answer: SECRET,
    },
    {
      prompt: { kind: "securityKeyPin", keyPath: "~/.ssh/id_ed25519_sk" },
      title: "PIN for the security key",
      label: "PIN",
      answer: SECRET,
    },
    {
      prompt: {
        kind: "keyboardInteractive",
        endpoint: "vinh@slow.test",
        name: "Two-factor",
        instructions: "",
        fields: [{ text: "Code:", echo: true }],
      },
      title: "Two-factor",
      label: "Code:",
      answer: { kind: "responses", values: ["typed"] },
    },
  ];

  it.each(QUESTIONS)(
    "asks a $prompt.kind question in the prompt dialog and gives the try its answer",
    async ({ prompt, title, label, answer }) => {
      const answers: AnswerSpec[] = [];
      const made = await setup({
        wrap: (client) => ({
          ...client,
          test: async (_host, _limits, _replace, ask) => {
            answers.push(await ask(prompt));
            return { kind: "connected" };
          },
        }),
      });
      await open(made);
      await quick("vinh@slow.test");
      await connectButton().click();
      const asked = page.getByRole("dialog", { name: title });
      await asked.getByLabelText(label, { exact: true }).fill("typed");
      await userEvent.keyboard("{Enter}");
      await expect.poll(() => made.closed).toEqual(["closed"]);
      expect(answers).toEqual([answer]);
      expect(savedHosts(made).map((h) => h.label)).toEqual(["slow"]);
    },
  );

  it("shows a security key touch until the key answers, then goes on", async () => {
    const touched = new AbortController();
    const made = await setup({
      wrap: (client) => ({
        ...client,
        test: async (_host, _limits, _replace, ask) => {
          await ask({ kind: "securityKeyTouch", keyPath: "~/.ssh/id_ed25519_sk" }, touched.signal);
          return { kind: "connected" };
        },
      }),
    });
    await open(made);
    await quick("vinh@slow.test");
    await connectButton().click();
    await expect.element(page.getByText("Touch your security key")).toBeVisible();
    touched.abort();
    await expect.poll(() => made.closed).toEqual(["closed"]);
    expect(savedHosts(made).map((h) => h.label)).toEqual(["slow"]);
  });

  it("answers an open question with cancel when the dialog closes", async () => {
    const answers: AnswerSpec[] = [];
    const made = await setup({
      wrap: (client) => ({
        ...client,
        test: async (_host, _limits, _replace, ask) => {
          answers.push(await ask({ kind: "password", endpoint: "vinh@slow.test" }));
          return { kind: "connected" };
        },
      }),
    });
    const screen = await open(made);
    await quick("vinh@slow.test");
    await connectButton().click();
    await expect.element(page.getByText("Password for vinh@slow.test")).toBeVisible();
    await screen.unmount();
    await expect.poll(() => answers).toEqual([{ kind: "cancel" }]);
    expect(savedHosts(made)).toEqual([]);
  });
});
