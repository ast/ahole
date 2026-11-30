//! Works out what `ahole --version` says beyond the version number: the commit
//! the binary was built from and when.
//!
//! Both can be given from outside, as the text to show, which is what a build
//! without a `.git` directory or one that has to be reproducible needs. The
//! Nix package is both:
//!
//!   AHOLE_GIT_HASH     the commit
//!   AHOLE_BUILD_TIME   the build time
//!
//! Without them the commit comes from `git` and the time from the clock.
//! `SOURCE_DATE_EPOCH` is deliberately not consulted: a Nix shell sets it to
//! 1980 for everything run inside it, and that is where this gets built.

use std::{
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};

fn main() {
    println!("cargo:rerun-if-env-changed=AHOLE_GIT_HASH");
    println!("cargo:rerun-if-env-changed=AHOLE_BUILD_TIME");
    // HEAD moves on checkout and commit, the index on staging: between them
    // they cover every change to the commit or to whether the tree is dirty.
    // A path that does not exist would make cargo rerun this every time.
    for file in [".git/HEAD", ".git/index"] {
        if Path::new(file).exists() {
            println!("cargo:rerun-if-changed={file}");
        }
    }

    let given = |name| std::env::var(name).ok().filter(|value| !value.is_empty());

    let hash = given("AHOLE_GIT_HASH")
        .or_else(git_hash)
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=AHOLE_GIT_HASH={hash}");

    let time = given("AHOLE_BUILD_TIME").unwrap_or_else(|| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        utc(now.map_or(0, |since| since.as_secs()))
    });
    println!("cargo:rustc-env=AHOLE_BUILD_TIME={time}");
}

/// The short hash of HEAD, marked when the tree has uncommitted changes.
fn git_hash() -> Option<String> {
    let git = |args: &[&str]| {
        let out = Command::new("git").args(args).output().ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let hash = git(&["rev-parse", "--short", "HEAD"])?;
    let dirty = git(&["status", "--porcelain"]).is_some_and(|status| !status.is_empty());
    Some(if dirty { format!("{hash}-dirty") } else { hash })
}

/// Seconds since 1970 as `2026-11-30T09:33:59Z`. Done by hand because a date
/// library is a lot of dependency for one line of output.
fn utc(seconds: u64) -> String {
    let (days, rest) = (seconds / 86_400, seconds % 86_400);
    // Howard Hinnant's days-to-civil algorithm, for dates from 1970 on.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}
