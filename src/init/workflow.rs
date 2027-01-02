//! What the workflows `init nextest` and `init lein --ci` write have in
//! common, made in one place: the options both take (`--setup`,
//! `--test-args-file`, `--timeout-minutes`, `--single-job`,
//! `--default-branch` and `--branches`), the jobs, the header that names them and says when the workflow
//! runs, its triggers, the setup step, the reading of the arguments file,
//! and the filling in of a template's `@NAME@` placeholders ([`fill`]).
//! Each backend gives its own header, its toolchain steps and what only it
//! has; a forge has one template for each job, whatever the backend.

use super::push::{Push, Source};
use super::{Forge, Release, RunnerLabel, Sha256};

/// The job that runs the rich tests, unless `--single-job` is given.
pub const RICH_JOB: &str = "rich";

/// The job that runs the poor tests after them.
pub const POOR_JOB: &str = "poor";

/// The pushes the publish job runs for.
const BRANCH_PUSH: &str = "github.event_name == 'push' && startsWith(github.ref, 'refs/heads/')";

/// How long each test job may run, in minutes, unless `--timeout-minutes`
/// says otherwise: room for a whole-suite run in one job, but well short of the
/// forge's own limit (GitHub's is 360).
pub const DEFAULT_TIMEOUT_MINUTES: u32 = 120;

/// Where the project is, relative to the repository root, as
/// `--project-dir` gives it: `/`-separated parts of letters, digits and
/// `.`, `_`, `-`, so that it goes into YAML and a `hashFiles` pattern as
/// it is. `.` parts, empty ones and a trailing `/` are dropped, so
/// `./vaelii/` is `vaelii`, and `.` is the root itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectDir(String);

impl ProjectDir {
    /// The directory as the workflow names it, with no trailing `/`;
    /// empty for the root.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is the repository root itself.
    pub fn is_root(&self) -> bool {
        self.0.is_empty()
    }

    /// `name` in the directory, relative to the repository root.
    pub fn join(&self, name: &str) -> String {
        if self.is_root() {
            name.to_owned()
        } else {
            format!("{}/{name}", self.0)
        }
    }
}

/// Why a `--project-dir` was refused. No message repeats the value: clap
/// names it already.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProjectDirError {
    #[error("expected a directory relative to the repository root, such as upstream/app")]
    Empty,
    #[error("expected a directory relative to the repository root, not an absolute path")]
    Absolute,
    #[error("expected a directory inside the repository: no `..` parts")]
    Parent,
    #[error(
        "expected a directory of at most 1024 letters, digits, '.', '_', '-' and '/' separators"
    )]
    Chars,
}

impl std::str::FromStr for ProjectDir {
    type Err = ProjectDirError;

    fn from_str(text: &str) -> Result<ProjectDir, ProjectDirError> {
        if text.is_empty() {
            return Err(ProjectDirError::Empty);
        }
        if text.starts_with('/') {
            return Err(ProjectDirError::Absolute);
        }
        let parts: Vec<&str> = text
            .split('/')
            .filter(|part| !part.is_empty() && *part != ".")
            .collect();
        if parts.contains(&"..") {
            return Err(ProjectDirError::Parent);
        }
        let ok = text.len() <= 1024
            && text
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b));
        if !ok {
            return Err(ProjectDirError::Chars);
        }
        Ok(ProjectDir(parts.join("/")))
    }
}

/// A shell command for `--setup`, which the workflow runs in bash, in
/// the repository root, as a step of its own before the tests: kept as
/// given, but for leading and trailing whitespace, and with nothing a
/// YAML block scalar cannot hold as it is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupCommand(String);

impl SetupCommand {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a `--setup` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SetupCommandError {
    #[error("expected a shell command, not an empty one")]
    Empty,
    #[error(
        "expected a shell command of text, newlines and tabs: no carriage returns or \
         other control characters"
    )]
    Control,
}

impl std::str::FromStr for SetupCommand {
    type Err = SetupCommandError;

