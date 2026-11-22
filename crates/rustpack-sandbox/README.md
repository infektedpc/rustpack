# rustpack-sandbox

Real Linux namespace sandboxing via the `unshare` binary:
`--user --map-root-user --mount --pid --fork --uts --ipc`, plus
`--net` when network is off. A setup script bind-mounts the app
read-only and `CARGO_HOME`/`RUSTUP_HOME` read-only into a
`/dev/shm/rustpack-<stage>` staging root, mounts a fresh tmpfs over
`/tmp`, hides the real `$HOME` unless permitted, and remounts
`/usr` read-only. Env is scrubbed to an allowlist.
`namespaces_available()` really runs `unshare -Urm true`.
`--no-sandbox` fallback is explicit and warns, never silent.
