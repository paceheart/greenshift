//! Command-line interface.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context;
use clap::builder::{NonEmptyStringValueParser, StyledStr};
use clap::error::{ContextKind, ContextValue};
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::report_key::{ReportKey, ReportKeySet};
use crate::select::{self, Class, Empirical, Estimator, Line, Smoothed, Thresholds, Wilson};
use crate::store::{self, CommitId, ImportAcknowledgement, NewRun, ReplayGrouping, Store};
use crate::tainted::Tainted;
use crate::{junit, nextest, plan, run};

/// Per-invocation transport cancellation. The binary owns signal policy; library
/// callers can cancel operations without changing process-wide signal handlers.
#[derive(Clone, Default)]
pub struct TransportControl {
    cancelled: Arc<AtomicBool>,
    // Serializes interrupt publication with the phase-to-caller transition.
    active: Arc<Mutex<bool>>,
}

impl TransportControl {
    /// Interrupt an active transport. False leaves non-transport signal handling
    /// to the binary, so a backend child cannot make Ctrl-C disappear.
    pub fn interrupt(&self) -> bool {
        let active = self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if *active {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        *active
    }

    pub(crate) fn token(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancelled)
    }

    pub(crate) fn phase(&self) -> TransportPhase<'_> {
        *self
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        TransportPhase {
            control: self,
            finished: false,
        }
    }
}

pub(crate) struct TransportPhase<'a> {
    control: &'a TransportControl,
    finished: bool,
}

impl TransportPhase<'_> {
    /// Stop accepting transport interrupts and observe all interrupts accepted
    /// before this transition under the same lock. A later signal is handled
    /// by the binary's non-transport policy, never lost between two atomics.
    pub(crate) fn finish(mut self) -> bool {
        let mut active = self
            .control
            .active
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        *active = false;
        self.finished = true;
        self.control.cancelled.load(Ordering::SeqCst)
    }
}

impl Drop for TransportPhase<'_> {
    fn drop(&mut self) {
        if !self.finished {
            *self
                .control
                .active
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = false;
        }
    }
}

/// Pick which tests to run from what your tests have done before.
#[derive(Debug, Parser)]
#[command(name = "greenshift", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Import all-new JUnit reports as one aggregate run; all-seen replays
    /// no-op, and mixing seen/unseen reports fails without recording.
    Ingest(IngestArgs),
    /// Import test results recorded elsewhere as runs, one per CI job; a
    /// job already imported with the same commit and rows is skipped, and
    /// one whose commit changed is recorded again.
    Import(ImportArgs),
    /// Print which tests to run first (rich) and after (poor), from history.
    Select(SelectArgs),
    /// Print select's choice as a cargo-nextest filterset (`-E`).
    NextestFilter(NextestFilterArgs),
    /// Print select's choice for the current tests as JSON rich and poor
    /// groups, for any test runner.
    Plan(PlanArgs),
    /// List the tests, run the rich and then the poor ones with a test
    /// runner, and record the results as one run.
    Run(RunArgs),
    /// Restore or publish durable history, or print its immutable cache key.
    History(HistoryArgs),
    /// Record the test results past GitHub or Forgejo Actions runs left
    /// behind (JUnit artifacts, else test logs in artifacts, else job
    /// logs), as far back as the forge keeps them, as history runs with
    /// source `backfill`. Backfilling again adds only runs not yet recorded.
    Backfill(BackfillArgs),
    /// Set the repository up to run its tests with greenshift in CI: write
    /// the CI workflow, pinned to a greenshift release, and add
    /// .greenshift/ to .gitignore. Changes nothing that exists unless
    /// --force is given, but for adding that line.
    Init(InitArgs),
}

#[derive(Debug, Args)]
pub struct ImportArgs {
    #[command(subcommand)]
    pub dataset: ImportDataset,
}

/// The datasets `import` reads.
#[derive(Debug, Subcommand)]
pub enum ImportDataset {
    /// Import one project of the RTPTorrent dataset (MSR 2020): one run
    /// per Travis CI job, one result per test class.
    Rtptorrent(RtptorrentArgs),
}

#[derive(Debug, Args)]
pub struct RtptorrentArgs {
    /// The project's directory, `<user>@<project>`, holding the job
    /// table `<user>@<project>.csv`. The project is named after the
    /// path's last name as written (a trailing `/` or `/.` is ignored);
    /// a path with no name at the end, such as `.`, `<dir>/..` or `/`,
    /// is refused.
    #[arg(value_name = "PROJECT_DIR")]
    pub project_dir: PathBuf,

    /// History store to write to (created if missing).
    #[arg(long, visible_alias = "history", value_name = "PATH",
          default_value = store::DEFAULT_PATH)]
    pub db: PathBuf,

    /// The dataset's commits table. Default: tr_all_built_commits.csv in
    /// the directory above PROJECT_DIR as written (`.` for a bare name),
    /// even when PROJECT_DIR is a symlink.
    #[arg(long, value_name = "FILE")]
    pub commits: Option<PathBuf>,

    /// The source to record the runs as from.
    #[arg(long, value_name = "NAME", default_value = "rtptorrent",
          value_parser = NonEmptyStringValueParser::new())]
    pub source: String,
}

#[derive(Debug, Args)]
pub struct BackfillArgs {
    /// The repository whose Actions runs to read, as OWNER/REPO. A token
    /// that can read its Actions goes in GITHUB_TOKEN on GitHub, or
    /// FORGEJO_TOKEN on Forgejo.
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: crate::backfill::github::Repo,

    /// The forge whose Actions to read: github, or forgejo (which needs
    /// --api-url).
    // The values' own help is the one init gives them: not shown here.
    #[arg(
        long,
        value_enum,
        value_name = "FORGE",
        default_value = "github",
        hide_possible_values = true
    )]
    pub ci: crate::init::Forge,

    /// History store to record the runs in (created if missing).
    #[arg(long, value_name = "PATH", default_value = store::DEFAULT_PATH)]
    pub db: PathBuf,

    /// Read everything but write nothing: say how many runs there are, how
    /// many could be read, and why the rest would be skipped.
    #[arg(long)]
    pub dry_run: bool,

    /// The API to ask. GitHub's by default; for GitHub Enterprise,
    /// https://HOST/api/v3; for Forgejo, required: https://HOST/api/v1.
    #[arg(long, value_name = "URL")]
    pub api_url: Option<String>,

    /// Answer from a recording of the API saved under DIR, laid out as
    /// its paths, instead of asking it. For tests.
    #[arg(long, value_name = "DIR", hide = true)]
    pub recorded: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    #[command(subcommand)]
    pub backend: InitBackend,
}

/// The test runners `init` sets a repository up for.
#[derive(Debug, Subcommand)]
pub enum InitBackend {
    /// Set up `greenshift run nextest`, with cargo-nextest.
    Nextest(InitNextestArgs),
    /// Set up `greenshift run lein`, with Leiningen: add the :greenshift
    /// test selector to project.clj and .greenshift/ to .gitignore, and
    /// with --ci, write a workflow.
    Lein(InitLeinArgs),
}

/// What `--setup` and `--test-args-file` say for `init lein`, where they
/// also need `--ci`, as the workflow options all do.
#[derive(Debug, Args)]
#[command(
    mut_arg("setup", |arg| arg.requires("ci").help(
        "A shell command the workflow runs in bash, in the repository root, as a step of \
         its own after setting up the JDK and Leiningen and before the tests: to assemble \
         the project, say. With --project-dir, DIR/project.clj may then be missing when \
         init runs: the selector is left for the command to add"
    )),
    mut_arg("test_args_file", |arg| arg.requires("ci").help(
        "A file of `lein test` arguments, relative to the project directory (--project-dir, \
         or the root), one per line, blank lines skipped: the workflow's test step reads \
         it, after --setup, and runs `greenshift run lein -- ARGS` rather than `lein \
         test`'s default selection. It need not be there when init runs, but a missing or \
         empty one fails the step"
    )),
    mut_arg("timeout_minutes", |arg| arg.requires("ci")),
    mut_arg("single_job", |arg| arg.requires("ci")),
    mut_arg("default_branch", |arg| arg.requires("ci")),
    mut_arg("branches", |arg| arg.requires("ci")),
)]
pub struct InitLeinArgs {
    /// Also write a workflow that runs `greenshift run lein` with durable
    /// history: .github/workflows/greenshift.yml for github (the default
    /// when --ci is given alone), or .forgejo/workflows/greenshift.yml
    /// for forgejo.
    #[arg(long, value_enum, value_name = "FORGE", num_args = 0..=1,
          default_missing_value = "github")]
    pub ci: Option<crate::init::Forge>,

    /// The greenshift release the workflow installs, such as v1.2.3; with
    /// --ci, required. It needs `run lein`, and without --single-job, to be
    /// newer than v0.14.0.
    #[arg(long, value_name = "TAG", requires = "ci")]
    pub release: Option<crate::init::Release>,

    /// The release binary's SHA-256, from the release's .sha256 file,
    /// checked independently; with --ci, required.
    #[arg(long, value_name = "HEX", requires = "ci")]
    pub sha256: Option<crate::init::Sha256>,

    /// The runner label the jobs run on, an x86_64 Linux runner.
    /// Default: ubuntu-latest on GitHub, docker on Forgejo.
    #[arg(long, value_name = "LABEL", requires = "ci")]
    pub runs_on: Option<crate::init::RunnerLabel>,

    /// The JDK the workflow sets up (Temurin). Default: 25.
    #[arg(long, value_name = "VERSION", requires = "ci")]
    pub java_version: Option<crate::init::lein::JavaVersion>,

    /// The Leiningen project's directory, relative to the repository
    /// root, where init is run: its project.clj gets the selector, and
    /// the workflow runs `greenshift run lein` there and keys the Maven
    /// cache on its project.clj. Default: the root.
    #[arg(long, value_name = "DIR")]
    pub project_dir: Option<crate::init::lein::ProjectDir>,

    #[command(flatten)]
    pub workflow: InitWorkflowArgs,

    /// Replace a :greenshift selector or a workflow that exists and differs.
    #[arg(long)]
    pub force: bool,
}

/// The workflow options `init nextest` and `init lein` share, with the
/// same meaning for both, as `init nextest` describes them: `init lein`
/// says what is its own ([`InitLeinArgs`]).
#[derive(Debug, Args)]
pub struct InitWorkflowArgs {
    /// A shell command the workflow runs in bash, in the repository root,
    /// as a step of its own after setting up the toolchain and before the
    /// tests: to assemble the project, say, or to give the tests job
    /// environment, as NAME=VALUE lines appended to "$GITHUB_ENV".
    #[arg(long, value_name = "CMD")]
    pub setup: Option<crate::init::workflow::SetupCommand>,

    /// A file of arguments for `cargo nextest run`, relative to the
    /// repository root, one per line, blank lines skipped: the workflow's
    /// test step reads it, after --setup, and runs `greenshift run nextest
    /// -- --no-fail-fast ARGS`. It need not be there when init runs, but a
    /// missing or empty one fails the step.
    #[arg(long, value_name = "FILE")]
    pub test_args_file: Option<crate::init::workflow::TestArgsFile>,

    /// How long each of the workflow's test jobs may run before the forge
    /// stops it, in minutes. Default: 120.
    #[arg(long, value_name = "MINUTES",
          value_parser = clap::value_parser!(u32).range(1..))]
    pub timeout_minutes: Option<u32>,

    /// Write one job that runs every test, rather than a `rich` job, whose
    /// check can block a merge, and a `poor` job after it, whose check need
    /// not.
    #[arg(long)]
    pub single_job: bool,

    /// The branch the workflow takes for the default branch, the one
    /// whose pushes publish the history. Default: the one a remote's HEAD
    /// names, else the one of its main and master there is, trying the
    /// remote on the --ci forge, then the branch's push remote, then
    /// origin; else main.
    #[arg(long, value_name = "NAME")]
    pub default_branch: Option<crate::init::push::BranchName>,

    /// A branch the workflow runs on for pushes, given once for each:
    /// these, with the default branch added when they lack it, rather
    /// than the push branch filter of the repository's test workflows.
    #[arg(long = "branches", value_name = "NAME")]
    pub branches: Vec<crate::init::push::BranchName>,
}

/// `init nextest` has no `--project-dir`: its `--test-args-file` is
/// relative to the repository root, and its refusals say so.
#[derive(Debug, Args)]
#[command(mut_arg("test_args_file", |arg| arg.value_parser(nextest_test_args_file)))]
pub struct InitNextestArgs {
    /// The forge to write the CI workflow for. Default: the one whose
    /// directory (.github or .forgejo) the repository has.
    #[arg(long, value_enum, value_name = "FORGE")]
    pub ci: Option<crate::init::Forge>,

