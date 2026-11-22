//! rustpack-portal: host-mediated access for sandboxed apps.
//!
//! No real D-Bus dependency: portals speak JSON-lines over a Unix
//! socket. The host side (the `rustpack` process that launched the
//! app) validates every request against the app's own permissions
//! and answers allow/deny. Three portals:
//!
//! * `file-open` — the host checks the requested path against the
//!   app's filesystem permissions (read vs write) and returns
//!   allow/deny; the app never gets a host path it may not see.
//! * `registry` — only the crates.io hosts
//!   (`index.crates.io`, `static.crates.io`, `crates.io`) are allowed
//!   when network is `crates-io-only`; `none` denies everything,
//!   `full` allows any host.
//! * `env` — only allowlisted variable names are visible.
//!
//! Wire format: one JSON object per line, one response line back.

use rustpack_core::{NetworkPermission, Permissions};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Wire types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum PortalRequest {
    FileOpen { path: String, write: bool },
    Registry { host: String },
    Env { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortalResponse {
    pub allowed: bool,
    pub reason: String,
    /// For file-open: the path the app may use (echoed when allowed).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// The crates.io hosts a `crates-io-only` app may reach.
pub const CRATES_IO_HOSTS: [&str; 3] = ["index.crates.io", "static.crates.io", "crates.io"];

// ---------------------------------------------------------------------------
// Policy
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PortalPolicy {
    pub permissions: Permissions,
    pub home: PathBuf,
}

impl PortalPolicy {
    pub fn new(permissions: Permissions, home: PathBuf) -> Self {
        Self { permissions, home }
    }

    pub fn handle(&self, req: &PortalRequest) -> PortalResponse {
        match req {
            PortalRequest::FileOpen { path, write } => self.check_file_open(path, *write),
            PortalRequest::Registry { host } => self.check_registry_host(host),
            PortalRequest::Env { name } => self.check_env(name),
        }
    }

    pub fn check_file_open(&self, path: &str, write: bool) -> PortalResponse {
        let path = PathBuf::from(path);
        // Lexically normalize: resolve `.`/`..` without touching disk.
        let normalized = normalize_lexical(&path);
        let allowed = if write {
            self.permissions.allows_write(&normalized, &self.home)
        } else {
            self.permissions.allows_read(&normalized, &self.home)
        };
        if allowed {
            PortalResponse {
                allowed: true,
                reason: format!("path {} is covered by the app's filesystem permissions", normalized.display()),
                path: Some(normalized.to_string_lossy().to_string()),
            }
        } else {
            PortalResponse {
                allowed: false,
                reason: format!(
                    "path {} is outside the app's filesystem permissions (write={write})",
                    normalized.display()
                ),
                path: None,
            }
        }
    }

    pub fn check_registry_host(&self, host: &str) -> PortalResponse {
        match self.permissions.network {
            NetworkPermission::None => PortalResponse {
                allowed: false,
                reason: format!("network is disabled for this app; {host} denied"),
                path: None,
            },
            NetworkPermission::CratesIoOnly => {
                if CRATES_IO_HOSTS.contains(&host) {
                    PortalResponse {
                        allowed: true,
                        reason: format!("{host} is an allowed crates.io host"),
                        path: None,
                    }
                } else {
                    PortalResponse {
                        allowed: false,
                        reason: format!(
                            "{host} is not a crates.io host; network is crates-io-only"
                        ),
                        path: None,
                    }
                }
            }
            NetworkPermission::Full => PortalResponse {
                allowed: true,
                reason: format!("network is unrestricted; {host} allowed"),
                path: None,
            },
        }
    }

    pub fn check_env(&self, name: &str) -> PortalResponse {
        if self.permissions.env.iter().any(|n| n == name) {
            PortalResponse {
                allowed: true,
                reason: format!("{name} is in the env allowlist"),
                path: None,
            }
        } else {
            PortalResponse {
                allowed: false,
                reason: format!("{name} is not in the env allowlist"),
                path: None,
            }
        }
    }
}

/// Lexically normalize a path (collapse `.` and `..` without I/O, so
/// `~/docs/../secret` cannot smuggle past a permission check).
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        use std::path::Component::*;
        match comp {
            CurDir => {}
            ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

// ---------------------------------------------------------------------------
// Socket server + client
// ---------------------------------------------------------------------------

/// Handle one request line on an already-connected stream, then close.
pub fn serve_once(stream: UnixStream, policy: &PortalPolicy) -> Result<(), String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("portal read failed: {e}"))?;
    if line.trim().is_empty() {
        return Err("empty portal request".to_string());
    }
    let req: PortalRequest =
        serde_json::from_str(line.trim()).map_err(|e| format!("bad portal request: {e}"))?;
    let resp = policy.handle(&req);
    let mut stream = stream;
    let out = serde_json::to_string(&resp).map_err(|e| e.to_string())?;
    stream
        .write_all(format!("{out}\n").as_bytes())
        .map_err(|e| format!("portal write failed: {e}"))?;
    Ok(())
}

/// Serve requests on `socket_path` until `max_requests` have been handled
/// (0 = forever). Removes a stale socket file first.
pub fn serve(socket_path: &Path, policy: &PortalPolicy, max_requests: usize) -> Result<(), String> {
    let _ = std::fs::remove_file(socket_path);
    let listener =
        UnixListener::bind(socket_path).map_err(|e| format!("cannot bind portal socket: {e}"))?;
    let mut handled = 0;
    for stream in listener.incoming() {
        match stream {
            Ok(s) => {
                if let Err(e) = serve_once(s, policy) {
                    eprintln!("rustpack portal: {e}");
                }
            }
            Err(e) => return Err(format!("portal accept failed: {e}")),
        }
        handled += 1;
        if max_requests > 0 && handled >= max_requests {
            break;
        }
    }
    Ok(())
}

pub fn client_request(socket_path: &Path, req: &PortalRequest) -> Result<PortalResponse, String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|e| format!("cannot connect to portal socket {}: {e}", socket_path.display()))?;
    let out = serde_json::to_string(req).map_err(|e| e.to_string())?;
    stream
        .write_all(format!("{out}\n").as_bytes())
        .map_err(|e| format!("portal write failed: {e}"))?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("portal read failed: {e}"))?;
    serde_json::from_str(line.trim()).map_err(|e| format!("bad portal response: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpack_core::{FilesystemPermission, Permissions};

    fn policy(network: NetworkPermission) -> PortalPolicy {
        PortalPolicy::new(
            Permissions {
                network,
                filesystem: vec![
                    FilesystemPermission::read("home"),
                    FilesystemPermission::write("~/docs"),
                ],
                env: vec!["RUSTPACK_APP_ID".into()],
                devices: vec![],
                registry: true,
            },
            PathBuf::from("/home/joel"),
        )
    }

    #[test]
    fn file_open_read_home_write_docs_only() {
        let p = policy(NetworkPermission::None);
        assert!(p.check_file_open("/home/joel/notes.txt", false).allowed);
        assert!(!p.check_file_open("/home/joel/notes.txt", true).allowed);
        assert!(p.check_file_open("/home/joel/docs/a.txt", true).allowed);
        assert!(!p.check_file_open("/etc/passwd", false).allowed);
        assert!(!p.check_file_open("/home/joel/../etc/passwd", false).allowed);
    }

    #[test]
    fn path_traversal_is_normalized_away() {
        assert_eq!(
            normalize_lexical(Path::new("/home/joel/docs/../secret")),
            PathBuf::from("/home/joel/secret")
        );
        assert_eq!(normalize_lexical(Path::new("/a/./b")), PathBuf::from("/a/b"));
    }

    #[test]
    fn registry_host_allowlist() {
        let none = policy(NetworkPermission::None);
        assert!(!none.check_registry_host("static.crates.io").allowed);
        let only = policy(NetworkPermission::CratesIoOnly);
        assert!(only.check_registry_host("static.crates.io").allowed);
        assert!(only.check_registry_host("index.crates.io").allowed);
        assert!(only.check_registry_host("crates.io").allowed);
        assert!(!only.check_registry_host("evil.example.com").allowed);
        assert!(!only.check_registry_host("github.com").allowed);
        let full = policy(NetworkPermission::Full);
        assert!(full.check_registry_host("github.com").allowed);
    }

    #[test]
    fn env_allowlist() {
        let p = policy(NetworkPermission::None);
        assert!(p.check_env("RUSTPACK_APP_ID").allowed);
        assert!(!p.check_env("AWS_SECRET_ACCESS_KEY").allowed);
        assert!(!p.check_env("HOME").allowed);
    }

    #[test]
    fn request_response_json_roundtrip() {
        let req = PortalRequest::FileOpen { path: "/home/joel/x".into(), write: false };
        let json = serde_json::to_string(&req).unwrap();
        let back: PortalRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, back);
        let resp = PortalResponse { allowed: true, reason: "ok".into(), path: Some("/x".into()) };
        let back: PortalResponse = serde_json::from_str(&serde_json::to_string(&resp).unwrap()).unwrap();
        assert_eq!(resp, back);
    }

    #[test]
    fn socket_roundtrip_allow_and_deny() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("portal.sock");
        let p = policy(NetworkPermission::CratesIoOnly);
        let sock2 = sock.clone();
        let server = std::thread::spawn(move || serve(&sock2, &p, 2).unwrap());
        // Give the listener a moment to bind.
        for _ in 0..50 {
            if sock.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let ok = client_request(
            &sock,
            &PortalRequest::Registry { host: "static.crates.io".into() },
        )
        .unwrap();
        assert!(ok.allowed);
        let no = client_request(
            &sock,
            &PortalRequest::Registry { host: "evil.example.com".into() },
        )
        .unwrap();
        assert!(!no.allowed);
        server.join().unwrap();
    }
}
