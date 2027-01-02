//! Data-only SQLite snapshots. Input SQL is never executed as SQL.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use rusqlite::{config::DbConfig, params, Connection, OpenFlags};

use super::{GroupOverlap, MergeReport};
#[cfg(test)]
use crate::junit::Outcome;
use crate::report_key::ReportKey;
use crate::store::{self, Store, APPLICATION_ID, SCHEMA_VERSION};
use crate::tainted::Tainted;

mod dictionary;
mod frozen;
pub(super) mod packed;
mod text;

use dictionary::{DictionaryBuilder, TestDictionary, TestId, TestKey};
use frozen::{
    FrozenBytes, FrozenFiles, FrozenReports, FrozenResults, FrozenRuns, ResultRow, Run, RunMetadata,
};
use text::FrozenText;

#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error("history operation cancelled")]
    Cancelled,
    #[error("snapshot I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("snapshot SQLite error: {0}")]
    Sqlite(Tainted),
    #[error("invalid history snapshot: {0}")]
    Invalid(&'static str),
    #[error("the history store has no run with history id {0}")]
    MissingRun(String),
    #[error("could not create canonical history snapshot: {0}")]
    Store(#[from] crate::store::StoreError),
}

impl From<rusqlite::Error> for SnapshotError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(Tainted::raw(error.to_string()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RunMetadataBuilder {
    history_id: FrozenText,
    commit: Option<FrozenText>,
    source: FrozenText,
    at: FrozenText,
    partial: i64,
    branch: Option<FrozenText>,
    tag: Option<FrozenText>,
    ci_run: Option<FrozenText>,
    started_at: FrozenText,
}

impl RunMetadataBuilder {
    fn from_frozen(metadata: &RunMetadata) -> Self {
        Self {
            history_id: metadata.history_id().clone(),
            commit: metadata.commit().cloned(),
            source: metadata.source().clone(),
            at: metadata.at().clone(),
            partial: metadata.partial(),
            branch: metadata.branch().cloned(),
            tag: metadata.tag().cloned(),
            ci_run: metadata.ci_run().cloned(),
            started_at: metadata.started_at().clone(),
        }
    }

    /// Refuse what no store holds, but for the history id: a run from before
    /// schema 4 has none until it is given one.
    fn check(&self) -> Result<(), SnapshotError> {
        if ![0, 1].contains(&self.partial) || (self.branch.is_some() && self.tag.is_some()) {
            return Err(invalid("invalid run id, partial flag, or branch/tag"));
        }
        if self
            .ci_run
            .as_ref()
            .is_some_and(|ci_run| !lower_hex(ci_run, 64))
        {
            return Err(invalid("run CI run must be 64 lowercase hex digits"));
        }
        Ok(())
    }

    fn check_history_id(&self) -> Result<(), SnapshotError> {
        if crate::store::is_history_id(self.history_id.as_str()) {
            Ok(())
        } else {
            Err(invalid("run history id must be 32 lowercase hex digits"))
        }
    }

    /// Refuse `report` as this run's unless it is of this run's commit and
    /// not among those `seen`, to which it is added.
    fn check_report(
        &self,
        report: &ReportKey,
        seen: &mut BTreeSet<ReportKey>,
    ) -> Result<(), SnapshotError> {
        let namespace = report.namespace();
        let matches = match self.commit.as_ref() {
            None => namespace.is_empty(),
            Some(commit) => !namespace.is_empty() && commit.as_str() == namespace,
        };
        if !matches {
            return Err(invalid(
                "report membership namespace disagrees with run commit",
            ));
        }
        if !seen.insert(report.clone()) {
            return Err(invalid("duplicate report membership"));
        }
        Ok(())
    }

    fn freeze(self) -> RunMetadata {
        RunMetadata::new(
            self.history_id,
            self.commit,
            self.source,
            self.at,
            self.partial,
            self.branch,
            self.tag,
        )
        .with_ci_run(self.ci_run)
        .with_started_at(self.started_at)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RunBuilder {
    metadata: RunMetadataBuilder,
    files: Vec<(i64, FrozenBytes)>,
    results: Vec<ResultRow>,
    reports: Vec<ReportKey>,
}

impl RunBuilder {
    fn freeze(self) -> Run {
        Run::new(
            self.metadata.freeze(),
            FrozenFiles::from_vec(self.files),
            FrozenResults::from_vec(self.results),
            FrozenReports::from_vec(self.reports),
        )
    }
}

fn freeze_runs(builders: impl ExactSizeIterator<Item = RunBuilder>) -> FrozenRuns {
    // Reserve the completed run vector once; it never grows beside the live
    // builder map/vector. Box shrinking happens only after that input is gone.
    let mut runs = Vec::with_capacity(builders.len());
    runs.extend(builders.map(RunBuilder::freeze));
    FrozenRuns::from_vec(runs)
}

/// The tests and runs of a history. Each run's results are in the order of
/// their tests' keys, whatever the dictionary's own order.
pub(super) struct Data {
    tests: TestDictionary,
    runs: FrozenRuns,
}

impl Default for Data {
    fn default() -> Self {
        Self {
            tests: DictionaryBuilder::default().freeze(),
            runs: freeze_runs(std::iter::empty()),
        }
    }
}

impl Data {
    /// These tests and runs as they would load from the snapshot [`write()`]
    /// makes of them, without making one: refused if that would be, and in
    /// the same order.
    fn settle(tests: TestDictionary, mut runs: Vec<RunBuilder>) -> Result<Self, SnapshotError> {
        let ranks = tests.ranks();
        let mut identities = HashSet::new();
        let mut reports = BTreeSet::new();
        for run in &mut runs {
            run.metadata.check()?;
            run.metadata.check_history_id()?;
            if !identities.insert(run.metadata.history_id.clone()) {
                return Err(invalid("two runs have one history id"));
            }
            for report in &run.reports {
                run.metadata.check_report(report, &mut reports)?;
            }
            run.files.sort_by_key(|(position, _)| *position);
            if run.files.first().is_some_and(|(position, _)| *position < 0)
                || run.files.windows(2).any(|pair| pair[0].0 == pair[1].0)
            {
                return Err(invalid("invalid run file position"));
            }
            for result in &run.results {
                if result.test().index() >= ranks.len() {
                    return Err(invalid("unknown test"));
                }
                if result.duration().is_some_and(|duration| duration < 0) {
                    return Err(invalid("invalid outcome or duration"));
                }
            }
            sort_results(&mut run.results, &ranks);
            if run
                .results
                .windows(2)
                .any(|pair| pair[0].test() == pair[1].test())
            {
                return Err(invalid("a run has two results for one test"));
            }
        }
        runs.sort_unstable_by(|a, b| {
            (&a.metadata.at, &a.metadata.history_id).cmp(&(&b.metadata.at, &b.metadata.history_id))
        });
        Ok(Self {
            tests,
            runs: freeze_runs(runs.into_iter()),
        })
    }

    /// The history id of each run, in order.
    pub(super) fn history_ids(&self) -> impl Iterator<Item = &str> {
        self.runs
            .iter()
            .map(|run| run.metadata().history_id().as_str())
    }

    /// The [`RunHead`] of each run, in order.
    pub(super) fn run_heads(&self) -> Vec<RunHead> {
        let text = |text: Option<&FrozenText>| text.map(|text| text.as_str().to_owned());
        self.runs
            .iter()
            .map(|run| {
                let metadata = run.metadata();
                RunHead {
                    history_id: metadata.history_id().as_str().to_owned(),
                    branch: text(metadata.branch()),
                    commit: text(metadata.commit()),
                    ci_run: text(metadata.ci_run()),
                }
            })
            .collect()
    }
}

/// Sort one run's results by their tests' `ranks`.
fn sort_results(results: &mut [ResultRow], ranks: &[usize]) {
    results.sort_unstable_by_key(|result| ranks[result.test().index()]);
}

fn lower_hex(text: &FrozenText, length: usize) -> bool {
    text.len() == length
        && text
            .as_str()
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn invalid(why: &'static str) -> SnapshotError {
    SnapshotError::Invalid(why)
}

type SchemaObject = (String, String, String, Option<String>);

fn schema(conn: &Connection) -> Result<Vec<SchemaObject>, SnapshotError> {
    let mut stmt =
        conn.prepare("SELECT type,name,tbl_name,sql FROM sqlite_schema ORDER BY type,name")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The suffixes SQLite appends to a database's own path to name the
/// sidecar files that hold part of its live state: the write-ahead log,
/// its shared-memory index, and a rollback journal.
pub(crate) const SIDECAR_SUFFIXES: [&str; 3] = ["-wal", "-shm", "-journal"];

pub(crate) fn check_sidecars(path: &Path) -> Result<(), SnapshotError> {
    for suffix in SIDECAR_SUFFIXES {
        let mut sidecar = path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(Path::new(&sidecar)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(invalid(
                    "snapshot must be standalone: SQLite sidecar exists",
                ));
            }
        }
    }
    Ok(())
}

fn check_output(path: &Path) -> Result<(), SnapshotError> {
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
        Ok(metadata) if metadata.is_file() => (),
        Ok(_) => {
            return Err(invalid(
                "snapshot destination must be a regular non-symlink file",
            ));
        }
    }
    // Never remove sidecars: they may belong to a live database. Replacing only
    // its main inode would leave another reader observing the previous WAL.
    check_sidecars(path)
}

fn open_checked(path: &Path) -> Result<(Connection, i64), SnapshotError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(invalid("expected a regular SQLite file"));
    }
    check_sidecars(path)?;
    let conn = Connection::open_with_flags(
        store::as_plain_file(path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    // One read transaction covers schema validation and every subsequent query.
    conn.execute_batch("BEGIN")?;
    let version = checked_connection_version(&conn)?;
    Ok((conn, version))
}

fn checked_connection_version(conn: &Connection) -> Result<i64, SnapshotError> {
    let app: i32 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if app != APPLICATION_ID {
        return Err(invalid("application id mismatch"));
    }
    if !(1..=SCHEMA_VERSION).contains(&version) {
        return Err(invalid("unsupported snapshot schema version"));
    }
    let expected = store::canonical_schema(version)?;
    if schema(conn)? != schema(&expected)? {
        return Err(invalid(
            "schema does not exactly match this greenshift release",
        ));
    }
    let check: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
    if check != "ok" {
        return Err(invalid("SQLite integrity check failed"));
    }
    if conn
        .prepare("PRAGMA foreign_key_check")?
        .query([])?
        .next()?
        .is_some()
    {
        return Err(invalid("broken foreign key"));
    }
    Ok(version)
}

fn borrowed_text<'row>(
    row: &'row rusqlite::Row<'_>,
    column: usize,
) -> Result<&'row str, SnapshotError> {
    row.get_ref(column)?
        .as_str()
        .map_err(|_| invalid("expected UTF-8 text field"))
}

fn frozen_text(row: &rusqlite::Row<'_>, column: usize) -> Result<FrozenText, SnapshotError> {
    let text = borrowed_text(row, column)?;
    Ok(FrozenText::copy_from(text))
}

fn optional_text(
    row: &rusqlite::Row<'_>,
    column: usize,
) -> Result<Option<FrozenText>, SnapshotError> {
    if matches!(row.get_ref(column)?, rusqlite::types::ValueRef::Null) {
        Ok(None)
    } else {
        frozen_text(row, column).map(Some)
    }
}

/// The history in the snapshot or store at `path`, validated as by
/// [`validate`].
pub(super) fn load(path: &Path) -> Result<Data, SnapshotError> {
    let (conn, version) = open_checked(path)?;
    load_connection(&conn, version)
}

fn load_connection(conn: &Connection, version: i64) -> Result<Data, SnapshotError> {
    let (tests, runs) = load_runs(conn, version)?;
    Ok(Data {
        tests,
        runs: freeze_runs(runs.into_values()),
    })
}

/// Every run keyed by its row id in this database, which names it only here.
fn load_runs(
    conn: &Connection,
    version: i64,
) -> Result<(TestDictionary, BTreeMap<i64, RunBuilder>), SnapshotError> {
    // Normalize repeated test keys rather than expanding their text per result.
    // There is intentionally no arbitrary history size/allocation limit. Inputs
    // remain capable of exhausting memory, disk or CPU; see the design notes.
    let mut test_ids = HashMap::new();
    let mut dictionary = DictionaryBuilder::default();
    let mut stmt = conn.prepare("SELECT id,suite,name FROM tests ORDER BY id")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let suite = borrowed_text(row, 1)?;
        let name = borrowed_text(row, 2)?;
        if id <= 0 {
            return Err(invalid("test id must be positive"));
        }
        let local = dictionary.insert(TestKey::new(
            FrozenText::copy_from(suite),
            FrozenText::copy_from(name),
        ));
        test_ids.insert(id, local);
    }
    let tests = dictionary.freeze();
    let mut runs = BTreeMap::new();
    // A run from before schema 7 started, as far as is known, when it was
    // recorded: read as if migrated, so a run keeps one identity's contents
    // whichever schema it is read at.
    let run_sql = match version {
        1 => "SELECT id,commit_sha,source,ingested_at,0,NULL,NULL,NULL,NULL,ingested_at FROM runs ORDER BY id",
        2 => "SELECT id,commit_sha,source,ingested_at,partial,NULL,NULL,NULL,NULL,ingested_at FROM runs ORDER BY id",
        3 => {
            "SELECT id,commit_sha,source,ingested_at,partial,branch,tag,NULL,NULL,ingested_at FROM runs ORDER BY id"
        }
        4 | 5 => {
            "SELECT id,commit_sha,source,ingested_at,partial,branch,tag,history_id,NULL,ingested_at FROM runs ORDER BY id"
        }
        6 => {
            "SELECT id,commit_sha,source,ingested_at,partial,branch,tag,history_id,ci_run,ingested_at FROM runs ORDER BY id"
        }
        _ => {
            "SELECT id,commit_sha,source,ingested_at,partial,branch,tag,history_id,ci_run,coalesce(started_at,ingested_at) FROM runs ORDER BY id"
        }
    };
    let mut stmt = conn.prepare(run_sql)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let history_id = match optional_text(row, 7)? {
            Some(identity) => identity,
            None => FrozenText::copy_from(""),
        };
        let metadata = RunMetadataBuilder {
            history_id,
            commit: optional_text(row, 1)?,
            source: frozen_text(row, 2)?,
            at: frozen_text(row, 3)?,
            partial: row.get(4)?,
            branch: optional_text(row, 5)?,
            tag: optional_text(row, 6)?,
            ci_run: optional_text(row, 8)?,
            started_at: frozen_text(row, 9)?,
        };
        if id <= 0 {
            return Err(invalid("invalid run id, partial flag, or branch/tag"));
        }
        metadata.check()?;
        if version >= 4 {
            metadata.check_history_id()?;
        }
        runs.insert(
            id,
            RunBuilder {
                metadata,
                files: Vec::new(),
                results: Vec::new(),
                reports: Vec::new(),
            },
        );
    }
    let mut stmt =
        conn.prepare("SELECT run_id,position,path FROM run_files ORDER BY run_id,position")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let position: i64 = row.get(1)?;
        let path = row
            .get_ref(2)?
            .as_blob()
            .map_err(|_| invalid("expected binary run file path"))?;
        if position < 0 {
            return Err(invalid("invalid run file position"));
        }
        let run = runs
            .get_mut(&id)
            .ok_or_else(|| invalid("unknown run for file"))?;
        if run.files.capacity() == 0 {
            run.files.reserve_exact(1);
        }
        run.files.push((position, FrozenBytes::copy_from(path)));
    }
    let mut stmt = conn.prepare(
        "SELECT run_id,test_id,outcome,duration_ms FROM results ORDER BY run_id,test_id",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let run_id: i64 = row.get(0)?;
        let test_id: i64 = row.get(1)?;
        let outcome = borrowed_text(row, 2)?;
        let duration: Option<i64> = row.get(3)?;
        let parsed_outcome =
            store::stored_outcome(outcome).ok_or_else(|| invalid("invalid outcome or duration"))?;
        if duration.is_some_and(|d| d < 0) {
            return Err(invalid("invalid outcome or duration"));
        }
        let test = *test_ids
            .get(&test_id)
            .ok_or_else(|| invalid("unknown test"))?;
        let run = runs
            .get_mut(&run_id)
            .ok_or_else(|| invalid("unknown run for result"))?;
        if run.results.capacity() == 0 {
            run.results.reserve_exact(1);
        }
        run.results
            .push(ResultRow::new(test, parsed_outcome, duration));
    }
    if version >= 5 {
        let mut seen = BTreeSet::new();
        let mut stmt = conn.prepare("SELECT run_id,namespace,fingerprint_version,digest FROM report_memberships ORDER BY run_id,namespace,fingerprint_version,digest")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            let namespace = borrowed_text(row, 1)?;
            let report = ReportKey::new(namespace, row.get(2)?, borrowed_text(row, 3)?)
                .map_err(|_| invalid("invalid report membership key"))?;
            let run = runs
                .get_mut(&id)
                .ok_or_else(|| invalid("unknown run for report membership"))?;
            run.metadata.check_report(&report, &mut seen)?;
            run.reports.push(report);
        }
    }
    if version < 4 {
        for (id, identity) in store::legacy_run_identities(conn)? {
            runs.get_mut(&id)
                .ok_or_else(|| invalid("legacy identity has no run"))?
                .metadata
                .history_id = FrozenText::new(identity);
        }
    }
    let ranks = tests.ranks();
    for run in runs.values_mut() {
        sort_results(&mut run.results, &ranks);
    }
    Ok((tests, runs))
}

