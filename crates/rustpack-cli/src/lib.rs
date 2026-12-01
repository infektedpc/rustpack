//! The `rustpack` command line: init / toolchain / search / info /
//! install / run / list / uninstall / build-bundle / portal /
//! permissions.
//!
//! This crate is a thin wrapper over `rustpack-api`: every command
//! calls the matching `Api` method and only formats the result for
//! the terminal (human-readable tables by default, `--json` for
//! machine-readable output). No install/run/search logic lives here,
//! so the CLI and the API cannot drift apart.
//!
//! `info` rule: when the argument is an installed app id, installed
//! app detail is shown; otherwise the argument is looked up as a
//! crate name on crates.io.

use clap::{Parser, Subcommand};
use rustpack_api::{
    Api, InfoResult, InstallOptions, InstallSource, SearchSort,
};
use rustpack_core::{home_dir, Permissions};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "rustpack", version, about = "A Flatpak-like app runtime for Linux, specific to Rust")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Scaffold a new Rust app (Cargo.toml + Cargo.lock + flatpack.toml + src/main.rs).
    Init {
        dir: PathBuf,
        /// Reverse-DNS app id, e.g. org.example.Hello (default: org.example.<dir-name>).
        #[arg(long)]
        id: Option<String>,
    },
    /// Manage toolchain runtimes.
    Toolchain {
        #[command(subcommand)]
        cmd: ToolchainCmd,
    },
    /// Search crates.io for crates.
    Search {
        /// Free-text query; empty (or omitted with --category) lists
        /// all crates, newest-first by the chosen sort.
        #[arg(default_value = "")]
        query: String,
        /// Sort order: downloads, recent, or relevance (default).
        #[arg(long, default_value = "relevance")]
        sort: String,
        /// Maximum results (1-100, default 10).
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Only crates in this crates.io category slug
        /// (e.g. command-line-utilities). The search endpoint does
        /// not return per-crate categories, so this is how a client
        /// browses by category.
        #[arg(long)]
        category: Option<String>,
        /// Print machine-readable JSON (see README for the schema).
        #[arg(long)]
        json: bool,
    },
    /// Install an app from a directory, a .rpk bundle, a .crate file, or name@version.
    Install {
        source: String,
        #[arg(long)]
        offline: bool,
        /// Build without the sandbox (prints a warning; never silent).
        #[arg(long)]
        no_sandbox: bool,
    },
    /// Run an installed app inside its sandbox.
    Run {
        app_id: String,
        /// Arguments passed to the app.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
        #[arg(long)]
        no_sandbox: bool,
    },
    /// List installed apps and runtimes.
    List {
        /// Print machine-readable JSON (see README for the schema).
        #[arg(long)]
        json: bool,
    },
    /// Show details for one installed app, or for a crate on crates.io
    /// when the argument is not an installed app id.
    Info {
        app_id: String,
        /// Print machine-readable JSON (see README for the schema).
        #[arg(long)]
        json: bool,
    },
    /// Remove an installed app.
    Uninstall { app_id: String },
    /// Read or change an installed app's permissions.
    Permissions {
        #[command(subcommand)]
        cmd: PermissionsCmd,
    },
    /// Pack an app dir into a .rpk bundle (tar.gz with hashes).
    BuildBundle {
        app_dir: PathBuf,
        /// Output path (default: <name>-<version>.rpk in the current dir).
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Serve portals for an app on a Unix socket (JSON-lines, no D-Bus).
    Portal {
        app_id: String,
        /// Socket path (default: $XDG_RUNTIME_DIR/rustpack-<app-id>.sock).
        #[arg(long)]
        socket: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ToolchainCmd {
    /// Register the locally installed rustc as a runtime ref.
    Add {
        /// e.g. 1.99.1, stable-1.99.1, or `stable` for the current one.
        version: Option<String>,
    },
    /// List registered toolchain runtimes.
    List {
        /// Print machine-readable JSON (see README for the schema).
        #[arg(long)]
        json: bool,
    },
    /// Remove unreferenced runtimes (keeps the ones apps use).
    Prune,
}

/// Read or change an installed app's permissions. `get` prints the
/// app's `[permissions]` section; `set` takes the same JSON document
/// `get --json` prints (see README for the schema) and writes it back
/// after validation. A GUI edits permissions through these two
/// commands instead of touching the store or `flatpack.toml` itself.
#[derive(Subcommand)]
enum PermissionsCmd {
    /// Show an installed app's permissions.
    Get {
        app_id: String,
        /// Print machine-readable JSON (see README for the schema).
        #[arg(long)]
        json: bool,
    },
    /// Replace an installed app's permissions from a JSON document
    /// (same shape as `permissions get --json`).
    Set {
        app_id: String,
        /// The permissions JSON document.
        #[arg(long)]
        json: String,
    },
}

pub fn run_cli() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli.cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("rustpack: error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn api() -> Result<Api, String> {
    Api::from_env()
}

fn dispatch(cmd: Cmd) -> Result<(), String> {
    match cmd {
        Cmd::Init { dir, id } => cmd_init(&dir, id.as_deref()),
        Cmd::Toolchain { cmd } => match cmd {
            ToolchainCmd::Add { version } => cmd_toolchain_add(version.as_deref()),
            ToolchainCmd::List { json } => cmd_toolchain_list(json),
            ToolchainCmd::Prune => cmd_toolchain_prune(),
        },
        Cmd::Search { query, sort, limit, category, json } => {
            cmd_search(&query, &sort, limit, category.as_deref(), json)
        }
        Cmd::Install { source, offline, no_sandbox } => cmd_install(&source, offline, no_sandbox),
        Cmd::Run { app_id, args, no_sandbox } => cmd_run(&app_id, &args, no_sandbox),
        Cmd::List { json } => cmd_list(json),
        Cmd::Info { app_id, json } => cmd_info(&app_id, json),
        Cmd::Uninstall { app_id } => cmd_uninstall(&app_id),
        Cmd::Permissions { cmd } => match cmd {
            PermissionsCmd::Get { app_id, json } => cmd_permissions_get(&app_id, json),
            PermissionsCmd::Set { app_id, json } => cmd_permissions_set(&app_id, &json),
        },
        Cmd::BuildBundle { app_dir, output } => cmd_build_bundle(&app_dir, output.as_deref()),
        Cmd::Portal { app_id, socket } => cmd_portal(&app_id, socket.as_deref()),
    }
}

// ---------------------------------------------------------------------------
// init
// ---------------------------------------------------------------------------

fn cmd_init(dir: &Path, id: Option<&str>) -> Result<(), String> {
    let app_id = api()?.init_app(dir, id)?;
    println!("initialized {app_id} in {}", dir.display());
    println!("  next: rustpack install {}", dir.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// toolchain
// ---------------------------------------------------------------------------

fn cmd_toolchain_add(version: Option<&str>) -> Result<(), String> {
    let runtime = api()?.register_toolchain(version)?;
    println!("registered runtime {}", runtime.toolchain);
    println!("  rustc: {}", runtime.rustc_version);
    println!("  components: {}", runtime.components.join(", "));
    println!("  targets: {}", runtime.targets.join(", "));
    Ok(())
}

fn cmd_toolchain_list(json: bool) -> Result<(), String> {
    let a = api()?;
    let runtimes = a.list_toolchains();
    if json {
        println!("{}", serde_json::to_string_pretty(&rustpack_api::toolchains_json(&runtimes)).map_err(|e| e.to_string())?);
        return Ok(());
    }
    if runtimes.is_empty() {
        println!("no toolchain runtimes installed — run `rustpack toolchain add 1.99.1`");
        return Ok(());
    }
    for r in runtimes {
        println!("{}  ({})", r.toolchain, r.rustc_version);
        println!("    components: {}", r.components.join(", "));
        println!("    targets: {}", r.targets.join(", "));
    }
    Ok(())
}

fn cmd_toolchain_prune() -> Result<(), String> {
    let removed = api()?.prune_toolchains()?;
    if removed.is_empty() {
        println!("nothing to prune");
    } else {
        for r in removed {
            println!("pruned runtime {r}");
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

fn cmd_search(query: &str, sort: &str, limit: usize, category: Option<&str>, json: bool) -> Result<(), String> {
    let sort = SearchSort::parse(sort)?;
    let a = api()?;
    let results = match category {
        Some(cat) => a.search_crates_in_category(cat, sort, limit)?,
        None => a.search_crates(query, sort, limit)?,
    };
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rustpack_api::search_results_json(query, sort, category, &results))
                .map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if results.is_empty() {
        println!("no crates found for {query:?}");
        return Ok(());
    }
    println!("{:<30} {:<10} {:>10}  {}", "crate", "version", "downloads", "description");
    for c in &results {
        let desc = c.description.clone().unwrap_or_default();
        let desc = if desc.len() > 60 { format!("{}…", &desc[..60]) } else { desc };
        println!("{:<30} {:<10} {:>10}  {}", c.name, c.newest_version, c.downloads, desc);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// install
// ---------------------------------------------------------------------------

fn cmd_install(source: &str, offline: bool, no_sandbox: bool) -> Result<(), String> {
    let src = if source.ends_with(".rpk") {
        InstallSource::Bundle(PathBuf::from(source))
    } else if source.ends_with(".crate") {
        InstallSource::CrateFile(PathBuf::from(source))
    } else if Path::new(source).is_dir() {
        InstallSource::Dir(PathBuf::from(source))
    } else if let Some((name, version)) = source.split_once('@') {
        InstallSource::CrateName { name: name.to_string(), version: version.to_string() }
    } else {
        return Err(format!(
            "cannot install {source:?}: not a directory, .rpk bundle, .crate file, or name@version"
        ));
    };
    let opts = InstallOptions { offline, no_sandbox };
    let outcome = api()?.install(&src, &opts)?;
    println!("installed {} {}", outcome.app_id, outcome.version);
    println!("  binary: {}", outcome.binary_path.display());
    println!("  sha256: {}", outcome.binary_sha256);
    println!("  toolchain: {}", outcome.toolchain);
    println!("  run: rustpack run {}", outcome.app_id);
    Ok(())
}

// ---------------------------------------------------------------------------
// run / list / info / uninstall
// ---------------------------------------------------------------------------

fn cmd_run(app_id: &str, args: &[String], no_sandbox: bool) -> Result<(), String> {
    api()?.run_app(app_id, args, no_sandbox)?;
    Ok(())
}

fn cmd_list(json: bool) -> Result<(), String> {
    let a = api()?;
    let apps = a.list_installed();
    let runtimes = a.list_toolchains();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rustpack_api::installed_apps_json(&apps, &runtimes))
                .map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if apps.is_empty() {
        println!("no apps installed");
    } else {
        for app in &apps {
            println!("{}  {}  ({}/{}/{})", app.app_id, app.version, app.app_id, app.target, app.branch);
            println!("    binary sha256: {}", app.binary_sha256);
        }
    }
    if !runtimes.is_empty() {
        println!("runtimes:");
        for r in runtimes {
            println!("  {}  ({})", r.toolchain, r.rustc_version);
        }
    }
    Ok(())
}

fn cmd_info(arg: &str, json: bool) -> Result<(), String> {
    let result = api()?.info(arg)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&result.to_json()).map_err(|e| e.to_string())?);
        return Ok(());
    }
    match result {
        InfoResult::Installed { meta, manifest } => {
            let perms = manifest.permissions();
            println!("{} {}", meta.app_id, meta.version);
            println!("  name: {}", meta.name);
            println!("  ref: {}/{}/{}", meta.app_id, meta.target, meta.branch);
            println!("  toolchain: {}", meta.toolchain);
            println!("  binary: {}", meta.binary_name);
            println!("  binary sha256: {}", meta.binary_sha256);
            println!("  network: {:?}", perms.network);
            println!("  filesystem: {:?}", perms.filesystem);
            println!("  env allowlist: {:?}", perms.env);
            println!("  devices: {:?}", perms.devices);
            println!("  registry access: {}", perms.registry);
        }
        InfoResult::Crate(detail) => {
            println!("{} {}", detail.name, detail.newest_version);
            if let Some(d) = &detail.description {
                println!("  {d}");
            }
            println!("  downloads: {} (recent: {})", detail.downloads, detail.recent_downloads);
            if let Some(l) = &detail.license {
                println!("  license: {l}");
            }
            if let Some(u) = &detail.homepage {
                println!("  homepage: {u}");
            }
            if let Some(u) = &detail.repository {
                println!("  repository: {u}");
            }
            if let Some(u) = &detail.documentation {
                println!("  documentation: {u}");
            }
            println!("  dependencies (normal): {}", detail.dependency_count);
            if !detail.keywords.is_empty() {
                println!("  keywords: {}", detail.keywords.join(", "));
            }
            let versions: Vec<&str> =
                detail.versions.iter().take(5).map(|v| v.version.as_str()).collect();
            if !versions.is_empty() {
                println!("  recent versions: {}", versions.join(", "));
            }
        }
    }
    Ok(())
}

fn cmd_uninstall(app_id: &str) -> Result<(), String> {
    api()?.uninstall_app(app_id)?;
    println!("uninstalled {app_id}");
    Ok(())
}

// ---------------------------------------------------------------------------
// permissions
// ---------------------------------------------------------------------------

fn cmd_permissions_get(app_id: &str, json: bool) -> Result<(), String> {
    let a = api()?;
    let perms = a.get_permissions(app_id)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&rustpack_api::permissions_json(app_id, &perms))
                .map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    println!("{app_id} permissions:");
    let network = match perms.network {
        rustpack_core::NetworkPermission::None => "none",
        rustpack_core::NetworkPermission::CratesIoOnly => "crates-io-only",
        rustpack_core::NetworkPermission::Full => "full",
    };
    println!("  network: {network}");
    if perms.filesystem.is_empty() {
        println!("  filesystem: (none)");
    } else {
        for f in &perms.filesystem {
            let access = match f.access {
                rustpack_core::FsAccess::Read => "read",
                rustpack_core::FsAccess::Write => "write",
            };
            println!("  filesystem: {} ({access})", f.path);
        }
    }
    if perms.env.is_empty() {
        println!("  env allowlist: (none)");
    } else {
        println!("  env allowlist: {}", perms.env.join(", "));
    }
    if perms.devices.is_empty() {
        println!("  devices: (none)");
    } else {
        println!("  devices: {}", perms.devices.join(", "));
    }
    println!("  registry access: {}", perms.registry);
    Ok(())
}

fn cmd_permissions_set(app_id: &str, json_text: &str) -> Result<(), String> {
    let perms: Permissions = serde_json::from_str(json_text)
        .map_err(|e| format!("cannot parse permissions JSON: {e}"))?;
    api()?.set_permissions(app_id, perms)?;
    println!("permissions updated for {app_id}");
    Ok(())
}

// ---------------------------------------------------------------------------
// bundles (.rpk)
// ---------------------------------------------------------------------------

fn cmd_build_bundle(app_dir: &Path, output: Option<&Path>) -> Result<(), String> {
    let out_path = api()?.build_bundle(app_dir, output)?;
    println!("wrote bundle {}", out_path.display());
    Ok(())
}

// ---------------------------------------------------------------------------
// portal
// ---------------------------------------------------------------------------

fn cmd_portal(app_id: &str, socket: Option<&Path>) -> Result<(), String> {
    let a = api()?;
    let manifest = a.store().app_manifest(app_id)?;
    let perms = manifest.permissions();
    let socket_path = match socket {
        Some(p) => p.to_path_buf(),
        None => {
            let run = std::env::var_os("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| std::env::temp_dir());
            run.join(format!("rustpack-{app_id}.sock"))
        }
    };
    let policy = rustpack_portal::PortalPolicy::new(perms, home_dir());
    println!("rustpack portal for {app_id} on {}", socket_path.display());
    println!("(serving until killed; clients speak JSON-lines)");
    rustpack_portal::serve(&socket_path, &policy, 0)
}
