//! `greenshift init nextest`: the files a cargo-nextest repository needs
//! to run its tests with `greenshift run nextest` in CI, keeping the
//! durable history as docs/design/durable-history.md designs it.

use std::path::PathBuf;

use super::workflow::{indent, Common, ProjectDir, Runner};
use super::{Forge, Want};

/// The cargo-nextest version the workflow installs unless
/// `--nextest-version` says otherwise, as the durable-history reference
/// workflow pins it (a test holds them together).
const NEXTEST_VERSION: &str = "0.9.143";

/// A cargo-nextest version for `cargo install --version`:
/// `MAJOR.MINOR.PATCH`, each a decimal number with no leading zero, so
/// that it goes into the workflow as it is and names one release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextestVersion(String);

impl NextestVersion {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for NextestVersion {
    fn default() -> NextestVersion {
        NextestVersion(NEXTEST_VERSION.to_owned())
    }
}

impl std::fmt::Display for NextestVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a `--nextest-version` was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected a cargo-nextest version such as 0.9.143: three numbers, no leading zeros")]
pub struct NextestVersionError;

impl std::str::FromStr for NextestVersion {
    type Err = NextestVersionError;

    fn from_str(text: &str) -> Result<NextestVersion, NextestVersionError> {
        let number = |part: &str| {
            !part.is_empty()
                && part.len() <= 20
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
        };
        let parts: Vec<&str> = text.split('.').collect();
        if parts.len() == 3 && parts.iter().all(|part| number(part)) {
            Ok(NextestVersion(text.to_owned()))
        } else {
            Err(NextestVersionError)
        }
    }
}

/// What the workflow is made from.
#[derive(Debug, Clone)]
pub struct Settings<'a> {
    /// What every workflow is made from; its `test_args` are `cargo
    /// nextest run` arguments.
    pub common: Common<'a>,
    /// The cargo-nextest the test jobs install.
    pub nextest: &'a NextestVersion,
}

/// Where the workflow goes for `forge`.
pub fn workflow_path(forge: Forge) -> PathBuf {
    forge.workflow_path()
}

/// The files `init nextest` wants, in the order it reports them: only the
/// workflow. `run nextest` has nextest write JUnit to files of its own, so
/// the repository's `.config/nextest.toml` needs nothing and is left alone.
pub fn wants(settings: &Settings<'_>) -> Vec<Want> {
    vec![Want {
        path: workflow_path(settings.common.forge),
        content: workflow(settings),
    }]
}

/// What the nextest workflow's shared parts say it runs. The test step
/// gives `run nextest` `-- --no-fail-fast` and then the arguments file's.
const RUNNER: Runner = Runner {
    tests: "the Rust tests",
    command: "cargo nextest run",
    backend: "nextest",
    run_args: " -- --no-fail-fast",
    pass_args: r#" "${args[@]}""#,
};

/// The CI workflow for `settings`. The scripts it splices in have no
/// placeholders of their own.
pub fn workflow(settings: &Settings<'_>) -> String {
    let (template, toolchain) = match settings.common.forge {
        Forge::Github => (
            include_str!("nextest/github.yml"),
            include_str!("nextest/github-toolchain.yml"),
        ),
        Forge::Forgejo => (
            include_str!("nextest/forgejo.yml"),
            include_str!("nextest/forgejo-toolchain.yml"),
        ),
    };
    let install_rust = indent(include_str!("nextest/install-rust.sh"), 10);
    settings.common.fill(
        template,
        toolchain,
        &RUNNER,
        &ProjectDir::default(),
        &[
            ("@INSTALL_RUST@\n", &install_rust),
            ("@NEXTEST@", settings.nextest.as_str()),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::push::{DefaultBranch, Found, Push, Source};
    use crate::init::workflow::{SetupCommand, TestArgsFile};
    use crate::init::{Release, Sha256};

    #[test]
    fn every_placeholder_is_filled() {
        let release: Release = "v0.2.0".parse().unwrap();
        let sha256: Sha256 = "a".repeat(64).parse().unwrap();
        for (forge, single_job) in [Forge::Github, Forge::Forgejo]
            .into_iter()
            .flat_map(|forge| [(forge, false), (forge, true)])
        {
            let runs_on = forge.default_runner();
            let push = Push {
                branches: vec!["main".into()],
                source: Source::DefaultBranch,
                default: DefaultBranch {
                    branch: "main".into(),
                    found: Found::Guessed {
                        remote: "origin".into(),
                    },
                    refused: Vec::new(),
                },
            };
            let setup: SetupCommand = "make".parse().unwrap();
            let test_args: TestArgsFile = "ci/args".parse().unwrap();
            let settings = Settings {
                common: Common {
                    forge,
                    release: &release,
                    sha256: &sha256,
                    runs_on: &runs_on,
                    setup: Some(&setup),
                    test_args: Some(&test_args),
                    push: &push,
                    timeout_minutes: Some(30),
                    single_job,
                },
                nextest: &NextestVersion::default(),
            };
            let text = workflow(&settings);
            // Any `@NAME@` left, whether or not `workflow` knows the name.
            let parts: Vec<&str> = text.split('@').collect();
            // Every piece with an `@` on both sides; `split` yields at
            // least one piece, so `len() - 1` cannot underflow.
            let between = parts.get(1..parts.len() - 1).unwrap_or(&[]);
            let left: Vec<&&str> = between
                .iter()
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .bytes()
                            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                })
                .collect();
            assert!(left.is_empty(), "{forge:?} {single_job}: {left:?}");
        }
    }

    #[test]
    fn nextest_versions_are_three_numbers() {
        for ok in ["0.9.143", "1.0.0", "10.20.30"] {
            assert_eq!(ok.parse::<NextestVersion>().unwrap().as_str(), ok);
        }
        assert_eq!(NextestVersion::default().as_str(), NEXTEST_VERSION);
        for bad in [
            "",
            "0.9",
            "0.9.1.2",
            "v0.9.1",
            "0.09.1",
            "0.9.x",
            "0.9.1-rc.1",
            "0.9.1 ",
            "0..1",
        ] {
            assert!(bad.parse::<NextestVersion>().is_err(), "{bad:?}");
        }
    }
}
