//! Runs `greenshift backfill` against a recorded GitHub Actions history:
//! fixtures/backfill/github holds a saved run list and, for each run, its
//! jobs, artifacts, job logs and artifact archives, under the API's paths.
//! Nothing here touches the network.
//!
//! The recording's runs, oldest first:
//!
//! - 101: lein, three jobs: one red (failures, errors and a fixture error),
//!   one green, and a lint job with no tests.
//! - 102 (attempt 2): cargo nextest, with a retried flaky test and a timeout.
//! - 103: a JUnit artifact, preferred to its job's lein log, which disagrees,
//!   and a second artifact, expired.
//! - 104: a lein log cut off by a JVM crash: unreadable.
//! - 105: a green lein log, which names no test.
//! - 106: still running.
//! - 107: a job whose log has expired.
//! - 108: a lint job only.
//! - 109: two nextest jobs, one whole and one cancelled before its summary.
//! - 110: cancelled, its one lein log cut off partway.
//! - 111: cancelled, one lein job whole (a failure) and one cut off.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use rusqlite::Connection;

const RUN_101: &str = "3fcb8742a43fcb8742a43fcb8742a43fcb8742a4";
const RUN_102: &str = "406d3a0678406d3a0678406d3a0678406d3a0678";
const RUN_103: &str = "410eecca4c410eecca4c410eecca4c410eecca4c";
const RUN_104: &str = "41b09f8e2041b09f8e2041b09f8e2041b09f8e20";
const RUN_109: &str = "44d91d614444d91d614444d91d614444d91d6144";
const RUN_110: &str = "4573a1c0de4573a1c0de4573a1c0de4573a1c0de";
const RUN_111: &str = "46b2e8f1a346b2e8f1a346b2e8f1a346b2e8f1a3";

fn recording() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/backfill/github")
}

fn backfill(db: &Path, extra: &[&str]) -> assert_cmd::assert::Assert {
    Command::cargo_bin("greenshift")
        .expect("binary builds")
        .env_remove("GITHUB_TOKEN")
        .args(["backfill", "--repo", "acme/widgets", "--db"])
        .arg(db)
        .arg("--recorded")
        .arg(recording())
        .args(extra)
        .assert()
}

