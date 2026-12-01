# rustpack — a Flatpak-like app runtime for Linux, specific to Rust

Flatpak's shape, Rust's substance. Instead of OCI images and a system
runtime, rustpack treats **the Rust toolchain as the runtime** and
**crates.io as the remote**:

| Flatpak concept | rustpack equivalent |
|---|---|
| Runtime (`org.freedesktop.Platform`) | Toolchain runtime ref, e.g. `stable-1.99.1` — a registered local rustc + components |
| Runtime extension | An installed **target triple** (`x86_64-unknown-linux-gnu`, `aarch64-…`) recorded in `runtime.json` |
| Remote / OSTree repo | **crates.io** — `.crate` files cached content-addressed by sha256 |
| App ref `id/arch/branch` | `org.example.Hello/x86_64-unknown-linux-gnu/stable` |
| Bundle (`.flatpak`) | `.rpk` bundle — tar.gz with `manifest.toml` + `files/` + `metadata.json` (sha256 per file, verified on install) |
| Bubblewrap sandbox | Real Linux namespaces via `unshare` (`--user --map-root-user --mount --pid --fork --uts --ipc`, `--net` when network is off) |
| Portals (D-Bus) | JSON-lines portals over a Unix socket — no D-Bus dependency |

## Rust-specific features

- **Toolchain-as-runtime.** `rustpack toolchain add 1.99.1` detects the
  local rustc, records its version, installed components (`rustc`,
  `cargo`, `clippy`, `rustfmt`, `rust-src`) and installed target
  triples, and stores it as runtime `stable-1.99.1`. Apps pin a
  toolchain in `flatpack.toml`; the builder sets `RUSTUP_TOOLCHAIN`
  from the pin and **refuses to build** if that runtime is not
  installed.
- **crates.io as the remote.** `.crate` files are stored
  content-addressed (`<store>/registry/<name>/<version>.crate`, keyed
  by sha256). Installs are **offline-first**: if the `.crate` is
  already cached, no network is touched.
- **Cargo.lock-verified reproducible builds.** The builder refuses to
  build when `Cargo.lock` is missing, when a dependency has no
  checksum, or when a stored `.crate` hash differs from the lockfile
  checksum. No lockfile, no build.
- **`flatpack.toml` + `Cargo.toml` must agree.** Name, version, edition
  and the `[[bin]]` target must match between the two manifests, or
  install fails.
- **Target triples as runtime extensions.** `rustpack toolchain add`
  lists installed targets; cross-target apps pin theirs in the
  manifest and the ref carries it.
- **Network permission `crates-io-only`.** The middle ground between
  `none` (fresh network namespace, loopback down) and `full`: the
  network stays up, but the registry portal only allows
  `index.crates.io`, `static.crates.io` and `crates.io`, and builds
  run with `CARGO_NET_OFFLINE=true` when the cache is complete.
- **Sandboxed builds.** `cargo build --locked --release` runs inside
  the namespace sandbox with `CARGO_HOME`/`RUSTUP_HOME` bound
  read-only, a writable `CARGO_TARGET_DIR` bind, a fresh tmpfs `/tmp`,
  and the real `$HOME` hidden behind a tmpfs. `--no-sandbox` exists
  but is explicit and prints a warning — never silent.
- **Registry portal.** Sandboxed apps ask the host (JSON-lines over a
  Unix socket) to open files or reach registry hosts; the host checks
  the request against the app's own permissions and answers
  allow/deny. Path traversal (`..`) is normalized away before the
  check.

## Layout

```text
rustpack/
  Cargo.toml                    # workspace (Rust 1.99.1, see rust-toolchain.toml)
  crates/
    rustpack-core/              # refs, app-id validation, flatpack.toml + Cargo.toml, permissions, sha256
    rustpack-registry/          # .crate store, Cargo.lock parsing + checksum verification, crates.io download
    rustpack-store/             # ~/.local/share/rustpack: runtimes/, apps/ (current -> versions/x), registry/, cache/
    rustpack-sandbox/           # unshare argv + setup script, namespaces_available(), scrubbed env, run
    rustpack-portal/            # file-open / registry / env portals, Unix-socket server + client
    rustpack-builder/           # lockfile verification, toolchain pin enforcement, sandboxed cargo build
    rustpack-api/               # stable public Rust API (search, detail, install, run, permissions) — the CLI wraps this
    rustpack-cli/               # the `rustpack` binary (clap) + end-to-end test
  examples/hello-rustpack/      # demo app proving install -> sandboxed run
```

