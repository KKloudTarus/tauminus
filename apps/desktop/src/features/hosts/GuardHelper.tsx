// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

// The guard helper of a guarded host (ADR 0045): what the host has, and the
// Install helper and Update helper actions. The install starts only from a
// click here, in Host tools or in the launcher's reason for an unavailable
// agent, and runs only after the user confirms the offer the dialog shows
// (and types the host name when the offer asks for it). A file that fails its
// check at the helper's path is never replaced: the dialog shows the command
// that removes it by hand.
//
// A status is about the server the host's login reached when it was read.
// The backend names that login (its binding covers every jump host, the
// destination with the user after any identity override, and the identity)
// and names the login the host resolves to now. A status shows only while the
// two bindings are equal: a change of route, user or identity drops its
// advice the moment the new login is read, before any new status arrives.
// Each change the view observes in the host, its link or the vault's
// identities starts a new lookup, and no advice shows until that lookup
// answers: a pending lookup never falls back to the login read before it.
// While the link is not connected the views say so, as the backend's no-link
// status does, and show no advice.

import { useCallback, useEffect, useRef, useState } from "react";

import { Button, Dialog, Field, TextInput } from "@/design/index.ts";
import {
  type CheckedLoginView,
  type GuardClient,
  type GuardHelperStatusView,
  type GuardInstallResultView,
  type HostActionView,
  type HostView,
  type InstallOfferView,
  type LinkView,
  type RemoveStepView,
  installRequest,
  textClipboard,
} from "@/ipc/index.ts";

import { connectionOf } from "./host-status.ts";
import { messageOf } from "./hosts-store.ts";

import "./guard-helper.css";

export type HelperState = GuardHelperStatusView["helper"];

/** What the user can do about a helper, and the label of its button. */
export type HelperAction =
  | { readonly kind: "offer"; readonly label: string; readonly offer: InstallOfferView }
  | { readonly kind: "check"; readonly label: string }
  | null;

/**
 * The action a helper status offers. No helper gives Install helper, an older
 * one gives Update helper, each with the offer it confirms. A file that fails
 * its check at the helper's path gives Check again, for after the user removed
 * it by hand: no action replaces it. A host whose files could not be read, or
 * a guard that asks for a retry, gives Check again too. A noexec home, a
 * Windows host, a server without the link extension and the other refusals
 * give nothing: their reason is all the user can act on. An installed helper
 * gives nothing. The backend's `action` decides, never the offer alone: a
 * noexec home keeps an offer and names no action.
 */
export function helperAction(helper: HelperState): HelperAction {
  if (helper.state === "installed") return null;
  const { action, offer, code, remove } = helper;
  if (action === "update" && offer) return { kind: "offer", label: "Update helper", offer };
  if (action === "install" && offer) return { kind: "offer", label: "Install helper", offer };
  if (remove || action === "retry" || code === "unchecked") {
    return { kind: "check", label: "Check again" };
  }
  return null;
}

/** What shows when the host's login is not the one a status was read under. */
export const RETARGETED_REASON =
  "The host's login changed since it was read: its route, user or identity is another one. Check again.";

const RETARGETED: HelperState = {
  state: "unavailable",
  code: "unchecked",
  reason: RETARGETED_REASON,
  action: "retry",
  offer: null,
  remove: null,
};

/** The backend's no-link status (`Unavailable::NoLink`), word for word. */
export const NO_LINK_REASON = "The host is not connected.";

const NO_LINK: HelperState = {
  state: "unavailable",
  code: "no-link",
  reason: NO_LINK_REASON,
  action: null,
  offer: null,
  remove: null,
};

/**
 * The helper of `status` under the host's `current` login, as the backend
 * gives both: a status read under another binding is about another server,
 * so its advice is dropped and the user checks again. A status that names no
 * login carries no advice and shows as it is.
 */
