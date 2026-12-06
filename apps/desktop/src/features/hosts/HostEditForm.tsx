// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { type FormEvent, type ReactNode, useEffect, useId, useRef, useState } from "react";

import type {
  GroupView,
  HostView,
  IdentityView,
  ProtocolSpec,
  SnippetView,
  TriggerSetView,
} from "@/ipc/index.ts";

import { ForwardFields } from "@/features/forwards/ForwardFields.tsx";
import { type RuleError, ruleRow, rulesToSave } from "@/features/forwards/rules.ts";

import {
  ENCODINGS,
  type GuardFieldsState,
  type SessionFieldsState,
  descendants,
  describeRoute,
  encodingChoice,
  groupPaths,
  guardChoice,
  guardFields,
  hostDraft,
  hostFieldsFor,
  inheritedConnection,
  list,
  ownEnvNames,
  port,
  savedForwards,
  sessionFields,
  sessionSettingsFor,
  withEdits,
  withGuard,
  withHiddenSaved,
  withSession,
  withTriggers,
} from "./host-edit.ts";
import { type HostsStore, messageOf } from "./hosts-store.ts";

const FIELD = "field";

/**
 * A problem with one field. Each failed save sets a new object, so the
 * section that holds the field opens again even when the message repeats.
 */
interface FieldError {
  readonly message: string;
}

