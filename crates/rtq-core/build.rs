//! Records the git commit the program is built from, as part of its version.
//! The version number alone does not tell whether an update took effect.

use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let version = env!("CARGO_PKG_VERSION");
    let commit = commit();
    match commit {
        Some(commit) => println!("cargo::rustc-env=RTQ_VERSION={version} ({commit})"),
        None => println!("cargo::rustc-env=RTQ_VERSION={version}"),
    }
}

/// The commit the sources are at, if they have git information.
fn commit() -> Option<String> {
    // Sources without git information may sit inside some other repository,
    // whose commit would be wrong here. In a worktree `.git` is a file.
    if !Path::new("../../.git").exists() {
        return None;
    }
    let commit = git(&["rev-parse", "--short", "HEAD"])?;
    // Without these, a new commit would leave the old one in a cached build.
    // The reflog grows with every commit, checkout and reset; the others cover
    // a repository that keeps none.
    let branch = git(&["symbolic-ref", "-q", "HEAD"]);
    for name in ["HEAD", "logs/HEAD", "packed-refs"]
        .into_iter()
        .chain(branch.as_deref())
    {
        // Watching a file that is missing would rebuild every time.
        if let Some(path) = git(&["rev-parse", "--git-path", name])
            && Path::new(&path).exists()
        {
            println!("cargo::rerun-if-changed={path}");
        }
    }
    Some(commit)
}

/// What git prints, or nothing if git is missing or fails.
fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?.trim().to_owned();
    (output.status.success() && !text.is_empty()).then_some(text)
}
