// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The preview in memory for end-to-end tests. Only the `e2e` build loads it.
// It keeps the rules of the backend that a tab can see: a rule that is not
// Active has no preview, a local rule only, up to 8 views and one per
// project, a prod host asks first, and an address outside the preview is
// blocked and reported.

import type {
  PreviewBounds,
  PreviewClient,
  PreviewEventSpec,
  PreviewFailureClass,
  PreviewOpenInput,
  PreviewOpenedSpec,
} from "./preview.ts";
import { SessionCommandError } from "./sessions.ts";

/** Previews open at once. */
export const MAX_PREVIEWS = 8;
/** Longest path the view is asked to load, in bytes. */
export const MAX_PATH = 2048;

/** What the fake knows of a saved rule, as the backend reads it. */
export interface FakeRule {
  /** The project the rule belongs to. */
  project: string | null;
  /** The tunnel is Active. */
  running: boolean;
  /** A local rule, the only kind with a preview. */
  local: boolean;
  /** The host carries the `prod` tag. */
  prod: boolean;
  /** The destination, as `host:port`. */
  destination: string;
}

export interface FakePreviewView {
  id: string;
  rule: string;
  project: string;
  origin: string;
  /** The path the view shows. */
  path: string;
  reloads: number;
  bounds: PreviewBounds;
  /** Reads only: a prod host without Allow writes. */
  readOnly: boolean;
}

/** The fake, with what a test needs to see and to cause. */
export interface FakePreview extends PreviewClient {
  views(): readonly FakePreviewView[];
  /** Makes the view report a failed load of `failure`'s class. */
  fail(id: string, failure: PreviewFailureClass, message?: string): void;
}

const message: Record<PreviewFailureClass, string> = {
  tunnelNotRunning: "Tunnel not running",
  dnsError: "The name of the service did not resolve",
  tlsError: "The service answers TLS to a plain request",
  serviceNotResponding: "connection refused",
  remoteUnknown:
    "The remote host did not answer; the cause is not known over SSH, so a DNS failure cannot be told from a stopped service.",
};

const fail = (code: SessionCommandError["code"], text: string) =>
  Promise.reject(new SessionCommandError({ code, message: text }));

/** The most code units of a URL looked at to find where its authority ends. */
const MAX_SCAN = 8 * 1024;
/** Shown instead of a URL that cannot be redacted with confidence. */
const OMITTED = "[omitted]";

const encoder = new TextEncoder();

/** The first `limit` UTF-8 bytes of `text`, cut at a character. */
function cutBytes(text: string, limit: number): string {
  let out = "";
  let bytes = 0;
  for (const ch of text) {
    bytes += encoder.encode(ch).length;
    if (bytes > limit) break;
    out += ch;
  }
  return out;
}

/**
 * What the backend shows of a blocked URL, by the same algorithm as
 * `report_url` in the domain crate: scheme, host, port and path, never the
 * query, the fragment or the userinfo, at most `limit` bytes of UTF-8, and
 * no control or invisible character.
 *
 * It takes the raw text and prepares it itself, once: at most `MAX_SCAN`
 * code units are looked at; leading C0 control characters and spaces go,
 * and so do all tabs and newlines anywhere, as the engine's URL parser does
 * before it parses. The scheme is a letter and then letters, digits, `+`,
 * `-` or `.` up to a colon, of any length. The authority starts after the
 * scheme and the run of `/` and `\` after it, or after a leading run of
 * two or more slashes with no scheme, and ends at the first of `/`, `?`,
 * `#` or `\`; everything in it up to the last `@` is dropped. With no slash
 * after the scheme the scheme is part of that region. The end is found
 * before the limit is applied.
 *
 * It fails closed, returning only `[omitted]`: when the authority end is
 * not found within the budget, when there is no scheme and no leading `//`
 * and an `@` appears, and when an authority holds a space or control
 * character while an `@` appears.
 */
