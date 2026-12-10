// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
/* oxlint-disable jsx-a11y/prefer-tag-over-role, jsx-a11y/no-noninteractive-element-to-interactive-role -- The invite field is an editable combobox with its own listbox, as the palette's; the marks are inline SVG with a name. */

// Share session, as the reference shows it: what viewers see and how long the
// link lasts are chosen before sharing starts; then invite by name or email,
// set roles, answer control requests and end it. Sharing needs a relay, which
// this build does not have: this window keeps the share and nothing leaves
// the computer or is written into the terminal (spec 20).

import { type KeyboardEvent, useId, useRef, useState, useSyncExternalStore } from "react";

import type { Workbench } from "@/app/workbench.ts";
import { Button, IconButton } from "@/design/Button.tsx";
import { cx } from "@/design/cx.ts";
import { Dialog } from "@/design/Dialog.tsx";
import { Close, Copy, Share as ShareIcon, Warning } from "@/design/icons.tsx";
import { Select } from "@/design/Select.tsx";
import { isProd } from "@/features/hosts/hosts-store.ts";

import { type PaneId, paneIds } from "./layout.ts";
import {
  LINK_EXPIRY,
  type LinkExpiry,
  type Member,
  type Role,
  SHARE_SCOPE,
  type ShareAction,
  type ShareScope,
  TEAM,
  copiedText,
  inviteMatches,
  resolveInvitee,
  scrollbackText,
  shareLine,
  shareMark,
  sharesOf,
  sharingStatus,
} from "./share.ts";
import type { Tab } from "./workspace.ts";

const EXPIRIES: readonly LinkExpiry[] = ["1h", "24h", "7d"];
const EXPIRY_OPTIONS = EXPIRIES.map((value) => ({ value, label: LINK_EXPIRY[value] }));
/** A picked option back to its type. */
const expiryOf = (value: string): LinkExpiry => EXPIRIES.find((e) => e === value) ?? "1h";
const roleOf = (value: string): Role => (value === "control" ? "control" : "view");
const ROLE_OPTIONS = [
  { value: "view", label: "View only" },
  { value: "control", label: "Can request control" },
];

/** Copies the link and says so, with when it expires. */
function copyLink(shell: Workbench, link: string, expiry: LinkExpiry) {
  void navigator.clipboard
    ?.writeText(link)
    .then(() => shell.toast(copiedText(expiry)))
    .catch(() => shell.toast("Copy blocked by the browser"));
}

/** Every share of the window, read for React. */
function useShares(shell: Workbench) {
  const store = sharesOf(shell);
  return useSyncExternalStore(store.subscribe, store.getSnapshot);
}

/** "Linh joined as viewer", "Linh and Minh joined as viewers who can request control". */
function joinedNote(names: readonly string[], role: Role): string {
  const many = names.length > 1;
  const who = many ? `${names.slice(0, -1).join(", ")} and ${names.at(-1) ?? ""}` : names[0];
  const as =
    role === "view"
      ? many
        ? "viewers"
        : "viewer"
      : many
        ? "viewers who can request control"
        : "viewer who can request control";
  return `${who ?? ""} joined as ${as}`;
}

