//! `run nextest --rich-to DIR` and `run nextest --poor-from DIR`: one plan
//! run as two CI jobs, recorded as one run.

use super::*;

use greenshift::history::Remote;

const COMMIT: &str = "abcdef1";
/// How one GitHub Actions run attempt looks to both of its jobs.
const ACTIONS: &[(&str, &str)] = &[
    ("GITHUB_RUN_ID", "4711"),
    ("GITHUB_RUN_ATTEMPT", "1"),
    ("GITHUB_SERVER_URL", "https://forge.invalid"),
    ("GITHUB_REF_NAME", "topic"),
];

fn utf8(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// What a store or an artifact holds of one run, all but its ids, its times
/// and the JUnit files' paths.
#[derive(Debug, PartialEq)]
struct Whole {
    run: Run,
    branch: Option<String>,
    tag: Option<String>,
    ci_run: Option<String>,
    memberships: i64,
}

impl Project {
    /// A history in which only beta's failure is on record: with
    /// `--min-runs 1`, beta is rich and every other test poor.
    fn with_beta_rich() -> Project {
        let p = Project::new();
        let args = ["--min-runs", "1", "--", "--no-fail-fast"];
        assert_eq!(p.run(&args, &["beta (b), c"]).status.code(), Some(100));
        assert!(p.run(&args, &[]).status.success());
        p
    }

    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn handed(&self) -> PathBuf {
        self.at("handed-on")
    }

    /// The rich job, writing its delta artifact to `rich.sqlite`.
    fn rich_job(&self, fail: &[&str]) -> Output {
        self.run_in_env(
            &[
                "--commit",
                COMMIT,
                "--min-runs",
                "1",
                "--rich-to",
                utf8(&self.handed()),
                "--history-artifact",
                utf8(&self.at("rich.sqlite")),
                "--history-artifact-mode",
                "delta",
                "--",
                "--no-fail-fast",
            ],
            fail,
            &[ACTIONS, &[("RAN", utf8(&self.at("ran")))]].concat(),
        )
    }

    fn poor_command(&self, fail: &[&str], env: &[(&str, &str)]) -> std::process::Command {
        self.command(
            &[
                "--commit",
                COMMIT,
                "--poor-from",
                utf8(&self.handed()),
                "--history-artifact",
                utf8(&self.at("poor.sqlite")),
                "--history-artifact-mode",
                "delta",
                "--",
                "--no-fail-fast",
            ],
            fail,
            &[ACTIONS, &[("RAN", utf8(&self.at("ran")))], env].concat(),
        )
    }

    /// The poor job, writing its delta artifact to `poor.sqlite`.
    fn poor_job(&self, fail: &[&str]) -> Output {
        self.poor_command(fail, &[]).output().unwrap()
    }

    /// The names of the tests the two jobs ran, sorted, each as often as
    /// it ran.
    fn ran(&self) -> Vec<String> {
        let ran = std::fs::read_to_string(self.at("ran")).unwrap_or_default();
        let mut ran: Vec<String> = ran.lines().map(str::to_owned).collect();
        ran.sort();
        ran
    }

    /// The runs of the store or artifact at `db`.
    fn whole(&self, db: &Path) -> Vec<Whole> {
        let conn = Connection::open(db).unwrap();
        let mut rest = conn
            .prepare(
                "SELECT branch, tag, ci_run, (SELECT count(*) FROM report_memberships m \
                 WHERE m.run_id = runs.id) FROM runs ORDER BY id",
            )
            .unwrap();
        let mut rest = rest.query([]).unwrap();
        runs_in(db)
            .into_iter()
            .map(|run| {
                let row = rest.next().unwrap().unwrap();
                Whole {
                    run,
                    branch: row.get(0).unwrap(),
                    tag: row.get(1).unwrap(),
                    ci_run: row.get(2).unwrap(),
                    memberships: row.get(3).unwrap(),
                }
            })
            .collect()
    }

    /// The plan handed on.
    fn plan(&self) -> serde_json::Value {
        let text = std::fs::read_to_string(self.handed().join("plan.json")).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn write_plan(&self, plan: &serde_json::Value) {
        std::fs::write(self.handed().join("plan.json"), plan.to_string()).unwrap();
    }

    /// A bare repository to publish history to.
    fn remote(&self) -> Remote {
        let repo = self.at("remote.git");
        let out = std::process::Command::new("git")
            .args(["init", "--bare"])
            .arg(&repo)
            .output()
            .unwrap();
        assert!(out.status.success());
        Remote::new(utf8(&repo)).unwrap()
    }

    /// The runs published at the remote.
    fn published(&self, remote: &Remote) -> Vec<Whole> {
        let restored = tempfile::tempdir().unwrap();
        let restored = restored.path().join("restored.sqlite");
        remote.restore(&restored, None).unwrap();
        self.whole(&restored)
    }

    /// `greenshift history publish <args> --db <artifact>`, outside CI.
    fn publish(&self, args: &[&str], artifact: &Path) -> Output {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("greenshift"));
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("GITHUB_") {
                cmd.env_remove(&key);
            }
        }
        cmd.args(["history", "publish", "--remote"])
            .arg(self.at("remote.git"))
            .args(args)
            .arg("--db")
            .arg(artifact)
            .env_remove("CI")
            .output()
            .unwrap()
    }
}