export function helperFor(
  status: GuardHelperStatusView,
  current: CheckedLoginView | null,
): HelperState {
  if (status.login === null || status.login.binding === current?.binding) return status.helper;
  return RETARGETED;
}

/**
 * What a view observes of a host's login: `key` changes when the login may
 * have changed (the host as the list shows it, its link's connection state,
 * the vault's identities), and `connected` says whether the link is up now.
 * The binding the backend gives decides the login, never these fields.
 */
export interface LoginWatch {
  readonly key: string;
  readonly connected: boolean;
}

/** The [`LoginWatch`] of a host, its link and the vault's identities. */
export function loginWatch(
  host: HostView | undefined,
  link: LinkView | undefined,
  identities: readonly unknown[],
): LoginWatch {
  const connection = connectionOf(link)?.kind ?? null;
  return {
    key: JSON.stringify([host ?? null, connection, identities]),
    connected: connection === "connected",
  };
}

/**
 * What a view knows of the host's login now: the lookup for the latest change
 * is `pending`, the link is `disconnected`, or the login is `known` (`null`:
 * the host resolves to no login, or the lookup failed).
 */
export type LoginGate =
  | { readonly kind: "pending" }
  | { readonly kind: "disconnected" }
  | { readonly kind: "known"; readonly login: CheckedLoginView | null };

/**
 * The login `hostId` resolves to now, as the backend gives it. Each new
 * `watch.key` (connected, connecting and connected again are three) takes
 * the next revision and starts a lookup. While the link is not connected the
 * gate is `disconnected`; otherwise it is `known` only once the lookup for
 * the latest revision answered, and `pending` until then, never the login an
 * earlier lookup read.
 */
export function useHostLogin(
  client: () => Promise<GuardClient>,
  hostId: string,
  watch: LoginWatch,
): LoginGate {
  const [seen, setSeen] = useState({ host: hostId, key: watch.key, revision: 0 });
  let revision = seen.revision;
  if (seen.host !== hostId || seen.key !== watch.key) {
    revision += 1;
    setSeen({ host: hostId, key: watch.key, revision });
  }
  const [read, setRead] = useState<{ revision: number; login: CheckedLoginView | null }>();
  useEffect(() => {
    let live = true;
    void client()
      .then((guard) => guard.helperLogin(hostId))
      .then(
        (login) => login,
        () => null,
      )
      .then((login) => {
        if (live) setRead({ revision, login });
      });
    return () => {
      live = false;
    };
  }, [client, hostId, revision]);
  if (!watch.connected) return { kind: "disconnected" };
  return read?.revision === revision ? { kind: "known", login: read.login } : { kind: "pending" };
}

/**
 * The helper of `status` as a view shows it under `gate`: the no-link status
 * while the link is down, nothing while the login is looked up (`undefined`),
 * and [`helperFor`] once it is known.
 */
export function helperUnder(
  status: GuardHelperStatusView | undefined,
  gate: LoginGate,
): HelperState | undefined {
  if (gate.kind === "disconnected") return NO_LINK;
  if (gate.kind === "pending" || status === undefined) return undefined;
  return helperFor(status, gate.login);
}

/** What shows while the host's current login is not known. */
export const CHECKING_LOGIN = "Checking the current login...";

/** The step that clears the helper's path, when a file there fails its check. */
export function removeStep(helper: HelperState | undefined): RemoveStepView | null {
  return helper?.state === "unavailable" ? helper.remove : null;
}

async function writeClipboard(text: string): Promise<void> {
  const clipboard = await textClipboard();
  if (!clipboard) throw new Error("no clipboard");
  await clipboard.writeText(text);
}

/**
 * The manual step for a file that fails its check at the helper's path: the
 * path, the command that removes it, and a button that copies the command.
 */