export function HostForm({
  store,
  host,
  identities,
  snippets,
  highlightSets,
  titleId,
  onDone,
  onCancel,
  onDirtyChange,
}: {
  store: HostsStore;
  host: HostView;
  identities: readonly IdentityView[];
  snippets: readonly SnippetView[] | undefined;
  highlightSets: readonly TriggerSetView[] | undefined;
  titleId: string;
  onDone: () => void;
  onCancel?: () => void;
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const [saved] = useState(() => hostDraft(host));
  const [identity, setIdentity] = useState(saved.identity);
  const [triggers, setTriggers] = useState<readonly string[]>(() => host.settings.triggers ?? []);
  const { view } = store.getSnapshot();
  const [label, setLabel] = useState(host.label ?? "");
  const [address, setAddress] = useState(host.address ?? "");
  const [protocol, setProtocol] = useState<ProtocolSpec>(host.protocol ?? "ssh");
  const [user, setUser] = useState(saved.user);
  const [portText, setPortText] = useState(host.settings.port?.toString() ?? "");
  const [group, setGroup] = useState(host.group ?? "");
  const [groupEditor, setGroupEditor] = useState<"new" | "edit">();
  const inherited = inheritedConnection(view.groups, group, identities);
  const [tags, setTags] = useState(host.tags.join(", ") ?? "");
  const [initialNotes] = useState(host.notes ?? "");
  const [notes, setNotes] = useState(initialNotes);
  const [jumps, setJumps] = useState(saved.jumps);
  const [direct, setDirect] = useState(saved.direct);
  const [identityFiles, setIdentityFiles] = useState(saved.identityFiles);
  const [identityAgent, setIdentityAgent] = useState(saved.identityAgent);
  const [guard, setGuard] = useState(() => guardFields(host.settings.guard));
  const [session, setSession] = useState(saved.session);
  const [rules, setRules] = useState(() => (host.forwards ?? []).map(ruleRow));
  const [startup, setStartup] = useState(saved.startup);
  const [error, setError] = useState<string | undefined>();
  const [forwardError, setForwardError] = useState<RuleError | undefined>();
  const [envError, setEnvError] = useState<FieldError | undefined>();
  const shown = hostFieldsFor(protocol);
  const [saving, setSaving] = useState(false);
  const [groupDirty, setGroupDirty] = useState(false);
  const draft = JSON.stringify([
    label,
    address,
    protocol,
    user,
    portText,
    group,
    tags,
    notes,
    jumps,
    direct,
    identityFiles,
    identityAgent,
    identity,
    guard,
    session,
    rules,
    startup,
    triggers,
  ]);
  const [initialDraft] = useState(draft);
  useEffect(
    () => onDirtyChange?.(groupDirty || draft !== initialDraft),
    [draft, initialDraft, groupDirty, onDirtyChange],
  );
  const [portError, setPortError] = useState(false);
  const portId = useId();

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const number = port(portText);
    if (number === null || (number !== undefined && (number < 1 || number > 65535))) {
      setPortError(true);
      return;
    }
    // Only what the protocol shows is checked; hidden fields go back to their
    // saved values, so every error below names a field on screen.
    const fields = withHiddenSaved(
      { user, jumps, direct, identityFiles, identityAgent, identity, session, startup },
      saved,
      shown,
    );
    const forwards = shown.forwards
      ? rulesToSave(rules)
      : savedForwards(rules, host.forwards ?? []);
    if (!Array.isArray(forwards)) {
      setForwardError(forwards);
      return;
    }
    const withOptions = withSession(
      { ...host.settings, identity: fields.identity || null },
      fields.session,
    );
    if (typeof withOptions === "string") {
      setEnvError({ message: withOptions });
      return;
    }
    setSaving(true);
    try {
      await store.saveHost({
        id: host.id,
        label,
        address,
        protocol,
        group: group || null,
        tags: list(tags) ?? [],
        ...(notes !== initialNotes ? { notes } : {}),
        settings: withTriggers(
          withGuard(
            withEdits(withOptions, {
              user: fields.user,
              port: portText,
              jumps: fields.jumps,
              direct: fields.direct,
              identityFiles: fields.identityFiles,
              identityAgent: fields.identityAgent,
            }),
            guard,
          ),
          highlightSets ? triggers : undefined,
        ),
        forwards,
        // Without the library this window cannot show them; keep them as saved.
        ...(snippets ? { startup: [...fields.startup] } : {}),
      });
      onDone();
    } catch (failure) {
      setError(messageOf(failure));
      setSaving(false);
    }
  };

  if (groupEditor) {
    return (
      <GroupForm
        store={store}
        group={groupEditor === "edit" ? view.groups.find((item) => item.id === group) : undefined}
        identities={identities}
        highlightSets={highlightSets}
        titleId={titleId}
        onSavedGroup={setGroup}
        onDirtyChange={setGroupDirty}
        onDone={() => {
          setGroupEditor(undefined);
          setGroupDirty(false);
          setGroup((selected) =>
            store.getSnapshot().view.groups.some((item) => item.id === selected) ? selected : "",
          );
        }}
      />
    );
  }

  return (
    <Form
      title={`Edit ${host.label}`}
      titleId={titleId}
      error={error}
      saving={saving}
      onSubmit={(event) => {
        void submit(event);
      }}
      onCancel={onCancel ?? onDone}
      onDelete={() => store.deleteHost(host.id).then(onDone)}
    >
      <Field label="Name">
        <input
          required
          value={label}
          onChange={(e) => setLabel(e.target.value)}
          className={FIELD}
        />
      </Field>
      <Field label="Address">
        <input
          required
          value={address}
          onChange={(e) => setAddress(e.target.value)}
          placeholder="db.example.com or 10.0.0.5"
          spellCheck={false}
          className={`${FIELD} font-mono`}
        />
      </Field>
      <Field label="Protocol">
        <select
          value={protocol}
          onChange={(e) => {
            setProtocol(
              e.target.value === "telnet" ? "telnet" : e.target.value === "mosh" ? "mosh" : "ssh",
            );
            setForwardError(undefined);
            setEnvError(undefined);
          }}
          className={FIELD}
        >
          <option value="ssh">SSH</option>
          <option value="mosh">Mosh</option>
          <option value="telnet">Telnet</option>
        </select>
      </Field>
      {protocol === "mosh" && (
        <p className="mb-3 text-xs opacity-70">
          Signs in over SSH with this host's settings, then the terminal runs over Mosh, which keeps
          going across sleep and network changes and shows typing at once. Needs Mosh installed here
          and on the host, UDP ports 60000 to 61000 open to it, and a direct route: no jump host or
          proxy. Files and forwards still use SSH. Not available on Windows.
        </p>
      )}
      {protocol === "telnet" && (
        <p className="mb-3 text-xs text-error">
          Telnet sends everything, passwords included, as clear text. It connects on port 23 unless
          this host sets a port; user, jump hosts, keys, the vault identity, agent forwarding,
          environment variables, port forwards, and startup snippets are not used, and a group that
          reaches its network through a jump host or a proxy cannot hold it.
        </p>
      )}
      <div className="grid grid-cols-[1fr_7rem] gap-2">
        {shown.signIn && (
          <Field label="User (blank inherits)">
            <input
              value={user}
              onChange={(e) => setUser(e.target.value)}
              spellCheck={false}
              className={FIELD}
            />
            {!user.trim() && inherited.user && <small>{inherited.user}</small>}
          </Field>
        )}
        <Field label="Port">
          <input
            value={portText}
            onChange={(e) => {
              setPortText(e.target.value);
              setPortError(false);
            }}
            inputMode="numeric"
            aria-invalid={portError || undefined}
            aria-describedby={portError ? portId : undefined}
            placeholder={protocol === "telnet" ? "23" : "22"}
            className={FIELD}
          />
          {protocol !== "telnet" && !portText.trim() && inherited.port && (
            <small>{inherited.port}</small>
          )}
          {portError && (
            <span id={portId} role="alert" className="block text-error">
              Port must be 1 to 65535
            </span>
          )}
        </Field>
      </div>
      <Field label="Group">
        <select value={group} onChange={(e) => setGroup(e.target.value)} className={FIELD}>
          <option value="">No group</option>
          {groupPaths(view.groups).map((g) => (
            <option key={g.id} value={g.id}>
              {g.path}
            </option>
          ))}
        </select>
      </Field>
      <div className="flex gap-2">
        <button type="button" className="btn" onClick={() => setGroupEditor("new")}>
          New group
        </button>
        {group && (
          <button type="button" className="btn" onClick={() => setGroupEditor("edit")}>
            Edit group
          </button>
        )}
      </div>

      <Field label="Tags (comma-separated)">
        <input
          value={tags}
          onChange={(e) => setTags(e.target.value)}
          spellCheck={false}
          className={FIELD}
        />
      </Field>
      <Field label="Notes">
        <textarea
          value={notes}
          onChange={(event) => setNotes(event.target.value)}
          rows={3}
          className={FIELD}
        />
      </Field>
      {shown.signIn && (
        <>
          <Field label="Jump hosts (like ssh -J; blank inherits)">
            <input
              disabled={direct}
              value={jumps}
              onChange={(e) => setJumps(e.target.value)}
              placeholder="user@bastion:22"
              spellCheck={false}
              className={`${FIELD} font-mono`}
            />
            {!jumps.trim() && !direct && inherited.jumps && <small>{inherited.jumps}</small>}
          </Field>
          <label className="mb-3 flex items-center gap-2">
            <input type="checkbox" checked={direct} onChange={(e) => setDirect(e.target.checked)} />
            <span>Connect directly, without the group's jump hosts</span>
          </label>
          {host.settings.route && host.settings.route.kind !== "direct" && (
            <p className="mb-3 text-xs opacity-70">
              Connects through {describeRoute(host.settings.route)}. It came from ~/.ssh/config and
              is kept as it is.
            </p>
          )}
          <Field label="Key files (blank uses ssh-agent and ~/.ssh/id_*)">
            <input
              value={identityFiles}
              onChange={(e) => setIdentityFiles(e.target.value)}
              placeholder="~/.ssh/id_work"
              spellCheck={false}
              className={`${FIELD} font-mono`}
            />
            {!identityFiles.trim() &&
              host.settings.identityFiles?.length !== 0 &&
              inherited.identityFiles && <small>{inherited.identityFiles}</small>}
          </Field>
          <Field label="Agent socket (IdentityAgent; blank inherits, else the default agent; none turns it off)">
            <input
              value={identityAgent}
              onChange={(e) => setIdentityAgent(e.target.value)}
              placeholder="~/Library/Containers/com.maxgoedjen.Secretive.SecretAgent/Data/socket.ssh"
              spellCheck={false}
              className={`${FIELD} font-mono`}
            />
            {!identityAgent.trim() && inherited.identityAgent && (
              <small>{inherited.identityAgent}</small>
            )}
          </Field>
          <IdentityField
            value={identity}
            onChange={setIdentity}
            identities={identities}
            inherited={inherited.identity}
          />
        </>
      )}
      <SessionFields
        value={session}
        onChange={(next) => {
          setSession(next);
          setEnvError(undefined);
        }}
        inherited={inherited}
        protocol={protocol}
        envError={envError}
      />
      <GuardFields value={guard} onChange={setGuard} inherited="Inherit (on when tagged prod)" />
      {highlightSets && (
        <HighlightFields value={triggers} sets={highlightSets} onChange={setTriggers} />
      )}
      {/* Forwards run over SSH, which never reaches a Telnet host; its rules stay saved. */}
      {shown.forwards && (
        <ForwardFields
          rows={rules}
          onChange={(next) => {
            setRules(next);
            setForwardError(undefined);
          }}
          error={forwardError}
        />
      )}
      {snippets && shown.startup && (
        <StartupFields value={startup} snippets={snippets} onChange={setStartup} />
      )}
    </Form>
  );
}

