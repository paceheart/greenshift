//! `run lein --rich-to DIR` and `run lein --poor-from DIR`: one plan run as
//! two CI jobs, recorded as one run.

use super::*;

use greenshift::plan::InventoryTest;
use greenshift::run::handoff::Handoff;
use greenshift::tainted::Tainted;

const COMMIT: &str = "abcdef1";

/// The tests of [`Project::passing`], which pass unless `FAIL` names them.
const PASSING: &[(&str, &str)] = &[
    ("scratch.macro-test", "a-property"),
    ("scratch.macro-test", "made-by-macro"),
    ("scratch.plain-test", "adds"),
    ("scratch.plain-test", "flips"),
    ("scratch.plain-test", "kept-private"),
];

fn results(failed: &[&str]) -> Vec<(String, String, String)> {
    PASSING
        .iter()
        .map(|&(suite, name)| {
            let outcome = if failed.contains(&name) {
                "failed"
            } else {
                "passed"
            };
            (suite.into(), name.into(), outcome.into())
        })
        .collect()
}

/// The names of the testcases in the JUnit files in `dir`, sorted.
fn cases(dir: &std::path::Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let report = greenshift::junit::parse_file(&entry.unwrap().path()).unwrap();
        names.extend(report.into_cases().map(|c| c.name().as_raw().to_owned()));
    }
    names.sort();
    names
}

impl Project {
    /// A project without the tests that always fail.
    fn passing() -> Project {
        let project = Project::new();
        for file in ["errors_test", "fixture_test"] {
            std::fs::remove_file(project.root().join(format!("test/scratch/{file}.clj"))).unwrap();
        }
        project.init();
        project
    }

    fn at(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_owned()
    }

    fn rich_job(&self, fail: &[&str]) -> Output {
        let (handed, reports) = (self.at("handed-on"), self.at("reports"));
        self.run(
            &[
                "--commit",
                COMMIT,
                "--min-runs",
                "1",
                "--rich-to",
                &handed,
                "--junit-dir",
                &reports,
            ],
            fail,
        )
    }

    fn poor_job(&self, fail: &[&str]) -> Output {
        let (handed, reports) = (self.at("handed-on"), self.at("reports"));
        self.run(
            &[
                "--commit",
                COMMIT,
                "--poor-from",
                &handed,
                "--junit-dir",
                &reports,
            ],
            fail,
        )
    }

