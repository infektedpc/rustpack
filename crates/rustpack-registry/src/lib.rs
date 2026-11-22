//! rustpack-registry: crates.io is the remote.
//!
//! A crate is stored content-addressed, keyed by the sha256 of its
//! `.crate` file (a gzipped tarball), under `<store>/registry/<name>/`.
//! `Cargo.lock` is parsed directly (no `cargo metadata`) and every
//! registry dependency's `checksum` field is verified against the
//! stored `.crate` hash before any build runs. Downloads are
//! offline-first: if the `.crate` is already cached, no network is
//! touched at all.

use rustpack_core::{sha256_hex, CargoManifest};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Cargo.lock
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockPackage {
    pub name: String,
    pub version: String,
    /// `registry+https://github.com/rust-lang/crates.io-index` for crates.io deps.
    pub source: Option<String>,
    /// sha256 from the lockfile, when present.
    pub checksum: Option<String>,
}

impl LockPackage {
    /// A crates.io dependency: it has a registry source.
    pub fn is_registry_dependency(&self) -> bool {
        self.source
            .as_deref()
            .map(|s| s.contains("crates.io"))
            .unwrap_or(false)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Lockfile {
    pub packages: Vec<LockPackage>,
}

impl Lockfile {
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let v: toml::Value =
            toml::from_str(text).map_err(|e| format!("invalid Cargo.lock: {e}"))?;
        let mut packages = vec![];
        if let Some(arr) = v.get("package").and_then(|x| x.as_array()) {
            for p in arr {
                let name = p
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let version = p
                    .get("version")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let source = p.get("source").and_then(|x| x.as_str()).map(|s| s.to_string());
                let checksum = p
                    .get("checksum")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string());
                if !name.is_empty() {
                    packages.push(LockPackage { name, version, source, checksum });
                }
            }
        }
        Ok(Self { packages })
    }

    /// Registry dependencies that carry no checksum — these make a build
    /// unverifiable and must be refused.
    pub fn registry_packages_missing_checksums(&self) -> Vec<String> {
        self.packages
            .iter()
            .filter(|p| p.is_registry_dependency() && p.checksum.is_none())
            .map(|p| format!("{} {}", p.name, p.version))
            .collect()
    }

    pub fn registry_packages(&self) -> Vec<&LockPackage> {
        self.packages.iter().filter(|p| p.is_registry_dependency()).collect()
    }
}

// ---------------------------------------------------------------------------
// Content-addressed .crate store
// ---------------------------------------------------------------------------

/// The local registry cache: `<root>/registry/<name>/<version>.crate`.
#[derive(Debug, Clone)]
pub struct CrateStore {
    pub root: PathBuf,
}

impl CrateStore {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn crate_path(&self, name: &str, version: &str) -> PathBuf {
        self.root.join("registry").join(name).join(format!("{version}.crate"))
    }

    pub fn has(&self, name: &str, version: &str) -> bool {
        self.crate_path(name, version).exists()
    }

    /// Store raw `.crate` bytes, return their sha256.
    pub fn store_bytes(&self, name: &str, version: &str, bytes: &[u8]) -> Result<String, String> {
        let path = self.crate_path(name, version);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
        }
        std::fs::write(&path, bytes)
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        Ok(sha256_hex(bytes))
    }

    /// Copy a `.crate` file into the store, return its sha256.
    pub fn store_file(&self, name: &str, version: &str, path: &Path) -> Result<String, String> {
        let bytes = std::fs::read(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        self.store_bytes(name, version, &bytes)
    }

    /// Is the stored `.crate`'s sha256 equal to `expected`?
    pub fn verify(&self, name: &str, version: &str, expected: &str) -> Result<bool, String> {
        let path = self.crate_path(name, version);
        let bytes = std::fs::read(&path)
            .map_err(|e| format!("crate {} {} not in local cache ({}): {e}", name, version, path.display()))?;
        Ok(sha256_hex(&bytes) == expected)
    }

    pub fn list_cached(&self) -> Vec<(String, String)> {
        let mut out = vec![];
        let reg = self.root.join("registry");
        if let Ok(names) = std::fs::read_dir(&reg) {
            for name in names.flatten() {
                let name = name.file_name().to_string_lossy().to_string();
                if let Ok(versions) = std::fs::read_dir(reg.join(&name)) {
                    for v in versions.flatten() {
                        let f = v.file_name().to_string_lossy().to_string();
                        if let Some(version) = f.strip_suffix(".crate") {
                            out.push((name.clone(), version.to_string()));
                        }
                    }
                }
            }
        }
        out.sort();
        out
    }
}

