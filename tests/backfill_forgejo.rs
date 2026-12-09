//! Runs `greenshift backfill --ci forgejo` against a recorded Forgejo
//! Actions history: fixtures/backfill/forgejo holds a saved run list and,
//! for each run, its jobs, artifacts, job logs and artifact archives,
//! under the API's paths (below `/api/v1`). Nothing here touches the
//! network.
//!
//! The recording's runs, oldest first:
//!
//! - 7201: a tag push (v1.0.0), success, with a JUnit artifact listed under
//!   `artifacts`; the listing gives no start.
//! - 7202: a push to main, failure: `greenshift run lein`'s log, two `lein
//!   test`s with one failure, and its history artifact (no JUnit), listed
//!   as a bare list.
//! - 7203: a push to main, success, its job run again (attempt 2): a green
//!   lein log, which names no test.
//! - 7204: a push to main, cancelled by a newer push: its lein log stops
//!   inside a `lein test` run.
//! - 7205: a pull request's run (`#12`).
//! - 7206: a push still running.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use rusqlite::Connection;

const RUN_7201: &str = "1c2b3a49581c2b3a49581c2b3a49581c2b3a4958";
const RUN_7202: &str = "2d3c4b5a692d3c4b5a692d3c4b5a692d3c4b5a69";
const RUN_7204: &str = "3f4e5d6c7b3f4e5d6c7b3f4e5d6c7b3f4e5d6c7b";

const API: &str = "https://forgejo.example.org/api/v1";

fn recording() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/backfill/forgejo")
}

fn greenshift() -> Command {
    let mut command = Command::cargo_bin("greenshift").expect("binary builds");
    command
        .env_remove("GITHUB_TOKEN")
        .env_remove("FORGEJO_TOKEN");
    command
}

fn backfill(db: &Path, extra: &[&str]) -> assert_cmd::assert::Assert {
    greenshift()
        .args([
            "backfill",
            "--ci",
            "forgejo",
            "--api-url",
            API,
            "--repo",
            "acme/widgets",
            "--db",
        ])
        .arg(db)
        .arg("--recorded")
        .arg(recording())
        .args(extra)
        .assert()
}

/// (source, partial, branch, started_at) of the run on `commit`.
fn run(conn: &Connection, commit: &str) -> Option<(String, bool, Option<String>, String)> {
    conn.query_row(
        "SELECT source, partial, branch, started_at FROM runs WHERE commit_sha = ?1",
        [commit],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    )
    .ok()
}

/// The verdicts recorded for the run on `commit`: (suite, name, outcome),
/// sorted.
fn verdicts(conn: &Connection, commit: &str) -> Vec<(String, String, String)> {
    let mut statement = conn
        .prepare(
            "SELECT t.suite, t.name, r.outcome FROM results r
             JOIN tests t ON t.id = r.test_id JOIN runs ON runs.id = r.run_id
             WHERE runs.commit_sha = ?1 ORDER BY t.suite, t.name",
        )
        .unwrap();
    statement
        .query_map([commit], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn backfill_reads_forgejos_runs() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains(
            "backfill from acme/widgets on forgejo.example.org (Forgejo)",
        ))
        .stdout(predicate::str::contains("found 6 runs; read 2; skipped 4:"))
        .stdout(predicate::str::contains("1 not completed"))
        .stdout(predicate::str::contains("1 not a push"))
        .stdout(predicate::str::contains("1 no test named"))
        .stdout(predicate::str::contains("recorded 2 runs"));
    let conn = Connection::open(&db).unwrap();

    // The lein log names only its failure: partial. Its history artifact
    // holds no JUnit.
    assert_eq!(
        run(&conn, RUN_7202),
        Some((
            "backfill".into(),
            true,
            Some("main".into()),
            "2026-12-02T10:12:28.000Z".into()
        ))
    );
    assert_eq!(
        verdicts(&conn, RUN_7202),
        [(
            "widgets.sprocket-test".into(),
            "rejects-a-bent-cog".into(),
            "failed".into()
        )]
    );

    // The JUnit artifact names every test: whole. Its listing gives no
    // start, so it started when it was created.
    let (source, partial, _, started) = run(&conn, RUN_7201).unwrap();
    assert_eq!(
        (source.as_str(), partial, started.as_str()),
        ("backfill", false, "2026-12-01T10:00:00.000Z")
    );
    assert_eq!(verdicts(&conn, RUN_7201).len(), 3);

    // Backfilling again adds nothing.
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains("2 already recorded"))
        .stdout(predicate::str::contains("recorded 0 runs"));
}

#[test]
fn a_cancelled_run_is_skipped_as_cancelled_not_warned_as_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains(
            "1 cancelled before its tests finished",
        ))
        .stdout(predicate::str::contains("unreadable").not())
        .stderr(predicate::str::contains("unreadable").not())
        .stderr(predicate::str::contains("run 7204").not());
    let conn = Connection::open(&db).unwrap();
    assert_eq!(run(&conn, RUN_7204), None);
}

#[test]
fn a_run_recorded_natively_inside_forgejo_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    // Run 7202 recorded natively, as its log shows `greenshift run lein`
    // did; and 7203 at attempt 1, while the forge lists its attempt 2.
    // Each from a report of its own: the same report twice is one run.
    let other = dir.path().join("other.xml");
    std::fs::write(
        &other,
        r#"<testsuites><testsuite name="widgets"><testcase classname="widgets.chain-test" name="links-snap"/></testsuite></testsuites>"#,
    )
    .unwrap();
    let nextest = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/nextest.xml");
    for (id, report) in [("7202", nextest.as_path()), ("7203", other.as_path())] {
        greenshift()
            .env("GITHUB_RUN_ID", id)
            .env("GITHUB_RUN_ATTEMPT", "1")
            .env("GITHUB_SERVER_URL", "https://forgejo.example.org")
            .args(["ingest", "--db"])
            .arg(&db)
            .arg(report)
            .assert()
            .success();
    }
    backfill(&db, &[])
        .success()
        .stdout(predicate::str::contains("2 already recorded natively"))
        .stdout(predicate::str::contains("recorded 1 run "));
    // Only 7201 is backfilled.
    let conn = Connection::open(&db).unwrap();
    assert_eq!(run(&conn, RUN_7202), None);
    assert_eq!(
        run(&conn, RUN_7201).map(|run| run.0),
        Some("backfill".into())
    );
}

#[test]
fn backfill_from_forgejo_needs_its_api_url() {
    let dir = tempfile::tempdir().unwrap();
    greenshift()
        .args([
            "backfill",
            "--ci",
            "forgejo",
            "--repo",
            "acme/widgets",
            "--db",
        ])
        .arg(dir.path().join("history.sqlite"))
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--api-url"));
}

#[test]
fn backfill_help_names_forgejo() {
    greenshift()
        .args(["backfill", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Forgejo"))
        .stdout(predicate::str::contains("FORGEJO_TOKEN"))
        // `--ci` takes init's forges, whose help is about init's workflows.
        .stdout(predicate::str::contains("Not isolated").not())
        .stdout(predicate::str::contains("separate publisher").not());
}
