//! rustpack-api: the stable public Rust API for rustpack.
#![warn(missing_docs)]
//!
//! Everything a GUI (or any other embedding) needs, in one place:
//! search crates.io, fetch crate detail, list installed apps, install
//! an app (from a directory, a `.rpk` bundle, a `.crate` file, or a
//! `name@version` crates.io ref), run an app (spawn, track its PID,
//! close it), uninstall, read and set permissions, and list toolchains.
//!
//! The `rustpack` CLI is a thin wrapper over this crate: every CLI
//! command calls the matching `Api` method, so the CLI and the API
//! cannot drift apart. The real work is delegated to the existing
//! crates — `rustpack-registry` for downloads/checksums,
//! `rustpack-store` for installed apps, `rustpack-builder` for
//! sandboxed builds, `rustpack-sandbox` for running, `rustpack-core`
//! for manifests and permissions — nothing there is reimplemented.
//!
//! # Versioning
//!
//! Every JSON value this crate produces carries `"api_version": 1`
//! (see [`API_VERSION`]). The shape of those JSON values is part of
//! the API contract and is documented in the top-level README.
//!
//! # Example
//!
//! ```no_run
//! use rustpack_api::{Api, SearchSort};
//!
//! let api = Api::from_env().unwrap();
//! let hits = api.search_crates("cowsay", SearchSort::Relevance, 5).unwrap();
//! for c in &hits {
//!     println!("{} {} — {}", c.name, c.newest_version, c.description.as_deref().unwrap_or(""));
//! }
//! let detail = api.crate_detail("cowsay").unwrap();
//! println!("{} has {} normal dependencies", detail.name, detail.dependency_count);
//! ```

use rustpack_builder::{self as builder, BuildRequest};
use rustpack_core::{
    home_dir, tool_path, CargoManifest, Manifest, Permissions, PermissionsSection,
    ToolchainRef,
};
use rustpack_registry::{download_crate, extract_crate, CrateStore};
use rustpack_sandbox::{self as sandbox, SandboxConfig};
use rustpack_store::{AppMeta, Runtime, Store};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Child;

pub use rustpack_core::{FilesystemPermission, FsAccess};
pub use rustpack_store::Store as RustpackStore;

/// The API version carried by every JSON output and every API result
/// that is serialized. Bump only with a breaking change to the JSON
/// contract, and document it in the README when you do.
pub const API_VERSION: u32 = 1;

/// User-Agent sent to crates.io (the API requires one).
pub const USER_AGENT: &str = "rustpack/0.1.0 (rustpack-api; https://github.com/infektedpc/rustpack)";

/// Base URL of the crates.io JSON API.
pub const CRATES_IO_API: &str = "https://crates.io/api/v1";

// ---------------------------------------------------------------------------
// Public types
// ---------------------------------------------------------------------------

/// Sort order for a crate search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SearchSort {
    /// crates.io relevance ranking (the default).
    Relevance,
    /// Most total downloads first.
    Downloads,
    /// Most recent downloads first.
    Recent,
}

impl SearchSort {
    /// Parse the CLI spelling: `downloads` | `recent` | `relevance`.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "downloads" => Ok(Self::Downloads),
            "recent" => Ok(Self::Recent),
            "relevance" => Ok(Self::Relevance),
            other => Err(format!(
                "unknown sort {other:?}: expected downloads, recent, or relevance"
            )),
        }
    }

    /// The `sort` query parameter value the crates.io API expects.
    pub fn as_api_param(&self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Downloads => "downloads",
            Self::Recent => "recent-downloads",
        }
    }

    /// The stable lowercase name used in JSON output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Downloads => "downloads",
            Self::Recent => "recent",
        }
    }
}

/// One crate in a search result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateSummary {
    /// Crate name, e.g. `cowsay`.
    pub name: String,
    /// Short description; `None` when crates.io has none.
    pub description: Option<String>,
    /// Total downloads across all versions.
    pub downloads: u64,
    /// Downloads in the recent window crates.io reports.
    pub recent_downloads: u64,
    /// Newest (default) version, e.g. `0.14.0`.
    pub newest_version: String,
    /// Keywords, if any.
    pub keywords: Vec<String>,
    /// SPDX license string, when the record provides one. Added to the
    /// search shape so a GUI can show it without a second round-trip;
    /// `api_version` stays 1 (additive field, `None` when absent).
    #[serde(default)]
    pub license: Option<String>,
    /// crates.io category slugs, e.g. `command-line-utilities`.
    /// A GUI files the crate under a sidebar category from these.
    #[serde(default)]
    pub categories: Vec<String>,
    /// Homepage URL, if set.
    #[serde(default)]
    pub homepage: Option<String>,
    /// Documentation URL, if set.
    #[serde(default)]
    pub documentation: Option<String>,
    /// Repository URL, if set.
    #[serde(default)]
    pub repository: Option<String>,
}

/// One released version of a crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateVersionInfo {
    /// Version string, e.g. `0.14.0`.
    pub version: String,
    /// Downloads of this version.
    pub downloads: u64,
    /// Whether this version was yanked.
    pub yanked: bool,
    /// SPDX license string; `None` when crates.io has none.
    pub license: Option<String>,
    /// sha256 of the `.crate` file, from the crates.io version record.
    /// This is the checksum an install verifies the download against.
    pub checksum: String,
    /// Release timestamp from the crates.io version record, when
    /// present (a GUI shows it in the recent-versions list).
    #[serde(default)]
    pub created_at: Option<String>,
}

/// Full detail for one crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateDetail {
    /// Crate name.
    pub name: String,
    /// Short description; `None` when crates.io has none.
    pub description: Option<String>,
    /// Total downloads across all versions.
    pub downloads: u64,
    /// Downloads in the recent window crates.io reports.
    pub recent_downloads: u64,
    /// Newest (default) version.
    pub newest_version: String,
    /// Homepage URL, if set.
    pub homepage: Option<String>,
    /// Repository URL, if set.
    pub repository: Option<String>,
    /// Documentation URL, if set.
    pub documentation: Option<String>,
    /// SPDX license of the newest version; `None` when unset.
    pub license: Option<String>,
    /// Keywords, if any.
    pub keywords: Vec<String>,
    /// Categories, if any.
    pub categories: Vec<String>,
    /// Released versions, newest first. May be empty if the API
    /// returned no version list.
    pub versions: Vec<CrateVersionInfo>,
    /// Number of normal (non-dev, non-build) dependencies of the
    /// newest version.
    pub dependency_count: usize,
}

/// One installed app, as the store records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledApp {
    /// Reverse-DNS app id, e.g. `org.example.Hello`.
    pub app_id: String,
    /// Crate/app name.
    pub name: String,
    /// Installed version.
    pub version: String,
    /// Toolchain runtime ref the app was built with, e.g. `stable-1.99.1`.
    pub toolchain: String,
    /// Target triple the app was built for.
    pub target: String,
    /// Branch, usually `stable`.
    pub branch: String,
    /// Binary file name.
    pub binary_name: String,
    /// sha256 of the deployed binary.
    pub binary_sha256: String,
    /// Unix time the version was installed.
    pub installed_at_unix: u64,
}

impl From<AppMeta> for InstalledApp {
    fn from(m: AppMeta) -> Self {
        Self {
            app_id: m.app_id,
            name: m.name,
            version: m.version,
            toolchain: m.toolchain,
            target: m.target,
            branch: m.branch,
            binary_name: m.binary_name,
            binary_sha256: m.binary_sha256,
            installed_at_unix: m.installed_at_unix,
        }
    }
}

/// One registered toolchain runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    /// Runtime ref, e.g. `stable-1.99.1`.
    pub toolchain: String,
    /// Full rustc version string.
    pub rustc_version: String,
    /// Installed components found on disk.
    pub components: Vec<String>,
    /// Installed target triples (runtime extensions).
    pub targets: Vec<String>,
}

impl From<Runtime> for RuntimeInfo {
    fn from(r: Runtime) -> Self {
        Self {
            toolchain: r.toolchain,
            rustc_version: r.rustc_version,
            components: r.components,
            targets: r.targets,
        }
    }
}

/// Where an app comes from, for [`Api::install`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallSource {
    /// A source directory containing `rustpack.toml` + `Cargo.toml` + `Cargo.lock`.
    Dir(PathBuf),
    /// A `.rpk` bundle (hashes verified on unpack).
    Bundle(PathBuf),
    /// A `.crate` file.
    CrateFile(PathBuf),
    /// A crates.io ref: crate name + version (`"latest"` resolves to
    /// the newest stable version).
    CrateName {
        /// Crate name on crates.io.
        name: String,
        /// Version, or `"latest"`.
        version: String,
    },
}

/// Options for [`Api::install`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallOptions {
    /// Build offline: fail if a dependency is missing from the cache
    /// instead of downloading it.
    pub offline: bool,
    /// Build without the sandbox (prints a warning; never silent).
    pub no_sandbox: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self { offline: false, no_sandbox: false }
    }
}

/// What [`Api::install`] produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallOutcome {
    /// Reverse-DNS app id of the installed app.
    pub app_id: String,
    /// Installed version.
    pub version: String,
    /// sha256 of the deployed binary.
    pub binary_sha256: String,
    /// Path of the deployed binary in the store.
    pub binary_path: PathBuf,
    /// Toolchain the app was built with.
    pub toolchain: String,
}

/// What [`Api::run_app`] / [`RunningApp::wait`] produced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunOutcome {
    /// Reverse-DNS app id that ran.
    pub app_id: String,
    /// OS process id of the app while it ran.
    pub pid: u32,
    /// Exit code, or `None` when the app was killed by a signal.
    pub exit_code: Option<i32>,
}

/// Captured output of an app run (see [`Api::run_app_captured`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOutput {
    /// Reverse-DNS app id that ran.
    pub app_id: String,
    /// OS process id of the app while it ran.
    pub pid: u32,
    /// Exit code, or `None` when the app was killed by a signal.
    pub exit_code: Option<i32>,
    /// Bytes written to stdout.
    pub stdout: Vec<u8>,
    /// Bytes written to stderr.
    pub stderr: Vec<u8>,
}

