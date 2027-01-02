use super::*;
use crate::cli::{parse, Backend as BackendCommand, Command};
use crate::plan::HistoryState;

fn test(suite: &str, name: &str) -> InventoryTest {
    InventoryTest::new(Tainted::raw(suite), Tainted::raw(name))
}

#[test]
fn both_groups_run_rich_first() {
    let (a, b) = (test("s", "a"), test("s", "b"));
    let (rich, poor) = ([&a], [&b]);
    let groups: Vec<_> = planned_groups(&rich, &poor).collect();
    let classes: Vec<Class> = groups.iter().map(|(class, _)| *class).collect();
    assert_eq!(classes, [Class::Rich, Class::Poor]);
    assert_eq!(groups[0].1, [&a]);
    assert_eq!(groups[1].1, [&b]);
}

#[test]
fn an_empty_group_is_not_run() {
    let a = test("s", "a");
    let classes = |rich: &[&InventoryTest], poor: &[&InventoryTest]| -> Vec<Class> {
        planned_groups(rich, poor).map(|g| g.0).collect()
    };
    assert_eq!(classes(&[&a], &[]), [Class::Rich]);
    assert_eq!(classes(&[], &[&a]), [Class::Poor]);
    // With no test at all, rich runs empty, so the runner decides.
    let none: Vec<_> = planned_groups(&[], &[]).collect();
    assert_eq!(none.len(), 1);
    assert_eq!(none[0].0, Class::Rich);
    assert!(none[0].1.is_empty());
}

#[test]
fn the_exit_status_is_the_first_failure() {
    assert_eq!(combined([]), 0);
    assert_eq!(combined([0, 0]), 0);
    assert_eq!(combined([100, 0]), 100);
    assert_eq!(combined([0, 100]), 100);
    assert_eq!(combined([0, 101, 100]), 101);
    assert_eq!(combined([4, 100]), 4);
}

#[cfg(unix)]
#[test]
fn a_process_exit_status_becomes_greenshifts() {
    use std::os::unix::process::ExitStatusExt;
    // Wait statuses: the code in the second byte, a signal in the first.
    assert_eq!(exit_code(ExitStatus::from_raw(0)), 0);
    assert_eq!(exit_code(ExitStatus::from_raw(100 << 8)), 100);
    assert_eq!(exit_code(ExitStatus::from_raw(9)), 128 + 9);
}

fn options(args: &[&str]) -> RunOptions {
    let argv = ["greenshift", "run", "nextest"].iter().chain(args);
    let Command::Run(run) = parse(argv).unwrap().command else {
        panic!("not run");
    };
    let BackendCommand::Nextest(args) = run.backend else {
        panic!("not nextest");
    };
    args.options
}

#[test]
fn the_run_is_recorded_as_from_its_source() {
    let opts = options(&[]);
    assert_eq!(opts.select.source, ["nextest"]);
    assert_eq!(record_source(&opts, "nextest"), "nextest");
    let opts = options(&["--source", "ci-linux"]);
    assert_eq!(opts.select.source, ["ci-linux"]);
    assert_eq!(record_source(&opts, "nextest"), "ci-linux");
}

#[test]
fn test_record_identical_execution_reports_create_distinct_unkeyed_observations() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("execution.xml");
    let xml = r#"<testsuite name="gears"><testcase name="turns" time="0.012"/></testsuite>"#;
    std::fs::write(&file, xml).unwrap();
    let database = directory.path().join("history.sqlite");
    let opts = options(&[
        "--db",
        database.to_str().unwrap(),
        "--commit",
        "abcdef1",
        "--branch",
        "fixture",
    ]);
    // The real runner adapter must record executions, not import retries.
    // Keep the file bytes and commit identical across both calls.
    record(&opts, "nextest", std::slice::from_ref(&file), Part::Whole);
    record(&opts, "nextest", std::slice::from_ref(&file), Part::Whole);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), xml);
    let connection = rusqlite::Connection::open(database).unwrap();
    let counts: (i64, i64, i64, i64) = connection
        .query_row(
            "SELECT count(*), count(DISTINCT history_id),
             (SELECT count(*) FROM results),
             (SELECT count(*) FROM report_memberships) FROM runs",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    assert_eq!(counts, (2, 2, 2, 0));
}