export function ShareDialog({ shell, tab }: { shell: Workbench; tab: Tab }) {
  const names = useSyncExternalStore(shell.tabNames.subscribe, shell.tabNames.getSnapshot);
  const hosts = useSyncExternalStore(shell.hosts.subscribe, shell.hosts.getSnapshot);
  const paneId = tab.focused;
  const share = useShares(shell).get(paneId);
  const store = sharesOf(shell);
  const [scope, setScope] = useState<ShareScope>("now");
  const [expiry, setExpiry] = useState<LinkExpiry>("1h");
  const [picked, setPicked] = useState<Member[]>([]);
  const [role, setRole] = useState<Role>("view");
  const [note, setNote] = useState("");
  const id = useId();
  const host = tab.host === null ? undefined : hosts.view.hosts.find((h) => h.id === tab.host);
  const close = () => shell.tabs.showShare(undefined);
  const description = `${names.get(tab.id) || "Terminal"}: ${shell.tabs.placeLabel(tab)}`;

  if (!share?.active) {
    const lines = shell.workspace.terminal(paneId)?.terminal.buffer.active.length ?? 0;
    return (
      <Dialog
        size="md"
        className="tm-workspace-dialog tm-share-dialog"
        title="Share session"
        description={description}
        onClose={close}
        footer={
          <>
            <Button onClick={close}>Cancel</Button>
            <Button
              variant="primary"
              icon={<ShareIcon />}
              onClick={() => store.start(paneId, { scope, linkExpiry: expiry })}
            >
              Start sharing
            </Button>
          </>
        }
      >
        {share?.ended && <output className="block text-muted">{share.ended}</output>}
        <p>
          Others see this terminal live. Viewers cannot type; you can hand over control to one
          person at a time and take it back.
        </p>
        {host && isProd(host) && (
          <p className="tm-share-warn">
            Production host: anyone you give control can run commands on {host.label}.
          </p>
        )}
        <fieldset className="tm-share-scope">
          <legend id={`${id}-scope`}>What viewers see</legend>
          <div role="radiogroup" aria-labelledby={`${id}-scope`}>
            <label className="tm-choice">
              <input
                type="radio"
                className="tm-radio"
                name={`${id}-scope`}
                checked={scope === "now"}
                onChange={() => setScope("now")}
              />
              <span>
                From now on
                <small>Viewers see output from this point. Earlier output stays private.</small>
              </span>
            </label>
            <label className="tm-choice">
              <input
                type="radio"
                className="tm-radio"
                name={`${id}-scope`}
                checked={scope === "start"}
                onChange={() => setScope("start")}
              />
              <span>
                From the start of the session
                <small>{scrollbackText(lines)}</small>
                <small className="tm-share-warn">
                  <Warning aria-hidden /> Earlier output can contain secrets, tokens or prod data.
                </small>
              </span>
            </label>
          </div>
        </fieldset>
        <div className="tm-share-expiry">
          <span id={`${id}-expiry`}>Link expires after</span>
          <Select
            aria-labelledby={`${id}-expiry`}
            value={expiry}
            options={EXPIRY_OPTIONS}
            onChange={(value) => setExpiry(expiryOf(value))}
          />
        </div>
      </Dialog>
    );
  }

  const act = (action: ShareAction) => store.act(paneId, action);
  const joined = share.participants.map((p) => p.name);
  const allIn = TEAM.every((m) => joined.includes(m.name));
  const invite = (people: Member[]) => {
    for (const m of people) act({ t: "invite", name: m.name, role });
    setNote(
      joinedNote(
        people.map((m) => m.name),
        role,
      ),
    );
    setPicked([]);
  };
  const inviteOff = allIn
    ? "Everyone on the team is invited"
    : picked.length
      ? undefined
      : "Add a name or email first";
  return (
    <Dialog
      size="md"
      className="tm-workspace-dialog tm-share-dialog"
      title="Share session"
      description={description}
      onClose={close}
      footer={
        <>
          <span className="mr-auto text-[length:var(--tm-fs-sm)] text-muted">
            {share.controller === "You" ? "You have control" : `${share.controller} has control`}
          </span>
          <Button
            variant="danger"
            onClick={() => {
              act({ t: "end" });
              close();
            }}
          >
            End sharing
          </Button>
          <Button variant="primary" onClick={close}>
            Done
          </Button>
        </>
      }
    >
      <div className="flex items-center gap-2" data-share-link>
        <span className="min-w-0 flex-1 truncate font-mono text-[length:var(--tm-fs-sm)]">
          {share.link}
        </span>
        <Select
          aria-label="Link expires after"
          value={share.linkExpiry}
          options={EXPIRY_OPTIONS.map((o) => ({ value: o.value, label: `Expires in ${o.label}` }))}
          onChange={(value) => act({ t: "expiry", value: expiryOf(value) })}
        />
        <Button
          icon={<Copy />}
          onClick={() => {
            copyLink(shell, share.link, share.linkExpiry);
            setNote(copiedText(share.linkExpiry));
          }}
        >
          Copy link
        </Button>
      </div>
      <p data-testid="share-scope">
        Viewers see: <strong>{SHARE_SCOPE[share.scope]}</strong>
      </p>
      <div className="flex items-end gap-2">
        <InviteField
          picked={picked}
          setPicked={setPicked}
          taken={joined}
          disabled={allIn}
          onSubmit={invite}
        />
        <Select
          aria-label="Role"
          value={role}
          options={ROLE_OPTIONS}
          onChange={(value) => setRole(roleOf(value))}
        />
        <Button
          variant="primary"
          {...(inviteOff ? { disabled: true, reason: inviteOff } : {})}
          onClick={() => invite(picked)}
        >
          {picked.length > 1 ? `Invite ${String(picked.length)}` : "Invite"}
        </Button>
      </div>
      {note && <output className="block text-muted">{note}</output>}
      {share.requests.map((name) => (
        <div key={name} role="alert" className="flex items-center gap-2">
          <span className="flex-1">
            <strong>{name}</strong> requested control
          </span>
          <Button onClick={() => act({ t: "deny", name })}>Deny</Button>
          <Button variant="primary" onClick={() => act({ t: "allow", name })}>
            Allow
          </Button>
        </div>
      ))}
      <ul aria-label="People in this session" className="flex flex-col gap-1">
        <li className="flex items-center gap-2">
          <span className="flex-1">
            You{" "}
            <small className="text-muted">
              Owner{share.controller === "You" ? ", has control" : ""}
            </small>
          </span>
          {share.controller !== "You" && (
            <Button onClick={() => act({ t: "take-back" })}>Take back control</Button>
          )}
        </li>
        {share.participants.map((p) => (
          <li key={p.name} className="flex items-center gap-2">
            <span className="flex-1">
              {p.name}{" "}
              <small className="text-muted">
                {share.controller === p.name
                  ? "Has control. Typing goes to the shell."
                  : p.role === "view"
                    ? "View only"
                    : "Viewing, can request control"}
              </small>
            </span>
            <Select
              aria-label={`Role for ${p.name}`}
              value={p.role}
              options={ROLE_OPTIONS}
              onChange={(value) => act({ t: "role", name: p.name, role: roleOf(value) })}
            />
            {share.controller === p.name ? (
              <Button onClick={() => act({ t: "take-back" })}>Revoke control</Button>
            ) : p.role === "control" ? (
              <Button onClick={() => act({ t: "allow", name: p.name })}>Give control</Button>
            ) : null}
            <IconButton
              size="sm"
              label={`Remove ${p.name}`}
              icon={<Close />}
              onClick={() => act({ t: "revoke", name: p.name })}
            />
          </li>
        ))}
        {!share.participants.length && (
          <li className="text-muted">Nobody has joined yet. Invite someone or send the link.</li>
        )}
      </ul>
    </Dialog>
  );
}