impl RunOutput {
    /// stdout as lossy UTF-8 text.
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    /// stderr as lossy UTF-8 text.
    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

/// The result of [`Api::info`]: either an installed app or a crates.io
/// crate. The rule is: when the argument is an installed app id, the
/// installed app wins; otherwise the argument is looked up as a crate
/// name on crates.io.
#[derive(Debug, Clone)]
pub enum InfoResult {
    /// An installed app, with its manifest (for permissions).
    Installed {
        /// Store metadata for the installed app.
        meta: AppMeta,
        /// The app's manifest, as deployed.
        manifest: Manifest,
    },
    /// A crate on crates.io.
    Crate(CrateDetail),
}

impl InfoResult {
    /// Stable machine-readable JSON for this result. Always carries
    /// `"api_version": 1` and a `"kind"` of `"installed_app"` or `"crate"`.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            InfoResult::Installed { meta, manifest } => {
                let perms = manifest.permissions();
                serde_json::json!({
                    "api_version": API_VERSION,
                    "kind": "installed_app",
                    "app_id": meta.app_id,
                    "name": meta.name,
                    "version": meta.version,
                    "ref": format!("{}/{}/{}", meta.app_id, meta.target, meta.branch),
                    "toolchain": meta.toolchain,
                    "binary": meta.binary_name,
                    "binary_sha256": meta.binary_sha256,
                    "installed_at_unix": meta.installed_at_unix,
                    "network": perms.network,
                    "filesystem": perms.filesystem,
                    "env": perms.env,
                    "devices": perms.devices,
                    "registry": perms.registry,
                })
            }
            InfoResult::Crate(detail) => crate_detail_json(detail),
        }
    }
}

// ---------------------------------------------------------------------------
// crates.io HTTP (curl, like rustpack-registry's download path)
// ---------------------------------------------------------------------------

/// GET `url` with curl and return the response body as text. The
/// crates.io API requires a User-Agent, so one is always sent.
/// A non-2xx HTTP status is an error that names the status code
/// (a 404 means "no such crate", not "offline").
pub fn curl_get(url: &str) -> Result<String, String> {
    let out = std::process::Command::new("curl")
        .args(["-fsSL", "-A", USER_AGENT, "--max-time", "60", "-w", "\n%{http_code}", url])
        .output()
        .map_err(|e| format!("curl is required to reach crates.io and could not be run: {e}"))?;
    let raw = String::from_utf8_lossy(&out.stdout);
    let (body, code) = match raw.rsplit_once('\n') {
        Some((b, c)) => (b.to_string(), c.trim().to_string()),
        None => (raw.into_owned(), String::new()),
    };
    if !out.status.success() {
        if code == "404" {
            return Err(format!("crates.io returned HTTP 404 for {url} (no such crate or version)"));
        }
        return Err(format!(
            "crates.io request to {url} failed (curl exit {}, HTTP {code}): {} — is the machine online?",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(body)
}

/// Percent-encode a query string value (RFC 3986 unreserved set kept).
pub fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn json_str(v: &serde_json::Value, key: &str) -> Option<String> {
    v.get(key).and_then(|x| x.as_str()).map(|s| s.to_string())
}

fn json_u64(v: &serde_json::Value, key: &str) -> u64 {
    v.get(key).and_then(|x| x.as_u64()).unwrap_or(0)
}

/// Keywords/categories arrive either as plain strings or as objects
/// with a `keyword` / `category` field; tolerate both, and `null`.
fn json_word_list(v: &serde_json::Value, key: &str) -> Vec<String> {
    let mut out = vec![];
    if let Some(arr) = v.get(key).and_then(|x| x.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                out.push(s.to_string());
            } else if let Some(s) = item.get("keyword").and_then(|x| x.as_str()) {
                out.push(s.to_string());
            } else if let Some(s) = item.get("category").and_then(|x| x.as_str()) {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// Parse a crates.io search response body (`{"crates": [...], ...}`)
/// into summaries. Missing `description` / `keywords` / counts are
/// tolerated (they become `None` / empty / 0) — the API omits them for
/// some crates.
pub fn parse_search_response(text: &str) -> Result<Vec<CrateSummary>, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("cannot parse crates.io search response: {e}"))?;
    let mut out = vec![];
    if let Some(arr) = v.get("crates").and_then(|x| x.as_array()) {
        for c in arr {
            let name = match json_str(c, "name") {
                Some(n) => n,
                None => continue, // a nameless entry is not a usable result
            };
            let newest_version = json_str(c, "default_version")
                .or_else(|| json_str(c, "max_stable_version"))
                .or_else(|| json_str(c, "max_version"))
                .unwrap_or_default();
            out.push(CrateSummary {
                name,
                description: json_str(c, "description"),
                downloads: json_u64(c, "downloads"),
                recent_downloads: json_u64(c, "recent_downloads"),
                newest_version,
                keywords: json_word_list(c, "keywords"),
                license: json_str(c, "license"),
                categories: json_word_list(c, "categories"),
                homepage: json_str(c, "homepage"),
                documentation: json_str(c, "documentation"),
                repository: json_str(c, "repository"),
            });
        }
    }
    Ok(out)
}

/// Parse a crates.io crate response body (`{"crate": {...},
/// "versions": [...], ...}`) into a [`CrateDetail`]. `dependency_count`
/// is supplied by the caller (it comes from a separate API call).
pub fn parse_crate_detail_response(text: &str, dependency_count: usize) -> Result<CrateDetail, String> {
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("cannot parse crates.io crate response: {e}"))?;
    let c = v
        .get("crate")
        .ok_or_else(|| "crates.io response has no \"crate\" object".to_string())?;
    let name = json_str(c, "name")
        .ok_or_else(|| "crates.io crate object has no name".to_string())?;
    let newest_version = json_str(c, "default_version")
        .or_else(|| json_str(c, "max_stable_version"))
        .or_else(|| json_str(c, "max_version"))
        .unwrap_or_default();
    let mut versions = vec![];
    if let Some(arr) = v.get("versions").and_then(|x| x.as_array()) {
        for ver in arr {
            let Some(num) = json_str(ver, "num") else { continue };
            versions.push(CrateVersionInfo {
                version: num,
                downloads: json_u64(ver, "downloads"),
                yanked: ver.get("yanked").and_then(|x| x.as_bool()).unwrap_or(false),
                license: json_str(ver, "license"),
                checksum: json_str(ver, "checksum").unwrap_or_default(),
                created_at: json_str(ver, "created_at"),
            });
        }
    }
    // Newest-first ordering (the API already returns it that way, but
    // do not trust ordering for the license lookup).
    let license = versions
        .iter()
        .find(|x| x.version == newest_version)
        .and_then(|x| x.license.clone())
        .or_else(|| versions.first().and_then(|x| x.license.clone()));
    Ok(CrateDetail {
        name,
        description: json_str(c, "description"),
        downloads: json_u64(c, "downloads"),
        recent_downloads: json_u64(c, "recent_downloads"),
        newest_version,
        homepage: json_str(c, "homepage"),
        repository: json_str(c, "repository"),
        documentation: json_str(c, "documentation"),
        license,
        keywords: json_word_list(&v, "keywords"),
        categories: json_word_list(&v, "categories"),
        versions,
        dependency_count,
    })
}

/// Parse a crates.io single-version response (`{"version": {...}}`)
/// into `(version, checksum)`.
pub fn parse_version_record(text: &str) -> Result<(String, String), String> {
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("cannot parse crates.io version response: {e}"))?;
    let ver = v
        .get("version")
        .ok_or_else(|| "crates.io response has no \"version\" object".to_string())?;
    let num = json_str(ver, "num")
        .ok_or_else(|| "crates.io version object has no \"num\"".to_string())?;
    let checksum = json_str(ver, "checksum")
        .ok_or_else(|| "crates.io version object has no \"checksum\"".to_string())?;
    Ok((num, checksum))
}

/// Count the normal (non-dev, non-build) dependencies in a crates.io
/// dependencies response body (`{"dependencies": [...]}`).
pub fn parse_dependency_count(text: &str) -> Result<usize, String> {
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("cannot parse crates.io dependencies response: {e}"))?;
    let mut count = 0;
    if let Some(arr) = v.get("dependencies").and_then(|x| x.as_array()) {
        for d in arr {
            if d.get("kind").and_then(|x| x.as_str()).unwrap_or("normal") == "normal" {
                count += 1;
            }
        }
    }
    Ok(count)
}

// ---------------------------------------------------------------------------
// JSON output (stable contract; see the top-level README)
// ---------------------------------------------------------------------------

/// Machine-readable search result. Shape:
/// `{"api_version":1,"query":str,"category":str|null,"sort":str,
/// "results":[{name,description|null,downloads,recent_downloads,
/// newest_version,keywords[],license|null,categories[],homepage|null,
/// documentation|null,repository|null}]}`.
/// The license/categories/link fields are additive (added for GUI
/// clients that file and label results without a second round-trip);
/// `api_version` stays 1. Note crates.io itself omits
/// keywords/categories/license on search responses (they arrive as
/// `[]`/`null`); a client that needs per-crate categories browses
/// with a `category` filter (see `search_crates_in_category`) and
/// reads full label/link fields from `info` instead.
pub fn search_results_json(
    query: &str,
    sort: SearchSort,
    category: Option<&str>,
    results: &[CrateSummary],
) -> serde_json::Value {
    serde_json::json!({
        "api_version": API_VERSION,
        "query": query,
        "category": category,
        "sort": sort.as_str(),
        "results": results,
    })
}

/// Machine-readable crate detail. Shape: `{"api_version":1,
/// "kind":"crate","name":str,"description":str|null,"downloads":n,
/// "recent_downloads":n,"newest_version":str,"homepage":str|null,
/// "repository":str|null,"documentation":str|null,"license":str|null,
/// "keywords":[],"categories":[],"versions":[{version,downloads,
/// yanked,license,checksum,created_at|null}],"dependency_count":n}`.
pub fn crate_detail_json(detail: &CrateDetail) -> serde_json::Value {
    serde_json::json!({
        "api_version": API_VERSION,
        "kind": "crate",
        "name": detail.name,
        "description": detail.description,
        "downloads": detail.downloads,
        "recent_downloads": detail.recent_downloads,
        "newest_version": detail.newest_version,
        "homepage": detail.homepage,
        "repository": detail.repository,
        "documentation": detail.documentation,
        "license": detail.license,
        "keywords": detail.keywords,
        "categories": detail.categories,
        "versions": detail.versions,
        "dependency_count": detail.dependency_count,
    })
}