    /// The greenshift release the workflow installs, such as v1.2.3. It
    /// needs `run --rich-to`, so it is newer than v0.14.0, or with
    /// --single-job, `run nextest` and durable history: newer than v0.1.0.
    /// All writers and trusted publishers sharing history must support its
    /// schema. Tag validation alone does not establish schema compatibility.
    #[arg(long, value_name = "TAG", required = true)]
    pub release: crate::init::Release,

    /// The release binary's SHA-256, from the release's .sha256 file,
    /// checked independently. The workflow refuses a binary that does not
    /// match it. Required; without it, init prints the command that
    /// fetches it.
    #[arg(long, value_name = "HEX")]
    pub sha256: Option<crate::init::Sha256>,

    /// The runner label the jobs run on, an x86_64 Linux runner: releases
    /// ship only for x86_64-unknown-linux-musl. Default: ubuntu-latest on
    /// GitHub, docker on Forgejo.
    #[arg(long, value_name = "LABEL")]
    pub runs_on: Option<crate::init::RunnerLabel>,

    /// The cargo-nextest version the workflow installs, with `cargo
    /// install --locked`.
    #[arg(long, value_name = "VERSION",
          default_value_t = crate::init::nextest::NextestVersion::default())]
    pub nextest_version: crate::init::nextest::NextestVersion,

    #[command(flatten)]
    pub workflow: InitWorkflowArgs,

    /// Replace generated files that exist and differ.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct HistoryArgs {
    #[command(subcommand)]
    pub operation: HistoryCommand,
}

#[derive(Debug, Subcommand)]
pub enum HistoryCommand {
    /// Restore canonical history (a cache miss is harmless).
    Restore(HistoryDataOptions),
    /// Validate and publish a snapshot; run only in a fresh trusted job.
    Publish(HistoryPublishOptions),
    /// Print the canonical ref identity for stock actions/cache.
    CacheKey(HistoryRemoteOptions),
}

#[derive(Debug, Args)]
pub struct HistoryRemoteOptions {
    /// Canonical repository URL. Credentials belong in GREENSHIFT_HISTORY_TOKEN.
    #[arg(long)]
    pub remote: String,
}

#[derive(Debug, Args)]
pub struct HistoryDataOptions {
    #[command(flatten)]
    pub location: HistoryRemoteOptions,
    #[arg(long, default_value = store::DEFAULT_PATH)]
    pub db: PathBuf,
    /// Optional stock-action cache directory (not a cache service endpoint).
    #[arg(long)]
    pub cache_dir: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct HistoryPublishOptions {
    #[command(flatten)]
    pub data: HistoryDataOptions,
    /// Required for CI publishing: the forge's configured default branch.
    /// Also folds pending runs into canonical history, deleting their refs.
    /// Ignored, with a warning, by --pending.
    #[arg(long)]
    pub default_branch: Option<String>,
    /// How many days a pending ref that cannot fold in is kept, counted
    /// from its commit, before a default-branch publish deletes it, with a
    /// warning [default: 14]. Ignored, with a warning, by --pending.
    #[arg(long, value_name = "DAYS")]
    pub pending_ttl_days: Option<u32>,
    /// Save a delta artifact (`run --history-artifact-mode delta`), which
    /// must hold exactly one run, as pending history at
    /// refs/greenshift/pending/<run history id>, without touching canonical
    /// history. Create-only: the same run saved again before it folds in
    /// changes nothing, and
    /// a ref holding anything else is an error. In CI, allowed for pushes
    /// to any branch; pull requests are refused. Everyone who can read the
    /// history remote can read what every branch push saves. In a
    /// `workflow_run` job (see --test-workflow), saves a pull request's run
    /// at refs/greenshift/pending-pr/<run id>-<attempt> instead.
    #[arg(long)]
    pub pending: bool,
    /// With --pending in a GitHub `workflow_run` job: the test workflow's
    /// file, as the event's `workflow_run.path` names it (for example
    /// .github/workflows/test.yml). Only a run of it triggered by
    /// `pull_request` for a head in the repository itself (or in the
    /// --vouched-fork) is saved, from the event payload at
    /// GITHUB_EVENT_PATH; runs of other forks or of any other workflow are
    /// refused. Ignored, with a warning, elsewhere.
    #[arg(long, value_name = "PATH", value_parser = NonEmptyStringValueParser::new())]
    pub test_workflow: Option<String>,
    /// With --test-workflow: also save a run whose head is in this one fork,
    /// matched case-insensitively against the event's
    /// `workflow_run.head_repository.full_name`. greenshift checks nothing
    /// about the fork's trust; pass it only after the caller's own trust
    /// checks, run from base-branch code, passed for this run. No effect on
    /// a run from the repository itself. Ignored, with a warning, elsewhere,
    /// as --test-workflow is.
    #[arg(long, value_name = "OWNER/REPO")]
    pub vouched_fork: Option<crate::history::workflow_run::VouchedFork>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    #[command(subcommand)]
    pub backend: Backend,
}

/// The test runners `run` drives.
#[derive(Debug, Subcommand)]
pub enum Backend {
    /// Run the tests with cargo-nextest.
    Nextest(NextestRunArgs),
    /// Run the tests with Leiningen (`lein test`).
    Lein(LeinRunArgs),
}

/// What `run` takes whatever the test runner.
#[derive(Debug, Args)]
#[command(mut_arg("db", |db| {
    db.help("History store to read and record the run in (created if missing)")
}))]
#[command(mut_arg("blindfold", |blindfold| {
    blindfold.hide(true).value_parser(refuse_blindfold)
}))]
pub struct RunOptions {
    #[command(flatten)]
    pub select: SelectArgs,

    /// Commit the tests run against, as for `ingest --commit`.
    #[arg(long, value_name = "SHA")]
    pub commit: Option<CommitId>,

    /// Branch the tests run on, as for `ingest --branch`.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub branch: Option<String>,

    /// Tag the tests run on, instead of a branch, as for `ingest --tag`.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new(),
          conflicts_with = "branch")]
    pub tag: Option<String>,

    /// Restore durable history before listing tests (opt-in).
    #[arg(long)]
    pub history_remote: Option<String>,

    /// Write a validated SQLite data artifact after recording, for a fresh publisher.
    #[arg(long)]
    pub history_artifact: Option<PathBuf>,

    /// What the history artifact holds: `full`, the whole history store,
    /// or `delta`, only the run this invocation recorded. Delta mode refuses
    /// an occupied artifact path: remove it or choose another path.
    #[arg(long, value_enum, value_name = "MODE", default_value_t = HistoryArtifactMode::Full,
          requires = "history_artifact")]
    pub history_artifact_mode: HistoryArtifactMode,

    /// Optional directory restored by stock actions/cache.
    #[arg(long)]
    pub history_cache_dir: Option<PathBuf>,

    /// Keep a copy of each JUnit file the run writes in DIR (created if
    /// missing), named as the run names it: rich-1.xml, poor-1.xml and so
    /// on. A file there of the same name is replaced; others are left.
    #[arg(long, value_name = "DIR")]
    pub junit_dir: Option<PathBuf>,

    /// Run only the rich tests, record them as a partial run, and write the
    /// plan and their results to DIR (created if missing, else empty) for a
    /// later --poor-from. The exit status is the rich group's.
    #[arg(
        long,
        value_name = "DIR",
        requires = "commit",
        conflicts_with = "poor_from"
    )]
    pub rich_to: Option<PathBuf>,

    /// Run only the poor tests of the plan --rich-to wrote to DIR, and record
    /// both groups as one run. Nothing is planned, so the options that choose
    /// or restore the history to plan from are refused. The plan must be of
    /// this commit, source and runner, and name exactly the tests listed now.
    /// The exit status is the poor group's.
    #[arg(long, value_name = "DIR", requires = "commit",
          conflicts_with_all = ["min_runs", "coverage", "confidence", "estimator",
                                "history_remote", "history_cache_dir"])]
    pub poor_from: Option<PathBuf>,
}

#[derive(Debug, Args)]
#[command(mut_arg("source", |source| {
    source
        .action(clap::ArgAction::Set)
        .default_value("nextest")
        .help("Read only runs from this source, and record the run as from it")
}))]
pub struct NextestRunArgs {
    #[command(flatten)]
    pub options: RunOptions,

    /// The longest filterset to give one `cargo nextest run`, in bytes;
    /// a longer one is split over several runs.
    #[arg(long, value_name = "BYTES", default_value_t = run::nextest::MAX_FILTERSET_BYTES,
          value_parser = clap::value_parser!(usize))]
    pub max_filterset_bytes: usize,

    /// Arguments for `cargo nextest run` and, where it takes them,
    /// `cargo nextest list`.
    #[arg(last = true, value_name = "NEXTEST_ARGS")]
    pub args: Vec<std::ffi::OsString>,
}

#[derive(Debug, Args)]
#[command(mut_arg("source", |source| {
    source
        .action(clap::ArgAction::Set)
        .default_value("lein")
        .help("Read only runs from this source, and record the run as from it")
}))]
pub struct LeinRunArgs {
    #[command(flatten)]
    pub options: RunOptions,

    /// The most bytes of test names to give one `lein test :only`, when
    /// project.clj has no :greenshift selector; more are split over
    /// several runs.
    #[arg(long, value_name = "BYTES", default_value_t = run::lein::MAX_ONLY_BYTES,
          value_parser = clap::value_parser!(usize))]
    pub max_only_bytes: usize,

    /// Arguments for the listing's `lein test`: selectors and namespaces,
    /// as `lein test` takes them. The runs get only greenshift's own.
    #[arg(last = true, value_name = "LEIN_TEST_ARGS")]
    pub args: Vec<std::ffi::OsString>,
}

#[derive(Debug, Args)]
pub struct IngestArgs {
    /// JUnit XML files to import as one run. Exact report bytes at the same
    /// commit are recorded once, regardless of path/order. Replays retain the
    /// first grouping and metadata; partial overlap with unseen reports fails.
    /// Without --commit, imports share one unknown-commit namespace. Use
    /// `run nextest` to record distinct executions, including identical reports.
    #[arg(required = true, value_name = "JUNIT_XML")]
    pub files: Vec<PathBuf>,

    /// History store to write to (created if missing).
    #[arg(long, value_name = "PATH", default_value = store::DEFAULT_PATH)]
    pub db: PathBuf,

    /// Commit the tests ran against: 7 to 64 hex digits, as
    /// `git rev-parse HEAD` prints it. Stored in lower case.
    #[arg(long, value_name = "SHA")]
    pub commit: Option<CommitId>,

    /// Where the results came from, e.g. the test runner or CI job.
    #[arg(
        long,
        value_name = "NAME",
        default_value = "junit",
        value_parser = NonEmptyStringValueParser::new()
    )]
    pub source: String,

    /// The files hold only part of the suite (one pass of several, say,
    /// when another wrote no JUnit). Such a run never counts as full.
    /// `select` counts its passes and failures as it counts a full run's,
    /// and neither for a test it does not hold.
    #[arg(long)]
    pub partial: bool,

    /// Branch the tests ran on. Default: from the CI environment,
    /// GITHUB_HEAD_REF if nonempty (a pull request), else GITHUB_REF_NAME,
    /// unless GITHUB_REF_TYPE is tag; an empty variable counts as unset,
    /// and with neither, none.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub branch: Option<String>,

    /// Tag the tests ran on, instead of a branch. Default: from the CI
    /// environment, GITHUB_REF_NAME when GITHUB_REF_TYPE is tag.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new(),
          conflicts_with = "branch")]
    pub tag: Option<String>,
}

#[derive(Debug, Args)]
pub struct SelectArgs {
    /// History store to read (never written).
    #[arg(long, value_name = "PATH", default_value = store::DEFAULT_PATH)]
    pub db: PathBuf,

    /// Use only runs from this source; repeat for several. Default: all.
    #[arg(long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub source: Vec<String>,

    /// Results a test needs to be listed as poor; with fewer it is new and
    /// not listed.
    #[arg(long, value_name = "N", default_value_t = 120)]
    pub min_runs: u64,

    /// End rich at the first test whose coverage reaches this percentage
    /// (0 to 100). Default: 100, the whole cover, unless --confidence is
    /// given.
    #[arg(long, value_name = "N", value_parser = percentage)]
    pub coverage: Option<f64>,

