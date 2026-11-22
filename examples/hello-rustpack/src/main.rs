//! hello-rustpack: the demo app. It prints what it can observe from
//! inside the sandbox, so the run proves the sandbox is real:
//!   * its app id (from the RUSTPACK_APP_ID env var the runtime sets),
//!   * the pinned toolchain (RUSTUP_TOOLCHAIN),
//!   * /proc/self/uid_map — inside a user namespace the first field is
//!     0 mapped onto the outer uid, proving we are namespaced,
//!   * whether the host $HOME is visible (it must NOT be: this app has
//!     no filesystem permission, so HOME points at a staging dir).

use std::path::Path;

fn main() {
    println!("rustpack demo: org.example.Hello");
    println!("version: {}", env!("CARGO_PKG_VERSION"));
    println!(
        "RUSTPACK_APP_ID={}",
        std::env::var("RUSTPACK_APP_ID").unwrap_or_else(|_| "<unset>".into())
    );
    println!(
        "RUSTUP_TOOLCHAIN={}",
        std::env::var("RUSTUP_TOOLCHAIN").unwrap_or_else(|_| "<unset>".into())
    );
    println!(
        "RUSTPACK_SANDBOX={}",
        std::env::var("RUSTPACK_SANDBOX").unwrap_or_else(|_| "<unset>".into())
    );
    match std::fs::read_to_string("/proc/self/uid_map") {
        Ok(map) => {
            let first = map.lines().next().unwrap_or("");
            println!("uid_map: {first}");
            let mapped_root = first.split_whitespace().next() == Some("0");
            println!("sandbox: userns uid 0 mapped = {mapped_root}");
        }
        Err(e) => println!("uid_map: unreadable ({e})"),
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "<unset>".into());
    println!("HOME={home}");
    let host_home_visible = Path::new(&home).join(".cargo").exists()
        || Path::new(&home).join(".local/share/rustpack").exists();
    println!("host home visible: {host_home_visible}");
    println!("hello from inside the rustpack sandbox");
}