/// Machine-readable installed-apps list. Shape:
/// `{"api_version":1,"apps":[{app_id,name,version,toolchain,target,
/// branch,binary_name,binary_sha256,installed_at_unix}],
/// "runtimes":[{toolchain,rustc_version,components,targets}]}`.
pub fn installed_apps_json(apps: &[InstalledApp], runtimes: &[RuntimeInfo]) -> serde_json::Value {
    serde_json::json!({
        "api_version": API_VERSION,
        "apps": apps,
        "runtimes": runtimes,
    })
}

/// Machine-readable toolchain list. Shape:
/// `{"api_version":1,"runtimes":[{toolchain,rustc_version,
/// components,targets}]}`.
pub fn toolchains_json(runtimes: &[RuntimeInfo]) -> serde_json::Value {
    serde_json::json!({
        "api_version": API_VERSION,
        "runtimes": runtimes,
    })
}

/// Machine-readable permissions for one installed app. Shape:
/// `{"api_version":1,"app_id":str,"network":"none"|"crates-io-only"|
/// "full","filesystem":[{path,access:"read"|"write"}],"env":[names],
/// "devices":[],"registry":bool}`.
/// The `network` / `filesystem` spellings are the same kebab-case /
/// lowercase values the manifest (`rustpack.toml`) uses, so a client
/// can round-trip this JSON back through `permissions set` unchanged.
pub fn permissions_json(app_id: &str, perms: &Permissions) -> serde_json::Value {
    serde_json::json!({
        "api_version": API_VERSION,
        "app_id": app_id,
        "network": perms.network,
        "filesystem": perms.filesystem,
        "env": perms.env,
        "devices": perms.devices,
        "registry": perms.registry,
    })
}

/// Parse a permissions JSON document (the shape
/// [`permissions_json`] produces) back into `(app_id, Permissions)`.
/// Unknown extra fields are ignored; missing fields take the
/// [`Permissions`] defaults. Validation is the caller's job
/// ([`validate_permissions`] / `Api::set_permissions`).
pub fn parse_permissions_json(text: &str) -> Result<(String, Permissions), String> {
    let v: serde_json::Value = serde_json::from_str(text)
        .map_err(|e| format!("cannot parse permissions JSON: {e}"))?;
    if v.get("api_version").and_then(|x| x.as_u64()) != Some(API_VERSION as u64) {
        return Err(format!(
            "permissions JSON has api_version {:?}, expected {}",
            v.get("api_version"),
            API_VERSION
        ));
    }
    let app_id = json_str(&v, "app_id")
        .ok_or_else(|| "permissions JSON has no \"app_id\"".to_string())?;
    let perms: Permissions = serde_json::from_value(v.clone())
        .map_err(|e| format!("cannot parse permissions object: {e}"))?;
    Ok((app_id, perms))
}

// ---------------------------------------------------------------------------
// The API entry point
// ---------------------------------------------------------------------------

/// The rustpack API, bound to one store on disk.
///
/// Create with [`Api::from_env`] (the real store,
/// `$XDG_DATA_HOME/rustpack` or `~/.local/share/rustpack`) or
/// [`Api::at`] (an explicit root, used by tests and fixtures).
#[derive(Debug, Clone)]
pub struct Api {
    store: Store,
}

impl Api {
    /// Open the API against the store from the environment.
    pub fn from_env() -> Result<Self, String> {
        let store = Store::from_env();
        store.ensure_dirs()?;
        Ok(Self { store })
    }

    /// Open the API against an explicit store root (tests, fixtures).
    pub fn at(root: PathBuf) -> Self {
        let store = Store::at(root);
        let _ = store.ensure_dirs();
        Self { store }
    }

    /// The underlying store.
    pub fn store(&self) -> &Store {
        &self.store
    }

    // -- store search -------------------------------------------------------

    /// Build the crates.io search URL for a query, an optional
    /// category filter, a sort order and a limit. An empty query is a
    /// browse-all listing (no `q=` param); a category scopes the
    /// listing to that crates.io category slug. Factored out so the
    /// URL shape is unit-testable without network access.
    pub fn search_url(
        query: &str,
        category: Option<&str>,
        sort: SearchSort,
        limit: usize,
    ) -> String {
        let limit = limit.clamp(1, 100);
        let mut url = format!(
            "{CRATES_IO_API}/crates?per_page={}&sort={}",
            limit,
            sort.as_api_param()
        );
        let query = query.trim();
        if !query.is_empty() {
            url.push_str(&format!("&q={}", url_encode(query)));
        }
        if let Some(cat) = category {
            let cat = cat.trim();
            if !cat.is_empty() {
                url.push_str(&format!("&category={}", url_encode(cat)));
            }
        }
        url
    }

    /// Search crates.io for `query`, sorted by `sort`, returning at
    /// most `limit` results (clamped to 1..=100). An empty query
    /// lists all crates (browse-all). Live network call.
    pub fn search_crates(
        &self,
        query: &str,
        sort: SearchSort,
        limit: usize,
    ) -> Result<Vec<CrateSummary>, String> {
        let body = curl_get(&Self::search_url(query, None, sort, limit))?;
        parse_search_response(&body)
    }

    /// List crates in one crates.io category (e.g.
    /// `command-line-utilities`), sorted by `sort`, at most `limit`
    /// results. The search endpoint does not return per-crate
    /// categories, so this category-scoped listing is how a client
    /// browses by category. Live network call.
    pub fn search_crates_in_category(
        &self,
        category: &str,
        sort: SearchSort,
        limit: usize,
    ) -> Result<Vec<CrateSummary>, String> {
        if category.trim().is_empty() {
            return Err("category must not be empty".to_string());
        }
        let body = curl_get(&Self::search_url("", Some(category), sort, limit))?;
        parse_search_response(&body)
    }

    /// Fetch full detail for crate `name` from crates.io: description,
    /// versions, license, links, and the normal-dependency count.
    /// Live network call.
    pub fn crate_detail(&self, name: &str) -> Result<CrateDetail, String> {
        validate_crate_name(name)?;
        let body = curl_get(&format!("{CRATES_IO_API}/crates/{}", url_encode(name)))?;
        // The newest version's dependency list is a second call.
        let probe = parse_crate_detail_response(&body, 0)?;
        let newest = probe.newest_version.clone();
        let dep_body = curl_get(&format!(
            "{CRATES_IO_API}/crates/{}/{}/dependencies",
            url_encode(name),
            url_encode(&newest)
        ))?;
        let dependency_count = parse_dependency_count(&dep_body)?;
        parse_crate_detail_response(&body, dependency_count)
    }

    /// Fetch the crates.io version record for `name` `version` and
    /// return its checksum — the value a download is verified against.
    pub fn crate_version_checksum(&self, name: &str, version: &str) -> Result<String, String> {
        validate_crate_name(name)?;
        let body = curl_get(&format!(
            "{CRATES_IO_API}/crates/{}/{}",
            url_encode(name),
            url_encode(version)
        ))?;
        let (num, checksum) = parse_version_record(&body)?;
        if num != version {
            return Err(format!(
                "crates.io returned version {num} for requested {name} {version}"
            ));
        }
        Ok(checksum)
    }

    // -- installed apps -----------------------------------------------------

    /// List installed apps, sorted by app id.
    pub fn list_installed(&self) -> Vec<InstalledApp> {
        self.store.list_apps().into_iter().map(InstalledApp::from).collect()
    }

    /// List registered toolchain runtimes, sorted by ref.
    pub fn list_toolchains(&self) -> Vec<RuntimeInfo> {
        self.store.list_runtimes().into_iter().map(RuntimeInfo::from).collect()
    }

    /// Detail for one installed app, or — when the argument is not an
    /// installed app id — detail for a crate of that name on crates.io.
    /// Installed apps win: if the argument is installed, the crate
    /// lookup is never attempted.
    pub fn info(&self, id_or_name: &str) -> Result<InfoResult, String> {
        if let Ok(meta) = self.store.app_info(id_or_name) {
            let manifest = self.store.app_manifest(id_or_name)?;
            return Ok(InfoResult::Installed { meta, manifest });
        }
        match self.crate_detail(id_or_name) {
            Ok(detail) => Ok(InfoResult::Crate(detail)),
            Err(e) => Err(format!(
                "{id_or_name:?} is not an installed app, and the crates.io lookup failed: {e}"
            )),
        }
    }

    /// Remove an installed app.
    pub fn uninstall_app(&self, app_id: &str) -> Result<(), String> {
        self.store.uninstall(app_id)
    }

    // -- permissions ----------------------------------------------------------

    /// Read an installed app's permissions.
    pub fn get_permissions(&self, app_id: &str) -> Result<Permissions, String> {
        Ok(self.store.app_manifest(app_id)?.permissions())
    }

    /// Set an installed app's permissions, after validation (see
    /// [`validate_permissions`]). The app's deployed `rustpack.toml`
    /// is rewritten; nothing else changes.
    pub fn set_permissions(&self, app_id: &str, permissions: Permissions) -> Result<(), String> {
        validate_permissions(&permissions)?;
        let mut manifest = self.store.app_manifest(app_id)?;
        manifest.permissions = PermissionsSection {
            network: permissions.network,
            filesystem: permissions.filesystem.clone(),
            env: permissions.env.clone(),
            devices: permissions.devices.clone(),
            registry: permissions.registry,
        };
        // Re-validate the whole manifest before writing it back.
        manifest.validate()?;
        let text = toml::to_string(&manifest)
            .map_err(|e| format!("cannot serialize manifest: {e}"))?;
        let path = self.store.app_dir(app_id).join("current").join("rustpack.toml");
        std::fs::write(&path, text)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(())
    }

    // -- toolchains -----------------------------------------------------------

