//! rustpack-core: refs, manifests, permissions and hashing.
//!
//! The Rust-specific heart of rustpack: an app is identified by a
//! Flatpak-style ref `app-id/target-triple/branch`, a toolchain is a
//! runtime ref (`stable-1.99.1`), and a target triple is a runtime
//! extension. The app manifest (`flatpack.toml`) and the app's own
//! `Cargo.toml` must agree on name and version, or install fails.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// App ids
// ---------------------------------------------------------------------------

/// Validate a reverse-DNS app id: at least 3 dot-separated components
/// (i.e. at least 2 dots). Domain components must be lowercase
/// (`org.example`); the final component is the app name and may start
/// with an uppercase letter, Flatpak-style (`org.example.Hello`).
/// Components contain only `[A-Za-z0-9_-]` and start with a letter.
pub fn validate_app_id(id: &str) -> Result<(), String> {
    let parts: Vec<&str> = id.split('.').collect();
    if parts.len() < 3 {
        return Err(format!(
            "app id {id:?} must have at least 3 dot-separated components (e.g. org.example.Hello)"
        ));
    }
    for (i, part) in parts.iter().enumerate() {
        if part.is_empty() {
            return Err(format!("app id {id:?} has an empty component"));
        }
        let mut chars = part.chars();
        let first = chars.next().unwrap();
        let last = i == parts.len() - 1;
        if last {
            if !first.is_ascii_alphabetic() {
                return Err(format!(
                    "app id {id:?}: component {part:?} must start with a letter"
                ));
            }
        } else if !first.is_ascii_lowercase() {
            return Err(format!(
                "app id {id:?}: domain component {part:?} must start with a lowercase letter"
            ));
        }
        if !part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "app id {id:?}: component {part:?} may only contain [A-Za-z0-9_-]"
            ));
        }
    }
    Ok(())
}

/// The host target triple, e.g. `x86_64-unknown-linux-gnu`.
pub fn current_target_triple() -> String {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64-unknown-linux-gnu".to_string(),
        "aarch64" => "aarch64-unknown-linux-gnu".to_string(),
        other => format!("{other}-unknown-linux-gnu"),
    }
}

/// A target triple is valid when it has at least 3 dash-separated parts
/// and starts with a known architecture.
pub fn validate_target_triple(triple: &str) -> Result<(), String> {
    let parts: Vec<&str> = triple.split('-').collect();
    if parts.len() < 3 {
        return Err(format!("target triple {triple:?} needs at least 3 parts"));
    }
    match parts[0] {
        "x86_64" | "aarch64" | "arm" | "riscv64" | "i686" | "wasm32" => Ok(()),
        other => Err(format!("unknown architecture {other:?} in target triple")),
    }
}

// ---------------------------------------------------------------------------
// Refs: app/target/branch  and  toolchain refs
// ---------------------------------------------------------------------------

/// A Flatpak-style ref: `org.example.Hello/x86_64-unknown-linux-gnu/stable`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ref {
    pub app_id: String,
    pub target: String,
    pub branch: String,
}

impl Ref {
    pub fn new(app_id: &str, target: &str, branch: &str) -> Result<Self, String> {
        validate_app_id(app_id)?;
        validate_target_triple(target)?;
        if branch.is_empty() || branch.contains('/') {
            return Err(format!("invalid branch {branch:?}"));
        }
        Ok(Self {
            app_id: app_id.to_string(),
            target: target.to_string(),
            branch: branch.to_string(),
        })
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() != 3 {
            return Err(format!(
                "ref {s:?} must look like app-id/target-triple/branch, e.g. org.example.Hello/x86_64-unknown-linux-gnu/stable"
            ));
        }
        Self::new(parts[0], parts[1], parts[2])
    }

    /// Directory-safe form used under the store: `org.example.Hello_x86_64-unknown-linux-gnu_stable`.
    pub fn dir_name(&self) -> String {
        format!("{}_{}_{}", self.app_id, self.target, self.branch)
    }
}

impl std::fmt::Display for Ref {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.app_id, self.target, self.branch)
    }
}