    /// End rich at the first test whose confidence reaches this percentage
    /// (0 to 100). With --coverage too, rich ends where both are reached.
    #[arg(long, value_name = "N", value_parser = percentage)]
    pub confidence: Option<f64>,

    /// How confidence is estimated.
    #[arg(long, value_enum, default_value_t = EstimatorKind::Wilson)]
    pub estimator: EstimatorKind,

    /// Read the history as if this run, by its id in the store, and every
    /// run after it had never been recorded. Runs are in order of when they
    /// started, then of id, whatever their source. The store must hold the
    /// run.
    #[arg(long, value_name = "RUN")]
    pub blindfold: Option<i64>,
}

#[derive(Debug, Args)]
pub struct NextestFilterArgs {
    #[command(flatten)]
    pub select: SelectArgs,

    /// The current tests: `cargo nextest list --message-format json`
    /// output (full or `--list-type binaries-only`), or `-` for stdin.
    /// Tests of binaries not in it are left out of the filterset.
    #[arg(long, value_name = "FILE", required = true)]
    pub inventory: PathBuf,

    /// Match the rich tests: every test but the poor ones, so tests new to
    /// the store run too. The default.
    #[arg(long, conflicts_with = "poor")]
    pub rich: bool,

    /// Match the poor tests.
    #[arg(long)]
    pub poor: bool,
}

#[derive(Debug, Args)]
#[command(mut_arg("db", |db| {
    db.help("History store to read (created empty if missing, else never written)")
}))]
pub struct PlanArgs {
    #[command(flatten)]
    pub select: SelectArgs,

    /// The current tests, one `{"suite": ..., "name": ...}` JSON object
    /// per line, or `-` for stdin. Each lands in exactly one group.
    #[arg(long, value_name = "FILE", required = true)]
    pub inventory: PathBuf,
}

impl NextestFilterArgs {
    /// Which tests the filterset is to match.
    pub fn class(&self) -> Class {
        if self.poor {
            Class::Poor
        } else {
            Class::Rich
        }
    }
}

/// What `run --history-artifact` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum HistoryArtifactMode {
    /// The whole history store: the restored history plus the run recorded.
    Full,
    /// Only the run this invocation recorded, with its results, tests,
    /// report memberships and branch or tag. Refuses an occupied artifact
    /// path rather than replace what is there.
    Delta,
}

/// The confidence estimators `select` offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EstimatorKind {
    /// The lower bound of the Wilson score interval (z = 1.96) for the
    /// share of green runs.
    Wilson,
    /// green / (green + rows left).
    Empirical,
    /// (green + 1) / (green + rows left + 2).
    Smoothed,
}

impl EstimatorKind {
    fn estimator(self) -> &'static dyn Estimator {
        match self {
            EstimatorKind::Wilson => &Wilson,
            EstimatorKind::Empirical => &Empirical,
            EstimatorKind::Smoothed => &Smoothed,
        }
    }
}

/// The value parser of `run`'s `--blindfold`, which takes no value.
fn refuse_blindfold(_: &str) -> Result<i64, String> {
    Err(
        "`run` records the run it plans, so it cannot plan from a blindfolded history; \
         use `select`, `plan` or `nextest-filter`"
            .into(),
    )
}

fn percentage(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(n) if (0.0..=100.0).contains(&n) => Ok(n),
        _ => Err("expected a percentage from 0 to 100".into()),
    }
}

/// `select`'s exit status when there is no full run to select from.
pub const NO_HISTORY: u8 = 2;

/// Parse a command line, `args[0]` being the program name.
///
/// clap's usage errors quote what was given on the command line as it was
/// given: a rejected value, an unknown argument or subcommand. Those
/// quotes are escaped here, as [`Tainted`] shows text, so a terminal
/// escape sequence or newline in argv prints harmlessly. The rest of the
/// error, styling included, is clap's.
pub fn parse<I, T>(args: I) -> Result<Cli, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString> + Clone,
{
    Cli::try_parse_from(args).map_err(escape_argv)
}

/// The clap error, with the parts it quotes from argv escaped.
fn escape_argv(mut err: clap::Error) -> clap::Error {
    let mut quoted = Vec::new();
    for kind in [
        ContextKind::InvalidArg,
        ContextKind::InvalidValue,
        ContextKind::InvalidSubcommand,
    ] {
        if let Some(ContextValue::String(raw)) = err.get(kind) {
            let shown = Tainted::raw(raw.as_str()).to_string();
            if shown != *raw {
                quoted.push((raw.clone(), shown.clone()));
                err.insert(kind, ContextValue::String(shown));
            }
        }
    }
    if quoted.is_empty() {
        return err;
    }
    // clap's tips ("to pass '--x' as a value, use '-- --x'") quote argv
    // too, inside styled text.
    if let Some(ContextValue::StyledStrs(tips)) = err.get(ContextKind::Suggested) {
        let tips: Option<Vec<StyledStr>> =
            tips.iter().map(|tip| escape_tip(tip, &quoted)).collect();
        match tips {
            Some(tips) => err.insert(ContextKind::Suggested, ContextValue::StyledStrs(tips)),
            None => err.remove(ContextKind::Suggested),
        };
    }
    err
}

/// The tip with each quote from argv replaced by its escaped form,
/// keeping clap's styling, or `None` if a quote's occurrences in the
/// styled text overlap, so that which are argv cannot be told.
fn escape_tip(tip: &StyledStr, quoted: &[(String, String)]) -> Option<StyledStr> {
    let mut text = tip.ansi().to_string();
    for (raw, shown) in quoted {
        let starts: Vec<usize> = text
            .char_indices()
            .map(|(at, _)| at)
            .filter(|&at| text[at..].starts_with(raw.as_str()))
            .collect();
        if starts.windows(2).any(|pair| pair[1] - pair[0] < raw.len()) {
            return None;
        }
        text = text.replace(raw.as_str(), shown);
    }
    Some(StyledStr::from(text))
}

/// Parse `std::env::args_os` and run the requested command.
pub fn run() -> anyhow::Result<ExitCode> {
    run_with_control(&TransportControl::default())
}

/// CLI entry for a binary that supplies its own transport cancellation policy.
pub fn run_with_control(control: &TransportControl) -> anyhow::Result<ExitCode> {
    let cli = parse(std::env::args_os()).unwrap_or_else(|err| err.exit());
    match cli.command {
        Command::Ingest(args) => ingest(&args).map(|()| ExitCode::SUCCESS),
        Command::Import(args) => match args.dataset {
            ImportDataset::Rtptorrent(args) => import_rtptorrent(&args).map(|()| ExitCode::SUCCESS),
        },
        Command::Select(args) => select(&args),
        Command::NextestFilter(args) => nextest_filter(&args),
        Command::Plan(args) => plan(&args),
        Command::Run(args) => match args.backend {
            Backend::Nextest(args) => run_nextest_with_control(&args, control),
            Backend::Lein(args) => run_lein_with_control(&args, control),
        },
        Command::History(args) => history(&args, control),
        Command::Backfill(args) => backfill(&args),
        Command::Init(args) => match args.backend {
            InitBackend::Nextest(args) => init_nextest(&args, std::path::Path::new(".")),
            InitBackend::Lein(args) => init_lein(&args, std::path::Path::new(".")),
        },
    }
}

/// Write what `greenshift run nextest` needs in CI into the repository at
/// `root`; see [`crate::init`].
pub fn init_nextest(args: &InitNextestArgs, root: &std::path::Path) -> anyhow::Result<ExitCode> {
    use crate::init::{self, Forge};
    let Some(sha256) = &args.sha256 else {
        eprintln!(
            "greenshift: usage error: init nextest needs --sha256\n{}",
            init::sha256_help(Some(&args.release))
        );
        return Ok(ExitCode::from(2));
    };
    if let Some(refused) = args.workflow.refuse_release(&args.release) {
        return Ok(refused);
    }
    let forge = match args.ci {
        Some(forge) => forge,
        None => match init::detect_forge(root) {
            Ok(forge) => {
                println!("greenshift: found {}, so writing for {forge}", forge.dir());
                forge
            }
            Err(why) => {
                eprintln!("greenshift: usage error: {why}");
                return Ok(ExitCode::from(2));
            }
        },
    };
    if forge == Forge::Forgejo {
        forgejo_notes(root);
    }
    let runs_on = args
        .runs_on
        .clone()
        .unwrap_or_else(|| forge.default_runner());
    let push = init_push(root, forge, &args.workflow);
    let settings = init::nextest::Settings {
        common: args
            .workflow
            .common(forge, &args.release, sha256, &runs_on, &push),
        nextest: &args.nextest_version,
    };
    let wants = init::nextest::wants(&settings);
    let mut actions = init::decide(root, wants, args.force)?;
    actions.push(init::gitignore_action(root)?);
    let status = init::apply(root, &actions)?;
    if status == ExitCode::SUCCESS {
        args.workflow.say_what_to_require(forge, &push);
    }
    Ok(status)
}

/// Say, on stdout, what writing a Forgejo workflow into the repository at
/// `root` means: that it is not isolated, and which workflows Forgejo
/// would stop running, if any.
fn forgejo_notes(root: &std::path::Path) {
    println!(
        "greenshift: note: the Forgejo workflow is not isolated: every step, the tests \
         included, gets a token that can write the repository (see the top of the file)"
    );
    if let Some(hidden) = crate::init::forgejo_would_hide(root) {
        println!(
            "greenshift: note: Forgejo runs the workflows of only the first of \
             .forgejo/workflows, .gitea/workflows and .github/workflows there is, so \
             committing .forgejo/workflows stops running the workflows in {hidden}; \
             move them into .forgejo/workflows to keep them"
        );
    }
}

/// `text` as `init nextest`'s `--test-args-file`, a file relative to the
/// repository root, with refusals that name the root rather than a
/// project directory, which only `init lein` has.
fn nextest_test_args_file(text: &str) -> Result<crate::init::workflow::TestArgsFile, String> {
    use crate::init::workflow::TestArgsFileError;
    text.parse().map_err(|error| match error {
        TestArgsFileError::Empty => {
            "expected a file relative to the repository root, such as test-args".to_owned()
        }
        TestArgsFileError::Absolute => {
            "expected a file relative to the repository root, not an absolute path".to_owned()
        }
        TestArgsFileError::Parent => {
            "expected a file inside the repository: no `..` parts".to_owned()
        }
        other => other.to_string(),
    })
}

/// The branches the workflow `init` writes for `forge` into the
/// repository at `root` runs on for pushes, as `args` and the repository
/// say ([`crate::init::push::detect`]), saying on stdout which default
/// branch it took, from where, and any remote `HEAD` it refused.
fn init_push(
    root: &std::path::Path,
    forge: crate::init::Forge,
    args: &InitWorkflowArgs,
) -> crate::init::push::Push {
    use crate::init;
    let push = init::push::detect(root, forge, args.default_branch.as_ref(), &args.branches);
    let default = &push.default;
    for refused in &default.refused {
        println!("greenshift: note: {refused}");
    }
    if let init::push::Found::Guessed { remote } = &default.found {
        let remote = Tainted::raw(remote.as_str());
        // A refused HEAD is there: the note above says so, not "no HEAD".
        let (none, why) = match default.refused.len() {
            0 => (
                "",
                format!("no {remote}/HEAD, and not just one of {remote}/main and {remote}/master"),
            ),
            1 => (" init can take", "see the note above".to_owned()),
            _ => (" init can take", "see the notes above".to_owned()),
        };
        println!(
            "greenshift: default branch: {} ({}): git names no default branch{none} here \
             ({why}), \
             so the workflow takes {} for it and runs on pushes to {}; if that is not the default \
             branch, run `git remote set-head {remote} --auto` and init again with --force, \
             or init again with --default-branch NAME and --force",
            Tainted::raw(default.branch.as_str()),
            default.source(),
            init::push::FALLBACK,
            Tainted::raw(push.pushed_to())
        );
    } else {
        let hint = if default.found == init::push::Found::Given {
            ""
        } else {
            "; if that is not the default branch, init again with --default-branch NAME \
             and --force"
        };
        println!(
            "greenshift: default branch: {} ({}){hint}",
            Tainted::raw(default.branch.as_str()),
            default.source()
        );
    }
    push
}

