# Relay release check for 31-R6

Run this check on every release of `tauminus-relay` ([#989](https://github.com/KKloudTarus/tauminus/issues/989),
[ADR 0039](adr/0039-hosted-services.md)). It exercises the release executable
from a second network stack. Keep the receipt with the release.

## What the relay can see

```text
device  <=========== mutually authenticated TLS 1.3 ===========>  host
            TCP to relay  -->  tauminus-relay  -->  fixed TCP upstream
```

Run `tauminus-relay LISTEN_IP:PORT HOST_IP:PORT` with an upstream that requires
end-to-end TLS. The operator sets both addresses. Clients cannot choose a
destination. The relay accepts up to 32 streams, allows 10 seconds to reach
the host and ends each stream after one hour. Endpoints must authenticate
one another. A plaintext service behind this TCP forwarder would expose its
traffic. Keep TLS termination and private keys at the endpoints.

The relay has no database, spool, key store or application-level cache.
It copies bytes through bounded in-memory buffers. TCP addresses, timing,
lengths and TLS handshake metadata can be visible. The only log level emits
the bound address on stdout and fixed status words on stderr. A completed
copy produces `RELAYED`, including when an endpoint rejected a request.
Only the endpoints can confirm application delivery.

## Procedure

Use two machines or distinct network namespaces on an isolated network.
Use Python 3.10+ with TLS 1.3 and the same checkout on both machines.
The [public watch fixtures](../crates/tauminus-runtime/src/watch/tests/identities.rs) are for
synthetic data only. Never install them as trusted production identities.

1. Record the revision with `git rev-parse HEAD`. From the repository root,
   build the release artifact and check the real watch client and host
   through the relay. The Rust test uses loopback to verify the host still
   refuses an ungranted tablet and disconnects a revoked phone. The Python
   tests check that leaked markers, missing receipts, unexpected output and
   stored records fail the audit.

   ```sh
   cargo build --locked --release -p tauminus-runtime --bin tauminus-relay
   cargo test --locked -p tauminus-runtime --test relay
   python3 -B ci/relay_canary_test.py
   ```

2. On the relay machine, set `RELAY_IP` to its private test interface IPv4
   address. Use a fresh evidence directory outside the checkout. Point the
   check at the exact release binary if the artifact is built elsewhere.

   ```sh
   python3 -B ci/relay_canary.py audit target/release/tauminus-relay "$RELAY_IP" /tmp/relay-evidence
   ```

3. On the second machine, run the printed `device` command within 120 seconds.
   The phone fixture sends a unique vault marker. The host fixture checks it
   and sends separate terminal and agent transcript markers. The device must
   match both before acknowledging. These are synthetic application bytes
   over mutual TLS. No vault or agent account is required.
4. Save both command outputs, the binary SHA-256, and the original
   `stdout` and `stderr` files. The audit checks both byte streams at the
   host's TLS boundary, including markers split across reads. It inspects
   the relay's working, home, temporary and XDG data/state directory
   (`state/`) after delivery and again after process exit. Any entry fails
   this stateless relay. The two logs must contain exactly the readiness
   line and one completion event. A missing receipt fails even with no leaks.
5. Repeat for each deployment configuration. Separately inspect any service
   manager logs, persistent volumes and external log sinks in that deployment.
   A pass covers the tested executable and observed destinations only. It
   cannot establish retention by an uninspected hosting provider.

## Observations on 2026-12-19

The Windows device connected over the virtual network to a Linux x86-64
musl WSL guest. The relay bound its Ethernet interface on port 44653.
The synthetic host listened on a private loopback port in the guest.
The release build used Rust 1.99.1 on base `2bdd7a13` with the relay in
this change. The source and executable digests identify the exact build.

| Observation | Result |
| --- | --- |
| Relay source SHA-256 | `eb0a0236d7524395edc37d51d352cee0b5b0ed43a6f4c596ea1b43d67e6447ca` |
| Release executable SHA-256 | `85f7940d5dc1b358281311698b0032c8c2ea4657b7f52f7a67bffa518f11da25` |
| Endpoint delivery | Vault, terminal and transcript markers all matched |
| Upstream / downstream including TLS handshake | 2,469 / 3,579 bytes, zero plaintext marker matches |
| Retained records before and after exit | 0 / 0 |
| Production stdout | One `LISTENING` line, SHA-256 `df392a2517f26f7e171477de8ef7b93e97cbae42ae0680ff242793c75f37eada` |
| Production stderr | One `RELAYED` line, SHA-256 `1eacceb4a21789261bf90cb50a492248218826b12a0798b71b89418ff0c07f72` |
| Plaintext marker matches in either log | 0 |

This is a fixed-upstream deployment. NAT traversal, pairing and session
takeover remain in [#987](https://github.com/KKloudTarus/tauminus/issues/987).
The Hub has a separate deployment check in [#995](https://github.com/KKloudTarus/tauminus/issues/995).
