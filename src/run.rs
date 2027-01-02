//! `greenshift run`: one command for the whole cycle, with a test runner
//! (a [`Backend`]) doing the listing and the running.
//!
//! The cycle: the backend lists the tests that would run now; they are
//! split into rich and poor as `greenshift plan` splits them
//! ([`cli::plan_groups`]); the backend runs the rich group and then the
//! poor group, each as one or more [`Invocation`]s, every one writing
//! JUnit to a file of its own; the execution's JUnit files are recorded
//! together as one distinct run, even when their bytes match a previous
//! execution. `greenshift ingest` instead imports identical reports once
//! per textual commit namespace.
//! The exit status is that of the first invocation that failed, or 0; a
//! run the backend refuses ([`Backend::refused`]) exits 2.
//!
//! Two jobs can share one plan. With `--rich-to DIR` the rich group alone
//! runs, is recorded as a partial run, and is written to `DIR` with the plan
//! ([`handoff`]). With `--poor-from DIR` the plan is read from there, the
//! poor group alone runs, and both groups are recorded as one run, which has
//! the partial run's history id: a store holds one run of an id, and a merge
//! refuses a second with other contents, so the two never count as two runs.
//!
//! Each backend lives in a module of its own, [`nextest`] and [`lein`]; this
//! module knows nothing of any one runner.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};

use anyhow::Context;

use crate::cli::{self, HistoryArtifactMode, IngestArgs, RunOptions};
use crate::junit::{self, TestCase};
use crate::plan::{Inventory, InventoryTest};
use crate::select::Class;
use crate::tainted::Tainted;

pub mod handoff;
pub mod lein;
pub mod nextest;

use handoff::{Handoff, HandoffError};

/// One run of a test runner's program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: OsString,
    pub args: Vec<OsString>,
    /// Files to write before it starts, such as the runner's config: each
    /// path and its content.
    pub setup: Vec<(PathBuf, String)>,
    /// Where it is to write its JUnit.
    pub junit: PathBuf,
}

/// What a backend's listing found.
///
/// ```
/// use greenshift::run::Listed;
/// let listed = Listed::Tests(Default::default());
/// if let Listed::Tests(inventory) = &listed {
///     assert_eq!(inventory.iter().count(), 0);
/// }
/// ```
#[derive(Debug)]
pub enum Listed {
    /// The tests that would run now, in the runner's order.
    Tests(Inventory),
    /// The listing failed, with this exit status; the runner has said why
    /// on stderr.
    Failed(u8),
}

/// A test runner `greenshift run` drives.
pub trait Backend {
    /// The runner's name, as `greenshift run` takes it.
    fn name(&self) -> &'static str;

    /// List the tests that would run now. `dir` is a scratch directory
    /// for the run, removed when it ends.
    fn list(&self, dir: &Path) -> anyhow::Result<Listed>;

    /// The invocations that run exactly `tests`, the `class` group, in
    /// order: together they run every one of them, each once. With no
    /// tests, one invocation that runs none, so the runner decides what
    /// running nothing means. Each writes its JUnit to a file of its own
    /// in `dir`.
    fn invocations(
        &self,
        class: Class,
        tests: &[&InventoryTest],
        dir: &Path,
    ) -> anyhow::Result<Vec<Invocation>>;

    /// Why the run is refused, once `invocation` has run: the runner was
    /// asked for tests it cannot run, and ran none. A refused run runs no
    /// more invocations and records nothing. None by default.
    fn refused(&self, _invocation: &Invocation) -> Option<String> {
        None
    }

    /// Whether `case`, from a run's JUnit, is a result of its test, and not
    /// a note that the run left the test out. Every case by default.
    fn is_result(&self, _case: &TestCase) -> bool {
        true
    }

    /// Whether `case`, from the JUnit of a run of `group` and of none of its
    /// tests, shows that the run was of another group. Never by default: a
    /// runner can report more than the tests it was given.
    fn outside_group(&self, _case: &TestCase, _group: &[InventoryTest]) -> bool {
        false
    }
}

/// Run the whole cycle with `backend`; see the module docs.
pub fn run(backend: &dyn Backend, options: &RunOptions) -> anyhow::Result<ExitCode> {
    if let Some(refused) = refuse_occupied_delta_artifact(options) {
        return Ok(refused);
    }
    run_with_control(backend, options, &cli::TransportControl::default())
}