#[test]
fn a_store_that_cannot_be_read_plans_every_test_rich() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    std::fs::write(&db, "not a SQLite file, but long enough to be read as one").unwrap();
    let opts = options(&["--db", db.to_str().unwrap()]);
    let tests = [test("s", "a"), test("s", "b")];
    let (history, groups) = cli::plan_groups(&opts.select, &tests).unwrap();
    assert_eq!(history, HistoryState::Error);
    assert_eq!(groups.rich(), tests.iter().collect::<Vec<_>>());
    assert!(groups.poor().is_empty());
}

#[test]
fn no_store_plans_every_test_rich() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("new/history.sqlite");
    let opts = options(&["--db", db.to_str().unwrap()]);
    let tests = [test("s", "a")];
    let (history, groups) = cli::plan_groups(&opts.select, &tests).unwrap();
    assert_eq!(history, HistoryState::Ok);
    assert_eq!(groups.rich(), [&tests[0]]);
    assert!(groups.poor().is_empty());
}

#[test]
fn run_takes_options_and_arguments_after_a_separator() {
    let argv = [
        "greenshift",
        "run",
        "nextest",
        "--db",
        "h.sqlite",
        "--commit",
        "ABCDEF1",
        "--min-runs",
        "3",
        "--max-filterset-bytes",
        "500",
        "--",
        "--no-fail-fast",
        "-E",
        "test(x)",
    ];
    let Command::Run(run) = parse(argv).unwrap().command else {
        panic!("not run");
    };
    let BackendCommand::Nextest(args) = run.backend else {
        panic!("not nextest");
    };
    assert_eq!(args.options.select.db, PathBuf::from("h.sqlite"));
    assert_eq!(
        args.options.commit.as_ref().map(|c| c.as_str()),
        Some("abcdef1")
    );
    assert_eq!(args.options.select.min_runs, 3);
    assert_eq!(args.max_filterset_bytes, 500);
    assert_eq!(args.args, ["--no-fail-fast", "-E", "test(x)"]);
    // Arguments for nextest come after `--`, and a backend is named.
    assert!(parse(["greenshift", "run", "nextest", "--no-fail-fast"]).is_err());
    assert!(parse(["greenshift", "run"]).is_err());
    assert!(parse(["greenshift", "run", "kaocha"]).is_err());
    assert!(parse(["greenshift", "run", "nextest", "--branch", ""]).is_err());
    assert!(parse(["greenshift", "run", "nextest", "--tag", ""]).is_err());
    let both = ["--branch", "main", "--tag", "v1"];
    assert!(parse(["greenshift", "run", "nextest"].into_iter().chain(both)).is_err());
    assert_eq!(
        options(&["--branch", "topic"]).branch.as_deref(),
        Some("topic")
    );
    assert_eq!(options(&["--tag", "v1.2.0"]).tag.as_deref(), Some("v1.2.0"));
}

#[test]
fn one_group_needs_a_commit_and_the_poor_one_takes_no_history_to_plan_from() {
    let refuses = |args: &[&str]| {
        for runner in ["nextest", "lein"] {
            let run = ["greenshift", "run", runner];
            assert!(parse(run.iter().chain(args)).is_err(), "{runner} {args:?}");
        }
    };
    refuses(&["--rich-to", "d"]);
    refuses(&["--poor-from", "d"]);
    let commit = ["--commit", "abcdef1"];
    refuses(&[&commit[..], &["--rich-to", "d", "--poor-from", "d"]].concat());
    for planning in [
        ["--min-runs", "3"],
        ["--coverage", "90"],
        ["--confidence", "90"],
        ["--estimator", "wilson"],
        ["--history-remote", "r"],
        ["--history-cache-dir", "c"],
    ] {
        refuses(&[&commit[..], &["--poor-from", "d"], &planning].concat());
        let rich = options(&[&commit[..], &["--rich-to", "d"], &planning].concat());
        assert_eq!(rich.rich_to.as_deref(), Some(Path::new("d")));
    }
    let poor = options(&[&commit[..], &["--poor-from", "d", "--source", "ci"]].concat());
    assert_eq!(poor.poor_from.as_deref(), Some(Path::new("d")));
}