export function ManualStep({
  step,
  write = writeClipboard,
}: {
  step: RemoveStepView;
  /** Puts text on the clipboard; tests pass their own. */
  write?: (text: string) => Promise<void>;
}) {
  const [copied, setCopied] = useState<string>();
  const copy = () => {
    void write(step.command).then(
      () => setCopied("Copied."),
      () => setCopied("Copy failed. Select the command and copy it."),
    );
  };
  return (
    <fieldset className="tm-guard-manual">
      <legend>Remove the file by hand</legend>
      <p>
        Tauminus does not replace this file. Stop the agents on this host first, then remove it on
        the host below, signed in as that user:
      </p>
      <dl className="tm-guard-facts">
        <dt>Host</dt>
        <dd>
          <code className="tm-guard-mono">{step.target}</code>
        </dd>
        {step.via.length > 0 ? (
          <>
            <dt>Through</dt>
            <dd>
              <code className="tm-guard-mono">{step.via.join(", ")}</code>
            </dd>
          </>
        ) : null}
        <dt>Path</dt>
        <dd>
          <code className="tm-guard-mono">{step.path}</code>
        </dd>
      </dl>
      <div className="tm-guard-command">
        <code className="tm-guard-mono" aria-label="Command">
          {step.command}
        </code>
        <Button onClick={copy}>Copy</Button>
      </div>
      {copied === undefined ? null : <output>{copied}</output>}
      <p>When the path is empty, check again and install the helper.</p>
    </fieldset>
  );
}

/** A status in one line. */
export function helperText(helper: HelperState): string {
  return helper.state === "installed"
    ? `Version ${helper.version} is installed at ${helper.path}.`
    : helper.reason;
}

/** `bytes` as the dialog shows it: MiB and the exact count. */
export function helperSize(bytes: number): string {
  return `${(bytes / 1_048_576).toFixed(2)} MiB (${bytes} bytes)`;
}

// A step that shows a status keeps the status: what it offers is decided
// when it renders, under the host's login then.
type View =
  | { readonly step: "loading" }
  | { readonly step: "shown"; readonly status: GuardHelperStatusView }
  | {
      readonly step: "review";
      readonly status: GuardHelperStatusView;
      readonly offer: InstallOfferView;
      readonly reason: string;
    }
  | { readonly step: "running"; readonly offer: InstallOfferView }
  | {
      readonly step: "ended";
      readonly offer: InstallOfferView;
      readonly result: GuardInstallResultView;
      readonly after: GuardHelperStatusView | undefined;
    }
  | { readonly step: "failed"; readonly message: string; readonly offer?: InstallOfferView };

/** What a step shows under the host's `current` login. */
type Shown =
  | Exclude<View, { step: "shown" } | { step: "ended" }>
  | { readonly step: "checking" }
  | { readonly step: "shown"; readonly helper: HelperState }
  | {
      readonly step: "ended";
      readonly offer: InstallOfferView;
      readonly result: GuardInstallResultView;
      readonly after: HelperState | undefined;
    };

/**
 * `view` under the host's login `gate`: a status of another login shows
 * Check again in place of its offer or its manual step, a status shows
 * nothing of itself while the current login is looked up, and a link that is
 * down shows the no-link status.
 */
function shownUnder(view: View, gate: LoginGate): Shown {
  switch (view.step) {
    case "loading":
      return gate.kind === "disconnected" ? { step: "shown", helper: NO_LINK } : view;
    case "shown":
    case "review": {
      const helper = helperUnder(view.status, gate);
      if (helper === undefined) return { step: "checking" };
      return view.step === "review" && helper === view.status.helper
        ? view
        : { step: "shown", helper };
    }
    case "ended":
      return { ...view, after: helperUnder(view.after, gate) };
    default:
      return view;
  }
}

/**
 * The install of the guard helper on one host. It reads the host, shows the
 * offer (host, account, path, version, size, SHA-256, the backend's steps in
 * order with their transport, and the read-only lookups) and runs
 * the install after one click, with the host name typed when the offer asks
 * for it. After the run it reads the host again: the helper shows as
 * installed, or the dialog offers Review again with the new offer.
 */