/// Reject any snapshot that is not canonical greenshift data.
pub fn validate(path: &Path) -> Result<(), SnapshotError> {
    load(path).map(|_| ())
}

/// [`validate`], for a snapshot read from history, which greenshift wrote:
/// it also rejects one holding a store's own bookkeeping, the runs
/// `backfill` skipped, which no snapshot carries. A restore into no store
/// keeps the snapshot as the store, so such rows would be taken as its own.
pub fn validate_published(path: &Path) -> Result<(), SnapshotError> {
    load_published(path).map(|_| ())
}

/// The history in the snapshot at `path`, validated as by
/// [`validate_published`].
pub(super) fn load_published(path: &Path) -> Result<Data, SnapshotError> {
    let (conn, version) = open_checked(path)?;
    let data = load_connection(&conn, version)?;
    if version >= 8
        && conn.query_row("SELECT EXISTS (SELECT 1 FROM backfill_skips)", [], |r| {
            r.get::<_, bool>(0)
        })?
    {
        return Err(invalid("snapshot carries runs backfill skipped"));
    }
    Ok(data)
}

/// The history ids of the runs a valid snapshot holds, in row order. Like
/// [`validate`], it rejects any snapshot that is not canonical greenshift data,
/// so each id is 32 lowercase hex digits: safe as one Git ref name component.
pub fn history_ids(path: &Path) -> Result<Vec<String>, SnapshotError> {
    Ok(load(path)?.history_ids().map(str::to_owned).collect())
}

/// What names a run a snapshot holds, and where it ran: its history id,
/// branch, commit and the CI run attempt it was recorded in (its digest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunHead {
    pub history_id: String,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub ci_run: Option<String>,
}

/// The [`RunHead`] of each run a valid snapshot holds, in row order,
/// validated as by [`history_ids`].
pub fn run_heads(path: &Path) -> Result<Vec<RunHead>, SnapshotError> {
    Ok(load(path)?.run_heads())
}

/// Whether [`write()`] may replace a file already at its output.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    /// Replace an existing regular file atomically.
    Replace,
    /// Write only if nothing is at the output, checked atomically as the
    /// file is put there: an existing file is an error and is left alone.
    Free,
}

fn write(data: &Data, output: &Path, destination: Destination) -> Result<(), SnapshotError> {
    check_output(output)?;
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temporary = tempfile::NamedTempFile::new_in(parent)?;
    drop(Store::open(temporary.path())?);
    let mut conn = Connection::open(store::as_plain_file(temporary.path()))?;
    // `validate` checks every row written here.
    conn.pragma_update(None, "foreign_keys", false)?;
    // The file is thrown away unless all of it is written, validated and
    // synced below, so it needs no rollback journal of its own; the cache
    // is what the index of results by test is sorted in.
    conn.pragma_update(None, "journal_mode", "OFF")?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    conn.pragma_update(None, "cache_size", -65_536)?;
    let tx = conn.transaction()?;
    insert_data(&tx, data)?;
    tx.commit()?;
    drop(conn);
    validate(temporary.path())?;
    temporary.as_file().sync_all()?;
    check_output(output)?;
    match destination {
        Destination::Replace => temporary.persist(output),
        Destination::Free => temporary.persist_noclobber(output),
    }
    .map_err(|error| SnapshotError::Io(error.error))?;
    Ok(())
}

/// Insert all of `data` into empty tables, unchecked but for types, `NOT
/// NULL` and uniqueness. The caller must turn foreign keys off first, which a
/// transaction cannot, and must load every row back before it keeps any:
/// that makes each check skipped here, over all rows at once.
fn insert_data(conn: &Connection, data: &Data) -> Result<(), SnapshotError> {
    // Results come in the order of their table but in no order of the index
    // by test, so the index is built once they are all there.
    let index: String = conn.query_row(
        "SELECT sql FROM sqlite_schema WHERE type='index' AND name='results_by_test'",
        [],
        |row| row.get(0),
    )?;
    conn.execute_batch("DROP INDEX results_by_test")?;
    conn.pragma_update(None, "ignore_check_constraints", true)?;
    insert_rows(conn, data)?;
    conn.pragma_update(None, "ignore_check_constraints", false)?;
    conn.execute_batch(&index)?;
    Ok(())
}

fn insert_rows(conn: &Connection, data: &Data) -> Result<(), SnapshotError> {
    // Each statement is prepared once: a restore writes every result there is.
    let mut add_test = conn.prepare("INSERT INTO tests(suite,name) VALUES (?1,?2)")?;
    let mut add_run = conn.prepare("INSERT INTO runs(commit_sha,source,ingested_at,partial,branch,tag,history_id,ci_run,started_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)")?;
    let mut add_report = conn.prepare("INSERT INTO report_memberships(run_id,namespace,fingerprint_version,digest) VALUES (?1,?2,?3,?4)")?;
    let mut add_file =
        conn.prepare("INSERT INTO run_files(run_id,position,path) VALUES (?1,?2,?3)")?;
    let mut add_result = conn
        .prepare("INSERT INTO results(run_id,test_id,outcome,duration_ms) VALUES (?1,?2,?3,?4)")?;
    for key in data.tests.iter() {
        add_test.execute(params![key.suite().as_str(), key.name().as_str()])?;
    }
    let mut chronological: Vec<_> = data.runs.iter().collect();
    chronological.sort_unstable_by(|a, b| {
        (a.metadata().at(), a.metadata().history_id())
            .cmp(&(b.metadata().at(), b.metadata().history_id()))
    });
    for run in chronological {
        let metadata = run.metadata();
        let id = add_run.insert(params![
            metadata.commit().map(FrozenText::as_str),
            metadata.source().as_str(),
            metadata.at().as_str(),
            metadata.partial(),
            metadata.branch().map(FrozenText::as_str),
            metadata.tag().map(FrozenText::as_str),
            metadata.history_id().as_str(),
            metadata.ci_run().map(FrozenText::as_str),
            metadata.started_at().as_str()
        ])?;
        for report in run.reports().as_slice() {
            add_report.execute(params![
                id,
                report.namespace(),
                report.version(),
                report.digest()
            ])?;
        }
        for (position, path) in run.files().iter() {
            add_file.execute(params![id, position, path.as_bytes()])?;
        }
        for result in run.results().iter() {
            data.tests
                .get(result.test())
                .ok_or_else(|| invalid("result test missing from snapshot"))?;
            let test = i64::try_from(result.test().index() + 1)
                .map_err(|_| invalid("test id exceeds SQLite range"))?;
            add_result.execute(params![
                id,
                test,
                result.outcome().as_str(),
                result.duration()
            ])?;
        }
    }
    Ok(())
}

