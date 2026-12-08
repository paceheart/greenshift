//! Shared fixtures for history transport tests: a bare remote, and a run
//! recorded in a store.

use std::path::Path;
use std::process::Command;

use greenshift::store::{NewRun, Store};

/// A fresh bare Git repository at `path`, to serve as a history remote.
pub fn repository(path: &Path) {
    assert!(Command::new("git")
        .args(["init", "--bare"])
        .arg(path)
        .output()
        .unwrap()
        .status
        .success());
}

/// Record one run with no results from `source` on `branch` in the store at
/// `path`, creating the store if it is not there.
pub fn record_on(path: &Path, source: &str, branch: &str) {
    let mut store = Store::open(path).unwrap();
    store
        .record_run(
            &NewRun {
                commit: None,
                source,
                files: &[],
                partial: false,
                branch: Some(branch),
                tag: None,
                ci_run: None,
                started_at: None,
            },
            std::iter::empty(),
        )
        .unwrap();
}