Store layout on disk (`$XDG_DATA_HOME/rustpack`, else
`~/.local/share/rustpack`):

```text
runtimes/stable-1.99.1/runtime.json
apps/org.example.Hello/
  versions/0.1.0/bin/hello-rustpack
  versions/0.1.0/flatpack.toml
  versions/0.1.0/metadata.json      # binary sha256, toolchain, target
  current -> versions/0.1.0
registry/<name>/<version>.crate
cache/                              # build/run scratch (not /tmp)
```

## Usage (on Joel's Debian box)

```sh
export PATH="$HOME/.cargo/bin:$PATH"   # cargo/rustc live here, not on the default PATH
cd ~/workspace/rustpack

cargo test --offline                 # full suite (unit + end-to-end CLI test)
cargo build --release                # binary: target/release/rustpack

# Demo, end to end:
./target/release/rustpack toolchain add 1.99.1
./target/release/rustpack install --offline examples/hello-rustpack
./target/release/rustpack run org.example.Hello
./target/release/rustpack list
./target/release/rustpack info org.example.Hello
```

More commands:

```sh
rustpack init my-app                 # scaffold Cargo.toml + Cargo.lock + flatpack.toml + src/main.rs
rustpack toolchain list              # registered runtimes
rustpack toolchain prune             # drop runtimes no installed app uses
rustpack install ./my-app            # from a source dir
rustpack install ./my-app-0.1.0.rpk  # from a bundle (hashes verified on unpack)
rustpack install serde@1.0.219       # from crates.io (downloads the .crate, synthesizes flatpack.toml)
rustpack install ./foo-1.0.0.crate   # from a .crate file
rustpack build-bundle ./my-app       # pack a dir into my-app-0.1.0.rpk
rustpack uninstall org.example.Hello
rustpack portal org.example.Hello    # serve that app's portals on a Unix socket
rustpack permissions get org.example.Hello            # show [permissions]
rustpack permissions get org.example.Hello --json     # machine-readable
rustpack permissions set org.example.Hello --json '{"api_version":1,"app_id":"org.example.Hello","network":"full","filesystem":[],"env":[],"devices":[],"registry":false}'
```

### The crate store: search and info

```sh
rustpack search cowsay                          # live crates.io search, relevance order
rustpack search serde --sort downloads --limit 5
rustpack search serde --sort recent --limit 5   # recent downloads
rustpack search --category command-line-utilities --sort downloads --limit 5
rustpack search "" --sort downloads --limit 5   # browse all crates
rustpack info cowsay                            # crate detail (not installed)
rustpack info org.example.Hello                 # installed app detail (installed wins)
```

`info` rule: when the argument is an installed app id, installed-app
detail is shown; otherwise the argument is looked up as a crate name
on crates.io. A name that is neither fails with a message saying both
lookups were tried.

`install <name@version>` downloads the `.crate` from crates.io,
verifies its sha256 against the checksum in the crates.io version
record for that version, unpacks it, verifies its `Cargo.lock` via
the existing registry+builder path, and builds it in the sandbox.
(`install <name@latest>` resolves to the newest stable version.)
Before the sandboxed build, `cargo fetch --locked` runs once on the
host to seed the cargo registry cache — the sandboxed build binds
`CARGO_HOME` read-only, so without that step a crate with real
dependencies could never fetch them.

### Machine-readable JSON (`--json`)

`search`, `info`, `list` and `toolchain list` all accept `--json`.
Every JSON document carries `"api_version": 1` (the version of this
contract; it only changes on a breaking change). Field types are
stable: strings are strings, counts are JSON numbers, missing
optional text is `null` (never `""`), missing lists are `[]`.

```jsonc
// rustpack search <q> --json
{"api_version": 1, "query": "cowsay", "sort": "relevance", "category": null,
 "results": [{"name": "cowsay", "description": "cowsay is a program…",
   "downloads": 12904, "recent_downloads": 2828,
   "newest_version": "0.14.0", "keywords": [],
   "license": "MIT", "categories": ["command-line-utilities"],
   "homepage": null, "documentation": null,
   "repository": "https://github.com/prabirshrestha/cowsay.rs"}]}
// The license/categories/homepage/documentation/repository fields
// are additive; `api_version` stays 1. In live traffic crates.io
// omits keywords/categories/license on *search* responses (they
// arrive as []/null) — the full label/link fields come from `info`.
// To browse by category use `rustpack search --category
// <slug>` (e.g. command-line-utilities); an empty query lists all
// crates, newest-first by the chosen sort.