/// A toolchain-as-runtime ref: `stable-1.99.1` or `1.99.1`.
/// The channel is `stable`/`beta`/`nightly` (default `stable`) and the
/// version is a semver-ish `MAJOR.MINOR.PATCH`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainRef {
    pub channel: String,
    pub version: String,
}

impl ToolchainRef {
    pub fn parse(s: &str) -> Result<Self, String> {
        let (channel, version) = match s.split_once('-') {
            Some((c, v)) if ["stable", "beta", "nightly"].contains(&c) => (c, v),
            _ => ("stable", s),
        };
        let parts: Vec<&str> = version.split('.').collect();
        if parts.len() != 3 || !parts.iter().all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())) {
            return Err(format!(
                "toolchain ref {s:?} must be like stable-1.99.1 (channel-MAJOR.MINOR.PATCH)"
            ));
        }
        Ok(Self {
            channel: channel.to_string(),
            version: version.to_string(),
        })
    }

    /// The rustup toolchain directory name, e.g. `1.99.1-x86_64-unknown-linux-gnu`.
    pub fn rustup_dir_name(&self, triple: &str) -> String {
        format!("{}-{}", self.version, triple)
    }

    /// What `rust-toolchain.toml` pins: the plain version.
    pub fn pin(&self) -> String {
        self.version.clone()
    }
}

impl std::fmt::Display for ToolchainRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}-{}", self.channel, self.version)
    }
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

/// Network permission. `crates-io-only` is the Rust-specific middle
/// ground: the sandbox keeps network namespaces up, but the registry
/// portal only allows the crates.io hosts (see rustpack-portal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkPermission {
    None,
    CratesIoOnly,
    Full,
}

