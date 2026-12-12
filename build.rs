//! Embeds the version shown by `difflsp --version`: the tag on HEAD if there
//! is one, else the short commit hash, else the Cargo package version (for
//! builds outside a Git checkout).
use std::{path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim();
    (output.status.success() && !text.is_empty()).then(|| text.to_owned())
}

fn main() {
    // Rebuild when HEAD moves (commit, checkout) or tags change. Watch only
    // existing paths: Cargo reruns build scripts every time for missing ones.
    let dirs = [
        git(&["rev-parse", "--git-dir"]),
        git(&["rev-parse", "--git-common-dir"]),
    ];
    let [Some(dir), common] = dirs else {
        println!("cargo:rerun-if-changed=build.rs");
        let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_default();
        println!("cargo:rustc-env=DIFFLSP_VERSION={version}");
        return;
    };
    let common = common.unwrap_or_else(|| dir.clone());
    for path in [
        format!("{dir}/HEAD"),
        format!("{common}/refs"),
        format!("{common}/packed-refs"),
    ] {
        if Path::new(&path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    let version = git(&["describe", "--tags", "--exact-match", "HEAD"])
        .or_else(|| git(&["rev-parse", "--short", "HEAD"]))
        .unwrap_or_else(|| std::env::var("CARGO_PKG_VERSION").unwrap_or_default());
    println!("cargo:rustc-env=DIFFLSP_VERSION={version}");
}