/**
 * Names or emails of the team as chips, with suggestions, accents ignored.
 * Enter, comma or Tab adds; Backspace on an empty field removes the last
 * chip; an email outside the team says to send the link instead.
 */
function InviteField({
  picked,
  setPicked,
  taken,
  disabled,
  onSubmit,
}: {
  picked: Member[];
  setPicked: (members: Member[]) => void;
  taken: readonly string[];
  disabled: boolean;
  onSubmit: (members: Member[]) => void;
}) {
  const [text, setText] = useState("");
  const [error, setError] = useState("");
  const [open, setOpen] = useState(false);
  const [hi, setHi] = useState(0);
  const id = useId();
  const input = useRef<HTMLInputElement>(null);
  const used = [...taken, ...picked.map((m) => m.name)];
  const list = open ? inviteMatches(text, TEAM, used) : [];
  const add = (m: Member) => {
    setPicked([...picked, m]);
    setText("");
    setError("");
    setHi(0);
    input.current?.focus();
  };
  const commit = (): boolean => {
    const resolved = resolveInvitee(text, TEAM, used);
    if (!resolved) return false;
    if ("error" in resolved) setError(resolved.error);
    else add(resolved.member);
    return true;
  };
  const onKey = (e: KeyboardEvent<HTMLInputElement>) => {
    const highlighted = list[hi];
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      setOpen(true);
      if (list.length)
        setHi((h) => (h + (e.key === "ArrowDown" ? 1 : list.length - 1)) % list.length);
    } else if (e.key === "Enter") {
      e.preventDefault();
      if (highlighted && text.trim()) add(highlighted);
      else if (!commit() && picked.length) onSubmit(picked);
    } else if (e.key === "," || e.key === ";" || (e.key === "Tab" && text.trim())) {
      e.preventDefault();
      if (highlighted && text.trim()) add(highlighted);
      else commit();
    } else if (e.key === "Backspace" && !text && picked.length) {
      setPicked(picked.slice(0, -1));
    } else if (e.key === "Escape" && list.length) {
      e.stopPropagation();
      setOpen(false);
    }
  };
  return (
    <div className="relative flex min-w-0 flex-1 flex-col gap-1">
      <label htmlFor={`${id}-in`}>Invite</label>
      <div
        className={cx(
          "tm-input flex min-h-8 flex-wrap items-center gap-1",
          error && "border-danger-line",
        )}
      >
        {picked.map((m) => (
          <span
            key={m.name}
            data-chip
            title={m.email}
            className="flex items-center gap-0.5 rounded-full bg-surface-3 pl-2"
          >
            {m.name}
            <IconButton
              size="sm"
              label={`Remove ${m.name}`}
              icon={<Close />}
              onClick={() => setPicked(picked.filter((x) => x.name !== m.name))}
            />
          </span>
        ))}
        <input
          ref={input}
          id={`${id}-in`}
          role="combobox"
          aria-expanded={list.length > 0}
          aria-controls={`${id}-list`}
          aria-autocomplete="list"
          aria-activedescendant={list.length ? `${id}-o${String(hi)}` : undefined}
          aria-invalid={!!error}
          aria-describedby={error ? `${id}-err` : undefined}
          disabled={disabled}
          autoComplete="off"
          spellCheck={false}
          className="min-w-24 flex-1 bg-transparent outline-none"
          placeholder={
            disabled ? "Everyone on the team is invited" : picked.length ? "" : "Name or email"
          }
          value={text}
          onChange={(e) => {
            setText(e.target.value);
            setError("");
            setOpen(true);
            setHi(0);
          }}
          onFocus={() => setOpen(true)}
          onBlur={() => setOpen(false)}
          onKeyDown={onKey}
        />
      </div>
      {list.length > 0 && (
        <ul
          id={`${id}-list`}
          role="listbox"
          aria-label="Team members"
          className="absolute top-full z-30 mt-1 w-full rounded-[var(--tm-radius)] border border-line bg-surface-3 p-1 shadow-[var(--tm-elev-2)]"
        >
          {list.map((m, i) => (
            <li
              key={m.name}
              id={`${id}-o${String(i)}`}
              role="option"
              aria-selected={i === hi}
              className={cx("flex gap-2 rounded px-2 py-1", i === hi && "bg-hover")}
              onMouseEnter={() => setHi(i)}
              onMouseDown={(e) => {
                e.preventDefault();
                add(m);
              }}
            >
              <span>{m.name}</span>
              <small className="text-muted">{m.email}</small>
            </li>
          ))}
        </ul>
      )}
      {error && (
        <span id={`${id}-err`} role="alert" className="text-error">
          {error}
        </span>
      )}
    </div>
  );
}

