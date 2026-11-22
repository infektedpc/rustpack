//! End-to-end test: drive the real `rustpack` binary through
//! toolchain add -> install -> run -> list -> info, with a temp
//! XDG_DATA_HOME so nothing touches the real store. The install
//! builds the demo app inside the real sandbox (no --no-sandbox).

use std::path::PathBuf;
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_rustpack"))
}

fn demo_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("examples")
        .join("hello-rustpack")
}

fn run_with_store(store: &PathBuf, args: &[&str]) -> (bool, String) {
    let out = Command::new(bin())
        .args(args)
        .env("XDG_DATA_HOME", store)
        .env("RUSTPACK_TEST", "1")
        .output()
        .expect("run rustpack binary");
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

#[test]
fn end_to_end_install_and_run_demo() {
    let tmp = tempfile::tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    std::fs::create_dir_all(&xdg).unwrap();

    // 1. Register the local toolchain as a runtime.
    let (ok, out) = run_with_store(&xdg, &["toolchain", "add", "1.99.1"]);
    assert!(ok, "toolchain add failed:\n{out}");
    assert!(out.contains("stable-1.99.1"), "{out}");

    // 2. Install the demo app from its source dir (sandboxed build).
    let demo = demo_dir();
    let demo_str = demo.to_string_lossy().to_string();
    let (ok, out) = run_with_store(&xdg, &["install", "--offline", &demo_str]);
    assert!(ok, "install failed:\n{out}");
    assert!(out.contains("installed org.example.Hello 0.1.0"), "{out}");
    assert!(out.contains("sha256: "), "{out}");

    // 3. Run it: the demo prints proof it ran inside the sandbox.
    let (ok, out) = run_with_store(&xdg, &["run", "org.example.Hello"]);
    assert!(ok, "run failed:\n{out}");
    assert!(out.contains("rustpack demo: org.example.Hello"), "{out}");
    assert!(out.contains("RUSTPACK_SANDBOX=1"), "{out}");
    assert!(out.contains("sandbox: userns uid 0 mapped = true"), "{out}");
    assert!(out.contains("host home visible: false"), "{out}");

    // 4. list + info see the installed app.
    let (ok, out) = run_with_store(&xdg, &["list"]);
    assert!(ok, "list failed:\n{out}");
    assert!(out.contains("org.example.Hello"), "{out}");
    assert!(out.contains("stable-1.99.1"), "{out}");
    let (ok, out) = run_with_store(&xdg, &["info", "org.example.Hello"]);
    assert!(ok, "info failed:\n{out}");
    assert!(out.contains("org.example.Hello 0.1.0"), "{out}");
    assert!(out.contains("network: None"), "{out}");

    // 5. Bundle round-trip: pack it, uninstall, install the bundle.
    let bundle = tmp.path().join("hello-0.1.0.rpk");
    let bundle_str = bundle.to_string_lossy().to_string();
    let (ok, out) = run_with_store(&xdg, &["build-bundle", &demo_str, "--output", &bundle_str]);
    assert!(ok, "build-bundle failed:\n{out}");
    assert!(bundle.exists());
    let (ok, out) = run_with_store(&xdg, &["uninstall", "org.example.Hello"]);
    assert!(ok, "uninstall failed:\n{out}");
    let (ok, out) = run_with_store(&xdg, &["install", "--offline", &bundle_str]);
    assert!(ok, "install from bundle failed:\n{out}");
    let (ok, out) = run_with_store(&xdg, &["run", "org.example.Hello"]);
    assert!(ok, "run after bundle install failed:\n{out}");
    assert!(out.contains("hello from inside the rustpack sandbox"), "{out}");
}

#[test]
fn permissions_get_set_roundtrip_via_cli() {
    let tmp = tempfile::tempdir().unwrap();
    let xdg = tmp.path().join("xdg");
    std::fs::create_dir_all(&xdg).unwrap();
    let (ok, out) = run_with_store(&xdg, &["toolchain", "add", "1.99.1"]);
    assert!(ok, "toolchain add failed:\n{out}");
    let demo = demo_dir();
    let demo_str = demo.to_string_lossy().to_string();
    let (ok, out) = run_with_store(&xdg, &["install", "--offline", &demo_str]);
    assert!(ok, "install failed:\n{out}");

    // Default permissions for the demo: network none.
    let (ok, out) = run_with_store(&xdg, &["permissions", "get", "org.example.Hello", "--json"]);
    assert!(ok, "permissions get failed:\n{out}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("get --json must be JSON");
    assert_eq!(v["api_version"], 1);
    assert_eq!(v["app_id"], "org.example.Hello");
    assert_eq!(v["network"], "none");

    // Human-readable get shows the same values.
    let (ok, out) = run_with_store(&xdg, &["permissions", "get", "org.example.Hello"]);
    assert!(ok, "permissions get (human) failed:\n{out}");
    assert!(out.contains("network: none"), "{out}");

    // Set new permissions from the get --json shape, then read back.
    let set_json = r#"{"api_version":1,"app_id":"org.example.Hello","network":"full","filesystem":[{"path":"~/docs","access":"write"}],"env":["MY_VAR"],"devices":["usb"],"registry":true}"#;
    let (ok, out) = run_with_store(&xdg, &["permissions", "set", "org.example.Hello", "--json", set_json]);
    assert!(ok, "permissions set failed:\n{out}");
    assert!(out.contains("permissions updated for org.example.Hello"), "{out}");
    let (ok, out) = run_with_store(&xdg, &["permissions", "get", "org.example.Hello", "--json"]);
    assert!(ok, "permissions get after set failed:\n{out}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("get --json must be JSON");
    assert_eq!(v["network"], "full");
    assert_eq!(v["filesystem"][0]["path"], "~/docs");
    assert_eq!(v["filesystem"][0]["access"], "write");
    assert_eq!(v["env"][0], "MY_VAR");
    assert_eq!(v["devices"][0], "usb");
    assert_eq!(v["registry"], true);
    // info agrees: the manifest was rewritten, nothing else changed.
    let (ok, out) = run_with_store(&xdg, &["info", "org.example.Hello"]);
    assert!(ok, "info failed:\n{out}");
    assert!(out.contains("network: Full"), "{out}");

    // Invalid permissions are refused, and the stored ones survive.
    let bad_json = r#"{"api_version":1,"app_id":"org.example.Hello","network":"full","filesystem":[{"path":"relative/path","access":"read"}],"env":[],"devices":[],"registry":false}"#;
    let (ok, out) = run_with_store(&xdg, &["permissions", "set", "org.example.Hello", "--json", bad_json]);
    assert!(!ok, "invalid permissions must be refused, got:\n{out}");
    let (ok, out) = run_with_store(&xdg, &["permissions", "get", "org.example.Hello", "--json"]);
    assert!(ok, "get after refused set failed:\n{out}");
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["network"], "full", "refused set must not change stored permissions");
    // Malformed JSON is refused too.
    let (ok, _out) = run_with_store(&xdg, &["permissions", "set", "org.example.Hello", "--json", "{nope"]);
    assert!(!ok, "malformed JSON must be refused");
    // Unknown app is an error.
    let (ok, _out) = run_with_store(&xdg, &["permissions", "get", "org.example.Nope"]);
    assert!(!ok, "permissions get for a missing app must fail");
}
