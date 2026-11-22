# rustpack-registry

crates.io is the remote. Content-addressed `.crate` store keyed by
sha256, `Cargo.lock` parsed directly (no `cargo metadata`), every
registry dependency's checksum verified against the stored `.crate`
before any build. Downloads are offline-first (cached `.crate`
never touches the network) and use `curl` against
`static.crates.io` when a download is actually needed.
