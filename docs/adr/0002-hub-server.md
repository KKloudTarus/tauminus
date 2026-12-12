# ADR 0002: Self-hosted Hub for team features

- Status: accepted, amended by ADR 0039 (optional hosted services)
- Date: 2026-10-21

## Context

Teams need shared vaults with roles, access revocation, SSO, SCIM, shared
session logs, audit logs, and live terminal sharing. These features need a
central authority. Tauminus is local-first and asks for no account.

Personal sync works without a server. An encrypted blob in a git repo, an S3
bucket, or a synced folder is enough for one person on several devices.

Team features do not work that way:

- Revocation needs an authority that stops serving new keys to a removed member
  and rotates vault keys.
- SSO and SCIM need a server that the identity provider calls.
- Live sharing needs a relay both peers can reach.
- An audit log needs a writer that members cannot edit.

## Decision

Build Tauminus Hub: a self-hosted server, GPL-3.0-or-later, written in Rust,
shipped as one binary plus Postgres and as a Docker image. The Tauminus
project does not run a hosted Hub in the first releases.

The local Hub operator uses the synchronous Rust PostgreSQL client to bind
parameters, observe row locks and commit each membership change atomically.
It replaces a shell dependency on the external PostgreSQL client and a
separate connection or transaction implementation. The Hub pins
`postgres` to 0.19.15. The crate is dual-licensed under MIT or Apache-2.0,
both allowed by `deny.toml`. The rust-postgres maintainers published this
version on 3 December 2026. The upstream repository was active on 5 December
2026. [Crate release](https://crates.io/crates/postgres/0.19.15) ?
[Upstream repository](https://github.com/rust-postgres/rust-postgres)

## Constraints

- The desktop app works fully without a Hub. Hub features are additive.
- Vault contents stay end-to-end encrypted. The Hub stores ciphertext and
  wrapped keys and cannot read secrets.
- Live sharing goes through the Hub relay end-to-end encrypted between peers.
- The client speaks OIDC. SAML terminates on the Hub.

## Member-facing API

The operator runs `tauminus-hub init-db`, imports a trusted signed membership
checkpoint with `accept-membership`, and starts `serve-members ADDRESS`.
The service uses TLS 1.3 with mandatory client certificates. Configure
`TAUMINUS_HUB_DEVICE_CA`, `TAUMINUS_HUB_SERVER_CERT` and `TAUMINUS_HUB_SERVER_KEY`
with PEM file paths. Configure the OAuth introspection URL, expected issuer,
audience and client credentials with `TAUMINUS_HUB_INTROSPECTION_URL`,
`TAUMINUS_HUB_ISSUER`, `TAUMINUS_HUB_AUDIENCE`, `TAUMINUS_HUB_CLIENT_ID`
and `TAUMINUS_HUB_CLIENT_SECRET`. The issuer uses platform trust by default.
`TAUMINUS_HUB_ISSUER_CA` selects a private issuer CA.

| Method and route | OAuth scope | Required team permission |
| --- | --- | --- |
| `POST /v1/team-logs/view` | `tauminus.logs.view` | View or view-and-export |
| `POST /v1/team-logs/export` | `tauminus.logs.export` | View-and-export |
| `POST /v1/team-logs/access` | `tauminus.logs.manage` | Current team administrator |
| `POST /v1/team-logs/access-audit` | `tauminus.logs.manage` | Current team administrator |

All four routes take a bearer token and JSON fields `vault`, `device` and
`binding` identifying the caller. View and export also take `version`.
The IDs, signature and version hash are hexadecimal.
`DeviceKeys::bind_hub_certificate(audience, vault, sha256_der_leaf)` signs the
device's TLS enrollment. A successful response contains the signed ciphertext
version as `application/octet-stream` on view or export. A denial has an empty body.

Log access starts with zero grants. An enrolled team administrator can use
`/v1/team-logs/access` before anyone can read a recording. Include the
recipient's enrolled device ID in `target_device` and set `grant` to
`view`, `view_and_export`, or `none`. This replaces that device's grant for
the vault's team logs. Use `view` to remove export rights or `none` to
revoke both rights. A committed change returns an empty HTTP 204 response.

Each effective permission change writes an audit event in the same vault
transaction. Retrying the current grant adds no event. A current administrator
can search the history through `/v1/team-logs/access-audit`, including after
revoking the grant or removing the target device. Optional `target_device`
selects one device. Optional `after` is an exclusive ordinal, initially zero.
Each page returns up to 100 JSON objects in ascending vault-local order.
Each object contains `ordinal`, `membership_sequence`, `actor_device`,
`target_device` and `resulting_grant`. The actor is the authenticated device
at that signed membership sequence. The audit stores opaque device IDs and
the permission value. Recording bytes, keys, account labels and tokens are
excluded. Upgraded vaults begin recording events with their next change.

Member-facing handlers enter through `member_auth::with_verified_member`.
Each request introspects the token, checks its route scope and binds its
subject and TLS leaf to an enrolled device in that vault. The Hub indexes
public device cards on signed membership writes. `init-db` rebuilds the index
from verified history for existing vaults. The handler checks the current
signed checkpoint, ACL and token expiry inside the vault transaction before
returning data. The operator commands `audit-membership`, `init-db`,
`accept-membership`, `put-item`, `put-team-log`, `use-item` and `audit-vault`
retain their local operating-system trust boundary.

The member listener reuses the workspace's Hyper HTTP/1.1 and Tokio Rustls
stack for mTLS, Reqwest for HTTPS introspection, and ring for certificate
thumbprints. These dependencies are already pinned in the workspace lockfile.

## Consequences

- Teams need to operate a service. Small teams can use git or S3 sync with
  shared keys and skip the Hub, without revocation.
- The Hub is a second product with its own threat model, tests, and security
  review before v1.0 ships.
- A hosted Hub can come later without changing the protocol.