/// Every test's name, sorted.
fn every_name() -> Vec<String> {
    let mut names: Vec<String> = ONE.iter().chain(TWO).map(|n| n.to_string()).collect();
    names.sort();
    names
}

fn names(tests: &serde_json::Value) -> Vec<&str> {
    tests
        .as_array()
        .unwrap()
        .iter()
        .map(|test| test["name"].as_str().unwrap())
        .collect()
}

#[test]
fn the_two_jobs_run_every_test_once_and_record_what_one_command_records() {
    let p = Project::with_beta_rich();
    let single = p.at("single.sqlite");
    std::fs::copy(&p.db, &single).unwrap();

    let rich = p.rich_job(&["delta"]);
    assert_eq!(rich.status.code(), Some(0), "{}", stderr(&rich));
    assert_eq!(p.ran(), ["beta (b), c"]);
    let poor = p.poor_job(&["delta"]);
    assert_eq!(poor.status.code(), Some(100), "{}", stderr(&poor));
    assert_eq!(p.ran(), every_name());

    let mut one = Project::new();
    one.db = single.clone();
    let out = one.run_in_env(
        &[
            "--commit",
            COMMIT,
            "--min-runs",
            "1",
            "--",
            "--no-fail-fast",
        ],
        &["delta"],
        ACTIONS,
    );
    assert_eq!(out.status.code(), Some(100), "{}", stderr(&out));

    let recorded = p.whole(&p.db);
    assert_eq!(recorded, p.whole(&single));
    assert_eq!(recorded.len(), 3);
    let run = &recorded[2];
    assert!(!run.run.partial);
    assert!(run.ci_run.is_some());
    assert_eq!(run.branch.as_deref(), Some("topic"));
    assert_eq!(run.run.commit.as_deref(), Some(COMMIT));
    assert_eq!(run.run.results, every_test(&["delta"]));
    // The poor job's artifact is that run alone.
    greenshift::history::snapshot::validate(&p.at("poor.sqlite")).unwrap();
    assert_eq!(p.whole(&p.at("poor.sqlite")), recorded[2..]);
}

/// The poor job runs on a machine of its own, with no history at all.
#[test]
fn the_poor_job_needs_no_history() {
    let mut p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    p.db = p.at("fresh.sqlite");
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert!(!stderr(&poor).contains("no history"), "{}", stderr(&poor));
    assert_eq!(p.ran(), every_name());
    let runs = p.runs();
    assert_eq!(runs.len(), 1);
    assert!(!runs[0].partial);
    assert_eq!(runs[0].results, every_test(&[]));
}

#[test]
fn a_run_recorded_between_the_jobs_does_not_change_the_split() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    // delta fails in a run of another commit: a plan made now has it rich.
    let between = p.run(
        &[
            "--commit",
            "1234567",
            "--min-runs",
            "1",
            "--",
            "--no-fail-fast",
        ],
        &["delta"],
    );
    assert_eq!(between.status.code(), Some(100), "{}", stderr(&between));
    let now = p.at("planned-now");
    let out = p.run(
        &[
            "--commit",
            "1234567",
            "--min-runs",
            "1",
            "--rich-to",
            utf8(&now),
        ],
        &[],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = std::fs::read_to_string(now.join("plan.json")).unwrap();
    let now: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(names(&now["rich"]).contains(&"delta"), "{now}");
    assert!(names(&p.plan()["poor"]).contains(&"delta"));

    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert_eq!(p.ran(), every_name());
    let runs = p.runs();
    let run = runs.last().unwrap();
    assert_eq!(run.commit.as_deref(), Some(COMMIT));
    assert!(!run.partial);
    assert_eq!(run.results, every_test(&[]));
}

