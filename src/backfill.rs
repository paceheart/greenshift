//! Backfilling history from CI runs that predate greenshift: what
//! `greenshift backfill` reads and writes.
//!
//! Every run the forge still lists is read, as far back as it keeps them;
//! nothing shortens that, as greenshift does better with more history.
//! Nothing is re-run: the results are what each run left behind. For each
//! completed run, in the order the runs were created:
//!
//! 1. its artifacts, for JUnit XML files in them, read as `ingest` reads
//!    them; and if they hold no test,
//! 2. each job's log, for a test runner's output ([`log`]).
//!
//! A run with verdicts is recorded as one history run, with source
//! [`SOURCE`], its commit and branch, and as `files` the jobs or artifact
//! files its verdicts came from. It is partial when it does not name the
//! whole suite: a clojure.test log names only failing tests, and an
//! unreadable log or artifact file leaves its tests out. An unreadable log
//! is named, and never counted as green: none of its tests is recorded.
//!
//! The run is keyed by the forge run's identity (on GitHub, its id and
//! attempt), recorded as its one report membership, so backfilling again,
//! or after the runs went through `history publish` and `restore`,
//! records it once.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::junit::{self, JunitError, TestCase};
use crate::report_key::{ReportKey, ReportKeySet};
use crate::store::{ImportAcknowledgement, NewRun, Store};
use crate::tainted::Tainted;

pub mod forge;
pub mod github;
pub mod log;
pub mod zip;

use forge::{Fetched, Forge, Run};

/// The source backfilled runs are recorded with, for select to weigh or
/// leave out.
pub const SOURCE: &str = "backfill";

/// The prefix of the bytes a backfilled run's key is the digest of, so it
/// never equals the key of a report file's bytes.
const KEY_PREFIX: &[u8] = b"greenshift-backfill-v1\0";

/// Why a run was not recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Skip {
    /// It was still running when listed.
    NotCompleted,
    /// The store already holds it.
    AlreadyRecorded,
    /// Its every log or artifact file with test output was unreadable.
    Unreadable,
    /// Its test output named no test: a green clojure.test run.
    NoneNamed,
    /// Its logs and artifacts are gone.
    Expired,
    /// Nothing it left behind holds test output.
    NoTestOutput,
}

impl Skip {
    /// Why, as `backfill` says it.
    pub fn describe(self) -> &'static str {
        match self {
            Skip::NotCompleted => "not completed",
            Skip::AlreadyRecorded => "already recorded",
            Skip::Unreadable => "every test log was unreadable",
            Skip::NoneNamed => {
                "no test named: clojure.test names only failing tests, and none failed"
            }
            Skip::Expired => "logs and artifacts expired",
            Skip::NoTestOutput => "no test output",
        }
    }
}

/// What a backfill found and did.
#[derive(Debug, Default)]
pub struct Summary {
    /// Runs the forge listed.
    pub found: usize,
    /// Runs read with verdicts to record.
    pub read: usize,
    /// Runs recorded (none in a dry run).
    pub recorded: usize,
    /// Runs not recorded, by why.
    pub skipped: BTreeMap<Skip, usize>,
}

impl Summary {
    fn skip(&mut self, why: Skip) {
        *self.skipped.entry(why).or_default() += 1;
    }

    /// Runs not recorded, for whatever reason.
    pub fn skipped_total(&self) -> usize {
        self.skipped.values().sum()
    }
}

/// What [`backfill`] tells its caller as it goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event<'a> {
    /// A log or artifact file with test output could not be read, named
    /// by run and job or artifact; none of its tests is recorded.
    Unreadable(&'a str),
    /// `done` of the `total` runs listed have been gone through.
    Progress { done: usize, total: usize },
}

/// How many runs go by between [`Event::Progress`] events.
pub const PROGRESS_EVERY: usize = 50;

/// A run's verdicts, ready to record.
struct Verdicts {
    cases: Vec<TestCase>,
    files: Vec<PathBuf>,
    partial: bool,
}

