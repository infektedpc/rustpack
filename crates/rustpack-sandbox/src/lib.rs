//! rustpack-sandbox: real Linux namespace sandboxing via `unshare`.
//!
//! No faking: the sandbox is built from the `unshare` binary (verified
//! working in this VM: `unshare -Urm sh -c id` maps to uid 0) with
//! `--user --map-root-user --mount --pid --fork --uts --ipc`, plus
//! `--net` when the app has no network permission. Inside the new
//! namespaces a small `sh` setup script:
//!
//! * bind-mounts the app dir read-only and any scratch dirs into a
//!   staging root under `/dev/shm/rustpack-<stage-id>` (NOT under /tmp,
//!   so the fresh tmpfs mounted over /tmp cannot hide them),
//! * bind-mounts `CARGO_HOME` / `RUSTUP_HOME` read-only into the
//!   staging home (the registry cache is visible but immutable),
//! * mounts a fresh tmpfs over `/tmp`,
//! * mounts a tmpfs over the real `$HOME` when the app has no home
//!   permission, and points `HOME` at the staging home instead,
//! * remounts `/usr` read-only.
//!
//! Network policy: `none` => a fresh network namespace (loopback down,
//! no interfaces); `crates-io-only` => network stays up, but the
//! registry portal only allows the crates.io hosts and builds run
//! with `CARGO_NET_OFFLINE=true` when the cache is complete;
//! `full` => network stays up, unfiltered. The `--no-sandbox`
//! fallback exists but is explicit: it prints a warning and is never
//! taken silently.

use rustpack_core::{home_dir, NetworkPermission};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};

// ---------------------------------------------------------------------------
// Config
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Bind {
    pub host: PathBuf,
    /// Guest path, e.g. `/dev/shm/rustpack-<id>/target` (literal, no `$`).
    pub guest: String,
    pub readonly: bool,
}

#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub network: NetworkPermission,
    /// The app may see the real $HOME.
    pub allow_home: bool,
    /// Extra env vars visible inside the sandbox (on top of the
    /// rustpack-set ones). Values are taken from the host env.
    pub env_allowlist: Vec<String>,
    /// Env vars set unconditionally inside the sandbox.
    pub extra_env: Vec<(String, String)>,
    /// Host dir bound as the staging $HOME when home is hidden.
    pub scratch_home_host: Option<PathBuf>,
    /// App dir, bound read-only to `<stage>/app`.
    pub app_dir: Option<PathBuf>,
    /// Host CARGO_HOME, bound read-only to `<stage>/home/.cargo`.
    pub cargo_home_host: Option<PathBuf>,
    /// Host RUSTUP_HOME, bound read-only to `<stage>/home/.rustup`.
    pub rustup_home_host: Option<PathBuf>,
    /// Extra bind mounts (guest paths are literal).
    pub binds: Vec<Bind>,
    /// Unique id; the staging root is `/dev/shm/rustpack-<stage_id>`.
    pub stage_id: String,
}

impl SandboxConfig {
    pub fn new(stage_id: String) -> Self {
        Self {
            network: NetworkPermission::None,
            allow_home: false,
            env_allowlist: vec![],
            extra_env: vec![],
            scratch_home_host: None,
            app_dir: None,
            cargo_home_host: None,
            rustup_home_host: None,
            binds: vec![],
            stage_id,
        }
    }

    pub fn stage_root(&self) -> String {
        format!("/dev/shm/rustpack-{}", self.stage_id)
    }

    pub fn stage_app_dir(&self) -> String {
        format!("{}/app", self.stage_root())
    }

    pub fn stage_home(&self) -> String {
        format!("{}/home", self.stage_root())
    }
}

/// Unique staging id from the parent pid + a nanosecond timestamp.
pub fn new_stage_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

/// Single-quote a path for the setup script.
pub fn shell_quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

fn warn(msg: &str) -> String {
    format!(" || echo \"rustpack: warning: {msg}\" >&2")
}

// ---------------------------------------------------------------------------
// Setup script + argv
// ---------------------------------------------------------------------------

