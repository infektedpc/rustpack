# rustpack-core

Core types: reverse-DNS refs (`app-id/target-triple/branch`),
toolchain refs (`stable-1.99.1`), reverse-DNS app-id validation,
`rustpack.toml` + `Cargo.toml` parsing (the two must agree on
name/version/edition/bin), the permissions model
(filesystem/network/env/devices/registry), sha256 helpers, and
tool lookup (`cargo`/`rustc` via PATH then `~/.cargo/bin`).
