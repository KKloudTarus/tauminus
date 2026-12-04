// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// Add host (spec 4.4): the form behind Create connection, Quick connect that
// fills it, the check of each field, what a save sends, and how a failed try
// reads. Pure, so the dialog only renders it and the rules are tested
// without a view.

import {
  type HostInput,
  type HostView,
  type IdentityView,
  SessionCommandError,
  type SettingsSpec,
} from "@/ipc/index.ts";
import { formatEndpoint, parseDestination, parseJumps } from "@/features/ssh/destination.ts";

/** The steps of Add host, in order (4.4-R5). */
export const STEPS = ["connection", "verify", "preflight", "environment", "ready"] as const;
export type Step = (typeof STEPS)[number];

export const STEP_LABEL: Record<Step, string> = {
  connection: "Connection",
  verify: "Verify identity",
  preflight: "Preflight",
  environment: "Choose environment",
  ready: "Ready",
};

/**
 * How the host signs the user in. A key and a security key name one
 * identity, so nothing else is tried in its place (spec 18.1-R8).
 */
export type AuthMethod = "key" | "agent" | "password" | "fido2";

/** `value` as a method, when it names one. */
export const authMethod = (value: string): AuthMethod | undefined =>
  AUTH_METHODS.find(([method]) => method === value)?.[0];

export const AUTH_METHODS: readonly (readonly [AuthMethod, string])[] = [
  ["key", "Private key"],
  ["agent", "SSH agent"],
  ["password", "Password"],
  ["fido2", "Security key (FIDO2)"],
];

/** The identity choice that means a key file on this computer. */
export const KEY_FILE = ":file";

/** What the person typed, as typed: every value stays editable (4.4-R1). */
export interface HostForm {
  quick: string;
  name: string;
  host: string;
  port: string;
  user: string;
  auth: AuthMethod;
  /** A vault identity's id, {@link KEY_FILE}, or "" for none chosen. */
  identity: string;
  keyFile: string;
  /** Jump hosts as `ssh -J` takes them, or `socks5://` or `http://` proxy. */
  jump: string;
  /** Seconds; empty keeps the Connections setting. */
  keepalive: string;
  timeout: string;
}

/** A field that can be wrong, so its message shows at it (4.4-R4). */
export type FormField =
  | "name"
  | "host"
  | "port"
  | "user"
  | "identity"
  | "keyFile"
  | "jump"
  | "keepalive"
  | "timeout";
export type FieldErrors = Partial<Record<FormField, string>>;

const SECURITY_KEY = /^sk-/;

/** Whether `identity` signs with a security key (`sk-` public key). */
export const isSecurityKey = (identity: IdentityView): boolean =>
  SECURITY_KEY.test(identity.publicKey ?? "");

/** The identities a method can use: keys, and for FIDO2 only security keys. */
export function identitiesFor(auth: AuthMethod, identities: readonly IdentityView[]) {
  if (auth !== "key" && auth !== "fido2") return [];
  return identities.filter((i) => i.hasKey && isSecurityKey(i) === (auth === "fido2"));
}

const DEFAULT_KEY_FILE: Record<"key" | "fido2", string> = {
  key: "~/.ssh/id_ed25519",
  fido2: "~/.ssh/id_ed25519_sk",
};

/**
 * The form for a new host: a private key, the first vault key when there is
 * one, else the usual key file.
 */
export function emptyForm(identities: readonly IdentityView[] = []): HostForm {
  return withAuth(
    {
      quick: "",
      name: "",
      host: "",
      port: "22",
      user: "",
      auth: "key",
      identity: "",
      keyFile: "",
      jump: "",
      keepalive: "",
      timeout: "",
    },
    "key",
    identities,
  );
}