impl InitWorkflowArgs {
    /// What every workflow is made from: these options, and the rest.
    fn common<'a>(
        &'a self,
        forge: crate::init::Forge,
        release: &'a crate::init::Release,
        sha256: &'a crate::init::Sha256,
        runs_on: &'a crate::init::RunnerLabel,
        push: &'a crate::init::push::Push,
    ) -> crate::init::workflow::Common<'a> {
        crate::init::workflow::Common {
            forge,
            release,
            sha256,
            runs_on,
            setup: self.setup.as_ref(),
            test_args: self.test_args_file.as_ref(),
            push,
            timeout_minutes: self.timeout_minutes,
            single_job: self.single_job,
        }
    }

    /// The exit status to stop with, having said why on stderr, when
    /// `release` cannot run a rich and a poor job and these options ask for
    /// them.
    fn refuse_release(&self, release: &crate::init::Release) -> Option<ExitCode> {
        let oldest = crate::init::LAST_RELEASE_WITHOUT_TWO_JOBS;
        if self.single_job || release.version() > oldest {
            return None;
        }
        let (major, minor, patch) = oldest;
        eprintln!(
            "greenshift: usage error: --release {}: v{major}.{minor}.{patch} and earlier have no \
             `run --rich-to`, which the rich and poor jobs need; pin a later release, or give \
             --single-job",
            release.as_str()
        );
        Some(ExitCode::from(2))
    }

    /// Say, on stdout, which check of the workflow written for `forge` to
    /// require, which not to, and that it reports only where the workflow
    /// runs: on pushes to `push`'s branches. With one job, nothing: whether
    /// to require a whole-suite run is the repository's choice.
    fn say_what_to_require(&self, forge: crate::init::Forge, push: &crate::init::push::Push) {
        use crate::init::workflow::{POOR_JOB, RICH_JOB};
        if self.single_job {
            return;
        }
        println!(
            "greenshift: make `{}` a required check, and neither `{POOR_JOB}` nor `publish`: a \
             merge then waits only for the rich tests",
            forge.check(RICH_JOB, "push")
        );
        println!(
            "greenshift: a workflow of your own that runs the whole suite must stop being a \
             required check first: while it is one, a merge waits for it too"
        );
        println!(
            "greenshift: note: the workflow runs on pushes to {} only; for a pull request from \
             another branch, add `pull_request` under its `on`, or the required check `{}` never \
             reports there",
            Tainted::raw(push.pushed_to()),
            forge.check(RICH_JOB, "pull_request")
        );
    }
}

/// Set the Leiningen project at `root` up for `greenshift run lein`; see
/// [`crate::init::lein`].
pub fn init_lein(args: &InitLeinArgs, root: &std::path::Path) -> anyhow::Result<ExitCode> {
    use crate::init::{self, Forge};
    let workflow = match (args.ci, &args.release, &args.sha256) {
        (None, ..) => None,
        (Some(_), Some(release), _) if release.version() <= init::LAST_RELEASE_WITHOUT_LEIN => {
            let (major, minor, patch) = init::LAST_RELEASE_WITHOUT_LEIN;
            eprintln!(
                "greenshift: usage error: --release {}: v{major}.{minor}.{patch} and earlier \
                 have no `run lein`; pin a later release",
                release.as_str()
            );
            return Ok(ExitCode::from(2));
        }
        (Some(forge), Some(release), Some(sha256)) => Some((forge, release, sha256)),
        (Some(_), None, Some(_)) => {
            eprintln!("greenshift: usage error: --ci needs --release too");
            return Ok(ExitCode::from(2));
        }
        (Some(_), release, None) => {
            let needs = if release.is_some() {
                "--sha256 too"
            } else {
                "--release and --sha256"
            };
            eprintln!(
                "greenshift: usage error: --ci needs {needs}\n{}",
                init::sha256_help(release.as_ref())
            );
            return Ok(ExitCode::from(2));
        }
    };
    if let Some((_, release, _)) = workflow {
        if let Some(refused) = args.workflow.refuse_release(release) {
            return Ok(refused);
        }
    }
    let project = args.project_dir.clone().unwrap_or_default();
    let assembled = args.workflow.setup.is_some();
    let mut actions = Vec::new();
    let mut required = None;
    match init::lein::project_action(root, &project, assembled, args.force)? {
        Some(action) => actions.push(action),
        None => println!(
            "greenshift: note: no {} here, so the :greenshift test selector is not added; \
             unless --setup adds it, `greenshift run lein` runs each group as \
             `lein test :only ns/var ...`",
            crate::tainted::Tainted::from(std::path::Path::new(&project.join("project.clj")))
        ),
    }
    if let Some((forge, release, sha256)) = workflow {
        if forge == Forge::Forgejo {
            forgejo_notes(root);
        }
        let runs_on = args
            .runs_on
            .clone()
            .unwrap_or_else(|| forge.default_runner());
        let java = args.java_version.clone().unwrap_or_default();
        let push = init_push(root, forge, &args.workflow);
        let settings = init::lein::Settings {
            common: args
                .workflow
                .common(forge, release, sha256, &runs_on, &push),
            java: &java,
            project: &project,
        };
        actions.extend(init::decide(
            root,
            init::lein::wants(&settings),
            args.force,
        )?);
        required = Some((forge, push));
    }
    actions.push(init::gitignore_action(root)?);
    let status = init::apply(root, &actions)?;
    if let Some((forge, push)) = required.filter(|_| status == ExitCode::SUCCESS) {
        args.workflow.say_what_to_require(forge, &push);
    }
    Ok(status)
}