#[test]
fn a_rich_failure_is_the_rich_jobs_and_stays_in_the_one_run() {
    let p = Project::with_beta_rich();
    let rich = p.rich_job(&["beta (b), c"]);
    assert_eq!(rich.status.code(), Some(100), "{}", stderr(&rich));
    let poor = p.poor_job(&["beta (b), c"]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    let runs = p.runs();
    assert_eq!(runs.len(), 3);
    assert!(!runs[2].partial);
    assert_eq!(runs[2].results, every_test(&["beta (b), c"]));
}

#[test]
fn when_the_poor_job_never_runs_the_rich_results_are_a_partial_run() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let remote = p.remote();
    remote.publish(&p.at("rich.sqlite"), None).unwrap();
    let published = p.published(&remote);
    assert_eq!(published.len(), 1);
    assert!(published[0].run.partial);
    assert_eq!(published[0].run.commit.as_deref(), Some(COMMIT));
    let beta = ("one".into(), "beta (b), c".into(), "passed".into());
    assert_eq!(published[0].run.results, [beta]);
}

/// Wait until the two jobs have run `tests` tests between them.
#[cfg(unix)]
fn wait_for(p: &Project, tests: usize) {
    let waited = std::time::Instant::now();
    while p.ran().len() < tests {
        assert!(waited.elapsed().as_secs() < 50, "ran only {:?}", p.ran());
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// As a CI runner ends a job: the signal reaches every process of it.
#[cfg(unix)]
#[test]
fn a_poor_job_killed_halfway_records_nothing_and_can_run_again() {
    use std::os::unix::process::CommandExt;
    for signal in ["-KILL", "-TERM", "-INT"] {
        let p = Project::with_beta_rich();
        assert!(p.rich_job(&[]).status.success());
        let mut job = p
            .poor_command(&[], &[("HANG", "epsilon")])
            .process_group(0)
            .spawn()
            .unwrap();
        wait_for(&p, every_name().len());
        let killed = std::process::Command::new("kill")
            .args([signal, "--", &format!("-{}", job.id())])
            .status()
            .unwrap();
        assert!(killed.success());
        assert!(!job.wait().unwrap().success(), "{signal}");
        assert!(!p.at("poor.sqlite").exists(), "{signal}");
        let runs = p.runs();
        assert_eq!(runs.len(), 3, "{signal}");
        assert!(runs[2].partial, "{signal}");
        assert_eq!(runs[2].results.len(), 1, "{signal}: {:?}", runs[2].results);

        let again = p.poor_job(&[]);
        assert!(again.status.success(), "{signal}: {}", stderr(&again));
        let runs = p.runs();
        assert_eq!(runs.len(), 3, "{signal}");
        assert!(!runs[2].partial, "{signal}");
        assert_eq!(runs[2].results, every_test(&[]), "{signal}");
    }
}

/// nextest alone is killed, and writes no JUnit: greenshift goes on to
/// record the rich results, as the partial run they were.
#[cfg(unix)]
#[test]
fn a_poor_run_whose_nextest_is_killed_is_recorded_as_partial() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let job = p
        .poor_command(&[], &[("HANG", "delta")])
        .stderr(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&p, every_name().len());
    let killed = std::process::Command::new("pkill")
        .args(["-KILL", "-P", &job.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let out = job.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(128 + 9), "{}", stderr(&out));
    let runs = p.runs();
    assert_eq!(runs.len(), 3, "{}", stderr(&out));
    assert!(runs[2].partial, "{:?}", runs[2]);
    assert_eq!(runs[2].results.len(), 1, "{:?}", runs[2].results);
}

/// Publishing both artifacts, in either order, leaves one run.
#[test]
fn both_artifacts_of_one_ci_run_never_become_two_runs() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    assert_eq!(p.poor_job(&["delta"]).status.code(), Some(100));
    let (rich, poor) = (p.at("rich.sqlite"), p.at("poor.sqlite"));

    // The poor job's first, and then the rich job's.
    let remote = p.remote();
    let out = p.publish(&[], &poor);
    assert!(!stderr(&out).contains('⚠'), "{}", stderr(&out));
    let out = p.publish(&[], &rich);
    assert!(out.status.success());
    assert!(
        stderr(&out).contains("one run identity has conflicting contents"),
        "{}",
        stderr(&out)
    );
    let published = p.published(&remote);
    assert_eq!(published.len(), 1);
    assert!(!published[0].run.partial);
    assert_eq!(published[0].run.results, every_test(&["delta"]));

    // The rich job's first: the poor job's comes too late.
    std::fs::remove_dir_all(p.at("remote.git")).unwrap();
    let remote = p.remote();
    let out = p.publish(&[], &rich);
    assert!(!stderr(&out).contains('⚠'), "{}", stderr(&out));
    let out = p.publish(&[], &poor);
    assert!(out.status.success());
    assert!(
        stderr(&out).contains("one run identity has conflicting contents"),
        "{}",
        stderr(&out)
    );
    let published = p.published(&remote);
    assert_eq!(published.len(), 1);
    assert!(published[0].run.partial);
}

#[test]
fn both_artifacts_of_one_ci_run_share_one_pending_ref() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    assert!(p.poor_job(&[]).status.success());
    let remote = p.remote();
    let first = p.publish(&["--pending"], &p.at("rich.sqlite"));
    assert!(first.status.success(), "{}", stderr(&first));
    let late = p.publish(&["--pending"], &p.at("poor.sqlite"));
    assert_eq!(late.status.code(), Some(1), "{}", stderr(&late));
    let out = std::process::Command::new("git")
        .args(["for-each-ref", "--format=%(refname)"])
        .current_dir(p.at("remote.git"))
        .output()
        .unwrap();
    let refs = String::from_utf8(out.stdout).unwrap();
    assert_eq!(refs.lines().count(), 1, "{refs}");

    // Once the first has folded in, the late one is saved, but not folded.
    let fold = ["--default-branch", "main"];
    let seed = p.at("seed.sqlite");
    std::fs::copy(&p.db, &seed).unwrap();
    Connection::open(&seed)
        .unwrap()
        .execute_batch("PRAGMA foreign_keys = ON; DELETE FROM runs WHERE id > 1;")
        .unwrap();
    let out = p.publish(&fold, &seed);
    assert!(!stderr(&out).contains('⚠'), "{}", stderr(&out));
    assert_eq!(p.published(&remote).len(), 2);
    let late = p.publish(&["--pending"], &p.at("poor.sqlite"));
    assert!(late.status.success(), "{}", stderr(&late));
    let out = p.publish(&fold, &seed);
    assert!(stderr(&out).contains("was skipped"), "{}", stderr(&out));
    let published = p.published(&remote);
    assert_eq!(published.len(), 2);
    assert!(published.iter().any(|run| run.run.partial));
}