/// Backfill from `forge` into `store`, writing only when `write` (a dry
/// run passes false, and the store, if there is one, read only, to count
/// runs already recorded). `tell` hears each [`Event`] as it happens.
pub fn backfill(
    forge: &dyn Forge,
    mut store: Option<&mut Store>,
    write: bool,
    mut tell: impl FnMut(Event<'_>),
) -> anyhow::Result<Summary> {
    let mut runs = forge.runs()?;
    runs.sort_by(|a, b| (&a.created_at, a.id, a.attempt).cmp(&(&b.created_at, b.id, b.attempt)));
    // A listing read page by page can show a run twice, when runs created
    // while it is read push it onto the next page; it is one run.
    runs.dedup_by(|a, b| (a.id, a.attempt) == (b.id, b.attempt));
    let mut summary = Summary::default();
    let total = runs.len();
    for run in &runs {
        if summary.found != 0 && summary.found % PROGRESS_EVERY == 0 {
            tell(Event::Progress {
                done: summary.found,
                total,
            });
        }
        summary.found += 1;
        if !run.completed {
            summary.skip(Skip::NotCompleted);
            continue;
        }
        let mut identity = KEY_PREFIX.to_vec();
        identity.extend_from_slice(forge.run_identity(run).as_bytes());
        let key = ReportKey::from_bytes(run.commit.as_ref(), &identity);
        if let Some(store) = store.as_deref() {
            if store.has_report(&key)? {
                summary.skip(Skip::AlreadyRecorded);
                continue;
            }
        }
        let verdicts = match read_run(forge, run, &mut tell)? {
            Ok(verdicts) => verdicts,
            Err(why) => {
                summary.skip(why);
                continue;
            }
        };
        summary.read += 1;
        let Some(store) = store.as_deref_mut().filter(|_| write) else {
            continue;
        };
        let new_run = NewRun {
            commit: run.commit.as_ref(),
            source: SOURCE,
            files: &verdicts.files,
            partial: verdicts.partial,
            branch: run.branch.as_deref(),
            tag: None,
            ci_run: None,
        };
        match store.record_import(&new_run, &ReportKeySet::new([key])?, &verdicts.cases)? {
            ImportAcknowledgement::Recorded(_) => summary.recorded += 1,
            ImportAcknowledgement::AlreadyPresent { .. } => {
                summary.read -= 1;
                summary.skip(Skip::AlreadyRecorded);
            }
        }
    }
    Ok(summary)
}

/// The run's verdicts, from its artifacts' JUnit if they hold any test,
/// else from its jobs' logs; or why it has none.
fn read_run(
    forge: &dyn Forge,
    run: &Run,
    tell: &mut impl FnMut(Event<'_>),
) -> anyhow::Result<Result<Verdicts, Skip>> {
    let name = format!("run {} attempt {}", run.id, run.attempt);
    let mut any_unreadable = false;
    let mut any_output = false;
    let mut any_gone = false;

    let mut junit = Verdicts {
        cases: Vec::new(),
        files: Vec::new(),
        partial: false,
    };
    for artifact in forge.artifacts(run)? {
        if artifact.expired {
            any_gone = true;
            continue;
        }
        let archive = match forge.artifact_archive(&artifact)? {
            Fetched::Got(archive) => archive,
            Fetched::Gone => {
                any_gone = true;
                continue;
            }
        };
        let entries = match zip::entries(&archive) {
            Ok(entries) => entries,
            Err(error) => {
                any_unreadable = true;
                junit.partial = true;
                tell(Event::Unreadable(&format!(
                    "{name}, artifact \"{}\": {error}",
                    artifact.name
                )));
                continue;
            }
        };
        for entry in entries {
            if !entry.name.to_ascii_lowercase().ends_with(".xml") {
                continue;
            }
            let parsed = std::str::from_utf8(&entry.bytes)
                .map_err(|_| JunitError::NotUtf8)
                .and_then(junit::parse_str);
            match parsed {
                Ok(report) => {
                    any_output = true;
                    junit.cases.extend(report.into_cases());
                    junit.files.push(PathBuf::from(format!(
                        "artifact {} {}/{}",
                        artifact.id,
                        artifact.name.as_raw(),
                        entry.name
                    )));
                }
                // XML that is not JUnit (coverage, say) is no test output.
                Err(JunitError::WrongRoot(_) | JunitError::Empty) => {}
                Err(error) => {
                    any_unreadable = true;
                    junit.partial = true;
                    tell(Event::Unreadable(&format!(
                        "{name}, artifact \"{}\", file \"{}\": {error}",
                        artifact.name,
                        Tainted::raw(entry.name)
                    )));
                }
            }
        }
    }
    if !junit.cases.is_empty() {
        return Ok(Ok(junit));
    }

    let mut logs = Verdicts {
        cases: Vec::new(),
        files: Vec::new(),
        partial: false,
    };
    for job in forge.jobs(run)? {
        let bytes = match forge.job_log(&job)? {
            Fetched::Got(bytes) => bytes,
            Fetched::Gone => {
                any_gone = true;
                continue;
            }
        };
        match log::read(&bytes) {
            log::Reading::NoTests => {}
            log::Reading::Read { cases, complete } => {
                any_output = true;
                logs.partial |= !complete;
                logs.cases.extend(cases);
                logs.files.push(PathBuf::from(&job.url));
            }
            log::Reading::Unreadable(why) => {
                any_unreadable = true;
                logs.partial = true;
                tell(Event::Unreadable(&format!(
                    "{name}, job \"{}\": {}",
                    job.name,
                    Tainted::raw(why)
                )));
            }
        }
    }
    Ok(if !logs.cases.is_empty() {
        Ok(logs)
    } else if any_unreadable {
        Err(Skip::Unreadable)
    } else if any_output {
        Err(Skip::NoneNamed)
    } else if any_gone {
        Err(Skip::Expired)
    } else {
        Err(Skip::NoTestOutput)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use forge::{Artifact, ForgeError, Job};

    /// A forge listing `runs`, none of which left anything behind.
    struct Listed(Vec<Run>);

    impl Forge for Listed {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(self.0.clone())
        }
        fn jobs(&self, _: &Run) -> Result<Vec<Job>, ForgeError> {
            Ok(Vec::new())
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(Vec::new())
        }
        fn job_log(&self, _: &Job) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Gone)
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Gone)
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "listed".to_owned()
        }
    }

    fn run(id: u64, attempt: u64) -> Run {
        Run {
            id,
            attempt,
            workflow: Tainted::raw("test"),
            commit: None,
            branch: None,
            completed: true,
            created_at: format!("2026-10-0{id}T00:00:00Z"),
        }
    }

    #[test]
    fn test_backfill_run_listed_twice_is_found_once() {
        // Run 2 listed on two pages; run 3 at two attempts, which are two runs.
        let forge = Listed(vec![run(3, 2), run(2, 1), run(2, 1), run(3, 1), run(1, 1)]);
        let summary = backfill(&forge, None, false, |_| {}).unwrap();
        assert_eq!(summary.found, 4);
        assert_eq!(summary.skipped.get(&Skip::NoTestOutput), Some(&4));
    }
}