export function GroupForm({
  store,
  group,
  identities,
  highlightSets,
  titleId,
  onDone,
  onCancel,
  onSavedGroup,
  onDirtyChange,
}: {
  store: HostsStore;
  group: GroupView | undefined;
  identities: readonly IdentityView[];
  highlightSets: readonly TriggerSetView[] | undefined;
  titleId: string;
  onDone: () => void;
  /** Leaves without saving; `onDone` when absent. */
  onCancel?: () => void;
  onSavedGroup?: (id: string) => void;
  onDirtyChange?: (dirty: boolean) => void;
}) {
  const [identity, setIdentity] = useState(group?.settings.identity ?? "");
  const [triggers, setTriggers] = useState<readonly string[]>(() => group?.settings.triggers ?? []);
  const { view } = store.getSnapshot();
  const [name, setName] = useState(group?.name ?? "");
  const [parent, setParent] = useState(group?.parent ?? "");
  const [user, setUser] = useState(group?.settings.user ?? "");
  const [portText, setPortText] = useState(group?.settings.port?.toString() ?? "");
  const [jumps, setJumps] = useState(group?.settings.jumps?.join(", ") ?? "");
  const [guard, setGuard] = useState(() => guardFields(group?.settings.guard));
  const [session, setSession] = useState(() => sessionFields(group?.settings));
  const [error, setError] = useState<string | undefined>();
  const [portError, setPortError] = useState(false);
  const [envError, setEnvError] = useState<FieldError | undefined>();
  const portId = useId();
  const [saving, setSaving] = useState(false);
  const draft = JSON.stringify([
    name,
    parent,
    user,
    portText,
    jumps,
    identity,
    guard,
    session,
    triggers,
  ]);
  const [initialDraft] = useState(draft);
  useEffect(() => onDirtyChange?.(draft !== initialDraft), [draft, initialDraft, onDirtyChange]);
  const excluded = group ? descendants(view.groups, group.id) : new Set<string>();

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    const number = port(portText);
    if (number === null || (number !== undefined && (number < 1 || number > 65535))) {
      setPortError(true);
      return;
    }
    const withOptions = withSession({ ...group?.settings, identity: identity || null }, session);
    if (typeof withOptions === "string") {
      setEnvError({ message: withOptions });
      return;
    }
    setSaving(true);
    try {
      const id = group?.id ?? crypto.randomUUID();
      await store.saveGroup({
        id,
        name,
        parent: parent || null,
        settings: withTriggers(
          withGuard(withEdits(withOptions, { user, port: portText, jumps }), guard),
          highlightSets ? triggers : undefined,
        ),
      });
      onDone();
      onSavedGroup?.(id);
    } catch (failure) {
      setError(messageOf(failure));
      setSaving(false);
    }
  };

  return (
    <Form
      title={group ? `Edit group ${group.name}` : "New group"}
      titleId={titleId}
      error={error}
      saving={saving}
      onSubmit={(event) => {
        void submit(event);
      }}
      onCancel={onCancel ?? onDone}
      onDelete={group ? () => store.deleteGroup(group.id).then(onDone) : undefined}
      deleteNote="Its hosts and groups move up a level and keep their settings."
    >
      <Field label="Name">
        <input required value={name} onChange={(e) => setName(e.target.value)} className={FIELD} />
      </Field>
      <Field label="Inside">
        <select value={parent} onChange={(e) => setParent(e.target.value)} className={FIELD}>
          <option value="">Top level</option>
          {groupPaths(view.groups)
            .filter((g) => !excluded.has(g.id))
            .map((g) => (
              <option key={g.id} value={g.id}>
                {g.path}
              </option>
            ))}
        </select>
      </Field>
      <p className="mb-2 text-xs opacity-60">
        Hosts in this group use these unless they set their own.
      </p>
      <div className="grid grid-cols-[1fr_7rem] gap-2">
        <Field label="User">
          <input
            value={user}
            onChange={(e) => setUser(e.target.value)}
            spellCheck={false}
            className={FIELD}
          />
        </Field>
        <Field label="Port">
          <input
            value={portText}
            onChange={(e) => {
              setPortText(e.target.value);
              setPortError(false);
            }}
            inputMode="numeric"
            aria-invalid={portError || undefined}
            aria-describedby={portError ? portId : undefined}
            className={FIELD}
          />
          {portError && (
            <span id={portId} role="alert" className="block text-error">
              Port must be 1 to 65535
            </span>
          )}
        </Field>
      </div>
      <Field label="Jump hosts (like ssh -J)">
        <input
          value={jumps}
          onChange={(e) => setJumps(e.target.value)}
          spellCheck={false}
          className={`${FIELD} font-mono`}
        />
      </Field>
      <IdentityField value={identity} onChange={setIdentity} identities={identities} />
      <SessionFields
        value={session}
        onChange={(next) => {
          setSession(next);
          setEnvError(undefined);
        }}
        inherited={inheritedConnection(view.groups, parent, identities)}
        envError={envError}
      />
      <GuardFields value={guard} onChange={setGuard} inherited="Inherit from the parent group" />
      {highlightSets && (
        <HighlightFields value={triggers} sets={highlightSets} onChange={setTriggers} />
      )}
    </Form>
  );
}

