//! rustpack-store: installed apps and runtimes on disk.
//!
//! Layout under `~/.local/share/rustpack` (or `$XDG_DATA_HOME/rustpack`):
//!
//! ```text
//! rustpack/
//!   runtimes/                     # one dir per toolchain ref
//!     stable-1.99.1/
//!       runtime.json              # rustc version, components, targets
//!   apps/                         # one dir per app ref
//!     org.example.Hello/
//!       versions/0.1.0/
//!         bin/hello-rustpack
//!         flatpack.toml
//!         metadata.json
//!       current -> versions/0.1.0  # Flatpak/OSTree-style deployment symlink
//!   registry/                     # the local .crate cache (rustpack-registry)
//!   cache/                        # build scratch dirs
//! ```
//!
//! Runtimes are toolchains; installed target triples are runtime
//! extensions recorded in `runtime.json`, like Flatpak extensions.

use rustpack_core::{home_dir, Manifest, ToolchainRef};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Store root
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Store {
    pub root: PathBuf,
}

impl Store {
    /// `XDG_DATA_HOME/rustpack`, else `~/.local/share/rustpack`.
    pub fn from_env() -> Self {
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                return Self { root: PathBuf::from(xdg).join("rustpack") };
            }
        }
        Self { root: home_dir().join(".local").join("share").join("rustpack") }
    }

    pub fn at(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn runtimes_dir(&self) -> PathBuf {
        self.root.join("runtimes")
    }
    pub fn apps_dir(&self) -> PathBuf {
        self.root.join("apps")
    }
    pub fn registry_root(&self) -> PathBuf {
        self.root.clone()
    }
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    pub fn ensure_dirs(&self) -> Result<(), String> {
        for d in [self.runtimes_dir(), self.apps_dir(), self.cache_dir()] {
            std::fs::create_dir_all(&d)
                .map_err(|e| format!("cannot create {}: {e}", d.display()))?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Runtimes (toolchains)
// ---------------------------------------------------------------------------

/// A registered toolchain runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Runtime {
    /// e.g. `stable-1.99.1`.
    pub toolchain: String,
    /// e.g. `rustc 1.99.1 (58cf8f9c3 2026-10-13)`.
    pub rustc_version: String,
    /// Installed components found on disk: `rustc`, `cargo`, `rust-src`,
    /// `clippy`, `rustfmt`, ...
    pub components: Vec<String>,
    /// Installed target triples — runtime extensions.
    pub targets: Vec<String>,
}

impl Store {
    pub fn runtime_dir(&self, toolchain: &str) -> PathBuf {
        self.runtimes_dir().join(toolchain)
    }

    pub fn register_runtime(&self, runtime: &Runtime) -> Result<(), String> {
        ToolchainRef::parse(&runtime.toolchain)?;
        let dir = self.runtime_dir(&runtime.toolchain);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let json = serde_json::to_string_pretty(runtime)
            .map_err(|e| format!("cannot serialize runtime: {e}"))?;
        std::fs::write(dir.join("runtime.json"), json)
            .map_err(|e| format!("cannot write runtime.json: {e}"))?;
        Ok(())
    }

    pub fn get_runtime(&self, toolchain: &str) -> Result<Runtime, String> {
        let path = self.runtime_dir(toolchain).join("runtime.json");
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("runtime {toolchain:?} is not installed ({}): {e}", path.display()))?;
        serde_json::from_str::<Runtime>(&text).map_err(|e| format!("corrupt runtime.json: {e}"))
    }

    pub fn list_runtimes(&self) -> Vec<Runtime> {
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(self.runtimes_dir()) {
            for e in rd.flatten() {
                if let Ok(r) = self.get_runtime(&e.file_name().to_string_lossy()) {
                    out.push(r);
                }
            }
        }
        out.sort_by(|a, b| a.toolchain.cmp(&b.toolchain));
        out
    }

    pub fn remove_runtime(&self, toolchain: &str) -> Result<(), String> {
        let dir = self.runtime_dir(toolchain);
        if !dir.exists() {
            return Err(format!("runtime {toolchain:?} is not installed"));
        }
        std::fs::remove_dir_all(&dir)
            .map_err(|e| format!("cannot remove {}: {e}", dir.display()))?;
        Ok(())
    }

    /// Remove every runtime not in `keep`. Returns the removed refs.
    pub fn prune_runtimes(&self, keep: &[String]) -> Result<Vec<String>, String> {
        let mut removed = vec![];
        for r in self.list_runtimes() {
            if !keep.iter().any(|k| k == &r.toolchain) {
                self.remove_runtime(&r.toolchain)?;
                removed.push(r.toolchain);
            }
        }
        Ok(removed)
    }
}

// ---------------------------------------------------------------------------
// Apps (deployments)
// ---------------------------------------------------------------------------

/// Metadata written next to every deployed app version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMeta {
    pub app_id: String,
    pub name: String,
    pub version: String,
    pub toolchain: String,
    pub target: String,
    pub branch: String,
    pub binary_name: String,
    /// sha256 of the deployed binary.
    pub binary_sha256: String,
    pub installed_at_unix: u64,
}