/** Switches the method, choosing an identity it can use when none fits. */
export function withAuth(
  form: HostForm,
  auth: AuthMethod,
  identities: readonly IdentityView[],
): HostForm {
  if (auth !== "key" && auth !== "fido2") return { ...form, auth };
  const usable = identitiesFor(auth, identities);
  // A key file the person typed stays; the other method's usual file does not.
  const file = form.keyFile.trim();
  const typed = file !== "" && !Object.values(DEFAULT_KEY_FILE).includes(file);
  const keeps =
    (form.identity === KEY_FILE && (typed || file === DEFAULT_KEY_FILE[auth])) ||
    usable.some((i) => i.id === form.identity);
  if (keeps) return { ...form, auth };
  const first = usable[0];
  return first
    ? { ...form, auth, identity: first.id }
    : { ...form, auth, identity: KEY_FILE, keyFile: DEFAULT_KEY_FILE[auth] };
}

/** Picks `identity` from the list; a key file starts as the method's usual one. */
export function withChoice(form: HostForm, identity: string): HostForm {
  const blank = form.keyFile.trim() === "";
  const auth = form.auth === "fido2" ? "fido2" : "key";
  return identity === KEY_FILE && blank
    ? { ...form, identity, keyFile: DEFAULT_KEY_FILE[auth] }
    : { ...form, identity };
}

/** Signs in with vault identity `id` next time, by the method its key needs. */
export function withIdentity(form: HostForm, identity: IdentityView): HostForm {
  return { ...form, auth: isSecurityKey(identity) ? "fido2" : "key", identity: identity.id };
}

/**
 * Fills the form from Quick connect: `user@host[:port]`, a bare address, or
 * an IPv6 address in brackets. A part the text leaves out keeps what the
 * form had. The name follows the host until the person types their own.
 * Text that is not a destination yet only updates Quick connect. O(n).
 */
export function applyQuick(form: HostForm, quick: string): HostForm {
  const next = { ...form, quick };
  // 0 is never a port the text names, so it marks a port left out.
  const parsed = parseDestination(quick, 0);
  if (!parsed.ok) return next;
  const { user, host, port } = parsed.value;
  const followsHost = form.name === "" || form.name === shortName(form.host);
  return {
    ...next,
    host,
    user: user === "" ? form.user : user,
    port: port === 0 ? form.port : String(port),
    name: followsHost ? shortName(host) : form.name,
  };
}

/** `build-01.internal` → `build-01`; an IP address stays whole. */
function shortName(host: string): string {
  if (host === "" || host.includes(":") || /^[\d.]+$/.test(host)) return host;
  return host.split(".")[0] ?? host;
}

const USER = /^[A-Za-z0-9._@-]{1,64}$/;
const PROXY_URL = /^(socks5|http):\/\/(.+)$/i;

/** A proxy URL's parts, or why it is not one. */
function parseProxy(
  text: string,
): { kind: "socks5" | "httpConnect"; host: string; port: number } | string | undefined {
  const match = PROXY_URL.exec(text.trim());
  if (!match) return undefined;
  const parsed = parseDestination(match[2] ?? "", 0);
  if (!parsed.ok || parsed.value.user !== "" || parsed.value.port === 0) {
    return "Write a proxy as socks5://host:port or http://host:port";
  }
  return {
    kind: match[1]?.toLowerCase() === "socks5" ? "socks5" : "httpConnect",
    host: parsed.value.host,
    port: parsed.value.port,
  };
}

function seconds(text: string, min: number, max: number): boolean {
  const value = text.trim();
  return value === "" || (/^\d{1,4}$/.test(value) && Number(value) >= min && Number(value) <= max);
}

