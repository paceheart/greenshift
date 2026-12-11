//! Backfilling history from CI runs that predate greenshift: what
//! `greenshift backfill` reads and writes.
//!
//! Every run the forge still lists is read, as far back as it keeps them;
//! nothing shortens that, as greenshift does better with more history.
//! Nothing is re-run: the results are what each run left behind. Only a
//! run a push started is read: history takes only pushed runs, as
//! `history publish` does, so a pull request's, a schedule's, a manual
//! dispatch's or any other event's run is not. For each completed pushed
//! run, in the order the runs were created:
//!
//! 1. its artifacts, for JUnit XML files in them, read as `ingest` reads
//!    them; and if they hold no test,
//! 2. its artifacts' `.log` and `.txt` files ([`LOG_FILES`]), unpacked
//!    only then, for a test runner's output, read as a job's log is
//!    ([`log`]): a suite run in shards may keep each shard's log there,
//!    naming the failing tests its job's log only sums up; and if they
//!    hold no test,
//! 3. each job's log, for a test runner's output ([`log`]).
//!
//! An artifact the forge lists as larger than [`zip::MAX_WANTED`] bytes is
//! not downloaded, as archives are read whole into memory: it is named and
//! counted unreadable, as an archive over that cap would be.
//!
//! A run with verdicts is recorded as one history run, with source
//! [`SOURCE`], its commit, its branch or tag, and as `files` the jobs or
//! artifact files its verdicts came from. It is partial when it does not
//! name the whole suite: a clojure.test log names only failing tests, and
//! an unreadable log or artifact file leaves its tests out, as does a job
//! log gone among readable ones (a job skipped never ran, keeps no log
//! and is not listed), or an artifact holding logs that comes back gone
//! when downloaded again for them. A run read from its artifacts' JUnit
//! has its jobs' logs read too, only for this, none of them recorded or
//! named: it is partial when one names a test the JUnit does not (a job
//! with only a log), or is gone, cut off or unreadable, or when an
//! artifact listed, not as expired, is gone when downloaded. One listed as
//! expired does not by itself make the run partial: it went as its
//! retention says, and the jobs' logs say whether the JUnit is whole, as
//! far as they name tests (a green clojure.test log names none).
//! Any other unreadable log is named, and never
//! counted as green: none of its tests is recorded.
//! A log that stops before its runner's summary in a run the forge lists
//! as cancelled (a newer push superseded it, say) is not named: the run
//! stopped it, and none of its tests is recorded either. A cancelled run
//! with no verdicts from its other logs or artifacts is skipped as
//! cancelled.
//! An artifact over the cap makes a run partial only when nothing else in
//! it gives verdicts, and then the run is not recorded at all; with
//! verdicts from its other artifacts or logs, which say what ran, the run
//! is as partial as they make it.
//!
//! It is recorded as started when its CI run attempt started (on GitHub,
//! `run_started_at`, or `created_at` where a listing gives none), so
//! history orders it among the runs of its time rather than as the newest.
//!
//! The run is keyed by the forge run's identity (on GitHub, its id and
//! attempt), recorded as its one report membership, so backfilling again,
//! or after the runs went through `history publish` and `restore`,
//! records it once. A forge whose listing gives no attempt (Forgejo) is
//! asked a run's attempt only when the run is read, one run at a time
//! (a run again since it was listed is read once that attempt finishes),
//! and not for a run the store holds at some attempt that started when
//! the run listed did, by the forge's own clock: a re-run starts anew. A
//! run listed with no start of its own is not taken as started when it
//! was created for this: a re-run not yet started would read the same.
//!
//! A run read and skipped for good (it was cancelled before its tests
//! finished, its output named no test or showed none ran, it left no test
//! output, its logs and artifacts expired, or it gave no verdicts and a
//! log or artifact file with test output was unreadable)
//! is noted in the store by the same identity, with [`READER`], and a
//! later backfill skips it for that reason without fetching its jobs,
//! logs or artifacts (a forge that lists no attempts is still asked the
//! run's latest attempt, which its identity names), so a repository whose
//! runs take more than one rate limit window to read is read across
//! several backfills. A run noted with readers at another version is read
//! again, as they may read it. A run that would be skipped for good, for
//! any of those reasons, while an artifact the forge listed, not as
//! expired, came back gone is skipped as [`Skip::Unsettled`] instead and
//! not noted: the next backfill reads it again, as the forge may give that
//! artifact then.
//!
//! Nor is a run recorded that greenshift already recorded natively, by
//! `ingest` or `run` inside it:
//!
//! - A native run recorded inside GitHub Actions keeps the digest of its
//!   run attempt's identity ([`ci_run`]) as its CI run, so a forge run
//!   with a native run under its own identity, or an earlier attempt's,
//!   is skipped: a later attempt lists the jobs it did not re-run as its
//!   own, so it may hold that native run's results again. An attempt that
//!   re-ran the tests recorded them natively under its own identity.
//! - A native run with no CI run (recorded before native runs kept it, or
//!   outside Actions) cannot be matched to a forge run. While the store
//!   holds one, backfill records only the forge runs that finished
//!   (last changed, on GitHub `updated_at`) before the store's oldest run
//!   from any source but [`SOURCE`] was recorded (its `ingested_at`), both
//!   to the second, UTC. A run that ended later may have recorded that
//!   native run itself, or one after it. A run whose times cannot be read
//!   is not recorded then either.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::junit::{self, JunitError, TestCase};
use crate::report_key::{ReportKey, ReportKeySet};
use crate::store::{ImportAcknowledgement, NewRun, Store};
use crate::tainted::Tainted;

pub mod forge;
pub mod forgejo;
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

/// The version of what backfill reads a run with: its log readers, the
/// JUnit it takes, the artifact files it reads ([`JUNIT_FILES`] and
/// [`LOG_FILES`]), and the archives it unpacks ([`zip`]: the formats it
/// reads, and its caps, [`zip::MAX_WANTED`] among them, which also bounds
/// the size the forge may list for an artifact it downloads). A change
/// that could read a run an earlier version skipped for good, an
/// unreadable one included, raises it, so those runs are read again.
pub const READER: i64 = 2;

/// The endings, in any case, of the names of the artifact files backfill
/// unpacks first, for JUnit XML. The README's Backfill section names them.
pub const JUNIT_FILES: [&str; 1] = [".xml"];

/// The endings, in any case, of the names of the artifact files backfill
/// unpacks, for test runners' logs, only when the run's artifacts hold no
/// JUnit test. Any file named neither so nor as [`JUNIT_FILES`] is passed
/// over unread (see [`zip::entries`]). The README's Backfill section names
/// them.
pub const LOG_FILES: [&str; 2] = [".log", ".txt"];

/// Whether `name` ends, in any case, in one of `endings`.
fn named(name: &str, endings: &[&str]) -> bool {
    let name = name.to_ascii_lowercase();
    endings.iter().any(|ending| name.ends_with(ending))
}