impl Store {
    pub fn app_dir(&self, app_id: &str) -> PathBuf {
        self.apps_dir().join(app_id)
    }

    pub fn version_dir(&self, app_id: &str, version: &str) -> PathBuf {
        self.app_dir(app_id).join("versions").join(version)
    }

    /// Deploy a built binary as a new version and point `current` at it.
    /// Returns the deployed binary path.
    pub fn deploy_app(
        &self,
        manifest: &Manifest,
        branch: &str,
        binary_src: &Path,
        binary_sha256: &str,
    ) -> Result<PathBuf, String> {
        let app_id = &manifest.app.id;
        let version = &manifest.app.version;
        let dir = self.version_dir(app_id, version);
        let bin_dir = dir.join("bin");
        std::fs::create_dir_all(&bin_dir)
            .map_err(|e| format!("cannot create {}: {e}", bin_dir.display()))?;
        let dest = bin_dir.join(&manifest.app.bin);
        std::fs::copy(binary_src, &dest)
            .map_err(|e| format!("cannot deploy binary to {}: {e}", dest.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&dest)
                .map_err(|e| e.to_string())?
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&dest, perms).map_err(|e| e.to_string())?;
        }
        // Copy the manifest next to the deployment so `run` can read the
        // permissions without the source tree.
        let manifest_toml = toml::to_string(manifest)
            .map_err(|e| format!("cannot serialize manifest: {e}"))?;
        std::fs::write(dir.join("flatpack.toml"), &manifest_toml)
            .map_err(|e| format!("cannot write flatpack.toml: {e}"))?;
        let meta = AppMeta {
            app_id: app_id.clone(),
            name: manifest.app.name.clone(),
            version: version.clone(),
            toolchain: manifest.app.toolchain.clone(),
            target: manifest.target(),
            branch: branch.to_string(),
            binary_name: manifest.app.bin.clone(),
            binary_sha256: binary_sha256.to_string(),
            installed_at_unix: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };
        let json = serde_json::to_string_pretty(&meta)
            .map_err(|e| format!("cannot serialize metadata: {e}"))?;
        std::fs::write(dir.join("metadata.json"), json)
            .map_err(|e| format!("cannot write metadata.json: {e}"))?;
        // Point `current` at this version (Flatpak/OSTree-style).
        let current = self.app_dir(app_id).join("current");
        if current.exists() || current.symlink_metadata().is_ok() {
            std::fs::remove_file(&current)
                .map_err(|e| format!("cannot replace current symlink: {e}"))?;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(format!("versions/{version}"), &current)
            .map_err(|e| format!("cannot create current symlink: {e}"))?;
        Ok(dest)
    }

    pub fn app_info(&self, app_id: &str) -> Result<AppMeta, String> {
        let meta_path = self.app_dir(app_id).join("current").join("metadata.json");
        let text = std::fs::read_to_string(&meta_path).map_err(|e| {
            format!("app {app_id:?} is not installed ({}): {e}", meta_path.display())
        })?;
        serde_json::from_str(&text).map_err(|e| format!("corrupt metadata.json: {e}"))
    }

    pub fn app_manifest(&self, app_id: &str) -> Result<Manifest, String> {
        let path = self.app_dir(app_id).join("current").join("flatpack.toml");
        Manifest::load(&path)
    }

    pub fn current_binary(&self, app_id: &str) -> Result<PathBuf, String> {
        let meta = self.app_info(app_id)?;
        let p = self
            .app_dir(app_id)
            .join("current")
            .join("bin")
            .join(&meta.binary_name);
        if !p.exists() {
            return Err(format!("deployed binary for {app_id:?} is missing at {}", p.display()));
        }
        Ok(p)
    }

    pub fn list_apps(&self) -> Vec<AppMeta> {
        let mut out = vec![];
        if let Ok(rd) = std::fs::read_dir(self.apps_dir()) {
            for e in rd.flatten() {
                let id = e.file_name().to_string_lossy().to_string();
                if let Ok(meta) = self.app_info(&id) {
                    out.push(meta);
                }
            }
        }
        out.sort_by(|a, b| a.app_id.cmp(&b.app_id));
        out
    }