    /// Register the locally installed rustc as a runtime ref.
    /// `version` is like `1.99.1`, `stable-1.99.1`, or `stable` for the
    /// current one; `None` also means the current one.
    pub fn register_toolchain(&self, version: Option<&str>) -> Result<RuntimeInfo, String> {
        let detected = installed_rustc_version()?;
        let toolchain = match version {
            None | Some("stable") => ToolchainRef::parse(&format!("stable-{detected}"))?,
            Some(v) => {
                let t = ToolchainRef::parse(v)?;
                if t.version != detected {
                    return Err(format!(
                        "requested toolchain {} but the installed rustc is {detected}; install {} first (rustup toolchain install {0})",
                        t, t.version
                    ));
                }
                t
            }
        };
        let rustc_version = {
            let rustc = tool_path("rustc").unwrap();
            let out = std::process::Command::new(rustc)
                .arg("--version")
                .output()
                .map_err(|e| e.to_string())?;
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let triple = rustpack_core::current_target_triple();
        let mut components: Vec<String> = vec![];
        let mut targets: Vec<String> = vec![];
        let rustup = rustup_home();
        if let Some(dir) = builder::find_toolchain_dir(&rustup, &toolchain, &triple) {
            for bin in ["rustc", "cargo", "clippy-driver", "rustfmt", "rust-analyzer"] {
                if dir.join("bin").join(bin).exists() {
                    components.push(bin.to_string());
                }
            }
            if dir.join("lib/rustlib/src/rust/library").exists()
                || dir.join("lib/rustlib/src").exists()
            {
                components.push("rust-src".to_string());
            }
            if let Ok(rd) = std::fs::read_dir(dir.join("lib/rustlib")) {
                for e in rd.flatten() {
                    let n = e.file_name().to_string_lossy().to_string();
                    if e.path().is_dir() && rustpack_core::validate_target_triple(&n).is_ok() {
                        targets.push(n);
                    }
                }
            }
        }
        if components.is_empty() {
            for bin in ["rustc", "cargo", "clippy-driver", "rustfmt"] {
                if tool_path(bin).is_some() {
                    components.push(bin.to_string());
                }
            }
        }
        if targets.is_empty() {
            targets.push(triple);
        }
        components.sort();
        components.dedup();
        targets.sort();
        targets.dedup();
        let runtime = Runtime {
            toolchain: toolchain.to_string(),
            rustc_version,
            components,
            targets,
        };
        self.store.register_runtime(&runtime)?;
        Ok(RuntimeInfo::from(runtime))
    }

    /// Remove every runtime no installed app uses. Returns the refs removed.
    pub fn prune_toolchains(&self) -> Result<Vec<String>, String> {
        let keep: Vec<String> =
            self.store.list_apps().iter().map(|a| a.toolchain.clone()).collect();
        self.store.prune_runtimes(&keep)
    }
}

// ---------------------------------------------------------------------------
// Install / run (the CLI wraps these)
// ---------------------------------------------------------------------------

impl Api {
    /// Install an app from any [`InstallSource`].
    ///
    /// * `Dir` — build the source dir as-is.
    /// * `Bundle` — verify every file hash, then build.
    /// * `CrateFile` — unpack the `.crate`, synthesize a manifest when
    ///   the crate ships none, then build.
    /// * `CrateName` — download the `.crate` from crates.io, verify
    ///   its sha256 against the checksum in the crates.io version
    ///   record, then install it exactly like a `.crate` file.
    ///
    /// Every path verifies the `Cargo.lock` and builds in the sandbox
    /// (unless `opts.no_sandbox`) via `rustpack-builder`.
    pub fn install(&self, source: &InstallSource, opts: &InstallOptions) -> Result<InstallOutcome, String> {
        let work = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dir: PathBuf = match source {
            InstallSource::Dir(d) => d.clone(),
            InstallSource::Bundle(p) => {
                let dest = work.path().join("app");
                unpack_bundle(p, &dest)?;
                dest
            }
            InstallSource::CrateFile(p) => {
                let dest = work.path().join("app");
                let cargo = extract_crate(p, &dest)?;
                let inner = inner_dir(&dest).unwrap_or(dest.clone());
                if !inner.join("rustpack.toml").exists() {
                    synthesize_manifest(&inner, &cargo)?;
                }
                inner
            }
            InstallSource::CrateName { name, version } => {
                return self.install_crate(name, version, opts);
            }
        };
        self.install_dir(&dir, opts)
    }

    /// Install `name@version` from crates.io. `version` may be
    /// `"latest"`, which resolves to the newest stable version. The
    /// downloaded `.crate` is verified against the checksum in the
    /// crates.io version record before anything is unpacked, and the
    /// crate's `Cargo.lock` is verified by the builder before the
    /// sandboxed build runs.
    pub fn install_crate(&self, name: &str, version: &str, opts: &InstallOptions) -> Result<InstallOutcome, String> {
        validate_crate_name(name)?;
        let version = if version == "latest" {
            self.crate_detail(name)?.newest_version
        } else {
            version.to_string()
        };
        if version.is_empty() {
            return Err("crate version must not be empty".to_string());
        }
        // 1. Checksum from the crates.io version record, then download.
        let expected = self.crate_version_checksum(name, &version)?;
        let crate_store = CrateStore::new(self.store.registry_root());
        let actual = download_crate(name, &version, &crate_store)?;
        if actual != expected {
            let _ = std::fs::remove_file(crate_store.crate_path(name, &version));
            return Err(format!(
                "checksum mismatch for {name} {version}: crates.io says {expected}, downloaded .crate hashes to {actual} — refusing to install"
            ));
        }
        // 2. Unpack + synthesize a manifest when the crate ships none.
        let work = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dest = work.path().join("app");
        let cargo = extract_crate(&crate_store.crate_path(name, &version), &dest)?;
        let inner = inner_dir(&dest).unwrap_or(dest.clone());
        if !inner.join("rustpack.toml").exists() {
            synthesize_manifest(&inner, &cargo)?;
        }
        self.install_dir(&inner, opts)
    }

    fn install_dir(&self, dir: &Path, opts: &InstallOptions) -> Result<InstallOutcome, String> {
        let manifest = Manifest::load(&dir.join("rustpack.toml"))?;
        let cargo = CargoManifest::load(&dir.join("Cargo.toml"))?;
        rustpack_core::check_agreement(&manifest, &cargo)?;
        // When building online, pre-seed the host cargo registry cache
        // (`cargo fetch --locked`) so the sandboxed build — whose
        // CARGO_HOME bind is read-only — can run offline against it.
        // The builder separately verifies every lockfile checksum
        // against the rustpack registry cache.
        if !opts.offline {
            seed_cargo_cache(dir, &manifest.app.toolchain)?;
        }
        let outcome = builder::build(&BuildRequest {
            source_dir: dir.to_path_buf(),
            store: self.store.clone(),
            offline: opts.offline,
            no_sandbox: opts.no_sandbox,
            extra_cargo_args: vec![],
        })?;
        let deployed = self.store.deploy_app(&manifest, "stable", &outcome.binary_path, &outcome.binary_sha256)?;
        let _ = std::fs::remove_dir_all(&outcome.scratch_dir);
        Ok(InstallOutcome {
            app_id: manifest.app.id,
            version: manifest.app.version,
            binary_sha256: outcome.binary_sha256,
            binary_path: deployed,
            toolchain: outcome.rustc_version,
        })
    }

    /// Run an installed app in its sandbox, inheriting stdio, and wait
    /// for it to exit. A non-zero exit is an error (the message names
    /// the status), matching the CLI's historical behaviour.
    pub fn run_app(&self, app_id: &str, args: &[String], no_sandbox: bool) -> Result<RunOutcome, String> {
        let running = self.spawn_app(app_id, args, no_sandbox)?;
        let pid = running.pid();
        let outcome = running.wait()?;
        match outcome.exit_code {
            Some(0) => Ok(outcome),
            Some(code) => Err(format!("{app_id} (pid {pid}) exited with status {code}")),
            None => Err(format!("{app_id} (pid {pid}) was terminated by a signal")),
        }
    }