/// Export one consistent read transaction into a standalone canonical database.
/// Existing output is replaced atomically only after complete validation.
pub fn snapshot(db: &Path, output: &Path) -> Result<(), SnapshotError> {
    write(&load(db)?, output, Destination::Replace)
}

/// Export only the run with history id `history_id` in `db`: its metadata
/// (branch and tag included), files, results, report memberships, and just
/// the tests its results name. Merging the export adds that one run; merging
/// it again adds nothing, since the run keeps its history id. The run is found
/// by its history id, not its row id, as a restore into `db` by another
/// process renumbers the rows. Unlike [`snapshot`], it never replaces
/// anything: an `output` that is already occupied, `db` itself included, is
/// an error and is left as it was.
pub fn snapshot_run(db: &Path, history_id: &str, output: &Path) -> Result<(), SnapshotError> {
    let (conn, version) = open_checked(db)?;
    let (tests, runs) = load_runs(&conn, version)?;
    drop(conn);
    let mut run = runs
        .into_values()
        .find(|run| run.metadata.history_id.as_str() == history_id)
        .ok_or_else(|| SnapshotError::MissingRun(history_id.to_owned()))?;
    // `load_runs` sorts `run.results` by test key, so the run's own
    // dictionary is built in key order.
    let mut builder = DictionaryBuilder::default();
    let mut results = Vec::with_capacity(run.results.len());
    for result in &run.results {
        let key = tests
            .get(result.test())
            .ok_or_else(|| invalid("result test missing from snapshot"))?;
        let test = builder.insert(key.clone());
        results.push(ResultRow::new(test, result.outcome(), result.duration()));
    }
    run.results = results;
    let data = Data {
        tests: builder.freeze(),
        runs: freeze_runs(std::iter::once(run)),
    };
    write(&data, output, Destination::Free)
}

/// `runs` with each result's test replaced by the one `mapping` has for it,
/// which must have the same key: the results stay in key order.
fn remap_runs(runs: &FrozenRuns, mapping: &[TestId]) -> Result<Vec<RunBuilder>, SnapshotError> {
    let mut remapped = Vec::with_capacity(runs.len());
    for run in runs.iter() {
        let mut results = Vec::with_capacity(run.results().len());
        for result in run.results().iter() {
            let test = *mapping
                .get(result.test().index())
                .ok_or_else(|| invalid("result test missing from snapshot"))?;
            results.push(ResultRow::new(test, result.outcome(), result.duration()));
        }
        let mut files = Vec::with_capacity(run.files().len());
        files.extend(run.files().iter().cloned());
        remapped.push(RunBuilder {
            metadata: RunMetadataBuilder::from_frozen(run.metadata()),
            files,
            results,
            reports: run.reports().as_slice().to_vec(),
        });
    }
    Ok(remapped)
}

/// Merge destination-first without treating SQLite's local row ids as identity.
/// Genuine independent executions remain distinct. Keyed imports deduplicate by
/// membership; entire partially overlapping incoming groups are excluded and
/// reported. Conflicting contents for any shared retained identity are rejected.
pub fn merge(current: &Path, incoming: &Path, output: &Path) -> Result<MergeReport, SnapshotError> {
    let data = load(current)?;
    let other = load(incoming)?;
    let (data, report) = union(data, other)?;
    write(&data, output, Destination::Replace)?;
    Ok(report)
}

/// The merge behind [`merge`], in memory. Its result is as if loaded from
/// the snapshot `merge` writes. An input given by value is freed once read.
pub(super) fn union(
    first: impl Borrow<Data>,
    second: impl Borrow<Data>,
) -> Result<(Data, MergeReport), SnapshotError> {
    let (data, other): (&Data, &Data) = (first.borrow(), second.borrow());
    let mut keys = BTreeSet::new();
    for key in data.tests.iter().chain(other.tests.iter()) {
        if !keys.contains(key) {
            keys.insert(key.clone());
        }
    }
    let mut builder = DictionaryBuilder::default();
    for key in keys {
        builder.insert(key);
    }
    let remap = |dictionary: &TestDictionary| {
        dictionary
            .iter()
            .map(|key| {
                builder
                    .id_for(key)
                    .ok_or_else(|| invalid("test missing from merged dictionary"))
            })
            .collect::<Result<Vec<_>, SnapshotError>>()
    };
    let kept = remap(&data.tests)?;
    let added = remap(&other.tests)?;
    let mut merged = builder.freeze();
    let mut runs = remap_runs(&data.runs, &kept)?;
    let incoming = remap_runs(&other.runs, &added)?;
    drop(first);
    drop(second);
    drop(added);
    let mut replay_only_tests = BTreeSet::new();
    {
        let known: HashMap<_, _> = runs
            .iter()
            .map(|run| (run.metadata.history_id.as_str(), run))
            .collect();
        // Full equality for every retained shared UUID precedes any key skip.
        for run in &incoming {
            match known.get(run.metadata.history_id.as_str()) {
                Some(existing) if **existing != *run => {
                    return Err(invalid("one run identity has conflicting contents"));
                }
                Some(_) => (),
                None => (),
            }
        }
    }
    let retained_ids: BTreeSet<_> = runs
        .iter()
        .map(|run| run.metadata.history_id.clone())
        .collect();
    // This is the reverse-direction limitation, not an attempt to split or
    // reconcile groups. In restore, these local groups cannot be fully merged
    // back into the fetched source under its existing membership ownership.
    let retained_groups = {
        let source_keys: BTreeSet<_> = incoming.iter().flat_map(|run| run.reports.iter()).collect();
        runs.iter()
            .filter_map(|run| {
                let seen = run
                    .reports
                    .iter()
                    .filter(|key| source_keys.contains(*key))
                    .count();
                (seen != 0 && seen != run.reports.len()).then(|| {
                    GroupOverlap::from_validated_id(
                        run.metadata.history_id.as_str(),
                        run.reports.len() - seen,
                    )
                })
            })
            .collect()
    };
    let mut excluded_groups = Vec::new();
    let mut nonexact_replays = 0;
    let mut metadata_replays = 0;
    let mut owners: BTreeMap<ReportKey, usize> = BTreeMap::new();
    for (index, run) in runs.iter().enumerate() {
        for key in &run.reports {
            owners.insert(key.clone(), index);
        }
    }
    for run in incoming {
        if retained_ids.contains(&run.metadata.history_id) {
            continue;
        }
        if !run.reports.is_empty() {
            let seen = run
                .reports
                .iter()
                .filter(|key| owners.contains_key(*key))
                .count();
            if seen != 0 && seen != run.reports.len() {
                excluded_groups.push(GroupOverlap::from_validated_id(
                    run.metadata.history_id.as_str(),
                    run.reports.len() - seen,
                ));
                replay_only_tests.extend(run.results.iter().map(|result| result.test().index()));
                continue;
            }
            if seen == run.reports.len() {
                let first = owners[&run.reports[0]];
                let exact = runs[first].reports == run.reports;
                if exact && runs[first].results != run.results {
                    return Err(invalid("same report group has conflicting results"));
                }
                let metadata_changed = run.reports.iter().any(|key| {
                    let metadata = &runs[owners[key]].metadata;
                    (
                        metadata.source.as_str(),
                        metadata.partial,
                        &metadata.branch,
                        &metadata.tag,
                    ) != (
                        run.metadata.source.as_str(),
                        run.metadata.partial,
                        &run.metadata.branch,
                        &run.metadata.tag,
                    )
                });
                if metadata_changed {
                    metadata_replays += 1;
                }
                if !exact {
                    nonexact_replays += 1;
                }
                // Non-exact all-seen groups prove membership only, not aggregate
                // equivalence. Destination grouping and all metadata stay intact.
                replay_only_tests.extend(run.results.iter().map(|result| result.test().index()));
                continue;
            }
        }
        let index = runs.len();
        for key in &run.reports {
            owners.insert(key.clone(), index);
        }
        runs.push(run);
    }
    // Preserve every destination key, including historical unused entries. Also
    // preserve keys needed by admitted observations and unrelated input metadata.
    // Only names contributed exclusively by ignored replay results are omitted.
    for test in &kept {
        replay_only_tests.remove(&test.index());
    }
    drop(kept);
    for run in &runs {
        for result in &run.results {
            replay_only_tests.remove(&result.test().index());
        }
    }
    if !replay_only_tests.is_empty() {
        let mut builder = DictionaryBuilder::default();
        let mapping: Vec<_> = merged
            .iter()
            .enumerate()
            .map(|(index, key)| {
                if replay_only_tests.contains(&index) {
                    None
                } else {
                    Some(builder.insert(key.clone()))
                }
            })
            .collect();
        for run in &mut runs {
            for result in &mut run.results {
                let test = mapping
                    .get(result.test().index())
                    .copied()
                    .flatten()
                    .ok_or_else(|| invalid("retained result missing from merged dictionary"))?;
                *result = ResultRow::new(test, result.outcome(), result.duration());
            }
        }
        merged = builder.freeze();
    }
    Ok((
        Data::settle(merged, runs)?,
        MergeReport::new(
            excluded_groups,
            retained_groups,
            nonexact_replays,
            metadata_replays,
        ),
    ))
}

#[cfg(test)]
mod import_tests {
    use super::*;
    use crate::report_key::ReportKeySet;
    use crate::store::NewRun;

    fn record(path: &Path, reports: &[&str]) {
        let mut store = Store::open(path).unwrap();
        let mut cases = Vec::new();
        for report in reports {
            cases.extend(crate::junit::parse_str(report).unwrap().into_cases());
        }
        let keys = ReportKeySet::new(
            reports
                .iter()
                .map(|report| ReportKey::from_bytes(None, report.as_bytes())),
        )
        .unwrap();
        store
            .record_import(
                &NewRun {
                    commit: None,
                    source: "fixture",
                    files: &[],
                    partial: false,
                    branch: None,
                    tag: None,
                    ci_run: None,
                    started_at: None,
                },
                &keys,
                &cases,
            )
            .unwrap();
    }

    const A: &str = r#"<testsuite name="gears"><testcase name="turns" time="0.01"/></testsuite>"#;
    const B: &str = r#"<testsuite name="gears"><testcase name="holds" time="0.02"/></testsuite>"#;

    fn identities(path: &Path) -> Vec<String> {
        Connection::open(path)
            .unwrap()
            .prepare("SELECT history_id FROM runs ORDER BY history_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn dictionary_rows(path: &Path) -> Vec<(String, String)> {
        Connection::open(path)
            .unwrap()
            .prepare("SELECT suite,name FROM tests ORDER BY suite,name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn test_import_snapshot_ignored_replay_does_not_retain_incoming_only_names() {
        for spanning in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let destination = dir.path().join("destination");
            let incoming = dir.path().join("incoming");
            if spanning {
                record(&destination, &[A]);
                record(&destination, &[B]);
                record(&incoming, &[A, B]);
            } else {
                record(&destination, &[A, B]);
                record(&incoming, &[A]);
            }
            Connection::open(&destination)
                .unwrap()
                .execute(
                    "INSERT INTO tests(suite,name) VALUES ('old-unused','keep-destination')",
                    [],
                )
                .unwrap();
            let mut expected = dictionary_rows(&destination);
            let conn = Connection::open(&incoming).unwrap();
            conn.execute(
                "UPDATE tests SET name='ignored-replay-label' WHERE name='turns'",
                [],
            )
            .unwrap();
            // Unrelated existing dictionary metadata is not a historical cleanup
            // target. Only payload contributed exclusively by ignored runs goes.
            conn.execute(
                "INSERT INTO tests(suite,name) VALUES ('orphan','keep-unrelated-input')",
                [],
            )
            .unwrap();
            drop(conn);
            expected.push(("orphan".to_owned(), "keep-unrelated-input".to_owned()));
            expected.sort();
            let before_source = std::fs::read(&incoming).unwrap();
            let before_ids = identities(&destination);
            let output = dir.path().join("merged");
            merge(&destination, &incoming, &output).unwrap();
            assert_eq!(dictionary_rows(&output), expected);
            assert_eq!(identities(&output), before_ids);
            let restored = dir.path().join("restored");
            std::fs::copy(&destination, &restored).unwrap();
            restore_existing(&restored, &incoming, || false).unwrap();
            assert_eq!(dictionary_rows(&restored), expected);
            assert_eq!(identities(&restored), before_ids);
            assert_eq!(std::fs::read(&incoming).unwrap(), before_source);
        }
    }

    #[test]
    fn test_import_snapshot_replay_name_shared_with_admitted_run_is_retained() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("destination");
        let incoming = dir.path().join("incoming");
        record(&destination, &[A, B]);
        record(&incoming, &[A]);
        Connection::open(&incoming)
            .unwrap()
            .execute("UPDATE tests SET name='admitted-label'", [])
            .unwrap();
        let report = crate::junit::parse_str(
            r#"<testsuite name="gears"><testcase name="admitted-label"/></testsuite>"#,
        )
        .unwrap();
        let mut store = Store::open(&incoming).unwrap();
        store
            .record_run(
                &NewRun {
                    commit: None,
                    source: "admitted",
                    files: &[],
                    partial: false,
                    branch: None,
                    tag: None,
                    ci_run: None,
                    started_at: None,
                },
                report.cases(),
            )
            .unwrap();
        drop(store);
        let output = dir.path().join("output");
        merge(&destination, &incoming, &output).unwrap();
        assert!(
            dictionary_rows(&output).contains(&("gears".to_owned(), "admitted-label".to_owned()))
        );
        assert_eq!(identities(&output).len(), 2);
    }