    /// The commit of the newest run.
    fn newest_commit(&self) -> Option<String> {
        Connection::open(&self.db)
            .unwrap()
            .query_row(
                "SELECT commit_sha FROM runs ORDER BY id DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }
}

#[test]
fn the_poor_job_keeps_the_rich_jobs_split_and_records_what_one_command_records() {
    let _turn = turn();
    if !lein_ready() {
        return;
    }
    let mut project = Project::passing();
    // flips is the one failure on record: rich, and the rest poor.
    let seed = project.run(&["--min-runs", "1"], &["flips"]);
    assert_eq!(seed.status.code(), Some(1), "{}", text(&seed.stderr));
    let single = project.dir.path().join("single.sqlite");
    std::fs::copy(&project.db, &single).unwrap();

    let rich = project.rich_job(&["kept-private"]);
    assert_eq!(rich.status.code(), Some(0), "{}", text(&rich.stderr));
    let reports = project.dir.path().join("reports");
    assert_eq!(cases(&reports), ["flips"]);
    let runs = project.runs();
    assert!(runs[1].partial);
    assert_eq!(runs[1].results.len(), 1);

    // adds fails in a run between the jobs: a plan made now has it rich.
    let between = project.run(&["--commit", "1234567", "--min-runs", "1"], &["adds"]);
    assert_eq!(between.status.code(), Some(1), "{}", text(&between.stderr));

    let poor = project.poor_job(&["kept-private"]);
    assert_eq!(poor.status.code(), Some(1), "{}", text(&poor.stderr));
    let mut names: Vec<&str> = PASSING.iter().map(|&(_, name)| name).collect();
    names.sort();
    assert_eq!(cases(&reports), names, "every test ran once");
    let runs = project.runs();
    assert_eq!(runs.len(), 3);
    assert_eq!(project.newest_commit().as_deref(), Some(COMMIT));
    let both = runs.into_iter().next_back().unwrap();
    assert!(!both.partial);
    assert_eq!(both.results, results(&["kept-private"]));

    project.db = single;
    let out = project.run(&["--commit", COMMIT, "--min-runs", "1"], &["kept-private"]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out.stderr));
    assert_eq!(project.runs()[1], both);
}

#[test]
fn an_empty_group_leaves_the_run_full() {
    let _turn = turn();
    if !lein_ready() {
        return;
    }
    let project = Project::passing();
    // No history: every test is rich, and the poor job has none to run.
    let rich = project.rich_job(&[]);
    assert!(rich.status.success(), "{}", text(&rich.stderr));
    assert!(project.runs()[0].partial);
    let poor = project.poor_job(&[]);
    assert!(poor.status.success(), "{}", text(&poor.stderr));
    assert!(text(&poor.stderr).contains("no poor tests to run"));
    let runs = project.runs();
    assert_eq!(runs.len(), 1);
    assert!(!runs[0].partial);
    assert_eq!(runs[0].results, results(&[]));
    // No failure on record: every test is poor, and the rich job has none.
    std::fs::remove_dir_all(project.at("handed-on")).unwrap();
    let rich = project.rich_job(&[]);
    assert!(rich.status.success(), "{}", text(&rich.stderr));
    assert!(text(&rich.stderr).contains("no rich tests to run"));
    assert_eq!(project.runs().len(), 1);
    let poor = project.poor_job(&[]);
    assert!(poor.status.success(), "{}", text(&poor.stderr));
    let runs = project.runs();
    assert_eq!(runs.len(), 2);
    assert!(!runs[1].partial);
    assert_eq!(runs[1].results, results(&[]));
}

#[cfg(unix)]
#[test]
fn a_poor_job_killed_halfway_records_nothing() {
    use std::os::unix::process::CommandExt;
    let _turn = turn();
    if !lein_ready() {
        return;
    }
    let project = Project::passing();
    std::fs::write(
        project.root().join("test/scratch/hangs_test.clj"),
        "(ns scratch.hangs-test (:require [clojure.test :refer :all]))\n\
         (deftest hangs\n\
         \x20 (when-let [file (System/getenv \"HANG\")]\n\
         \x20   (spit file \"started\")\n\
         \x20   (Thread/sleep 120000))\n\
         \x20 (is true))\n",
    )
    .unwrap();
    let seed = project.run(&["--min-runs", "1"], &["flips"]);
    assert_eq!(seed.status.code(), Some(1), "{}", text(&seed.stderr));
    assert!(project.rich_job(&[]).status.success());
    let (handed, started) = (project.at("handed-on"), project.at("started"));
    let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("greenshift"));
    project.env(&mut cmd);
    let mut job = cmd
        .env("HANG", &started)
        .args(["run", "lein", "--db"])
        .arg(&project.db)
        .args(["--commit", COMMIT, "--poor-from", &handed])
        .process_group(0)
        .spawn()
        .unwrap();
    let waited = Instant::now();
    while !std::path::Path::new(&started).exists() {
        assert!(waited.elapsed().as_secs() < 110, "the poor group never ran");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let killed = std::process::Command::new("kill")
        .args(["-KILL", "--", &format!("-{}", job.id())])
        .status()
        .unwrap();
    assert!(killed.success());
    assert!(!job.wait().unwrap().success());
    let runs = project.runs();
    assert_eq!(runs.len(), 2);
    assert!(runs[1].partial);
    assert_eq!(runs[1].results.len(), 1, "{:?}", runs[1].results);
}

/// A plan with every test of `tests` poor, as a rich job with no rich test
/// hands it on.
fn every_test_poor(tests: &[(&str, &str)]) -> Handoff {
    Handoff {
        backend: "lein".into(),
        source: "lein".into(),
        commit: COMMIT.parse().unwrap(),
        partial_run: None,
        rich_junit: Vec::new(),
        rich_stopped: false,
        rich: Vec::new(),
        poor: tests
            .iter()
            .map(|&(suite, name)| InventoryTest::new(Tainted::raw(suite), Tainted::raw(name)))
            .collect(),
    }
}

fn refused(project: &Project, plan: &Handoff, why: &str) {
    let handed = project.dir.path().join("handed-on");
    let _ = std::fs::remove_dir_all(&handed);
    std::fs::create_dir(&handed).unwrap();
    plan.write(&handed).unwrap();
    let out = project.poor_job(&[]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains(why), "{why}: {err}");
    assert!(
        err.contains("no test was run and nothing was recorded"),
        "{err}"
    );
    assert!(!project.db.exists(), "{err}");
}

/// Refused before lein lists, so it needs no lein, no JDK and no turn.
#[test]
fn a_plan_of_another_commit_source_or_backend_or_none_is_refused() {
    let project = Project::new();
    let out = project.poor_job(&[]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(err.contains("could not read"), "{err}");
    let good = every_test_poor(PASSING);
    let mut plan = good.clone();
    plan.commit = "1234567".parse().unwrap();
    refused(&project, &plan, "is of commit 1234567, not abcdef1");
    let mut plan = good.clone();
    plan.source = "other".into();
    refused(&project, &plan, "is of source \"other\", not \"lein\"");
    let mut plan = good.clone();
    plan.backend = "nextest".into();
    refused(&project, &plan, "is of backend \"nextest\", not \"lein\"");
    let mut plan = good;
    plan.partial_run = Some("latest".into());
    refused(&project, &plan, "is damaged");
}

#[test]
fn a_plan_that_does_not_match_the_listing_is_refused() {
    let _turn = turn();
    if !lein_ready() {
        return;
    }
    let project = Project::passing();
    refused(
        &project,
        &every_test_poor(&PASSING[1..]),
        "1 listed test is in neither group (first: scratch.macro-test a-property)",
    );
    let more = [PASSING, &[("scratch.plain-test", "gone")]].concat();
    refused(
        &project,
        &every_test_poor(&more),
        "1 planned test is not listed (first: scratch.plain-test gone)",
    );
    // The whole listing, and no more, is taken.
    let handed = project.dir.path().join("handed-on");
    every_test_poor(PASSING).write(&handed).unwrap();
    let poor = project.poor_job(&[]);
    assert!(poor.status.success(), "{}", text(&poor.stderr));
    assert_eq!(project.runs()[0].results, results(&[]));
}

/// lein lists a test that its namespace's `test-ns-hook` leaves out, and
/// reports one that a test of another group calls. Both are healthy.
#[test]
fn a_run_is_full_when_every_planned_test_is_reported_and_partial_when_one_is_not() {
    let _turn = turn();
    if !lein_ready() {
        return;
    }
    let project = Project::passing();
    for (file, text) in [
        (
            "hook_test",
            "(ns scratch.hook-test (:require [clojure.test :refer :all]))\n\
             (deftest hooked (is true))\n\
             (deftest left-out (is true))\n\
             (defn test-ns-hook [] (hooked))\n",
        ),
        (
            "calls_test",
            "(ns scratch.calls-test\n\
             \x20 (:require [clojure.test :refer :all] [scratch.plain-test :as p]\n\
             \x20           [scratch.support :as s]))\n\
             (deftest calls (p/adds) (is (not (s/fail? \"calls\"))))\n",
        ),
    ] {
        std::fs::write(
            project.root().join(format!("test/scratch/{file}.clj")),
            text,
        )
        .unwrap();
    }
    let seed = project.run(&["--min-runs", "1"], &["calls"]);
    assert_eq!(seed.status.code(), Some(1), "{}", text(&seed.stderr));
    let rich = project.rich_job(&[]);
    assert!(rich.status.success(), "{}", text(&rich.stderr));
    let handed = project.dir.path().join("handed-on");
    let report = greenshift::junit::parse_file(&handed.join("rich-1.xml")).unwrap();
    let mut reported: Vec<_> = report.cases().iter().map(|c| c.name().as_raw()).collect();
    reported.sort();
    // left-out has never passed, so it is rich; adds is poor.
    assert_eq!(reported, ["adds", "calls", "left-out"]);
    let good = Handoff::read(&handed, "lein", "lein", &COMMIT.parse().unwrap()).unwrap();
    assert_eq!(good.rich.len(), 2);

    let poor = project.poor_job(&[]);
    assert!(poor.status.success(), "{}", text(&poor.stderr));
    let runs = project.runs();
    assert!(!runs[1].partial, "{}", text(&poor.stderr));
    assert!(runs[1].results.contains(&(
        "scratch.hook-test".into(),
        "left-out".into(),
        "skipped".into()
    )));

    // flips is moved to the rich group, which did not run it.
    let mut moved = good;
    moved.partial_run = None;
    let at = moved.poor.iter().position(|t| t.name().as_raw() == "flips");
    let flips = moved.poor.remove(at.unwrap());
    moved.rich.push(flips);
    moved.write(&handed).unwrap();
    let poor = project.poor_job(&[]);
    assert!(poor.status.success(), "{}", text(&poor.stderr));
    let err = text(&poor.stderr);
    assert!(
        err.contains("1 planned test has no result (first: scratch.plain-test flips)"),
        "{err}"
    );
    assert!(project.runs()[2].partial, "{err}");
}