/// Run the whole cycle. The caller has already called
/// [`refuse_occupied_delta_artifact`], before setting up `backend`.
pub(crate) fn run_with_control(
    backend: &dyn Backend,
    options: &RunOptions,
    control: &cli::TransportControl,
) -> anyhow::Result<ExitCode> {
    if let Some(from) = &options.poor_from {
        return run_poor(backend, options, from);
    }
    if let Some(to) = &options.rich_to {
        match handoff::prepare(to) {
            Ok(()) => {}
            Err(err @ HandoffError::Occupied(_)) => {
                eprintln!("greenshift: usage error: {err}");
                return Ok(ExitCode::from(2));
            }
            Err(err) => return Err(err.into()),
        }
    }
    let mut history_unavailable = false;
    if let Some(url) = &options.history_remote {
        let phase = control.phase();
        let restored =
            crate::history::Remote::new_cancellable(url, control.token()).and_then(|remote| {
                remote.restore(&options.select.db, options.history_cache_dir.as_deref())
            });
        if phase.finish() {
            return Ok(ExitCode::from(130));
        }
        match restored {
            Ok(crate::history::RestoreOutcome::Restored(report)) => {
                cli::show_restore_report(&report);
            }
            Ok(crate::history::RestoreOutcome::Missing) => {
                history_unavailable = true;
                eprintln!("greenshift: ⚠ no durable history; running without it");
            }
            Err(err) => {
                if err.is_cancelled() {
                    return Ok(ExitCode::from(130));
                }
                if err.is_usage() {
                    eprintln!("greenshift: usage error: {err}");
                    return Ok(ExitCode::from(2));
                }
                history_unavailable = true;
                eprintln!("greenshift: ⚠ {err}");
            }
        }
    }
    let (_scratch, dir) = scratch()?;
    let tests = match backend.list(&dir)? {
        Listed::Tests(tests) => tests,
        Listed::Failed(code) => return Ok(ExitCode::from(code)),
    };
    let (history, groups) = if history_unavailable {
        (
            crate::plan::HistoryState::Error,
            crate::plan::plan(&[], &tests),
        )
    } else {
        cli::plan_groups(&options.select, &tests)?
    };
    if history == crate::plan::HistoryState::Error {
        eprintln!("greenshift: running every test as rich");
    }
    let mut invocations = Vec::new();
    for (class, group) in planned_groups(groups.rich(), groups.poor()) {
        if options.rich_to.is_none() || class == Class::Rich {
            invocations.extend(backend.invocations(class, group, &dir)?);
        }
    }
    let Some(ended) = execute_all(backend, &invocations) else {
        return Ok(ExitCode::from(2));
    };
    let junit: Vec<PathBuf> = invocations.into_iter().map(|inv| inv.junit).collect();
    if let Some(keep) = &options.junit_dir {
        keep_junit(keep, &junit);
    }
    let recorded = if tests.is_empty() {
        eprintln!("greenshift: no tests to run, so nothing to record");
        None
    } else if options.rich_to.is_none() {
        record(options, backend.name(), &junit, Part::Whole)
    } else if junit.is_empty() {
        eprintln!("greenshift: no rich tests to run, so nothing to record yet");
        None
    } else {
        record(options, backend.name(), &junit, Part::Rich)
    };
    if let Some(to) = &options.rich_to {
        let handed = handoff::reports(&junit).map(|rich_junit| Handoff {
            backend: backend.name().to_owned(),
            source: record_source(options, backend.name()).to_owned(),
            commit: given_commit(options).clone(),
            partial_run: recorded.clone(),
            rich_junit,
            rich_stopped: ended.stopped,
            rich: groups.rich().iter().map(|&test| test.clone()).collect(),
            poor: groups.poor().iter().map(|&test| test.clone()).collect(),
        });
        hand_on(handed, to);
    }
    if let Some(path) = &options.history_artifact {
        export_history_artifact(options, path, recorded);
    }
    Ok(ExitCode::from(combined(ended.codes)))
}

/// A scratch directory for the run, removed when the first value is
/// dropped, and its absolute path.
fn scratch() -> anyhow::Result<(tempfile::TempDir, PathBuf)> {
    let scratch = tempfile::Builder::new()
        .prefix("greenshift-run-")
        .tempdir()
        .context("could not create a scratch directory")?;
    let dir =
        std::path::absolute(scratch.path()).context("could not find the scratch directory")?;
    Ok((scratch, dir))
}

/// How the invocations of a job ended.
struct Ended {
    /// Their exit statuses, in order, as [`exit_code`] gives them.
    codes: Vec<u8>,
    /// Whether a signal ended one of them. Its code alone does not say so: a
    /// process can exit with 137 by itself.
    stopped: bool,
}