/**
 * The vault identity to sign in with. While the vault is locked the list is
 * empty, and a chosen identity shows by its id so saving keeps it.
 */
function IdentityField({
  value,
  onChange,
  identities,
  inherited,
}: {
  value: string;
  onChange: (next: string) => void;
  identities: readonly IdentityView[];
  inherited?: string | undefined;
}) {
  const known = identities.some((i) => i.id === value);
  return (
    <Field label="Identity from the vault">
      <select value={value} onChange={(e) => onChange(e.target.value)} className={FIELD}>
        <option value="">{inherited ?? "None (inherit)"}</option>
        {value && !known && <option value={value}>{`${value} (vault locked)`}</option>}
        {identities.map((identity) => (
          <option key={identity.id} value={identity.id}>
            {identity.user ? `${identity.name} (${identity.user})` : identity.name}
          </option>
        ))}
      </select>
    </Field>
  );
}

function SessionFields({
  value,
  onChange,
  inherited,
  protocol,
  envError,
}: {
  value: SessionFieldsState;
  onChange: (next: SessionFieldsState) => void;
  /** What the groups above set, as `inheritedConnection` resolves it. */
  inherited?: Pick<
    ReturnType<typeof inheritedConnection>,
    "forwarding" | "history" | "encoding" | "env"
  >;
  /** The host's protocol; a group leaves it out. */
  protocol?: ProtocolSpec;
  /**
   * A line `withSession` could not read; it shows under the field, and each
   * failed save opens the section and focuses the field.
   */
  envError?: FieldError | undefined;
}) {
  const shown = sessionSettingsFor(protocol);
  const detailsRef = useRef<HTMLDetailsElement>(null);
  const envRef = useRef<HTMLTextAreaElement>(null);
  const envErrorId = useId();
  useEffect(() => {
    if (!envError) return;
    if (detailsRef.current) detailsRef.current.open = true;
    envRef.current?.focus();
  }, [envError]);
  const forwarding = inherited?.forwarding;
  const history = inherited?.history;
  const encoding = inherited?.encoding;
  const inheritedEnv = inherited?.env ?? [];
  const own = ownEnvNames(value.env);
  const envListId = useId();
  const forwards =
    shown.forwardAgent &&
    (value.forwardAgent === "on" || (value.forwardAgent === "inherit" && forwarding?.enabled));
  const set = (patch: Partial<SessionFieldsState>) => onChange({ ...value, ...patch });
  return (
    <details ref={detailsRef} className="disclosure mb-3">
      <summary className="cursor-pointer select-none">Session</summary>
      <div className="mt-2">
        {shown.forwardAgent && (
          <Field label="Forward the SSH agent (ssh -A)">
            <select
              value={value.forwardAgent}
              onChange={(e) => set({ forwardAgent: guardChoice(e.target.value) })}
              className={FIELD}
            >
              <option value="inherit">
                {forwarding
                  ? `Inherited from ${forwarding.group}: ${forwarding.enabled ? "On" : "Off"}`
                  : "Inherit (off by default)"}
              </option>
              <option value="on">On</option>
              <option value="off">Off</option>
            </select>
          </Field>
        )}
        {forwards && (
          <p className="mb-3 text-xs text-error">
            {value.forwardAgent === "inherit" ? "A group forwards the agent. " : ""}
            Anyone with root on the server can use your agent&apos;s keys while you are connected.
          </p>
        )}
        <Field label="Record commands in the history">
          <select
            value={value.history}
            onChange={(e) => set({ history: guardChoice(e.target.value) })}
            className={FIELD}
          >
            <option value="inherit">
              {history
                ? `Inherited from ${history.group}: ${history.enabled ? "On" : "Off"}`
                : "Inherit (on by default)"}
            </option>
            <option value="on">On</option>
            <option value="off">Off</option>
          </select>
        </Field>
        {shown.encoding && (
          <Field label="Character set">
            <select
              value={value.encoding}
              onChange={(e) => set({ encoding: encodingChoice(e.target.value) })}
              className={FIELD}
            >
              <option value="inherit">
                {encoding
                  ? `Inherited from ${encoding.group}: ${
                      ENCODINGS.find(([spec]) => spec === encoding.encoding)?.[1] ??
                      encoding.encoding
                    }`
                  : "Inherit (UTF-8 by default)"}
              </option>
              {ENCODINGS.map(([spec, name]) => (
                <option key={spec} value={spec}>
                  {name}
                </option>
              ))}
            </select>
          </Field>
        )}
        {protocol === "mosh" && (
          <p className="mb-2 text-xs opacity-60">
            A Mosh terminal is always UTF-8 and takes no environment variables or agent forwarding.
          </p>
        )}
        {shown.env && (
          <>
            <Field label="Environment variables (one per line, as LANG=C.UTF-8)">
              <textarea
                ref={envRef}
                value={value.env}
                onChange={(e) => set({ env: e.target.value })}
                rows={2}
                placeholder="LC_ALL=C.UTF-8"
                spellCheck={false}
                aria-invalid={envError ? true : undefined}
                aria-describedby={
                  [envError ? envErrorId : "", inheritedEnv.length > 0 ? envListId : ""]
                    .filter(Boolean)
                    .join(" ") || undefined
                }
                className={`${FIELD} font-mono`}
              />
            </Field>
            {envError && (
              <p id={envErrorId} role="alert" className="mb-2 text-error">
                {envError.message}
              </p>
            )}
            {inheritedEnv.length > 0 && (
              <ul
                id={envListId}
                aria-label="Inherited environment variables"
                className="mb-2 text-xs"
              >
                {inheritedEnv.map((variable) => (
                  <li
                    key={variable.name}
                    className={own.has(variable.name) ? "opacity-60" : undefined}
                  >
                    {`Inherited from ${variable.group}: `}
                    <span className="font-mono">{`${variable.name}=${variable.value}`}</span>
                    {own.has(variable.name) ? ". Overridden here" : ""}
                  </li>
                ))}
              </ul>
            )}
            <p className="text-xs opacity-60">
              The server keeps only the names its AcceptEnv allows. Values are saved in the host
              list as plain text: keep secrets out of them.
            </p>
          </>
        )}
      </div>
    </details>
  );
}