    #[test]
    fn test_import_snapshot_independent_exact_groups_dedupe_and_keep_destination() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        record(&first, &[A, B]);
        record(&second, &[B, A]);
        let first_ids = identities(&first);
        let second_ids = identities(&second);
        assert_ne!(first_ids, second_ids);
        for (destination, incoming, expected, name) in [
            (&first, &second, &first_ids, "merged-first"),
            (&second, &first, &second_ids, "merged-second"),
        ] {
            let output = dir.path().join(name);
            merge(destination, incoming, &output).unwrap();
            assert_eq!(&identities(&output), expected);
            let data = load(&output).unwrap();
            assert_eq!(
                data.runs.iter().next().unwrap().reports().as_slice().len(),
                2
            );
        }
    }

    #[test]
    fn test_import_snapshot_partial_overlap_excludes_whole_group_and_reports_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let combined = dir.path().join("combined");
        let output = dir.path().join("output");
        record(&first, &[A]);
        record(&combined, &[A, B]);
        let before = std::fs::read(&first).unwrap();
        let incoming_before = std::fs::read(&combined).unwrap();
        let first_ids = identities(&first);
        let combined_ids = identities(&combined);
        let report = merge(&first, &combined, &output).unwrap();
        assert_eq!(report.excluded_groups().len(), 1);
        assert_eq!(report.excluded_groups()[0].history_id(), combined_ids[0]);
        assert_eq!(report.excluded_groups()[0].unseen_memberships(), 1);
        assert_eq!(identities(&output), first_ids);
        assert_eq!(std::fs::read(&first).unwrap(), before);
        assert_eq!(std::fs::read(&combined).unwrap(), incoming_before);
        let restored = restore_existing(&first, &combined, || false).unwrap();
        assert_eq!(restored, report);
        assert_eq!(identities(&first), first_ids);
        assert_eq!(std::fs::read(&combined).unwrap(), incoming_before);
        let reverse = merge(&combined, &first, &output).unwrap();
        assert!(reverse.excluded_groups().is_empty());
        assert_eq!(reverse.retained_groups().len(), 1);
        assert_eq!(reverse.retained_groups()[0].history_id(), combined_ids[0]);
        assert_eq!(reverse.retained_groups()[0].unseen_memberships(), 1);
        assert_eq!(reverse.nonexact_replays(), 1);
        assert_eq!(identities(&output), identities(&combined));
    }

    #[test]
    fn test_import_snapshot_spanning_membership_keeps_existing_grouping() {
        let dir = tempfile::tempdir().unwrap();
        let split = dir.path().join("split");
        let combined = dir.path().join("combined");
        let output = dir.path().join("output");
        record(&split, &[A]);
        record(&split, &[B]);
        record(&combined, &[A, B]);
        merge(&split, &combined, &output).unwrap();
        assert_eq!(identities(&output), identities(&split));
        let reverse = dir.path().join("reverse");
        merge(&combined, &split, &reverse).unwrap();
        assert_eq!(identities(&reverse), identities(&combined));
    }

    #[test]
    fn test_import_snapshot_exact_group_result_disagreement_rejects() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        record(&first, &[A]);
        record(&second, &[A]);
        Connection::open(&second)
            .unwrap()
            .execute("UPDATE results SET duration_ms=999", [])
            .unwrap();
        assert!(matches!(
            merge(&first, &second, &dir.path().join("out")),
            Err(SnapshotError::Invalid(
                "same report group has conflicting results"
            ))
        ));
    }

    #[test]
    fn test_import_snapshot_shared_retained_id_guard_precedes_report_skip() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        record(&first, &[A]);
        std::fs::copy(&first, &second).unwrap();
        Connection::open(&second)
            .unwrap()
            .execute("UPDATE runs SET source='different'", [])
            .unwrap();
        assert!(matches!(
            merge(&first, &second, &dir.path().join("out")),
            Err(SnapshotError::Invalid(
                "one run identity has conflicting contents"
            ))
        ));
    }

    #[test]
    fn test_import_snapshot_later_shared_id_conflict_aborts_before_partial_group_skip() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("destination");
        let incoming = dir.path().join("incoming");
        let output = dir.path().join("output");
        record(&destination, &[A]);
        Store::open(&destination)
            .unwrap()
            .record_run(
                &NewRun {
                    commit: None,
                    source: "shared",
                    files: &[],
                    partial: false,
                    branch: None,
                    tag: None,
                    ci_run: None,
                    started_at: None,
                },
                std::iter::empty(),
            )
            .unwrap();
        record(&incoming, &[A, B]);
        let connection = Connection::open(&incoming).unwrap();
        connection
            .execute(
                "ATTACH DATABASE ?1 AS original",
                [destination.to_str().unwrap()],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO runs(commit_sha,source,ingested_at,partial,branch,tag,history_id)
             SELECT commit_sha,'conflicting',ingested_at,partial,branch,tag,history_id
             FROM original.runs WHERE source='shared'",
                [],
            )
            .unwrap();
        drop(connection);
        let before = std::fs::read(&destination).unwrap();
        assert!(matches!(
            merge(&destination, &incoming, &output),
            Err(SnapshotError::Invalid(
                "one run identity has conflicting contents"
            ))
        ));
        assert!(!output.exists());
        assert!(matches!(
            restore_existing(&destination, &incoming, || false),
            Err(SnapshotError::Invalid(
                "one run identity has conflicting contents"
            ))
        ));
        assert_eq!(std::fs::read(&destination).unwrap(), before);
    }

    #[test]
    fn test_import_snapshot_restore_roundtrip_retains_membership_and_local_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let exported = dir.path().join("exported");
        let local = dir.path().join("local");
        record(&original, &[A, B]);
        record(&local, &[B, A]);
        let local_ids = identities(&local);
        snapshot(&original, &exported).unwrap();
        restore_existing(&local, &exported, || false).unwrap();
        assert_eq!(identities(&local), local_ids);
        let conn = Connection::open(&local).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM report_memberships", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        drop(conn);
        // Membership is actually read by the importer after transport, not only
        // written into a table the intended consumer never reaches.
        record(&local, &[A, B]);
        assert_eq!(identities(&local), local_ids);
    }

    #[test]
    fn test_import_snapshot_membership_namespace_must_match_owner() {
        for commit in ["aaaaaaa", "", "legacy"] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("db");
            record(&db, &[A]);
            Connection::open(&db)
                .unwrap()
                .execute("UPDATE runs SET commit_sha=?1", [commit])
                .unwrap();
            assert!(matches!(
                validate(&db),
                Err(SnapshotError::Invalid(
                    "report membership namespace disagrees with run commit"
                ))
            ));
        }
    }

    fn count(path: &Path, sql: &str) -> i64 {
        Connection::open(path)
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn test_snapshot_run_exports_only_that_run_with_its_tests_and_memberships() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let delta = dir.path().join("delta");
        record(&db, &[A]);
        record(&db, &[B]);
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE runs SET branch='feat' WHERE id=2", [])
            .unwrap();
        let id: String = conn
            .query_row("SELECT history_id FROM runs WHERE id=2", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        snapshot_run(&db, &id, &delta).unwrap();
        validate(&delta).unwrap();
        assert_eq!(identities(&delta), vec![id]);
        let conn = Connection::open(&delta).unwrap();
        let (branch, tag): (Option<String>, Option<String>) = conn
            .query_row("SELECT branch,tag FROM runs", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((branch.as_deref(), tag), (Some("feat"), None));
        assert_eq!(
            dictionary_rows(&delta),
            vec![("gears".to_owned(), "holds".to_owned())]
        );
        assert_eq!(count(&delta, "SELECT count(*) FROM results"), 1);
        assert_eq!(count(&delta, "SELECT count(*) FROM report_memberships"), 1);
    }

    /// The contract names "branch or tag"; the other test only exercises
    /// `branch`, so this covers the run's `tag` making it through the delta
    /// untouched too.
    #[test]
    fn test_snapshot_run_carries_the_runs_tag() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let delta = dir.path().join("delta");
        record(&db, &[A]);
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE runs SET tag='v1.2.0' WHERE id=1", [])
            .unwrap();
        let id: String = conn
            .query_row("SELECT history_id FROM runs WHERE id=1", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        snapshot_run(&db, &id, &delta).unwrap();
        validate(&delta).unwrap();
        let conn = Connection::open(&delta).unwrap();
        let (branch, tag): (Option<String>, Option<String>) = conn
            .query_row("SELECT branch,tag FROM runs", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((branch, tag.as_deref()), (None, Some("v1.2.0")));
    }

    /// A native run's CI run goes through a snapshot and its delta, so
    /// backfill still finds it after a publish and restore.
    #[test]
    fn test_snapshot_and_snapshot_run_carry_the_runs_ci_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let whole = dir.path().join("whole");
        let delta = dir.path().join("delta");
        let ci_run = "ab".repeat(32);
        record(&db, &[A]);
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE runs SET ci_run=?1 WHERE id=1", [&ci_run])
            .unwrap();
        let id: String = conn
            .query_row("SELECT history_id FROM runs WHERE id=1", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        snapshot(&db, &whole).unwrap();
        snapshot_run(&db, &id, &delta).unwrap();
        for output in [&whole, &delta] {
            validate(output).unwrap();
            let stored: Option<String> = Connection::open(output)
                .unwrap()
                .query_row("SELECT ci_run FROM runs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(stored.as_deref(), Some(ci_run.as_str()));
        }
    }

    /// A backfilled run's start goes through a snapshot and its delta, so
    /// history keeps its order after a publish and restore.
    #[test]
    fn test_snapshot_and_snapshot_run_carry_the_runs_start() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let whole = dir.path().join("whole");
        let delta = dir.path().join("delta");
        let started = "2026-01-01T00:00:00.000Z";
        record(&db, &[A]);
        let conn = Connection::open(&db).unwrap();
        conn.execute("UPDATE runs SET started_at=?1 WHERE id=1", [started])
            .unwrap();
        let id: String = conn
            .query_row("SELECT history_id FROM runs WHERE id=1", [], |r| r.get(0))
            .unwrap();
        drop(conn);
        snapshot(&db, &whole).unwrap();
        snapshot_run(&db, &id, &delta).unwrap();
        for output in [&whole, &delta] {
            validate(output).unwrap();
            let stored: String = Connection::open(output)
                .unwrap()
                .query_row("SELECT started_at FROM runs", [], |r| r.get(0))
                .unwrap();
            assert_eq!(stored, started);
        }
    }

    /// The runs backfill skipped are the store's own bookkeeping: no
    /// snapshot carries them, and a restore empties them.
    #[test]
    fn test_snapshot_and_restore_carry_no_backfill_skips() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let whole = dir.path().join("whole");
        let delta = dir.path().join("delta");
        record(&db, &[A]);
        Store::open(&db)
            .unwrap()
            .record_backfill_skip(&"cd".repeat(32), 1, "none-named")
            .unwrap();
        let id: String = Connection::open(&db)
            .unwrap()
            .query_row("SELECT history_id FROM runs WHERE id=1", [], |r| r.get(0))
            .unwrap();
        snapshot(&db, &whole).unwrap();
        snapshot_run(&db, &id, &delta).unwrap();
        for output in [&whole, &delta] {
            validate(output).unwrap();
            assert_eq!(count(output, "SELECT count(*) FROM backfill_skips"), 0);
        }
        restore_existing(&db, &whole, || false).unwrap();
        assert_eq!(count(&db, "SELECT count(*) FROM runs"), 1);
        assert_eq!(count(&db, "SELECT count(*) FROM backfill_skips"), 0);
    }

    #[test]
    fn test_snapshot_run_merges_into_history_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let canonical = dir.path().join("canonical");
        let delta = dir.path().join("delta");
        let once = dir.path().join("once");
        let twice = dir.path().join("twice");
        record(&db, &[A]);
        snapshot(&db, &canonical).unwrap();
        record(&db, &[B]);
        snapshot_run(&db, &history_id(&db, 2), &delta).unwrap();
        merge(&canonical, &delta, &once).unwrap();
        assert_eq!(identities(&once), identities(&db));
        assert_eq!(count(&once, "SELECT count(*) FROM results"), 2);
        assert_eq!(count(&once, "SELECT count(*) FROM report_memberships"), 2);
        merge(&once, &delta, &twice).unwrap();
        assert_eq!(identities(&twice), identities(&db));
        assert_eq!(count(&twice, "SELECT count(*) FROM results"), 2);
        assert_eq!(count(&twice, "SELECT count(*) FROM report_memberships"), 2);
    }

    #[test]
    fn test_history_ids_lists_every_run_in_row_order() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let mut store = Store::open(&db).unwrap();
        // Random ids: record until their row order is not also their sorted
        // order, so the order asserted is the rows' own.
        for run in 0.. {
            assert!(run < 20, "random ids stayed sorted");
            store
                .record_run(
                    &NewRun {
                        commit: None,
                        source: &format!("run-{run}"),
                        files: &[],
                        partial: false,
                        branch: None,
                        tag: None,
                        ci_run: None,
                        started_at: None,
                    },
                    std::iter::empty(),
                )
                .unwrap();
            let rows: Vec<String> = Connection::open(&db)
                .unwrap()
                .prepare("SELECT history_id FROM runs ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            if rows.is_sorted() {
                continue;
            }
            assert_eq!(history_ids(&db).unwrap(), rows);
            assert!(rows.iter().all(|id| id.len() == 32
                && id
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))));
            break;
        }
    }

    fn history_id(path: &Path, row: i64) -> String {
        Connection::open(path)
            .unwrap()
            .query_row("SELECT history_id FROM runs WHERE id=?1", [row], |r| {
                r.get(0)
            })
            .unwrap()
    }

    #[test]
    fn test_snapshot_run_keeps_each_tests_own_result_and_the_runs_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let delta = dir.path().join("delta");
        record(
            &db,
            &[r#"<testsuite name="zeta"><testcase name="first"/></testsuite>"#],
        );
        // Recorded as a run records, unkeyed, with the store meeting "turns"
        // before "holds", the reverse of their order in the export.
        let report = r#"<testsuite name="gears"><testcase name="turns" time="0.5"><failure/></testcase><testcase name="holds" time="0.25"/><testcase name="first" time="0.125"/></testsuite>"#;
        let cases: Vec<_> = crate::junit::parse_str(report)
            .unwrap()
            .into_cases()
            .collect();
        let files = [std::path::PathBuf::from("target/junit.xml")];
        let recorded = Store::open(&db)
            .unwrap()
            .record_run(
                &NewRun {
                    commit: None,
                    source: "fixture",
                    files: &files,
                    partial: false,
                    branch: None,
                    tag: None,
                    ci_run: None,
                    started_at: None,
                },
                &cases,
            )
            .unwrap();
        snapshot_run(&db, &recorded.history_id, &delta).unwrap();
        let conn = Connection::open(&delta).unwrap();
        let results: Vec<(String, String, String, Option<i64>)> = conn
            .prepare(
                "SELECT t.suite,t.name,r.outcome,r.duration_ms FROM results r \
                 JOIN tests t ON t.id=r.test_id ORDER BY t.suite,t.name",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let row = |suite: &str, name: &str, outcome: &str, ms| {
            (
                suite.to_owned(),
                name.to_owned(),
                outcome.to_owned(),
                Some(ms),
            )
        };
        assert_eq!(
            results,
            vec![
                row("gears", "first", "passed", 125),
                row("gears", "holds", "passed", 250),
                row("gears", "turns", "failed", 500),
            ]
        );
        assert_eq!(dictionary_rows(&delta).len(), 3);
        let paths: Vec<Vec<u8>> = conn
            .prepare("SELECT path FROM run_files ORDER BY position")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(paths, vec![b"target/junit.xml".to_vec()]);
        assert_eq!(count(&delta, "SELECT count(*) FROM report_memberships"), 0);
    }

    #[test]
    fn test_snapshot_run_after_a_restore_renumbers_the_rows_still_exports_that_run() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let elsewhere = dir.path().join("elsewhere");
        let incoming = dir.path().join("incoming");
        let delta = dir.path().join("delta");
        record(&elsewhere, &[A]);
        Connection::open(&elsewhere)
            .unwrap()
            .execute("UPDATE runs SET ingested_at='2000-01-01 00:00:00'", [])
            .unwrap();
        snapshot(&elsewhere, &incoming).unwrap();
        record(&db, &[B]);
        let mine = history_id(&db, 1);
        // Another process restores an earlier run into the same store: it
        // takes row 1, and this run moves to row 2.
        restore_existing(&db, &incoming, || false).unwrap();
        assert_ne!(history_id(&db, 1), mine);
        snapshot_run(&db, &mine, &delta).unwrap();
        assert_eq!(identities(&delta), vec![mine]);
        assert_eq!(
            dictionary_rows(&delta),
            vec![("gears".to_owned(), "holds".to_owned())]
        );
    }

    #[test]
    fn test_snapshot_run_never_replaces_an_occupied_output() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let delta = dir.path().join("delta");
        record(&db, &[A]);
        let id = history_id(&db, 1);
        std::fs::write(&delta, b"an earlier export").unwrap();
        assert!(matches!(
            snapshot_run(&db, &id, &delta),
            Err(SnapshotError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists
        ));
        assert_eq!(std::fs::read(&delta).unwrap(), b"an earlier export");
        let before = std::fs::read(&db).unwrap();
        assert!(snapshot_run(&db, &id, &db).is_err());
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert_eq!(identities(&db), vec![id]);
    }

    #[test]
    fn test_snapshot_run_unknown_run_is_refused_and_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db");
        let delta = dir.path().join("delta");
        record(&db, &[A]);
        let unknown = "0".repeat(32);
        assert!(matches!(
            snapshot_run(&db, &unknown, &delta),
            Err(SnapshotError::MissingRun(id)) if id == unknown
        ));
        assert!(!delta.exists());
    }
}