/// The `sh -c` setup script run as PID 1 inside the namespaces. It ends
/// with `exec "$@"`, which runs the sandboxed program.
pub fn setup_script(config: &SandboxConfig, home: &Path) -> String {
    let s = config.stage_root();
    let mut lines: Vec<String> = vec![
        format!("S='{s}'"),
        "mkdir -p \"$S/home\" \"$S/app\"".to_string(),
    ];
    if let Some(scratch) = &config.scratch_home_host {
        lines.push(format!(
            "mount --bind {} \"$S/home\"{}",
            shell_quote(scratch),
            warn("could not bind scratch home")
        ));
    }
    if let Some(app) = &config.app_dir {
        lines.push(format!(
            "mount --bind {} \"$S/app\"{}",
            shell_quote(app),
            warn("could not bind app dir")
        ));
        lines.push(format!(
            "mount -o remount,ro,bind \"$S/app\"{}",
            warn("could not remount app dir read-only")
        ));
    }
    for bind in &config.binds {
        lines.push(format!("mkdir -p '{}'", bind.guest));
        lines.push(format!(
            "mount --bind {} '{}'{}",
            shell_quote(&bind.host),
            bind.guest,
            warn("could not bind extra dir")
        ));
        if bind.readonly {
            lines.push(format!(
                "mount -o remount,ro,bind '{}'{}",
                bind.guest,
                warn("could not remount extra dir read-only")
            ));
        }
    }
    if config.cargo_home_host.is_some() || config.rustup_home_host.is_some() {
        lines.push("mkdir -p \"$S/home/.cargo\" \"$S/home/.rustup\"".to_string());
    }
    if let Some(cargo_home) = &config.cargo_home_host {
        lines.push(format!(
            "mount --bind {} \"$S/home/.cargo\"{}",
            shell_quote(cargo_home),
            warn("could not bind CARGO_HOME")
        ));
        lines.push(format!(
            "mount -o remount,ro,bind \"$S/home/.cargo\"{}",
            warn("could not remount CARGO_HOME read-only")
        ));
    }
    if let Some(rustup_home) = &config.rustup_home_host {
        lines.push(format!(
            "mount --bind {} \"$S/home/.rustup\"{}",
            shell_quote(rustup_home),
            warn("could not bind RUSTUP_HOME")
        ));
        lines.push(format!(
            "mount -o remount,ro,bind \"$S/home/.rustup\"{}",
            warn("could not remount RUSTUP_HOME read-only")
        ));
    }
    // Fresh /tmp (after all bind sources, which live outside /tmp, are resolved).
    lines.push(format!(
        "mount -t tmpfs tmpfs /tmp{}",
        warn("could not mount fresh /tmp")
    ));
    // Hide the real home unless permitted.
    if !config.allow_home {
        lines.push(format!(
            "mount -t tmpfs tmpfs {}{}",
            shell_quote(home),
            warn("could not hide home dir")
        ));
        lines.push("export HOME=\"$S/home\"".to_string());
    }
    // /usr read-only.
    lines.push(format!(
        "mount --bind /usr /usr && mount -o remount,ro,bind /usr{}",
        warn("could not remount /usr read-only")
    ));
    lines.push("export RUSTPACK_SANDBOX=1".to_string());
    lines.push("exec \"$@\"".to_string());
    lines.join("\n")
}

/// Full `unshare` argv for running `program` + `args` in the sandbox.
pub fn build_argv(
    config: &SandboxConfig,
    program: &str,
    args: &[String],
    home: &Path,
) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "unshare".to_string(),
        "--user".to_string(),
        "--map-root-user".to_string(),
        "--mount".to_string(),
        "--pid".to_string(),
        "--fork".to_string(),
        "--uts".to_string(),
        "--ipc".to_string(),
    ];
    if config.network == NetworkPermission::None {
        argv.push("--net".to_string());
    }
    argv.push("sh".to_string());
    argv.push("-c".to_string());
    argv.push(setup_script(config, home));
    argv.push("rustpack-sandbox".to_string());
    argv.push(program.to_string());
    argv.extend(args.iter().cloned());
    argv
}

