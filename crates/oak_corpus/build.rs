//! Stamp the binary, not the checkout where someone later runs it.

use std::env;
use std::process::Command;

use sha2::Digest;
use sha2::Sha256;

fn main() {
    println!(
        "cargo:rustc-env=OAK_PROFILE={}",
        env::var("PROFILE").unwrap_or_default()
    );
    for path in ["../../crates", "../../Cargo.toml", "../../Cargo.lock"] {
        println!("cargo:rerun-if-changed={path}");
    }
    for name in ["HEAD", "index"] {
        if let Some(path) = git(&["rev-parse", "--git-path", name]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    if let Some(reference) = git(&["symbolic-ref", "-q", "HEAD"]) &&
        let Some(path) = git(&["rev-parse", "--git-path", &reference])
    {
        println!("cargo:rerun-if-changed={path}");
    }
    if let Some(revision) = git(&["rev-parse", "HEAD"]) {
        println!("cargo:rustc-env=OAK_REVISION={revision}");
    }
    if let Some(status) = git(&["status", "--porcelain"]) {
        println!("cargo:rustc-env=OAK_DIRTY={}", !status.is_empty());
        if !status.is_empty() &&
            let Some(diff) =
                git_bytes(&["diff", "--binary", "--no-ext-diff", "--no-textconv", "HEAD"])
        {
            println!(
                "cargo:rustc-env=OAK_TRACKED_DIFF={}",
                hex::encode(Sha256::digest(diff))
            );
        }
    }
}

fn git(args: &[&str]) -> Option<String> {
    Some(String::from_utf8_lossy(&git_bytes(args)?).trim().to_owned())
}

fn git_bytes(args: &[&str]) -> Option<Vec<u8>> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()?;
    output.status.success().then_some(output.stdout)
}