#[test]
fn a_second_poor_job_does_not_replace_the_full_run() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    assert!(p.poor_job(&[]).status.success());
    let before = p.whole(&p.db);
    std::fs::remove_file(p.at("poor.sqlite")).unwrap();
    let again = p.poor_job(&["delta"]);
    assert_eq!(again.status.code(), Some(100), "{}", stderr(&again));
    assert!(
        stderr(&again).contains("already holds"),
        "{}",
        stderr(&again)
    );
    assert_eq!(p.whole(&p.db), before);
    assert!(!p.at("poor.sqlite").exists());
}

#[test]
fn with_no_history_every_test_is_rich_and_the_poor_job_records_the_full_run() {
    let p = Project::new();
    let rich = p.rich_job(&[]);
    assert!(rich.status.success(), "{}", stderr(&rich));
    assert_eq!(p.ran(), every_name());
    assert!(p.runs()[0].partial);
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert!(
        stderr(&poor).contains("no poor tests to run"),
        "{}",
        stderr(&poor)
    );
    assert_eq!(p.ran(), every_name());
    let runs = p.runs();
    assert_eq!(runs.len(), 1);
    assert!(!runs[0].partial);
    assert_eq!(runs[0].results, every_test(&[]));
    assert_eq!(p.whole(&p.at("poor.sqlite")), p.whole(&p.db));
}

#[test]
fn with_no_rich_tests_the_rich_job_runs_none_and_the_poor_job_records_the_full_run() {
    let p = Project::new();
    // Nothing has ever failed, so every test is poor.
    let args = ["--min-runs", "1"];
    assert!(p.run(&args, &[]).status.success());
    assert!(p.run(&args, &[]).status.success());
    let rich = p.rich_job(&[]);
    assert!(rich.status.success(), "{}", stderr(&rich));
    assert!(names(&p.plan()["rich"]).is_empty());
    assert!(p.ran().is_empty(), "{:?}", p.ran());
    assert_eq!(p.runs().len(), 2);
    assert!(!p.at("rich.sqlite").exists());
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert_eq!(p.ran(), every_name());
    let runs = p.runs();
    assert_eq!(runs.len(), 3);
    assert!(!runs[2].partial);
    assert_eq!(runs[2].results, every_test(&[]));
}

/// As one command does: nextest decides what running no test means, and
/// nothing is recorded.
#[test]
fn with_no_test_at_all_the_rich_job_exits_as_one_command_does() {
    let p = Project::new();
    let chosen = ["--", "-E", "none()"];
    let single = p.run(&chosen, &[]);
    let handed = p.handed();
    let both = ["--commit", COMMIT];
    let rich = p.run(
        &[&both[..], &["--rich-to", utf8(&handed)], &chosen].concat(),
        &[],
    );
    assert_eq!(
        rich.status.code(),
        single.status.code(),
        "{}",
        stderr(&rich)
    );
    let poor = p.run(
        &[&both[..], &["--poor-from", utf8(&handed)], &chosen].concat(),
        &[],
    );
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert!(p.runs().is_empty());
}