/// Verify every registry package in a lockfile against the local cache.
/// Returns the list of problems (empty = verified). Missing from cache
/// and hash mismatch are both problems; a missing checksum is a problem
/// too — it means the build cannot be proven reproducible.
pub fn verify_lockfile_against_store(lock: &Lockfile, store: &CrateStore) -> Vec<String> {
    let mut problems = vec![];
    for p in lock.registry_packages() {
        let Some(expected) = &p.checksum else {
            problems.push(format!(
                "{} {} has no checksum in Cargo.lock — refusing unverifiable dependency",
                p.name, p.version
            ));
            continue;
        };
        if !store.has(&p.name, &p.version) {
            problems.push(format!(
                "{} {} is not in the local registry cache ({})",
                p.name,
                p.version,
                store.crate_path(&p.name, &p.version).display()
            ));
            continue;
        }
        match store.verify(&p.name, &p.version, expected) {
            Ok(true) => {}
            Ok(false) => problems.push(format!(
                "{} {} checksum mismatch: stored .crate hash != Cargo.lock checksum",
                p.name, p.version
            )),
            Err(e) => problems.push(e),
        }
    }
    problems
}

// ---------------------------------------------------------------------------
// .crate files (gzipped tarballs)
// ---------------------------------------------------------------------------

/// Read the `Cargo.toml` of a `.crate` file without unpacking to disk.
/// Returns `(manifest, map of entry path -> bytes)` for the entries the
/// caller asked for (only Cargo.toml is read fully; the rest is skipped).
pub fn read_crate_manifest(crate_path: &Path) -> Result<CargoManifest, String> {
    let file = std::fs::File::open(crate_path)
        .map_err(|e| format!("cannot open {}: {e}", crate_path.display()))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut ar = tar::Archive::new(gz);
    let entries = ar
        .entries()
        .map_err(|e| format!("cannot read .crate entries: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("bad .crate entry: {e}"))?;
        let path = entry.path().map_err(|e| format!("bad .crate entry path: {e}"))?;
        if path.file_name().map(|n| n == "Cargo.toml").unwrap_or(false) {
            let mut text = String::new();
            entry
                .read_to_string(&mut text)
                .map_err(|e| format!("cannot read Cargo.toml from .crate: {e}"))?;
            return CargoManifest::parse(&text);
        }
    }
    Err(format!("no Cargo.toml found in {}", crate_path.display()))
}

/// Unpack a `.crate` file into `dest` (which is created). Returns the
/// parsed Cargo.toml of the crate.
pub fn extract_crate(crate_path: &Path, dest: &Path) -> Result<CargoManifest, String> {
    std::fs::create_dir_all(dest)
        .map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    let file = std::fs::File::open(crate_path)
        .map_err(|e| format!("cannot open {}: {e}", crate_path.display()))?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut ar = tar::Archive::new(gz);
    ar.unpack(dest)
        .map_err(|e| format!("cannot unpack {}: {e}", crate_path.display()))?;
    // The tarball has one top-level dir `<name>-<version>/`.
    let mut inner: Option<PathBuf> = None;
    if let Ok(rd) = std::fs::read_dir(dest) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                inner = Some(e.path());
                break;
            }
        }
    }
    let root = inner.unwrap_or_else(|| dest.to_path_buf());
    CargoManifest::load(&root.join("Cargo.toml"))
}

/// Build a minimal `.crate` tarball in memory (used by tests, and by
/// `rustpack` when packing a local crate directory).
pub fn pack_crate_bytes(name: &str, version: &str, files: &BTreeMap<String, Vec<u8>>) -> Vec<u8> {
    let mut buf: Vec<u8> = vec![];
    {
        let gz = flate2::write::GzEncoder::new(&mut buf, flate2::Compression::default());
        let mut builder = tar::Builder::new(gz);
        for (rel, bytes) in files {
            let path = format!("{name}-{version}/{rel}");
            let mut header = tar::Header::new_gnu();
            header.set_path(&path).unwrap();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, bytes.as_slice()).unwrap();
        }
        builder.finish().unwrap();
    }
    buf
}

// ---------------------------------------------------------------------------
// crates.io download (offline-first)
// ---------------------------------------------------------------------------