    /// Run an installed app in its sandbox and capture its stdout and
    /// stderr. Unlike [`Api::run_app`], a non-zero exit is *not* an
    /// error — the exit code is in the returned [`RunOutput`].
    pub fn run_app_captured(&self, app_id: &str, args: &[String], no_sandbox: bool) -> Result<RunOutput, String> {
        let (config, guest_binary, scratch_home) = self.build_run_config(app_id, no_sandbox)?;
        let pid_holder = std::cell::Cell::new(0u32);
        let out = run_captured_with_pid(&config, &guest_binary, args, no_sandbox, &pid_holder)
            .map_err(|e| format!("failed to run {app_id}: {e}"))?;
        let _ = std::fs::remove_dir_all(&scratch_home);
        Ok(RunOutput {
            app_id: app_id.to_string(),
            pid: pid_holder.get(),
            exit_code: out.status.code(),
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    /// Spawn an installed app in its sandbox and return a handle: the
    /// app keeps running until [`RunningApp::wait`] or
    /// [`RunningApp::close`] is called. The handle tracks the app's
    /// PID; dropping it kills the app.
    pub fn spawn_app(&self, app_id: &str, args: &[String], no_sandbox: bool) -> Result<RunningApp, String> {
        let (config, guest_binary, scratch_home) = self.build_run_config(app_id, no_sandbox)?;
        let child = spawn_sandboxed_inherit(&config, &guest_binary, args, no_sandbox)
            .map_err(|e| format!("failed to run {app_id}: {e}"))?;
        Ok(RunningApp {
            child,
            app_id: app_id.to_string(),
            stage_root: config.stage_root(),
            scratch_home: Some(scratch_home),
        })
    }

    /// Build the sandbox config for running an installed app. Shared
    /// by `run_app`, `run_app_captured` and `spawn_app`.
    fn build_run_config(
        &self,
        app_id: &str,
        no_sandbox: bool,
    ) -> Result<(SandboxConfig, String, PathBuf), String> {
        let _ = no_sandbox; // kept for signature parity; sandbox::run_* takes the flag
        let meta = self.store.app_info(app_id)?;
        let manifest = self.store.app_manifest(app_id)?;
        let _binary = self.store.current_binary(app_id)?; // fail early if the deployment is broken
        let perms = manifest.permissions();
        let stage_id = sandbox::new_stage_id();
        let stage = format!("/dev/shm/rustpack-{stage_id}");
        let guest_binary = format!("{}/app/bin/{}", stage, meta.binary_name);
        let scratch_home = self
            .store
            .scratch_dir(&format!("run-{app_id}-{}", std::process::id()))?;
        let mut config = SandboxConfig::new(stage_id);
        config.network = perms.network;
        config.allow_home = perms.allows_home();
        config.env_allowlist = perms.env.clone();
        config.scratch_home_host = Some(scratch_home.clone());
        config.app_dir = Some(
            self.store
                .app_dir(app_id)
                .join("current")
                .canonicalize()
                .unwrap_or_else(|_| self.store.app_dir(app_id).join("current")),
        );
        config.extra_env = vec![
            ("RUSTPACK_APP_ID".into(), app_id.to_string()),
            ("RUSTUP_TOOLCHAIN".into(), meta.toolchain.clone()),
        ];
        if perms.registry {
            config.cargo_home_host = Some(home_dir().join(".cargo"));
        }
        Ok((config, guest_binary, scratch_home))
    }

    /// Scaffold a new Rust app (Cargo.toml + Cargo.lock + rustpack.toml
    /// + src/main.rs) in `dir`.
    pub fn init_app(&self, dir: &Path, id: Option<&str>) -> Result<String, String> {
        cmd_init_inner(dir, id)
    }

    /// Pack an app dir into a `.rpk` bundle (tar.gz with per-file
    /// sha256 hashes). Returns the bundle path written.
    pub fn build_bundle(&self, app_dir: &Path, output: Option<&Path>) -> Result<PathBuf, String> {
        cmd_build_bundle_inner(app_dir, output)
    }
}

/// A running app spawned by [`Api::spawn_app`].
///
/// Tracks the app's PID; [`RunningApp::wait`] blocks until it exits,
/// [`RunningApp::close`] terminates it. Dropping the handle kills the
/// app and cleans up its sandbox staging dirs.
pub struct RunningApp {
    child: Child,
    app_id: String,
    stage_root: String,
    scratch_home: Option<PathBuf>,
}

impl RunningApp {
    /// The app id.
    pub fn app_id(&self) -> &str {
        &self.app_id
    }

    /// OS process id of the app.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    fn cleanup(&mut self) {
        let _ = std::fs::remove_dir_all(&self.stage_root);
        if let Some(home) = self.scratch_home.take() {
            let _ = std::fs::remove_dir_all(&home);
        }
    }

    /// Wait for the app to exit and clean up its staging dirs.
    pub fn wait(mut self) -> Result<RunOutcome, String> {
        let status = self.child.wait().map_err(|e| format!("waiting for {}: {e}", self.app_id))?;
        let outcome = RunOutcome {
            app_id: self.app_id.clone(),
            pid: self.child.id(),
            exit_code: status.code(),
        };
        self.cleanup();
        Ok(outcome)
    }

    /// Terminate the app, wait for it to die, and clean up.
    pub fn close(mut self) -> Result<RunOutcome, String> {
        let _ = self.child.kill();
        self.wait()
    }
}

impl Drop for RunningApp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.cleanup();
    }
}

impl std::fmt::Debug for RunningApp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningApp")
            .field("app_id", &self.app_id)
            .field("pid", &self.child.id())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Validation
// ---------------------------------------------------------------------------

/// Validate a crates.io crate name: 1-64 chars, lowercase ASCII
/// alphanumerics, `-` and `_`, starting with a letter or digit.
pub fn validate_crate_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 64 {
        return Err(format!("invalid crate name {name:?}: must be 1-64 characters"));
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphanumeric() || !first.is_ascii_lowercase() && !first.is_ascii_digit() {
        return Err(format!("invalid crate name {name:?}: must start with a letter or digit"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid crate name {name:?}: only lowercase letters, digits, '-' and '_' are allowed"
        ));
    }
    Ok(())
}

/// Validate a [`Permissions`] value before it is stored for an app.
///
/// * filesystem paths must be `home`, `host`, an absolute path, or
///   `~/...` (a bare relative path like `docs` is rejected — it would
///   be ambiguous about which directory it means);
/// * env names must be valid environment-variable names
///   (`[A-Za-z_][A-Za-z0-9_]*`);
/// * device names must be non-empty with no whitespace.
pub fn validate_permissions(perms: &Permissions) -> Result<(), String> {
    for f in &perms.filesystem {
        let p = f.path.as_str();
        let ok = p == "home"
            || p == "host"
            || p.starts_with('/')
            || p.starts_with("~/");
        if !ok {
            return Err(format!(
                "invalid filesystem permission path {p:?}: expected \"home\", \"host\", an absolute path, or \"~/...\""
            ));
        }
    }
    for name in &perms.env {
        let mut chars = name.chars();
        let ok = !name.is_empty()
            && chars.next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false)
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok {
            return Err(format!(
                "invalid env var name {name:?}: expected [A-Za-z_][A-Za-z0-9_]*"
            ));
        }
    }
    for d in &perms.devices {
        if d.is_empty() || d.chars().any(|c| c.is_whitespace()) {
            return Err(format!("invalid device name {d:?}: must be non-empty with no whitespace"));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Small helpers (moved from the CLI so both share them)
// ---------------------------------------------------------------------------

/// The installed rustc's version, e.g. `1.99.1`.
pub fn installed_rustc_version() -> Result<String, String> {
    let rustc = tool_path("rustc")
        .ok_or_else(|| "rustc not found (checked PATH and ~/.cargo/bin)".to_string())?;
    let out = std::process::Command::new(rustc)
        .arg("--version")
        .output()
        .map_err(|e| format!("cannot run rustc: {e}"))?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace()
        .nth(1)
        .map(|s| s.to_string())
        .ok_or_else(|| format!("cannot parse rustc --version output: {text:?}"))
}

fn rustup_home() -> PathBuf {
    std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join(".rustup"))
}

/// Synthesize a rustpack.toml for a plain crate dir / .crate (which has
/// no rustpack manifest): id `io.crates.<name>`, current toolchain.
pub fn synthesize_manifest(dir: &Path, cargo: &CargoManifest) -> Result<Manifest, String> {
    let toolchain = format!("stable-{}", installed_rustc_version()?);
    let id = format!("io.crates.{}", cargo.name.replace('-', "_"));
    rustpack_core::validate_app_id(&id)?;
    let text = format!(
        "[app]\nid = \"{id}\"\nname = \"{}\"\nversion = \"{}\"\nedition = \"{}\"\ntoolchain = \"{toolchain}\"\ntarget = \"{}\"\nbin = \"{}\"\n\n[permissions]\nnetwork = \"crates-io-only\"\nfilesystem = []\nenv = []\ndevices = []\nregistry = true\n",
        cargo.name,
        cargo.version,
        cargo.edition,
        rustpack_core::current_target_triple(),
        cargo.bins.first().cloned().unwrap_or_else(|| cargo.name.clone()),
    );
    let m = Manifest::parse(&text)?;
    std::fs::write(dir.join("rustpack.toml"), &text).map_err(|e| e.to_string())?;
    Ok(m)
}

fn inner_dir(dest: &Path) -> Option<PathBuf> {
    let mut dirs = vec![];
    if let Ok(rd) = std::fs::read_dir(dest) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
            }
        }
    }
    if dirs.len() == 1 {
        Some(dirs.into_iter().next().unwrap())
    } else {
        None
    }
}

/// Populate the host cargo registry cache for a source dir's lockfile
/// (`cargo fetch --locked`, on the host, with network). The sandboxed
/// build binds CARGO_HOME read-only, so without this step a build
/// with real crates.io dependencies could never fetch them. Skipped
/// when the lockfile has no registry dependencies. The builder still
/// verifies every lockfile checksum against the rustpack registry
/// cache separately — this only seeds cargo's own cache.
fn seed_cargo_cache(dir: &Path, toolchain: &str) -> Result<(), String> {
    let lock_path = dir.join("Cargo.lock");
    if !lock_path.exists() {
        return Ok(()); // the builder will refuse the missing lockfile
    }
    let lock = rustpack_registry::Lockfile::load(&lock_path)?;
    if lock.registry_packages().is_empty() {
        return Ok(());
    }
    // Use the real cargo binary from the pinned toolchain dir when
    // available (like the builder does): the `cargo` on PATH is a
    // rustup shim, and it rejects RUSTUP_TOOLCHAIN=stable-1.99.1
    // because no rustup toolchain is named that. The real cargo
    // binary ignores the variable, and `fetch` compiles nothing, so
    // it is simply not set here.
    let cargo_bin = ToolchainRef::parse(toolchain)
        .ok()
        .and_then(|t| {
            builder::find_toolchain_dir(
                &home_dir().join(".rustup"),
                &t,
                &rustpack_core::current_target_triple(),
            )
        })
        .map(|d| d.join("bin").join("cargo"))
        .filter(|p| p.exists())
        .or_else(|| tool_path("cargo"))
        .ok_or_else(|| "cargo not found".to_string())?;
    let out = std::process::Command::new(cargo_bin)
        .args(["fetch", "--locked", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .env("CARGO_HOME", home_dir().join(".cargo"))
        .env("RUSTUP_HOME", home_dir().join(".rustup"))
        .output()
        .map_err(|e| format!("cannot run cargo fetch: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "cargo fetch failed while seeding the registry cache for {} (exit {}):\n{}",
            dir.display(),
            out.status,
            tail_lines(&stderr, 20)
        ));
    }
    Ok(())
}

fn tail_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

// ---------------------------------------------------------------------------
// Spawning (built on rustpack-sandbox's argv/env construction)
// ---------------------------------------------------------------------------

fn spawn_sandboxed_inherit(
    config: &SandboxConfig,
    program: &str,
    args: &[String],
    allow_fallback: bool,
) -> std::io::Result<Child> {
    spawn_sandboxed(config, program, args, allow_fallback, false)
}

/// Spawn `program` in the sandbox. When `piped` is true, stdout and
/// stderr are piped (for capture); otherwise they are inherited.
fn spawn_sandboxed(
    config: &SandboxConfig,
    program: &str,
    args: &[String],
    allow_fallback: bool,
    piped: bool,
) -> std::io::Result<Child> {
    let home = home_dir();
    if !sandbox::namespaces_available() {
        if !allow_fallback {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "user namespaces are unavailable on this machine (unshare -Urm true failed) and --no-sandbox was not given",
            ));
        }
        eprintln!(
            "rustpack: WARNING: user namespaces unavailable — running UNSANDBOXED (--no-sandbox fallback)"
        );
        let mut cmd = std::process::Command::new(program);
        cmd.args(args)
            .env_clear()
            .envs(sandbox::scrubbed_env(config));
        if piped {
            cmd.stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
        }
        return cmd.spawn();
    }
    let argv = sandbox::build_argv(config, program, args, &home);
    let mut cmd = std::process::Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    cmd.env_clear();
    for (k, v) in sandbox::scrubbed_env(config) {
        cmd.env(k, v);
    }
    if piped {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }
    cmd.spawn()
}