/// A rich group that wrote no JUnit leaves the one run partial.
#[test]
fn a_rich_report_that_was_never_written_leaves_the_run_partial() {
    let p = Project::with_beta_rich();
    let out = p.run(
        &[
            "--commit",
            COMMIT,
            "--min-runs",
            "1",
            "--rich-to",
            utf8(&p.handed()),
            "--",
            "--no-run",
        ],
        &[],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(p.plan()["rich_junit"], serde_json::json!([null]));
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    let runs = p.runs();
    assert_eq!(runs.len(), 3);
    assert!(runs[2].partial);
    assert_eq!(runs[2].results.len(), 4);
}

/// The poor job refuses what it is handed, saying `why`, having run no test
/// and recorded nothing.
fn refused(p: &Project, out: &Output, why: &str) {
    let err = stderr(out);
    assert_eq!(out.status.code(), Some(2), "{why}: {err}");
    assert!(err.contains(why), "{why}: {err}");
    assert!(
        err.contains("no test was run and nothing was recorded"),
        "{why}: {err}"
    );
    assert_eq!(p.ran(), ["beta (b), c"], "{why}");
    assert_eq!(p.runs().len(), 3, "{why}");
    assert!(p.runs()[2].partial, "{why}");
    assert!(!p.at("poor.sqlite").exists(), "{why}");
}

#[test]
fn a_plan_of_another_commit_source_or_backend_is_refused() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let handed = p.handed();
    let out = p.run(&["--commit", "1234567", "--poor-from", utf8(&handed)], &[]);
    refused(&p, &out, "is of commit abcdef1, not 1234567");
    let out = p.run(
        &[
            "--commit",
            COMMIT,
            "--source",
            "other",
            "--poor-from",
            utf8(&handed),
        ],
        &[],
    );
    refused(&p, &out, "is of source \"nextest\", not \"other\"");
    let plan = p.plan();
    let mut lein = plan.clone();
    lein["backend"] = "lein".into();
    p.write_plan(&lein);
    refused(
        &p,
        &p.poor_job(&[]),
        "is of backend \"lein\", not \"nextest\"",
    );
    // As it was written, it is taken.
    p.write_plan(&plan);
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
}

#[test]
fn a_missing_or_damaged_plan_is_refused() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let (plan, report) = (p.handed().join("plan.json"), p.handed().join("rich-1.xml"));
    let (text, xml) = (
        std::fs::read_to_string(&plan).unwrap(),
        std::fs::read_to_string(&report).unwrap(),
    );

    std::fs::remove_file(&plan).unwrap();
    refused(&p, &p.poor_job(&[]), "could not read");
    std::fs::write(&plan, &text[..text.len() / 2]).unwrap();
    refused(&p, &p.poor_job(&[]), "is damaged");
    let good = {
        std::fs::write(&plan, &text).unwrap();
        p.plan()
    };
    for (key, value) in [
        ("format", serde_json::json!(2)),
        ("partial_run", serde_json::json!("../elsewhere")),
        ("rich_junit", serde_json::json!(["rich-1.xml"])),
        ("rich_junit", serde_json::json!([])),
        ("rich", serde_json::json!([{"suite": "s"}])),
        ("poor", serde_json::json!("all")),
        ("commit", serde_json::json!(null)),
    ] {
        let mut bad = good.clone();
        bad[key] = value;
        p.write_plan(&bad);
        refused(&p, &p.poor_job(&[]), key);
    }
    let mut twice = good.clone();
    let again = twice["poor"][0].clone();
    twice["rich"].as_array_mut().unwrap().push(again);
    p.write_plan(&twice);
    refused(&p, &p.poor_job(&[]), "more than once");
    std::fs::write(&plan, &text).unwrap();

    std::fs::write(&report, xml.replace("beta", "zeta")).unwrap();
    refused(&p, &p.poor_job(&[]), "rich-1.xml is not the report");
    std::fs::remove_file(&report).unwrap();
    refused(&p, &p.poor_job(&[]), "could not read");
    std::fs::write(&report, &xml).unwrap();
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
}