/// Download `name` version `version` from crates.io into the store.
/// Offline-first: if the `.crate` is already cached, returns its sha256
/// without touching the network. Otherwise uses `curl` (present on
/// Joel's Debian box and in this VM) against static.crates.io.
pub fn download_crate(name: &str, version: &str, store: &CrateStore) -> Result<String, String> {
    if store.has(name, version) {
        let bytes = std::fs::read(store.crate_path(name, version))
            .map_err(|e| format!("cannot read cached crate: {e}"))?;
        return Ok(sha256_hex(&bytes));
    }
    let url = format!("https://static.crates.io/crates/{name}/{name}-{version}.crate");
    let tmp = std::env::temp_dir().join(format!("rustpack-dl-{name}-{version}.crate"));
    let out = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "120", &url, "-o"])
        .arg(&tmp)
        .output()
        .map_err(|e| format!("curl is required to download crates and could not be run: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "failed to download {name} {version} from {url} (curl exit {}): {} — is the machine online? If the crate is already in the local cache this step is skipped.",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let bytes = std::fs::read(&tmp)
        .map_err(|e| format!("cannot read downloaded crate: {e}"))?;
    let _ = std::fs::remove_file(&tmp);
    store.store_bytes(name, version, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpack_core::sha256_hex;
    use std::collections::BTreeMap;

    fn sample_crate_bytes() -> (Vec<u8>, String) {
        let mut files = BTreeMap::new();
        files.insert(
            "Cargo.toml".into(),
            b"[package]\nname = \"demo-crate\"\nversion = \"0.3.0\"\nedition = \"2021\"\n".to_vec(),
        );
        files.insert("src/lib.rs".into(), b"pub fn hi() {}\n".to_vec());
        let bytes = pack_crate_bytes("demo-crate", "0.3.0", &files);
        (bytes.clone(), sha256_hex(&bytes))
    }

    fn lockfile_text(checksum: &str) -> String {
        format!(
            r#"# This file is automatically @generated by Cargo.
# It is not intended for manual editing.
version = 4

[[package]]
name = "demo-app"
version = "0.1.0"

[[package]]
name = "demo-crate"
version = "0.3.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
checksum = "{checksum}"
"#
        )
    }

    #[test]
    fn lockfile_parses_and_flags_missing_checksums() {
        let lock = Lockfile::parse(&lockfile_text("abc123")).unwrap();
        assert_eq!(lock.packages.len(), 2);
        assert_eq!(lock.registry_packages().len(), 1);
        assert!(lock.registry_packages_missing_checksums().is_empty());
        let no_sum = Lockfile::parse(
            "[[package]]\nname = \"x\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        )
        .unwrap();
        assert_eq!(no_sum.registry_packages_missing_checksums(), vec!["x 1.0.0"]);
    }

    #[test]
    fn store_roundtrip_and_verify() {
        let dir = tempfile::tempdir().unwrap();
        let store = CrateStore::new(dir.path().to_path_buf());
        let (bytes, hash) = sample_crate_bytes();
        assert_eq!(store.store_bytes("demo-crate", "0.3.0", &bytes).unwrap(), hash);
        assert!(store.has("demo-crate", "0.3.0"));
        assert!(store.verify("demo-crate", "0.3.0", &hash).unwrap());
        assert!(!store.verify("demo-crate", "0.3.0", "0000").unwrap());
        assert_eq!(store.list_cached(), vec![("demo-crate".to_string(), "0.3.0".to_string())]);
    }

    #[test]
    fn lockfile_verifies_against_store() {
        let dir = tempfile::tempdir().unwrap();
        let store = CrateStore::new(dir.path().to_path_buf());
        let (bytes, hash) = sample_crate_bytes();
        // Not cached yet: problem reported.
        let lock = Lockfile::parse(&lockfile_text(&hash)).unwrap();
        let problems = verify_lockfile_against_store(&lock, &store);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("not in the local registry cache"));
        // Cached with matching hash: clean.
        store.store_bytes("demo-crate", "0.3.0", &bytes).unwrap();
        assert!(verify_lockfile_against_store(&lock, &store).is_empty());
        // Wrong hash in lockfile: mismatch reported.
        let bad = Lockfile::parse(&lockfile_text("deadbeef")).unwrap();
        let problems = verify_lockfile_against_store(&bad, &store);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("mismatch"));
    }

    #[test]
    fn crate_manifest_read_and_extract() {
        let dir = tempfile::tempdir().unwrap();
        let (bytes, _) = sample_crate_bytes();
        let crate_path = dir.path().join("demo-crate-0.3.0.crate");
        std::fs::write(&crate_path, &bytes).unwrap();
        let m = read_crate_manifest(&crate_path).unwrap();
        assert_eq!(m.name, "demo-crate");
        assert_eq!(m.version, "0.3.0");
        let dest = dir.path().join("out");
        let m2 = extract_crate(&crate_path, &dest).unwrap();
        assert_eq!(m2.name, "demo-crate");
        assert!(dest.join("demo-crate-0.3.0").join("src/lib.rs").exists());
    }

    #[test]
    fn download_uses_cache_without_network() {
        // Offline-first: already-cached crate returns its hash and never
        // invokes curl, so this passes with no network at all.
        let dir = tempfile::tempdir().unwrap();
        let store = CrateStore::new(dir.path().to_path_buf());
        let (bytes, hash) = sample_crate_bytes();
        store.store_bytes("demo-crate", "0.3.0", &bytes).unwrap();
        assert_eq!(download_crate("demo-crate", "0.3.0", &store).unwrap(), hash);
    }

    #[test]
    fn download_missing_crate_fails_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let store = CrateStore::new(dir.path().to_path_buf());
        // A crate that does not exist on crates.io: must fail with a clear
        // message, not a panic. (If the sandbox has no network, curl fails
        // fast; either way the error must name the crate.)
        let err = download_crate("rustpack-definitely-not-a-real-crate-xyz", "9.9.9", &store)
            .unwrap_err();
        assert!(err.contains("rustpack-definitely-not-a-real-crate-xyz"));
    }
}
