# rustpack-portal

Host-mediated portals for sandboxed apps: JSON-lines over a Unix
socket (no D-Bus). `file-open` (host checks the path against the
app's filesystem permissions, `..` normalized away first),
`registry` (only the crates.io hosts when network is
`crates-io-only`), `env` (allowlisted vars only). Library +
socket server + client.