#[test]
fn a_plan_that_does_not_match_the_listing_is_refused() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let good = p.plan();
    // A listed test that neither group names would never run.
    for group in ["rich", "poor"] {
        let mut short = good.clone();
        let dropped = short[group].as_array_mut().unwrap().pop().unwrap();
        p.write_plan(&short);
        let why = format!(
            "1 listed test is in neither group (first: {} {})",
            dropped["suite"].as_str().unwrap(),
            dropped["name"].as_str().unwrap()
        );
        refused(&p, &p.poor_job(&[]), &why);
    }
    let mut long = good.clone();
    long["poor"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"suite": "run-me::two", "name": "zeta"}));
    p.write_plan(&long);
    refused(
        &p,
        &p.poor_job(&[]),
        "1 planned test is not listed (first: run-me::two zeta)",
    );
    p.write_plan(&good);
    // The same plan, once the project has another test.
    let two = p.root().join("tests/two.rs");
    let source = std::fs::read_to_string(&two).unwrap();
    std::fs::write(&two, harness(&["delta", "epsilon", "zeta"])).unwrap();
    refused(
        &p,
        &p.poor_job(&[]),
        "1 listed test is in neither group (first: run-me::two zeta)",
    );
    std::fs::write(&two, source).unwrap();
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
}

/// A plan cannot name a run of another commit, or a full one, for the poor
/// job to replace.
#[test]
fn a_plan_naming_another_run_to_replace_replaces_nothing() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let before = p.whole(&p.db);
    let first: String = Connection::open(&p.db)
        .unwrap()
        .query_row("SELECT history_id FROM runs WHERE id = 1", [], |r| r.get(0))
        .unwrap();
    let mut plan = p.plan();
    plan["partial_run"] = first.into();
    p.write_plan(&plan);
    let poor = p.poor_job(&[]);
    assert!(stderr(&poor).contains("already holds"), "{}", stderr(&poor));
    assert_eq!(p.whole(&p.db), before);
}

#[test]
fn the_rich_job_refuses_a_directory_that_is_not_empty() {
    let p = Project::new();
    std::fs::create_dir(p.handed()).unwrap();
    std::fs::write(p.handed().join("plan.json"), "an earlier plan").unwrap();
    let rich = p.rich_job(&[]);
    assert_eq!(rich.status.code(), Some(2), "{}", stderr(&rich));
    assert!(
        stderr(&rich).contains("is not an empty directory"),
        "{}",
        stderr(&rich)
    );
    assert!(p.ran().is_empty());
    assert!(!p.db.exists());
    assert_eq!(
        std::fs::read(p.handed().join("plan.json")).unwrap(),
        b"an earlier plan"
    );
    std::fs::remove_file(p.handed().join("plan.json")).unwrap();
    assert!(p.rich_job(&[]).status.success());
}

/// The digest of the handed-on rich report, as the plan names it.
fn report_digest(p: &Project) -> String {
    use sha2::{Digest, Sha256};
    let report = std::fs::read(p.handed().join("rich-1.xml")).unwrap();
    format!("{:x}", Sha256::digest(report))
}

/// Move the test `name` from one group of the handed-on plan to the other.
fn move_test(p: &Project, name: &str, from: &str, to: &str) {
    let mut plan = p.plan();
    let group = plan[from].as_array_mut().unwrap();
    let at = group.iter().position(|test| test["name"] == name).unwrap();
    let test = group.remove(at);
    plan[to].as_array_mut().unwrap().push(test);
    p.write_plan(&plan);
}

/// The newest run is partial, and stderr says that `tests` planned tests
/// have no result, the first of them `first`.
fn partial_for_want_of(p: &Project, out: &Output, tests: usize, first: &str) {
    let (noun, verb) = if tests == 1 {
        ("test", "has")
    } else {
        ("tests", "have")
    };
    let why = format!("{tests} planned {noun} {verb} no result (first: {first})");
    assert!(stderr(out).contains(&why), "{why}: {}", stderr(out));
    let runs = p.runs();
    let run = runs.last().unwrap();
    assert!(run.partial, "{run:?}");
    assert_eq!(p.whole(&p.at("poor.sqlite"))[0].run, *run);
}

#[test]
fn a_planned_test_that_neither_job_ran_leaves_the_run_partial() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    move_test(&p, "alpha", "poor", "rich");
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert!(!p.ran().contains(&"alpha".to_owned()));
    partial_for_want_of(&p, &poor, 1, "run-me::one alpha");
    assert_eq!(p.runs()[2].results.len(), 4);
}

/// `args` with one test at a time, stopping at the first that fails, which
/// is nextest's default.
fn fail_fast(p: &Project, args: &[&str], fail: &[&str]) -> Output {
    let args = [&["--commit", COMMIT][..], args, &["--", "-j1"]].concat();
    p.run(&args, fail)
}