/// Run each invocation in order, and say how they ended, or give `None`
/// once the backend refuses the run, having said why on stderr.
fn execute_all(backend: &dyn Backend, invocations: &[Invocation]) -> Option<Ended> {
    let mut codes = Vec::new();
    let mut stopped = false;
    for invocation in invocations {
        let status = execute(invocation);
        // A process that exited has a code; one a signal ended has none.
        stopped |= status.is_some_and(|status| status.code().is_none());
        codes.push(status.map_or(1, exit_code));
        if let Some(why) = backend.refused(invocation) {
            eprintln!("greenshift: {why}; nothing was recorded");
            return None;
        }
    }
    Some(Ended { codes, stopped })
}

/// Write the plan and the rich group's results to `to`, for the poor job.
/// A failure is named on stderr and does not change the exit status: the
/// poor job finds no plan, and fails.
fn hand_on(handed: Result<Handoff, HandoffError>, to: &Path) {
    let written = handed.and_then(|handed| handed.write(to).map(|()| handed.poor.len()));
    match written {
        Ok(poor) => eprintln!(
            "greenshift: handed on {poor} poor test{} in {}",
            if poor == 1 { "" } else { "s" },
            Tainted::from(to)
        ),
        Err(err) => eprintln!("greenshift: ⚠ {err}; the poor tests cannot run from it"),
    }
}

/// `--commit`, which the command line requires with `--rich-to` and
/// `--poor-from`.
fn given_commit(options: &RunOptions) -> &crate::store::CommitId {
    options
        .commit
        .as_ref()
        .expect("--rich-to and --poor-from require --commit")
}

/// Run the poor group of the plan handed on in `from`, and record both
/// groups as one run. A plan that cannot be used is refused, exit status 2,
/// before any test runs.
fn run_poor(backend: &dyn Backend, options: &RunOptions, from: &Path) -> anyhow::Result<ExitCode> {
    let refuse = |err: &HandoffError| {
        eprintln!("greenshift: error: {err}; no test was run and nothing was recorded");
        Ok(ExitCode::from(2))
    };
    let source = record_source(options, backend.name());
    let handed = match Handoff::read(from, backend.name(), source, given_commit(options)) {
        Ok(handed) => handed,
        Err(err) => return refuse(&err),
    };
    let (_scratch, dir) = scratch()?;
    let tests = match backend.list(&dir)? {
        Listed::Tests(tests) => tests,
        Listed::Failed(code) => return Ok(ExitCode::from(code)),
    };
    if let Err(err) = handed.check_listing(from, &tests) {
        return refuse(&err);
    }
    if let Err(err) = handed.check_reports(from, backend) {
        return refuse(&err);
    }
    let mut junit = handed.unpack(&dir)?;
    let poor: Vec<&InventoryTest> = handed.poor.iter().collect();
    let invocations = if poor.is_empty() {
        eprintln!("greenshift: no poor tests to run");
        Vec::new()
    } else {
        backend.invocations(Class::Poor, &poor, &dir)?
    };
    let Some(ended) = execute_all(backend, &invocations) else {
        return Ok(ExitCode::from(2));
    };
    let ran: Vec<PathBuf> = invocations.into_iter().map(|inv| inv.junit).collect();
    if let Some(keep) = &options.junit_dir {
        keep_junit(keep, &ran);
    }
    junit.extend(ran);
    let recorded = if tests.is_empty() {
        eprintln!("greenshift: no tests to run, so nothing to record");
        None
    } else {
        // Asked first, so that it says what is missing whatever else is wrong.
        let lacking = lacks_results(backend, &handed, &junit);
        let part = Part::Both {
            partial_run: handed.partial_run.as_deref(),
            incomplete: lacking || handed.rich_stopped || ended.stopped,
        };
        record(options, backend.name(), &junit, part)
    };
    if let Some(path) = &options.history_artifact {
        export_history_artifact(options, path, recorded);
    }
    Ok(ExitCode::from(combined(ended.codes)))
}

/// Whether a test planned in `handed` has no result in the files `junit`
/// that exist, having said on stderr how many have none. A file that cannot
/// be read is left for [`record`] to name.
fn lacks_results(backend: &dyn Backend, handed: &Handoff, junit: &[PathBuf]) -> bool {
    let cases: Vec<TestCase> = junit
        .iter()
        .filter_map(|file| junit::parse_file(file).ok())
        .flat_map(junit::Report::into_cases)
        .filter(|case| backend.is_result(case))
        .collect();
    let without = handed.without_result(&cases);
    let Some(first) = without.first() else {
        return false;
    };
    let (noun, verb) = if without.len() == 1 {
        ("test", "has")
    } else {
        ("tests", "have")
    };
    eprintln!(
        "greenshift: {} planned {noun} {verb} no result (first: {} {}), so the run is partial",
        without.len(),
        first.suite(),
        first.name()
    );
    true
}