/// A backend that fails the test if the run gets as far as listing or
/// planning anything.
struct Untouchable;

impl Backend for Untouchable {
    fn name(&self) -> &'static str {
        "untouchable"
    }
    fn list(&self, _dir: &Path) -> anyhow::Result<Listed> {
        panic!("the run listed tests")
    }
    fn invocations(
        &self,
        _class: Class,
        _tests: &[&InventoryTest],
        _dir: &Path,
    ) -> anyhow::Result<Vec<Invocation>> {
        panic!("the run planned invocations")
    }
}

/// `run` itself refuses an occupied delta artifact path, before it restores,
/// lists or records anything, and leaves what is there as it was.
#[test]
fn run_refuses_an_occupied_delta_artifact_path_before_any_work() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    let artifact = dir.path().join("delta.sqlite");
    std::fs::write(&artifact, "an earlier run's artifact").unwrap();
    let opts = options(&[
        "--db",
        db.to_str().unwrap(),
        "--history-remote",
        "ssh://history.invalid/history.git",
        "--history-artifact",
        artifact.to_str().unwrap(),
        "--history-artifact-mode",
        "delta",
    ]);
    assert_eq!(run(&Untouchable, &opts).unwrap(), ExitCode::from(2));
    assert!(!db.exists());
    assert_eq!(
        std::fs::read(&artifact).unwrap(),
        b"an earlier run's artifact"
    );
}

/// Only delta mode refuses: full mode still replaces an earlier artifact.
#[test]
fn an_occupied_artifact_path_is_refused_only_in_delta_mode() {
    let dir = tempfile::tempdir().unwrap();
    let artifact = dir.path().join("artifact.sqlite");
    std::fs::write(&artifact, "an earlier run's artifact").unwrap();
    let path = artifact.to_str().unwrap();
    let delta = options(&[
        "--history-artifact",
        path,
        "--history-artifact-mode",
        "delta",
    ]);
    assert_eq!(
        refuse_occupied_delta_artifact(&delta),
        Some(ExitCode::from(2))
    );
    let full = options(&["--history-artifact", path]);
    assert_eq!(refuse_occupied_delta_artifact(&full), None);
    let free = dir.path().join("free.sqlite");
    let free = options(&[
        "--history-artifact",
        free.to_str().unwrap(),
        "--history-artifact-mode",
        "delta",
    ]);
    assert_eq!(refuse_occupied_delta_artifact(&free), None);
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut sidecar = db.as_os_str().to_os_string();
    sidecar.push(suffix);
    PathBuf::from(sidecar)
}

/// The store's sidecars normally do not exist between runs, so the
/// occupied-path refusal does not see them; this check does, however the
/// directory is spelled, and matches nothing else.
#[test]
fn names_a_store_sidecar_matches_the_stores_absent_sidecars_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    std::fs::write(&db, "the store's own main file").unwrap();
    for suffix in ["-journal", "-wal", "-shm"] {
        let sidecar = sidecar(&db, suffix);
        assert!(!sidecar.exists(), "{suffix}");
        assert!(names_a_store_sidecar(&sidecar, &db), "{suffix}");
        let respelled = dir.path().join(".").join(sidecar.file_name().unwrap());
        assert!(names_a_store_sidecar(&respelled, &db), "{suffix}");
    }
    assert!(!names_a_store_sidecar(&db, &db));
    assert!(!names_a_store_sidecar(
        &dir.path().join("delta.sqlite"),
        &db
    ));
    let elsewhere = tempfile::tempdir().unwrap();
    let other = elsewhere.path().join("history.sqlite-wal");
    assert!(!names_a_store_sidecar(&other, &db));
}