/// The newest run is partial for want of the tests nextest did not reach.
/// It may start one more before it stops, so how many varies.
fn stopped_early(p: &Project, out: &Output) {
    let runs = p.runs();
    let results = &runs.last().unwrap().results;
    let reached = |name: &str| results.iter().any(|(_, result, _)| result == name);
    assert!(reached("alpha"), "{results:?}");
    let missing = every_name().len() - results.len();
    assert!(missing > 1, "nextest did not stop: {results:?}");
    let plan = p.plan();
    let planned = ["rich", "poor"].map(|group| plan[group].as_array().unwrap());
    let first = planned
        .into_iter()
        .flatten()
        .map(|test| {
            (
                test["suite"].as_str().unwrap(),
                test["name"].as_str().unwrap(),
            )
        })
        .find(|(_, name)| !reached(name))
        .unwrap();
    partial_for_want_of(p, out, missing, &format!("{} {}", first.0, first.1));
}

#[test]
fn a_rich_job_stopped_at_its_first_failure_leaves_the_run_partial() {
    let p = Project::new();
    let (handed, artifact) = (p.handed(), p.at("poor.sqlite"));
    let rich = fail_fast(&p, &["--rich-to", utf8(&handed)], &["alpha"]);
    assert_eq!(rich.status.code(), Some(100), "{}", stderr(&rich));
    let args = [
        "--poor-from",
        utf8(&handed),
        "--history-artifact",
        utf8(&artifact),
    ];
    let poor = fail_fast(&p, &args, &["alpha"]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    stopped_early(&p, &poor);
}

#[test]
fn a_poor_job_stopped_at_its_first_failure_leaves_the_run_partial() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let (handed, artifact) = (p.handed(), p.at("poor.sqlite"));
    let args = [
        "--poor-from",
        utf8(&handed),
        "--history-artifact",
        utf8(&artifact),
        "--history-artifact-mode",
        "delta",
    ];
    let poor = fail_fast(&p, &args, &["alpha"]);
    assert_eq!(poor.status.code(), Some(100), "{}", stderr(&poor));
    stopped_early(&p, &poor);
}

/// As many results as planned tests, but one test has two and another none.
#[test]
fn a_test_reported_twice_does_not_stand_in_for_one_with_no_result() {
    let p = Project::new();
    assert!(p.rich_job(&[]).status.success());
    let report = p.handed().join("rich-1.xml");
    let xml = std::fs::read_to_string(&report).unwrap();
    assert_eq!(xml.matches("name=\"epsilon\"").count(), 1, "{xml}");
    let twice = xml.replace("name=\"epsilon\"", "name=\"delta\"");
    assert_eq!(twice.matches("<testcase ").count(), 5, "{twice}");
    std::fs::write(&report, twice).unwrap();
    let mut plan = p.plan();
    plan["rich_junit"][0] = report_digest(&p).into();
    p.write_plan(&plan);
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    partial_for_want_of(&p, &poor, 1, "run-me::two epsilon");
}

/// The rich report holds a result of a test that is now poor, or that no
/// group names.
#[test]
fn a_rich_result_of_a_test_that_is_not_rich_is_refused() {
    let p = Project::with_beta_rich();
    assert!(p.rich_job(&[]).status.success());
    let good = p.plan();
    move_test(&p, "beta (b), c", "rich", "poor");
    let why = "rich-1.xml holds a result of run-me::one beta (b), c, which the plan";
    refused(&p, &p.poor_job(&[]), why);
    p.write_plan(&good);

    let report = p.handed().join("rich-1.xml");
    let xml = std::fs::read_to_string(&report).unwrap();
    let other = xml.replace("name=\"beta (b), c\"", "name=\"zeta\"");
    assert_ne!(other, xml);
    std::fs::write(&report, other).unwrap();
    let mut plan = good.clone();
    plan["rich_junit"][0] = report_digest(&p).into();
    p.write_plan(&plan);
    let why = "rich-1.xml holds a result of run-me::one zeta, which the plan";
    refused(&p, &p.poor_job(&[]), why);

    std::fs::write(&report, "<html/>").unwrap();
    plan["rich_junit"][0] = report_digest(&p).into();
    p.write_plan(&plan);
    refused(&p, &p.poor_job(&[]), "rich-1.xml cannot be read as JUnit");

    std::fs::write(&report, xml).unwrap();
    p.write_plan(&good);
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert!(!p.runs()[2].partial);
}