export function GuardHelperDialog({
  client,
  hostId,
  current,
  label,
  onClose,
  onChanged,
}: {
  client: () => Promise<GuardClient>;
  hostId: string;
  /**
   * What is known of the login the host resolves to now (`useHostLogin`):
   * a status shows advice only under a `known` login that is its own.
   */
  current: LoginGate;
  /** The host's name, which a guarded install asks the user to type. */
  label: string;
  onClose: () => void;
  /** An install ran, whatever its outcome: what shows the status reads it again. */
  onChanged: () => void;
}) {
  const [stored, setView] = useState<View>({ step: "loading" });
  const view = shownUnder(stored, current);
  const [typed, setTyped] = useState("");
  const alive = useRef(true);
  const onChangedRef = useRef(onChanged);
  useEffect(() => {
    onChangedRef.current = onChanged;
  }, [onChanged]);

  // Reads the host and shows what it offers. Its state changes only in the
  // answer's callbacks, so the first read can run from the mount effect.
  const fetchStatus = useCallback(() => {
    client()
      .then((guard) => guard.helperStatus(hostId))
      .then(
        (status) => {
          if (!alive.current) return;
          const helper = status.helper;
          const action = helperAction(helper);
          setView(
            action?.kind === "offer" && helper.state === "unavailable"
              ? { step: "review", status, offer: action.offer, reason: helper.reason }
              : { step: "shown", status },
          );
        },
        (error: unknown) => {
          if (alive.current) setView({ step: "failed", message: messageOf(error) });
        },
      );
  }, [client, hostId]);
  const load = () => {
    setView({ step: "loading" });
    setTyped("");
    fetchStatus();
  };

  useEffect(() => {
    alive.current = true;
    fetchStatus();
    return () => {
      alive.current = false;
    };
  }, [fetchStatus]);

  const confirm = (offer: InstallOfferView) => {
    setView({ step: "running", offer });
    const name = offer.confirmRequired ? typed.trim() : null;
    void client().then(async (guard) => {
      let result: GuardInstallResultView;
      try {
        result = await guard.installHelper(installRequest(hostId, offer, name));
      } catch (error) {
        onChangedRef.current();
        if (alive.current) {
          setView({
            step: "failed",
            offer,
            message: `The result is unknown. Check the host again. ${messageOf(error)}`,
          });
        }
        return;
      }
      onChangedRef.current();
      // What the host has now: the installed helper, or the offer to review again.
      const after = await guard.helperStatus(hostId).then(
        (status) => status,
        () => undefined,
      );
      if (alive.current) setView({ step: "ended", offer, result, after });
    });
  };

  // The title names the offer being reviewed, run or just run, so the dialog
  // keeps its name while the result shows.
  const offered = "offer" in view ? view.offer : undefined;
  const title = offered
    ? `${offered.update ? "Update" : "Install"} guard helper on ${label}`
    : `Guard helper on ${label}`;
  const needsName = view.step === "review" && view.offer.confirmRequired;
  const matches = !needsName || typed.trim() === label;
  // What the host offers after a run, or in a status with no offer.
  const next =
    view.step === "ended" && view.after
      ? helperAction(view.after)
      : view.step === "shown"
        ? helperAction(view.helper)
        : null;
  const again = view.step === "ended" && next?.kind === "offer";
  const manual =
    view.step === "shown"
      ? removeStep(view.helper)
      : view.step === "ended"
        ? removeStep(view.after)
        : null;
  const check = view.step === "failed" || next?.kind === "check";

  return (
    <Dialog
      title={title}
      size="md"
      onClose={onClose}
      destructive={view.step === "review"}
      footer={
        view.step === "review" ? (
          <>
            <Button onClick={onClose}>Cancel</Button>
            <Button
              variant="primary"
              disabled={!matches}
              reason={`Type ${label} to confirm`}
              onClick={() => confirm(view.offer)}
            >
              {view.offer.update ? "Update helper" : "Install helper"}
            </Button>
          </>
        ) : view.step === "running" ? (
          <>
            <Button onClick={onClose}>Hide</Button>
            <Button variant="primary" busy disabled reason="The install is running">
              {view.offer.update ? "Update helper" : "Install helper"}
            </Button>
          </>
        ) : again || check ? (
          <>
            <Button onClick={onClose}>Close</Button>
            <Button variant="primary" onClick={load}>
              {again ? "Review again" : "Check again"}
            </Button>
          </>
        ) : (
          <Button variant="primary" onClick={onClose}>
            {view.step === "ended" ? "Done" : "Close"}
          </Button>
        )
      }
    >
      <div data-testid="guard-helper-dialog">
        {view.step === "loading" ? <output>Reading the host...</output> : null}
        {view.step === "checking" ? <output>{CHECKING_LOGIN}</output> : null}
        {view.step === "failed" ? <p role="alert">{view.message}</p> : null}
        {view.step === "shown" ? (
          view.helper.state === "installed" ? (
            <output>{helperText(view.helper)}</output>
          ) : (
            <p role="alert">{helperText(view.helper)}</p>
          )
        ) : null}
        {manual ? <ManualStep step={manual} /> : null}
        {view.step === "review" ? (
          <Review
            offer={view.offer}
            reason={view.reason}
            label={label}
            typed={typed}
            onTyped={setTyped}
          />
        ) : null}
        {view.step === "running" ? (
          <output>
            {view.offer.update ? "Updating" : "Installing"} the guard helper on {label}...
          </output>
        ) : null}
        {view.step === "ended" ? (
          view.result.installed ? (
            <output>{view.result.message}</output>
          ) : (
            <p role="alert">{view.result.message}</p>
          )
        ) : null}
      </div>
    </Dialog>
  );
}