/// Why a run was not recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Skip {
    /// It was still running when listed.
    NotCompleted,
    /// No push started it: history takes only pushed runs, as `history
    /// publish` does.
    NotPushed,
    /// The forge deleted it after listing it.
    Deleted,
    /// The store already holds it.
    AlreadyRecorded,
    /// The store holds a native run recorded inside it.
    RecordedNatively,
    /// It did not finish before the store's oldest native run, while some
    /// native run has no CI run to match it by.
    NotBeforeNative,
    /// Its every log or artifact file with test output was unreadable.
    Unreadable,
    /// It gave no verdicts, and an artifact the forge listed, not as
    /// expired, came back gone: not noted, as the next backfill may find
    /// it.
    Unsettled,
    /// It was cancelled before its tests finished: its logs with test
    /// output stop before their runner's summary.
    Cancelled,
    /// Its test output named no test: a green clojure.test run.
    NoneNamed,
    /// Its test output, naming every test that ran, shows none ran.
    NoneRan,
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
            Skip::NotPushed => "not a push: history takes only pushed runs",
            Skip::Deleted => "deleted since it was listed",
            Skip::AlreadyRecorded => "already recorded",
            Skip::RecordedNatively => "already recorded natively",
            Skip::NotBeforeNative => {
                "not finished before the oldest native run, which has no CI run id"
            }
            Skip::Unreadable => "every log or artifact file with test output was unreadable",
            Skip::Unsettled => {
                "no verdicts, and an artifact the forge listed came back gone: read again next backfill"
            }
            Skip::Cancelled => "cancelled before its tests finished",
            Skip::NoneNamed => {
                "no test named: clojure.test names only failing tests, and none failed"
            }
            Skip::NoneRan => "its test output shows no test ran",
            Skip::Expired => "logs and artifacts expired",
            Skip::NoTestOutput => "no test output",
        }
    }

    /// What the store notes, for a run skipped for good after reading it,
    /// unreadable ones included, and `None` for any other skip: one
    /// decided before reading, which costs nothing to decide again, or
    /// [`Skip::Unsettled`], which the next backfill reads again on purpose.
    fn noted(self) -> Option<&'static str> {
        match self {
            Skip::Unreadable => Some("unreadable"),
            Skip::Cancelled => Some("cancelled"),
            Skip::NoneNamed => Some("none-named"),
            Skip::NoneRan => Some("none-ran"),
            Skip::Expired => Some("expired"),
            Skip::NoTestOutput => Some("no-test-output"),
            _ => None,
        }
    }

    /// The skip the store noted as `noted`, if this greenshift knows it.
    fn from_noted(noted: &str) -> Option<Skip> {
        [
            Skip::Unreadable,
            Skip::Cancelled,
            Skip::NoneNamed,
            Skip::NoneRan,
            Skip::Expired,
            Skip::NoTestOutput,
        ]
        .into_iter()
        .find(|skip| skip.noted() == Some(noted))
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
    // While a native run has no CI run, runs are recorded only up to the
    // oldest native run.
    let cut = match store.as_deref() {
        Some(store) => store.oldest_run_if_any_lacks_ci_run(SOURCE)?,
        None => None,
    };
    let mut summary = Summary::default();
    let total = runs.len();
    for listed in &runs {
        if summary.found != 0 && summary.found % PROGRESS_EVERY == 0 {
            tell(Event::Progress {
                done: summary.found,
                total,
            });
        }
        summary.found += 1;
        if !listed.completed {
            summary.skip(Skip::NotCompleted);
            continue;
        }
        if !listed.pushed {
            summary.skip(Skip::NotPushed);
            continue;
        }
        // A forge that lists no attempts is asked a run's only when the
        // store cannot say it is recorded: one run asked at a time, so a
        // refusal stops backfill with the runs before it recorded.
        let asked;
        let run = if forge.lists_attempts() {
            listed
        } else {
            if let Some(why) = match store.as_deref() {
                Some(store) => recorded_at_some_attempt(forge, store, listed)?,
                None => None,
            } {
                summary.skip(why);
                continue;
            }
            let Some(latest) = forge.latest_attempt(listed)? else {
                summary.skip(Skip::Deleted);
                continue;
            };
            // Run again since it was listed, and not finished yet: read
            // once it has, not now, or its unfinished results would be
            // recorded as that attempt's for good.
            if !latest.completed {
                summary.skip(Skip::NotCompleted);
                continue;
            }
            asked = latest;
            &asked
        };
        let key = ReportKey::from_bytes(run.commit.as_ref(), &keyed(&forge.run_identity(run)));
        if let Some(store) = store.as_deref() {
            if store.has_report(&key)? {
                summary.skip(Skip::AlreadyRecorded);
                continue;
            }
            if recorded_natively(forge, store, run)? {
                summary.skip(Skip::RecordedNatively);
                continue;
            }
        }
        if let Some(cut) = &cut {
            if !finished_before(run, cut) {
                summary.skip(Skip::NotBeforeNative);
                continue;
            }
        }
        if let Some(store) = store.as_deref() {
            let noted = store.backfill_skip(key.digest(), READER)?;
            if let Some(why) = noted.as_deref().and_then(Skip::from_noted) {
                summary.skip(why);
                continue;
            }
        }
        let verdicts = match read_run(forge, run, &mut tell)? {
            Ok(verdicts) => verdicts,
            Err(why) => {
                summary.skip(why);
                if let (Some(noted), Some(store)) =
                    (why.noted(), store.as_deref_mut().filter(|_| write))
                {
                    store.record_backfill_skip(key.digest(), READER, noted)?;
                }
                continue;
            }
        };
        summary.read += 1;
        let Some(store) = store.as_deref_mut().filter(|_| write) else {
            continue;
        };
        // When its CI run started, so history orders it among the runs of
        // its time, not as the newest. Only a time the forge gives in some
        // other form than UTC RFC 3339 (GitHub gives none) falls back to
        // the time it is recorded.
        let started_at = started_at(run);
        let new_run = NewRun {
            commit: run.commit.as_ref(),
            source: SOURCE,
            files: &verdicts.files,
            partial: verdicts.partial,
            branch: run.branch.as_deref(),
            tag: run.tag.as_deref(),
            ci_run: None,
            started_at: started_at.as_deref(),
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

/// The most attempts at one run a forge makes: GitHub re-runs a run at
/// most 50 times.
const MAX_ATTEMPTS: u64 = 50;

/// Whether the store holds a native run recorded in `run`'s attempt or
/// an earlier one. A later attempt lists the jobs it did not re-run as
/// its own, logs and all, so one that re-ran only another job (a publish
/// that lost its race, say) holds the native run's results again.
fn recorded_natively(forge: &dyn Forge, store: &Store, run: &Run) -> anyhow::Result<bool> {
    let first = run
        .attempt
        .saturating_sub(MAX_ATTEMPTS)
        .max(1)
        .min(run.attempt);
    for attempt in first..=run.attempt {
        let identity = forge.run_identity(&Run {
            attempt,
            ..run.clone()
        });
        if store.has_ci_run(&ci_run(&identity))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// For a run listed with no attempt, why the store says it is not read,
/// if it does. A run backfilled at some attempt is at that attempt still
/// when it started when that attempt did, by the forge's own clock: a
/// re-run starts anew (Forgejo sets a run's start again when a re-run's
/// first job starts), so no clock here is compared with the forge's. A
/// run listed with no start of its own is recorded as started when it was
/// created, the same reading a re-run not yet started gives too (Forgejo
/// resets only the start, not the creation time), so it is not matched by
/// that: only a start the forge gave this attempt is. A start the forge
/// gave in the second the run was created is one it gave.
/// A native run recorded in any attempt at it was recorded in its attempt
/// or an earlier one, as attempts only grow.
fn recorded_at_some_attempt(
    forge: &dyn Forge,
    store: &Store,
    run: &Run,
) -> anyhow::Result<Option<Skip>> {
    let identity = |attempt| {
        forge.run_identity(&Run {
            attempt,
            ..run.clone()
        })
    };
    if let Some(started) = store_time(&run.started_at) {
        for attempt in 1..=MAX_ATTEMPTS {
            let key = ReportKey::from_bytes(run.commit.as_ref(), &keyed(&identity(attempt)));
            if store.report_started_at(&key)?.as_deref() == Some(started.as_str()) {
                return Ok(Some(Skip::AlreadyRecorded));
            }
        }
    }
    for attempt in 1..=MAX_ATTEMPTS {
        if store.has_ci_run(&ci_run(&identity(attempt)))? {
            return Ok(Some(Skip::RecordedNatively));
        }
    }
    Ok(None)
}

/// The bytes a run attempt with forge identity `identity` is keyed by.
fn keyed(identity: &str) -> Vec<u8> {
    let mut bytes = KEY_PREFIX.to_vec();
    bytes.extend_from_slice(identity.as_bytes());
    bytes
}

/// The digest a native run recorded inside the CI run attempt with forge
/// identity `identity` keeps as its CI run: the digest of the key backfill
/// records that run attempt by, so backfill finds it whatever commit
/// either names.
pub fn ci_run(identity: &str) -> String {
    ReportKey::from_bytes(None, &keyed(identity))
        .digest()
        .to_owned()
}

/// When `run`'s attempt started, as it is recorded: its start, or, when
/// the forge gives none, when it was created; `None` when neither is a
/// time [`store_time`] reads (the run is then recorded as started when it
/// is recorded).
fn started_at(run: &Run) -> Option<String> {
    store_time(&run.started_at).or_else(|| store_time(&run.created_at))
}

/// An RFC 3339 time in UTC, as the store writes its times:
/// `YYYY-MM-DDTHH:MM:SS.sssZ`, the fraction cut to milliseconds; `None`
/// for anything [`utc_second`] does not read.
fn store_time(time: &str) -> Option<String> {
    let second = utc_second(time)?;
    let fraction = time[second.len()..].strip_prefix('.').map_or("", |rest| {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        &rest[..digits.min(3)]
    });
    Some(format!("{second}.{fraction:0<3}Z"))
}

/// Whether `run` finished (last changed; when the forge gives no such
/// time, was created) before `cut`, `YYYY-MM-DDTHH:MM:SS` UTC, to the
/// second. A time that cannot be read is not before.
fn finished_before(run: &Run, cut: &str) -> bool {
    let end = if run.updated_at.is_empty() {
        &run.created_at
    } else {
        &run.updated_at
    };
    utc_second(end).is_some_and(|end| end < cut)
}

/// An RFC 3339 time in UTC (`Z` or `+00:00`, with or without a fraction)
/// to the second, as `YYYY-MM-DDTHH:MM:SS`; `None` for anything else.
fn utc_second(time: &str) -> Option<&str> {
    let shape = b"dddd-dd-ddTdd:dd:dd";
    let bytes = time.as_bytes();
    if bytes.len() < shape.len()
        || !shape.iter().zip(bytes).all(|(want, got)| match want {
            b'd' => got.is_ascii_digit(),
            other => other == got,
        })
    {
        return None;
    }
    let (second, rest) = time.split_at(shape.len());
    let zone = match rest.strip_prefix('.') {
        Some(fraction) => {
            let digits = fraction.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            &fraction[digits..]
        }
        None => rest,
    };
    matches!(zone, "Z" | "+00:00").then_some(second)
}

/// The run's verdicts, from its artifacts' JUnit if they hold any test,
/// else from the test runners' logs in its artifacts if they name any,
/// else from its jobs' logs; or why it has none.
fn read_run(
    forge: &dyn Forge,
    run: &Run,
    tell: &mut impl FnMut(Event<'_>),
) -> anyhow::Result<Result<Verdicts, Skip>> {
    let name = format!("run {} attempt {}", run.id, run.attempt);
    let mut any_unreadable = false;
    // A log the run's cancelling cut off, not named unreadable.
    let mut any_cancelled = false;
    let mut any_output = false;
    // Output that names only failing tests (clojure.test's) named none.
    let mut none_named = false;
    let mut any_gone = false;
    // An artifact listed, not as expired, that came back gone: its JUnit
    // is left out of the other artifacts'.
    let mut any_vanished = false;

    let mut junit = Verdicts {
        cases: Vec::new(),
        files: Vec::new(),
        partial: false,
    };
    // The artifacts whose files include test runners' logs: only what
    // names them, never their bytes, which are downloaded again if needed.
    let mut with_logs = Vec::new();
    for artifact in forge.artifacts(run)? {
        // One listed as expired went as its retention says, most often a
        // build's output with no test output: the jobs' logs, not it, say
        // whether a run's JUnit is whole.
        if artifact.expired {
            any_gone = true;
            continue;
        }
        // An archive is downloaded whole into memory, so one listed as
        // larger than the most its wanted files may hold is not downloaded
        // at all, and is unreadable as an archive over that cap is. It
        // leaves the run partial only when nothing else in it gives
        // verdicts, and then no run is recorded: a run is recorded only
        // with verdicts from its other artifacts or logs, which say what
        // ran, so it is as partial as they make it. Artifacts that size are
        // most often a build's binaries, with no test output.
        if let Some(size) = artifact
            .size_in_bytes
            .filter(|&size| size > zip::MAX_WANTED)
        {
            any_unreadable = true;
            tell(Event::Unreadable(&format!(
                "{name}, artifact \"{}\": listed as {size} bytes, more than the {} read from an artifact; not downloaded",
                artifact.name,
                zip::MAX_WANTED
            )));
            continue;
        }
        let archive = match forge.artifact_archive(&artifact)? {
            Fetched::Got(archive) => archive,
            Fetched::Gone => {
                any_gone = true;
                any_vanished = true;
                continue;
            }
        };
        // Its logs are read only if no artifact's JUnit names a test.
        let holds_logs = std::cell::Cell::new(false);
        let junit_file = |name: &str| {
            holds_logs.set(holds_logs.get() || named(name, &LOG_FILES));
            named(name, &JUNIT_FILES)
        };
        let entries = match zip::entries(&archive, junit_file) {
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
        if holds_logs.get() {
            with_logs.push(artifact.clone());
        }
        for entry in entries {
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
        junit.partial |= any_vanished || logs_name_more(forge, run, &junit.cases)?;
        return Ok(Ok(junit));
    }

    // Verdicts from test runners' logs kept in artifacts.
    let mut logged = Verdicts {
        cases: Vec::new(),
        files: Vec::new(),
        partial: false,
    };
    for artifact in with_logs {
        let archive = match forge.artifact_archive(&artifact)? {
            Fetched::Got(archive) => archive,
            // Its logs, seen when it was first downloaded, are left out.
            Fetched::Gone => {
                any_gone = true;
                any_vanished = true;
                logged.partial = true;
                continue;
            }
        };
        let entries = match zip::entries(&archive, |name| named(name, &LOG_FILES)) {
            Ok(entries) => entries,
            Err(error) => {
                any_unreadable = true;
                logged.partial = true;
                tell(Event::Unreadable(&format!(
                    "{name}, artifact \"{}\": {error}",
                    artifact.name
                )));
                continue;
            }
        };
        for entry in entries {
            // A test runner's own log: a shard's, say, which its job's log
            // only summed up. Read as a job's log is, bytes that are not
            // UTF-8 and all: one stray byte must not pass its tests over.
            match log::read(&entry.bytes) {
                log::Reading::NoTests => {}
                log::Reading::Read { cases, complete } => {
                    any_output = true;
                    none_named |= !complete && cases.is_empty();
                    logged.partial |= !complete;
                    logged.cases.extend(cases);
                    logged.files.push(PathBuf::from(format!(
                        "artifact {} {}/{}",
                        artifact.id,
                        artifact.name.as_raw(),
                        entry.name
                    )));
                }
                log::Reading::CutOff(_) if run.cancelled => {
                    any_cancelled = true;
                    logged.partial = true;
                }
                log::Reading::CutOff(why) | log::Reading::Unreadable(why) => {
                    any_unreadable = true;
                    logged.partial = true;
                    tell(Event::Unreadable(&format!(
                        "{name}, artifact \"{}\", file \"{}\": {}",
                        artifact.name,
                        Tainted::raw(entry.name),
                        Tainted::raw(why)
                    )));
                }
            }
        }
    }
    // A job's log may only sum up the logs kept in its artifacts, and
    // never names more: reading it too would read their failures twice.
    // An unreadable JUnit file's tests are left out of them.
    if !logged.cases.is_empty() {
        logged.partial |= junit.partial;
        return Ok(Ok(logged));
    }

    // An unreadable artifact's tests, left out, may be ones no log names
    // (one over the cap aside, as above).
    let mut logs = Verdicts {
        cases: Vec::new(),
        files: Vec::new(),
        partial: junit.partial || logged.partial,
    };
    for job in forge.jobs(run)? {
        let bytes = match forge.job_log(&job)? {
            Fetched::Got(bytes) => bytes,
            // Its tests, if any, are left out.
            Fetched::Gone => {
                any_gone = true;
                logs.partial = true;
                continue;
            }
        };
        match log::read(&bytes) {
            log::Reading::NoTests => {}
            log::Reading::Read { cases, complete } => {
                any_output = true;
                none_named |= !complete && cases.is_empty();
                logs.partial |= !complete;
                logs.cases.extend(cases);
                logs.files.push(PathBuf::from(&job.url));
            }
            log::Reading::CutOff(_) if run.cancelled => {
                any_cancelled = true;
                logs.partial = true;
            }
            log::Reading::CutOff(why) | log::Reading::Unreadable(why) => {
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
    } else if any_vanished {
        Err(Skip::Unsettled)
    } else if any_unreadable {
        Err(Skip::Unreadable)
    } else if any_cancelled {
        Err(Skip::Cancelled)
    } else if none_named {
        Err(Skip::NoneNamed)
    } else if any_output {
        Err(Skip::NoneRan)
    } else if any_gone {
        Err(Skip::Expired)
    } else {
        Err(Skip::NoTestOutput)
    })
}

/// Whether the run's jobs' logs may name tests `cases`, its artifacts'
/// JUnit, leave out: a job with only a log, say. A log naming only tests
/// they name (as a runner's log names them, a job's whose JUnit they hold)
/// leaves none out, and one with no test output none; any other, gone, cut
/// off or unreadable, may. Its verdicts are not recorded, nor is it named:
/// the JUnit's are the run's.
fn logs_name_more(forge: &dyn Forge, run: &Run, cases: &[TestCase]) -> anyhow::Result<bool> {
    let named: std::collections::HashSet<_> = cases
        .iter()
        .map(|case| (case.suite().as_raw(), case.name().as_raw()))
        .collect();
    for job in forge.jobs(run)? {
        let more = match forge.job_log(&job)? {
            Fetched::Got(bytes) => match log::read(&bytes) {
                log::Reading::NoTests => false,
                log::Reading::Read { cases, .. } => cases
                    .iter()
                    .any(|case| !named.contains(&(case.suite().as_raw(), case.name().as_raw()))),
                log::Reading::CutOff(_) | log::Reading::Unreadable(_) => true,
            },
            Fetched::Gone => true,
        };
        if more {
            return Ok(true);
        }
    }
    Ok(false)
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
            commit: None,
            branch: None,
            tag: None,
            pushed: true,
            completed: true,
            cancelled: false,
            created_at: format!("2026-10-0{id}T00:00:00Z"),
            started_at: format!("2026-10-0{id}T00:01:00Z"),
            updated_at: format!("2026-10-0{id}T00:10:00Z"),
            url: None,
        }
    }

    /// An environment holding `vars`.
    fn env(
        vars: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<std::ffi::OsString> {
        move |name| {
            vars.iter()
                .find(|(var, _)| *var == name)
                .map(|(_, value)| (*value).into())
        }
    }

    #[test]
    fn test_native_ci_run_is_the_digest_backfill_keys_the_same_run_attempt_by() {
        let forge = github::GitHub::new(
            github::Recorded::new(std::path::Path::new("unread")),
            "acme/widgets".parse().unwrap(),
            &github::host_of("https://api.github.com"),
        );
        let commit = "0123abc".parse().unwrap();
        let listed = Run {
            commit: Some(commit),
            attempt: 2,
            ..run(3, 2)
        };
        let key =
            ReportKey::from_bytes(listed.commit.as_ref(), &keyed(&forge.run_identity(&listed)));
        let native = |vars| github::actions_run_identity(env(vars)).map(|id| ci_run(&id));
        assert_eq!(
            native(&[
                ("GITHUB_RUN_ID", "3"),
                ("GITHUB_RUN_ATTEMPT", "2"),
                ("GITHUB_SERVER_URL", "https://GitHub.com"),
            ])
            .as_deref(),
            Some(key.digest())
        );
        // With no server named, github.com, as Actions there names it.
        assert_eq!(
            native(&[("GITHUB_RUN_ID", "3"), ("GITHUB_RUN_ATTEMPT", "2")]).as_deref(),
            Some(key.digest())
        );
        // Another attempt, or another GitHub, is another run attempt.
        assert_ne!(
            native(&[("GITHUB_RUN_ID", "3"), ("GITHUB_RUN_ATTEMPT", "1")]).as_deref(),
            Some(key.digest())
        );
        assert_ne!(
            native(&[
                ("GITHUB_RUN_ID", "3"),
                ("GITHUB_RUN_ATTEMPT", "2"),
                ("GITHUB_SERVER_URL", "https://ghe.example.test"),
            ])
            .as_deref(),
            Some(key.digest())
        );
        // No attempt named is the first, as backfill takes a run listed so.
        assert_eq!(
            native(&[("GITHUB_RUN_ID", "3")]),
            native(&[("GITHUB_RUN_ID", "3"), ("GITHUB_RUN_ATTEMPT", "1")])
        );
        // Outside Actions, none.
        assert_eq!(native(&[]), None);
        assert_eq!(native(&[("GITHUB_RUN_ID", "")]), None);
        assert_eq!(native(&[("GITHUB_RUN_ID", "three")]), None);
    }

    #[test]
    fn test_a_run_is_before_the_cut_only_when_it_finished_before_it() {
        let cut = "2026-10-02T00:10:00";
        // Run 2 was created at 00:00 and last changed at 00:10, the cut,
        // on 2026-10-02.
        assert!(finished_before(&run(1, 1), cut));
        assert!(!finished_before(&run(2, 1), cut));
        assert!(!finished_before(&run(3, 1), cut));
        // With no time it changed, when it was created.
        let created_only = Run {
            updated_at: String::new(),
            ..run(2, 1)
        };
        assert!(finished_before(&created_only, cut));
        let unreadable = Run {
            updated_at: "yesterday".to_owned(),
            ..run(1, 1)
        };
        assert!(!finished_before(&unreadable, cut));
    }

    #[test]
    fn test_utc_second_reads_rfc_3339_utc_times_only() {
        for (time, second) in [
            ("2026-10-03T09:13:52Z", Some("2026-10-03T09:13:52")),
            ("2026-10-03T09:13:52.123Z", Some("2026-10-03T09:13:52")),
            ("2026-10-03T09:13:52+00:00", Some("2026-10-03T09:13:52")),
            ("2026-10-03T09:13:52+02:00", None),
            ("2026-10-03T09:13:52.Z", None),
            ("2026-10-03T09:13:52", None),
            ("2026-10-03 09:13:52Z", None),
            ("", None),
        ] {
            assert_eq!(utc_second(time), second, "{time}");
        }
    }

    #[test]
    fn test_backfill_attempt_after_one_recorded_natively_is_skipped() {
        // Run 1 recorded natively in attempt 1, listed at attempt 2; run 2
        // recorded natively only in attempt 3, after the attempt listed.
        let forge = Listed(vec![run(1, 2), run(2, 2)]);
        let mut store = Store::open_in_memory().unwrap();
        for (id, attempt) in [(1, 1), (2, 3)] {
            let digest = ci_run(&forge.run_identity(&run(id, attempt)));
            store
                .record_run(
                    &NewRun {
                        commit: None,
                        source: "nextest",
                        files: &[],
                        partial: false,
                        branch: None,
                        tag: None,
                        ci_run: Some(&digest),
                        started_at: None,
                    },
                    &[],
                )
                .unwrap();
        }
        let summary = backfill(&forge, Some(&mut store), false, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::RecordedNatively), Some(&1));
        assert_eq!(summary.skipped.get(&Skip::NoTestOutput), Some(&1));
    }

    #[test]
    fn test_recorded_at_some_attempt_is_not_fooled_by_a_run_that_never_started_twice() {
        // A run cancelled before any job of it started reads as started
        // when it was created, for want of a start of its own. A re-run of
        // it, also cancelled before any job started, reads the same way:
        // Forgejo resets only the start on a re-run, not the creation
        // time, so the two are not told apart by it. The re-run must not
        // be read as the first already recorded.
        let forge = Listed(vec![]);
        let never_started = Run {
            started_at: String::new(),
            ..run(1, 1)
        };
        let mut store = Store::open_in_memory().unwrap();
        let recorded_identity = forge.run_identity(&Run {
            attempt: 1,
            ..never_started.clone()
        });
        let key = ReportKey::from_bytes(never_started.commit.as_ref(), &keyed(&recorded_identity));
        // As backfill itself would have recorded it: `started_at`, store
        // normalized.
        let recorded_started_at = started_at(&never_started).unwrap();
        store
            .record_import(
                &NewRun {
                    commit: never_started.commit.as_ref(),
                    source: SOURCE,
                    files: &[],
                    partial: false,
                    branch: never_started.branch.as_deref(),
                    tag: None,
                    ci_run: None,
                    started_at: Some(&recorded_started_at),
                },
                &ReportKeySet::new([key]).unwrap(),
                &[],
            )
            .unwrap();
        assert_eq!(
            recorded_at_some_attempt(&forge, &store, &never_started).unwrap(),
            None
        );
    }

    #[test]
    fn test_backfill_run_no_push_started_is_skipped_unread() {
        let not_pushed = Run {
            pushed: false,
            ..run(2, 1)
        };
        let forge = Listed(vec![run(1, 1), not_pushed]);
        let summary = backfill(&forge, None, false, |_| {}).unwrap();
        assert_eq!(summary.found, 2);
        assert_eq!(summary.skipped.get(&Skip::NotPushed), Some(&1));
        assert_eq!(summary.skipped.get(&Skip::NoTestOutput), Some(&1));
    }

    /// A forge listing one run whose only artifact is not a zip archive.
    struct UnreadableArtifact;

    impl Forge for UnreadableArtifact {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1)])
        }
        fn jobs(&self, _: &Run) -> Result<Vec<Job>, ForgeError> {
            Ok(Vec::new())
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(vec![Artifact {
                id: 7,
                name: Tainted::raw("junit"),
                expired: false,
                size_in_bytes: Some(9),
            }])
        }
        fn job_log(&self, _: &Job) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Gone)
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Got(b"not a zip".to_vec()))
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "unreadable artifact".to_owned()
        }
    }

    #[test]
    fn test_backfill_run_whose_only_test_output_is_an_unreadable_artifact_says_so() {
        let mut told = Vec::new();
        let summary = backfill(&UnreadableArtifact, None, false, |event| {
            if let Event::Unreadable(what) = event {
                told.push(what.to_owned());
            }
        })
        .unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unreadable), Some(&1));
        assert_eq!(told.len(), 1);
        assert!(
            told[0].starts_with("run 1 attempt 1, artifact \"junit\""),
            "{}",
            told[0]
        );
        // The reason names what was unreadable: no log was.
        assert!(
            Skip::Unreadable.describe().contains("artifact"),
            "{}",
            Skip::Unreadable.describe()
        );
    }

    /// A forge listing one run with one job, whose log is `log`.
    struct OneLog(&'static str);

    impl Forge for OneLog {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1)])
        }
        fn jobs(&self, _: &Run) -> Result<Vec<Job>, ForgeError> {
            Ok(vec![Job {
                id: 11,
                name: Tainted::raw("test"),
                url: "https://forge.example/job/11".to_owned(),
            }])
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(Vec::new())
        }
        fn job_log(&self, _: &Job) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Got(self.0.as_bytes().to_vec()))
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Gone)
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "one log".to_owned()
        }
    }

    #[test]
    fn test_backfill_run_whose_output_shows_no_test_ran_is_not_called_a_green_clojure_test_run() {
        let skipped = |log| {
            let summary = backfill(&OneLog(log), None, false, |_| {}).unwrap();
            summary.skipped.into_keys().collect::<Vec<_>>()
        };
        // nextest names every test it ran: it ran none.
        assert_eq!(
            skipped(
                "    Starting 0 tests across 1 binary\n\
                 \x20    Summary [   0.001s] 0 tests run: 0 passed, 0 skipped\n"
            ),
            [Skip::NoneRan]
        );
        // clojure.test names only failing tests: none failed.
        assert_eq!(
            skipped(
                "lein test a.b-test\n\nRan 4 tests containing 9 assertions.\n0 failures, 0 errors.\n"
            ),
            [Skip::NoneNamed]
        );
    }

    /// A forge listing run 1, whose one job's log is a green `lein test`,
    /// and run 2, whose one job's log is cut off before lein's summary;
    /// it notes the run of every job, artifact or log asked for.
    #[derive(Default)]
    struct Counted(std::cell::RefCell<Vec<u64>>);

    impl Forge for Counted {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1), run(2, 1)])
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            self.0.borrow_mut().push(run.id);
            Ok(vec![Job {
                id: run.id,
                name: Tainted::raw("test"),
                url: format!("https://forge.example/job/{}", run.id),
            }])
        }
        fn artifacts(&self, run: &Run) -> Result<Vec<Artifact>, ForgeError> {
            self.0.borrow_mut().push(run.id);
            Ok(Vec::new())
        }
        fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
            self.0.borrow_mut().push(job.id);
            let log = match job.id {
                1 => "lein test a.b-test\n\nRan 4 tests containing 9 assertions.\n0 failures, 0 errors.\n",
                _ => "lein test a.b-test\nlein test :only a.b-test/adds\nFAIL in (adds) (b_test.clj:3)\n",
            };
            Ok(Fetched::Got(log.as_bytes().to_vec()))
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Gone)
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "counted".to_owned()
        }
    }

    impl Counted {
        /// The runs asked about since the last call.
        fn asked(&self) -> Vec<u64> {
            let mut asked = self.0.take();
            asked.dedup();
            asked
        }
    }

    #[test]
    fn test_backfill_run_skipped_after_reading_is_not_read_again() {
        let forge = Counted::default();
        let mut store = Store::open_in_memory().unwrap();
        let skipped = |summary: Summary| summary.skipped.into_iter().collect::<Vec<_>>();
        let both = [(Skip::Unreadable, 1), (Skip::NoneNamed, 1)];

        // A dry run remembers nothing.
        let summary = backfill(&forge, Some(&mut store), false, |_| {}).unwrap();
        assert_eq!(skipped(summary), both);
        assert_eq!(forge.asked(), [1, 2]);

        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(skipped(summary), both);
        assert_eq!(forge.asked(), [1, 2]);

        // Neither run's log is fetched again: run 1's green one and run
        // 2's unreadable one are each skipped for the reason they were,
        // and run 2's is not named unreadable again.
        let mut told = 0;
        let summary = backfill(&forge, Some(&mut store), true, |event| {
            if let Event::Unreadable(_) = event {
                told += 1;
            }
        })
        .unwrap();
        assert_eq!(summary.found, 2);
        assert_eq!(skipped(summary), both);
        assert_eq!(forge.asked(), Vec::<u64>::new());
        assert_eq!(told, 0);
    }

    #[test]
    fn test_backfill_unreadable_run_noted_by_a_reader_before_is_read_again() {
        let forge = Counted::default();
        let mut store = Store::open_in_memory().unwrap();
        // Run 2's log is unreadable: cut off in a run not cancelled.
        let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&run(2, 1))));
        store
            .record_backfill_skip(key.digest(), READER - 1, "unreadable")
            .unwrap();
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unreadable), Some(&1));
        assert_eq!(forge.asked(), [1, 2]);
        // Read again, it is noted again, by these readers.
        assert_eq!(
            store
                .backfill_skip(key.digest(), READER)
                .unwrap()
                .as_deref(),
            Some("unreadable")
        );
    }

    /// A zip archive storing the text `files`, as an artifact upload
    /// writes one.
    fn stored_zip(files: &[(&str, &str)]) -> Vec<u8> {
        let files: Vec<_> = files
            .iter()
            .map(|&(name, text)| (name, 0, text.as_bytes(), u32::try_from(text.len()).unwrap()))
            .collect();
        zip::tests::archive(&files)
    }

    const SHARDED_JOB: &str = include_str!("../fixtures/backfill/sharded/job.log");
    const SHARDED_JOB_RERUN: &str =
        include_str!("../fixtures/backfill/sharded/job-rerun-lines.log");
    const SHARD_1: &str = include_str!("../fixtures/backfill/sharded/test.shard-1.log");
    const SHARD_2: &str = include_str!("../fixtures/backfill/sharded/test.shard-2.log");

    /// A forge listing one run, with one job whose log is `log`, if any,
    /// and one artifact, `archive`, if any; it notes whether the log was
    /// fetched, and counts the artifact's downloads.
    struct Sharded {
        log: Option<&'static str>,
        archive: Option<Vec<u8>>,
        log_fetched: std::cell::Cell<bool>,
        downloads: std::cell::Cell<usize>,
    }

    impl Sharded {
        /// With one artifact holding the text `files`, if any.
        fn new(log: Option<&'static str>, files: &[(&str, &str)]) -> Self {
            Sharded {
                log,
                archive: (!files.is_empty()).then(|| stored_zip(files)),
                log_fetched: std::cell::Cell::new(false),
                downloads: std::cell::Cell::new(0),
            }
        }
    }

    impl Forge for Sharded {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1)])
        }
        fn jobs(&self, _: &Run) -> Result<Vec<Job>, ForgeError> {
            Ok(self
                .log
                .iter()
                .map(|_| Job {
                    id: 11,
                    name: Tainted::raw("suite (:all)"),
                    url: "https://forge.example/job/11".to_owned(),
                })
                .collect())
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(self
                .archive
                .iter()
                .map(|archive| Artifact {
                    id: 7,
                    name: Tainted::raw("suite-output"),
                    expired: false,
                    size_in_bytes: Some(archive.len() as u64),
                })
                .collect())
        }
        fn job_log(&self, _: &Job) -> Result<Fetched, ForgeError> {
            self.log_fetched.set(true);
            Ok(Fetched::Got(
                self.log.unwrap_or_default().as_bytes().to_vec(),
            ))
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            self.downloads.set(self.downloads.get() + 1);
            Ok(match &self.archive {
                Some(archive) => Fetched::Got(archive.clone()),
                None => Fetched::Gone,
            })
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "sharded".to_owned()
        }
    }

    /// The shard logs of a suite in two shards, beside its other files.
    const SHARD_LOGS: &[(&str, &str)] = &[
        ("logs/suite/test.assign", "1\torchard.ledger-test\t3.20\n"),
        ("logs/suite/test.shard-1.log", SHARD_1),
        ("logs/suite/test.shard-2.log", SHARD_2),
    ];

    /// Verdicts by suite, name and outcome.
    type Named = Vec<(String, String, junit::Outcome)>;

    /// A run's verdicts, the files they came from and whether it is
    /// partial; or why it has none.
    type ReadSharded = Result<(Named, Vec<PathBuf>, bool), Skip>;

    /// The verdicts read from `forge`'s run, by suite, name and outcome,
    /// with the files they came from and what was said unreadable.
    fn read_sharded(forge: &Sharded) -> (ReadSharded, Vec<String>) {
        let mut told = Vec::new();
        let read = read_run(forge, &run(1, 1), &mut |event| {
            if let Event::Unreadable(what) = event {
                told.push(what.to_owned());
            }
        })
        .unwrap()
        .map(|verdicts| {
            let cases = verdicts
                .cases
                .iter()
                .map(|case| {
                    (
                        case.suite().as_raw().to_owned(),
                        case.name().as_raw().to_owned(),
                        case.outcome(),
                    )
                })
                .collect();
            (cases, verdicts.files, verdicts.partial)
        });
        (read, told)
    }

    fn shard_verdicts() -> Named {
        vec![
            (
                "orchard.ledger-test".to_owned(),
                "balances-carry-over".to_owned(),
                junit::Outcome::Failed,
            ),
            (
                "orchard.sluice-test".to_owned(),
                "opens-on-flood".to_owned(),
                junit::Outcome::Error,
            ),
        ]
    }

    fn shard_files() -> Vec<PathBuf> {
        ["test.shard-1.log", "test.shard-2.log"]
            .map(|log| PathBuf::from(format!("artifact 7 suite-output/logs/suite/{log}")))
            .to_vec()
    }

    #[test]
    fn test_backfill_reads_each_failing_test_from_shard_logs_in_an_artifact() {
        let (read, told) = read_sharded(&Sharded::new(None, SHARD_LOGS));
        assert_eq!(read, Ok((shard_verdicts(), shard_files(), true)));
        assert_eq!(told, Vec::<String>::new());
    }

    #[test]
    fn test_backfill_sharded_job_log_with_no_shard_logs_is_unreadable_for_naming_no_namespace() {
        let (read, told) = read_sharded(&Sharded::new(Some(SHARDED_JOB), &[]));
        assert_eq!(read, Err(Skip::Unreadable));
        assert_eq!(told.len(), 1);
        assert!(
            told[0].contains("sharded summary names no namespace"),
            "{}",
            told[0]
        );
    }

    /// A forge listing one run, with one job whose log is a sharded
    /// summary and one artifact, listed `expired` or not, whose download
    /// is gone, but for the first one if `first` is set; it counts the
    /// log's fetches and the artifact's downloads.
    struct ShardsGone {
        expired: bool,
        first: Option<Vec<u8>>,
        log_fetches: std::cell::Cell<usize>,
        downloads: std::cell::Cell<usize>,
    }

    impl ShardsGone {
        fn new(expired: bool) -> Self {
            ShardsGone {
                expired,
                first: None,
                log_fetches: std::cell::Cell::new(0),
                downloads: std::cell::Cell::new(0),
            }
        }

        /// The log's fetches and the artifact's downloads so far.
        fn fetched(&self) -> (usize, usize) {
            (self.log_fetches.get(), self.downloads.get())
        }
    }

    impl Forge for ShardsGone {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1)])
        }
        fn jobs(&self, _: &Run) -> Result<Vec<Job>, ForgeError> {
            Ok(vec![Job {
                id: 11,
                name: Tainted::raw("suite (:all)"),
                url: "https://forge.example/job/11".to_owned(),
            }])
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(vec![Artifact {
                id: 7,
                name: Tainted::raw("suite-output"),
                expired: self.expired,
                size_in_bytes: Some(64),
            }])
        }
        fn job_log(&self, _: &Job) -> Result<Fetched, ForgeError> {
            self.log_fetches.set(self.log_fetches.get() + 1);
            Ok(Fetched::Got(SHARDED_JOB.as_bytes().to_vec()))
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            self.downloads.set(self.downloads.get() + 1);
            Ok(match &self.first {
                Some(archive) if self.downloads.get() == 1 => Fetched::Got(archive.clone()),
                _ => Fetched::Gone,
            })
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "shards gone".to_owned()
        }
    }

    #[test]
    fn test_backfill_run_unreadable_past_an_artifact_listed_but_gone_is_not_noted() {
        let forge = ShardsGone::new(false);
        let mut store = Store::open_in_memory().unwrap();
        let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&run(1, 1))));
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unsettled), Some(&1));
        assert_eq!(forge.fetched(), (1, 1));
        // The forge listed the artifact, then said it was gone: a later
        // pass may find it, so nothing is noted and the run is read again.
        assert_eq!(store.backfill_skip(key.digest(), READER).unwrap(), None);
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unsettled), Some(&1));
        assert_eq!(forge.fetched(), (2, 2));
    }

    #[test]
    fn test_backfill_run_unreadable_past_an_artifact_gone_when_its_logs_are_read_is_not_noted() {
        // The artifact holds a log, so it is downloaded again for it, and
        // is gone then.
        let forge = ShardsGone {
            first: Some(stored_zip(&[("test.shard-1.log", "nothing to test\n")])),
            ..ShardsGone::new(false)
        };
        let mut store = Store::open_in_memory().unwrap();
        let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&run(1, 1))));
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unsettled), Some(&1));
        assert_eq!(forge.fetched(), (1, 2));
        assert_eq!(store.backfill_skip(key.digest(), READER).unwrap(), None);
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unsettled), Some(&1));
        assert_eq!(forge.fetched(), (2, 3));
    }

    #[test]
    fn test_backfill_run_unreadable_past_an_artifact_listed_expired_is_noted() {
        let forge = ShardsGone::new(true);
        let mut store = Store::open_in_memory().unwrap();
        let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&run(1, 1))));
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unreadable), Some(&1));
        assert_eq!(forge.fetched(), (1, 0));
        assert_eq!(
            store
                .backfill_skip(key.digest(), READER)
                .unwrap()
                .as_deref(),
            Some("unreadable")
        );
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unreadable), Some(&1));
        assert_eq!(forge.fetched(), (1, 0));
    }

    /// A whole nextest run, naming every test it ran.
    const WHOLE_NEXTEST: &str = "    Starting 1 test across 1 binary\n\
        \x20       PASS [   0.004s] crate-a mod::passes\n\
        \x20    Summary [   0.010s] 1 test run: 1 passed, 0 skipped\n";

    /// A forge listing one run with an artifact holding a log, gone when
    /// downloaded again for it, and a whole nextest run kept in another
    /// artifact if `kept`, else as its one job's log.
    struct LogGoneWithWholeRun {
        kept: bool,
        downloads: std::cell::Cell<usize>,
    }

    impl LogGoneWithWholeRun {
        fn new(kept: bool) -> Self {
            LogGoneWithWholeRun {
                kept,
                downloads: std::cell::Cell::new(0),
            }
        }
    }

    impl Forge for LogGoneWithWholeRun {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1)])
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            if self.kept {
                Ok(Vec::new())
            } else {
                OneLog(WHOLE_NEXTEST).jobs(run)
            }
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            let artifact = |id, name| Artifact {
                id,
                name: Tainted::raw(name),
                expired: false,
                size_in_bytes: Some(64),
            };
            let mut artifacts = vec![artifact(8, "shard-output")];
            if self.kept {
                artifacts.push(artifact(7, "nextest-output"));
            }
            Ok(artifacts)
        }
        fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
            OneLog(WHOLE_NEXTEST).job_log(job)
        }
        fn artifact_archive(&self, artifact: &Artifact) -> Result<Fetched, ForgeError> {
            Ok(match artifact.id {
                7 => Fetched::Got(stored_zip(&[("nextest.log", WHOLE_NEXTEST)])),
                _ => {
                    self.downloads.set(self.downloads.get() + 1);
                    if self.downloads.get() == 1 {
                        Fetched::Got(stored_zip(&[("test.shard-1.log", SHARD_1)]))
                    } else {
                        Fetched::Gone
                    }
                }
            })
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "log gone with whole run".to_owned()
        }
    }

    #[test]
    fn test_backfill_run_read_from_its_logs_past_an_artifact_gone_in_its_logs_pass_is_partial() {
        // The gone artifact held a log, whose tests are left out of the
        // verdicts read from the other artifact's log or the job's.
        for kept in [true, false] {
            let forge = LogGoneWithWholeRun::new(kept);
            assert_eq!(backfilled_one(&forge), (true, 1), "kept: {kept}");
            assert_eq!(forge.downloads.get(), 2, "kept: {kept}");
        }
    }

    /// A forge listing one run, cancelled or not, with one job whose log
    /// is `log`, or gone if `None`, and one artifact, listed `expired` or
    /// not, whose download is gone; it counts the artifact's downloads.
    struct LogPastGone {
        cancelled: bool,
        log: Option<&'static str>,
        expired: bool,
        downloads: std::cell::Cell<usize>,
    }

    impl LogPastGone {
        /// Each run that, past an artifact gone, would be noted: the skip
        /// it is noted as, whether it is cancelled, and its job's log, or
        /// `None` if gone.
        const NOTED: [(Skip, bool, Option<&'static str>); 4] = [
            (
                Skip::Cancelled,
                true,
                Some(
                    "    Starting 3 tests across 1 binary\n\
                     \x20       PASS [   0.003s] crate-a passes\n",
                ),
            ),
            (
                Skip::NoneNamed,
                false,
                Some(
                    "lein test a.b-test\n\nRan 4 tests containing 9 assertions.\n0 failures, 0 errors.\n",
                ),
            ),
            (
                Skip::NoneRan,
                false,
                Some(
                    "    Starting 0 tests across 1 binary\n\
                     \x20    Summary [   0.001s] 0 tests run: 0 passed, 0 skipped\n",
                ),
            ),
            (Skip::Expired, false, None),
        ];

        fn new(cancelled: bool, log: Option<&'static str>, expired: bool) -> Self {
            LogPastGone {
                cancelled,
                log,
                expired,
                downloads: std::cell::Cell::new(0),
            }
        }

        fn listed(&self) -> Run {
            Run {
                cancelled: self.cancelled,
                ..run(1, 1)
            }
        }
    }

    impl Forge for LogPastGone {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![self.listed()])
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            OneLog("").jobs(run)
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(vec![Artifact {
                id: 7,
                name: Tainted::raw("suite-output"),
                expired: self.expired,
                size_in_bytes: Some(64),
            }])
        }
        fn job_log(&self, _: &Job) -> Result<Fetched, ForgeError> {
            Ok(match self.log {
                Some(log) => Fetched::Got(log.as_bytes().to_vec()),
                None => Fetched::Gone,
            })
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            self.downloads.set(self.downloads.get() + 1);
            Ok(Fetched::Gone)
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "log past gone".to_owned()
        }
    }

    #[test]
    fn test_backfill_run_skipped_for_good_past_an_artifact_listed_but_gone_is_not_noted() {
        for (noted, cancelled, log) in LogPastGone::NOTED {
            let forge = LogPastGone::new(cancelled, log, false);
            let mut store = Store::open_in_memory().unwrap();
            let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&forge.listed())));
            let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
            assert_eq!(
                summary.skipped.into_iter().collect::<Vec<_>>(),
                [(Skip::Unsettled, 1)],
                "{noted:?}"
            );
            assert_eq!(forge.downloads.get(), 1, "{noted:?}");
            assert_eq!(
                store.backfill_skip(key.digest(), READER).unwrap(),
                None,
                "{noted:?}"
            );
            let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
            assert_eq!(summary.skipped.get(&Skip::Unsettled), Some(&1), "{noted:?}");
            assert_eq!(forge.downloads.get(), 2, "{noted:?}");
        }
    }

    #[test]
    fn test_backfill_run_skipped_for_good_past_an_artifact_listed_expired_is_noted() {
        for (noted, cancelled, log) in LogPastGone::NOTED {
            let forge = LogPastGone::new(cancelled, log, true);
            let mut store = Store::open_in_memory().unwrap();
            let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&forge.listed())));
            let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
            assert_eq!(
                summary.skipped.into_iter().collect::<Vec<_>>(),
                [(noted, 1)]
            );
            assert_eq!(forge.downloads.get(), 0, "{noted:?}");
            assert_eq!(
                store
                    .backfill_skip(key.digest(), READER)
                    .unwrap()
                    .as_deref(),
                noted.noted(),
                "{noted:?}"
            );
            let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
            assert_eq!(summary.skipped.get(&noted), Some(&1));
        }
    }

    #[test]
    fn test_backfill_prefers_shard_logs_to_the_job_log_and_reads_each_failure_once() {
        for job in [SHARDED_JOB, SHARDED_JOB_RERUN] {
            let forge = Sharded::new(Some(job), SHARD_LOGS);
            let (read, told) = read_sharded(&forge);
            assert_eq!(read, Ok((shard_verdicts(), shard_files(), true)));
            assert_eq!(told, Vec::<String>::new());
            assert!(!forge.log_fetched.get());
        }
    }

    #[test]
    fn test_backfill_records_a_run_read_from_shard_logs() {
        let mut store = Store::open_in_memory().unwrap();
        let forge = Sharded::new(Some(SHARDED_JOB), SHARD_LOGS);
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!((summary.read, summary.recorded), (1, 1));
        assert_eq!(summary.skipped_total(), 0);
    }

    #[test]
    fn test_backfill_reads_shard_logs_kept_as_txt_files() {
        let files = [
            ("logs/suite/test.shard-1.txt", SHARD_1),
            ("logs/suite/test.shard-2.txt", SHARD_2),
        ];
        let (read, told) = read_sharded(&Sharded::new(None, &files));
        let txt = ["test.shard-1.txt", "test.shard-2.txt"]
            .map(|log| PathBuf::from(format!("artifact 7 suite-output/logs/suite/{log}")))
            .to_vec();
        assert_eq!(read, Ok((shard_verdicts(), txt, true)));
        assert_eq!(told, Vec::<String>::new());
    }

    #[test]
    fn test_backfill_reads_a_shard_log_that_is_not_utf8_as_a_job_log_is() {
        // Shard 1's assertion printed a byte that is not UTF-8.
        let shard_1 = SHARD_1
            .replace("(not (= 3 2))", "(not (= 3 \u{1}))")
            .into_bytes()
            .into_iter()
            .map(|byte| if byte == 1 { 0xff } else { byte })
            .collect::<Vec<u8>>();
        assert!(std::str::from_utf8(&shard_1).is_err());
        let size = |bytes: &[u8]| u32::try_from(bytes.len()).unwrap();
        let archive = zip::tests::archive(&[
            ("logs/suite/test.shard-1.log", 0, &shard_1, size(&shard_1)),
            (
                "logs/suite/test.shard-2.log",
                0,
                SHARD_2.as_bytes(),
                size(SHARD_2.as_bytes()),
            ),
        ]);
        let forge = Sharded {
            archive: Some(archive),
            ..Sharded::new(None, &[])
        };
        let (read, told) = read_sharded(&forge);
        assert_eq!(read, Ok((shard_verdicts(), shard_files(), true)));
        assert_eq!(told, Vec::<String>::new());
    }

    #[test]
    fn test_backfill_downloads_an_artifact_again_for_its_logs_only_when_junit_names_no_test() {
        // JUnit naming a test: the artifact is downloaded once, as ever.
        let junit = r#"<testsuite name="ledger"><testcase classname="ledger" name="balances"/></testsuite>"#;
        let forge = Sharded::new(
            None,
            &[
                ("junit/ledger.xml", junit),
                ("logs/suite/test.shard-1.log", SHARD_1),
            ],
        );
        assert!(read_sharded(&forge).0.is_ok());
        assert_eq!(forge.downloads.get(), 1);
        // None: downloaded again, for its logs.
        let forge = Sharded::new(None, SHARD_LOGS);
        assert_eq!(
            read_sharded(&forge).0,
            Ok((shard_verdicts(), shard_files(), true))
        );
        assert_eq!(forge.downloads.get(), 2);
        // An artifact holding no log is not downloaded again.
        let forge = Sharded::new(
            Some(SHARDED_JOB_RERUN),
            &[("logs/suite/test.assign", "1\n")],
        );
        let _ = read_sharded(&forge);
        assert_eq!(forge.downloads.get(), 1);
    }

    #[test]
    fn test_backfill_artifact_with_junit_never_unpacks_its_logs() {
        // The log records more bytes than one file may hold, and is not
        // deflate at all: unpacked, it would make the artifact unreadable.
        let junit = r#"<testsuite name="ledger"><testcase classname="ledger" name="balances"/></testsuite>"#;
        let huge = u32::try_from(zip::MAX_ENTRY + 1).unwrap();
        let archive = zip::tests::archive(&[
            (
                "junit/ledger.xml",
                0,
                junit.as_bytes(),
                u32::try_from(junit.len()).unwrap(),
            ),
            (
                "target/ci/test-shard-1.log",
                8,
                b"\xff\xff not deflate",
                huge,
            ),
        ]);
        let forge = Sharded {
            archive: Some(archive),
            ..Sharded::new(None, &[])
        };
        let (read, told) = read_sharded(&forge);
        let named = vec![(
            "ledger".to_owned(),
            "balances".to_owned(),
            junit::Outcome::Passed,
        )];
        let file = PathBuf::from("artifact 7 suite-output/junit/ledger.xml");
        assert_eq!(read, Ok((named, vec![file], false)));
        assert_eq!(told, Vec::<String>::new());
        assert_eq!(backfilled_one(&forge), (false, 1));
    }

    #[test]
    fn test_backfill_reads_a_log_beside_a_binary_never_unpacked() {
        // The binary is not deflate at all, and records more bytes than an
        // artifact's wanted files may hold: unpacked, it would be refused.
        let nextest = "    Starting 1 test across 1 binary\n\
                       \x20       PASS [   0.004s] crate-a mod::passes\n\
                       \x20    Summary [   0.010s] 1 test run: 1 passed, 0 skipped\n";
        let huge = u32::try_from(zip::MAX_WANTED + 1).unwrap();
        let archive = zip::tests::archive(&[
            ("build/app.bin", 8, b"\xff\xff not deflate", huge),
            (
                "target/ci/test-shard-1.log",
                0,
                nextest.as_bytes(),
                u32::try_from(nextest.len()).unwrap(),
            ),
        ]);
        let forge = Sharded {
            archive: Some(archive),
            ..Sharded::new(Some(SHARDED_JOB), &[])
        };
        let (read, told) = read_sharded(&forge);
        let named = vec![(
            "crate-a".to_owned(),
            "mod::passes".to_owned(),
            junit::Outcome::Passed,
        )];
        let file = PathBuf::from("artifact 7 suite-output/target/ci/test-shard-1.log");
        assert_eq!(read, Ok((named, vec![file], false)));
        assert_eq!(told, Vec::<String>::new());
        assert!(!forge.log_fetched.get());
        // Recorded as a full run.
        assert_eq!(backfilled_one(&forge), (false, 1));
    }

    #[test]
    fn test_backfill_unreadable_log_is_named_with_its_text_escaped_once() {
        // Runner output in a group titled as a step's script is, quoting
        // a path with a backslash and a bell.
        let log = "##[group]Run tests\n\
                   Starting 1 test across 1 binary in C:\\w\u{7}\n\
                   ##[endgroup]\n";
        let mut told = Vec::new();
        backfill(&OneLog(log), None, false, |event| {
            if let Event::Unreadable(what) = event {
                told.push(what.to_owned());
            }
        })
        .unwrap();
        let [told] = told.as_slice() else {
            panic!("one unreadable log: {told:?}");
        };
        assert!(told.contains(r"across 1 binary in C:\\w\u{7}`"), "{told}");
    }

    /// A forge listing one cancelled run with one job, whose log is `log`.
    struct CancelledLog(&'static str);

    impl Forge for CancelledLog {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![Run {
                cancelled: true,
                ..run(1, 1)
            }])
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            OneLog(self.0).jobs(run)
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(Vec::new())
        }
        fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
            OneLog(self.0).job_log(job)
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Gone)
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "cancelled log".to_owned()
        }
    }

    #[test]
    fn test_backfill_notes_a_run_cancelled_before_its_tests_finished() {
        let forge = CancelledLog(
            "    Starting 3 tests across 1 binary\n\
             \x20       PASS [   0.003s] crate-a passes\n",
        );
        let mut store = Store::open_in_memory().unwrap();
        for _ in 0..2 {
            let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
            assert_eq!(
                summary.skipped.into_iter().collect::<Vec<_>>(),
                [(Skip::Cancelled, 1)]
            );
        }
        let listed = Run {
            cancelled: true,
            ..run(1, 1)
        };
        let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&listed)));
        assert_eq!(
            store
                .backfill_skip(key.digest(), READER)
                .unwrap()
                .as_deref(),
            Some("cancelled")
        );
    }

    #[test]
    fn test_backfill_cancelled_run_names_only_a_log_unreadable_for_another_reason() {
        let backfilled = |log| {
            let mut told = Vec::new();
            let summary = backfill(&CancelledLog(log), None, false, |event| {
                if let Event::Unreadable(what) = event {
                    told.push(what.to_owned());
                }
            })
            .unwrap();
            (summary.skipped.into_keys().collect::<Vec<_>>(), told.len())
        };
        // Cut off by the cancelling: skipped as cancelled, not named.
        assert_eq!(
            backfilled(
                "    Starting 3 tests across 1 binary\n\
                 \x20       PASS [   0.003s] crate-a passes\n"
            ),
            (vec![Skip::Cancelled], 0)
        );
        // Counts that disagree with the summary are no cancelling's doing.
        assert_eq!(
            backfilled(
                "lein test a.b-test\nFAIL in (adds) (b_test.clj:3)\n\
                 Ran 2 tests containing 2 assertions.\n2 failures, 0 errors.\n"
            ),
            (vec![Skip::Unreadable], 1)
        );
    }

    /// A forge listing runs 1 and 2, each with one job whose log is a
    /// whole nextest run, that refuses run 2's jobs, as a rate limit does.
    struct RefusedPartway;

    impl Forge for RefusedPartway {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1), run(2, 1)])
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            if run.id == 2 {
                return Err(ForgeError::Status {
                    request: "jobs of run 2".to_owned(),
                    status: 403,
                    hint: "",
                });
            }
            OneLog("").jobs(run)
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(Vec::new())
        }
        fn job_log(&self, _: &Job) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Got(
                b"    Starting 1 test across 1 binary\n\
                  \x20       PASS [   0.004s] crate-a mod::passes\n\
                  \x20    Summary [   0.010s] 1 test run: 1 passed, 0 skipped\n"
                    .to_vec(),
            ))
        }
        fn artifact_archive(&self, _: &Artifact) -> Result<Fetched, ForgeError> {
            Ok(Fetched::Gone)
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "refused partway".to_owned()
        }
    }

    #[test]
    fn test_backfill_forge_refusing_partway_keeps_the_runs_recorded_before() {
        let mut store = Store::open_in_memory().unwrap();
        let error = backfill(&RefusedPartway, Some(&mut store), true, |_| {}).unwrap_err();
        assert!(error.to_string().contains("HTTP 403"), "{error:#}");
        // Run 1 was recorded before run 2 was refused, and stays recorded,
        // so backfilling again goes on from there.
        let key =
            |run: &Run| ReportKey::from_bytes(None, &keyed(&RefusedPartway.run_identity(run)));
        assert!(store.has_report(&key(&run(1, 1))).unwrap());
        assert!(!store.has_report(&key(&run(2, 1))).unwrap());
        let again = backfill(&Listed(vec![run(1, 1)]), Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(again.skipped.get(&Skip::AlreadyRecorded), Some(&1));
    }

    /// A forge listing one run whose only artifact is not a zip archive
    /// and whose one job's log is a whole nextest run.
    struct UnreadableArtifactWholeLog;

    impl Forge for UnreadableArtifactWholeLog {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            UnreadableArtifact.runs()
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            OneLog("").jobs(run)
        }
        fn artifacts(&self, run: &Run) -> Result<Vec<Artifact>, ForgeError> {
            UnreadableArtifact.artifacts(run)
        }
        fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
            RefusedPartway.job_log(job)
        }
        fn artifact_archive(&self, artifact: &Artifact) -> Result<Fetched, ForgeError> {
            UnreadableArtifact.artifact_archive(artifact)
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "unreadable artifact, whole log".to_owned()
        }
    }

    #[test]
    fn test_backfill_run_read_from_its_logs_past_an_unreadable_artifact_is_partial() {
        let mut store = Store::open_in_memory().unwrap();
        let summary =
            backfill(&UnreadableArtifactWholeLog, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.recorded, 1);
        let history = store.history(&[]).unwrap();
        let [recorded] = history.runs() else {
            panic!("one run recorded: {:?}", history.runs().len());
        };
        // The log names every test it ran, but the artifact's tests, left
        // out unread, may be others.
        assert_eq!(recorded.results().len(), 1);
        assert!(recorded.partial());
    }

    /// [`UnreadableArtifactWholeLog`], its run on a tag.
    struct OnTag;

    impl Forge for OnTag {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![Run {
                tag: Some("v1.0.0".to_owned()),
                ..run(1, 1)
            }])
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            UnreadableArtifactWholeLog.jobs(run)
        }
        fn artifacts(&self, run: &Run) -> Result<Vec<Artifact>, ForgeError> {
            UnreadableArtifactWholeLog.artifacts(run)
        }
        fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
            UnreadableArtifactWholeLog.job_log(job)
        }
        fn artifact_archive(&self, artifact: &Artifact) -> Result<Fetched, ForgeError> {
            UnreadableArtifactWholeLog.artifact_archive(artifact)
        }
        fn run_identity(&self, run: &Run) -> String {
            UnreadableArtifactWholeLog.run_identity(run)
        }
        fn describe(&self) -> String {
            "on a tag".to_owned()
        }
    }

    #[test]
    fn test_backfill_run_on_a_tag_is_recorded_on_the_tag_with_no_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let mut store = Store::open(&path).unwrap();
        let summary = backfill(&OnTag, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.recorded, 1);
        let recorded: (Option<String>, Option<String>) = rusqlite::Connection::open(&path)
            .unwrap()
            .query_row("SELECT branch, tag FROM runs", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(recorded, (None, Some("v1.0.0".to_owned())));
    }

    #[test]
    fn test_backfill_run_is_recorded_as_started_when_its_ci_run_started() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let mut store = Store::open(&path).unwrap();
        // Recorded natively first, at the time it is recorded.
        store
            .record_run(
                &NewRun {
                    commit: None,
                    source: "nextest",
                    files: &[],
                    partial: false,
                    branch: None,
                    tag: None,
                    ci_run: None,
                    started_at: None,
                },
                &[],
            )
            .unwrap();
        let summary =
            backfill(&UnreadableArtifactWholeLog, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.recorded, 1);
        let started: Vec<(String, String)> = rusqlite::Connection::open(&path)
            .unwrap()
            .prepare("SELECT source, started_at FROM runs WHERE source = 'backfill'")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            started,
            [("backfill".to_owned(), "2026-10-01T00:01:00.000Z".to_owned())]
        );
        // Started long before the native run, it is not the newest.
        let history = store.history(&[]).unwrap();
        assert_eq!(
            history
                .runs()
                .iter()
                .map(|run| run.source())
                .collect::<Vec<_>>(),
            ["backfill", "nextest"]
        );
    }

    #[test]
    fn test_store_time_writes_a_utc_time_as_the_store_does() {
        for (time, stored) in [
            ("2026-10-03T09:13:52Z", Some("2026-10-03T09:13:52.000Z")),
            ("2026-10-03T09:13:52.5Z", Some("2026-10-03T09:13:52.500Z")),
            (
                "2026-10-03T09:13:52.123456+00:00",
                Some("2026-10-03T09:13:52.123Z"),
            ),
            ("2026-10-03T09:13:52+02:00", None),
            ("", None),
        ] {
            assert_eq!(store_time(time).as_deref(), stored, "{time}");
        }
    }

    /// A forge listing one run with two artifacts, the first listed as
    /// `size` bytes, the second with no size, and one job. The second
    /// artifact's archive is `archive` (gone when `None`), and the job's
    /// log `log` (a whole nextest run, by default). It remembers which
    /// archives were downloaded.
    struct ListedSize {
        size: u64,
        archive: Option<Vec<u8>>,
        log: Option<&'static str>,
        downloaded: std::cell::RefCell<Vec<u64>>,
    }

    impl ListedSize {
        fn new(size: u64) -> Self {
            ListedSize {
                size,
                archive: None,
                log: None,
                downloaded: Default::default(),
            }
        }
    }

    /// An artifact archive holding one JUnit file of three tests, and
    /// files that are no test output.
    fn junit_archive() -> Vec<u8> {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures/backfill/github/repos/acme/widgets/actions/artifacts/3031/zip"),
        )
        .unwrap()
    }

    /// A job log holding no test runner's output.
    const NO_TESTS: &str = "Compiling widgets v0.1.0\nFinished release profile\n";

    impl Forge for ListedSize {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1)])
        }
        fn jobs(&self, run: &Run) -> Result<Vec<Job>, ForgeError> {
            OneLog("").jobs(run)
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(vec![
                Artifact {
                    id: 8,
                    name: Tainted::raw("huge"),
                    expired: false,
                    size_in_bytes: Some(self.size),
                },
                Artifact {
                    id: 9,
                    name: Tainted::raw("unsized"),
                    expired: false,
                    size_in_bytes: None,
                },
            ])
        }
        fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
            match self.log {
                Some(log) => OneLog(log).job_log(job),
                None => RefusedPartway.job_log(job),
            }
        }
        fn artifact_archive(&self, artifact: &Artifact) -> Result<Fetched, ForgeError> {
            self.downloaded.borrow_mut().push(artifact.id);
            Ok(match &self.archive {
                Some(archive) => Fetched::Got(archive.clone()),
                None => Fetched::Gone,
            })
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "listed size".to_owned()
        }
    }

    #[test]
    fn test_backfill_artifact_listed_over_the_cap_is_unreadable_and_not_downloaded() {
        let forge = ListedSize::new(zip::MAX_WANTED + 1);
        let mut store = Store::open_in_memory().unwrap();
        let mut told = Vec::new();
        let summary = backfill(&forge, Some(&mut store), true, |event| {
            if let Event::Unreadable(what) = event {
                told.push(what.to_owned());
            }
        })
        .unwrap();
        // Only the artifact with no listed size was downloaded.
        assert_eq!(*forge.downloaded.borrow(), [9]);
        let [told] = told.as_slice() else {
            panic!("one unreadable artifact: {told:?}");
        };
        assert!(
            told.starts_with("run 1 attempt 1, artifact \"huge\": ")
                && told.contains("268435457 bytes")
                && told.contains("268435456"),
            "{told}"
        );
        assert_eq!(summary.recorded, 1);
    }

    /// The one run `forge` backfills into a fresh store: whether it is
    /// partial, and how many results it holds.
    fn backfilled_one(forge: &dyn Forge) -> (bool, usize) {
        let mut store = Store::open_in_memory().unwrap();
        let summary = backfill(forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!(summary.recorded, 1, "{summary:?}");
        let history = store.history(&[]).unwrap();
        let [recorded] = history.runs() else {
            panic!("one run recorded: {:?}", history.runs().len());
        };
        (recorded.partial(), recorded.results().len())
    }

    #[test]
    fn test_backfill_run_whose_log_gives_verdicts_past_an_artifact_over_the_cap_is_not_partial() {
        // The log names every test it ran: the artifact over the cap, a
        // build's binary, say, leaves nothing out that it would name.
        let forge = ListedSize::new(zip::MAX_WANTED + 1);
        assert_eq!(backfilled_one(&forge), (false, 1));
    }

    #[test]
    fn test_backfill_run_whose_junit_gives_verdicts_past_an_artifact_over_the_cap_is_not_partial() {
        let forge = ListedSize {
            archive: Some(junit_archive()),
            log: Some(NO_TESTS),
            ..ListedSize::new(zip::MAX_WANTED + 1)
        };
        assert_eq!(backfilled_one(&forge), (false, 3));
        assert_eq!(*forge.downloaded.borrow(), [9]);
    }

    #[test]
    fn test_backfill_run_past_an_artifact_over_the_cap_is_partial_as_its_other_output_makes_it() {
        // Another artifact unreadable: partial, as it would be with no
        // artifact over the cap.
        let forge = ListedSize {
            archive: Some(b"not a zip".to_vec()),
            ..ListedSize::new(zip::MAX_WANTED + 1)
        };
        assert_eq!(backfilled_one(&forge), (true, 1));
        // A clojure.test log, naming only failing tests: partial too.
        let forge = ListedSize {
            log: Some(
                "lein test widgets.chain-test\n\n\
                 FAIL in (links-snap) (chain_test.clj:9)\n\
                 expected: 3\n  actual: 2\n\n\
                 Ran 3 tests containing 3 assertions.\n1 failures, 0 errors.\n",
            ),
            ..ListedSize::new(zip::MAX_WANTED + 1)
        };
        assert_eq!(backfilled_one(&forge), (true, 1));
    }

    #[test]
    fn test_backfill_run_whose_only_test_output_would_be_an_artifact_over_the_cap_is_not_full() {
        // Nothing else in the run gives verdicts: the artifact over the
        // cap may have held all its tests, so no full run is recorded. The
        // other artifact holds no test output: one that came back gone
        // would leave the run unsettled, not noted.
        let forge = ListedSize {
            archive: Some(stored_zip(&[("notes.md", "nothing to test\n")])),
            log: Some(NO_TESTS),
            ..ListedSize::new(zip::MAX_WANTED + 1)
        };
        let mut store = Store::open_in_memory().unwrap();
        let mut told = Vec::new();
        let summary = backfill(&forge, Some(&mut store), true, |event| {
            if let Event::Unreadable(what) = event {
                told.push(what.to_owned());
            }
        })
        .unwrap();
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(summary.recorded, 0);
        assert_eq!(summary.skipped.get(&Skip::Unreadable), Some(&1));
        assert!(store.history(&[]).unwrap().runs().is_empty());

        // Noted, it is skipped again for that reason, nothing downloaded
        // and nothing named.
        let downloaded = forge.downloaded.borrow().len();
        told.clear();
        let summary = backfill(&forge, Some(&mut store), true, |event| {
            if let Event::Unreadable(what) = event {
                told.push(what.to_owned());
            }
        })
        .unwrap();
        assert_eq!(summary.skipped.get(&Skip::Unreadable), Some(&1));
        assert_eq!(forge.downloaded.borrow().len(), downloaded);
        assert!(told.is_empty(), "{told:?}");
    }

    #[test]
    fn test_backfill_artifact_listed_at_the_cap_is_downloaded() {
        let forge = ListedSize::new(zip::MAX_WANTED);
        let summary = backfill(&forge, None, false, |_| {}).unwrap();
        assert_eq!(*forge.downloaded.borrow(), [8, 9]);
        assert_eq!(summary.read, 1);
    }

    #[test]
    fn test_backfill_run_noted_skipped_by_a_reader_before_shard_logs_is_read_again() {
        let mut store = Store::open_in_memory().unwrap();
        let forge = Sharded::new(Some(SHARDED_JOB), SHARD_LOGS);
        let listed = run(1, 1);
        let key = ReportKey::from_bytes(None, &keyed(&forge.run_identity(&listed)));
        // Readers at version 1 read no artifact's logs.
        store
            .record_backfill_skip(key.digest(), 1, "no-test-output")
            .unwrap();
        let summary = backfill(&forge, Some(&mut store), true, |_| {}).unwrap();
        assert_eq!((summary.read, summary.recorded), (1, 1));
        assert_eq!(summary.skipped_total(), 0);
    }

    /// A forge listing one run with `artifacts`, each with its archive
    /// (gone when `None`), and a job for each of `logs`, whose log it is
    /// (gone when `None`).
    struct Kept {
        artifacts: Vec<(Artifact, Option<Vec<u8>>)>,
        logs: Vec<Option<&'static str>>,
    }

    /// An artifact listed with an archive of 64 bytes, or `size`.
    fn kept(id: u64, name: &str, expired: bool, size: Option<u64>) -> Artifact {
        Artifact {
            id,
            name: Tainted::raw(name),
            expired,
            size_in_bytes: Some(size.unwrap_or(64)),
        }
    }

    impl Forge for Kept {
        fn runs(&self) -> Result<Vec<Run>, ForgeError> {
            Ok(vec![run(1, 1)])
        }
        fn jobs(&self, _: &Run) -> Result<Vec<Job>, ForgeError> {
            Ok((0..self.logs.len() as u64)
                .map(|id| Job {
                    id,
                    name: Tainted::raw(format!("job {id}")),
                    url: format!("https://forge.example/job/{id}"),
                })
                .collect())
        }
        fn artifacts(&self, _: &Run) -> Result<Vec<Artifact>, ForgeError> {
            Ok(self.artifacts.iter().map(|(a, _)| a.clone()).collect())
        }
        fn job_log(&self, job: &Job) -> Result<Fetched, ForgeError> {
            Ok(match self.logs[job.id as usize] {
                Some(log) => Fetched::Got(log.as_bytes().to_vec()),
                None => Fetched::Gone,
            })
        }
        fn artifact_archive(&self, artifact: &Artifact) -> Result<Fetched, ForgeError> {
            let (_, archive) = self
                .artifacts
                .iter()
                .find(|(a, _)| a.id == artifact.id)
                .unwrap();
            Ok(archive.clone().map_or(Fetched::Gone, Fetched::Got))
        }
        fn run_identity(&self, run: &Run) -> String {
            format!("{} {}", run.id, run.attempt)
        }
        fn describe(&self) -> String {
            "kept".to_owned()
        }
    }

    /// The `lein test` log of the job that wrote [`junit_archive`]'s
    /// JUnit, naming its one failing test.
    const CHAIN_LOG: &str = "lein test widgets.chain-test\n\n\
        lein test :only widgets.chain-test/links-snap\n\n\
        FAIL in (links-snap) (chain_test.clj:9)\n\
        expected: 3\n  actual: 2\n\n\
        Ran 3 tests containing 3 assertions.\n1 failures, 0 errors.\n";

    /// The artifact holding [`junit_archive`].
    fn junit_kept() -> (Artifact, Option<Vec<u8>>) {
        (kept(3, "junit", false, None), Some(junit_archive()))
    }

    #[test]
    fn test_backfill_junit_run_with_a_job_whose_log_its_junit_leaves_out_is_partial() {
        let read = |logs| {
            backfilled_one(&Kept {
                artifacts: vec![junit_kept()],
                logs,
            })
        };
        // Its jobs log only tests its JUnit names, or none: whole.
        assert_eq!(read(vec![Some(CHAIN_LOG)]), (false, 3));
        assert_eq!(read(vec![Some(CHAIN_LOG), Some(NO_TESTS)]), (false, 3));
        // A second job, with only a log, ran a test its JUnit leaves out.
        assert_eq!(read(vec![Some(CHAIN_LOG), Some(WHOLE_NEXTEST)]), (true, 3));
        // One named as a test of its JUnit is, but in another suite.
        let other_suite = "    Starting 1 test across 1 binary\n\
                           \x20       PASS [   0.004s] crate-a links-snap\n\
                           \x20    Summary [   0.010s] 1 test run: 1 passed, 0 skipped\n";
        assert_eq!(read(vec![Some(CHAIN_LOG), Some(other_suite)]), (true, 3));
        // Its one job logs a test its JUnit names and another of its suite
        // it does not.
        let one_more = "lein test widgets.chain-test\n\n\
            lein test :only widgets.chain-test/links-snap\n\n\
            FAIL in (links-snap) (chain_test.clj:9)\n\
            expected: 3\n  actual: 2\n\n\
            lein test :only widgets.chain-test/links-fray\n\n\
            FAIL in (links-fray) (chain_test.clj:21)\n\
            expected: 1\n  actual: 0\n\n\
            Ran 4 tests containing 4 assertions.\n2 failures, 0 errors.\n";
        assert_eq!(read(vec![Some(one_more)]), (true, 3));
        // A second job whose log is gone, cut off or unreadable, may have.
        assert_eq!(read(vec![Some(CHAIN_LOG), None]), (true, 3));
        let cut_off = "    Starting 3 tests across 1 binary\n\
                       \x20       PASS [   0.003s] crate-a passes\n";
        assert_eq!(read(vec![Some(CHAIN_LOG), Some(cut_off)]), (true, 3));
        let unreadable = "    Starting 2 tests across 1 binary\n\
                          \x20       PASS [   0.003s] crate-a passes\n\
                          \x20    Summary [   0.010s] 2 tests run: 2 passed, 0 skipped\n";
        assert_eq!(read(vec![Some(CHAIN_LOG), Some(unreadable)]), (true, 3));
    }

    #[test]
    fn test_backfill_junit_run_past_a_second_artifact_gone_when_downloaded_is_partial() {
        let forge = Kept {
            artifacts: vec![junit_kept(), (kept(4, "junit-2", false, None), None)],
            logs: vec![Some(CHAIN_LOG)],
        };
        // Listed, not as expired, it came back gone: its JUnit is left out.
        assert_eq!(backfilled_one(&forge), (true, 3));
    }

    #[test]
    fn test_backfill_junit_run_past_an_unreadable_junit_file_is_partial_though_its_logs_name_no_more(
    ) {
        let broken = (
            kept(4, "junit-2", false, None),
            Some(stored_zip(&[("junit/broken.xml", "<testsuite><testcase")])),
        );
        let forge = Kept {
            artifacts: vec![junit_kept(), broken],
            logs: vec![Some(CHAIN_LOG)],
        };
        assert_eq!(backfilled_one(&forge), (true, 3));
    }

    #[test]
    fn test_backfill_junit_run_past_a_second_artifact_expired_is_partial_only_when_a_log_names_more(
    ) {
        let read = |second, logs| {
            backfilled_one(&Kept {
                artifacts: vec![junit_kept(), second],
                logs,
            })
        };
        // An artifact expired as its retention says, under the cap or over
        // it: its jobs' logs say whether the JUnit is whole.
        let huge = Some(zip::MAX_WANTED + 1);
        for (name, size) in [("junit-2", None), ("huge", huge)] {
            let expired = || (kept(4, name, true, size), None);
            assert_eq!(read(expired(), vec![Some(CHAIN_LOG)]), (false, 3));
            assert_eq!(
                read(expired(), vec![Some(CHAIN_LOG), Some(WHOLE_NEXTEST)]),
                (true, 3)
            );
        }
    }

    #[test]
    fn test_backfill_run_read_from_logs_past_an_unreadable_artifact_is_partial_for_it() {
        // The logs, kept in another artifact or a job's, name every test
        // they ran: the unreadable artifact's left out makes it partial.
        let unreadable = (kept(3, "junit", false, None), Some(b"not a zip".to_vec()));
        let nextest = (
            kept(4, "nextest-output", false, None),
            Some(stored_zip(&[("nextest.log", WHOLE_NEXTEST)])),
        );
        let forge = Kept {
            artifacts: vec![unreadable.clone(), nextest],
            logs: Vec::new(),
        };
        assert_eq!(backfilled_one(&forge), (true, 1));
        let forge = Kept {
            artifacts: vec![unreadable],
            logs: vec![Some(WHOLE_NEXTEST)],
        };
        assert_eq!(backfilled_one(&forge), (true, 1));
        // A JUnit file unreadable in an artifact readable otherwise too.
        let broken = (
            kept(3, "junit", false, None),
            Some(stored_zip(&[("junit/broken.xml", "<testsuite><testcase")])),
        );
        let forge = Kept {
            artifacts: vec![broken],
            logs: vec![Some(WHOLE_NEXTEST)],
        };
        assert_eq!(backfilled_one(&forge), (true, 1));
    }

    #[test]
    fn test_backfill_run_read_from_job_logs_past_one_gone_is_partial() {
        let read = |logs| {
            backfilled_one(&Kept {
                artifacts: Vec::new(),
                logs,
            })
        };
        assert_eq!(read(vec![Some(WHOLE_NEXTEST), Some(NO_TESTS)]), (false, 1));
        assert_eq!(read(vec![Some(WHOLE_NEXTEST), None]), (true, 1));
        assert_eq!(read(vec![None, Some(WHOLE_NEXTEST)]), (true, 1));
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
