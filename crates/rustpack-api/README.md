# rustpack-api

The stable public Rust API for rustpack. Everything a GUI (or any
other embedding) needs, in one place — the `rustpack` CLI itself is a
thin wrapper over this crate, so the two cannot drift apart.

```rust
use rustpack_api::{Api, InstallOptions, InstallSource, SearchSort};

let api = Api::from_env()?;

// Search crates.io.
let hits = api.search_crates("cowsay", SearchSort::Relevance, 5)?;
for c in &hits {
    println!("{} {} — {}", c.name, c.newest_version,
        c.description.as_deref().unwrap_or(""));
}

// Crate detail: description, versions, license, links, dependency count.
let detail = api.crate_detail("cowsay")?;
println!("{} has {} normal dependencies", detail.name, detail.dependency_count);

// Install from crates.io (checksum-verified against the API record).
let outcome = api.install(
    &InstallSource::CrateName { name: "cowsay".into(), version: "0.14.0".into() },
    &InstallOptions::default(),
)?;
println!("installed {} {}", outcome.app_id, outcome.version);

// Run it: spawn, track the PID, close it.
let mut running = api.spawn_app(&outcome.app_id, &["moo".to_string()], false)?;
println!("running as pid {}", running.pid());
let done = running.wait()?;
println!("exit code: {:?}", done.exit_code);

// Permissions round-trip (validated on set).
let mut perms = api.get_permissions(&outcome.app_id)?;
perms.network = rustpack_core::NetworkPermission::Full;
api.set_permissions(&outcome.app_id, perms)?;

// Installed apps and toolchains.
let apps = api.list_installed();
let runtimes = api.list_toolchains();
# Ok::<(), String>(())
```

## Versioning

Every JSON value this crate produces carries `"api_version": 1`
(`rustpack_api::API_VERSION`). The exact JSON contract for `search`,
`info`, `list` and `toolchain list` is documented in the top-level
README.

## What lives here vs. the other crates

`rustpack-api` orchestrates; it does not reimplement. Downloads and
checksums come from `rustpack-registry`, installed apps from
`rustpack-store`, sandboxed builds from `rustpack-builder`, running
from `rustpack-sandbox`, manifests and permissions from
`rustpack-core`.
