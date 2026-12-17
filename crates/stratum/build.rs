//! Records the git revision for `stratum version`.
//!
//! `STRATUM_GIT_REV` wins when set (the Docker build passes it, since the
//! image build has no `.git`). Otherwise `git rev-parse` is tried; without
//! git the revision is "unknown".

use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=STRATUM_GIT_REV");
    let rev = std::env::var("STRATUM_GIT_REV")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            Command::new("git")
                .args(["rev-parse", "--short=12", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=STRATUM_GIT_REV={rev}");
}