/// Backfill history from the repository's CI; see [`crate::backfill`].
/// An unreadable log or artifact file is a warning naming it; a forge
/// that cannot be read is an error, and the runs recorded before it stay
/// recorded.
pub fn backfill(args: &BackfillArgs) -> anyhow::Result<ExitCode> {
    use crate::backfill::forgejo::Forgejo;
    use crate::backfill::github::{self, Curl, GitHub, Recorded, Transport};
    use crate::backfill::{Event, Skip};
    use crate::init::Forge;

    /// The forge `ci` names, asked through `transport`.
    fn forge_of<T: Transport + 'static>(
        ci: Forge,
        transport: T,
        args: &BackfillArgs,
        host: &str,
    ) -> Box<dyn crate::backfill::forge::Forge> {
        match ci {
            Forge::Github => Box::new(GitHub::new(transport, args.repo.clone(), host)),
            Forge::Forgejo => Box::new(Forgejo::new(transport, args.repo.clone(), host)),
        }
    }

    let api_url = match (args.ci, &args.api_url) {
        (_, Some(url)) => url.as_str(),
        (Forge::Github, None) => github::DEFAULT_API,
        (Forge::Forgejo, None) => {
            eprintln!(
                "greenshift: usage error: backfill --ci forgejo needs --api-url \
                 https://HOST/api/v1, the Forgejo's API"
            );
            return Ok(ExitCode::from(2));
        }
    };
    let host = github::host_of(api_url);
    let forge = match &args.recorded {
        Some(dir) => forge_of(args.ci, Recorded::new(dir), args, &host),
        None => {
            let (var, name) = match args.ci {
                Forge::Github => ("GITHUB_TOKEN", "GitHub"),
                Forge::Forgejo => ("FORGEJO_TOKEN", "Forgejo"),
            };
            let token = std::env::var(var)
                .ok()
                .filter(|token| !token.is_empty())
                .map(secrecy::SecretString::from);
            if token.is_none() {
                eprintln!(
                    "greenshift: ⚠ {var} is not set: asking {name} unauthenticated, \
                     which may refuse job logs or a private repository{}",
                    if args.ci == Forge::Github {
                        " and allows few requests an hour"
                    } else {
                        ""
                    }
                );
            }
            let curl = match args.ci {
                Forge::Github => Curl::new(api_url, token),
                Forge::Forgejo => Curl::forgejo(api_url, token),
            };
            match curl {
                Ok(curl) => forge_of(args.ci, curl, args, &host),
                Err(error) => {
                    eprintln!("greenshift: usage error: {error}");
                    return Ok(ExitCode::from(2));
                }
            }
        }
    };
    let mut store = if args.dry_run {
        Store::open_read_only(&args.db)?
    } else {
        Some(Store::open(&args.db)?)
    };
    println!("greenshift: backfill from {}", forge.describe());
    let summary = crate::backfill::backfill(
        forge.as_ref(),
        store.as_mut(),
        !args.dry_run,
        |event| match event {
            Event::Unreadable(what) => {
                eprintln!("greenshift: ⚠ unreadable test output, not recorded: {what}");
            }
            Event::Progress { done, total } => {
                eprintln!("greenshift: went through {done} of {total} runs");
            }
        },
    )?;
    let skipped = summary.skipped_total();
    println!(
        "greenshift: found {} run{}; read {}; skipped {}{}",
        summary.found,
        if summary.found == 1 { "" } else { "s" },
        summary.read,
        skipped,
        if skipped == 0 { "" } else { ":" }
    );
    for (why, count) in &summary.skipped {
        println!("greenshift:   {count} {}", Skip::describe(*why));
    }
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    if args.dry_run {
        println!(
            "greenshift: dry run: would record {} run{}; nothing written",
            summary.read,
            plural(summary.read)
        );
    } else {
        println!(
            "greenshift: recorded {} run{} into {}",
            summary.recorded,
            plural(summary.recorded),
            Tainted::from(args.db.as_path())
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// The pull request run a GitHub `workflow_run` job's `history publish
/// --pending` saves, read from its event payload at `GITHUB_EVENT_PATH`;
/// the error says why it may not.
fn workflow_run_save(
    options: &HistoryPublishOptions,
) -> Result<crate::history::PullRequestRun, String> {
    let Some(test_workflow) = options.test_workflow.as_deref() else {
        return Err(
            "a workflow_run job's pending save requires --test-workflow, the test workflow's file"
                .to_owned(),
        );
    };
    let Some(path) = std::env::var_os("GITHUB_EVENT_PATH").filter(|path| !path.is_empty()) else {
        return Err(
            "a workflow_run job's pending save needs its event at GITHUB_EVENT_PATH".to_owned(),
        );
    };
    let payload = std::fs::read(&path).map_err(|err| {
        format!(
            "the workflow_run event at {} could not be read: {err}",
            Tainted::from(std::path::Path::new(&path))
        )
    })?;
    crate::history::workflow_run::pull_request_run(
        &payload,
        test_workflow,
        options.vouched_fork.as_ref(),
    )
    .map_err(|refusal| refusal.to_string())
}

/// The host of the GitHub a job runs on, from `GITHUB_SERVER_URL`.
fn forge_host() -> String {
    crate::backfill::github::actions_host(|var| std::env::var_os(var))
}

/// The ref a forge's push event is for (`GITHUB_REF` when
/// `GITHUB_EVENT_NAME` is `push`); `None` for any other event.
fn pushed_ref() -> Option<String> {
    if std::env::var("GITHUB_EVENT_NAME").ok().as_deref() == Some("push") {
        std::env::var("GITHUB_REF").ok()
    } else {
        None
    }
}

fn history(args: &HistoryArgs, control: &TransportControl) -> anyhow::Result<ExitCode> {
    let location = match &args.operation {
        HistoryCommand::Restore(options) => &options.location,
        HistoryCommand::Publish(options) => &options.data.location,
        HistoryCommand::CacheKey(options) => options,
    };
    if let Err(error) = crate::history::validate_remote_argument(&location.remote) {
        eprintln!("greenshift: usage error: {error}");
        return Ok(ExitCode::from(2));
    }
    // Policy mistakes are configuration errors, not unavailable storage. Check
    // them before constructing a transport or touching its remote.
    let mut pull_request_run = None;
    if let HistoryCommand::Publish(options) = &args.operation {
        if std::env::var("GITHUB_EVENT_NAME")
            .is_ok_and(|event| event == "pull_request" || event == "pull_request_target")
        {
            eprintln!("greenshift: usage error: publishing history from pull requests is refused");
            return Ok(ExitCode::from(2));
        }
        let in_actions = std::env::var("GITHUB_ACTIONS").is_ok_and(|value| value == "true");
        let pushed = pushed_ref();
        if options.pending
            && std::env::var("GITHUB_EVENT_NAME").is_ok_and(|event| event == "workflow_run")
        {
            match workflow_run_save(options) {
                Ok(run) => pull_request_run = Some(run),
                Err(refusal) => {
                    eprintln!("greenshift: usage error: {refusal}");
                    return Ok(ExitCode::from(2));
                }
            }
        } else {
            if options.test_workflow.is_some() {
                eprintln!(
                    "greenshift: ⚠ --test-workflow governs workflow_run pending saves only; ignored"
                );
            }
            if options.vouched_fork.is_some() {
                eprintln!(
                    "greenshift: ⚠ --vouched-fork governs workflow_run pending saves only; ignored"
                );
            }
        }
        if options.pending {
            if pull_request_run.is_none()
                && in_actions
                && !pushed
                    .as_deref()
                    .and_then(|reference| reference.strip_prefix("refs/heads/"))
                    .is_some_and(|branch| !branch.is_empty())
            {
                eprintln!("greenshift: usage error: only branch pushes may save pending history");
                return Ok(ExitCode::from(2));
            }
            if options.data.cache_dir.is_some() {
                eprintln!(
                    "greenshift: ⚠ --cache-dir caches canonical history only; ignored with --pending"
                );
            }
            if options.default_branch.is_some() {
                eprintln!(
                    "greenshift: ⚠ --default-branch governs canonical publishing only; ignored with --pending"
                );
            }
            if options.pending_ttl_days.is_some() {
                eprintln!(
                    "greenshift: ⚠ --pending-ttl-days governs canonical publishing only; ignored with --pending"
                );
            }
        } else if in_actions {
            let Some(branch) = options
                .default_branch
                .as_deref()
                .filter(|branch| !branch.is_empty())
            else {
                eprintln!("greenshift: usage error: CI publishing requires --default-branch");
                return Ok(ExitCode::from(2));
            };
            if pushed.as_deref() != Some(&format!("refs/heads/{branch}")) {
                eprintln!(
                    "greenshift: usage error: only default-branch pushes may publish history"
                );
                return Ok(ExitCode::from(2));
            }
        } else if options.pending_ttl_days.is_some()
            && options
                .default_branch
                .as_deref()
                .filter(|branch| !branch.is_empty())
                .is_none()
        {
            eprintln!(
                "greenshift: ⚠ --pending-ttl-days expires pending refs only on a default-branch publish; ignored without --default-branch"
            );
        }
    }
    let phase = control.phase();
    let remote = match crate::history::Remote::new_cancellable(&location.remote, control.token()) {
        Ok(remote) => remote,
        Err(error) => {
            if phase.finish() || error.is_cancelled() {
                return Ok(ExitCode::from(130));
            }
            if error.is_usage() {
                eprintln!("greenshift: usage error: {error}");
                return Ok(ExitCode::from(2));
            }
            eprintln!("greenshift: ⚠ {error}");
            return Ok(ExitCode::SUCCESS);
        }
    };
    let result = (|| -> anyhow::Result<()> {
        match &args.operation {
            HistoryCommand::Restore(options) => {
                match remote.restore(&options.db, options.cache_dir.as_deref())? {
                    crate::history::RestoreOutcome::Missing => {
                        eprintln!("greenshift: ⚠ no durable history; running without it");
                    }
                    crate::history::RestoreOutcome::Restored(report) => {
                        show_restore_report(&report);
                    }
                }
            }
            HistoryCommand::Publish(options) if options.pending => {
                let saved = match &pull_request_run {
                    Some(run) => remote.publish_pending_pr(&options.data.db, run, &forge_host())?,
                    None => remote.publish_pending(&options.data.db)?,
                };
                println!("{}", saved.oid());
                if saved.created() {
                    eprintln!("greenshift: saved {}", saved.reference());
                } else {
                    eprintln!(
                        "greenshift: {} already holds this run; nothing to save",
                        saved.reference()
                    );
                }
            }
            HistoryCommand::Publish(options) => {
                let published = remote.publish_folding(
                    &options.data.db,
                    options.data.cache_dir.as_deref(),
                    options
                        .default_branch
                        .as_deref()
                        .filter(|branch| !branch.is_empty()),
                    &forge_host(),
                    std::time::Duration::from_secs(
                        u64::from(
                            options
                                .pending_ttl_days
                                .unwrap_or(crate::history::DEFAULT_PENDING_TTL_DAYS),
                        ) * 86_400,
                    ),
                    &publish_backoff()?,
                )?;
                println!("{}", published.oid());
                show_publish_report(published.report());
            }
            HistoryCommand::CacheKey(_) => {
                println!(
                    "greenshift-history-{}",
                    remote.head()?.as_deref().unwrap_or("empty")
                );
            }
        }
        Ok(())
    })();
    if phase.finish() {
        return Ok(ExitCode::from(130));
    }
    if let Err(err) = result {
        match err.downcast_ref::<crate::history::HistoryError>() {
            Some(error) if error.is_cancelled() => return Ok(ExitCode::from(130)),
            Some(error) if error.is_usage() => {
                eprintln!("greenshift: usage error: {err:#}");
                return Ok(ExitCode::from(2));
            }
            Some(error) if error.is_conflict() || error.is_contended() => {
                show_error(&err);
                return Ok(ExitCode::FAILURE);
            }
            _ => eprintln!("greenshift: ⚠ {err:#}"),
        }
    }
    // Unavailable history storage must never turn a successful test job into
    // a failed one. Only a pending ref occupied by something else exits 1,
    // and a canonical publish that lost every compare-and-swap: its runs are
    // saved nowhere else, so its job fails, for a re-run to publish them.
    Ok(ExitCode::SUCCESS)
}

/// The backoff between a canonical publish's attempts. Debug builds, which
/// the tests run, take a fixed wait in milliseconds from
/// `GREENSHIFT_TEST_PUBLISH_BACKOFF_MS`, so that a test of a lost
/// compare-and-swap does not sleep; a value set there that is not a count
/// of milliseconds is a usage error, never a silent fall back to the real
/// backoff. Release builds ignore it.
fn publish_backoff() -> Result<crate::history::PublishBackoff, crate::history::HistoryError> {
    if cfg!(debug_assertions) {
        if let Some(millis) = std::env::var_os("GREENSHIFT_TEST_PUBLISH_BACKOFF_MS") {
            let millis = millis
                .to_str()
                .and_then(|millis| millis.parse().ok())
                .ok_or(crate::history::HistoryError::Usage(
                    "GREENSHIFT_TEST_PUBLISH_BACKOFF_MS is not a count of milliseconds",
                ))?;
            return Ok(crate::history::PublishBackoff::fixed(
                std::time::Duration::from_millis(millis),
            ));
        }
    }
    Ok(crate::history::PublishBackoff::default())
}

fn show_publish_report(report: &crate::history::MergeReport) {
    show_merge_replays(report);
    for group in report.excluded_groups() {
        eprintln!(
            "greenshift: ⚠ history group {} was not published: partial report overlap; {} unseen report memberships remain only in the source artifact, with no automatic recovery. Nonconflicting history was published",
            group.history_id(), group.unseen_memberships(),
        );
    }
}

pub(crate) fn show_restore_report(report: &crate::history::MergeReport) {
    show_merge_replays(report);
    for group in report.excluded_groups() {
        eprintln!(
            "greenshift: ⚠ history group {} was not restored locally: partial report overlap; {} unseen report memberships remain in the incoming source, not the local destination",
            group.history_id(), group.unseen_memberships(),
        );
    }
    for group in report.retained_groups() {
        eprintln!(
            "greenshift: ⚠ local history group {} retains {} report memberships absent from the source; publishing back may exclude this group. Restore did not reconcile the grouping conflict; no automatic recovery",
            group.history_id(), group.unseen_memberships(),
        );
    }
}

fn show_merge_replays(report: &crate::history::MergeReport) {
    if report.metadata_replays() != 0 {
        eprintln!("greenshift: ⚠ report replay retains destination metadata, including source, partial coverage and branch/tag ({} replay groups)", report.metadata_replays());
    }
    if report.nonexact_replays() != 0 {
        eprintln!("greenshift: ⚠ existing report grouping retained; subset/spanning aggregate equivalence is not independently verified ({} replay groups)", report.nonexact_replays());
    }
}

/// Name `err` on stderr as greenshift names every error that ends the
/// run (from `main`) or fails a step of it.
pub fn show_error(err: &anyhow::Error) {
    eprintln!("greenshift: error: {err:#}");
}

/// Name `err` on stderr as a warning: an error greenshift carries on
/// past, as [`plan()`] (and so `run`) plans every test rich when the
/// store cannot be used, and [`select()`] and [`nextest_filter()`] fall
/// back as with no history when it has no run from the chosen sources.
pub fn show_warning(err: &anyhow::Error) {
    eprintln!("greenshift: warning: {err:#}");
}

/// Parse every file first, so a bad file leaves the store untouched, then
/// record them all in one transaction.
pub fn ingest(args: &IngestArgs) -> anyhow::Result<()> {
    record_reports(args, Recording::Import).map(|_| ())
}

/// A real execution is a new observation even when its reports are identical.
/// Returns the recorded run's history id. Unkeyed recording never
/// deduplicates against an existing run, so `record_reports` cannot return
/// `None` here; the error exists only to keep this total if that changes.
pub(crate) fn record_execution(args: &IngestArgs) -> anyhow::Result<String> {
    record_reports(args, Recording::Execution)?
        .ok_or_else(|| anyhow::anyhow!("an execution was not recorded as a new run"))
}

/// Record an execution as [`record_execution`] does, with the history id
/// `history_id`, in place of the partial run that has it; see
/// [`Store::complete_run`].
pub(crate) fn complete_execution(args: &IngestArgs, history_id: &str) -> anyhow::Result<String> {
    record_reports(args, Recording::Completion(history_id))?
        .ok_or_else(|| anyhow::anyhow!("an execution was not recorded as a new run"))
}

/// How reports are recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recording<'a> {
    /// Keyed by their bytes, so once.
    Import,
    /// As a new run.
    Execution,
    /// As the run with this history id, in place of a partial one.
    Completion(&'a str),
}

/// Record the reports, returning the new run's history id, or `None` when a
/// keyed import was already recorded.
fn record_reports(args: &IngestArgs, how: Recording<'_>) -> anyhow::Result<Option<String>> {
    let keyed = how == Recording::Import;
    let mut cases = Vec::new();
    let mut files = Vec::new();
    let mut keys = HashSet::new();
    for file in &args.files {
        let report = if keyed {
            let bytes = std::fs::read(file)
                .map_err(|source| junit::JunitError::Io {
                    path: file.clone(),
                    source,
                })
                .with_context(|| Tainted::from(file.as_path()))?;
            let key = ReportKey::from_bytes(args.commit.as_ref(), &bytes);
            if !keys.insert(key) {
                continue;
            }
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| junit::JunitError::NotUtf8)
                .with_context(|| Tainted::from(file.as_path()))?;
            junit::parse_str(text).with_context(|| Tainted::from(file.as_path()))?
        } else {
            junit::parse_file(file).with_context(|| Tainted::from(file.as_path()))?
        };
        files.push(file.clone());
        cases.extend(report.into_cases());
    }
    let git_ref = resolve_git_ref(args.branch.as_deref(), args.tag.as_deref(), |var| {
        std::env::var_os(var)
    });
    let keys = if keyed {
        Some(ReportKeySet::new(keys)?)
    } else {
        None
    };
    // Inside GitHub Actions, the run attempt, so backfill never records
    // the same run again.
    let ci_run = crate::backfill::github::actions_run_identity(|var| std::env::var_os(var))
        .map(|identity| crate::backfill::ci_run(&identity));
    let mut store = Store::open(&args.db)?;
    let run = NewRun {
        commit: args.commit.as_ref(),
        source: &args.source,
        files: &files,
        partial: args.partial,
        branch: git_ref.as_ref().and_then(GitRef::branch),
        tag: git_ref.as_ref().and_then(GitRef::tag),
        ci_run: ci_run.as_deref(),
        // The time it is recorded. GitHub Actions puts no run start time in
        // a job's environment, and recording makes no API call to ask, so
        // the record time is the start known here: at most a job's length
        // after the CI run started, and on the same clock as `ingested_at`.
        // Only backfill, recording runs long after they ran, gives a start.
        started_at: None,
    };
    let recorded = if let Some(keys) = &keys {
        match store.record_import(&run, keys, &cases)? {
            ImportAcknowledgement::Recorded(recorded) => recorded,
            ImportAcknowledgement::AlreadyPresent {
                grouping,
                metadata_retained,
            } => {
                println!(
                    "greenshift: reports already recorded in {}; no new observation",
                    Tainted::from(args.db.as_path())
                );
                warn_if_metadata_retained(metadata_retained);
                if grouping == ReplayGrouping::MembershipOnly {
                    eprintln!("greenshift: warning: existing grouping retained; report membership is already present, subset aggregate equivalence is not independently verified");
                }
                return Ok(None);
            }
        }
    } else if let Recording::Completion(history_id) = how {
        store.complete_run(&run, history_id, &cases)?
    } else {
        store.record_run(&run, &cases)?
    };
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    println!(
        "greenshift: recorded {}run {} with {} test{} from {} file{} into {}{}",
        if args.partial { "partial " } else { "" },
        recorded.run_id,
        recorded.results,
        plural(recorded.results),
        files.len(),
        plural(files.len()),
        Tainted::from(args.db.as_path()),
        match &git_ref {
            Some(GitRef::Branch(name)) => format!(" on branch {}", Tainted::raw(name.as_str())),
            Some(GitRef::Tag(name)) => format!(" on tag {}", Tainted::raw(name.as_str())),
            None => String::new(),
        }
    );
    Ok(Some(recorded.history_id))
}

/// Say that an import already recorded kept its first metadata rather
/// than the metadata given now.
fn warn_if_metadata_retained(metadata_retained: bool) {
    if metadata_retained {
        eprintln!("greenshift: warning: existing metadata retained, including source, partial coverage and branch/tag");
    }
}

/// Import one RTPTorrent project, one run per job in ascending job id,
/// each keyed by its commit and rows (see [`crate::rtptorrent`]), so a
/// job already recorded with both is skipped, keeping its first source
/// (with `ingest`'s warning when `--source` differs). The whole project
/// is read first, so a malformed table leaves the store untouched; each
/// job is then recorded in a transaction of its own, so an interrupted
/// import is finished by importing again.
pub fn import_rtptorrent(args: &RtptorrentArgs) -> anyhow::Result<()> {
    use crate::rtptorrent;
    let commits = args
        .commits
        .clone()
        .unwrap_or_else(|| rtptorrent::default_commits(&args.project_dir));
    let project = rtptorrent::read_project(&args.project_dir, &commits)?;
    let mut store = Store::open(&args.db)?;
    let table = project
        .table()
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (mut recorded, mut failing, mut results, mut present) = (0usize, 0usize, 0usize, 0usize);
    let mut no_commit = 0usize;
    let mut retained = false;
    for job in project.jobs() {
        let keys = ReportKeySet::new([ReportKey::from_bytes(
            job.commit(),
            &job.key_bytes(project.name()),
        )])?;
        // The job and what a row is, for whoever reads the run back.
        let files = [PathBuf::from(format!(
            "{table}#travisJobId={}&granularity=class",
            job.id()
        ))];
        let run = NewRun {
            commit: job.commit(),
            source: &args.source,
            files: &files,
            partial: false,
            branch: None,
            tag: None,
            ci_run: None,
            started_at: None,
        };
        match store.record_import(&run, &keys, job.cases())? {
            ImportAcknowledgement::Recorded(run) => {
                recorded += 1;
                results += run.results;
                failing += usize::from(job.failed());
                no_commit += usize::from(job.commit().is_none());
            }
            ImportAcknowledgement::AlreadyPresent {
                metadata_retained, ..
            } => {
                present += 1;
                retained |= metadata_retained;
            }
        }
    }
    warn_if_metadata_retained(retained);
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    println!(
        "greenshift: imported {recorded} run{} ({failing} failing, {no_commit} with no commit) \
         with {results} result{} from {} into {}; {present} job{} already recorded",
        plural(recorded),
        plural(results),
        Tainted::from(project.table()),
        Tainted::from(args.db.as_path()),
        plural(present),
    );
    Ok(())
}

/// On a pull request, GitHub Actions sets this to the PR's branch.
const GITHUB_HEAD_REF: &str = "GITHUB_HEAD_REF";
/// The branch or tag pushed, or a pull request's merge ref (`7/merge`).
const GITHUB_REF_NAME: &str = "GITHUB_REF_NAME";
/// `branch` or `tag`, saying what [`GITHUB_REF_NAME`] names.
const GITHUB_REF_TYPE: &str = "GITHUB_REF_TYPE";

/// The CI variables `ingest` reads a branch or tag from. On a pull
/// request, GitHub Actions sets `GITHUB_HEAD_REF` to the PR's branch and
/// `GITHUB_REF_NAME` to its merge ref (`7/merge`); otherwise only
/// `GITHUB_REF_NAME`, to the branch or tag pushed, which
/// `GITHUB_REF_TYPE` says (`branch` or `tag`). Forgejo and Gitea Actions
/// set the same variables.
pub const CI_REF_VARS: [&str; 3] = [GITHUB_HEAD_REF, GITHUB_REF_NAME, GITHUB_REF_TYPE];

/// What a run's tests ran on.
#[derive(Debug, PartialEq, Eq)]
enum GitRef {
    Branch(String),
    Tag(String),
}

impl GitRef {
    fn branch(&self) -> Option<&str> {
        match self {
            GitRef::Branch(name) => Some(name),
            GitRef::Tag(_) => None,
        }
    }

    fn tag(&self) -> Option<&str> {
        match self {
            GitRef::Tag(name) => Some(name),
            GitRef::Branch(_) => None,
        }
    }
}

/// What to record a run on: the `branch` or `tag` flag when given (clap
/// allows one at most), else from [`CI_REF_VARS`] in `env`. There,
/// when `GITHUB_REF_TYPE` is `tag`, the tag is `GITHUB_REF_NAME`;
/// otherwise the branch is `GITHUB_HEAD_REF`, else `GITHUB_REF_NAME`. An
/// empty variable counts as unset, and a value that is not UTF-8 is still
/// recorded, with U+FFFD for each invalid sequence.
fn resolve_git_ref(
    branch: Option<&str>,
    tag: Option<&str>,
    env: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<GitRef> {
    if let Some(branch) = branch {
        return Some(GitRef::Branch(branch.to_owned()));
    }
    if let Some(tag) = tag {
        return Some(GitRef::Tag(tag.to_owned()));
    }
    let var = |name: &str| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(|value| value.to_string_lossy().into_owned())
    };
    if env(GITHUB_REF_TYPE).is_some_and(|kind| kind == "tag") {
        return var(GITHUB_REF_NAME).map(GitRef::Tag);
    }
    var(GITHUB_HEAD_REF)
        .or_else(|| var(GITHUB_REF_NAME))
        .map(GitRef::Branch)
}

/// Print the selection. Reads the store only; with no full run from the
/// chosen sources (or no store at all), says so and exits [`NO_HISTORY`].
/// A store with runs but none from the chosen sources (a mistyped
/// `--source`, most likely) is named on stderr as a warning instead, so
/// it is not taken for a fresh store, and also exits [`NO_HISTORY`].
pub fn select(args: &SelectArgs) -> anyhow::Result<ExitCode> {
    let every_test = |_: &Tainted, _: &Tainted| true;
    with_lines(args, &[], every_test, |lines| {
        let Some(lines) = lines else {
            return Ok(ExitCode::from(NO_HISTORY));
        };
        let mut out = std::io::stdout().lock();
        lines
            .iter()
            .try_for_each(|line| writeln!(out, "{line}"))
            .and_then(|()| out.flush())
            .map(|()| ExitCode::SUCCESS)
    })
}

/// Print the selection as one nextest filterset, from lines made as
/// [`select()`] makes them but for the inventory's tests: those it names
/// ([`nextest::Listing::named`]) and, for a binary whose tests it does not
/// name, those [`select()`] takes ([`nextest::Listing::has`]). So rich
/// is never a test the inventory shows is gone.
/// With no history there are no lines, so every test is rich: it prints
/// `all()` or `none()` and exits 0. So does a store with runs but none
/// from the chosen sources, after naming it on stderr as a warning, as
/// [`select()`] does. The inventory is read first, so a bad one fails
/// before the store is read.
pub fn nextest_filter(args: &NextestFilterArgs) -> anyhow::Result<ExitCode> {
    let listing = read_inventory(&args.inventory, nextest::listing)?;
    let eligible = |suite: &Tainted, name: &Tainted| listing.has(suite.as_raw(), name.as_raw());
    with_lines(&args.select, &listing.named(), eligible, |lines| {
        let mut out = std::io::stdout().lock();
        let lines = lines.unwrap_or_default();
        let filter = nextest::filter(lines, args.class(), listing.binaries());
        writeln!(out, "{filter}")
            .and_then(|()| out.flush())
            .map(|()| ExitCode::SUCCESS)
    })
}

/// Print the plan: the inventory split into rich and poor, from lines made
/// as [`select()`] makes them but with the inventory's tests as the suite,
/// by suite and name, as one line of JSON. A missing store is created
/// empty, through [`Store::open`]; an existing one is only read. With no
/// history there are no lines, so every test is rich. A store that cannot
/// be created or read is no history too, as is one with runs but none
/// from the chosen sources (a mistyped `--source`, most likely): the
/// plan's `status` is `warning` and its `history` `error`, stderr names
/// the cause as a warning (`greenshift: warning: ...`), and it still
/// exits 0, so a broken store never stops the tests from running. The
/// inventory is read first, so a bad one fails, with nothing printed,
/// before the store is touched. With `--blindfold` a missing store is not
/// created, and one that is missing, cannot be read or does not hold the run
/// is an error.
pub fn plan(args: &PlanArgs) -> anyhow::Result<ExitCode> {
    let tests = read_inventory(&args.inventory, plan::parse_inventory)?;
    let (history, groups) = plan_groups(&args.select, &tests)?;
    let mut out = std::io::stdout().lock();
    written(
        writeln!(out, "{}", groups.to_json(history))
            .and_then(|()| out.flush())
            .map(|()| ExitCode::SUCCESS),
    )
}

/// `tests` split into rich and poor as [`plan()`] splits them, from lines
/// made as [`select()`] makes them but with `tests` as the suite, by
/// suite and name, and whether the store could be used. A missing store
/// is created empty; an existing one is only read. With no history, or a
/// store that cannot be created or read, every test is rich; stderr says
/// which, naming the error as a warning. With `--blindfold` a store that
/// cannot be used is an error.
pub fn plan_groups<'t>(
    args: &SelectArgs,
    tests: &'t [plan::InventoryTest],
) -> anyhow::Result<(plan::HistoryState, plan::Plan<'t>)> {
    let history = match plan_history(args) {
        Ok(history) => history,
        // The fallback keeps a broken store from stopping the tests. Nothing
        // waits to run on a blindfolded plan, so there it is an error.
        Err(err) if args.blindfold.is_some() && !err.is::<NoRunFromSource>() => return Err(err),
        Err(err) => {
            show_warning(&err);
            return Ok((plan::HistoryState::Error, plan::plan(&[], tests)));
        }
    };
    let known: HashSet<(&Tainted, &Tainted)> = tests
        .iter()
        .map(|test| (test.suite(), test.name()))
        .collect();
    let eligible = |suite: &Tainted, name: &Tainted| known.contains(&(suite, name));
    let listed: Vec<(Tainted, Tainted)> = tests
        .iter()
        .map(|test| (test.suite().clone(), test.name().clone()))
        .collect();
    let mut groups = None;
    // The closure's exit code is always success; the groups are the result.
    let _ = with_history(&history, args, &listed, eligible, |lines| {
        groups = Some(plan::plan(lines.unwrap_or_default(), tests));
        Ok(ExitCode::SUCCESS)
    })?;
    let groups = groups.expect("with_history hands the lines on");
    Ok((plan::HistoryState::Ok, groups))
}

