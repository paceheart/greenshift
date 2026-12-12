//! `greenshift init lein`: the `:greenshift` test selector merged into a
//! Leiningen project's `project.clj` ([`crate::lein::merge`]), which
//! `greenshift run lein` runs each group with, and with `--ci`, a GitHub
//! or Forgejo workflow of its own that runs `greenshift run lein` with
//! durable history, in the shape [`super::nextest`] writes for that
//! forge. Nothing else: the JUnit reporter comes with each run, so there
//! is no reporter in the repository, no profile and nothing in `~/.lein`.

use std::path::{Path, PathBuf};

use anyhow::Context;

use super::workflow::{Common, Runner};
pub use super::workflow::{
    ProjectDir, ProjectDirError, SetupCommand, SetupCommandError, TestArgsFile, TestArgsFileError,
    DEFAULT_TIMEOUT_MINUTES,
};
use super::{Action, Forge, Want};
use crate::lein::{self, Merge};
use crate::tainted::Tainted;

/// The Leiningen version the workflow installs (2.13.0's launcher
/// self-installs a snapshot jar that was never published).
const LEIN_VERSION: &str = "2.12.0";

/// The SHA-256 of [`LEIN_VERSION`]'s `bin/lein`, which the Forgejo
/// workflow downloads and checks itself.
const LEIN_SHA256: &str = "f8e1266c0c78c08bd4af6e111889ecc316c9dd56d1e8645bbee6c1703d351bc3";

/// The project file `init lein` edits.
pub const PROJECT_CLJ: &str = "project.clj";

/// A JDK version for `actions/setup-java`: a major version such as `25`,
/// or a fuller one such as `21.0.5`, so that it goes into YAML as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JavaVersion(String);

impl JavaVersion {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for JavaVersion {
    fn default() -> JavaVersion {
        JavaVersion("25".to_owned())
    }
}

/// Why a `--java-version` was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("expected a JDK version such as 25 or 21.0.5: digits and dots")]
pub struct JavaVersionError;

impl std::str::FromStr for JavaVersion {
    type Err = JavaVersionError;

    fn from_str(text: &str) -> Result<JavaVersion, JavaVersionError> {
        let ok = !text.is_empty()
            && text.len() <= 32
            && text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            && !text.starts_with('.')
            && !text.ends_with('.');
        if ok {
            Ok(JavaVersion(text.to_owned()))
        } else {
            Err(JavaVersionError)
        }
    }
}

/// What the workflow is made from.
#[derive(Debug, Clone)]
pub struct Settings<'a> {
    /// What every workflow is made from; its `test_args` are `lein test`
    /// arguments.
    pub common: Common<'a>,
    pub java: &'a JavaVersion,
    /// Where the project is: the tests run there.
    pub project: &'a ProjectDir,
}

/// Where the workflow goes for `forge`: where `init nextest` writes its.
pub fn workflow_path(forge: Forge) -> PathBuf {
    forge.workflow_path()
}

/// The workflow `init lein --ci` wants.
pub fn wants(settings: &Settings<'_>) -> Vec<Want> {
    vec![Want {
        path: workflow_path(settings.common.forge),
        content: workflow(settings),
    }]
}

/// What the Leiningen workflow's shared parts say it runs.
const RUNNER: Runner = Runner {
    tests: "the Leiningen tests",
    command: "lein test",
    pass_args: r#" -- "${args[@]}""#,
};

/// The CI workflow for `settings`.
pub fn workflow(settings: &Settings<'_>) -> String {
    let template = match settings.common.forge {
        Forge::Github => include_str!("lein/github.yml"),
        Forge::Forgejo => include_str!("lein/forgejo.yml"),
    };
    let project = settings.project;
    let (working_directory, history_files) = if project.is_root() {
        (
            String::new(),
            "            --history-cache-dir .greenshift/cache \
             --history-artifact .greenshift/publish.sqlite \\\n",
        )
    } else {
        (
            format!("        working-directory: '{}'\n", project.as_str()),
            // greenshift's own files stay in the repository root, where
            // the cache and artifact steps and the publisher find them.
            concat!(
                "            --history-cache-dir \"$GITHUB_WORKSPACE/.greenshift/cache\" \\\n",
                "            --history-artifact \"$GITHUB_WORKSPACE/.greenshift/publish.sqlite\" \\\n",
            ),
        )
    };
    let project_clj = project.join(PROJECT_CLJ);
    settings.common.fill(
        template,
        &RUNNER,
        project,
        &[
            ("@WORKING_DIRECTORY@\n", &working_directory),
            ("@HISTORY_FILES@\n", history_files),
            ("@PROJECT_CLJ@", &project_clj),
            ("@JAVA@", settings.java.as_str()),
            ("@LEIN_SHA256@", LEIN_SHA256),
            ("@LEIN@", LEIN_VERSION),
        ],
    )
}