/** Each field's message, or none when the field is right. O(n). */
export function validate(form: HostForm): FieldErrors {
  const errors: FieldErrors = {};
  if (form.name.trim() === "") errors.name = "Enter a name for this host";
  const host = form.host.trim();
  if (host === "") errors.host = "Enter a host name or IP address";
  else {
    const parsed = parseDestination(
      host.includes(":") && !host.startsWith("[") ? `[${host}]` : host,
    );
    if (!parsed.ok) errors.host = "Use a host name, an IPv4 address or an IPv6 address";
  }
  const port = form.port.trim();
  if (!/^\d{1,5}$/.test(port) || Number(port) < 1 || Number(port) > 65_535) {
    errors.port = "Port must be 1 to 65535";
  }
  const user = form.user.trim();
  if (user === "") errors.user = "Enter the user name to log in as";
  else if (!USER.test(user) || user.startsWith("-")) {
    errors.user = "Use letters, digits, dot, dash, underscore or @, not starting with a dash";
  }
  if (form.auth === "key" || form.auth === "fido2") {
    if (form.identity === "") errors.identity = "Choose an identity";
    else if (form.identity === KEY_FILE && form.keyFile.trim() === "") {
      errors.keyFile = "Enter the path of a key file";
    }
  }
  const jump = form.jump.trim();
  if (jump !== "") {
    const proxy = parseProxy(jump);
    if (typeof proxy === "string") errors.jump = proxy;
    else if (proxy === undefined) {
      const hops = parseJumps(jump);
      if (!hops.ok) errors.jump = hops.error;
    }
  }
  if (!seconds(form.keepalive, 0, 300)) {
    errors.keepalive = "Keepalive must be 0 to 300 seconds";
  }
  if (!seconds(form.timeout, 5, 120)) errors.timeout = "Timeout must be 5 to 120 seconds";
  return errors;
}

/** The fields Add host shows, from a saved host, as a later step reopens it. */
export function formFrom(host: HostView, identities: readonly IdentityView[]): HostForm {
  const s = host.settings;
  const base: HostForm = {
    ...emptyForm(identities),
    name: host.label,
    host: host.address,
    port: String(s.port ?? 22),
    user: s.user ?? "",
    jump: jumpText(s),
  };
  if (s.identity) return withIdentityId(base, s.identity, identities);
  if (s.identityFiles?.length) {
    const file = s.identityFiles[0] ?? "";
    return {
      ...base,
      auth: file.endsWith("_sk") ? "fido2" : "key",
      identity: KEY_FILE,
      keyFile: file,
    };
  }
  if (s.methods?.length === 1 && s.methods[0] === "agent") return { ...base, auth: "agent" };
  if (s.methods?.includes("password")) return { ...base, auth: "password" };
  return base;
}

function withIdentityId(form: HostForm, id: string, identities: readonly IdentityView[]): HostForm {
  const known = identities.find((i) => i.id === id);
  // A locked vault lists nothing: the id is kept as saved.
  return known ? withIdentity(form, known) : { ...form, auth: "key", identity: id };
}

/** `host:port`, with an IPv6 address in brackets. */
const hostPort = (host: string, port: number) =>
  `${host.includes(":") ? `[${host}]` : host}:${port}`;

function jumpText(s: SettingsSpec): string {
  const route = s.route;
  if (route?.kind === "socks5") return `socks5://${hostPort(route.host, route.port)}`;
  if (route?.kind === "httpConnect") return `http://${hostPort(route.host, route.port)}`;
  return (s.jumps ?? []).join(", ");
}

/** The `ProxyCommand` an imported host keeps, which Add host never edits. */
export function importedCommand(host: HostView | undefined): string | undefined {
  const route = host?.settings.route;
  return route?.kind === "proxyCommand" ? route.command : undefined;
}

/**
 * What a save or a try sends. Settings Add host does not show keep the
 * saved host's values; a `ProxyCommand` stays as imported (ADR 0005).
 */
export function toInput(form: HostForm, saved?: HostView): HostInput {
  const settings: SettingsSpec = { ...saved?.settings };
  settings.user = form.user.trim();
  settings.port = Number(form.port.trim());
  Object.assign(settings, authSettings(form));
  if (importedCommand(saved) === undefined) Object.assign(settings, routeSettings(form, saved));
  return {
    id: saved?.id ?? null,
    label: form.name.trim(),
    address: form.host.trim(),
    group: saved?.group ?? null,
    tags: saved?.tags ?? [],
    settings,
  };
}