/** How a transport is named in the dialog. */
export function transportText(transport: HostActionView["transport"]): string {
  return transport === "sftp" ? "SFTP" : "SSH exec";
}

/** A list of actions on the host, each with its transport and its case. */
function Actions({
  label,
  ordered = false,
  actions,
}: {
  label: string;
  ordered?: boolean;
  actions: HostActionView[];
}) {
  const items = actions.map((step) => (
    <li key={`${step.transport} ${step.action} ${step.when ?? ""}`}>
      <span className="tm-guard-transport">{transportText(step.transport)}</span>{" "}
      <code className="tm-guard-mono">{step.action}</code>
      {step.when === null ? null : <span className="tm-guard-when">{step.when}</span>}
    </li>
  ));
  return ordered ? (
    <ol aria-label={label} className="tm-guard-steps">
      {items}
    </ol>
  ) : (
    <ul aria-label={label} className="tm-guard-steps tm-guard-lookups">
      {items}
    </ul>
  );
}

function Review({
  offer,
  reason,
  label,
  typed,
  onTyped,
}: {
  offer: InstallOfferView;
  reason: string;
  label: string;
  typed: string;
  onTyped: (value: string) => void;
}) {
  return (
    <>
      <p>{reason}</p>
      <dl className="tm-guard-facts" aria-label="What is installed">
        <dt>Host</dt>
        <dd>{label}</dd>
        <dt>Account</dt>
        <dd>{offer.account}</dd>
        <dt>Path</dt>
        <dd className="tm-guard-mono">{offer.path}</dd>
        <dt>Version</dt>
        <dd>{offer.version}</dd>
        <dt>Size</dt>
        <dd>{helperSize(offer.size)}</dd>
        <dt>SHA-256</dt>
        <dd className="tm-guard-mono">{offer.sha256}</dd>
      </dl>
      <p className="mt-3">The install takes these steps on the host, in this order.</p>
      <Actions label="Steps" ordered actions={offer.steps} />
      <p className="mt-3">
        It also reads the host. These lookups change nothing and are summarized here.
      </p>
      <Actions label="Read-only lookups" actions={offer.lookups} />
      <p className="mt-3">
        Nothing is written to the host until you confirm. The upload is read back and checked
        against this SHA-256 before it is used.
      </p>
      {offer.confirmRequired ? (
        <Field label={`Type ${label} to confirm`}>
          {(control) => (
            <TextInput
              {...control}
              autoComplete="off"
              autoCapitalize="off"
              autoCorrect="off"
              spellCheck={false}
              value={typed}
              onChange={(event) => onTyped(event.target.value)}
            />
          )}
        </Field>
      ) : null}
    </>
  );
}