/// What to do with `project.clj` in `project` under `root`: add the
/// selector, nothing when it is there already, or a conflict when a
/// different one is, unless `force`. A missing file is nothing to do
/// (`None`) when the project is `assembled` in CI, in a directory of its
/// own, and otherwise an error, as is an unreadable or symlinked file,
/// one reached through a symlinked directory, or a computed
/// `:test-selectors`; and then nothing is written.
pub fn project_action(
    root: &Path,
    project: &ProjectDir,
    assembled: bool,
    force: bool,
) -> anyhow::Result<Option<Action>> {
    let path = PathBuf::from(project.join(PROJECT_CLJ));
    let Some(bytes) = super::read_existing(root, &path)? else {
        if assembled && !project.is_root() {
            return Ok(None);
        }
        if project.is_root() {
            anyhow::bail!(
                "no project.clj here; run `greenshift init lein` in the root of a Leiningen \
                 project. Nothing written"
            );
        }
        anyhow::bail!(
            "no {} here; give --project-dir the Leiningen project's directory, relative to \
             the repository root, and run `greenshift init lein` in that root. Nothing written",
            Tainted::from(&*path)
        );
    };
    let text = String::from_utf8(bytes)
        .with_context(|| format!("{} is not UTF-8; nothing written", Tainted::from(&*path)))?;
    let merged = lein::merge(&text, force).context("nothing written")?;
    Ok(Some(match merged {
        Merge::Unchanged => Action::Unchanged { path },
        Merge::Changed(content) => Action::Edit {
            path,
            content: content.into_bytes(),
            what: "the :greenshift test selector".to_owned(),
        },
        Merge::Conflict => Action::Conflict {
            why: Some(format!(
                "{} has a :greenshift test selector that differs from what init writes; \
                 left alone (--force replaces it)",
                Tainted::from(&*path)
            )),
            path,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::push::{Push, Source};
    use crate::init::{Release, Sha256};

    #[test]
    fn every_placeholder_is_filled() {
        let release: Release = "v0.3.0".parse().unwrap();
        let sha256: Sha256 = "a".repeat(64).parse().unwrap();
        let java = JavaVersion::default();
        let nested: ProjectDir = "upstream/app".parse().unwrap();
        let setup: SetupCommand = "./assemble".parse().unwrap();
        let test_args: TestArgsFile = "ci/args".parse().unwrap();
        for (forge, project) in [Forge::Github, Forge::Forgejo]
            .into_iter()
            .flat_map(|forge| [(forge, ProjectDir::default()), (forge, nested.clone())])
        {
            let project = &project;
            let runs_on = forge.default_runner();
            let text = workflow(&Settings {
                common: Common {
                    forge,
                    release: &release,
                    sha256: &sha256,
                    runs_on: &runs_on,
                    setup: Some(&setup),
                    test_args: Some(&test_args),
                    push: &Push {
                        branches: vec!["main".into()],
                        source: Source::DefaultBranch,
                        default: crate::init::push::DefaultBranch {
                            branch: "main".into(),
                            found: crate::init::push::Found::Guessed {
                                remote: "origin".into(),
                            },
                            refused: Vec::new(),
                        },
                    },
                    timeout_minutes: Some(30),
                },
                java: &java,
                project,
            });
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
            assert!(left.is_empty(), "{forge:?}: {left:?}");
        }
    }

    #[test]
    fn java_versions_are_digits_and_dots() {
        for ok in ["25", "21", "21.0.5", "8"] {
            assert_eq!(ok.parse::<JavaVersion>().unwrap().as_str(), ok);
        }
        for bad in ["", "v25", "25-ea", ".25", "25.", "2 5", "'25'"] {
            assert!(bad.parse::<JavaVersion>().is_err(), "{bad:?}");
        }
    }
}