impl Default for NetworkPermission {
    fn default() -> Self {
        Self::None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsAccess {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilesystemPermission {
    /// `home`, `host`, or an absolute path (optionally `~/...`).
    pub path: String,
    pub access: FsAccess,
}

impl FilesystemPermission {
    pub fn read(path: &str) -> Self {
        Self { path: path.to_string(), access: FsAccess::Read }
    }
    pub fn write(path: &str) -> Self {
        Self { path: path.to_string(), access: FsAccess::Write }
    }

    /// Does this permission cover `path` (with `home` expanded)?
    pub fn covers(&self, path: &Path, home: &Path) -> bool {
        let base = expand_fs_path(&self.path, home);
        if self.path == "host" {
            return true;
        }
        path == base || path.starts_with(&base)
    }
}

/// Expand `home` / `host` / `~/x` / absolute permission paths.
pub fn expand_fs_path(p: &str, home: &Path) -> PathBuf {
    match p {
        "home" => home.to_path_buf(),
        "host" => PathBuf::from("/"),
        _ if let Some(rest) = p.strip_prefix("~/") => home.join(rest),
        _ => PathBuf::from(p),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    #[serde(default)]
    pub network: NetworkPermission,
    #[serde(default)]
    pub filesystem: Vec<FilesystemPermission>,
    /// Environment variables the app may see (besides the rustpack-set ones).
    #[serde(default)]
    pub env: Vec<String>,
    /// Devices: `dri`, `input`, `sound`, `usb`, ...
    #[serde(default)]
    pub devices: Vec<String>,
    /// May the app read the local cargo registry cache?
    #[serde(default)]
    pub registry: bool,
}

impl Permissions {
    /// `true` when the app may see the user's real $HOME at all.
    pub fn allows_home(&self) -> bool {
        self.filesystem
            .iter()
            .any(|f| f.path == "home" || f.path == "host" || f.path.starts_with("~/"))
    }

    pub fn allows_write(&self, path: &Path, home: &Path) -> bool {
        self.filesystem
            .iter()
            .any(|f| f.access == FsAccess::Write && f.covers(path, home))
    }

    pub fn allows_read(&self, path: &Path, home: &Path) -> bool {
        self.filesystem
            .iter()
            .any(|f| f.covers(path, home))
    }
}

// ---------------------------------------------------------------------------
// Manifests: flatpack.toml + Cargo.toml
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSection {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default = "default_edition")]
    pub edition: String,
    pub toolchain: String,
    #[serde(default)]
    pub target: Option<String>,
    pub bin: String,
}

fn default_edition() -> String {
    "2021".to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionsSection {
    #[serde(default)]
    pub network: NetworkPermission,
    #[serde(default)]
    pub filesystem: Vec<FilesystemPermission>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub devices: Vec<String>,
    #[serde(default)]
    pub registry: bool,
}

impl Default for PermissionsSection {
    fn default() -> Self {
        Self {
            network: NetworkPermission::None,
            filesystem: vec![],
            env: vec![],
            devices: vec![],
            registry: false,
        }
    }
}

/// The rustpack app manifest, `flatpack.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub app: AppSection,
    #[serde(default)]
    pub permissions: PermissionsSection,
}

impl Manifest {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read manifest {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let m: Manifest =
            toml::from_str(text).map_err(|e| format!("invalid flatpack.toml: {e}"))?;
        m.validate()?;
        Ok(m)
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_app_id(&self.app.id)?;
        ToolchainRef::parse(&self.app.toolchain)?;
        if let Some(t) = &self.app.target {
            validate_target_triple(t)?;
        }
        if self.app.name.is_empty() || self.app.version.is_empty() || self.app.bin.is_empty() {
            return Err("manifest app name/version/bin must not be empty".to_string());
        }
        if !["2015", "2018", "2021", "2024"].contains(&self.app.edition.as_str()) {
            return Err(format!("unsupported edition {:?}", self.app.edition));
        }
        Ok(())
    }

    /// Effective target triple: pinned in the manifest, else the host triple.
    pub fn target(&self) -> String {
        self.app
            .target
            .clone()
            .unwrap_or_else(current_target_triple)
    }

    pub fn toolchain_ref(&self) -> Result<ToolchainRef, String> {
        ToolchainRef::parse(&self.app.toolchain)
    }

    pub fn app_ref(&self, branch: &str) -> Result<Ref, String> {
        Ref::new(&self.app.id, &self.target(), branch)
    }

    pub fn permissions(&self) -> Permissions {
        Permissions {
            network: self.permissions.network,
            filesystem: self.permissions.filesystem.clone(),
            env: self.permissions.env.clone(),
            devices: self.permissions.devices.clone(),
            registry: self.permissions.registry,
        }
    }
}

/// The subset of a `Cargo.toml` rustpack cares about, parsed directly
/// with `toml` — no `cargo metadata` subprocess.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoManifest {
    pub name: String,
    pub version: String,
    pub edition: String,
    pub bins: Vec<String>,
    pub dependencies: BTreeMap<String, String>,
}

impl CargoManifest {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let v: toml::Value =
            toml::from_str(text).map_err(|e| format!("invalid Cargo.toml: {e}"))?;
        let pkg = v
            .get("package")
            .ok_or_else(|| "Cargo.toml has no [package] section".to_string())?;
        let name = pkg
            .get("name")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "Cargo.toml [package] has no name".to_string())?
            .to_string();
        let version = pkg
            .get("version")
            .and_then(|x| x.as_str())
            .ok_or_else(|| "Cargo.toml [package] has no version".to_string())?
            .to_string();
        let edition = pkg
            .get("edition")
            .and_then(|x| x.as_str())
            .unwrap_or("2015")
            .to_string();
        let mut bins = vec![];
        if let Some(arr) = v.get("bin").and_then(|x| x.as_array()) {
            for b in arr {
                if let Some(n) = b.get("name").and_then(|x| x.as_str()) {
                    bins.push(n.to_string());
                }
            }
        }
        if bins.is_empty() {
            // Default bin target: src/main.rs implies a bin named after the package.
            bins.push(name.clone());
        }
        let mut dependencies = BTreeMap::new();
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(tbl) = v.get(section).and_then(|x| x.as_table()) {
                for (k, val) in tbl {
                    let spec = match val {
                        toml::Value::String(s) => s.clone(),
                        toml::Value::Table(t) => t
                            .get("version")
                            .and_then(|x| x.as_str())
                            .unwrap_or("*")
                            .to_string(),
                        _ => "*".to_string(),
                    };
                    dependencies.insert(k.clone(), spec);
                }
            }
        }
        Ok(Self { name, version, edition, bins, dependencies })
    }
}