export function reportUrl(raw: string, limit = 200): string {
  const window = raw.slice(0, MAX_SCAN);
  const truncated = window.length < raw.length;
  // eslint-disable-next-line no-control-regex
  let stripped = window.replace(/^[\u0000-\u0020]+/, "");
  // eslint-disable-next-line no-control-regex
  if (!truncated) stripped = stripped.replace(/[\u0000-\u0020]+$/, "");
  const text = stripped.replace(/[\t\n\r]/g, "");
  const slashRun = (from: number) => /^[/\\]*/.exec(text.slice(from))?.[0].length ?? 0;

  const scheme = /^[A-Za-z][A-Za-z0-9+.-]*:/.exec(text)?.[0].length;
  let keep = 0;
  if (scheme !== undefined) {
    const run = slashRun(scheme);
    keep = run > 0 ? scheme + run : 0;
  } else {
    const run = slashRun(0);
    keep = run >= 2 ? run : 0;
  }
  const regionFrom = keep;
  const hasAt = text.includes("@");
  if (scheme === undefined && keep === 0 && hasAt) return OMITTED;
  const found = text.slice(regionFrom).search(/[/?#\\]/);
  let end: number;
  if (found >= 0) end = regionFrom + found;
  else if (truncated) return OMITTED;
  else end = text.length;
  const region = text.slice(regionFrom, end);
  // eslint-disable-next-line no-control-regex
  if (keep > 0 && hasAt && /[\u0000-\u0020\u007f]/.test(region)) return OMITTED;
  const at = region.lastIndexOf("@");
  const hostFrom = at >= 0 ? regionFrom + at + 1 : regionFrom;
  let shown = cutBytes(text.slice(0, keep), limit);
  shown += cutBytes(text.slice(hostFrom, end), limit - byteLength(shown));
  const tail = cutBytes(text.slice(end), limit - byteLength(shown));
  const query = tail.search(/[?#]/);
  shown += query >= 0 ? tail.slice(0, query) : tail;
  return clean(shown, limit);
}

function byteLength(text: string): number {
  return encoder.encode(text).length;
}

function clean(text: string, limit: number): string {
  // eslint-disable-next-line no-control-regex
  const kept = text.replace(/[\u0000-\u001f\u007f-\u009f​-‏‪-‮⁦-⁩]/g, "");
  return cutBytes(kept, limit);
}

/**
 * The path of an address typed in the tab: a path passes, an `http` address
 * passes when its origin is the preview's or the destination's. `null` for
 * anything else.
 */
export function addressPath(origin: string, destination: string, text: string): string | null {
  const typed = text.trim();
  let path: string | null = null;
  if (typed.startsWith("/") && !typed.startsWith("//")) {
    path = typed;
  } else {
    const origins = [origin, `http://${destination}`];
    if (destination.endsWith(":80")) origins.push(`http://${destination.slice(0, -3)}`);
    for (const o of origins) {
      if (typed.slice(0, o.length).toLowerCase() !== o.toLowerCase()) continue;
      const rest = typed.slice(o.length);
      if (rest === "") path = "/";
      else if (rest.startsWith("/")) path = rest;
      else if (rest.startsWith("?") || rest.startsWith("#")) path = `/${rest}`;
      else continue;
      break;
    }
  }
  if (path === null) return null;
  // eslint-disable-next-line no-control-regex
  const bad = /[\u0000- \u007f- \\]/.test(path);
  return bad || path.length > MAX_PATH ? null : path;
}

export function fakePreview(
  rules: (rule: string) => FakeRule | undefined,
  /** A reason to make the preview unavailable, as an unchecked platform is. */
  unavailable?: string,
): FakePreview {
  const open = new Map<string, FakePreviewView & { destination: string }>();
  const sinks = new Map<string, (event: PreviewEventSpec) => void>();
  let confirmed = new Set<string>();

  const view = (id: string) => {
    const found = open.get(id);
    if (found === undefined)
      throw new SessionCommandError({ code: "not_found", message: `no preview ${id}` });
    return found;
  };
  // Ids only grow, so a closed preview's id is never its successor's.
  let last = 0;

  return {
    views: () => [...open.values()],
    availability: async () => ({
      available: unavailable === undefined,
      reason: unavailable ?? null,
    }),
    async open(input: PreviewOpenInput, onEvent): Promise<PreviewOpenedSpec> {
      if (unavailable !== undefined) return fail("unsupported_platform", unavailable);
      const rule = rules(input.rule);
      if (rule === undefined || !rule.running) return fail("not_allowed", "Tunnel not running");
      if (rule.project !== input.project) {
        return fail("not_allowed", "this rule belongs to another project");
      }
      if (!rule.local) return fail("unsupported", "only a local rule has a preview");
      if (rule.prod && !input.confirmProd && !confirmed.has(rule.destination)) {
        return fail(
          "needs_confirmation",
          "a prod host asks first: this page can send requests to its service",
        );
      }
      if ([...open.values()].some((v) => v.project === input.project)) {
        return fail("limit_reached", "this project already has a preview open");
      }
      if (open.size >= MAX_PREVIEWS) {
        return fail("limit_reached", `at most ${MAX_PREVIEWS} previews can be open`);
      }
      if (rule.prod) confirmed = confirmed.add(rule.destination);
      last += 1;
      const id = String(last);
      const port = 41_000 + last;
      const origin = `http://127.0.0.1:${port}`;
      open.set(id, {
        id,
        rule: input.rule,
        project: input.project,
        origin,
        path: "/",
        reloads: 0,
        bounds: input.bounds,
        readOnly: rule.prod && !input.allowWrites,
        destination: rule.destination,
      });
      sinks.set(id, onEvent);
      return { id, origin };
    },
    async navigate(id, address) {
      const found = view(id);
      const path = addressPath(found.origin, found.destination, address);
      if (path === null) {
        sinks.get(id)?.({ kind: "blocked", url: reportUrl(address), suppressed: 0 });
        return fail("invalid_argument", "outside this preview");
      }
      found.path = path;
      return undefined;
    },
    async reload(id) {
      view(id).reloads += 1;
    },
    async place(id, bounds) {
      view(id).bounds = bounds;
    },
    async close(id) {
      sinks.delete(id);
      return open.delete(id);
    },
    fail(id, failure, text) {
      view(id);
      sinks.get(id)?.({ kind: "failed", class: failure, message: text ?? message[failure] });
    },
  };
}