/// Run the whole cycle with cargo-nextest; see [`run`].
pub fn run_nextest(args: &NextestRunArgs) -> anyhow::Result<ExitCode> {
    run_nextest_with_control(args, &TransportControl::default())
}

fn run_nextest_with_control(
    args: &NextestRunArgs,
    control: &TransportControl,
) -> anyhow::Result<ExitCode> {
    // Before the backend, whose setup can fail with a usage error (a bad
    // `--profile` among the passed-on arguments).
    if let Some(refused) = run::refuse_occupied_delta_artifact(&args.options) {
        return Ok(refused);
    }
    let backend = run::nextest::Nextest::new(
        &args.args,
        std::env::var_os("NEXTEST_PROFILE").as_deref(),
        args.max_filterset_bytes,
    )?;
    run::run_with_control(&backend, &args.options, control)
}

/// Run the whole cycle with Leiningen; see [`run`] and [`run::lein`].
pub fn run_lein(args: &LeinRunArgs) -> anyhow::Result<ExitCode> {
    run_lein_with_control(args, &TransportControl::default())
}

fn run_lein_with_control(
    args: &LeinRunArgs,
    control: &TransportControl,
) -> anyhow::Result<ExitCode> {
    // Before the backend, as for nextest.
    if let Some(refused) = run::refuse_occupied_delta_artifact(&args.options) {
        return Ok(refused);
    }
    let (selector, note) = run::lein::Selector::for_project(std::path::Path::new("project.clj"));
    if let Some(note) = note {
        eprintln!("greenshift: {note}");
    }
    let backend = run::lein::Lein::new(args.args.clone(), selector, args.max_only_bytes);
    run::run_with_control(&backend, &args.options, control)
}