    pub fn uninstall(&self, app_id: &str) -> Result<(), String> {
        let dir = self.app_dir(app_id);
        if !dir.exists() {
            return Err(format!("app {app_id:?} is not installed"));
        }
        std::fs::remove_dir_all(&dir)
            .map_err(|e| format!("cannot uninstall {}: {e}", dir.display()))?;
        Ok(())
    }

    /// Scratch dir for builds/runs, under the store cache (NOT /tmp, so
    /// the sandbox can mount a fresh tmpfs over /tmp without hiding it).
    pub fn scratch_dir(&self, tag: &str) -> Result<PathBuf, String> {
        let dir = self.cache_dir().join(tag);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        Ok(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustpack_core::{Manifest, ToolchainRef};

    fn manifest() -> Manifest {
        Manifest::parse(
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
        .unwrap()
    }

    #[test]
    fn store_root_respects_xdg() {
        std::env::set_var("XDG_DATA_HOME", "/tmp/rustpack-xdg-test-xyz");
        let s = Store::from_env();
        assert_eq!(s.root, PathBuf::from("/tmp/rustpack-xdg-test-xyz/rustpack"));
        std::env::remove_var("XDG_DATA_HOME");
    }

    #[test]
    fn runtime_register_list_get_prune() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        store.ensure_dirs().unwrap();
        let rt = Runtime {
            toolchain: "stable-1.99.1".into(),
            rustc_version: "rustc 1.99.1 (58cf8f9c3 2026-10-13)".into(),
            components: vec!["rustc".into(), "cargo".into(), "rustfmt".into()],
            targets: vec!["x86_64-unknown-linux-gnu".into()],
        };
        store.register_runtime(&rt).unwrap();
        assert_eq!(store.list_runtimes(), vec![rt.clone()]);
        assert_eq!(store.get_runtime("stable-1.99.1").unwrap(), rt);
        assert!(store.get_runtime("stable-1.0.0").is_err());
        // Prune keeping nothing removes it; keeping it leaves it.
        assert_eq!(
            store.prune_runtimes(&["stable-1.99.1".to_string()]).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            store.prune_runtimes(&[]).unwrap(),
            vec!["stable-1.99.1".to_string()]
        );
        assert!(store.list_runtimes().is_empty());
    }

    #[test]
    fn runtime_rejects_bad_toolchain_ref() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        let rt = Runtime {
            toolchain: "banana".into(),
            rustc_version: "x".into(),
            components: vec![],
            targets: vec![],
        };
        assert!(store.register_runtime(&rt).is_err());
        let _ = ToolchainRef::parse("stable-1.99.1").unwrap();
    }

    #[test]
    fn deploy_list_info_current_binary_uninstall() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().to_path_buf());
        store.ensure_dirs().unwrap();
        let bin_src = dir.path().join("fake-bin");
        std::fs::write(&bin_src, b"#!/bin/sh\necho hi\n").unwrap();
        let m = manifest();
        let deployed = store
            .deploy_app(&m, "stable", &bin_src, "deadbeef")
            .unwrap();
        assert!(deployed.exists());
        // `current` is a symlink to versions/0.1.0.
        let link = std::fs::read_link(store.app_dir("org.example.Hello").join("current")).unwrap();
        assert_eq!(link, PathBuf::from("versions/0.1.0"));
        let meta = store.app_info("org.example.Hello").unwrap();
        assert_eq!(meta.binary_sha256, "deadbeef");
        assert_eq!(meta.toolchain, "stable-1.99.1");
        let current = store.current_binary("org.example.Hello").unwrap();
        assert_eq!(current.canonicalize().unwrap(), deployed.canonicalize().unwrap());
        assert_eq!(store.list_apps().len(), 1);
        // The deployed manifest round-trips, so `run` can read permissions.
        assert_eq!(store.app_manifest("org.example.Hello").unwrap().app.id, "org.example.Hello");
        // Redeploying a new version re-points `current`.
        let m2 = Manifest {
            app: rustpack_core::AppSection { version: "0.2.0".into(), ..m.app.clone() },
            ..m.clone()
        };
        store.deploy_app(&m2, "stable", &bin_src, "cafebabe").unwrap();
        assert_eq!(store.app_info("org.example.Hello").unwrap().version, "0.2.0");
        store.uninstall("org.example.Hello").unwrap();
        assert!(store.list_apps().is_empty());
        assert!(store.uninstall("org.example.Hello").is_err());
    }
}