/// A project can have nextest report setup scripts, and the tests each run
/// leaves out as skipped. Neither is a test's result.
#[test]
fn reported_setup_scripts_and_left_out_tests_are_not_results() {
    let p = Project::with_beta_rich();
    let config = p.root().join(".config/nextest.toml");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(
        &config,
        format!(
            "experimental = [\"setup-scripts\"]\n{}\n\
             [scripts.setup.prepare]\ncommand = \"true\"\n\
             [[profile.default.scripts]]\nfilter = \"all()\"\nsetup = \"prepare\"\n",
            text.replace(
                "path = \"junit.xml\"",
                "path = \"junit.xml\"\nreport-skipped = \"all\""
            )
        ),
    )
    .unwrap();
    let rich = p.rich_job(&[]);
    assert!(rich.status.success(), "{}", stderr(&rich));
    let xml = std::fs::read_to_string(p.handed().join("rich-1.xml")).unwrap();
    assert!(xml.contains("@setup-script:prepare"), "{xml}");
    assert_eq!(xml.matches("<skipped").count(), 2, "{xml}");
    let handed = p.at("as-written");
    std::fs::create_dir(&handed).unwrap();
    for name in ["plan.json", "rich-1.xml"] {
        std::fs::copy(p.handed().join(name), handed.join(name)).unwrap();
    }
    // alpha is skipped in the rich report, and nothing ran it.
    move_test(&p, "alpha", "poor", "rich");
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    partial_for_want_of(&p, &poor, 1, "run-me::one alpha");
    // The plan as it was written gives a full run.
    std::fs::copy(handed.join("plan.json"), p.handed().join("plan.json")).unwrap();
    std::fs::remove_file(p.at("poor.sqlite")).unwrap();
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    assert!(!p.runs()[2].partial, "{}", stderr(&poor));
}

/// A `cargo` that runs the real one and, once a `nextest run` has written
/// its JUnit, ends by a signal.
/// The rich job, with `end` run by the test runner's own process once nextest
/// has passed and written its report.
#[cfg(unix)]
fn rich_job_ending(p: &Project, end: &str) -> Output {
    use std::os::unix::fs::PermissionsExt;
    let bin = p.at("bin");
    std::fs::create_dir(&bin).unwrap();
    let path = std::env::var("PATH").unwrap();
    std::fs::write(
        bin.join("cargo"),
        format!(
            "#!/bin/sh\nPATH='{path}'\ncargo \"$@\" || exit\n\
             if [ \"$2\" = run ]; then {end}; fi\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("cargo"), PermissionsExt::from_mode(0o755)).unwrap();
    p.run_in_env(
        &[
            "--commit",
            COMMIT,
            "--min-runs",
            "1",
            "--rich-to",
            utf8(&p.handed()),
        ],
        &[],
        &[
            ("PATH", &format!("{}:{path}", utf8(&bin))),
            ("RAN", utf8(&p.at("ran"))),
        ],
    )
}

#[cfg(unix)]
#[test]
fn a_rich_run_ended_by_a_signal_leaves_the_run_partial() {
    let p = Project::with_beta_rich();
    let rich = rich_job_ending(&p, "kill -KILL $$");
    assert_eq!(rich.status.code(), Some(128 + 9), "{}", stderr(&rich));
    let xml = std::fs::read_to_string(p.handed().join("rich-1.xml")).unwrap();
    assert!(xml.contains("beta (b), c"), "{xml}");
    let mut plan = p.plan();
    assert_eq!(plan["rich_stopped"], true);
    plan["rich_stopped"] = "no".into();
    p.write_plan(&plan);
    refused(&p, &p.poor_job(&[]), "rich_stopped");
    plan["rich_stopped"] = true.into();
    p.write_plan(&plan);
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    let runs = p.runs();
    assert_eq!(runs[2].results, every_test(&[]));
    assert!(runs[2].partial, "{}", stderr(&poor));
}

#[cfg(unix)]
#[test]
fn a_rich_run_that_exits_as_a_shell_reports_a_signal_was_not_ended_by_one() {
    let p = Project::with_beta_rich();
    let rich = rich_job_ending(&p, "exit 137");
    assert_eq!(rich.status.code(), Some(137), "{}", stderr(&rich));
    assert_eq!(p.plan()["rich_stopped"], false);
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    let runs = p.runs();
    assert!(!runs[2].partial, "{}", stderr(&poor));
}

#[cfg(unix)]
#[test]
fn tests_without_a_result_are_named_when_a_signal_ended_the_rich_run_too() {
    let p = Project::with_beta_rich();
    rich_job_ending(&p, "kill -KILL $$");
    move_test(&p, "alpha", "poor", "rich");
    let poor = p.poor_job(&[]);
    assert!(poor.status.success(), "{}", stderr(&poor));
    partial_for_want_of(&p, &poor, 1, "run-me::one alpha");
}