// rustpack info <crate> --json  (crate not installed)
{"api_version": 1, "kind": "crate", "name": "cowsay",
 "description": "…", "downloads": 12904, "recent_downloads": 2828,
 "newest_version": "0.14.0", "homepage": null,
 "repository": "https://github.com/prabirshrestha/cowsay.rs",
 "documentation": null, "license": "MIT", "keywords": [],
 "categories": ["command-line-utilities"],
 "versions": [{"version": "0.14.0", "downloads": 6504, "yanked": false,
   "license": "MIT", "checksum": "a28d8b86…",
   "created_at": "2024-01-02T03:04:05Z"}],
 "dependency_count": 2}   // normal (non-dev, non-build) deps of the newest version

// rustpack info <installed-app> --json
{"api_version": 1, "kind": "installed_app", "app_id": "org.example.Hello",
 "name": "hello-rustpack", "version": "0.1.0",
 "ref": "org.example.Hello/x86_64-unknown-linux-gnu/stable",
 "toolchain": "stable-1.99.1", "binary": "hello-rustpack",
 "binary_sha256": "867f71a0…", "installed_at_unix": 1795302416,
 "network": "none", "filesystem": [], "env": ["RUSTPACK_APP_ID"],
 "devices": [], "registry": false}

// rustpack list --json
{"api_version": 1,
 "apps": [{"app_id": "…", "name": "…", "version": "…",
   "toolchain": "…", "target": "…", "branch": "stable",
   "binary_name": "…", "binary_sha256": "…", "installed_at_unix": 0}],
 "runtimes": [{"toolchain": "…", "rustc_version": "…",
   "components": [], "targets": []}]}

// rustpack toolchain list --json
{"api_version": 1,
 "runtimes": [{"toolchain": "…", "rustc_version": "…",
   "components": [], "targets": []}]}

// rustpack permissions get <app-id> --json
{"api_version": 1, "app_id": "org.example.Hello",
 "network": "none", "filesystem": [], "env": ["RUSTPACK_APP_ID"],
 "devices": [], "registry": false}
// `permissions set` takes exactly this document back (same shape).
// Network is kebab-case ("crates-io-only"); filesystem access is
// "read"/"write". Invalid values are refused and nothing is written.
```

### `rustpack-api`: the public Rust API

The CLI is a thin wrapper over `rustpack-api` (`crates/rustpack-api/`,
`API_VERSION = 1`); a GUI embeds the same crate instead of shelling
out. It reuses the existing crates for the real work (registry for
downloads/checksums, store for installed apps, builder for sandboxed
builds, sandbox for running, core for manifests/permissions).

> **CrateStore (the desktop GUI) uses the CLI, not this crate
> directly.** `~/workspace/rustpack-cratestore/` is a thin frontend
> over `rustpack search/info/list/permissions --json` plus
> `install/run/uninstall` — no `rustpack-api` path dependency, no
> direct store reads, no direct `flatpack.toml` edits. The CLI is
> the contract; the API crate is the implementation behind it. If a
> CLI operation ever proves unworkable for the GUI, that operation —
> and only that operation — may use `rustpack-api` directly, and the
> reason must be written down in the CrateStore README.

```rust
use rustpack_api::{Api, InstallOptions, InstallSource, SearchSort};

let api = Api::from_env()?;
let hits = api.search_crates("cowsay", SearchSort::Relevance, 5)?;
let detail = api.crate_detail("cowsay")?;          // description, versions, license, links, dependency_count
let outcome = api.install(
    &InstallSource::CrateName { name: "cowsay".into(), version: "0.14.0".into() },
    &InstallOptions::default(),
)?;
let mut running = api.spawn_app(&outcome.app_id, &["moo".into()], false)?;
println!("pid {}", running.pid());
let done = running.wait()?;                          // or running.close() to terminate it
let mut perms = api.get_permissions(&outcome.app_id)?;
perms.network = rustpack_core::NetworkPermission::None;
api.set_permissions(&outcome.app_id, perms)?;        // validated; bad paths/env names are refused
let apps = api.list_installed();
let runtimes = api.list_toolchains();
```

### Writing `flatpack.toml`

```toml
[app]
id = "org.example.Hello"        # reverse-DNS, >= 3 components; last may be capitalised
name = "hello-rustpack"
version = "0.1.0"
edition = "2021"
toolchain = "stable-1.99.1"     # must be registered: rustpack toolchain add 1.99.1
target = "x86_64-unknown-linux-gnu"
bin = "hello-rustpack"