/// The two manifests must agree on name and version, and the declared
/// bin target must exist in Cargo.toml, or install fails.
pub fn check_agreement(manifest: &Manifest, cargo: &CargoManifest) -> Result<(), String> {
    if manifest.app.name != cargo.name {
        return Err(format!(
            "name mismatch: flatpack.toml says {:?} but Cargo.toml says {:?}",
            manifest.app.name, cargo.name
        ));
    }
    if manifest.app.version != cargo.version {
        return Err(format!(
            "version mismatch: flatpack.toml says {:?} but Cargo.toml says {:?}",
            manifest.app.version, cargo.version
        ));
    }
    if manifest.app.edition != cargo.edition {
        return Err(format!(
            "edition mismatch: flatpack.toml says {:?} but Cargo.toml says {:?}",
            manifest.app.edition, cargo.edition
        ));
    }
    if !cargo.bins.iter().any(|b| b == &manifest.app.bin) {
        return Err(format!(
            "bin {:?} from flatpack.toml is not a [[bin]] target in Cargo.toml (bins: {:?})",
            manifest.app.bin, cargo.bins
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Hashing + tool lookup
// ---------------------------------------------------------------------------

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    hex_encode(&h.finalize())
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    Ok(sha256_hex(&bytes))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Find a tool binary: `$CARGO` env for cargo, then PATH, then
/// `$HOME/.cargo/bin/<name>` (cargo/rustc are not on the default PATH
/// in the sandbox VM).
pub fn tool_path(name: &str) -> Option<PathBuf> {
    if name == "cargo" {
        if let Ok(c) = std::env::var("CARGO") {
            let p = PathBuf::from(&c);
            if p.exists() {
                return Some(p);
            }
        }
    }
    if let Ok(paths) = std::env::var("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(name);
            if cand.exists() {
                return Some(cand);
            }
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let cand = PathBuf::from(home).join(".cargo").join("bin").join(name);
        if cand.exists() {
            return Some(cand);
        }
    }
    None
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest_toml() -> &'static str {
        r#"
[app]
id = "org.example.Hello"
name = "hello-rustpack"
version = "0.1.0"
edition = "2021"
toolchain = "stable-1.99.1"
target = "x86_64-unknown-linux-gnu"
bin = "hello-rustpack"

[permissions]
network = "none"
filesystem = []
env = ["RUSTPACK_APP_ID"]
devices = []
registry = false
"#
    }

    #[test]
    fn app_id_validation_ok_and_bad() {
        assert!(validate_app_id("org.example.Hello").is_ok());
        assert!(validate_app_id("io.crates.foo-bar").is_ok());
        assert!(validate_app_id("hello").is_err());
        assert!(validate_app_id("org.example").is_err()); // only 2 components
        assert!(validate_app_id("Org.example.Hello").is_err());
        assert!(validate_app_id("org..Hello").is_err());
        assert!(validate_app_id("1org.example.Hello").is_err());
    }

    #[test]
    fn ref_parse_display_roundtrip() {
        let r = Ref::parse("org.example.Hello/x86_64-unknown-linux-gnu/stable").unwrap();
        assert_eq!(r.to_string(), "org.example.Hello/x86_64-unknown-linux-gnu/stable");
        assert_eq!(r.dir_name(), "org.example.Hello_x86_64-unknown-linux-gnu_stable");
        assert!(Ref::parse("org.example.Hello/stable").is_err());
        assert!(Ref::parse("hello/x86_64-unknown-linux-gnu/stable").is_err());
    }

    #[test]
    fn toolchain_ref_parse() {
        let t = ToolchainRef::parse("stable-1.99.1").unwrap();
        assert_eq!(t.channel, "stable");
        assert_eq!(t.version, "1.99.1");
        assert_eq!(t.to_string(), "stable-1.99.1");
        assert_eq!(t.rustup_dir_name("x86_64-unknown-linux-gnu"), "1.99.1-x86_64-unknown-linux-gnu");
        assert_eq!(ToolchainRef::parse("1.99.1").unwrap().channel, "stable");
        assert!(ToolchainRef::parse("stable-1.99").is_err());
        assert!(ToolchainRef::parse("stable-abc").is_err());
    }

    #[test]
    fn target_triple_validation() {
        assert!(validate_target_triple("x86_64-unknown-linux-gnu").is_ok());
        assert!(validate_target_triple("aarch64-unknown-linux-gnu").is_ok());
        assert!(validate_target_triple("x86_64").is_err());
        assert!(validate_target_triple("sparc-unknown-linux-gnu").is_err());
        assert_eq!(current_target_triple(), "x86_64-unknown-linux-gnu");
    }

    #[test]
    fn manifest_parses_and_validates() {
        let m = Manifest::parse(manifest_toml()).unwrap();
        assert_eq!(m.app.id, "org.example.Hello");
        assert_eq!(m.target(), "x86_64-unknown-linux-gnu");
        assert_eq!(m.toolchain_ref().unwrap().version, "1.99.1");
        assert_eq!(m.permissions().network, NetworkPermission::None);
    }

    #[test]
    fn manifest_rejects_bad_id_and_toolchain() {
        let bad = manifest_toml().replace("org.example.Hello", "hello");
        assert!(Manifest::parse(&bad).is_err());
        let bad = manifest_toml().replace("stable-1.99.1", "stable-1.9");
        assert!(Manifest::parse(&bad).is_err());
        let bad = manifest_toml().replace("\"2021\"", "\"1999\"");
        assert!(Manifest::parse(&bad).is_err());
    }

    #[test]
    fn cargo_manifest_parses_bins_and_deps() {
        let text = r#"
[package]
name = "hello-rustpack"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "hello-rustpack"
path = "src/main.rs"

[dependencies]
serde = "1.0"
anyhow = { version = "1", features = ["backtrace"] }
"#;
        let c = CargoManifest::parse(text).unwrap();
        assert_eq!(c.name, "hello-rustpack");
        assert_eq!(c.bins, vec!["hello-rustpack"]);
        assert_eq!(c.dependencies.get("serde").unwrap(), "1.0");
        assert_eq!(c.dependencies.get("anyhow").unwrap(), "1");
    }

    #[test]
    fn cargo_manifest_defaults_bin_to_package_name() {
        let c = CargoManifest::parse("[package]\nname = \"x\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        assert_eq!(c.bins, vec!["x"]);
    }

    #[test]
    fn agreement_ok_and_mismatch() {
        let m = Manifest::parse(manifest_toml()).unwrap();
        let good = CargoManifest::parse(
            "[package]\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        assert!(check_agreement(&m, &good).is_ok());
        let bad_ver = CargoManifest { version: "0.2.0".into(), ..good.clone() };
        assert!(check_agreement(&m, &bad_ver).is_err());
        let bad_bin = Manifest {
            app: AppSection { bin: "other".into(), ..m.app.clone() },
            ..m.clone()
        };
        assert!(check_agreement(&bad_bin, &good).is_err());
    }

    #[test]
    fn permissions_home_and_write_checks() {
        let home = Path::new("/home/joel");
        let mut p = Permissions::default();
        assert!(!p.allows_home());
        p.filesystem.push(FilesystemPermission::read("home"));
        assert!(p.allows_home());
        assert!(p.allows_read(&PathBuf::from("/home/joel/docs/x"), home));
        assert!(!p.allows_write(&PathBuf::from("/home/joel/docs/x"), home));
        p.filesystem.push(FilesystemPermission::write("~/docs"));
        assert!(p.allows_write(&PathBuf::from("/home/joel/docs/x"), home));
        assert!(!p.allows_write(&PathBuf::from("/home/joel/other"), home));
        let host = Permissions {
            filesystem: vec![FilesystemPermission::write("host")],
            ..Default::default()
        };
        assert!(host.allows_write(&PathBuf::from("/etc/passwd"), home));
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn tool_path_finds_cargo() {
        // cargo lives in ~/.cargo/bin in this VM; tool_path must find it
        // even though it is not on the default PATH.
        assert!(tool_path("cargo").is_some());
        assert!(tool_path("rustc").is_some());
        assert!(tool_path("definitely-not-a-tool-xyz").is_none());
    }
}