/**
 * The prod guard's settings. Patterns are command globs, one per line, matched
 * against the command as it would run, after quotes and `sudo` are removed.
 */
function GuardFields({
  value,
  onChange,
  inherited,
}: {
  value: GuardFieldsState;
  onChange: (next: GuardFieldsState) => void;
  inherited: string;
}) {
  const set = (patch: Partial<GuardFieldsState>) => onChange({ ...value, ...patch });
  return (
    <details className="disclosure mb-3" open={value.enabled === "on"}>
      <summary className="cursor-pointer select-none">Prod guard</summary>
      <div className="mt-2">
        <Field label="Check commands before they run">
          <select
            value={value.enabled}
            onChange={(e) => set({ enabled: guardChoice(e.target.value) })}
            className={FIELD}
          >
            <option value="inherit">{inherited}</option>
            <option value="on">On</option>
            <option value="off">Off</option>
          </select>
        </Field>
        <Field label="Always ask before (one pattern per line, * matches anything)">
          <textarea
            value={value.deny}
            onChange={(e) => set({ deny: e.target.value })}
            rows={2}
            placeholder="systemctl stop *"
            spellCheck={false}
            className={`${FIELD} font-mono`}
          />
        </Field>
        <Field label="Never ask before">
          <textarea
            value={value.allow}
            onChange={(e) => set({ allow: e.target.value })}
            rows={2}
            placeholder="rm -rf /tmp/build/*"
            spellCheck={false}
            className={`${FIELD} font-mono`}
          />
        </Field>
        <p className="text-xs opacity-60">
          Patterns from the host and all its groups apply. A deny pattern always asks, even when an
          allow pattern matches.
        </p>
      </div>
    </details>
  );
}