    fn from_str(text: &str) -> Result<SetupCommand, SetupCommandError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(SetupCommandError::Empty);
        }
        // YAML takes U+2028, U+2029 and U+0085 (a control) as line breaks,
        // and U+FEFF as a byte order mark; U+FFFE and U+FFFF are not
        // printable characters, which YAML may not hold.
        let bad = |c: char| {
            (c.is_control() && c != '\n' && c != '\t')
                || matches!(
                    c,
                    '\u{2028}' | '\u{2029}' | '\u{feff}' | '\u{fffe}' | '\u{ffff}'
                )
        };
        if text.chars().any(bad) {
            return Err(SetupCommandError::Control);
        }
        Ok(SetupCommand(text.to_owned()))
    }
}

/// The file of test arguments for `--test-args-file`, relative to the
/// project directory, as the workflow reads it: `/`-separated parts as
/// for [`ProjectDir`], so that it goes into the workflow's bash and
/// comments as it is, naming a file, not the directory itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestArgsFile(String);

impl TestArgsFile {
    /// The file, relative to the project directory.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a `--test-args-file` was refused. No message repeats the value:
/// clap names it already.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TestArgsFileError {
    #[error(
        "expected a file relative to the project directory (--project-dir, or the repository \
         root), such as test-args"
    )]
    Empty,
    #[error("expected a file relative to the project directory, not an absolute path")]
    Absolute,
    #[error("expected a file inside the project directory: no `..` parts")]
    Parent,
    #[error("expected a path of at most 1024 letters, digits, '.', '_', '-' and '/' separators")]
    Chars,
    #[error("expected a file, not a directory")]
    Directory,
}

impl std::str::FromStr for TestArgsFile {
    type Err = TestArgsFileError;

    fn from_str(text: &str) -> Result<TestArgsFile, TestArgsFileError> {
        let path = text.parse::<ProjectDir>().map_err(|error| match error {
            ProjectDirError::Empty => TestArgsFileError::Empty,
            ProjectDirError::Absolute => TestArgsFileError::Absolute,
            ProjectDirError::Parent => TestArgsFileError::Parent,
            ProjectDirError::Chars => TestArgsFileError::Chars,
        })?;
        // `ci/`, `ci/.` and `.` name directories.
        if path.is_root() || matches!(text.rsplit('/').next(), Some("" | ".")) {
            return Err(TestArgsFileError::Directory);
        }
        Ok(TestArgsFile(path.as_str().to_owned()))
    }
}

/// What a backend's test step runs, as the shared parts of its workflow
/// name it.
#[derive(Debug, Clone, Copy)]
pub struct Runner {
    /// What greenshift runs, after `greenshift runs` in the header.
    pub tests: &'static str,
    /// The command `--test-args-file` gives its arguments to, such as
    /// `lein test`.
    pub command: &'static str,
    /// The backend, as `greenshift run` takes it.
    pub backend: &'static str,
    /// What the test step gives the backend after `--commit`, before the
    /// arguments file's arguments.
    pub run_args: &'static str,
    /// What the test step's command line ends with to pass the arguments
    /// file's arguments, `args` in bash, on.
    pub pass_args: &'static str,
}

/// What every workflow is made from, whatever the backend.
#[derive(Debug, Clone)]
pub struct Common<'a> {
    pub forge: Forge,
    pub release: &'a Release,
    pub sha256: &'a Sha256,
    /// The runner label every job runs on.
    pub runs_on: &'a RunnerLabel,
    /// What to run before the tests, if anything.
    pub setup: Option<&'a SetupCommand>,
    /// The file of test arguments the tests run with, if any; without it,
    /// the test command's default selection.
    pub test_args: Option<&'a TestArgsFile>,
    /// The branches the workflow runs on for pushes.
    pub push: &'a Push,
    /// How long each test job may run, in minutes, if given; else
    /// [`DEFAULT_TIMEOUT_MINUTES`].
    pub timeout_minutes: Option<u32>,
    /// Whether one job runs every test, rather than one the rich tests and
    /// another the poor ones after it.
    pub single_job: bool,
}