/// The groups to run, in order: rich, then poor, each only if it has a
/// test, or rich alone, empty, when neither has one.
///
/// ```
/// let mut groups = greenshift::run::planned_groups(&[], &[]);
/// assert_eq!(groups.len(), 1);
/// assert_eq!(groups.next_back().unwrap().0, greenshift::select::Class::Rich);
/// assert!(groups.next().is_none());
/// ```
pub fn planned_groups<'g, 't>(
    rich: &'g [&'t InventoryTest],
    poor: &'g [&'t InventoryTest],
) -> impl DoubleEndedIterator<Item = (Class, &'g [&'t InventoryTest])> + ExactSizeIterator {
    let mut groups = [(Class::Rich, rich), (Class::Poor, poor)];
    if rich.is_empty() && !poor.is_empty() {
        groups.swap(0, 1);
    }
    let count = if !rich.is_empty() && !poor.is_empty() {
        2
    } else {
        1
    };
    groups.into_iter().take(count)
}

/// Write the invocation's setup files and run it, its output going to
/// greenshift's own, and return how it ended. One that cannot start
/// is named on stderr, and is `None`.
fn execute(invocation: &Invocation) -> Option<ExitStatus> {
    let started = (|| -> anyhow::Result<ExitStatus> {
        for (path, content) in &invocation.setup {
            std::fs::write(path, content).with_context(|| Tainted::from(path.as_path()))?;
        }
        std::process::Command::new(&invocation.program)
            .env_remove("GREENSHIFT_HISTORY_TOKEN")
            .args(&invocation.args)
            .status()
            .with_context(|| {
                format!(
                    "could not run {}",
                    Tainted::from(Path::new(&invocation.program))
                )
            })
    })();
    match started {
        Ok(status) => Some(status),
        Err(err) => {
            cli::show_error(&err);
            None
        }
    }
}

/// A finished process's exit status as greenshift exits with it: its
/// code, or for one a signal ended, 128 plus the signal, as a shell
/// gives it.
pub fn exit_code(status: ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return u8::try_from(code).unwrap_or(1);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return u8::try_from(128 + signal).unwrap_or(1);
        }
    }
    1
}

/// The exit status of a run of several invocations, `codes` in the order
/// they ran: the first that is not 0, or 0 when all are.
pub fn combined(codes: impl IntoIterator<Item = u8>) -> u8 {
    codes.into_iter().find(|&code| code != 0).unwrap_or(0)
}

/// Copy each of the `junit` files that exists into `dir`, creating it,
/// under the file's own name, and say on stderr how many were kept. Any
/// error is named on stderr and does not change the exit status: the
/// tests have run, and the run is still recorded.
fn keep_junit(dir: &Path, junit: &[PathBuf]) {
    if let Err(err) = std::fs::create_dir_all(dir) {
        eprintln!(
            "greenshift: ⚠ could not create {} ({err}); no JUnit kept",
            Tainted::from(dir)
        );
        return;
    }
    let mut kept = 0;
    for file in junit.iter().filter(|file| file.exists()) {
        let Some(name) = file.file_name() else {
            continue;
        };
        let to = dir.join(name);
        match std::fs::copy(file, &to) {
            Ok(_) => kept += 1,
            Err(err) => eprintln!(
                "greenshift: ⚠ could not keep JUnit at {} ({err})",
                Tainted::from(to.as_path())
            ),
        }
    }
    eprintln!(
        "greenshift: kept {kept} JUnit file{} in {}",
        if kept == 1 { "" } else { "s" },
        Tainted::from(dir)
    );
}

/// What the JUnit files to record hold of the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part<'a> {
    /// Both groups, run by this process.
    Whole,
    /// The rich group alone: a partial run.
    Rich,
    /// Both groups, the rich one run by another job.
    Both {
        /// The partial run that job recorded, which this one replaces.
        partial_run: Option<&'a str>,
        /// A signal ended an invocation, or a planned test has no result: a
        /// partial run.
        incomplete: bool,
    },
}