/**
 * The helper dialog the launcher opens for a saved host. It reads the host's
 * login on each change `watch` observes ([`useHostLogin`]) and shows a
 * status only while that login is known and is the one it was read under.
 */
export function HostGuardHelperDialog({
  client,
  hostId,
  label,
  watch,
  onClose,
}: {
  client: () => Promise<GuardClient>;
  hostId: string;
  /** The host's name as the list shows it now. */
  label: string;
  watch: LoginWatch;
  onClose: () => void;
}) {
  const current = useHostLogin(client, hostId, watch);
  return (
    <GuardHelperDialog
      client={client}
      hostId={hostId}
      current={current}
      label={label}
      onChanged={() => {}}
      onClose={onClose}
    />
  );
}

/**
 * The guard helper of a guarded host in Host tools: its state in words and
 * the action that state offers. Reads the host when it mounts and again after
 * the dialog closes or an install runs. It reads the host's login on each
 * change `watch` observes ([`useHostLogin`]): while that login is not known
 * nothing of the status shows, and a status of another login shows Check
 * again in place of its offer or its manual step.
 */
export function GuardHelperSection({
  client,
  hostId,
  label,
  watch,
}: {
  client: () => Promise<GuardClient>;
  hostId: string;
  label: string;
  watch: LoginWatch;
}) {
  const current = useHostLogin(client, hostId, watch);
  const [status, setStatus] = useState<GuardHelperStatusView>();
  const [failure, setFailure] = useState<string>();
  const [open, setOpen] = useState(false);
  const reads = useRef(0);
  const fetchStatus = useCallback(() => {
    // Only the newest read is shown: an older answer that arrives late is dropped.
    const id = ++reads.current;
    client()
      .then((guard) => guard.helperStatus(hostId))
      .then(
        (read) => {
          if (id !== reads.current) return;
          setFailure(undefined);
          setStatus(read);
        },
        (error: unknown) => {
          if (id === reads.current) setFailure(messageOf(error));
        },
      );
  }, [client, hostId]);
  useEffect(() => {
    fetchStatus();
    return () => {
      reads.current += 1;
    };
  }, [fetchStatus]);
  const read = fetchStatus;
  const helper = helperUnder(status, current);
  const action = helper ? helperAction(helper) : null;
  const manual = failure === undefined ? removeStep(helper) : null;
  return (
    <section aria-label="Guard helper">
      <dl>
        <dt>Guard helper</dt>
        <dd>
          {failure ??
            (helper ? helperText(helper) : status ? CHECKING_LOGIN : "Reading the host...")}
        </dd>
      </dl>
      {manual ? <ManualStep step={manual} /> : null}
      {action ? (
        <button
          type="button"
          className="btn"
          onClick={() => (action.kind === "offer" ? setOpen(true) : read())}
        >
          {action.label}
        </button>
      ) : failure !== undefined ? (
        <button type="button" className="btn" onClick={read}>
          Check again
        </button>
      ) : null}
      {open ? (
        <GuardHelperDialog
          client={client}
          hostId={hostId}
          current={current}
          label={label}
          onChanged={read}
          onClose={() => {
            setOpen(false);
            read();
          }}
        />
      ) : null}
    </section>
  );
}