/// A forge's job templates, and the steps that differ between a workflow with
/// one test job and one with a rich and a poor job.
struct JobTemplates {
    /// The job that plans: `test`, or `rich`.
    test: &'static str,
    poor: &'static str,
    publish: &'static str,
    /// The rich job's step that uploads the split.
    hand_on: &'static str,
    /// The publish job's step that takes the one test job's run.
    download_run: &'static str,
    /// Its steps that take the poor job's run, or else the rich job's.
    download_either_run: &'static str,
}

impl JobTemplates {
    fn of(forge: Forge) -> JobTemplates {
        match forge {
            Forge::Github => JobTemplates {
                test: include_str!("github/test-job.yml"),
                poor: include_str!("github/poor-job.yml"),
                publish: include_str!("github/publish-job.yml"),
                hand_on: include_str!("github/hand-on.yml"),
                download_run: include_str!("github/download-run.yml"),
                download_either_run: include_str!("github/download-either-run.yml"),
            },
            Forge::Forgejo => JobTemplates {
                test: include_str!("forgejo/test-job.yml"),
                poor: include_str!("forgejo/poor-job.yml"),
                publish: include_str!("forgejo/publish-job.yml"),
                hand_on: include_str!("forgejo/hand-on.yml"),
                download_run: include_str!("forgejo/download-run.yml"),
                download_either_run: include_str!("forgejo/download-either-run.yml"),
            },
        }
    }
}