function authSettings(form: HostForm): SettingsSpec {
  const none = { identity: null, identityFiles: null, identitiesOnly: null };
  if (form.auth === "agent") return { ...none, methods: ["agent"] };
  if (form.auth === "password") return { ...none, methods: ["password", "keyboardInteractive"] };
  // Only the chosen key: no agent key or default key file in its place.
  // Keyboard-interactive stays for a second factor after the key.
  return form.identity === KEY_FILE
    ? {
        identity: null,
        identityFiles: [form.keyFile.trim()],
        identitiesOnly: true,
        methods: ["publicKey", "keyboardInteractive"],
      }
    : { ...none, identity: form.identity, methods: ["keyboardInteractive"] };
}

function routeSettings(form: HostForm, saved?: HostView): SettingsSpec {
  const jump = form.jump.trim();
  const proxy = parseProxy(jump);
  if (proxy !== undefined && typeof proxy !== "string") {
    return { route: { kind: proxy.kind, host: proxy.host, port: proxy.port }, jumps: [] };
  }
  if (jump === "") {
    // Cleared on a host that had some: none. Never set: the group's.
    const had = Boolean(saved?.settings.jumps?.length) || saved?.settings.route != null;
    return had ? { route: { kind: "direct" }, jumps: [] } : { route: null, jumps: null };
  }
  const hops = parseJumps(jump);
  return {
    route: { kind: "direct" },
    jumps: hops.ok ? hops.value.map((hop) => formatEndpoint(hop)) : [],
  };
}

/** The limits typed in Advanced, or none when both keep the setting. */
export function limitsOf(
  form: HostForm,
): { timeout: number | null; keepalive: number | null } | null {
  const timeout = form.timeout.trim();
  const keepalive = form.keepalive.trim();
  if (timeout === "" && keepalive === "") return null;
  return {
    timeout: timeout === "" ? null : Number(timeout),
    keepalive: keepalive === "" ? null : Number(keepalive),
  };
}

/** The Connections settings Advanced's limits override for the host. */
export const LIMIT_SETTINGS = {
  timeout: "connections.timeout",
  keepalive: "connections.keepalive",
} as const;

/** Why a try did not sign in, as the Connection step shows it. */
export interface Failure {
  kind: "offline" | "auth" | "other";
  title: string;
  message: string;
}

/**
 * How a failed try reads, or `undefined` when the user cancelled it. A
 * timeout or an unreachable address is offline; a refused credential is
 * authentication; anything else is shown as the host said it.
 */
export function failureOf(error: unknown): Failure | undefined {
  const message = error instanceof Error ? error.message : String(error);
  const code = error instanceof SessionCommandError ? error.code : undefined;
  switch (code) {
    case "cancelled":
      return undefined;
    case "connect_failed":
    case "timed_out":
      return { kind: "offline", title: "Host unreachable", message };
    case "auth_failed":
      return { kind: "auth", title: "Authentication failed", message };
    case "vault_locked":
      return {
        kind: "other",
        title: "The vault is locked",
        message: "Unlock the vault to sign in with this identity, then connect again.",
      };
    default:
      return { kind: "other", title: "Could not connect", message };
  }
}

/** The vault keys to offer after a refused credential: all but the one tried. */
export function otherIdentities(
  form: HostForm,
  identities: readonly IdentityView[],
): IdentityView[] {
  const tried = form.auth === "key" || form.auth === "fido2" ? form.identity : undefined;
  return identities.filter((i) => i.hasKey && i.id !== tried);
}

/** Toast copy. Host names keep their exact case, so they never start a sentence. */
export const savedMessage = (name: string) => `Saved ${name}. Connect to run preflight.`;