/// The history `plan` reads. A missing store is created, and its history
/// read through the same connection: none, unless another process wrote
/// runs to it after the check found it missing. Otherwise, and always with
/// `--blindfold`, as [`read_history`] reads it.
fn plan_history(args: &SelectArgs) -> anyhow::Result<store::History> {
    // Only a store known to be missing is created; any other trouble
    // finding it is left to the read below to name.
    if args.blindfold.is_none() && matches!(args.db.try_exists(), Ok(false)) {
        source_history(&Store::open(&args.db)?, args)
    } else {
        read_history(args)
    }
}

/// The history of the chosen sources in `store`, up to the blindfold if
/// there is one: every reader gets its history here, so what is computed
/// from it knows nothing of the runs left out. A store with runs but
/// none from the chosen sources is a [`NoRunFromSource`] error, not no
/// history, so a mistyped `--source` is not taken for a fresh store.
fn source_history(store: &Store, args: &SelectArgs) -> anyhow::Result<store::History> {
    let history = store.history_before(&args.source, args.blindfold)?;
    if !args.source.is_empty() && history.runs().is_empty() {
        let stored = store.run_sources(args.blindfold)?;
        // Counted after the history was read: a run from a chosen source
        // that another process recorded in between makes this no history
        // yet, not a mistyped source.
        let chosen = |source: &String| args.source.contains(source);
        if !stored.is_empty() && !stored.iter().any(|(source, _)| chosen(source)) {
            return Err(NoRunFromSource {
                db: Tainted::from(args.db.as_path()),
                runs: stored.iter().map(|(_, runs)| runs).sum(),
                chosen: args.source.iter().map(Tainted::raw).collect(),
                stored: stored
                    .into_iter()
                    .map(|(source, _)| Tainted::raw(source))
                    .collect(),
            }
            .into());
        }
    }
    Ok(history)
}

/// A store with runs, none of them from the sources chosen: most likely a
/// mistyped `--source`.
#[derive(Debug)]
struct NoRunFromSource {
    db: Tainted,
    runs: i64,
    chosen: Vec<Tainted>,
    stored: Vec<Tainted>,
}

impl std::fmt::Display for NoRunFromSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let quoted = |sources: &[Tainted]| {
            sources
                .iter()
                .map(|source| format!("\"{source}\""))
                .collect::<Vec<_>>()
                .join(", ")
        };
        write!(
            f,
            "history store {} has {} run{} but none from source{} {}; it has runs from {}",
            self.db,
            self.runs,
            if self.runs == 1 { "" } else { "s" },
            plural(self.chosen.len()),
            quoted(&self.chosen),
            quoted(&self.stored)
        )
    }
}

impl std::error::Error for NoRunFromSource {}

/// Read the inventory at `path` (`-` for stdin) and `parse` it, with any
/// error naming the inventory.
fn read_inventory<T, E>(
    path: &std::path::Path,
    parse: impl FnOnce(&str) -> Result<T, E>,
) -> anyhow::Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
{
    let context = || InventoryContext(Tainted::from(path));
    let text = if path.as_os_str() == "-" {
        std::io::read_to_string(std::io::stdin().lock()).context("inventory on stdin")?
    } else {
        std::fs::read_to_string(path).with_context(context)?
    };
    parse(&text).with_context(context)
}

/// The error context naming the inventory file: the path is kept raw and
/// escaped only when the error is shown.
#[derive(Debug)]
struct InventoryContext(Tainted);

impl std::fmt::Display for InventoryContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "inventory {}", self.0)
    }
}