fn run_captured_with_pid(
    config: &SandboxConfig,
    program: &str,
    args: &[String],
    allow_fallback: bool,
    pid_out: &std::cell::Cell<u32>,
) -> std::io::Result<std::process::Output> {
    let child = spawn_sandboxed(config, program, args, allow_fallback, true)?;
    pid_out.set(child.id());
    let out = child.wait_with_output();
    // Mirror rustpack-sandbox's cleanup: drop the staging root and the
    // scratch home once the process is gone.
    let _ = std::fs::remove_dir_all(config.stage_root());
    if let Some(scratch) = &config.scratch_home_host {
        let _ = std::fs::remove_dir_all(scratch);
    }
    out
}

// ---------------------------------------------------------------------------
// init / bundles (moved from the CLI so both share them)
// ---------------------------------------------------------------------------

fn cmd_init_inner(dir: &Path, id: Option<&str>) -> Result<String, String> {
    let name_raw = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "hello-rustpack".to_string());
    let name: String = name_raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    let app_id = match id {
        Some(i) => {
            rustpack_core::validate_app_id(i)?;
            i.to_string()
        }
        None => format!("org.example.{}", name.replace('-', "_")),
    };
    let version = installed_rustc_version()?;
    let toolchain = format!("stable-{version}");
    std::fs::create_dir_all(dir.join("src")).map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[[bin]]\nname = \"{name}\"\npath = \"src/main.rs\"\n"),
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join("src/main.rs"),
        "fn main() {\n    println!(\"hello from {} ({})\", env!(\"CARGO_PKG_NAME\"), env!(\"CARGO_PKG_VERSION\"));\n}\n",
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(
        dir.join("rustpack.toml"),
        format!(
            "[app]\nid = \"{app_id}\"\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\ntoolchain = \"{toolchain}\"\ntarget = \"{}\"\nbin = \"{name}\"\n\n[permissions]\nnetwork = \"none\"\nfilesystem = []\nenv = [\"RUSTPACK_APP_ID\"]\ndevices = []\nregistry = false\n",
            rustpack_core::current_target_triple()
        ),
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(dir.join("rust-toolchain.toml"), format!("[toolchain]\nchannel = \"{version}\"\n"))
        .map_err(|e| e.to_string())?;
    let cargo = tool_path("cargo").ok_or_else(|| "cargo not found".to_string())?;
    let status = std::process::Command::new(cargo)
        .args(["generate-lockfile", "--manifest-path"])
        .arg(dir.join("Cargo.toml"))
        .status()
        .map_err(|e| e.to_string())?;
    if !status.success() {
        std::fs::write(
            dir.join("Cargo.lock"),
            format!("# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(app_id)
}

fn collect_files(dir: &Path) -> Result<BTreeMap<String, Vec<u8>>, String> {
    let mut out = BTreeMap::new();
    collect_into(dir, dir, &mut out)?;
    Ok(out)
}

fn collect_into(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name == "target" || name == ".git" || name.ends_with(".rpk") {
            continue;
        }
        let path = entry.path();
        let ft = entry.file_type().map_err(|e| e.to_string())?;
        if ft.is_dir() {
            collect_into(root, &path, out)?;
        } else if ft.is_file() {
            let rel = path.strip_prefix(root).unwrap().to_string_lossy().to_string();
            let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
            out.insert(rel, bytes);
        }
    }
    Ok(())
}

fn cmd_build_bundle_inner(app_dir: &Path, output: Option<&Path>) -> Result<PathBuf, String> {
    let manifest = Manifest::load(&app_dir.join("rustpack.toml"))?;
    let files = collect_files(app_dir)?;
    let mut hashes = BTreeMap::new();
    for (rel, bytes) in &files {
        hashes.insert(rel.clone(), rustpack_core::sha256_hex(bytes));
    }
    let manifest_bytes = std::fs::read(app_dir.join("rustpack.toml")).map_err(|e| e.to_string())?;
    let manifest_sha = rustpack_core::sha256_hex(&manifest_bytes);
    let meta = serde_json::json!({
        "app_id": manifest.app.id,
        "version": manifest.app.version,
        "manifest_sha256": manifest_sha,
        "files": hashes,
    });
    let out_path = match output {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(format!("{}-{}.rpk", manifest.app.name, manifest.app.version)),
    };
    let file = std::fs::File::create(&out_path).map_err(|e| e.to_string())?;
    let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut tar = tar::Builder::new(gz);
    append_bytes(&mut tar, "manifest.toml", &manifest_bytes)?;
    for (rel, bytes) in &files {
        append_bytes(&mut tar, &format!("files/{rel}"), bytes)?;
    }
    let meta_bytes = serde_json::to_string_pretty(&meta).map_err(|e| e.to_string())?.into_bytes();
    append_bytes(&mut tar, "metadata.json", &meta_bytes)?;
    tar.finish().map_err(|e| e.to_string())?;
    Ok(out_path)
}

fn append_bytes<W: std::io::Write>(tar: &mut tar::Builder<W>, path: &str, bytes: &[u8]) -> Result<(), String> {
    let mut header = tar::Header::new_gnu();
    header.set_path(path).map_err(|e| e.to_string())?;
    header.set_size(bytes.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    tar.append(&header, bytes).map_err(|e| e.to_string())
}

/// Unpack a .rpk bundle into `dest`, verifying every file hash in
/// metadata.json first. Returns (app_id, version).
pub fn unpack_bundle(path: &Path, dest: &Path) -> Result<(String, String), String> {
    let file = std::fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut ar = tar::Archive::new(gz);
    let mut entries: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for entry in ar.entries().map_err(|e| e.to_string())? {
        let mut entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path().map_err(|e| e.to_string())?.to_string_lossy().to_string();
        let mut bytes = vec![];
        use std::io::Read;
        entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        entries.insert(p, bytes);
    }
    let meta_bytes = entries
        .get("metadata.json")
        .ok_or_else(|| "bundle has no metadata.json".to_string())?
        .clone();
    let meta: serde_json::Value =
        serde_json::from_slice(&meta_bytes).map_err(|e| format!("bad bundle metadata.json: {e}"))?;
    let app_id = meta["app_id"].as_str().ok_or("metadata.json has no app_id")?.to_string();
    let version = meta["version"].as_str().ok_or("metadata.json has no version")?.to_string();
    let files = meta["files"].as_object().ok_or("metadata.json has no files map")?;
    for (rel, expected) in files {
        let key = format!("files/{rel}");
        let bytes = entries.get(&key).ok_or_else(|| format!("bundle is missing file {rel}"))?;
        let actual = rustpack_core::sha256_hex(bytes);
        if actual != expected.as_str().unwrap_or("") {
            return Err(format!("bundle file {rel} failed hash verification (expected {}, got {actual})", expected));
        }
    }
    let manifest_bytes = entries.get("manifest.toml").ok_or("bundle has no manifest.toml")?;
    let manifest_sha = rustpack_core::sha256_hex(manifest_bytes);
    if manifest_sha != meta["manifest_sha256"].as_str().unwrap_or("") {
        return Err("bundle manifest.toml failed hash verification".to_string());
    }
    std::fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    for (rel, bytes) in &entries {
        if let Some(stripped) = rel.strip_prefix("files/") {
            let out = dest.join(stripped);
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            std::fs::write(&out, bytes).map_err(|e| e.to_string())?;
        }
    }
    std::fs::write(dest.join("rustpack.toml"), manifest_bytes).map_err(|e| e.to_string())?;
    Ok((app_id, version))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use rustpack_core::NetworkPermission;
    use rustpack_store::Runtime;

    // -- search response parsing -------------------------------------------

    const SEARCH_JSON: &str = r#"{
      "crates": [
        {"id":"cowsay","name":"cowsay","downloads":12904,"recent_downloads":2828,
         "default_version":"0.14.0","description":"cowsay is a program that generates ASCII art pictures of a cow with a message.",
         "keywords":["ascii","cow"],"license":"MIT","categories":["command-line-utilities"],
         "homepage":"https://example.org","documentation":"https://docs.rs/cowsay",
         "repository":"https://github.com/example/cowsay"},
        {"id":"nodesc","name":"nodesc","downloads":5,"recent_downloads":0,
         "default_version":"1.0.0","description":null,"keywords":null},
        {"id":"nokey","name":"nokey","downloads":7,"recent_downloads":1,
         "max_stable_version":"2.3.4"}
      ],
      "meta": {"total": 3}
    }"#;

    #[test]
    fn search_parsing_tolerates_missing_fields() {
        let out = parse_search_response(SEARCH_JSON).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].name, "cowsay");
        assert_eq!(out[0].downloads, 12904);
        assert_eq!(out[0].recent_downloads, 2828);
        assert_eq!(out[0].newest_version, "0.14.0");
        assert!(out[0].description.as_deref().unwrap().contains("ASCII art"));
        assert_eq!(out[0].keywords, vec!["ascii", "cow"]);
        // Search now also carries the label/link fields a GUI needs
        // without a second round-trip.
        assert_eq!(out[0].license.as_deref(), Some("MIT"));
        assert_eq!(out[0].categories, vec!["command-line-utilities"]);
        assert_eq!(out[0].homepage.as_deref(), Some("https://example.org"));
        assert_eq!(out[0].documentation.as_deref(), Some("https://docs.rs/cowsay"));
        assert_eq!(out[0].repository.as_deref(), Some("https://github.com/example/cowsay"));
        // Entries without them default to None / empty, not errors.
        assert_eq!(out[1].license, None);
        assert!(out[1].categories.is_empty());
        assert_eq!(out[1].homepage, None);
        // Missing description / keywords become None / empty, not errors.
        assert_eq!(out[1].description, None);
        assert!(out[1].keywords.is_empty());
        assert_eq!(out[1].newest_version, "1.0.0");
        // No description key at all, version via max_stable_version.
        assert_eq!(out[2].description, None);
        assert_eq!(out[2].newest_version, "2.3.4");
        assert_eq!(out[2].downloads, 7);
    }

    #[test]
    fn search_parsing_empty_and_invalid() {
        assert_eq!(parse_search_response(r#"{"crates":[],"meta":{"total":0}}"#).unwrap().len(), 0);
        assert!(parse_search_response("not json").is_err());
        // A nameless entry is skipped, not fatal.
        let out = parse_search_response(r#"{"crates":[{"downloads":1}]}"#).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn search_sort_parse_and_params() {
        assert_eq!(SearchSort::parse("downloads").unwrap(), SearchSort::Downloads);
        assert_eq!(SearchSort::parse("recent").unwrap(), SearchSort::Recent);
        assert_eq!(SearchSort::parse("relevance").unwrap(), SearchSort::Relevance);
        assert!(SearchSort::parse("newest").is_err());
        assert_eq!(SearchSort::Recent.as_api_param(), "recent-downloads");
        assert_eq!(SearchSort::Downloads.as_api_param(), "downloads");
        assert_eq!(SearchSort::Relevance.as_api_param(), "relevance");
    }

    #[test]
    fn search_url_shapes() {
        // Plain search: q + sort + limit.
        let u = Api::search_url("hello world", None, SearchSort::Downloads, 10);
        assert!(u.contains("q=hello%20world"), "{u}");
        assert!(u.contains("per_page=10"), "{u}");
        assert!(u.contains("sort=downloads"), "{u}");
        // Empty query is browse-all: no q= param at all.
        let u = Api::search_url("", None, SearchSort::Downloads, 20);
        assert!(!u.contains("q="), "{u}");
        assert!(u.contains("per_page=20"), "{u}");
        // Category scoping adds the category param, still no q=.
        let u = Api::search_url("", Some("command-line-utilities"), SearchSort::Downloads, 5);
        assert!(u.contains("category=command-line-utilities"), "{u}");
        assert!(!u.contains("q="), "{u}");
        // Limit clamps to 1..=100.
        let u = Api::search_url("x", None, SearchSort::Relevance, 500);
        assert!(u.contains("per_page=100"), "{u}");
        let u = Api::search_url("x", None, SearchSort::Relevance, 0);
        assert!(u.contains("per_page=1"), "{u}");
        // Empty category is ignored, not sent.
        let u = Api::search_url("x", Some("  "), SearchSort::Relevance, 10);
        assert!(!u.contains("category="), "{u}");
    }

    // -- crate detail parsing ----------------------------------------------

    const DETAIL_JSON: &str = r#"{
      "crate": {"id":"cowsay","name":"cowsay","downloads":12904,"recent_downloads":2828,
        "default_version":"0.14.0","description":"cowsay is a program.",
        "homepage":null,"documentation":null,
        "repository":"https://github.com/prabirshrestha/cowsay.rs"},
      "versions": [
        {"id":1,"crate":"cowsay","num":"0.14.0","downloads":6504,"yanked":false,"license":"MIT","checksum":"aaa","created_at":"2024-01-02T03:04:05Z"},
        {"id":2,"crate":"cowsay","num":"0.10.0","downloads":100,"yanked":true,"license":null,"checksum":"bbb"}
      ],
      "keywords": [{"id":"ascii","keyword":"ascii"}],
      "categories": [{"id":"command-line-utilities","category":"command-line-utilities"}]
    }"#;

    #[test]
    fn detail_parsing_versions_license_keywords() {
        let d = parse_crate_detail_response(DETAIL_JSON, 2).unwrap();
        assert_eq!(d.name, "cowsay");
        assert_eq!(d.newest_version, "0.14.0");
        assert_eq!(d.license.as_deref(), Some("MIT"));
        assert_eq!(d.repository.as_deref(), Some("https://github.com/prabirshrestha/cowsay.rs"));
        assert_eq!(d.homepage, None);
        assert_eq!(d.dependency_count, 2);
        assert_eq!(d.versions.len(), 2);
        assert_eq!(d.versions[0].checksum, "aaa");
        assert!(!d.versions[0].yanked);
        assert!(d.versions[1].yanked);
        assert_eq!(d.versions[1].license, None);
        assert_eq!(d.versions[0].created_at.as_deref(), Some("2024-01-02T03:04:05Z"));
        assert_eq!(d.versions[1].created_at, None);
        assert_eq!(d.keywords, vec!["ascii"]);
        assert_eq!(d.categories, vec!["command-line-utilities"]);
    }

    #[test]
    fn detail_parsing_missing_license_and_versions() {
        let text = r#"{"crate":{"name":"bare","downloads":0,"recent_downloads":0,"default_version":"0.1.0"},"versions":[]}"#;
        let d = parse_crate_detail_response(text, 0).unwrap();
        assert_eq!(d.license, None);
        assert!(d.versions.is_empty());
        assert_eq!(d.description, None);
        assert!(parse_crate_detail_response(r#"{"versions":[]}"#, 0).is_err());
    }

    #[test]
    fn version_record_and_dependency_count_parsing() {
        let (num, sum) = parse_version_record(
            r#"{"version":{"num":"0.14.0","checksum":"a28d8b86","license":"MIT"}}"#,
        )
        .unwrap();
        assert_eq!((num, sum), ("0.14.0".to_string(), "a28d8b86".to_string()));
        assert!(parse_version_record(r#"{"version":{"num":"1.0.0"}}"#).is_err());
        let deps = r#"{"dependencies":[
          {"crate_id":"colored","kind":"normal"},
          {"crate_id":"structopt","kind":"normal"},
          {"crate_id":"criterion","kind":"dev"},
          {"crate_id":"cc","kind":"build"}]}"#;
        assert_eq!(parse_dependency_count(deps).unwrap(), 2);
        assert_eq!(parse_dependency_count(r#"{"dependencies":[]}"#).unwrap(), 0);
    }

    // -- JSON output shape ---------------------------------------------------

    #[test]
    fn json_shapes_carry_api_version_and_typed_fields() {
        let results = parse_search_response(SEARCH_JSON).unwrap();
        let j = search_results_json("cowsay", SearchSort::Relevance, None, &results);
        assert_eq!(j["api_version"], 1);
        assert_eq!(j["query"], "cowsay");
        assert_eq!(j["sort"], "relevance");
        assert!(j["category"].is_null());
        let j = search_results_json("", SearchSort::Downloads, Some("games"), &results);
        assert_eq!(j["category"], "games");
        assert!(j["results"].is_array());
        let first = &j["results"][0];
        assert!(first["name"].is_string());
        assert!(first["downloads"].is_u64());
        assert!(first["recent_downloads"].is_u64());
        assert!(first["newest_version"].is_string());
        assert!(first["keywords"].is_array());
        assert!(first["description"].is_string());
        // A missing description serializes as null, not as "".
        assert!(j["results"][1]["description"].is_null());

        let detail = parse_crate_detail_response(DETAIL_JSON, 2).unwrap();
        let j = crate_detail_json(&detail);
        assert_eq!(j["api_version"], 1);
        assert_eq!(j["kind"], "crate");
        assert_eq!(j["name"], "cowsay");
        assert_eq!(j["license"], "MIT");
        assert!(j["dependency_count"].is_u64());
        assert_eq!(j["dependency_count"], 2);
        assert!(j["versions"].is_array());
        assert_eq!(j["versions"][0]["version"], "0.14.0");
        assert!(j["versions"][0]["yanked"].is_boolean());
        assert!(j["versions"][0]["checksum"].is_string());

        let apps = vec![InstalledApp {
            app_id: "org.example.Hello".into(),
            name: "hello-rustpack".into(),
            version: "0.1.0".into(),
            toolchain: "stable-1.99.1".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            branch: "stable".into(),
            binary_name: "hello-rustpack".into(),
            binary_sha256: "deadbeef".into(),
            installed_at_unix: 1_700_000_000,
        }];
        let runtimes = vec![RuntimeInfo {
            toolchain: "stable-1.99.1".into(),
            rustc_version: "rustc 1.99.1".into(),
            components: vec!["cargo".into()],
            targets: vec!["x86_64-unknown-linux-gnu".into()],
        }];
        let j = installed_apps_json(&apps, &runtimes);
        assert_eq!(j["api_version"], 1);
        assert_eq!(j["apps"][0]["app_id"], "org.example.Hello");
        assert!(j["apps"][0]["installed_at_unix"].is_u64());
        assert_eq!(j["runtimes"][0]["toolchain"], "stable-1.99.1");
        let j = toolchains_json(&runtimes);
        assert_eq!(j["api_version"], 1);
        assert_eq!(j["runtimes"][0]["components"][0], "cargo");
    }

    #[test]
    fn search_json_carries_label_and_link_fields() {
        let results = parse_search_response(SEARCH_JSON).unwrap();
        let j = search_results_json("cowsay", SearchSort::Relevance, None, &results);
        let first = &j["results"][0];
        assert_eq!(first["license"], "MIT");
        assert_eq!(first["categories"][0], "command-line-utilities");
        assert_eq!(first["homepage"], "https://example.org");
        assert_eq!(first["documentation"], "https://docs.rs/cowsay");
        assert_eq!(first["repository"], "https://github.com/example/cowsay");
        // Absent fields serialize as null / [], never as errors.
        assert!(j["results"][1]["license"].is_null());
        assert_eq!(j["results"][1]["categories"].as_array().unwrap().len(), 0);
        // Detail versions carry created_at when the record has it.
        let detail = parse_crate_detail_response(DETAIL_JSON, 2).unwrap();
        let j = crate_detail_json(&detail);
        assert_eq!(j["versions"][0]["created_at"], "2024-01-02T03:04:05Z");
        assert!(j["versions"][1]["created_at"].is_null());
    }

    #[test]
    fn permissions_json_roundtrip() {
        use rustpack_core::FilesystemPermission;
        let perms = Permissions {
            network: NetworkPermission::CratesIoOnly,
            filesystem: vec![
                FilesystemPermission::read("home"),
                FilesystemPermission::write("~/docs"),
            ],
            env: vec!["RUSTPACK_APP_ID".into()],
            devices: vec!["usb".into()],
            registry: true,
        };
        let j = permissions_json("io.crates.serde", &perms);
        assert_eq!(j["api_version"], 1);
        assert_eq!(j["app_id"], "io.crates.serde");
        // Kebab-case network, lowercase access — same as the manifest.
        assert_eq!(j["network"], "crates-io-only");
        assert_eq!(j["filesystem"][0]["path"], "home");
        assert_eq!(j["filesystem"][0]["access"], "read");
        assert_eq!(j["filesystem"][1]["access"], "write");
        let text = serde_json::to_string(&j).unwrap();
        let (id, back) = parse_permissions_json(&text).unwrap();
        assert_eq!(id, "io.crates.serde");
        assert_eq!(back, perms);
        // Missing fields default; wrong api_version is refused.
        let minimal = r#"{"api_version":1,"app_id":"org.example.Hello","network":"full"}"#;
        let (id, back) = parse_permissions_json(minimal).unwrap();
        assert_eq!(id, "org.example.Hello");
        assert_eq!(back.network, NetworkPermission::Full);
        assert!(back.filesystem.is_empty());
        assert!(!back.registry);
        assert!(parse_permissions_json(r#"{"api_version":2,"app_id":"x"}"#).is_err());
        assert!(parse_permissions_json(r#"{"api_version":1}"#).is_err());
        assert!(parse_permissions_json("not json").is_err());
    }

    // -- validation ------------------------------------------------------------

    #[test]
    fn crate_name_validation() {
        assert!(validate_crate_name("cowsay").is_ok());
        assert!(validate_crate_name("my-crate_2").is_ok());
        assert!(validate_crate_name("").is_err());
        assert!(validate_crate_name("Cowsay").is_err());
        assert!(validate_crate_name("-cowsay").is_err());
        assert!(validate_crate_name("cow say").is_err());
        assert!(validate_crate_name("a/b").is_err());
    }

    #[test]
    fn permissions_validation_accepts_and_rejects() {
        let good = Permissions {
            network: NetworkPermission::CratesIoOnly,
            filesystem: vec![
                FilesystemPermission::read("home"),
                FilesystemPermission::write("~/docs"),
                FilesystemPermission::read("/etc"),
                FilesystemPermission::read("host"),
            ],
            env: vec!["RUSTPACK_APP_ID".into(), "_PRIVATE".into()],
            devices: vec!["dri".into()],
            registry: true,
        };
        assert!(validate_permissions(&good).is_ok());
        let mut bad = good.clone();
        bad.filesystem.push(FilesystemPermission::read("docs"));
        assert!(validate_permissions(&bad).is_err());
        let mut bad = good.clone();
        bad.filesystem.push(FilesystemPermission::read(""));
        assert!(validate_permissions(&bad).is_err());
        let mut bad = good.clone();
        bad.env.push("1BAD".into());
        assert!(validate_permissions(&bad).is_err());
        let mut bad = good.clone();
        bad.env.push("HAS-DASH".into());
        assert!(validate_permissions(&bad).is_err());
        let mut bad = good.clone();
        bad.devices.push("has space".into());
        assert!(validate_permissions(&bad).is_err());
    }

    // -- API against a fixture store -------------------------------------------

    fn fixture_api_with_app() -> (tempfile::TempDir, Api) {
        let dir = tempfile::tempdir().unwrap();
        let api = Api::at(dir.path().join("store"));
        let bin_src = dir.path().join("fake-bin");
        std::fs::write(&bin_src, b"#!/bin/sh\necho hi\n").unwrap();
        let m = Manifest::parse(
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
env = ["RUSTPACK_APP_ID"]
"#,
        )
        .unwrap();
        api.store
            .deploy_app(&m, "stable", &bin_src, "deadbeef")
            .unwrap();
        (dir, api)
    }

    #[test]
    fn list_installed_and_toolchains_from_fixture_store() {
        let (_dir, api) = fixture_api_with_app();
        let apps = api.list_installed();
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].app_id, "org.example.Hello");
        assert_eq!(apps[0].binary_sha256, "deadbeef");
        assert!(api.list_toolchains().is_empty());
        api.store
            .register_runtime(&Runtime {
                toolchain: "stable-1.99.1".into(),
                rustc_version: "rustc 1.99.1".into(),
                components: vec!["cargo".into()],
                targets: vec!["x86_64-unknown-linux-gnu".into()],
            })
            .unwrap();
        let runtimes = api.list_toolchains();
        assert_eq!(runtimes.len(), 1);
        assert_eq!(runtimes[0].toolchain, "stable-1.99.1");
        // list JSON carries both sections with api_version.
        let j = installed_apps_json(&apps, &runtimes);
        assert_eq!(j["api_version"], 1);
        assert_eq!(j["apps"].as_array().unwrap().len(), 1);
        assert_eq!(j["runtimes"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn permissions_get_set_roundtrip_through_api() {
        let (_dir, api) = fixture_api_with_app();
        let before = api.get_permissions("org.example.Hello").unwrap();
        assert_eq!(before.network, NetworkPermission::None);
        assert!(!before.registry);
        let mut perms = before.clone();
        perms.network = NetworkPermission::Full;
        perms.registry = true;
        perms.filesystem.push(FilesystemPermission::read("home"));
        perms.env.push("MY_FLAG".into());
        api.set_permissions("org.example.Hello", perms.clone()).unwrap();
        let after = api.get_permissions("org.example.Hello").unwrap();
        assert_eq!(after, perms);
        // The deployed manifest on disk agrees.
        let m = api.store.app_manifest("org.example.Hello").unwrap();
        assert_eq!(m.permissions().network, NetworkPermission::Full);
        // Invalid permissions are refused and the stored ones are untouched.
        let mut bad = after.clone();
        bad.filesystem.push(FilesystemPermission::read("relative/path"));
        assert!(api.set_permissions("org.example.Hello", bad).is_err());
        assert_eq!(api.get_permissions("org.example.Hello").unwrap(), perms);
        // Unknown app: clear error, not a panic.
        assert!(api.get_permissions("org.example.Nope").is_err());
        assert!(api.set_permissions("org.example.Nope", perms).is_err());
    }

    #[test]
    fn uninstall_through_api() {
        let (_dir, api) = fixture_api_with_app();
        assert_eq!(api.list_installed().len(), 1);
        api.uninstall_app("org.example.Hello").unwrap();
        assert!(api.list_installed().is_empty());
        assert!(api.uninstall_app("org.example.Hello").is_err());
    }

    #[test]
    fn info_prefers_installed_app_over_crates_io() {
        // Installed: no network is touched at all — the store answers.
        let (_dir, api) = fixture_api_with_app();
        match api.info("org.example.Hello").unwrap() {
            InfoResult::Installed { meta, manifest } => {
                assert_eq!(meta.app_id, "org.example.Hello");
                assert_eq!(meta.version, "0.1.0");
                assert_eq!(manifest.app.id, "org.example.Hello");
            }
            InfoResult::Crate(_) => panic!("expected installed app, got crate detail"),
        }
        let j = api.info("org.example.Hello").unwrap().to_json();
        assert_eq!(j["api_version"], 1);
        assert_eq!(j["kind"], "installed_app");
        assert_eq!(j["network"], "none");
    }

    #[test]
    fn synthesize_manifest_makes_valid_crates_id() {
        let dir = tempfile::tempdir().unwrap();
        let cargo = CargoManifest {
            name: "my-cool-crate".into(),
            version: "1.2.3".into(),
            edition: "2021".into(),
            bins: vec!["my-cool-crate".into()],
            dependencies: BTreeMap::new(),
        };
        let m = synthesize_manifest(dir.path(), &cargo).unwrap();
        assert_eq!(m.app.id, "io.crates.my_cool_crate");
        assert_eq!(m.permissions().network, NetworkPermission::CratesIoOnly);
        assert!(dir.path().join("rustpack.toml").exists());
    }

    #[test]
    fn bundle_roundtrip_verifies_hashes() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::write(
            app.join("rustpack.toml"),
            "[app]\nid = \"org.example.Hello\"\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\nedition = \"2021\"\ntoolchain = \"stable-1.99.1\"\nbin = \"hello-rustpack\"\n\n[permissions]\nnetwork = \"none\"\n",
        )
        .unwrap();
        std::fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(app.join("Cargo.toml"), "[package]\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        let api = Api::at(dir.path().join("store"));
        let bundle = api.build_bundle(&app, Some(&dir.path().join("hello-0.1.0.rpk"))).unwrap();
        assert!(bundle.exists());
        let dest = dir.path().join("out");
        let (id, version) = unpack_bundle(&bundle, &dest).unwrap();
        assert_eq!(id, "org.example.Hello");
        assert_eq!(version, "0.1.0");
        assert_eq!(std::fs::read_to_string(dest.join("src/main.rs")).unwrap(), "fn main() {}\n");
    }

    #[test]
    fn bundle_tamper_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::write(
            app.join("rustpack.toml"),
            "[app]\nid = \"org.example.Hello\"\nname = \"hello-rustpack\"\nversion = \"0.1.0\"\nedition = \"2021\"\ntoolchain = \"stable-1.99.1\"\nbin = \"hello-rustpack\"\n\n[permissions]\nnetwork = \"none\"\n",
        )
        .unwrap();
        std::fs::write(app.join("src/main.rs"), "fn main() {}\n").unwrap();
        let api = Api::at(dir.path().join("store"));
        let bundle = api.build_bundle(&app, Some(&dir.path().join("hello-0.1.0.rpk"))).unwrap();
        let mut bytes = std::fs::read(&bundle).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        std::fs::write(&bundle, &bytes).unwrap();
        let dest = dir.path().join("out");
        assert!(unpack_bundle(&bundle, &dest).is_err());
    }
}