impl Common<'_> {
    /// The workflow's jobs, still with the placeholders [`Common::fill`]
    /// fills in.
    fn jobs(&self) -> String {
        let of = JobTemplates::of(self.forge);
        if self.single_job {
            let after =
                format!("    needs: test\n    if: ${{{{ !cancelled() && {BRANCH_PUSH} }}}}\n");
            let test = fill(
                of.test,
                &[
                    ("@JOB@", "test"),
                    ("@RICH_TO@", ""),
                    ("@OLD_OUTPUT@", "@RUN_FILE@"),
                    ("@RUN_ARTIFACT@", "greenshift-history"),
                    ("@HAND_ON@\n", ""),
                ],
            );
            let publish = fill(
                of.publish,
                &[
                    ("@AFTER_TESTS@\n", &after),
                    ("@DOWNLOAD@\n", of.download_run),
                    ("@HAS_RUN@", "steps.artifact.outcome == 'success'"),
                    (
                        "@NO_RUN@",
                        "!cancelled() && steps.artifact.outcome == 'failure'",
                    ),
                ],
            );
            return format!("{test}\n{publish}");
        }
        let after = format!(
            "    needs: [{RICH_JOB}, {POOR_JOB}]\n    \
             # always(): also when poor, or the run during it, was cancelled.\n    \
             if: ${{{{ always() && (needs.{RICH_JOB}.result == 'success' || \
             needs.{RICH_JOB}.result == 'failure') && {BRANCH_PUSH} }}}}\n"
        );
        let rich = fill(
            of.test,
            &[
                ("@JOB@", RICH_JOB),
                ("@RICH_TO@", " --rich-to @HANDOFF@"),
                ("@OLD_OUTPUT@", "@RUN_FILE@ @HANDOFF@"),
                ("@RUN_ARTIFACT@", "greenshift-history-rich"),
                ("@HAND_ON@\n", of.hand_on),
            ],
        );
        let publish = fill(
            of.publish,
            &[
                ("@AFTER_TESTS@\n", &after),
                ("@DOWNLOAD@\n", of.download_either_run),
                (
                    "@HAS_RUN@",
                    "steps.both.outputs.run != '' || steps.rich.outputs.run != ''",
                ),
                (
                    "@NO_RUN@",
                    "steps.both.outputs.run == '' && steps.rich.outputs.run == ''",
                ),
            ],
        );
        format!("{rich}\n{}\n{publish}", of.poor)
    }

    /// `template` with its jobs, whose tests need the steps `toolchain`, put
    /// in, and then every placeholder the workflows share filled in, for the
    /// tests `runner` runs in `project`, and `own`, the backend's own, in one
    /// pass ([`fill`]).
    pub fn fill(
        &self,
        template: &str,
        toolchain: &str,
        runner: &Runner,
        project: &ProjectDir,
        own: &[(&str, &str)],
    ) -> String {
        let template = fill(template, &[("@JOBS@\n", &self.jobs())]);
        let template = fill(&template, &[("@TOOLCHAIN@\n", toolchain)]);
        let install = indent(include_str!("nextest/install.sh"), 10);
        let (selection, read_test_args, pass_args) = match self.test_args {
            None => (
                comment(&format!(
                    "greenshift runs {} (`{}`'s default selection),",
                    runner.tests, runner.command
                )),
                String::new(),
                "",
            ),
            Some(file) => {
                let shown = project.join(file.as_str());
                (
                    comment(&format!(
                        "greenshift runs {} (those `{}` selects with the arguments in {shown}, \
                         one per line, from --test-args-file),",
                        runner.tests, runner.command
                    )),
                    indent(
                        &fill(
                            include_str!("test-args.sh"),
                            &[
                                ("@ARGS_FILE@", file.as_str()),
                                ("@SHOWN@", &shown),
                                ("@COMMAND@", runner.command),
                            ],
                        ),
                        10,
                    ),
                    runner.pass_args,
                )
            }
        };
        let timeout = self
            .timeout_minutes
            .unwrap_or(DEFAULT_TIMEOUT_MINUTES)
            .to_string();
        let setup = self.setup.map_or_else(String::new, |setup| {
            format!(
                "      # From --setup: run in the repository root, before the tests.\n      \
                 - name: Set up the project\n        shell: bash\n        run: |\n{}",
                indent(setup.as_str(), 10)
            )
        });
        // greenshift's own files stay in the repository root, where the cache
        // and artifact steps and the other jobs find them.
        let (working_directory, root, next) = if project.is_root() {
            (String::new(), None, " ")
        } else {
            (
                format!("        working-directory: '{}'\n", project.as_str()),
                Some("$GITHUB_WORKSPACE"),
                " \\\n            ",
            )
        };
        let own_file = |name: &str| match root {
            None => format!(".greenshift/{name}"),
            Some(root) => format!("\"{root}/.greenshift/{name}\""),
        };
        let run_file = own_file("publish.sqlite");
        let handoff = own_file("handoff");
        let history_files = format!(
            "            --history-cache-dir {}{next}--history-artifact {run_file} \\\n",
            own_file("cache")
        );
        let (test_jobs, concurrency) = if self.single_job {
            (include_str!("github/test-job.txt"), "")
        } else {
            (
                include_str!("github/rich-poor-jobs.txt"),
                include_str!("forgejo/concurrency.yml"),
            )
        };
        let required = comment(&self.required());
        let again = self.again(project);
        let triggers = self.triggers(&timeout);
        let push_branches = self.push.yaml();
        let mut placeholders = vec![
            ("@NOT_ISOLATED@\n", include_str!("forgejo/not-isolated.txt")),
            ("@FORGEJO_ACTIONS@\n", include_str!("forgejo/actions.txt")),
            ("@AGAIN@\n", &again),
            ("@SELECTION@\n", &selection),
            ("@REQUIRED@\n", &required),
            ("@TRIGGERS@\n", &triggers),
            ("@TEST_JOBS@\n", test_jobs),
            ("@CONCURRENCY@\n", concurrency),
            ("@PUSH_BRANCHES@", &push_branches),
            ("@READ_TEST_ARGS@\n", &read_test_args),
            ("@BACKEND@", runner.backend),
            ("@RUN_ARGS@", runner.run_args),
            ("@TEST_ARGS@", pass_args),
            ("@WORKING_DIRECTORY@\n", &working_directory),
            ("@HISTORY_FILES@\n", &history_files),
            ("@RUN_FILE@", &run_file),
            ("@HANDOFF@", &handoff),
            ("@INSTALL@\n", &install),
            ("@RELEASE@", self.release.as_str()),
            ("@SHA256@", self.sha256.as_str()),
            ("@RUNS_ON@", self.runs_on.as_str()),
            ("@TIMEOUT@", &timeout),
            ("@SETUP@\n", &setup),
        ];
        placeholders.extend_from_slice(own);
        fill(&template, &placeholders)
    }

    /// The header's paragraph on which check to require.
    fn required(&self) -> String {
        if self.single_job {
            return "Make it a required check only if you mean to.".to_owned();
        }
        format!(
            "The job `{RICH_JOB}` runs the tests most likely to fail, and `{POOR_JOB}` the \
             others once it has ended, passed or failed. Make the check `{}` a required one, and \
             neither `{POOR_JOB}` nor `publish`: a merge then waits only for the rich tests. It \
             still waits for any other required check, so a workflow of the repository's own \
             that runs the whole suite must stop being one. The publisher records both groups as \
             one run or, when `{POOR_JOB}` uploaded none, cancelled say, the rich results alone \
             as a partial run. When an uploaded run cannot be downloaded it publishes nothing and \
             fails: re-run it.",
            self.forge.check(RICH_JOB, "push")
        )
    }

    /// The header's lines asking for the options given again when init
    /// runs again, as the workflow goes without any not given; none when
    /// none was given.
    fn again(&self, project: &ProjectDir) -> String {
        let flags: Vec<&str> = [
            (
                self.push.default.found == super::push::Found::Given,
                "--default-branch",
            ),
            (
                matches!(self.push.source, Source::Given { .. }),
                "--branches",
            ),
            (self.setup.is_some(), "--setup"),
            (!project.is_root(), "--project-dir"),
            (self.test_args.is_some(), "--test-args-file"),
            (self.timeout_minutes.is_some(), "--timeout-minutes"),
            (self.single_job, "--single-job"),
        ]
        .into_iter()
        .filter_map(|(given, flag)| given.then_some(flag))
        .collect();
        match flags.as_slice() {
            [] => String::new(),
            [flag] => comment(&format!(
                "Give it the same {flag} too, or the new workflow goes without it."
            )),
            [init @ .., last] => comment(&format!(
                "Give it the same {} and {last} too, or the new workflow goes without them.",
                init.join(", ")
            )),
        }
    }

    /// The header's paragraph on when the workflow runs, and how long,
    /// for test jobs that stop after `timeout` minutes.
    fn triggers(&self, timeout: &str) -> String {
        let (why_not, stops) = if self.single_job {
            (
                ", as a whole-suite run in one job can take a long time",
                "test job stops",
            )
        } else {
            ("", "rich and poor jobs each stop")
        };
        let cancels = match self.forge {
            Forge::Github if !self.single_job => {
                "A push cancels its branch's rich job still going, but on the default branch; \
                 there a newer push replaces only a rich job still waiting to start. Neither a \
                 push nor a merge cancels a poor job."
            }
            Forge::Forgejo if !self.single_job => {
                "A push cancels nothing: Forgejo follows `concurrency` only for a whole workflow, \
                 so it would cancel the poor and publish jobs with the rich one, and the rich \
                 results would be lost. They are lost when a run is cancelled by hand."
            }
            Forge::Github => {
                "A push cancels its branch's run still going, but on the default branch, where \
                 a run that has started goes on to publish; there a newer push replaces only a \
                 run still waiting to start."
            }
            Forge::Forgejo => {
                "The test job's concurrency group, which on GitHub keeps a push from cancelling \
                 the default branch's run, has no effect on Forgejo, which follows `concurrency` \
                 only for a whole workflow: a push there may cancel the run still going on its \
                 branch, the default branch's too (current Forgejo does so by default), and a \
                 cancelled run does not publish."
            }
        };
        comment(&format!(
            "It runs on pushes to {} ({}), and by hand, not on pull requests{why_not}; add \
             `pull_request` below to run it there too (pull requests never publish). The {stops} \
             after {timeout} minutes \
             (--timeout-minutes). {cancels}",
            self.push.pushed_to(),
            why_these_branches(self.push)
        ))
    }
}