/// Compute `select`'s lines from the store and hand them to `write`, which
/// decides the exit status, then name any threshold not reached on stderr.
/// With no full run from the chosen sources (or no store at all), says so
/// on stderr and hands `write` `None`. A store with runs but none from the
/// chosen sources ([`NoRunFromSource`]) is named on stderr as a warning,
/// and `write` is handed `None` too, so it falls back as with no history.
/// The lines are chosen from the tests `listed` and those `eligible` keeps,
/// by suite and name; see [`select::analyse_listed`].
fn with_lines(
    args: &SelectArgs,
    listed: &[(Tainted, Tainted)],
    eligible: impl Fn(&Tainted, &Tainted) -> bool,
    write: impl FnOnce(Option<&[Line<'_>]>) -> std::io::Result<ExitCode>,
) -> anyhow::Result<ExitCode> {
    let history = match read_history(args) {
        Ok(history) => history,
        Err(err) if err.is::<NoRunFromSource>() => {
            show_warning(&err);
            return written(write(None));
        }
        Err(err) => return Err(err),
    };
    with_history(&history, args, listed, eligible, write)
}

/// The history of the chosen sources in the store, read only: none if
/// there is no store, which with `--blindfold` is an error. Otherwise as
/// [`source_history`] reads it, so a store with runs but none from the
/// chosen sources is a [`NoRunFromSource`] error.
fn read_history(args: &SelectArgs) -> anyhow::Result<store::History> {
    match Store::open_read_only(&args.db)? {
        Some(store) => source_history(&store, args),
        None => match args.blindfold {
            Some(run) => Err(anyhow::anyhow!(
                "no history in {}, so no run {run} to blindfold",
                Tainted::from(args.db.as_path())
            )),
            None => Ok(Default::default()),
        },
    }
}

/// [`with_lines`] from `history`, already read.
fn with_history(
    history: &store::History,
    args: &SelectArgs,
    listed: &[(Tainted, Tainted)],
    eligible: impl Fn(&Tainted, &Tainted) -> bool,
    write: impl FnOnce(Option<&[Line<'_>]>) -> std::io::Result<ExitCode>,
) -> anyhow::Result<ExitCode> {
    let Some(analysis) = select::analyse_listed(history, listed, eligible) else {
        eprintln!("no history: run the full suite");
        return written(write(None));
    };
    let estimator = args.estimator.estimator();
    let decided = select::split(
        &select::cover_coverages(&analysis),
        &select::cover_confidences(&analysis, estimator),
        Thresholds {
            coverage: args.coverage,
            confidence: args.confidence,
        },
    );
    let lines = select::lines(&analysis, estimator, decided.rich(), args.min_runs);
    let code = written(write(Some(lines.as_slice())))?;
    if let Some(bar) = analysis.suite_under() {
        eprintln!(
            "greenshift: the suite looks smaller than in its last full run: the latest runs have \
             fewer than {bar} results, so none of them counts as green and there are still {} \
             green full runs. If those runs were of only some of the tests, one run of them all \
             puts this right. If a test stopped reporting, fix that. If the suite is smaller for \
             good, record its runs under a new --source and select from that one, which counts \
             green runs from zero",
            analysis.green()
        );
    }
    for missed in decided.unreached() {
        // A threshold is out of reach only of the whole cover, which misses
        // no row: what is wanting is green runs.
        let why = match (missed.measure(), args.estimator) {
            (select::Measure::Confidence, EstimatorKind::Wilson) => {
                let takes = match Wilson::green_needed(missed.wanted()) {
                    Some(green) => format!(
                        "it takes {green} green full runs, of which there are {}",
                        analysis.green()
                    ),
                    None if missed.wanted() >= 100.0 => {
                        "no number of green full runs is enough".to_owned()
                    }
                    None => "it takes more than a billion green full runs".to_owned(),
                };
                format!(
                    ": the picks caught every run where a currently listed test failed, and {takes}"
                )
            }
            _ => String::new(),
        };
        eprintln!("greenshift: {missed}{why}");
    }
    Ok(code)
}

/// The exit status from writing output. A reader that stops early
/// (`| head`) has all the lines it wants, so that is a success.
fn written(result: std::io::Result<ExitCode>) -> anyhow::Result<ExitCode> {
    match result {
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(ExitCode::SUCCESS),
        result => Ok(result?),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn test_ingest_programmatic_empty_import_does_not_create_store() {
        let directory = tempfile::tempdir().unwrap();
        let args = IngestArgs {
            files: vec![],
            db: directory.path().join("history.sqlite"),
            commit: None,
            source: "fixture".to_owned(),
            partial: false,
            branch: None,
            tag: None,
        };
        assert!(ingest(&args).is_err());
        assert!(!args.db.exists());
    }

    #[test]
    fn test_record_execution_identical_reports_are_distinct_from_import_retries() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("report.xml");
        std::fs::write(
            &file,
            r#"<testsuite name="gears"><testcase name="turns"/></testsuite>"#,
        )
        .unwrap();
        let args = IngestArgs {
            files: vec![file],
            db: directory.path().join("history.sqlite"),
            commit: Some("aaaaaaa".parse().unwrap()),
            source: "fixture".to_owned(),
            partial: false,
            branch: Some("fixture".to_owned()),
            tag: None,
        };
        record_execution(&args).unwrap();
        record_execution(&args).unwrap();
        ingest(&args).unwrap();
        ingest(&args).unwrap();
        let conn = rusqlite::Connection::open(&args.db).unwrap();
        let (runs, identities, members): (i64, i64, i64) = conn.query_row(
            "SELECT count(*),count(DISTINCT history_id),(SELECT count(*) FROM report_memberships) FROM runs", [],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        ).unwrap();
        assert_eq!((runs, identities, members), (3, 3, 1));
    }

    #[test]
    fn test_transport_finish_observes_latched_interrupt_and_disarms_phase() {
        let control = TransportControl::default();
        let phase = control.phase();
        assert!(control.interrupt());
        assert!(
            phase.finish(),
            "an accepted interrupt must stop caller continuation"
        );
        assert!(
            !control.interrupt(),
            "later signals use non-transport policy"
        );
    }

    #[test]
    fn test_transport_finish_and_interrupt_have_one_ordered_boundary() {
        for _ in 0..100 {
            let control = TransportControl::default();
            let phase = control.phase();
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                let interrupt = scope.spawn(|| {
                    start.wait();
                    control.interrupt()
                });
                start.wait();
                let cancelled = phase.finish();
                assert_eq!(
                    cancelled,
                    interrupt.join().unwrap(),
                    "finish must observe every interrupt accepted before disarming"
                );
            });
            assert!(!control.interrupt());
        }
    }

    #[test]
    fn test_transport_phase_drop_disarms_on_early_return() {
        let control = TransportControl::default();
        drop(control.phase());
        assert!(!control.interrupt());
        assert!(!control.token().load(Ordering::SeqCst));
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn ingest_defaults() {
        let cli = Cli::try_parse_from(["greenshift", "ingest", "a.xml", "b.xml"]).unwrap();
        let Command::Ingest(args) = cli.command else {
            panic!("not ingest");
        };
        assert_eq!(args.files, [PathBuf::from("a.xml"), PathBuf::from("b.xml")]);
        assert_eq!(args.db, PathBuf::from(".greenshift/history.sqlite"));
        assert_eq!(args.commit, None);
        assert_eq!(args.source, "junit");
        assert!(!args.partial);
        assert_eq!(args.branch, None);
        assert_eq!(args.tag, None);
    }

    #[test]
    fn ingest_options() {
        let cli = Cli::try_parse_from([
            "greenshift",
            "ingest",
            "--db",
            "h.sqlite",
            "--commit",
            "abc1234",
            "--source",
            "nextest",
            "--partial",
            "--branch",
            "topic",
            "a.xml",
        ])
        .unwrap();
        let Command::Ingest(args) = cli.command else {
            panic!("not ingest");
        };
        assert_eq!(args.db, PathBuf::from("h.sqlite"));
        assert_eq!(args.commit.as_ref().map(CommitId::as_str), Some("abc1234"));
        assert_eq!(args.source, "nextest");
        assert!(args.partial);
        assert_eq!(args.branch.as_deref(), Some("topic"));
    }

    /// An environment holding only `vars`.
    fn env_of<'v>(vars: &'v [(&str, &str)]) -> impl Fn(&str) -> Option<std::ffi::OsString> + 'v {
        move |var| {
            vars.iter()
                .find(|(name, _)| *name == var)
                .map(|(_, value)| value.into())
        }
    }

    /// The branch [`resolve_git_ref`] finds with no tag flag; panics on a tag.
    fn run_branch(
        flag: Option<&str>,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
    ) -> Option<String> {
        resolve_git_ref(flag, None, env).map(|found| match found {
            GitRef::Branch(name) => name,
            GitRef::Tag(name) => panic!("a tag, {name:?}, not a branch"),
        })
    }

    #[test]
    fn a_tag_push_is_its_tag_and_the_flags_replace_the_env() {
        let tag_push = [
            ("GITHUB_HEAD_REF", ""),
            ("GITHUB_REF_NAME", "v1.2.0"),
            ("GITHUB_REF_TYPE", "tag"),
        ];
        let tag = |name: &str| Some(GitRef::Tag(name.to_owned()));
        let branch = |name: &str| Some(GitRef::Branch(name.to_owned()));
        assert_eq!(
            resolve_git_ref(None, None, env_of(&tag_push)),
            tag("v1.2.0")
        );
        assert_eq!(
            resolve_git_ref(Some("x"), None, env_of(&tag_push)),
            branch("x")
        );
        assert_eq!(
            resolve_git_ref(None, Some("v9"), env_of(&tag_push)),
            tag("v9")
        );
        let empty_tag = [("GITHUB_REF_NAME", ""), ("GITHUB_REF_TYPE", "tag")];
        assert_eq!(resolve_git_ref(None, None, env_of(&empty_tag)), None);
        // On a tag push the head ref is never the branch, even when set.
        let tag_and_head_ref = [
            ("GITHUB_HEAD_REF", "feature"),
            ("GITHUB_REF_NAME", "v1.2.0"),
            ("GITHUB_REF_TYPE", "tag"),
        ];
        assert_eq!(
            resolve_git_ref(None, None, env_of(&tag_and_head_ref)),
            tag("v1.2.0")
        );
        let empty_tag_and_head_ref = [
            ("GITHUB_HEAD_REF", "feature"),
            ("GITHUB_REF_NAME", ""),
            ("GITHUB_REF_TYPE", "tag"),
        ];
        assert_eq!(
            resolve_git_ref(None, None, env_of(&empty_tag_and_head_ref)),
            None
        );
        let branch_push = [("GITHUB_REF_NAME", "main"), ("GITHUB_REF_TYPE", "branch")];
        assert_eq!(
            resolve_git_ref(None, None, env_of(&branch_push)),
            branch("main")
        );
        // An unrecognized GITHUB_REF_TYPE is not "tag", so it falls through
        // to the branch precedence chain exactly as an unset one does.
        let unknown_type = [("GITHUB_REF_NAME", "main"), ("GITHUB_REF_TYPE", "unknown")];
        assert_eq!(
            resolve_git_ref(None, None, env_of(&unknown_type)),
            branch("main")
        );
    }

    #[test]
    fn the_branch_is_the_flag_then_the_head_ref_then_the_ref_name() {
        let both = [
            ("GITHUB_HEAD_REF", "feature"),
            ("GITHUB_REF_NAME", "7/merge"),
        ];
        assert_eq!(
            run_branch(Some("mine"), env_of(&both)).as_deref(),
            Some("mine")
        );
        assert_eq!(run_branch(None, env_of(&both)).as_deref(), Some("feature"));
        let push = [("GITHUB_HEAD_REF", ""), ("GITHUB_REF_NAME", "main")];
        assert_eq!(run_branch(None, env_of(&push)).as_deref(), Some("main"));
        assert_eq!(
            run_branch(None, env_of(&[("GITHUB_REF_NAME", "main")])).as_deref(),
            Some("main")
        );
        let empty = [("GITHUB_HEAD_REF", ""), ("GITHUB_REF_NAME", "")];
        assert_eq!(run_branch(None, env_of(&empty)), None);
        assert_eq!(run_branch(None, env_of(&[])), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_branch_variable_that_is_not_utf8_is_still_the_branch() {
        use std::os::unix::ffi::OsStringExt;
        let env = |var: &str| match var {
            "GITHUB_HEAD_REF" => Some(std::ffi::OsString::from_vec(b"bad\xffname".to_vec())),
            "GITHUB_REF_NAME" => Some("7/merge".into()),
            _ => None,
        };
        assert_eq!(run_branch(None, env).as_deref(), Some("bad\u{fffd}name"));
    }

    #[test]
    fn ingest_needs_a_file_and_non_empty_options() {
        assert!(Cli::try_parse_from(["greenshift", "ingest"]).is_err());
        assert!(Cli::try_parse_from(["greenshift", "ingest", "--commit", "", "a.xml"]).is_err());
        assert!(Cli::try_parse_from(["greenshift", "ingest", "--source", "", "a.xml"]).is_err());
        assert!(Cli::try_parse_from(["greenshift", "ingest", "--branch", "", "a.xml"]).is_err());
        assert!(Cli::try_parse_from(["greenshift", "ingest", "--tag", "", "a.xml"]).is_err());
        let both = ["--branch", "main", "--tag", "v1", "a.xml"];
        assert!(Cli::try_parse_from(["greenshift", "ingest"].iter().chain(&both)).is_err());
    }

    fn select_args(args: &[&str]) -> Result<SelectArgs, clap::Error> {
        let cli = Cli::try_parse_from(["greenshift", "select"].iter().chain(args))?;
        let Command::Select(args) = cli.command else {
            panic!("not select");
        };
        Ok(args)
    }

    #[test]
    fn select_defaults() {
        let args = select_args(&[]).unwrap();
        assert_eq!(args.db, PathBuf::from(".greenshift/history.sqlite"));
        assert_eq!(args.source, Vec::<String>::new());
        assert_eq!(args.min_runs, 120);
        assert_eq!(args.coverage, None);
        assert_eq!(args.confidence, None);
        assert_eq!(args.estimator, EstimatorKind::Wilson);
        assert_eq!(args.blindfold, None);
    }

    #[test]
    fn select_options() {
        let args = select_args(&[
            "--db",
            "h.sqlite",
            "--source",
            "ci",
            "--source",
            "nightly",
            "--min-runs",
            "7",
            "--coverage",
            "90",
            "--confidence",
            "99.5",
            "--estimator",
            "smoothed",
            "--blindfold",
            "12",
        ])
        .unwrap();
        assert_eq!(args.blindfold, Some(12));
        assert_eq!(args.db, PathBuf::from("h.sqlite"));
        assert_eq!(args.source, ["ci", "nightly"]);
        assert_eq!(args.min_runs, 7);
        assert_eq!(args.coverage, Some(90.0));
        assert_eq!(args.confidence, Some(99.5));
        assert_eq!(args.estimator, EstimatorKind::Smoothed);
        for (name, kind) in [
            ("wilson", EstimatorKind::Wilson),
            ("empirical", EstimatorKind::Empirical),
        ] {
            assert_eq!(select_args(&["--estimator", name]).unwrap().estimator, kind);
        }
    }

    #[test]
    fn select_thresholds_are_percentages() {
        for flag in ["--coverage", "--confidence"] {
            for ok in ["0", "100", "50.25"] {
                assert!(select_args(&[flag, ok]).is_ok(), "{flag} {ok}");
            }
            for bad in ["-1", "100.1", "NaN", "inf", "high", ""] {
                assert!(select_args(&[flag, bad]).is_err(), "{flag} {bad}");
            }
        }
    }

    fn nextest_filter_args(args: &[&str]) -> Result<NextestFilterArgs, clap::Error> {
        let cli = Cli::try_parse_from(
            ["greenshift", "nextest-filter", "--inventory", "inv.json"]
                .iter()
                .chain(args),
        )?;
        let Command::NextestFilter(args) = cli.command else {
            panic!("not nextest-filter");
        };
        Ok(args)
    }

    #[test]
    fn nextest_filter_takes_select_options_and_a_class() {
        let args = nextest_filter_args(&[]).unwrap();
        assert_eq!(args.class(), Class::Rich);
        assert_eq!(args.inventory, PathBuf::from("inv.json"));
        assert!(Cli::try_parse_from(["greenshift", "nextest-filter"]).is_err());
        assert_eq!(args.select.db, PathBuf::from(".greenshift/history.sqlite"));
        assert_eq!(args.select.min_runs, 120);
        let args = nextest_filter_args(&[
            "--db",
            "h.sqlite",
            "--source",
            "nextest",
            "--min-runs",
            "3",
            "--coverage",
            "90",
            "--confidence",
            "80",
            "--estimator",
            "empirical",
            "--poor",
        ])
        .unwrap();
        assert_eq!(args.class(), Class::Poor);
        assert_eq!(args.select.db, PathBuf::from("h.sqlite"));
        assert_eq!(args.select.source, ["nextest"]);
        assert_eq!(args.select.min_runs, 3);
        assert_eq!(args.select.coverage, Some(90.0));
        assert_eq!(args.select.confidence, Some(80.0));
        assert_eq!(args.select.estimator, EstimatorKind::Empirical);
        assert_eq!(
            nextest_filter_args(&["--rich"]).unwrap().class(),
            Class::Rich
        );
        assert!(nextest_filter_args(&["--rich", "--poor"]).is_err());
        assert!(nextest_filter_args(&["--coverage", "101"]).is_err());
    }

    #[test]
    fn plan_takes_select_options_and_an_inventory() {
        assert!(Cli::try_parse_from(["greenshift", "plan"]).is_err());
        let cli = Cli::try_parse_from([
            "greenshift",
            "plan",
            "--inventory",
            "-",
            "--db",
            "h.sqlite",
            "--source",
            "lein",
            "--min-runs",
            "3",
            "--coverage",
            "90",
            "--estimator",
            "smoothed",
        ])
        .unwrap();
        let Command::Plan(args) = cli.command else {
            panic!("not plan");
        };
        assert_eq!(args.inventory, PathBuf::from("-"));
        assert_eq!(args.select.db, PathBuf::from("h.sqlite"));
        assert_eq!(args.select.source, ["lein"]);
        assert_eq!(args.select.min_runs, 3);
        assert_eq!(args.select.coverage, Some(90.0));
        assert_eq!(args.select.estimator, EstimatorKind::Smoothed);
        assert!(Cli::try_parse_from(["greenshift", "plan", "--inventory", "-", "--poor"]).is_err());
    }

    #[test]
    fn a_tip_has_each_quote_from_argv_escaped() {
        let quoted = [("\u{1b}x".to_owned(), r"\u{1b}x".to_owned())];
        let tip = StyledStr::from("pass '\u{1b}x', use '-- \u{1b}x'".to_owned());
        let tip = escape_tip(&tip, &quoted).unwrap();
        assert_eq!(tip.to_string(), r"pass '\u{1b}x', use '-- \u{1b}x'");
    }

    #[test]
    fn a_tip_whose_quotes_overlap_is_dropped() {
        // "aXa" occurs at 0 and 2: which one is argv cannot be told.
        let quoted = [("a\u{1b}a".to_owned(), r"a\u{1b}a".to_owned())];
        let tip = StyledStr::from("a\u{1b}a\u{1b}a".to_owned());
        assert!(escape_tip(&tip, &quoted).is_none());
    }

    #[test]
    fn parse_escapes_a_rejected_value_once() {
        let err = parse(["greenshift", "ingest", "--commit", "\u{1b}[31m", "a.xml"]).unwrap_err();
        assert_eq!(
            err.get(ContextKind::InvalidValue),
            Some(&ContextValue::String(r"\u{1b}[31m".to_owned()))
        );
    }

    #[test]
    fn parse_drops_a_tip_whose_argv_quotes_overlap() {
        // clap's tip reads "to pass '{arg}' as a value, use '-- {arg}'",
        // with styling after each quote. This argument ends with the text
        // between its two quotes, so its occurrences in the tip overlap.
        let arg = "--\u{1b}[0m' as a value, use '\u{1b}[32m-- --";
        let err = parse(["greenshift", "ingest", "a.xml", arg]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        assert!(err.get(ContextKind::Suggested).is_none(), "{err:?}");
        let shown = err.render().ansi().to_string();
        assert!(!shown.contains(arg), "{shown:?}");
    }

    #[test]
    fn an_inventory_error_keeps_the_path_raw_and_shows_it_escaped_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("\u{1b}[31mevil.json");
        let mut args = nextest_filter_args(&[]).unwrap();
        args.inventory = path.clone();
        let err = nextest_filter(&args).unwrap_err();
        let context = err
            .downcast_ref::<InventoryContext>()
            .unwrap_or_else(|| panic!("not an inventory error: {err:?}"));
        assert_eq!(context.0.as_raw(), path.to_string_lossy());
        let shown = format!("{err:#}");
        assert!(shown.contains(r"\u{1b}[31mevil.json"), "{shown:?}");
        assert!(!shown.contains(r"\\u{1b}"), "escaped twice: {shown:?}");
        assert!(!shown.contains('\u{1b}'), "{shown:?}");
    }

    #[test]
    fn select_refuses_bad_options() {
        assert!(select_args(&["--source", ""]).is_err());
        assert!(select_args(&["--min-runs", "-1"]).is_err());
        assert!(select_args(&["--estimator", "bayes"]).is_err());
        assert!(select_args(&["--blindfold", "latest"]).is_err());
    }
}