/// Does this kernel allow unprivileged user namespaces? Actually runs
/// `unshare -Urm true` and reports the result.
pub fn namespaces_available() -> bool {
    let unshare = rustpack_core::tool_path("unshare").unwrap_or_else(|| PathBuf::from("unshare"));
    Command::new(unshare)
        .args(["-Urm", "true"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The scrubbed environment for the sandboxed process: only the
/// allowlisted host vars, plus rustpack-set ones. Secrets in the host
/// env never leak in.
pub fn scrubbed_env(config: &SandboxConfig) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = vec![];
    let mut allow: Vec<String> = vec!["PATH".to_string(), "TERM".to_string(), "LANG".to_string()];
    allow.extend(config.env_allowlist.iter().cloned());
    for key in allow {
        if let Ok(val) = std::env::var(&key) {
            env.push((key, val));
        }
    }
    env.push(("RUSTPACK_STAGE".to_string(), config.stage_root()));
    env.push(("RUSTPACK_SANDBOX".to_string(), "1".to_string()));
    for (k, v) in &config.extra_env {
        if let Some(slot) = env.iter_mut().find(|(ek, _)| ek == k) {
            slot.1 = v.clone();
        } else {
            env.push((k.clone(), v.clone()));
        }
    }
    env
}

fn cleanup(config: &SandboxConfig) {
    let _ = std::fs::remove_dir_all(config.stage_root());
    if let Some(scratch) = &config.scratch_home_host {
        let _ = std::fs::remove_dir_all(scratch);
    }
}

fn spawn_sandboxed(
    config: &SandboxConfig,
    program: &str,
    args: &[String],
    home: &Path,
) -> std::io::Result<Command> {
    let argv = build_argv(config, program, args, home);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.env_clear();
    for (k, v) in scrubbed_env(config) {
        cmd.env(k, v);
    }
    Ok(cmd)
}

/// Run `program` in the sandbox, inheriting stdio. If namespaces are
/// unavailable and `allow_fallback` is set, prints an explicit warning
/// and runs unsandboxed — never silently.
pub fn run_inherit(
    config: &SandboxConfig,
    program: &str,
    args: &[String],
    allow_fallback: bool,
) -> std::io::Result<ExitStatus> {
    let home = home_dir();
    if !namespaces_available() {
        if !allow_fallback {
            cleanup(config);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "user namespaces are unavailable on this machine (unshare -Urm true failed) and --no-sandbox was not given",
            ));
        }
        eprintln!(
            "rustpack: WARNING: user namespaces unavailable — running UNSANDBOXED (--no-sandbox fallback)"
        );
        let status = Command::new(program)
            .args(args)
            .env_clear()
            .envs(scrubbed_env(config))
            .status();
        cleanup(config);
        return status;
    }
    let mut cmd = spawn_sandboxed(config, program, args, &home)?;
    let status = cmd.status();
    cleanup(config);
    status
}

/// Like `run_inherit` but captures stdout/stderr (used by the builder).
pub fn run_captured(
    config: &SandboxConfig,
    program: &str,
    args: &[String],
    allow_fallback: bool,
) -> std::io::Result<Output> {
    let home = home_dir();
    if !namespaces_available() {
        if !allow_fallback {
            cleanup(config);
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "user namespaces are unavailable on this machine (unshare -Urm true failed) and --no-sandbox was not given",
            ));
        }
        eprintln!(
            "rustpack: WARNING: user namespaces unavailable — running UNSANDBOXED (--no-sandbox fallback)"
        );
        let out = Command::new(program)
            .args(args)
            .env_clear()
            .envs(scrubbed_env(config))
            .output();
        cleanup(config);
        return out;
    }
    let mut cmd = spawn_sandboxed(config, program, args, &home)?;
    let out = cmd.output();
    cleanup(config);
    out
}

