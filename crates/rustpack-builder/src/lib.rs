//! rustpack-builder: builds a Rust app from source inside the sandbox.
//!
//! Order of operations, all enforced before any compiler runs:
//!
//! 1. `Cargo.lock` must exist. A missing lockfile is refused: without
//!    it the build is not reproducible.
//! 2. Every registry dependency in the lockfile must carry a checksum,
//!    and that checksum must match the `.crate` in the local registry
//!    cache (or be downloadable when not `--offline`).
//! 3. The pinned toolchain (`flatpack.toml` / `rust-toolchain.toml`)
//!    must be installed as a rustpack runtime; `RUSTUP_TOOLCHAIN` is
//!    set from the pin and the build refuses otherwise.
//! 4. The source is copied to a scratch dir (excluding `target/` and
//!    `.git`), and `cargo build --locked --release` runs inside the
//!    sandbox with `CARGO_HOME`/`RUSTUP_HOME` bound read-only,
//!    `CARGO_TARGET_DIR` on a writable bind, and `--offline` when the
//!    cache is complete.
//! 5. The produced binary must exist; its sha256 is recorded for the
//!    store metadata.

use rustpack_core::{home_dir, Manifest, NetworkPermission};
use rustpack_registry::{verify_lockfile_against_store, CrateStore, Lockfile};
use rustpack_sandbox::{self as sandbox, Bind, SandboxConfig};
use rustpack_store::Store;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct BuildRequest {
    /// App source dir (contains flatpack.toml, Cargo.toml, Cargo.lock, src/).
    pub source_dir: PathBuf,
    /// The store (used for the runtime check, registry cache, scratch dirs).
    pub store: Store,
    /// Build offline (fail if a dependency is missing from the cache).
    pub offline: bool,
    /// Run the build without the sandbox (explicit fallback).
    pub no_sandbox: bool,
    /// Extra cargo args (tests use `--offline` handling via `offline`).
    pub extra_cargo_args: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BuildOutcome {
    /// Path to the built binary (inside the builder's scratch dir; the
    /// caller copies it into the store before the scratch is cleaned).
    pub binary_path: PathBuf,
    pub binary_sha256: String,
    pub rustc_version: String,
    /// The scratch dir; the caller must remove it when done. Kept on
    /// the struct so the binary stays alive until deployment.
    pub scratch_dir: PathBuf,
}

/// Verify a source tree's lockfile against the registry cache.
/// Refuses when Cargo.lock is missing, when a dependency has no
/// checksum, or (offline) when a dependency is not cached.
pub fn verify_lockfile(source_dir: &Path, store: &Store, offline: bool) -> Result<(), String> {
    let lock_path = source_dir.join("Cargo.lock");
    if !lock_path.exists() {
        return Err(format!(
            "refusing to build {}: Cargo.lock is missing — generate it with `cargo generate-lockfile` so the build is reproducible",
            source_dir.display()
        ));
    }
    let lock = Lockfile::load(&lock_path)?;
    let missing_checksums = lock.registry_packages_missing_checksums();
    if !missing_checksums.is_empty() {
        return Err(format!(
            "refusing to build: these dependencies have no checksum in Cargo.lock: {}",
            missing_checksums.join(", ")
        ));
    }
    let crate_store = CrateStore::new(store.registry_root());
    let problems = verify_lockfile_against_store(&lock, &crate_store);
    if problems.is_empty() {
        return Ok(());
    }
    if offline {
        return Err(format!(
            "offline build refused: {}",
            problems.join("; ")
        ));
    }
    // Online: try to download the missing crates, then re-verify.
    for p in lock.registry_packages() {
        if !crate_store.has(&p.name, &p.version) {
            rustpack_registry::download_crate(&p.name, &p.version, &crate_store)?;
        }
    }
    let problems = verify_lockfile_against_store(&lock, &crate_store);
    if problems.is_empty() {
        Ok(())
    } else {
        Err(format!("lockfile verification failed: {}", problems.join("; ")))
    }
}

/// Find the rustup toolchain directory for a toolchain ref, e.g.
/// `~/.rustup/toolchains/1.99.1-x86_64-unknown-linux-gnu`.
pub fn find_toolchain_dir(
    rustup_home: &Path,
    toolchain: &rustpack_core::ToolchainRef,
    triple: &str,
) -> Option<PathBuf> {
    for cand in [
        toolchain.rustup_dir_name(triple),
        format!("{}-{}", toolchain.channel, triple),
        format!("{}-{}", toolchain.version, triple),
    ] {
        let dir = rustup_home.join("toolchains").join(&cand);
        if dir.join("bin").join("cargo").exists() {
            return Some(dir);
        }
    }
    None
}

/// Copy a source tree, skipping `target/`, `.git/` and `*.rpk`.
pub fn copy_source(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    copy_dir_recursive(src, dest)
}

fn copy_dir_recursive(src: &Path, dest: &Path) -> Result<(), String> {
    let rd = std::fs::read_dir(src).map_err(|e| format!("cannot read {}: {e}", src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "target" || name == ".git" || name.ends_with(".rpk") {
            continue;
        }
        let from = entry.path();
        let to = dest.join(&name);
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            std::fs::create_dir_all(&to).map_err(|e| e.to_string())?;
            copy_dir_recursive(&from, &to)?;
        } else if ft.is_file() {
            std::fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", from.display()))?;
        }
    }
    Ok(())
}

pub fn build(req: &BuildRequest) -> Result<BuildOutcome, String> {
    let manifest = Manifest::load(&req.source_dir.join("flatpack.toml"))?;
    let cargo_manifest =
        rustpack_core::CargoManifest::load(&req.source_dir.join("Cargo.toml"))?;
    rustpack_core::check_agreement(&manifest, &cargo_manifest)?;
    let toolchain = manifest.toolchain_ref()?;
    let target = manifest.target();

    // 1-2. Lockfile verification before any compiler runs.
    verify_lockfile(&req.source_dir, &req.store, req.offline)?;

    // 3. The pinned toolchain must be an installed runtime.
    let runtime = req
        .store
        .get_runtime(&toolchain.to_string())
        .map_err(|e| {
            format!(
                "{e}. Register it first: `rustpack toolchain add {}`",
                toolchain.version
            )
        })?;

    // Scratch dirs live under the store cache (not /tmp: the sandbox
    // mounts a fresh tmpfs over /tmp).
    let tag = format!(
        "build-{}-{}",
        manifest.app.id,
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let scratch = req.store.scratch_dir(&tag)?;
    let src_copy = scratch.join("src");
    let target_dir = scratch.join("target");
    let home_scratch = scratch.join("home");
    std::fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&home_scratch).map_err(|e| e.to_string())?;
    copy_source(&req.source_dir, &src_copy)?;

    let home = home_dir();
    let cargo_home = home.join(".cargo");
    let rustup_home = home.join(".rustup");
    let toolchain_dir = find_toolchain_dir(&rustup_home, &toolchain, &target);
    let cargo_bin_host = toolchain_dir
        .as_ref()
        .map(|d| d.join("bin").join("cargo"))
        .filter(|p| p.exists())
        .or_else(|| rustpack_core::tool_path("cargo"));

    let stage_id = sandbox::new_stage_id();
    let stage = format!("/dev/shm/rustpack-{stage_id}");
    let guest_src = format!("{stage}/src");
    let guest_target = format!("{stage}/target");
    let guest_home = format!("{stage}/home");
    let guest_cargo = match &toolchain_dir {
        Some(d) => {
            let rel = d.strip_prefix(&rustup_home).unwrap_or(d);
            format!("{guest_home}/.rustup/{}/bin/cargo", rel.display())
        }
        None => "cargo".to_string(),
    };

    let manifest_path_arg = if req.no_sandbox {
        src_copy.join("Cargo.toml").to_string_lossy().to_string()
    } else {
        format!("{guest_src}/Cargo.toml")
    };
    let mut cargo_args: Vec<String> = vec![
        "build".into(),
        "--locked".into(),
        "--release".into(),
        "--manifest-path".into(),
        manifest_path_arg,
    ];
    if req.offline {
        cargo_args.push("--offline".into());
    }
    cargo_args.extend(req.extra_cargo_args.iter().cloned());

    // Network for the build: none means a net namespace; crates-io-only
    // keeps network up but cargo runs offline when the cache is complete.
    let network = manifest.permissions().network;
    let offline_flag = req.offline
        || (network == NetworkPermission::CratesIoOnly
            && verify_lockfile(&req.source_dir, &req.store, true).is_ok());

    if offline_flag && !cargo_args.iter().any(|a| a == "--offline") {
        cargo_args.push("--offline".into());
    }

    let mut config = SandboxConfig::new(stage_id.clone());
    config.network = if offline_flag { NetworkPermission::None } else { network };
    config.allow_home = false;
    config.scratch_home_host = Some(home_scratch.clone());
    config.app_dir = Some(src_copy.clone());
    config.cargo_home_host = Some(cargo_home.clone());
    config.rustup_home_host = Some(rustup_home.clone());
    config.binds = vec![Bind { host: target_dir.clone(), guest: guest_target.clone(), readonly: false }];
    // The sandbox binds app_dir to <stage>/app; the builder needs it at
    // <stage>/src instead, so re-point via an extra bind of the same dir.
    // (app_dir bind is kept for parity with `run`; the build uses /src.)
    config.binds.push(Bind { host: src_copy.clone(), guest: guest_src.clone(), readonly: true });
    config.extra_env = vec![
        ("CARGO_HOME".into(), format!("{guest_home}/.cargo")),
        ("RUSTUP_HOME".into(), format!("{guest_home}/.rustup")),
        ("RUSTUP_TOOLCHAIN".into(), toolchain.to_string()),
        ("CARGO_TARGET_DIR".into(), guest_target.clone()),
        ("CARGO_NET_OFFLINE".into(), offline_flag.to_string()),
        (
            "PATH".into(),
            format!(
                "{guest_home}/.rustup/toolchains/{}/bin:/usr/local/bin:/usr/bin:/bin",
                toolchain_dir
                    .as_ref()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default()
            ),
        ),
    ];

    let output = if req.no_sandbox {
        // Explicit fallback: run cargo on the host with the same env.
        eprintln!("rustpack: WARNING: building UNSANDBOXED (--no-sandbox)");
        let mut cmd = std::process::Command::new(
            cargo_bin_host
                .clone()
                .unwrap_or_else(|| PathBuf::from("cargo")),
        );
        cmd.args(&cargo_args)
            .env("CARGO_HOME", &cargo_home)
            .env("RUSTUP_HOME", &rustup_home)
            .env("RUSTUP_TOOLCHAIN", toolchain.to_string())
            .env("CARGO_TARGET_DIR", &target_dir)
            .env("CARGO_NET_OFFLINE", offline_flag.to_string())
            .current_dir(&src_copy)
            .output()
            .map_err(|e| format!("cannot run cargo: {e}"))?
    } else {
        // Inside the sandbox the app source is at <stage>/src (bound
        // read-only) and cargo at <stage>/home/.rustup/.../bin/cargo.
        // NOTE: SandboxConfig binds app_dir to <stage>/app; the build
        // uses the extra /src bind, and the program path below is the
        // guest cargo binary.
        let guest_cargo = if toolchain_dir.is_some() { guest_cargo } else { "cargo".to_string() };
        sandbox::run_captured(&config, &guest_cargo, &cargo_args, false).map_err(|e| {
            format!("sandboxed cargo run failed: {e}")
        })?
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "cargo build failed (exit {}):\n--- stdout ---\n{}\n--- stderr ---\n{}",
            output.status,
            tail_lines(&stdout, 30),
            tail_lines(&stderr, 40)
        ));
    }

    let binary = target_dir.join("release").join(&manifest.app.bin);
    if !binary.exists() {
        return Err(format!(
            "cargo build succeeded but the binary is missing at {}",
            binary.display()
        ));
    }
    let sha = rustpack_core::sha256_file(&binary)?;
    Ok(BuildOutcome {
        binary_path: binary,
        binary_sha256: sha,
        rustc_version: runtime.rustc_version,
        scratch_dir: scratch,
    })
}

fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpack_store::{Runtime, Store};

    fn test_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        store.ensure_dirs().unwrap();
        (dir, store)
    }

    fn write_app(dir: &Path, lock: &str) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(
            dir.join("flatpack.toml"),
            r#"[app]
id = "org.example.Hello"
name = "hello-rustpack"
version = "0.1.0"
edition = "2021"
toolchain = "stable-1.99.1"
target = "x86_64-unknown-linux-gnu"
bin = "hello-rustpack"

[permissions]
network = "none"
"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() { println!(\"hi\"); }\n").unwrap();
        std::fs::write(dir.join("Cargo.lock"), lock).unwrap();
    }

    #[test]
    fn verify_refuses_missing_lockfile() {
        let (dir, store) = test_store();
        let app = dir.path().join("app");
        write_app(&app, "");
        std::fs::remove_file(app.join("Cargo.lock")).unwrap();
        let err = verify_lockfile(&app, &store, true).unwrap_err();
        assert!(err.contains("Cargo.lock is missing"));
    }

    #[test]
    fn verify_refuses_dep_without_checksum() {
        let (dir, store) = test_store();
        let app = dir.path().join("app");
        write_app(
            &app,
            "[[package]]\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"some-dep\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        );
        let err = verify_lockfile(&app, &store, true).unwrap_err();
        assert!(err.contains("no checksum"));
    }

    #[test]
    fn verify_accepts_no_dep_lockfile() {
        let (dir, store) = test_store();
        let app = dir.path().join("app");
        write_app(&app, "[[package]]\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\n");
        assert!(verify_lockfile(&app, &store, true).is_ok());
    }

    #[test]
    fn find_toolchain_dir_with_fake_rustup_home() {
        let dir = tempfile::tempdir().unwrap();
        let rustup = dir.path().join(".rustup");
        let bin = rustup.join("toolchains").join("1.99.1-x86_64-unknown-linux-gnu").join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cargo"), b"fake").unwrap();
        let t = rustpack_core::ToolchainRef::parse("stable-1.99.1").unwrap();
        let found = find_toolchain_dir(&rustup, &t, "x86_64-unknown-linux-gnu").unwrap();
        assert!(found.ends_with("1.99.1-x86_64-unknown-linux-gnu"));
        assert!(find_toolchain_dir(&dir.path().join("nope"), &t, "x86_64-unknown-linux-gnu").is_none());
    }

    #[test]
    fn copy_source_skips_target_and_git() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("target/debug")).unwrap();
        std::fs::create_dir_all(src.join(".git")).unwrap();
        std::fs::create_dir_all(src.join("src")).unwrap();
        std::fs::write(src.join("target/debug/x"), b"x").unwrap();
        std::fs::write(src.join(".git/config"), b"x").unwrap();
        std::fs::write(src.join("src/main.rs"), b"fn main(){}").unwrap();
        let dest = dir.path().join("dest");
        copy_source(&src, &dest).unwrap();
        assert!(dest.join("src/main.rs").exists());
        assert!(!dest.join("target").exists());
        assert!(!dest.join(".git").exists());
    }

    #[test]
    fn build_refuses_when_runtime_not_installed() {
        let (dir, store) = test_store();
        let app = dir.path().join("app");
        write_app(&app, "[[package]]\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\n");
        let req = BuildRequest {
            source_dir: app,
            store,
            offline: true,
            no_sandbox: true,
            extra_cargo_args: vec![],
        };
        let err = build(&req).unwrap_err();
        assert!(err.contains("not installed"), "{err}");
        assert!(err.contains("toolchain add"), "{err}");
    }

    #[test]
    fn build_refuses_manifest_cargo_mismatch() {
        let (dir, store) = test_store();
        store.register_runtime(&Runtime {
            toolchain: "stable-1.99.1".into(),
            rustc_version: "rustc 1.99.1".into(),
            components: vec!["rustc".into(), "cargo".into()],
            targets: vec!["x86_64-unknown-linux-gnu".into()],
        }).unwrap();
        let app = dir.path().join("app");
        write_app(&app, "[[package]]\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\n");
        // Break the agreement: bump Cargo.toml version only.
        std::fs::write(
            app.join("Cargo.toml"),
            "[package]\nname = \"hello-rustpack\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        let req = BuildRequest {
            source_dir: app,
            store,
            offline: true,
            no_sandbox: true,
            extra_cargo_args: vec![],
        };
        let err = build(&req).unwrap_err();
        assert!(err.contains("version mismatch"), "{err}");
    }
}