/**
 * The bar at the top of a shared pane: live dot, who is here, what they
 * see, a waiting control request, Copy link, Manage… and Stop sharing.
 */
export function ShareBar({
  shell,
  tabId,
  paneId,
}: {
  shell: Workbench;
  tabId: string;
  paneId: PaneId;
}) {
  const share = useShares(shell).get(paneId);
  if (!share?.active) return null;
  const store = sharesOf(shell);
  const act = (action: ShareAction) => store.act(paneId, action);
  const on = share.participants.filter((p) => p.conn === "connected");
  const request = share.requests[0];
  return (
    <section
      aria-label="Session sharing"
      data-share-bar
      className="flex h-[26px] shrink-0 items-center gap-2 border-b border-[var(--tm-share-line)] bg-[var(--tm-share-soft)] px-2 text-[length:var(--tm-fs-xs)] [&_button]:rounded-[var(--tm-radius-sm)] [&_button]:px-1.5 [&_button:hover]:bg-hover"
    >
      <span className="flex items-center gap-1.5 font-semibold text-[var(--tm-share)]">
        <span aria-hidden className="size-1.5 rounded-full bg-[var(--tm-share)]" />
        Sharing
      </span>
      {on.length > 0 && (
        <span role="img" aria-label={on.map((p) => p.name).join(", ")} className="flex">
          {on.slice(0, 4).map((p) => (
            <span
              key={p.name}
              aria-hidden
              className="-ml-1 flex size-4 items-center justify-center rounded-full bg-surface-3 text-[10px] first:ml-0"
            >
              {p.name[0]}
            </span>
          ))}
        </span>
      )}
      <span className="min-w-0 truncate text-muted">
        {on.length || share.controller !== "You" ? shareLine(share) : "Nobody has joined yet"}
      </span>
      <span className="shrink-0 text-muted">{SHARE_SCOPE[share.scope]}</span>
      <span className="flex-1" />
      {request && (
        <span role="alert" className="flex shrink-0 items-center gap-1">
          <strong>{request}</strong> requested control
          <button type="button" onClick={() => act({ t: "deny", name: request })}>
            Deny
          </button>
          <button type="button" onClick={() => act({ t: "allow", name: request })}>
            Allow
          </button>
        </span>
      )}
      {share.controller !== "You" && (
        <button type="button" onClick={() => act({ t: "take-back" })}>
          Take back control
        </button>
      )}
      <button type="button" onClick={() => copyLink(shell, share.link, share.linkExpiry)}>
        Copy link
      </button>
      <button
        type="button"
        onClick={() => {
          shell.workspace.activateTab(tabId);
          shell.workspace.focusPane(paneId);
          shell.tabs.showShare(tabId);
        }}
      >
        Manage…
      </button>
      <button type="button" onClick={() => act({ t: "end" })}>
        Stop sharing
      </button>
    </section>
  );
}