function Field({ label, children }: { label: string; children: ReactNode }) {
  return (
    <label className="mb-3 block">
      <span className="mb-1.5 block text-[13px] font-medium text-muted">{label}</span>
      {children}
    </label>
  );
}

function Form({
  title,
  titleId,
  error,
  saving,
  onSubmit,
  onCancel,
  onDelete,
  deleteNote,
  children,
}: {
  title: string;
  titleId: string;
  error: string | undefined;
  saving: boolean;
  onSubmit: (event: FormEvent) => void;
  onCancel: () => void;
  onDelete: (() => Promise<void>) | undefined;
  deleteNote?: string;
  children: ReactNode;
}) {
  // Deleting takes a second click, so a slip of the mouse loses nothing.
  const [confirming, setConfirming] = useState(false);
  const [deleteError, setDeleteError] = useState<string | undefined>();
  const shown = deleteError ?? error;
  return (
    <form onSubmit={onSubmit} className="p-4">
      <h2 id={titleId} className="mb-3 font-semibold">
        {title}
      </h2>
      {children}
      {shown && (
        <p role="alert" className="mb-3 text-error">
          {shown}
        </p>
      )}
      <div className="modal-footer flex items-center gap-2">
        {onDelete && (
          <button
            type="button"
            onClick={() => {
              if (!confirming) {
                setConfirming(true);
                return;
              }
              onDelete().catch((failure: unknown) => setDeleteError(messageOf(failure)));
            }}
            title={deleteNote}
            className="btn btn-danger"
          >
            {confirming ? "Confirm delete" : "Delete"}
          </button>
        )}
        <span className="flex-1" />
        <button type="button" onClick={onCancel} className="btn">
          Cancel
        </button>
        <button type="submit" disabled={saving} className="btn btn-primary">
          Save
        </button>
      </div>
    </form>
  );
}

