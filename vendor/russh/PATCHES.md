# Local patches to russh

Upstream: russh 0.65.4 from crates.io, checksum
`569d8c45e20c123af2fc5ecb4803fde0a98572449ba4c24ed97741d7b02fedf7`, built from
https://github.com/warp-tech/russh at `4977b1afba8802137ac93f3e2c8bf916c35f437c`
(`russh/`). The files are the published crate without `Cargo.toml.orig`,
`Cargo.lock` and `.cargo_vcs_info.json`. `LICENSE.txt` is the upstream
repository's license file at that commit.

The root `Cargo.toml` points `[patch.crates-io]` at this directory. Drop the
patch once upstream ships an equivalent API, and delete this directory.

## Patches

### Allow the unused decompression limit without `flate2`

File: `src/cipher/mod.rs`. Reason: the build of this repository.

`MAXIMUM_DECOMPRESSED_PACKET_LEN` is read only by code behind the `flate2`
feature, which `tauminus-ssh` leaves off. Cargo does not cap lints for a
path dependency, so CI's `RUSTFLAGS=-D warnings` turns the `dead_code`
warning into an error. One `cfg_attr` allows it when `flate2` is off.