/// Import into the existing SQLite inode while excluding other SQLite writers.
/// Incoming schemas remain data: only the trusted schema factory supplies DDL.
pub(crate) fn restore_existing(
    db: &Path,
    incoming: &Path,
    mut cancelled: impl FnMut() -> bool,
) -> Result<MergeReport, SnapshotError> {
    restore_existing_transaction(db, incoming, &mut cancelled, |_, _| Ok(()))
}

#[derive(Clone, Copy)]
enum RestoreCheckpoint {
    Reserved,
    BeforeCommit,
}

// The private observer gives transaction tests an exact boundary without
// process control or relying on how often the cancellation predicate is polled.
fn restore_existing_transaction(
    db: &Path,
    incoming: &Path,
    cancelled: &mut impl FnMut() -> bool,
    mut observe: impl FnMut(RestoreCheckpoint, &Connection) -> Result<(), SnapshotError>,
) -> Result<MergeReport, SnapshotError> {
    if cancelled() {
        return Err(SnapshotError::Cancelled);
    }
    let incoming = load(incoming)?;
    check_output(db)?;
    let mut conn = Connection::open_with_flags(
        store::as_plain_file(db),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    // Every row is loaded back, foreign keys and all, before the commit.
    conn.pragma_update(None, "foreign_keys", false)?;
    // Reserve the writer before the first local schema or row read. Never
    // replace this inode: already-open SQLite handles must follow the commit.
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    observe(RestoreCheckpoint::Reserved, &tx)?;
    if cancelled() {
        return Err(SnapshotError::Cancelled);
    }
    let local = if schema(&tx)?.is_empty() {
        Data::default()
    } else {
        let version = checked_connection_version(&tx)?;
        load_connection(&tx, version)?
    };
    let (data, report) = union(local, incoming)?;
    if cancelled() {
        return Err(SnapshotError::Cancelled);
    }
    let canonical = store::canonical_schema(SCHEMA_VERSION)?;
    let definitions = schema(&canonical)?;
    tx.execute_batch("DROP TABLE IF EXISTS backfill_skips; DROP TABLE IF EXISTS report_memberships; DROP TABLE IF EXISTS results; DROP TABLE IF EXISTS run_files; DROP TABLE IF EXISTS runs; DROP TABLE IF EXISTS tests;")?;
    for kind in ["table", "index"] {
        for (object_kind, _, _, sql) in &definitions {
            if object_kind == kind {
                if let Some(sql) = sql {
                    tx.execute_batch(sql)?;
                }
            }
        }
    }
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    insert_data(&tx, &data)?;
    let version = checked_connection_version(&tx)?;
    load_connection(&tx, version)?;
    observe(RestoreCheckpoint::BeforeCommit, &tx)?;
    if cancelled() {
        return Err(SnapshotError::Cancelled);
    }
    tx.commit()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(path: &Path) -> Vec<String> {
        let conn = Connection::open(path).unwrap();
        let sources = conn
            .prepare("SELECT source FROM runs ORDER BY source")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        sources
    }

    #[test]
    fn test_restore_existing_reserves_writer_before_local_read_and_preserves_inode() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local");
        let incoming = dir.path().join("incoming");
        fixture(&local, "local");
        fixture(&incoming, "remote");
        let writer = Connection::open(&local).unwrap();
        writer.busy_timeout(std::time::Duration::ZERO).unwrap();
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(&local).unwrap().ino()
        };
        let mut reserved = false;
        restore_existing_transaction(&local,&incoming,&mut||false,|checkpoint,_| {
            if matches!(checkpoint,RestoreCheckpoint::Reserved) {
                // No local schema/data query has run yet. A DEFERRED mutation
                // allows this ordinary writer, so this assertion must go red.
                let result=writer.execute("INSERT INTO runs(source,history_id) VALUES ('competing',lower(hex(randomblob(16))))",[]);
                assert!(matches!(result,Err(rusqlite::Error::SqliteFailure(error,_)) if error.code==rusqlite::ErrorCode::DatabaseBusy));
                reserved=true;
            }
            Ok(())
        }).unwrap();
        assert!(reserved);
        writer
            .execute(
                "INSERT INTO runs(source,history_id) VALUES ('after',lower(hex(randomblob(16))))",
                [],
            )
            .unwrap();
        assert_eq!(sources(&local), vec!["after", "local", "remote"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(std::fs::metadata(&local).unwrap().ino(), inode);
        }
    }

    #[test]
    fn test_restore_existing_cancel_before_commit_rolls_back_rewritten_tables() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local");
        let incoming = dir.path().join("incoming");
        fixture(&local, "local");
        fixture(&incoming, "remote");
        let before = std::fs::read(&local).unwrap();
        let cancel = std::cell::Cell::new(false);
        let result = restore_existing_transaction(
            &local,
            &incoming,
            &mut || cancel.get(),
            |checkpoint, tx| {
                if matches!(checkpoint, RestoreCheckpoint::BeforeCommit) {
                    assert_eq!(
                        tx.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
                            .unwrap(),
                        2
                    );
                    cancel.set(true);
                }
                Ok(())
            },
        );
        assert!(matches!(result, Err(SnapshotError::Cancelled)));
        assert!(cancel.get());
        assert_eq!(sources(&local), vec!["local"]);
        assert_eq!(std::fs::read(&local).unwrap(), before);
    }

    #[test]
    fn test_restore_existing_supported_schemas_upgrade_in_place_and_keep_identities() {
        for version in 1..=SCHEMA_VERSION {
            let dir = tempfile::tempdir().unwrap();
            let local = dir.path().join("local");
            let incoming = dir.path().join("incoming");
            if version < SCHEMA_VERSION {
                historical_fixture(&local, version);
            } else {
                fixture(&local, "legacy");
            }
            assert_eq!(
                Connection::open(&local)
                    .unwrap()
                    .pragma_query_value::<i64, _>(None, "user_version", |row| row.get(0))
                    .unwrap(),
                version,
                "restore fixture must exercise the named source schema"
            );
            fixture(&incoming, "remote");
            let before = load(&local)
                .unwrap()
                .runs
                .iter()
                .map(|run| run.metadata().history_id().as_str().to_owned())
                .collect::<Vec<_>>();
            #[cfg(unix)]
            let inode = {
                use std::os::unix::fs::MetadataExt;
                std::fs::metadata(&local).unwrap().ino()
            };
            restore_existing(&local, &incoming, || false).unwrap();
            assert_eq!(sources(&local), vec!["legacy", "remote"]);
            let restored = load(&local).unwrap();
            assert!(before.iter().all(|id| {
                restored
                    .runs
                    .iter()
                    .any(|run| run.metadata().history_id().as_str() == id)
            }));
            let conn = Connection::open(&local).unwrap();
            assert_eq!(checked_connection_version(&conn).unwrap(), SCHEMA_VERSION);
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                assert_eq!(std::fs::metadata(&local).unwrap().ino(), inode);
            }
        }
    }

    #[test]
    fn test_restore_existing_identity_conflict_rolls_back_without_changes() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local");
        let incoming = dir.path().join("incoming");
        fixture(&local, "local");
        std::fs::copy(&local, &incoming).unwrap();
        Connection::open(&incoming)
            .unwrap()
            .execute("UPDATE runs SET source='conflict'", [])
            .unwrap();
        let before = std::fs::read(&local).unwrap();
        assert!(matches!(
            restore_existing(&local, &incoming, || false),
            Err(SnapshotError::Invalid(
                "one run identity has conflicting contents"
            ))
        ));
        assert_eq!(std::fs::read(&local).unwrap(), before);
    }

    #[test]
    fn test_frozen_snapshot_layout_and_capacity_receipt() {
        eprintln!(
            "snapshot layout: TestKey={} TestId={} ResultRow={} RunMetadata={} RunBuilder={} Run={} file_row={}",
            std::mem::size_of::<TestKey>(),
            std::mem::size_of::<TestId>(),
            std::mem::size_of::<ResultRow>(),
            std::mem::size_of::<RunMetadata>(),
            std::mem::size_of::<RunBuilder>(),
            std::mem::size_of::<Run>(),
            std::mem::size_of::<(i64, FrozenBytes)>()
        );
        let mut dictionary = DictionaryBuilder::default();
        let test = dictionary.insert(TestKey::new(
            FrozenText::copy_from("suite"),
            FrozenText::copy_from("test"),
        ));
        for len in [0, 1, 2, 3, 5] {
            let mut results = Vec::new();
            let mut files = Vec::new();
            for index in 0..len {
                if results.capacity() == 0 {
                    results.reserve_exact(1);
                }
                if files.capacity() == 0 {
                    files.reserve_exact(1);
                }
                results.push(ResultRow::new(test, Outcome::Passed, Some(1)));
                files.push((index as i64, FrozenBytes::copy_from(&[0, 255])));
            }
            eprintln!(
                "snapshot capacity: len={len} results={} files={}",
                results.capacity(),
                files.capacity()
            );
            assert!(results.capacity() + len <= 3 * len);
            assert!(files.capacity() + len <= 3 * len);
            assert_eq!(FrozenResults::from_vec(results).len(), len);
            assert_eq!(FrozenFiles::from_vec(files).len(), len);
        }
    }

    #[test]
    fn test_frozen_binary_paths_share_storage_without_mutable_aliases() {
        let mut source = vec![0, 255, 128];
        let frozen = FrozenBytes::copy_from(&source);
        let shared = frozen.clone();
        source[0] = 42;
        assert_eq!(frozen.as_bytes(), &[0, 255, 128]);
        assert!(std::ptr::eq(
            frozen.as_bytes().as_ptr(),
            shared.as_bytes().as_ptr()
        ));
    }

    #[test]
    fn test_merge_remaps_different_local_test_ids_before_comparing_run_identity() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let output = dir.path().join("output");
        fixture(&first, "same");
        Connection::open(&first)
            .unwrap()
            .execute_batch("UPDATE tests SET name='a'; INSERT INTO tests VALUES (2,'suite','z')")
            .unwrap();
        std::fs::copy(&first, &second).unwrap();
        Connection::open(&second).unwrap().execute_batch("PRAGMA foreign_keys=OFF; UPDATE tests SET id=20 WHERE id=1; UPDATE tests SET id=10 WHERE id=2; UPDATE results SET test_id=20").unwrap();
        merge(&first, &second, &output).unwrap();
        let conn = Connection::open(&output).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.query_row(
                "SELECT t.name FROM results r JOIN tests t ON t.id=r.test_id",
                [],
                |row| row.get::<_, String>(0)
            )
            .unwrap(),
            "a"
        );
        let keys = conn
            .prepare("SELECT name FROM tests ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(keys, vec!["a", "z"]);
    }

    #[test]
    fn test_merge_same_local_test_id_with_different_semantic_key_is_conflict() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let output = dir.path().join("output");
        fixture(&first, "same");
        std::fs::copy(&first, &second).unwrap();
        Connection::open(&second)
            .unwrap()
            .execute("UPDATE tests SET name='different'", [])
            .unwrap();
        std::fs::write(&output, b"preserved").unwrap();
        assert!(matches!(
            merge(&first, &second, &output),
            Err(SnapshotError::Invalid(
                "one run identity has conflicting contents"
            ))
        ));
        assert_eq!(std::fs::read(&output).unwrap(), b"preserved");
    }

    #[test]
    fn test_dictionary_repeated_names_share_one_frozen_payload() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        fixture(&path, "source");
        let conn = Connection::open(&path).unwrap();
        conn.execute("UPDATE tests SET name=?1", ["x".repeat(1024)])
            .unwrap();
        for id in 2..=10 {
            conn.execute("INSERT INTO runs(id,source,history_id) VALUES (?1,'source',lower(hex(randomblob(16))))", [id]).unwrap();
            conn.execute("INSERT INTO results VALUES (?1,1,'passed',1)", [id])
                .unwrap();
        }
        drop(conn);
        let data = load(&path).unwrap();
        assert_eq!(data.tests.iter().count(), 1);
        let name = data.tests.iter().next().unwrap().name().as_str();
        assert_eq!(name.len(), 1024);
        for run in data.runs.iter() {
            let result = run.results().iter().next().unwrap();
            let resolved = data.tests.get(result.test()).unwrap().name().as_str();
            assert!(std::ptr::eq(name.as_ptr(), resolved.as_ptr()));
        }
        assert!(std::mem::size_of::<ResultRow>() <= 32);
    }

    #[test]
    fn test_unique_dictionary_fields_beyond_former_length_limit_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        fixture(&path, "source");
        let conn = Connection::open(&path).unwrap();
        for index in 0..10 {
            conn.execute(
                "INSERT INTO tests(suite,name) VALUES ('suite',?1)",
                [format!("{}-{index}", "x".repeat(65_537))],
            )
            .unwrap();
        }
        drop(conn);
        let output = dir.path().join("output");
        snapshot(&path, &output).unwrap();
        let data = load(&output).unwrap();
        assert_eq!(data.tests.iter().count(), 11);
        assert_eq!(
            data.tests
                .iter()
                .filter(|key| key.name().len() > 65_536)
                .count(),
            10
        );
    }

    fn fixture(path: &Path, source: &str) {
        drop(Store::open(path).unwrap());
        let conn = Connection::open(path).unwrap();
        conn.execute(
            "INSERT INTO runs(source,ingested_at,history_id) VALUES (?1,'2026-01-01T00:00:00.000Z',lower(hex(randomblob(16))))",
            [source],
        )
        .unwrap();
        conn.execute("INSERT INTO tests(suite,name) VALUES ('suite','test')", [])
            .unwrap();
        conn.execute("INSERT INTO results VALUES (1,1,'passed',12)", [])
            .unwrap();
        conn.execute("INSERT INTO run_files VALUES (1,0,x'00ff')", [])
            .unwrap();
    }

    #[test]
    fn test_validate_extra_schema_and_bad_values_rejected() {
        for (change, expected) in [
            (
                "CREATE TABLE extra(value)",
                "schema does not exactly match this greenshift release",
            ),
            (
                "CREATE VIEW extra AS SELECT * FROM tests",
                "schema does not exactly match this greenshift release",
            ),
            (
                "CREATE TRIGGER extra AFTER INSERT ON tests BEGIN DELETE FROM results; END",
                "schema does not exactly match this greenshift release",
            ),
            ("PRAGMA application_id=0", "application id mismatch"),
            (
                "PRAGMA user_version=999",
                "unsupported snapshot schema version",
            ),
            (
                "PRAGMA ignore_check_constraints=ON; UPDATE results SET duration_ms=-1",
                "invalid outcome or duration",
            ),
            (
                "PRAGMA foreign_keys=OFF; UPDATE results SET test_id=999",
                "broken foreign key",
            ),
            (
                "PRAGMA foreign_keys=OFF; UPDATE runs SET id=-1; UPDATE results SET run_id=-1; UPDATE run_files SET run_id=-1",
                "invalid run id, partial flag, or branch/tag",
            ),
            (
                "UPDATE runs SET history_id=NULL",
                "run history id must be 32 lowercase hex digits",
            ),
            (
                "UPDATE runs SET history_id='ABCDEF'",
                "run history id must be 32 lowercase hex digits",
            ),
            (
                "UPDATE runs SET history_id='0000000000000000000000000000000A'",
                "run history id must be 32 lowercase hex digits",
            ),
            (
                "UPDATE runs SET history_id='0000000000000000000000000000000g'",
                "run history id must be 32 lowercase hex digits",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db");
            fixture(&path, "test");
            Connection::open(&path)
                .unwrap()
                .execute_batch(change)
                .unwrap();
            let result = validate(&path);
            assert!(
                matches!(&result, Err(SnapshotError::Invalid(message)) if *message == expected),
                "wrong rejection for {change}: {result:?}"
            );
        }
    }

    /// Snapshots are written with SQLite's CHECK and foreign key constraints
    /// off, so loading one must refuse what each would have.
    #[test]
    fn test_validate_refuses_a_row_breaking_each_constraint() {
        let hex = "ab".repeat(32);
        let report = |namespace: &str, version: i64, digest: &str| {
            format!("INSERT INTO report_memberships VALUES (1,'{namespace}',{version},'{digest}')")
        };
        let checks: Vec<(String, Vec<String>)> = [
            (
                "position >= 0",
                vec!["UPDATE run_files SET position=-1".into()],
            ),
            (
                "outcome IN",
                vec!["UPDATE results SET outcome='flaky'".into()],
            ),
            (
                "duration_ms IS NULL OR",
                vec!["UPDATE results SET duration_ms=-1".into()],
            ),
            (
                "partial IN",
                vec![
                    "UPDATE runs SET partial=2".into(),
                    "UPDATE runs SET partial=-1".into(),
                ],
            ),
            (
                "branch IS NULL OR tag IS NULL",
                vec!["UPDATE runs SET branch='b',tag='t'".into()],
            ),
            (
                "ci_run IS NULL OR",
                vec![
                    format!("UPDATE runs SET ci_run='{}'", &hex[1..]),
                    format!("UPDATE runs SET ci_run='{}'", hex.to_uppercase()),
                ],
            ),
            (
                "namespace = '' OR",
                ["abcdef", &"a".repeat(65), "ABCDEF0"]
                    .into_iter()
                    .map(|commit| {
                        format!(
                            "UPDATE runs SET commit_sha='{commit}'; {}",
                            report(commit, 1, &hex)
                        )
                    })
                    .collect(),
            ),
            ("fingerprint_version = 1", vec![report("", 2, &hex)]),
            (
                "length(digest) = 64",
                vec![report("", 1, &hex[1..]), report("", 1, &hex.to_uppercase())],
            ),
        ]
        .into_iter()
        .map(|(check, changes)| (check.to_owned(), changes))
        .collect();
        let foreign_keys = [
            "UPDATE run_files SET run_id=9".to_owned(),
            "UPDATE results SET run_id=9".to_owned(),
            "UPDATE results SET test_id=9".to_owned(),
            report("", 1, &hex).replace("(1,", "(9,"),
        ];
        // Every constraint there is, but the two of `backfill_skips`, which
        // no snapshot fills.
        let ddl: String = schema(&store::canonical_schema(SCHEMA_VERSION).unwrap())
            .unwrap()
            .into_iter()
            .filter(|object| object.1 != "backfill_skips")
            .filter_map(|object| object.3)
            .collect();
        assert_eq!(ddl.matches("CHECK").count(), checks.len());
        assert_eq!(ddl.matches("REFERENCES").count(), foreign_keys.len());
        for (check, _) in &checks {
            assert!(ddl.contains(check.as_str()), "{check}");
        }
        let changes = checks.iter().flat_map(|(_, changes)| changes);
        for change in changes.chain(&foreign_keys) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db");
            fixture(&path, "test");
            validate(&path).unwrap();
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(change)
                .expect_err("control: SQLite refuses the row while it checks");
            conn.execute_batch(&format!(
                "PRAGMA ignore_check_constraints=ON; PRAGMA foreign_keys=OFF; {change}"
            ))
            .unwrap();
            drop(conn);
            let result = validate(&path);
            assert!(
                matches!(result, Err(SnapshotError::Invalid(_))),
                "{change}: {result:?}"
            );
        }
    }

    /// Loading the written rows back is what refuses a bad one, and it
    /// leaves nothing at the output.
    #[test]
    fn test_write_refuses_a_bad_row_after_inserting_it_and_leaves_no_output() {
        type Change = fn(&mut RunBuilder);
        let changes: [(Change, &str); 6] = [
            (|run| run.files[0].0 = -1, "run file position"),
            (
                |run| {
                    let result = run.results[0];
                    run.results[0] = ResultRow::new(result.test(), result.outcome(), Some(-1));
                },
                "outcome or duration",
            ),
            (|run| run.metadata.partial = 2, "partial flag"),
            (
                |run| {
                    run.metadata.branch = Some(FrozenText::copy_from("b"));
                    run.metadata.tag = Some(FrozenText::copy_from("t"));
                },
                "branch/tag",
            ),
            (
                |run| run.metadata.ci_run = Some(FrozenText::copy_from("0f")),
                "CI run",
            ),
            (
                |run| {
                    let digest = "ab".repeat(32);
                    run.reports = vec![ReportKey::new("abcdef0", 1, &digest).unwrap()];
                },
                "namespace disagrees",
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        fixture(&path, "test");
        for (change, expected) in changes {
            let (conn, version) = open_checked(&path).unwrap();
            let (tests, runs) = load_runs(&conn, version).unwrap();
            let mut run = runs.into_values().next().unwrap();
            change(&mut run);
            let data = Data {
                tests,
                runs: freeze_runs(std::iter::once(run)),
            };
            let output = dir.path().join("output");
            let result = write(&data, &output, Destination::Replace);
            assert!(
                matches!(&result, Err(SnapshotError::Invalid(why)) if why.contains(expected)),
                "{expected}: {result:?}"
            );
            assert!(!output.exists());
        }
    }

    /// What a publish keeps in memory is refused as a snapshot of it would
    /// be, whether by a check on loading or by SQLite's uniqueness.
    #[test]
    fn test_settle_refuses_what_no_snapshot_holds() {
        type Change = fn(&mut Vec<RunBuilder>);
        let changes: [(Change, &str); 13] = [
            (|runs| runs[0].files[0].0 = -1, "run file position"),
            (
                |runs| {
                    let file = runs[0].files[0].clone();
                    runs[0].files.push(file);
                },
                "run file position",
            ),
            (
                |runs| {
                    let result = runs[0].results[0];
                    runs[0].results[0] = ResultRow::new(result.test(), result.outcome(), Some(-1));
                },
                "outcome or duration",
            ),
            (
                |runs| {
                    let result = runs[0].results[0];
                    runs[0].results.push(result);
                },
                "two results for one test",
            ),
            (|runs| runs[0].metadata.partial = 2, "partial flag"),
            (
                |runs| {
                    runs[0].metadata.branch = Some(FrozenText::copy_from("b"));
                    runs[0].metadata.tag = Some(FrozenText::copy_from("t"));
                },
                "branch/tag",
            ),
            (
                |runs| runs[0].metadata.ci_run = Some(FrozenText::copy_from("0f")),
                "CI run",
            ),
            (
                |runs| runs[0].metadata.history_id = FrozenText::copy_from("0F"),
                "history id must be",
            ),
            (
                |runs| runs[0].metadata.history_id = runs[1].metadata.history_id.clone(),
                "two runs have one history id",
            ),
            (
                |runs| {
                    let digest = "ab".repeat(32);
                    runs[0].reports = vec![ReportKey::new("abcdef0", 1, &digest).unwrap()];
                },
                "namespace disagrees",
            ),
            (
                |runs| {
                    runs[0].metadata.commit = Some(FrozenText::copy_from("abcdef0"));
                    let digest = "ab".repeat(32);
                    runs[0].reports = vec![ReportKey::new("", 1, &digest).unwrap()];
                },
                "namespace disagrees",
            ),
            (
                |runs| {
                    let digest = "ab".repeat(32);
                    for run in runs {
                        run.reports = vec![ReportKey::new("", 1, &digest).unwrap()];
                    }
                },
                "duplicate report membership",
            ),
            (
                |runs| {
                    let mut other = DictionaryBuilder::default();
                    let name = FrozenText::copy_from("");
                    other.insert(TestKey::new(name.clone(), name.clone()));
                    let id = other.insert(TestKey::new(name, FrozenText::copy_from("x")));
                    let result = runs[0].results[0];
                    runs[0].results[0] = ResultRow::new(id, result.outcome(), result.duration());
                },
                "unknown test",
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        fixture(&path, "test");
        fixture(&dir.path().join("other"), "test");
        let runs = || {
            let mut runs = Vec::new();
            let mut tests = TestDictionary::default();
            for name in ["db", "other"] {
                let (conn, version) = open_checked(&dir.path().join(name)).unwrap();
                let (read, run) = load_runs(&conn, version).unwrap();
                runs.extend(run.into_values());
                tests = read;
            }
            (tests, runs)
        };
        let (tests, whole) = runs();
        assert_eq!(Data::settle(tests, whole).unwrap().runs.len(), 2);
        for (change, expected) in changes {
            let (tests, mut bad) = runs();
            change(&mut bad);
            // Control: a snapshot of the same rows is refused too.
            let data = Data {
                tests,
                runs: freeze_runs(bad.into_iter()),
            };
            assert!(
                write(&data, &dir.path().join("out"), Destination::Replace).is_err(),
                "{expected}"
            );
            let (tests, mut runs) = runs();
            change(&mut runs);
            match Data::settle(tests, runs) {
                Err(SnapshotError::Invalid(why)) => assert!(why.contains(expected), "{why}"),
                _ => panic!("settled: {expected}"),
            }
        }
    }

    fn historical_fixture(path: &Path, version: i64) {
        let conn = store::canonical_schema(version).unwrap();
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()])
            .unwrap();
        let output = Connection::open(path).unwrap();
        output.execute("INSERT INTO runs(id,source,ingested_at) VALUES (9,'legacy','2020-01-01T00:00:00.000Z')",[]).unwrap();
        if version >= 4 {
            output
                .execute(
                    "UPDATE runs SET history_id='00000000000000000000000000000009'",
                    [],
                )
                .unwrap();
        }
        output
            .execute("INSERT INTO tests VALUES (4,'suite','test')", [])
            .unwrap();
        output
            .execute("INSERT INTO results VALUES (9,4,'passed',12)", [])
            .unwrap();
        output
            .execute("INSERT INTO run_files VALUES (9,0,x'00ff')", [])
            .unwrap();
    }

    #[test]
    fn test_snapshot_supported_historical_schemas_upgrade_without_input_mutation() {
        for version in 1..SCHEMA_VERSION {
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("input");
            let output = dir.path().join("output");
            historical_fixture(&input, version);
            let before = std::fs::read(&input).unwrap();
            validate(&input).unwrap();
            snapshot(&input, &output).unwrap();
            assert_eq!(std::fs::read(&input).unwrap(), before);
            let upgraded = Store::open_read_only(&output).unwrap().unwrap();
            assert_eq!(upgraded.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(upgraded.history(&[]).unwrap().runs().len(), 1);
            let conn = Connection::open(&output).unwrap();
            assert_eq!(
                conn.query_row("SELECT count(*) FROM report_memberships", [], |r| r
                    .get::<_, i64>(0))
                    .unwrap(),
                0
            );
        }
    }

    #[test]
    fn test_snapshot_copy_contract_covers_every_canonical_table_and_column() {
        let conn = store::canonical_schema(SCHEMA_VERSION).unwrap();
        let mut tables: Vec<_> = schema(&conn)
            .unwrap()
            .into_iter()
            .filter(|object| object.0 == "table")
            .map(|object| object.1)
            .collect();
        tables.sort();
        // `backfill_skips` is the store's own bookkeeping, never copied.
        assert_eq!(
            tables,
            vec![
                "backfill_skips",
                "report_memberships",
                "results",
                "run_files",
                "runs",
                "tests"
            ]
        );
        for (table, expected) in [
            (
                "runs",
                vec![
                    "id",
                    "commit_sha",
                    "source",
                    "ingested_at",
                    "partial",
                    "branch",
                    "tag",
                    "history_id",
                    "ci_run",
                    "started_at",
                ],
            ),
            ("tests", vec!["id", "suite", "name"]),
            (
                "results",
                vec!["run_id", "test_id", "outcome", "duration_ms"],
            ),
            ("run_files", vec!["run_id", "position", "path"]),
            (
                "report_memberships",
                vec!["run_id", "namespace", "fingerprint_version", "digest"],
            ),
            ("backfill_skips", vec!["forge_run", "reader", "reason"]),
        ] {
            let columns = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(
                columns, expected,
                "snapshot copy contract must cover new fields in {table}"
            );
        }
    }

    #[test]
    fn test_snapshot_legacy_trigger_and_future_version_reject_without_writes() {
        for (change, expected) in [
            (
                "CREATE TRIGGER attack AFTER UPDATE ON runs BEGIN DELETE FROM tests; END",
                "schema does not exactly match this greenshift release",
            ),
            (
                "PRAGMA user_version=999",
                "unsupported snapshot schema version",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let input = dir.path().join("input");
            let output = dir.path().join("output");
            historical_fixture(&input, 3);
            Connection::open(&input)
                .unwrap()
                .execute_batch(change)
                .unwrap();
            let before = std::fs::read(&input).unwrap();
            std::fs::write(&output, b"untouched").unwrap();
            assert!(
                matches!(snapshot(&input,&output),Err(SnapshotError::Invalid(message)) if message==expected)
            );
            assert_eq!(std::fs::read(&input).unwrap(), before);
            assert_eq!(std::fs::read(&output).unwrap(), b"untouched");
        }
    }

    #[test]
    fn test_snapshot_legacy_identity_v1_golden_bytes_and_store_migration_agree() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let snapshot = dir.path().join("snapshot");
        historical_fixture(&input, 3);
        super::snapshot(&input, &snapshot).unwrap();
        let identity = |path: &Path| {
            Connection::open(path)
                .unwrap()
                .query_row("SELECT history_id FROM runs", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap()
        };
        // Independent SHA-256 oracle over the fixed v1 typed encoding of the
        // fixture (original id9, NULL commit, legacy source/time/files/results).
        assert_eq!(identity(&snapshot), "29823b29db8f0d9396909bc519396cd2");
        drop(Store::open(&input).unwrap());
        assert_eq!(identity(&input), identity(&snapshot));
    }

    #[test]
    fn test_store_open_invalid_history_identity_refused_without_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        fixture(&input, "source");
        Connection::open(&input)
            .unwrap()
            .execute("UPDATE runs SET history_id=NULL", [])
            .unwrap();
        let before = std::fs::read(&input).unwrap();
        assert!(matches!(
            Store::open(&input),
            Err(store::StoreError::InvalidHistoryId { .. })
        ));
        assert_eq!(std::fs::read(&input).unwrap(), before);
    }

    #[test]
    fn test_snapshot_legacy_arbitrary_commit_is_data_and_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let output = dir.path().join("output");
        historical_fixture(&input, 3);
        let legacy = "legacy ref; $(not-a-command)\nHEAD";
        Connection::open(&input)
            .unwrap()
            .execute("UPDATE runs SET commit_sha=?1", [legacy])
            .unwrap();
        snapshot(&input, &output).unwrap();
        let conn = Connection::open(&output).unwrap();
        assert_eq!(
            conn.query_row("SELECT commit_sha FROM runs", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            legacy
        );
        assert_eq!(
            conn.query_row("SELECT length(history_id) FROM runs", [], |row| row
                .get::<_, i64>(0))
                .unwrap(),
            32
        );
        drop(conn);
        Connection::open(&input)
            .unwrap()
            .execute("UPDATE runs SET commit_sha=?1", ["x".repeat(65_537)])
            .unwrap();
        snapshot(&input, &output).unwrap();
        assert_eq!(
            Connection::open(&output)
                .unwrap()
                .query_row("SELECT length(commit_sha) FROM runs", [], |row| row
                    .get::<_, i64>(0))
                .unwrap(),
            65_537
        );
    }

    #[test]
    fn test_merge_orders_runs_chronologically_then_by_identity_in_both_directions() {
        let dir = tempfile::tempdir().unwrap();
        let early = dir.path().join("early");
        let late = dir.path().join("late");
        let forward = dir.path().join("forward");
        let reverse = dir.path().join("reverse");
        fixture(&early, "early");
        fixture(&late, "late");
        Connection::open(&early).unwrap().execute("UPDATE runs SET ingested_at='2020-01-01T00:00:00.000Z',history_id='bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'",[]).unwrap();
        Connection::open(&late).unwrap().execute_batch("UPDATE runs SET ingested_at='2021-01-01T00:00:00.000Z',history_id='aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'; INSERT INTO runs(source,ingested_at,history_id) VALUES ('tie','2021-01-01T00:00:00.000Z','00000000000000000000000000000000')").unwrap();
        Connection::open(&late).unwrap().execute_batch("INSERT INTO tests VALUES (2,'suite','new-case'); INSERT INTO results VALUES (1,2,'failed',4)").unwrap();
        merge(&early, &late, &forward).unwrap();
        merge(&late, &early, &reverse).unwrap();
        let order = |path: &Path| {
            let conn = Connection::open(path).unwrap();
            let order = conn
                .prepare("SELECT source FROM runs ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            order
        };
        assert_eq!(order(&forward), vec!["early", "tie", "late"]);
        assert_eq!(order(&reverse), order(&forward));
        let analyse = |path: &Path| {
            crate::select::analyse(
                &Store::open_read_only(path)
                    .unwrap()
                    .unwrap()
                    .history(&[])
                    .unwrap(),
            )
            .unwrap()
        };
        let forward_selection = analyse(&forward);
        assert!(forward_selection
            .tests()
            .iter()
            .any(|test| test.name().as_raw() == "new-case"));
        assert_eq!(analyse(&reverse), forward_selection);
    }

    #[test]
    fn test_snapshot_readback_preserves_metadata_and_binary_paths() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let output = dir.path().join("output");
        fixture(&input, "producer");
        snapshot(&input, &output).unwrap();
        let db = Connection::open(&output).unwrap();
        assert_eq!(
            db.query_row("SELECT source FROM runs", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "producer"
        );
        assert_eq!(
            db.query_row("SELECT path FROM run_files", [], |r| r.get::<_, Vec<u8>>(0))
                .unwrap(),
            vec![0, 255]
        );
        assert_eq!(
            db.query_row("SELECT duration_ms FROM results", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            12
        );
    }

    #[test]
    fn test_merge_colliding_ids_keeps_disjoint_runs_and_retry_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let output = dir.path().join("output");
        fixture(&first, "first");
        fixture(&second, "second");
        merge(&first, &second, &output).unwrap();
        merge(&output, &second, &first).unwrap();
        let conn = Connection::open(&first).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM results", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM tests", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }

    #[test]
    fn test_merge_invalid_incoming_leaves_output_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let output = dir.path().join("output");
        fixture(&first, "first");
        std::fs::write(&second, b"not SQLite").unwrap();
        std::fs::write(&output, b"sentinel").unwrap();
        assert!(merge(&first, &second, &output).is_err());
        assert_eq!(std::fs::read(output).unwrap(), b"sentinel");
    }

    #[test]
    fn test_large_text_and_binary_paths_preserved_without_arbitrary_length_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        fixture(&path, "test");
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE tests SET name=?1", ["x".repeat(65_537)])
            .unwrap();
        let bytes = vec![255u8; 65_537];
        Connection::open(&path)
            .unwrap()
            .execute("UPDATE run_files SET path=?1", [&bytes])
            .unwrap();
        let output = dir.path().join("output");
        snapshot(&path, &output).unwrap();
        let conn = Connection::open(&output).unwrap();
        assert_eq!(
            conn.query_row("SELECT length(name) FROM tests", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            65_537
        );
        assert_eq!(
            conn.query_row("SELECT path FROM run_files", [], |r| r.get::<_, Vec<u8>>(0))
                .unwrap(),
            bytes
        );
    }

    #[test]
    fn test_merge_identical_independent_runs_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let output = dir.path().join("output");
        fixture(&first, "same");
        snapshot(&first, &second).unwrap();
        let conn = Connection::open(&second).unwrap();
        conn.execute(
            "INSERT INTO runs(source,ingested_at,history_id) SELECT source,ingested_at,lower(hex(randomblob(16))) FROM runs",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO results SELECT 2,test_id,outcome,duration_ms FROM results",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO run_files SELECT 2,position,path FROM run_files",
            [],
        )
        .unwrap();
        drop(conn);
        merge(&first, &second, &output).unwrap();
        merge(&output, &second, &first).unwrap();
        let conn = Connection::open(&first).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn test_merge_same_identity_conflicting_contents_rejected_without_output_change() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let output = dir.path().join("output");
        fixture(&first, "source");
        snapshot(&first, &second).unwrap();
        Connection::open(&second)
            .unwrap()
            .execute("UPDATE results SET outcome='failed'", [])
            .unwrap();
        std::fs::write(&output, b"unchanged").unwrap();
        assert!(matches!(
            merge(&first, &second, &output),
            Err(SnapshotError::Invalid(
                "one run identity has conflicting contents"
            ))
        ));
        assert_eq!(std::fs::read(output).unwrap(), b"unchanged");
    }

    #[test]
    fn test_merge_two_baseline_clones_keep_baseline_once_and_both_new_runs() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let output = dir.path().join("output");
        fixture(&first, "same");
        snapshot(&first, &second).unwrap();
        for path in [&first, &second] {
            let conn = Connection::open(path).unwrap();
            conn.execute("INSERT INTO runs(source,ingested_at,history_id) SELECT source,ingested_at,lower(hex(randomblob(16))) FROM runs", []).unwrap();
            conn.execute(
                "INSERT INTO results SELECT 2,test_id,outcome,duration_ms FROM results",
                [],
            )
            .unwrap();
        }
        merge(&first, &second, &output).unwrap();
        let conn = Connection::open(&output).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM runs", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM results", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            3
        );
    }

    #[test]
    fn test_valid_sparse_file_beyond_former_size_cap_and_corruption_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        fixture(&path, "synthetic");
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(256 * 1024 * 1024 + 4096).unwrap();
        validate(&path).unwrap();
        drop(file);
        std::fs::write(&path, b"SQLite format 3\0truncated").unwrap();
        assert!(validate(&path).is_err());
    }

    #[test]
    fn test_snapshot_empty_history_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let output = dir.path().join("output");
        drop(Store::open(&input).unwrap());
        snapshot(&input, &output).unwrap();
        let store = Store::open_read_only(&output).unwrap().unwrap();
        assert!(store.history(&[]).unwrap().runs().is_empty());
    }

    #[test]
    fn test_validate_valid_live_wal_input_rejected_without_touching_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input");
        fixture(&path, "source");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; UPDATE runs SET source='live-wal';")
            .unwrap();
        let wal = dir.path().join("input-wal");
        let before = std::fs::read(&wal).unwrap();
        assert!(!before.is_empty());
        assert!(matches!(
            validate(&path),
            Err(SnapshotError::Invalid(
                "snapshot must be standalone: SQLite sidecar exists"
            ))
        ));
        assert_eq!(std::fs::read(&wal).unwrap(), before);
        assert_eq!(
            conn.query_row("SELECT source FROM runs", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "live-wal"
        );
    }

    #[test]
    fn test_snapshot_live_wal_output_rejected_preserving_visible_database() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let output = dir.path().join("output");
        fixture(&input, "replacement");
        fixture(&output, "original");
        let conn = Connection::open(&output).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; UPDATE runs SET source='visible-original';")
            .unwrap();
        let before_db = std::fs::read(&output).unwrap();
        let before_wal = std::fs::read(dir.path().join("output-wal")).unwrap();
        assert!(snapshot(&input, &output).is_err());
        assert_eq!(std::fs::read(&output).unwrap(), before_db);
        assert_eq!(
            std::fs::read(dir.path().join("output-wal")).unwrap(),
            before_wal
        );
        let reader = Connection::open(&output).unwrap();
        assert_eq!(
            reader
                .query_row("SELECT source FROM runs", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "visible-original"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_snapshot_nonregular_inputs_and_outputs_rejected_before_sqlite_open() {
        use std::os::unix::fs::{symlink, FileTypeExt};
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let link = dir.path().join("link");
        let socket = dir.path().join("socket");
        fixture(&input, "source");
        symlink(&input, &link).unwrap();
        let _listener = UnixListener::bind(&socket).unwrap();
        for path in [&link, &socket, dir.path()] {
            assert!(matches!(validate(path), Err(SnapshotError::Invalid(_))));
            assert!(snapshot(&input, path).is_err());
        }
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(std::fs::symlink_metadata(&socket)
            .unwrap()
            .file_type()
            .is_socket());
    }

    #[test]
    fn test_snapshot_orphan_sidecars_are_never_unlinked() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input");
        let output = dir.path().join("output");
        fixture(&input, "source");
        for suffix in ["-wal", "-shm", "-journal"] {
            let sidecar = dir.path().join(format!("output{suffix}"));
            std::fs::write(&sidecar, b"owned-by-another-writer").unwrap();
            assert!(snapshot(&input, &output).is_err());
            assert_eq!(std::fs::read(&sidecar).unwrap(), b"owned-by-another-writer");
            assert!(!output.exists());
            std::fs::remove_file(&sidecar).unwrap();
        }
    }
}