/** Most highlight sets one host or group names, as the backend allows. */
const MAX_SETS = 8;

/**
 * The highlight sets a host or group names, in precedence order. They add
 * up with its groups', its own first.
 */
export function HighlightFields({
  value,
  sets,
  onChange,
}: {
  value: readonly string[];
  sets: readonly TriggerSetView[];
  onChange: (value: readonly string[]) => void;
}) {
  const selectId = useId();
  const byId = new Map(sets.map((s) => [s.id, s]));
  const left = sets.filter((s) => !value.includes(s.id));
  return (
    <details className="disclosure mb-3" open={value.length > 0}>
      <summary className="cursor-pointer select-none">Highlight sets</summary>
      <div className="mt-2 flex flex-col gap-1">
        {value.length === 0 && (
          <p className="opacity-60">
            Colour what output matches. Sets named here add to those of the groups above.
          </p>
        )}
        <ol aria-label="Highlight sets" className="flex flex-col gap-1">
          {value.map((id, i) => {
            const name = byId.get(id)?.name ?? `${id} (deleted)`;
            return (
              <li key={id} className="flex items-center gap-2">
                <span className="w-5 text-right opacity-60">{i + 1}.</span>
                <span className="min-w-0 flex-1 truncate">{name}</span>
                <button
                  type="button"
                  className="btn btn-ghost btn-xs"
                  aria-label={`Put ${name} first`}
                  disabled={i === 0}
                  onClick={() => onChange([id, ...value.filter((other) => other !== id)])}
                >
                  ↑
                </button>
                <button
                  type="button"
                  className="btn btn-ghost btn-xs"
                  aria-label={`Remove highlight set ${name}`}
                  onClick={() => onChange(value.filter((other) => other !== id))}
                >
                  ×
                </button>
              </li>
            );
          })}
        </ol>
        {left.length > 0 && value.length < MAX_SETS && (
          <label htmlFor={selectId} className="flex items-center gap-2">
            Add
            <select
              id={selectId}
              aria-label="Add a highlight set"
              value=""
              onChange={(e) => {
                if (e.target.value) onChange([...value, e.target.value]);
              }}
              className={FIELD}
            >
              <option value="">Choose a set</option>
              {left.map((s) => (
                <option key={s.id} value={s.id}>
                  {s.name}
                </option>
              ))}
            </select>
          </label>
        )}
      </div>
    </details>
  );
}