/** The tab's live mark and viewer count while any of its panes is shared. */
export function ShareMark({ shell, tab }: { shell: Workbench; tab: Tab }) {
  const all = useShares(shell);
  const mark = shareMark(paneIds(tab.root).map((id) => all.get(id)));
  if (!mark) return null;
  return (
    <span
      role="img"
      aria-label={mark.tip}
      data-tip={mark.tip}
      data-testid="share-mark"
      className="flex shrink-0 items-center gap-0.5 text-[var(--tm-share)]"
    >
      <ShareIcon aria-hidden className="size-3" />
      {mark.viewers > 0 && <span aria-hidden>{mark.viewers}</span>}
      {mark.pending && <span aria-hidden className="size-1.5 rounded-full bg-warn" />}
    </span>
  );
}

/** "Sharing N sessions" in the status bar; opens the share that waits for an answer first. */
export function ShareStatus({ shell }: { shell: Workbench }) {
  const all = useShares(shell);
  const snapshot = useSyncExternalStore(shell.workspace.subscribe, shell.workspace.getSnapshot);
  const tabOf = (paneId: PaneId) => snapshot.tabs.find((t) => paneIds(t.root).includes(paneId));
  const live = [...all].filter(([id, s]) => s.active && tabOf(id));
  if (!live.length) return null;
  const [first] = live.find(([, s]) => s.requests.length) ?? live[0] ?? [];
  return (
    <button
      type="button"
      aria-haspopup="dialog"
      data-tip="Manage sharing"
      data-share-status
      className="flex items-center gap-1 hover:text-foreground"
      onClick={() => {
        const tab = first === undefined ? undefined : tabOf(first);
        if (!tab || first === undefined) return;
        shell.workspace.activateTab(tab.id);
        shell.workspace.focusPane(first);
        shell.tabs.showShare(tab.id);
      }}
    >
      <ShareIcon aria-hidden className="size-3" />
      {sharingStatus(live.length)}
    </button>
  );
}
