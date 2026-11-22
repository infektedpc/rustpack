//! Live crates.io tests for rustpack-api.
//!
//! These are the ONLY tests in the workspace that touch the network.
//! They are gated on `RUSTPACK_LIVE_TESTS=1`: without it they print
//! a clear SKIP message and pass, so `cargo test --offline` never
//! fails (and never waits on the network) because of them. Run them
//! with:
//!
//! ```sh
//! RUSTPACK_LIVE_TESTS=1 cargo test -p rustpack-api --test live -- --nocapture
//! ```
//!
//! The live install builds the real `cowsay` crate (0.14.0) from
//! crates.io end to end: API checksum lookup, `.crate` download with
//! sha256 verification, unpack, lockfile verification, sandboxed
//! build, deploy, then a sandboxed run that must print a cow.

use rustpack_api::{Api, InfoResult, InstallOptions, InstallSource, SearchSort};

fn live_enabled() -> bool {
    if std::env::var("RUSTPACK_LIVE_TESTS").map(|v| v == "1").unwrap_or(false) {
        return true;
    }
    eprintln!("SKIPPED (live test): set RUSTPACK_LIVE_TESTS=1 to run the real crates.io tests");
    false
}

#[test]
fn live_search_and_detail_cowsay() {
    if !live_enabled() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let api = Api::at(tmp.path().join("store"));
    let hits = api
        .search_crates("cowsay", SearchSort::Relevance, 5)
        .expect("live search failed — is the machine online?");
    assert!(!hits.is_empty(), "search for cowsay returned no results");
    assert!(
        hits.iter().any(|c| c.name == "cowsay"),
        "cowsay not among search results: {hits:?}"
    );
    let detail = api.crate_detail("cowsay").expect("live crate detail failed");
    assert_eq!(detail.name, "cowsay");
    assert!(detail.description.as_deref().unwrap_or("").contains("cow"));
    assert_eq!(detail.newest_version, "0.14.0");
    assert_eq!(detail.license.as_deref(), Some("MIT"));
    assert_eq!(detail.dependency_count, 2, "cowsay 0.14.0 has 2 normal deps (colored, structopt)");
    assert!(!detail.versions.is_empty());
    assert!(detail.versions.iter().any(|v| v.version == "0.14.0" && !v.checksum.is_empty()));
    // The `info` fallback rule: not installed, so it resolves as a crate.
    match api.info("cowsay").expect("live info fallback failed") {
        InfoResult::Crate(d) => assert_eq!(d.name, "cowsay"),
        InfoResult::Installed { .. } => panic!("cowsay is not installed; info should fall back to the crate"),
    }
}

#[test]
fn live_install_cowsay_from_crates_io() {
    if !live_enabled() {
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    std::fs::create_dir_all(&xdg).unwrap();
    // Point the API at a throwaway store via XDG_DATA_HOME.
    std::env::set_var("XDG_DATA_HOME", &xdg);
    let api = Api::from_env().expect("Api::from_env failed");
    std::env::remove_var("XDG_DATA_HOME");

    // 1. Register the local toolchain as a runtime (the build requires it).
    let rt = api.register_toolchain(Some("1.99.1")).expect("toolchain add failed");
    assert_eq!(rt.toolchain, "stable-1.99.1");

    // 2. Install cowsay 0.14.0 from crates.io: checksum-verified
    //    download, unpack, lockfile verification, sandboxed build.
    let outcome = api
        .install(
            &InstallSource::CrateName { name: "cowsay".into(), version: "0.14.0".into() },
            &InstallOptions::default(),
        )
        .expect("live install of cowsay@0.14.0 failed");
    assert_eq!(outcome.app_id, "io.crates.cowsay");
    assert_eq!(outcome.version, "0.14.0");
    assert_eq!(outcome.binary_sha256.len(), 64);
    assert!(outcome.binary_path.exists());

    // 3. The installed app is listed, and `info` now prefers the
    //    installed app over the crates.io lookup.
    assert!(api.list_installed().iter().any(|a| a.app_id == "io.crates.cowsay"));
    match api.info("io.crates.cowsay").expect("info after install failed") {
        InfoResult::Installed { meta, .. } => assert_eq!(meta.version, "0.14.0"),
        InfoResult::Crate(_) => panic!("installed app should win over the crate lookup"),
    }

    // 4. Run it sandboxed: it must print a cow saying "moo".
    let out = api
        .run_app_captured("io.crates.cowsay", &["moo".to_string()], false)
        .expect("running cowsay failed");
    assert_eq!(out.exit_code, Some(0), "stderr: {}", out.stderr_text());
    let stdout = out.stdout_text();
    assert!(stdout.contains("moo"), "cowsay output missing 'moo': {stdout}");
    assert!(stdout.contains("^__^") || stdout.contains("(oo)"), "cowsay output is not a cow: {stdout}");

    // 5. Permissions round-trip on the real installed app.
    let mut perms = api.get_permissions("io.crates.cowsay").unwrap();
    assert_eq!(perms.network, rustpack_core::NetworkPermission::CratesIoOnly);
    perms.network = rustpack_core::NetworkPermission::None;
    api.set_permissions("io.crates.cowsay", perms).unwrap();
    assert_eq!(
        api.get_permissions("io.crates.cowsay").unwrap().network,
        rustpack_core::NetworkPermission::None
    );

    // 6. Uninstall leaves nothing behind.
    api.uninstall_app("io.crates.cowsay").unwrap();
    assert!(api.list_installed().is_empty());
}