/** Most startup snippets a host runs, as the backend allows. */
const MAX_STARTUP = 8;

/** The snippets typed into each new shell on the host, in order. */
export function StartupFields({
  value,
  snippets,
  onChange,
}: {
  value: readonly string[];
  snippets: readonly SnippetView[];
  onChange: (value: readonly string[]) => void;
}) {
  const selectId = useId();
  const byId = new Map(snippets.map((s) => [s.id, s]));
  const left = snippets.filter((s) => !value.includes(s.id));
  return (
    <fieldset className="flex flex-col gap-1 rounded border border-current/15 p-2">
      <legend className="px-1">Startup snippets</legend>
      {value.length === 0 && (
        <p className="opacity-60">Each new shell on this host can start by running snippets.</p>
      )}
      <ol aria-label="Startup snippets" className="flex flex-col gap-1">
        {value.map((id, i) => {
          const name = byId.get(id)?.name ?? `${id} (deleted)`;
          return (
            <li key={id} className="flex items-center gap-2">
              <span className="w-5 text-right opacity-60">{i + 1}.</span>
              <span className="min-w-0 flex-1 truncate">{name}</span>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                aria-label={`Run ${name} earlier`}
                disabled={i === 0}
                onClick={() => {
                  const next = [...value];
                  [next[i - 1], next[i]] = [id, value[i - 1] ?? id];
                  onChange(next);
                }}
              >
                ↑
              </button>
              <button
                type="button"
                className="btn btn-ghost btn-xs"
                aria-label={`Remove ${name}`}
                onClick={() => onChange(value.filter((other) => other !== id))}
              >
                ×
              </button>
            </li>
          );
        })}
      </ol>
      {left.length > 0 && value.length < MAX_STARTUP && (
        <label htmlFor={selectId} className="flex items-center gap-2">
          Add
          <select
            id={selectId}
            value=""
            onChange={(e) => {
              if (e.target.value) onChange([...value, e.target.value]);
            }}
            className={FIELD}
          >
            <option value="">Choose a snippet</option>
            {left.map((s) => (
              <option key={s.id} value={s.id}>
                {s.folder ? `${s.folder} / ${s.name}` : s.name}
              </option>
            ))}
          </select>
        </label>
      )}
    </fieldset>
  );
}