/// `template` with each of `placeholders`, `(name, value)`, replaced by
/// its value, in one pass: nothing a value holds, a `--setup` command's
/// own `@RELEASE@` say, is taken for a placeholder. A name may end in a
/// newline, so that an empty value leaves no blank line.
pub fn fill(template: &str, placeholders: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find('@') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // The longest name matching, so that `@A@\n` wins over `@A@`.
        let found = placeholders
            .iter()
            .filter(|(name, _)| rest.starts_with(name))
            .max_by_key(|(name, _)| name.len());
        match found {
            Some((name, value)) => {
                out.push_str(value);
                rest = &rest[name.len()..];
            }
            None => {
                out.push('@');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// `text` as `#` comment lines of at most 79 columns, but for a word
/// longer than that.
pub fn comment(text: &str) -> String {
    let mut out = String::new();
    let mut line = String::from("#");
    for word in text.split_whitespace() {
        if line.len() > 1 && line.len() + 1 + word.len() > 79 {
            out.push_str(&line);
            out.push('\n');
            line = String::from("#");
        }
        line.push(' ');
        line.push_str(word);
    }
    out.push_str(&line);
    out.push('\n');
    out
}

/// Every line of `text` indented by `by` spaces.
pub fn indent(text: &str, by: usize) -> String {
    let pad = " ".repeat(by);
    text.lines()
        .map(|line| {
            if line.is_empty() {
                "\n".to_owned()
            } else {
                format!("{pad}{line}\n")
            }
        })
        .collect()
}

/// Why the workflow runs on `push`'s branches, for its header.
fn why_these_branches(push: &Push) -> String {
    let no_filter =
        "the repository's test workflows have no one push branch filter for init to copy";
    // A remote HEAD init refused is one git named: say so, not that git
    // could not name one.
    let (unnamed, which) = if push.default.refused.is_empty() {
        ("git could not name it", "which git could not name")
    } else {
        (
            "git named none init can take",
            "which git named none init can take",
        )
    };
    match &push.source {
        Source::Copied { path, added } => {
            let copied = format!(
                "as {} does: init copied its push branch filter",
                path.display()
            );
            let branch = &push.default.branch;
            if !added {
                copied
            } else if push.guessed() {
                format!(
                    "{copied}, and added {branch}, the default branch as far as init can tell \
                     ({unnamed}), so that pushes there run and publish the history; \
                     init again with --default-branch NAME if {branch} is not the default branch"
                )
            } else {
                format!(
                    "{copied}, and added {branch}, the default branch, so that pushes there \
                     run and publish the history"
                )
            }
        }
        Source::Given { added } => {
            let branch = &push.default.branch;
            if !added {
                "from --branches".to_owned()
            } else if push.guessed() {
                format!(
                    "from --branches, and added {branch}, the default branch as far as init can \
                     tell ({unnamed}), so that pushes there run and publish the \
                     history; init again with --default-branch NAME if {branch} is not the \
                     default branch"
                )
            } else {
                format!(
                    "from --branches, and added {branch}, the default branch, so that pushes \
                     there run and publish the history"
                )
            }
        }
        Source::DefaultBranch if push.guessed() => format!(
            "taken for the default branch, {which}, as {no_filter}; \
             init again with --default-branch NAME if {} is not the default branch",
            push.listed()
        ),
        Source::DefaultBranch => format!("the default branch, as {no_filter}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_replaces_each_placeholder_once_and_never_what_a_value_holds() {
        let filled = fill(
            "a @X@ b @X@\n@Y@\nc@Y@ d@ e@Z@ me@example",
            &[("@X@", "@Y@"), ("@Y@\n", ""), ("@Y@", "y")],
        );
        assert_eq!(filled, "a @Y@ b @Y@\ncy d@ e@Z@ me@example");
    }

    #[test]
    fn indent_pads_every_line_but_leaves_blank_ones_empty() {
        assert_eq!(indent("a\n\n  b\n", 2), "  a\n\n    b\n");
        assert_eq!(indent("", 2), "");
    }

    #[test]
    fn project_dirs_are_relative_and_inside_the_repository() {
        for (given, kept) in [
            ("vaelii", "vaelii"),
            ("upstream/app", "upstream/app"),
            ("./vaelii/", "vaelii"),
            ("a//b/./c", "a/b/c"),
            (".hidden/x-1_2", ".hidden/x-1_2"),
            (".", ""),
            ("./", ""),
        ] {
            let dir: ProjectDir = given.parse().unwrap();
            assert_eq!(dir.as_str(), kept, "{given:?}");
            assert_eq!(dir.is_root(), kept.is_empty(), "{given:?}");
        }
        assert_eq!(
            "vaelii".parse::<ProjectDir>().unwrap().join("project.clj"),
            "vaelii/project.clj"
        );
        assert_eq!(ProjectDir::default().join("project.clj"), "project.clj");
        for (bad, why) in [
            ("", ProjectDirError::Empty),
            ("/vaelii", ProjectDirError::Absolute),
            ("/", ProjectDirError::Absolute),
            ("..", ProjectDirError::Parent),
            ("../vaelii", ProjectDirError::Parent),
            ("a/../b", ProjectDirError::Parent),
            ("a/..", ProjectDirError::Parent),
            ("a b", ProjectDirError::Chars),
            ("a\\b", ProjectDirError::Chars),
            ("'a'", ProjectDirError::Chars),
            ("a*", ProjectDirError::Chars),
            ("a\nb", ProjectDirError::Chars),
            ("é", ProjectDirError::Chars),
        ] {
            assert_eq!(bad.parse::<ProjectDir>(), Err(why), "{bad:?}");
        }
        assert!("a".repeat(1024).parse::<ProjectDir>().is_ok());
        assert_eq!(
            "a".repeat(1025).parse::<ProjectDir>(),
            Err(ProjectDirError::Chars)
        );
    }

    #[test]
    fn test_args_files_are_relative_files_inside_the_project() {
        for (given, kept) in [
            ("args", "args"),
            ("./ci//test-selection", "ci/test-selection"),
            (".test-args", ".test-args"),
        ] {
            assert_eq!(given.parse::<TestArgsFile>().unwrap().as_str(), kept);
        }
        for (bad, why) in [
            ("", TestArgsFileError::Empty),
            ("/args", TestArgsFileError::Absolute),
            ("../args", TestArgsFileError::Parent),
            ("ci/../args", TestArgsFileError::Parent),
            ("my args", TestArgsFileError::Chars),
            ("a'b", TestArgsFileError::Chars),
            ("a$b", TestArgsFileError::Chars),
            ("a\nb", TestArgsFileError::Chars),
            (".", TestArgsFileError::Directory),
            ("./", TestArgsFileError::Directory),
            ("ci/", TestArgsFileError::Directory),
            ("ci/.", TestArgsFileError::Directory),
        ] {
            assert_eq!(bad.parse::<TestArgsFile>(), Err(why), "{bad:?}");
        }
    }

    #[test]
    fn comments_wrap_at_79_columns() {
        assert_eq!(comment("a b"), "# a b\n");
        let long = "x".repeat(100);
        assert_eq!(
            comment(&format!("a {long} b")),
            format!("# a\n# {long}\n# b\n")
        );
        // 39 five-letter words: 13 to a line of exactly 79 columns.
        let words = "words ".repeat(39);
        let wrapped = comment(&words);
        assert_eq!(wrapped.lines().count(), 3, "{wrapped}");
        assert!(wrapped.lines().all(|line| line.len() == 79));
    }

    #[test]
    fn setup_commands_are_kept_as_given_but_for_outer_whitespace() {
        for (given, kept) in [
            ("./overlay.sh", "./overlay.sh"),
            ("  make\n\n", "make"),
            (
                "a &&\n\tb # c: 'd' \"e\" ${{ f }}",
                "a &&\n\tb # c: 'd' \"e\" ${{ f }}",
            ),
        ] {
            assert_eq!(given.parse::<SetupCommand>().unwrap().as_str(), kept);
        }
        for bad in ["", " ", "\n\t "] {
            assert_eq!(
                bad.parse::<SetupCommand>(),
                Err(SetupCommandError::Empty),
                "{bad:?}"
            );
        }
        for bad in [
            "a\r\nb",
            "a\u{0}b",
            "a\u{1b}b",
            "a\u{85}b",
            "a\u{2028}b",
            "\u{feff}a",
            "a\u{fffe}b",
            "a\u{ffff}b",
        ] {
            assert_eq!(
                bad.parse::<SetupCommand>(),
                Err(SetupCommandError::Control),
                "{bad:?}"
            );
        }
    }
}