/// Record this execution's existing JUnit files as one distinct run:
/// with some missing, or `part` not the whole plan, as a partial run; with
/// none, not at all. The branch
/// or tag is `--branch` or `--tag`, or as `ingest` finds it in the CI
/// environment. Any error is named on stderr and does not change the
/// exit status: the tests have run.
fn record(
    options: &RunOptions,
    backend: &str,
    junit: &[PathBuf],
    part: Part<'_>,
) -> Option<String> {
    let mut files = Vec::new();
    for file in junit {
        if file.exists() {
            files.push(file.clone());
        } else {
            eprintln!("greenshift: no JUnit at {}", Tainted::from(file.as_path()));
        }
    }
    if files.is_empty() {
        eprintln!("greenshift: no JUnit to record");
        return None;
    }
    let missing = files.len() < junit.len();
    if missing {
        eprintln!(
            "greenshift: recording {} of {} JUnit files, as a partial run",
            files.len(),
            junit.len()
        );
    }
    let args = IngestArgs {
        files,
        db: options.select.db.clone(),
        commit: options.commit.clone(),
        source: record_source(options, backend).to_owned(),
        partial: missing
            || matches!(
                part,
                Part::Rich
                    | Part::Both {
                        incomplete: true,
                        ..
                    }
            ),
        branch: options.branch.clone(),
        tag: options.tag.clone(),
    };
    let recorded = match part {
        Part::Both {
            partial_run: Some(history_id),
            ..
        } => cli::complete_execution(&args, history_id),
        _ => cli::record_execution(&args),
    };
    match recorded {
        Ok(history_id) => Some(history_id),
        Err(err) => {
            cli::show_error(&err);
            None
        }
    }
}

/// In delta mode, refuse to start when anything is already at the artifact
/// path (a file, a directory, a symlink, even a dangling one), with a usage
/// error naming it. Greenshift never removes or replaces what is there, so
/// a fresh workspace runs and a reused one fails loudly instead of losing a
/// file. Returns the exit code to stop with, or `None` to go on. Each run
/// calls it first, before anything that can fail, backend setup included.
pub(crate) fn refuse_occupied_delta_artifact(options: &RunOptions) -> Option<ExitCode> {
    let path = options.history_artifact.as_deref()?;
    if options.history_artifact_mode != HistoryArtifactMode::Delta {
        return None;
    }
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!(
                "greenshift: usage error: could not check the delta history artifact path {}: {error}",
                Tainted::from(path)
            );
            Some(ExitCode::from(2))
        }
        Ok(_) => {
            eprintln!(
                "greenshift: usage error: the delta history artifact path {} is already occupied; \
                 remove it or choose another path",
                Tainted::from(path)
            );
            Some(ExitCode::from(2))
        }
    }
}

/// Write the history artifact `--history-artifact-mode` asks for: the whole
/// store, or only the run `recorded` names. A failure is a warning; the run's
/// exit status stands. A delta is written only to a path that is still free,
/// so never over the store, and never at the path of one of its sidecars.
fn export_history_artifact(options: &RunOptions, path: &Path, recorded: Option<String>) {
    use crate::history::snapshot;
    let db = &options.select.db;
    let exported = match (options.history_artifact_mode, recorded) {
        (HistoryArtifactMode::Full, _) => snapshot::snapshot(db, path),
        (HistoryArtifactMode::Delta, _) if names_a_store_sidecar(path, db) => {
            eprintln!(
                "greenshift: ⚠ the history artifact {} is a sidecar path of the history store, so no delta history artifact",
                Tainted::from(path)
            );
            Ok(())
        }
        (HistoryArtifactMode::Delta, Some(history_id)) => {
            snapshot::snapshot_run(db, &history_id, path)
        }
        (HistoryArtifactMode::Delta, None) => {
            eprintln!("greenshift: ⚠ no run was recorded, so no delta history artifact");
            Ok(())
        }
    };
    if let Err(err) = exported {
        eprintln!("greenshift: ⚠ could not export history artifact: {err}");
    }
}

/// Whether `path` is where SQLite keeps one of the store's sidecar files
/// (`-journal`, `-wal`, `-shm`), beside the file `db` resolves to. These
/// rarely exist between runs, so the occupied-path refusal does not see
/// them, yet a delta written there would later be opened as part of the
/// store's live state.
fn names_a_store_sidecar(path: &Path, db: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (Ok(db), Ok(directory)) = (std::fs::canonicalize(db), std::fs::canonicalize(directory))
    else {
        return false;
    };
    let path = directory.join(name);
    crate::history::snapshot::SIDECAR_SUFFIXES
        .iter()
        .any(|suffix| {
            let mut sidecar = db.as_os_str().to_os_string();
            sidecar.push(suffix);
            path == Path::new(&sidecar)
        })
}

/// The source the run is recorded as from: the one `--source` names,
/// which is the backend's name unless given.
pub fn record_source<'a>(options: &'a RunOptions, backend: &'a str) -> &'a str {
    options
        .select
        .source
        .last()
        .map(String::as_str)
        .unwrap_or(backend)
}

#[cfg(test)]
mod tests;