/// SQLite puts the sidecars of a symlinked store beside the file the link
/// resolves to, so a delta named as one of those is the store's too.
#[cfg(unix)]
#[test]
fn names_a_store_sidecar_follows_a_symlinked_store_to_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir(&real).unwrap();
    std::fs::create_dir(&link).unwrap();
    let target = real.join("history.sqlite");
    std::fs::write(&target, "the store's own main file").unwrap();
    let db = link.join("history.sqlite");
    std::os::unix::fs::symlink(&target, &db).unwrap();
    for suffix in ["-journal", "-wal", "-shm"] {
        assert!(
            names_a_store_sidecar(&sidecar(&target, suffix), &db),
            "{suffix}"
        );
    }
    assert!(!names_a_store_sidecar(&real.join("delta.sqlite"), &db));
}

/// A delta written at a store sidecar path would later be read as the
/// store's own journal, so none is written there.
#[test]
fn a_delta_artifact_at_an_absent_store_sidecar_path_is_not_written() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    let file = dir.path().join("execution.xml");
    std::fs::write(
        &file,
        r#"<testsuite name="gears"><testcase name="holds"/></testsuite>"#,
    )
    .unwrap();
    let opts = options(&["--db", db.to_str().unwrap(), "--branch", "fixture"]);
    let history_id = record(&opts, "nextest", std::slice::from_ref(&file), Part::Whole).unwrap();
    for suffix in ["-journal", "-wal", "-shm"] {
        let sidecar = sidecar(&db, suffix);
        let opts = options(&[
            "--db",
            db.to_str().unwrap(),
            "--history-artifact",
            sidecar.to_str().unwrap(),
            "--history-artifact-mode",
            "delta",
        ]);
        assert_eq!(refuse_occupied_delta_artifact(&opts), None, "{suffix}");
        export_history_artifact(&opts, &sidecar, Some(history_id.clone()));
        assert!(!sidecar.exists(), "a delta was written at {suffix}");
    }
}

fn case(suite: &str, name: &str, outcome: crate::junit::Outcome) -> TestCase {
    TestCase::new(Tainted::raw(suite), Tainted::raw(name), outcome, None)
}

#[test]
fn a_planned_tests_result_is_its_own_suites_however_many_there_are() {
    use crate::junit::Outcome::Passed;
    let handed = Handoff {
        backend: "nextest".into(),
        source: "nextest".into(),
        commit: "abcdef1".parse().unwrap(),
        partial_run: None,
        rich_junit: Vec::new(),
        rich_stopped: false,
        rich: vec![test("one", "turns"), test("one", "holds")],
        poor: vec![test("two", "turns")],
    };
    let (one, holds) = (case("one", "turns", Passed), case("one", "holds", Passed));
    // Three results of three planned tests, but two are of one test.
    assert_eq!(
        handed.without_result([&one, &holds, &one]),
        [&test("two", "turns")]
    );
    let two = case("two", "turns", Passed);
    assert!(handed.without_result([&one, &holds, &two]).is_empty());
    assert_eq!(handed.without_result([]).len(), 3);
}

#[test]
fn nextest_results_outside_the_group_are_told_from_what_else_it_reports() {
    use crate::junit::Outcome::{Failed, Passed, Skipped};
    let nextest = nextest::Nextest::new(&[], None, 1000).unwrap();
    let group = [test("one", "turns"), test("two", "tab\there")];
    let outside = |case: TestCase| nextest.outside_group(&case, &group);
    assert!(outside(case("one", "holds", Passed)));
    assert!(outside(case("one", "holds", Failed)));
    assert!(outside(case("three", "turns", Passed)));
    assert!(!outside(case("one", "holds", Skipped)));
    assert!(!outside(case("@setup-script:prepare", "prepare", Passed)));
    // How nextest writes the second test's name.
    assert!(!outside(case("two", "tabhere", Passed)));
    // That excuses no other name of the suite, nor the name in another suite.
    assert!(outside(case("two", "zeta", Passed)));
    assert!(outside(case("one", "tabhere", Passed)));
}
