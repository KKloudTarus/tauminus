// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

import { useEffect, useState } from "react";
import type { IdentityView, HostView } from "@/ipc/index.ts";
import { messageOf } from "@/features/hosts/hosts-store.ts";
import { managerName } from "./references.ts";
import { PublicKey, type KeyTools } from "./PublicKey.tsx";
import type { VaultStore } from "./vault-store.ts";

export function keyType(identity: IdentityView) {
  if (identity.certificateValidity) return "SSH certificate";
  return (
    identity.publicKey?.split(" ")[0] ??
    (identity.hasKey ? "SSH key" : identity.hasPassword ? "Password" : "Username")
  );
}

function assigned(host: HostView, tools: KeyTools): string | undefined {
  if (host.settings.identity) return host.settings.identity;
  const seen = new Set<string>();
  let id = host.group;
  while (id && !seen.has(id)) {
    seen.add(id);
    const group = tools.groups.find((candidate) => candidate.id === id);
    if (group?.settings.identity) return group.settings.identity;
    id = group?.parent ?? null;
  }
  return tools.shell.settings.connectionIdentity(host.id);
}

export function usedBy(identity: string, tools: KeyTools) {
  return tools.hosts
    .filter((host) => host.protocol !== "telnet" && assigned(host, tools) === identity)
    .map((host) => host.label);
}

export function Fingerprint({ line, short = false }: { line: string | null; short?: boolean }) {
  const [result, setResult] = useState<{ line: string; fp: string }>();
  useEffect(() => {
    let current = true;
    async function readFingerprint(value: string) {
      const encoded = value.trim().split(/\s+/)[1];
      if (!encoded) return;
      const bytes = Uint8Array.from(atob(encoded), (c) => c.charCodeAt(0));
      const digest = await crypto.subtle.digest("SHA-256", bytes);
      const fp =
        "SHA256:" + btoa(String.fromCharCode(...new Uint8Array(digest))).replace(/=+$/, "");
      if (current) setResult({ line: value, fp });
    }
    if (line) void readFingerprint(line).catch(() => {});
    return () => {
      current = false;
    };
  }, [line]);
  return result && result.line === line
    ? short
      ? result.fp.slice(0, 19) + "..."
      : result.fp
    : "Unavailable";
}

function validity(seconds: string): string {
  if (seconds === "18446744073709551615") return "No expiry";
  const date = new Date(Number(seconds) * 1000);
  return Number.isFinite(date.getTime()) ? date.toLocaleString() : seconds + " seconds after epoch";
}

export function IdentityDetails({
  identity,
  tools,
  store,
  onBack,
  onEdit,
}: {
  identity: IdentityView;
  tools: KeyTools;
  store: VaultStore;
  onBack: () => void;
  onEdit: () => void;
}) {
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const names = usedBy(identity.id, tools);
  const host = tools.host;
  const run = async (action: () => Promise<void>) => {
    setBusy(true);
    setMessage("");
    try {
      await action();
    } catch (error) {
      setMessage(messageOf(error));
    } finally {
      setBusy(false);
    }
  };
  return (
    <article>
      <button className="btn" type="button" onClick={onBack}>
        Back to vaults
      </button>
      <h4>{identity.name}</h4>
      <dl>
        <dt>Type</dt>
        <dd>{keyType(identity)}</dd>
        <dt>Vault</dt>
        <dd>Personal vault</dd>
        <dt>Fingerprint</dt>
        <dd>
          <code>
            <Fingerprint line={identity.publicKey} />
          </code>
        </dd>
        <dt>Private key</dt>
        <dd>
          {identity.references.privateKey
            ? managerName(identity.references.privateKey.manager)
            : identity.hasKey
              ? "Stored in Personal vault"
              : "None stored"}
        </dd>
        {Object.entries(identity.references).map(
          ([slot, ref]) =>
            ref && (
              <div key={slot}>
                <dt>
                  {slot === "privateKey"
                    ? "Key"
                    : slot === "passphrase"
                      ? "Passphrase"
                      : "Password"}{" "}
                  source
                </dt>
                <dd>{managerName(ref.manager)}</dd>
              </div>
            ),
        )}
        {identity.certificateValidity && (
          <div>
            <dt>Certificate validity</dt>
            <dd>
              {validity(identity.certificateValidity[0])} to{" "}
              {validity(identity.certificateValidity[1])}
            </dd>
          </div>
        )}
        <dt>Used by</dt>
        <dd>{names.join(", ") || "No host yet"}</dd>
      </dl>
      {identity.publicKey && (
        <PublicKey store={store} identity={identity} publicKey={identity.publicKey} tools={tools} />
      )}
      <div className="flex flex-wrap gap-2">
        <button type="button" className="btn" onClick={onEdit}>
          Rename or edit
        </button>
        {host && host.protocol !== "telnet" && (
          <button
            type="button"
            className="btn"
            disabled={busy || assigned(host, tools) === identity.id}
            onClick={() =>
              void run(async () => {
                await tools.shell.hosts.saveHost({
                  id: host.id,
                  label: host.label,
                  address: host.address,
                  group: host.group,
                  tags: host.tags,
                  protocol: host.protocol,
                  settings: { ...host.settings, identity: identity.id },
                });
                setMessage(host.label + " now uses " + identity.name);
              })
            }
          >
            Use for {host.label}
          </button>
        )}
        {!confirm && (
          <button type="button" className="btn btn-danger" onClick={() => setConfirm(true)}>
            Delete
          </button>
        )}
      </div>
      {confirm && (
        <fieldset aria-label="Delete identity">
          <p>
            Delete {identity.name}?{" "}
            {names.length
              ? "Hosts using this identity: " + names.join(", ")
              : "No host uses this identity."}
          </p>
          <button type="button" className="btn" disabled={busy} onClick={() => setConfirm(false)}>
            Cancel
          </button>
          <button
            type="button"
            className="btn btn-danger"
            disabled={busy}
            onClick={() =>
              void run(async () => {
                await store.deleteIdentity(identity.id);
                onBack();
              })
            }
          >
            Confirm delete
          </button>
        </fieldset>
      )}
      <output>{message}</output>
    </article>
  );
}