/// The verdicts recorded for the run on `commit`: (suite, name, outcome,
/// duration), sorted.
fn verdicts(conn: &Connection, commit: &str) -> Vec<(String, String, String, Option<i64>)> {
    let mut statement = conn
        .prepare(
            "SELECT t.suite, t.name, r.outcome, r.duration_ms FROM results r
             JOIN tests t ON t.id = r.test_id JOIN runs ON runs.id = r.run_id
             WHERE runs.commit_sha = ?1 ORDER BY t.suite, t.name",
        )
        .unwrap();
    statement
        .query_map([commit], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn verdict(
    suite: &str,
    name: &str,
    outcome: &str,
    ms: Option<i64>,
) -> (String, String, String, Option<i64>) {
    (suite.into(), name.into(), outcome.into(), ms)
}

/// (source, partial, branch) of the run on `commit`, if one was recorded.
fn run(conn: &Connection, commit: &str) -> Option<(String, bool, Option<String>)> {
    conn.query_row(
        "SELECT source, partial, branch FROM runs WHERE commit_sha = ?1",
        [commit],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .ok()
}

fn count_runs(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("SELECT count(*) FROM runs", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn backfill_records_runs_whose_verdicts_match_the_logs() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains("found 11 runs; read 5; skipped 6"))
        .stdout(predicate::str::contains("recorded 5 runs"));
    let conn = Connection::open(&db).unwrap();

    // clojure.test names only failing tests: the run holds those, and is
    // partial, since its passing tests are not named.
    assert_eq!(
        run(&conn, RUN_101),
        Some(("backfill".into(), true, Some("main".into())))
    );
    assert_eq!(
        verdicts(&conn, RUN_101),
        [
            verdict("widgets.flywheel-test", "fixtures", "error", None),
            verdict("widgets.spring-test", "winds-twice", "failed", None),
            verdict(
                "widgets.sprocket-test",
                "rejects-a-bent-cog",
                "failed",
                None
            ),
            verdict("widgets.sprocket-test", "spins-under-load", "error", None),
        ]
    );

    // nextest names every test: the run is whole.
    assert_eq!(
        run(&conn, RUN_102),
        Some(("backfill".into(), false, Some("main".into())))
    );
    assert_eq!(
        verdicts(&conn, RUN_102),
        [
            verdict(
                "sprocket-works",
                "widgets::parses_a_sprocket",
                "passed",
                Some(4)
            ),
            verdict(
                "sprocket-works",
                "widgets::rejects_a_bent_cog",
                "failed",
                Some(12)
            ),
            verdict(
                "sprocket-works",
                "widgets::spins_freely",
                "passed",
                Some(31)
            ),
            verdict(
                "sprocket-works",
                "widgets::spins_under_load",
                "passed",
                Some(1150)
            ),
            verdict("widgets::gear-teeth", "counts_teeth", "passed", Some(2)),
            verdict(
                "widgets::gear-teeth",
                "meshes_with_a_rack",
                "failed",
                Some(1000)
            ),
        ]
    );

    // A JUnit artifact is read in preference to the job's log. The run is
    // whole: its job's log names no test its JUnit leaves out, and its
    // other artifact went as its retention says.
    assert_eq!(
        run(&conn, RUN_103),
        Some(("backfill".into(), false, Some("main".into())))
    );
    assert_eq!(
        verdicts(&conn, RUN_103),
        [
            verdict("widgets.chain-test", "links-bend", "passed", Some(50)),
            verdict("widgets.chain-test", "links-hold", "passed", Some(120)),
            verdict("widgets.chain-test", "links-snap", "failed", Some(44)),
        ]
    );
}

#[test]
fn an_unreadable_log_is_named_and_never_counted_as_green() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &[])
        .success()
        .stderr(predicate::str::contains(
            "unreadable test output, not recorded: run 104 attempt 1, job \"test\": \
             the log ends inside a `lein test` run, before its summary",
        ))
        .stderr(predicate::str::contains(
            "unreadable test output, not recorded: run 109 attempt 1, job \"test (shard 2)\": \
             the log ends inside a nextest run, before its summary",
        ))
        .stdout(predicate::str::contains(
            "1 every log or artifact file with test output was unreadable",
        ));
    let conn = Connection::open(&db).unwrap();
    // 104's only log was unreadable: nothing of it is recorded, not even
    // the failure it showed before the crash.
    assert_eq!(run(&conn, RUN_104), None);
    // 109 keeps its readable job, as a partial run; the two tests the cut
    // off log showed passing are not recorded as passing.
    assert_eq!(
        run(&conn, RUN_109),
        Some(("backfill".into(), true, Some("main".into())))
    );
    assert_eq!(
        verdicts(&conn, RUN_109),
        [
            verdict(
                "sprocket-works",
                "widgets::parses_a_sprocket",
                "passed",
                Some(6)
            ),
            verdict(
                "sprocket-works",
                "widgets::spins_freely",
                "passed",
                Some(20)
            ),
        ]
    );
}

#[test]
fn a_cancelled_runs_cut_off_log_is_skipped_as_cancelled_not_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains(
            "1 cancelled before its tests finished",
        ))
        // 104, cut off by a crash in a run that was not cancelled, is
        // still the one unreadable run.
        .stdout(predicate::str::contains(
            "1 every log or artifact file with test output was unreadable",
        ))
        .stderr(predicate::str::contains("run 110").not())
        .stderr(predicate::str::contains("run 111").not());
    let conn = Connection::open(&db).unwrap();
    // 110's one log stops partway: nothing of it is recorded, not even
    // the failure it showed before it was cancelled.
    assert_eq!(run(&conn, RUN_110), None);
    // 111 keeps the job whose tests finished, as a partial run; the job
    // cut off leaves its tests out.
    assert_eq!(
        run(&conn, RUN_111),
        Some(("backfill".into(), true, Some("main".into())))
    );
    assert_eq!(
        verdicts(&conn, RUN_111),
        [verdict(
            "widgets.spring-test",
            "winds-twice",
            "failed",
            None
        )]
    );
}

#[test]
fn backfilling_again_adds_no_duplicate_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &[])
        .success()
        .stderr(predicate::str::contains("run 104"));
    assert_eq!(count_runs(&db), 5);
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains(
            "found 11 runs; read 0; skipped 11",
        ))
        .stdout(predicate::str::contains("5 already recorded"))
        .stdout(predicate::str::contains("recorded 0 runs"))
        // 104, unreadable, was noted by the first backfill: it is counted
        // so again, but not read again, so not named again.
        .stdout(predicate::str::contains(
            "1 every log or artifact file with test output was unreadable",
        ))
        .stderr(predicate::str::contains("run 104").not());
    assert_eq!(count_runs(&db), 5);
}

#[test]
fn a_dry_run_counts_what_it_found_read_and_skipped_and_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &["--dry-run"])
        .success()
        .stdout(predicate::str::contains(
            "found 11 runs; read 5; skipped 6:",
        ))
        .stdout(predicate::str::contains("1 not completed"))
        .stdout(predicate::str::contains(
            "1 every log or artifact file with test output was unreadable",
        ))
        .stdout(predicate::str::contains(
            "1 no test named: clojure.test names only failing tests, and none failed",
        ))
        .stdout(predicate::str::contains("1 logs and artifacts expired"))
        .stdout(predicate::str::contains("1 no test output"))
        .stdout(predicate::str::contains(
            "dry run: would record 5 runs; nothing written",
        ))
        .stderr(predicate::str::contains("run 104 attempt 1, job \"test\""));
    assert!(!db.exists(), "a dry run creates no store");

    // Against a store that has them, a dry run counts them as recorded.
    backfill(&db, &[]).success();
    backfill(&db, &["--dry-run"])
        .success()
        .stdout(predicate::str::contains("5 already recorded"))
        .stdout(predicate::str::contains("would record 0 runs"))
        // 104, noted unreadable, is not read again.
        .stderr(predicate::str::contains("run 104").not());
    assert_eq!(count_runs(&db), 5);
}