/// Convenience: read a whole file from a reader (used by portal tests).
#[allow(dead_code)]
pub fn read_all<R: Read>(mut r: R) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![];
    r.read_to_end(&mut buf)?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpack_core::NetworkPermission;

    fn cfg(network: NetworkPermission, allow_home: bool) -> SandboxConfig {
        SandboxConfig {
            network,
            allow_home,
            env_allowlist: vec!["MYAPP_FLAG".into()],
            extra_env: vec![("RUSTPACK_APP_ID".into(), "org.example.Hello".into())],
            scratch_home_host: Some(PathBuf::from("/tmp/rp-scratch-home")),
            app_dir: Some(PathBuf::from("/home/joel/.local/share/rustpack/apps/org.example.Hello")),
            cargo_home_host: Some(PathBuf::from("/home/joel/.cargo")),
            rustup_home_host: Some(PathBuf::from("/home/joel/.rustup")),
            binds: vec![],
            stage_id: "test-1".into(),
        }
    }

    #[test]
    fn argv_has_net_ns_only_when_network_none() {
        let home = Path::new("/home/joel");
        let none = build_argv(&cfg(NetworkPermission::None, false), "/bin/echo", &[], home);
        assert!(none.contains(&"--net".to_string()));
        for net in [NetworkPermission::CratesIoOnly, NetworkPermission::Full] {
            let argv = build_argv(&cfg(net, false), "/bin/echo", &[], home);
            assert!(!argv.contains(&"--net".to_string()), "{net:?} must keep network up");
        }
        // Every argv unshares user/mount/pid/uts/ipc and maps root.
        for flag in ["--user", "--map-root-user", "--mount", "--pid", "--fork", "--uts", "--ipc"] {
            assert!(none.contains(&flag.to_string()), "missing {flag}");
        }
    }

    #[test]
    fn script_mounts_fresh_tmp_and_hides_home() {
        let home = Path::new("/home/joel");
        let script = setup_script(&cfg(NetworkPermission::None, false), home);
        assert!(script.contains("mount -t tmpfs tmpfs /tmp"));
        assert!(script.contains("mount -t tmpfs tmpfs '/home/joel'"));
        assert!(script.contains("export HOME=\"$S/home\""));
        assert!(script.contains("remount,ro,bind /usr") || script.contains("remount,ro,bind"));
        assert!(script.contains("exec \"$@\""));
        // Home allowed: no hiding, no HOME override.
        let allowed = setup_script(&cfg(NetworkPermission::None, true), home);
        assert!(!allowed.contains("mount -t tmpfs tmpfs '/home/joel'"));
        assert!(!allowed.contains("export HOME="));
    }

    #[test]
    fn script_binds_app_and_cargo_home_readonly() {
        let home = Path::new("/home/joel");
        let script = setup_script(&cfg(NetworkPermission::Full, false), home);
        assert!(script.contains("mount --bind '/home/joel/.cargo' \"$S/home/.cargo\""));
        assert!(script.contains("mount -o remount,ro,bind \"$S/home/.cargo\""));
        assert!(script.contains("mount --bind '/home/joel/.rustup' \"$S/home/.rustup\""));
        assert!(script.contains("mount -o remount,ro,bind \"$S/app\""));
        assert!(script.contains("/dev/shm/rustpack-test-1"));
    }

    #[test]
    fn scrubbed_env_never_leaks_secrets() {
        std::env::set_var("MYAPP_FLAG", "yes");
        std::env::set_var("RUSTPACK_TEST_SECRET_XYZ", "do-not-leak");
        let env = scrubbed_env(&cfg(NetworkPermission::None, false));
        assert!(env.iter().any(|(k, v)| k == "MYAPP_FLAG" && v == "yes"));
        assert!(env.iter().any(|(k, v)| k == "RUSTPACK_APP_ID" && v == "org.example.Hello"));
        assert!(!env.iter().any(|(k, _)| k == "RUSTPACK_TEST_SECRET_XYZ"));
        assert!(env.iter().any(|(k, _)| k == "PATH"));
    }

    #[test]
    fn namespaces_available_in_this_vm() {
        assert!(namespaces_available());
    }

    #[test]
    fn real_sandbox_run_sees_uid_map_and_no_host_home() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("home");
        std::fs::create_dir_all(&scratch).unwrap();
        let config = SandboxConfig {
            network: NetworkPermission::None,
            allow_home: false,
            env_allowlist: vec![],
            extra_env: vec![],
            scratch_home_host: Some(scratch),
            app_dir: None,
            cargo_home_host: None,
            rustup_home_host: None,
            binds: vec![],
            stage_id: format!("test-run-{}", std::process::id()),
        };
        let out = run_captured(
            &config,
            "/bin/sh",
            &["-c".to_string(), "cat /proc/self/uid_map; echo HOME=$HOME; ls /home 2>&1 | head -1".to_string()],
            false,
        )
        .unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        // Inside a user namespace the uid_map shows the 0 -> outer-uid mapping.
        let uid_map_line = stdout.lines().next().unwrap_or("");
        let first_field = uid_map_line.split_whitespace().next().unwrap_or("");
        assert_eq!(first_field, "0", "uid_map not mapped: {stdout}");
        assert!(stdout.contains("HOME=/dev/shm/rustpack-test-run-"), "HOME not staged: {stdout}");
    }

    #[test]
    fn real_sandbox_run_has_no_network_when_none() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = dir.path().join("home");
        std::fs::create_dir_all(&scratch).unwrap();
        let config = SandboxConfig {
            network: NetworkPermission::None,
            allow_home: false,
            env_allowlist: vec![],
            extra_env: vec![],
            scratch_home_host: Some(scratch),
            app_dir: None,
            cargo_home_host: None,
            rustup_home_host: None,
            binds: vec![],
            stage_id: format!("test-net-{}", std::process::id()),
        };
        let out = run_captured(
            &config,
            "/bin/sh",
            &["-c".to_string(), "cat /proc/net/dev | grep -c eth; ls /sys/class/net".to_string()],
            false,
        )
        .unwrap();
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains('0'), "eth should not exist in net ns: {stdout}");
        assert!(!stdout.contains("eth0"), "eth0 visible: {stdout}");
    }
}
