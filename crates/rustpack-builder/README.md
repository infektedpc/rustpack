# rustpack-builder

Builds a Rust app from source inside the sandbox. Enforces, before
any compiler runs: `Cargo.lock` exists; every registry dependency
has a checksum and matches the cached `.crate`; the pinned
toolchain is an installed rustpack runtime (`RUSTUP_TOOLCHAIN` is
set from the pin). Runs `cargo build --locked --release`
(`--offline` when the cache is complete) with read-only
`CARGO_HOME`/`RUSTUP_HOME` binds and a writable
`CARGO_TARGET_DIR`, then records the binary's sha256.