#[test]
fn backfill_has_no_option_to_shorten_the_range() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &["--since", "2026-10-05"])
        .code(2)
        .stderr(predicate::str::contains("unexpected argument '--since'"));
}

/// The CI variables native recording reads a run's identity from.
const ACTIONS_RUN_VARS: [&str; 3] = ["GITHUB_RUN_ID", "GITHUB_RUN_ATTEMPT", "GITHUB_SERVER_URL"];

/// `greenshift ingest` the JUnit report `report` (under fixtures/) into
/// `db`, natively, under the Actions variables `env` sets (none: outside
/// Actions).
fn ingest_natively(db: &Path, report: &str, env: &[(&str, &str)]) {
    let mut command = Command::cargo_bin("greenshift").expect("binary builds");
    for var in ACTIONS_RUN_VARS {
        command.env_remove(var);
    }
    command
        .envs(env.iter().copied())
        .args(["ingest", "--db"])
        .arg(db)
        .arg(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("fixtures")
                .join(report),
        )
        .assert()
        .success();
}

/// Backfilled runs, by commit, sorted.
fn backfilled(db: &Path) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut statement = conn
        .prepare("SELECT commit_sha FROM runs WHERE source = 'backfill' ORDER BY commit_sha")
        .unwrap();
    statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_run_recorded_natively_is_skipped_by_its_run_id_and_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    // Run 103, attempt 1, recorded natively; and run 102 at attempt 1,
    // while the forge lists its attempt 2, which lists the jobs it did not
    // re-run as its own: it may hold the native run's results again.
    // Each from a report of its own: the same report twice is one run.
    for (id, attempt, report) in [
        ("103", "1", "nextest.xml"),
        ("102", "1", "vaelii-run-vars.xml"),
    ] {
        ingest_natively(
            &db,
            report,
            &[
                ("GITHUB_RUN_ID", id),
                ("GITHUB_RUN_ATTEMPT", attempt),
                ("GITHUB_SERVER_URL", "https://GitHub.com"),
            ],
        );
    }
    backfill(&db, &["--dry-run"])
        .success()
        .stdout(predicate::str::contains(
            "found 11 runs; read 3; skipped 8:",
        ))
        .stdout(predicate::str::contains("2 already recorded natively"))
        .stdout(predicate::str::contains("would record 3 runs"));
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains("2 already recorded natively"))
        .stdout(predicate::str::contains("recorded 3 runs"));
    // Every native run has its run id: nothing is cut by date, so 109 and
    // 111, created before the native runs were recorded, are recorded too.
    assert_eq!(backfilled(&db), [RUN_101, RUN_109, RUN_111]);
}

#[test]
fn a_native_run_with_no_run_id_cuts_backfill_at_its_time() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    // A native run recorded before native runs kept their run id, on
    // 2026-10-04, after runs 101 and 102 had finished, before 103 began.
    ingest_natively(&db, "nextest.xml", &[]);
    Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE runs SET ingested_at = '2026-10-04T00:00:00.000Z'",
            [],
        )
        .unwrap();
    let cut = "8 not finished before the oldest native run, which has no CI run id";
    backfill(&db, &["--dry-run"])
        .success()
        .stdout(predicate::str::contains(
            "found 11 runs; read 2; skipped 9:",
        ))
        .stdout(predicate::str::contains(cut))
        .stdout(predicate::str::contains("1 not completed"))
        .stdout(predicate::str::contains("would record 2 runs"));
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains(cut))
        .stdout(predicate::str::contains("recorded 2 runs"));
    assert_eq!(backfilled(&db), [RUN_101, RUN_102]);
}

#[test]
fn a_run_still_going_when_a_native_run_with_no_run_id_was_recorded_is_cut() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    // Run 102 was created at 09:13:52 and finished at 09:24:52: a native
    // run recorded at 09:20 may be its own.
    ingest_natively(&db, "nextest.xml", &[]);
    Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE runs SET ingested_at = '2026-10-03T09:20:00.000Z'",
            [],
        )
        .unwrap();
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains(
            "9 not finished before the oldest native run, which has no CI run id",
        ))
        .stdout(predicate::str::contains("recorded 1 run "));
    assert_eq!(backfilled(&db), [RUN_101]);
}