[permissions]
network = "none"                # none | crates-io-only | full
filesystem = []                 # e.g. { path = "home", access = "read" }, { path = "~/docs", access = "write" }, { path = "host", access = "read" }
env = ["RUSTPACK_APP_ID"]       # env vars the app may see
devices = []                    # dri, input, sound, usb, ...
registry = false                # may the app read the local cargo registry cache?
```

## What was verified in the sandbox (2026-11-21)

- `cargo test --offline`: **66 tests pass** (12 core, 6 registry,
  4 store, 7 sandbox — including two tests that really run a program
  inside the namespace sandbox and check `uid_map` + network
  isolation — 6 portal, 7 builder, 19 rustpack-api, 2 live-gated API
  tests (skip offline), 2 end-to-end CLI tests that install and run
  the demo through the real binary (one covers the `permissions
  get/set` round-trip), 1 API doctest).
- `rustpack search --category <slug>` lists a crates.io category
  live (verified: `command-line-utilities` returns crossterm,
  inferno, …); an empty query lists all crates. The search endpoint
  omits keywords/categories/license per crate, so category browsing
  goes through `--category` and full label/link fields come from
  `info`. The two live crates.io tests
  (`crates/rustpack-api/tests/live.rs`) are gated on
  `RUSTPACK_LIVE_TESTS=1` and skip with a clear message otherwise,
  so the offline suite never touches the network.
- Real demo run: `toolchain add 1.99.1` registered
  `stable-1.99.1` (components cargo, clippy-driver, rust-src, rustc,
  rustfmt; target `x86_64-unknown-linux-gnu`); `install --offline`
  built the demo inside the sandbox and deployed it with sha256
  `867f71a0…c190`; `run org.example.Hello` printed
  `RUSTPACK_SANDBOX=1`, `uid_map: 0 0 1`, `sandbox: userns uid 0
  mapped = true`, `host home visible: false`.
- **Live crates.io install, run end to end (2026-11-21, this VM):**
  `rustpack search cowsay` returns cowsay 0.14.0 (12,904 downloads);
  `rustpack info cowsay` reports MIT, 2 normal dependencies
  (colored, structopt), repository
  `github.com/prabirshrestha/cowsay.rs`; `rustpack install
  cowsay@0.14.0` downloaded the `.crate`, verified its sha256
  against the crates.io version record
  (`a28d8b86…1619e9f3`), verified its `Cargo.lock`, built it in the
  sandbox and deployed `io.crates.cowsay` 0.14.0 with binary sha256
  `812ac8c6…7c`; `rustpack run io.crates.cowsay moo` printed the cow
  saying `moo` inside the sandbox.
- Sandbox primitives were probed directly first: `unshare -Urm`
  tmpfs mounts, `/usr` read-only remount, `/dev/shm` staging binds,
  and a fresh network namespace with no `eth0`.

## Limits (honest ones)

- The sandbox uses `unshare`, not bubblewrap/seccomp: there is no
  syscall filter, and `crates-io-only` filtering is enforced at the
  portal + `CARGO_NET_OFFLINE` level, not by packet filtering — an app
  with network up could reach other hosts directly if it tried; the
  portal only gates what the app asks the host to do.
- Cross-compiling needs the target installed (`rustup target add …`)
  and the manifest's `target` pin; the builder does not install
  toolchains itself — it only registers what is already on disk.
- `.crate` installs synthesize a manifest (`io.crates.<name>`,
  network `crates-io-only`); a crate's own `flatpack.toml`, if it
  ever ships one, wins.
- The demo has no dependencies, so the offline lockfile path is
  exercised by the demo while the real-dependency path is exercised
  by the live `cowsay` install (2 direct deps, 26 lockfile packages).
  A crate whose dependencies cannot be fetched (offline machine, or
  a yanked lockfile version) fails the install with a clear error
  instead of building something unverifiable.
