//! Runs `greenshift select` on stores built by `greenshift ingest` from the
//! fixtures, ingested several times with varied outcomes.

use std::path::{Path, PathBuf};

use assert_cmd::Command;

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(path).unwrap()
}

/// The binary, without the CI branch and tag variables of the environment
/// this test runs in, so a run records neither unless a test sets one.
fn greenshift() -> Command {
    let mut cmd = Command::cargo_bin("greenshift").expect("binary builds");
    for var in greenshift::cli::CI_REF_VARS {
        cmd.env_remove(var);
    }
    cmd
}

/// `xml` without any `<tag ...>...</tag>` element.
fn without(xml: &str, tag: &str) -> String {
    let (open, close) = (format!("<{tag} "), format!("</{tag}>"));
    let mut out = xml.to_owned();
    while let Some(start) = out.find(&open) {
        let end = start + out[start..].find(&close).unwrap() + close.len();
        out.replace_range(start..end, "");
    }
    out
}

struct History {
    dir: tempfile::TempDir,
    db: PathBuf,
    runs: usize,
}

impl History {
    fn new() -> History {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("history.sqlite");
        History { dir, db, runs: 0 }
    }

    fn ingest(&mut self, xml: &str, source: &str) {
        self.ingest_with(xml, source, &[]);
    }

    fn ingest_with(&mut self, xml: &str, source: &str, extra: &[&str]) {
        self.runs += 1;
        // These fixtures represent distinct observations, not retries of one
        // report. Give each a distinct commit even when the XML is identical.
        let commit = format!("{:07x}", self.runs);
        let file = self.dir.path().join(format!("run{}.xml", self.runs));
        std::fs::write(&file, xml).unwrap();
        greenshift()
            .arg("ingest")
            .arg("--db")
            .arg(&self.db)
            .args(["--source", source])
            .args(["--commit", &commit])
            .args(extra)
            .arg(&file)
            .assert()
            .success();
    }

    fn select(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        greenshift()
            .arg("select")
            .arg("--db")
            .arg(&self.db)
            .args(args)
            .assert()
    }
}

/// Four nextest runs: as recorded (a failure and an error), green, the
/// error alone, green; then one vaelii run.
fn history() -> History {
    let nextest = fixture("nextest.xml");
    let green = without(&without(&nextest, "failure"), "error");
    let error_only = without(&nextest, "failure");
    let mut h = History::new();
    h.ingest(&nextest, "nextest");
    h.ingest(&green, "nextest");
    h.ingest(&error_only, "nextest");
    h.ingest(&green, "nextest");
    h.ingest(&fixture("vaelii-run-vars.xml"), "vaelii");
    h
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8(assert.get_output().stdout.clone()).unwrap()
}

fn stderr(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8(assert.get_output().stderr.clone()).unwrap()
}

#[test]
fn selects_from_one_source() {
    let h = history();
    let before = std::fs::read(&h.db).unwrap();
    let out = h
        .select(&["--source", "nextest", "--min-runs", "4"])
        .success();
    // Rows: run 1 (cog and gearbox), run 3 (gearbox); runs 2 and 4 are
    // green. The 12 ms cog goes before the 1457 ms gearbox. Confidence is
    // the Wilson lower bound for 2 green of 3 runs, then of 2.
    assert_eq!(
        stdout(&out),
        "rich\t50.0\t20.8\tsprocket-works\twidgets::rejects_a_bent_cog\n\
         rich\t100.0\t34.2\tsprocket-works::assembly\tassembles_a_gearbox\n\
         poor\t100.0\t34.2\tsprocket-works::assembly\tlists_parts\n\
         poor\t100.0\t34.2\tsprocket-works\twidgets::parses_a_sprocket\n\
         poor\t100.0\t34.2\tsprocket-works\twidgets::spins_eventually\n"
    );
    assert_eq!(stderr(&out), "");
    assert_eq!(
        std::fs::read(&h.db).unwrap(),
        before,
        "select wrote to the store"
    );
    // Each nextest test has 4 results: with 5 needed, only rich is listed.
    let out = h
        .select(&["--source", "nextest", "--min-runs", "5"])
        .success();
    assert_eq!(stdout(&out).lines().count(), 2);
}

#[test]
fn selects_from_every_source_by_default() {
    let h = history();
    // The vaelii run is the newest full run, so its tests are the universe;
    // it is the only run any of them failed in. fixtures at 0 ms covers it,
    // leaving the 4 nextest runs, of which the 2 that did not fail are green.
    let out = h
        .select(&["--min-runs", "1", "--estimator", "empirical"])
        .success();
    assert_eq!(
        stdout(&out),
        "rich\t100.0\t100.0\twidgets.flywheel-test\tfixtures\n\
         poor\t100.0\t100.0\twidgets.sprocket-test\tcounts-teeth\n\
         poor\t100.0\t100.0\twidgets.sprocket-test\tparses-a-sprocket\n\
         poor\t100.0\t100.0\twidgets.sprocket-test\trejects-a-bent-cog\n\
         poor\t100.0\t100.0\twidgets.sprocket-test\tspins-under-load\n"
    );
    // With the default --min-runs of 120, every test here is new; the
    // default estimator gives the Wilson lower bound for 2 of 2 green.
    let out = h.select(&[]).success();
    assert_eq!(
        stdout(&out),
        "rich\t100.0\t34.2\twidgets.flywheel-test\tfixtures\n"
    );
}

#[test]
fn confidence_ends_rich_early() {
    let h = history();
    let out = h
        .select(&[
            "--source",
            "nextest",
            "--min-runs",
            "4",
            "--confidence",
            "60",
            "--estimator",
            "empirical",
        ])
        .success();
    assert_eq!(
        stdout(&out),
        "rich\t50.0\t66.7\tsprocket-works\twidgets::rejects_a_bent_cog\n\
         poor\t100.0\t100.0\tsprocket-works::assembly\tlists_parts\n\
         poor\t100.0\t100.0\tsprocket-works\twidgets::parses_a_sprocket\n\
         poor\t100.0\t100.0\tsprocket-works\twidgets::spins_eventually\n\
         poor\t100.0\t100.0\tsprocket-works::assembly\tassembles_a_gearbox\n"
    );
    assert_eq!(stderr(&out), "");
}

#[test]
fn an_unreached_confidence_keeps_the_whole_cover_and_says_so() {
    let h = history();
    let out = h
        .select(&[
            "--source",
            "nextest",
            "--min-runs",
            "5",
            "--confidence",
            "99",
            "--estimator",
            "smoothed",
        ])
        .success();
    // G = 2: (2 + 1) / (2 + 1 + 2), then (2 + 1) / (2 + 0 + 2).
    assert_eq!(
        stdout(&out),
        "rich\t50.0\t60.0\tsprocket-works\twidgets::rejects_a_bent_cog\n\
         rich\t100.0\t75.0\tsprocket-works::assembly\tassembles_a_gearbox\n"
    );
    assert_eq!(
        stderr(&out),
        "greenshift: confidence 99% not reached; the highest is 75.0%\n"
    );
}

#[test]
fn coverage_ends_rich_early() {
    let h = history();
    let out = h
        .select(&["--source", "nextest", "--min-runs", "4", "--coverage", "50"])
        .success();
    assert_eq!(
        stdout(&out),
        "rich\t50.0\t20.8\tsprocket-works\twidgets::rejects_a_bent_cog\n\
         poor\t100.0\t34.2\tsprocket-works::assembly\tlists_parts\n\
         poor\t100.0\t34.2\tsprocket-works\twidgets::parses_a_sprocket\n\
         poor\t100.0\t34.2\tsprocket-works\twidgets::spins_eventually\n\
         poor\t100.0\t34.2\tsprocket-works::assembly\tassembles_a_gearbox\n"
    );
    assert_eq!(stderr(&out), "");
}

#[test]
fn a_reader_that_stops_early_is_not_an_error() {
    // More output than a pipe holds, so select is still writing when the
    // reader goes away.
    let cases: String = (0..5000)
        .map(|i| format!("<testcase classname=\"s\" name=\"t{i}\" time=\"0.1\"/>"))
        .collect();
    let mut h = History::new();
    h.ingest(
        &format!("<testsuites><testsuite name=\"s\">{cases}</testsuite></testsuites>"),
        "ci",
    );
    let mut child = std::process::Command::new(assert_cmd::cargo::cargo_bin("greenshift"))
        .arg("select")
        .arg("--db")
        .arg(&h.db)
        .args(["--min-runs", "1"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0u8; 4];
    std::io::Read::read_exact(child.stdout.as_mut().unwrap(), &mut first).unwrap();
    assert_eq!(&first, b"poor");
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "");
}

#[test]
fn with_both_thresholds_rich_ends_where_the_later_is_reached() {
    let h = history();
    // 50% coverage comes at the first pick, 30% confidence at the second.
    let out = h
        .select(&[
            "--source",
            "nextest",
            "--min-runs",
            "5",
            "--coverage",
            "50",
            "--confidence",
            "30",
        ])
        .success();
    assert_eq!(
        stdout(&out),
        "rich\t50.0\t20.8\tsprocket-works\twidgets::rejects_a_bent_cog\n\
         rich\t100.0\t34.2\tsprocket-works::assembly\tassembles_a_gearbox\n"
    );
    assert_eq!(stderr(&out), "");
    // A confidence never reached keeps the whole cover, whatever the
    // coverage, and stderr names it.
    let out = h
        .select(&[
            "--source",
            "nextest",
            "--min-runs",
            "5",
            "--coverage",
            "50",
            "--confidence",
            "50",
        ])
        .success();
    assert_eq!(stdout(&out).lines().count(), 2);
    assert_eq!(
        stderr(&out),
        "greenshift: confidence 50% not reached; the highest is 34.2%: the picks caught every \
         run where a currently listed test failed, and it takes 4 green full runs, of which there are 2\n"
    );
}

#[test]
fn no_full_run_exits_2() {
    // Runs from the source, but none of them full.
    let mut h = history();
    h.ingest_with(&fixture("nextest.xml"), "elsewhere", &["--partial"]);
    let out = h.select(&["--source", "elsewhere"]).code(2);
    assert_eq!(stdout(&out), "");
    assert_eq!(stderr(&out), "no history: run the full suite\n");

    // A store with no runs at all, whatever the source.
    let empty = History::new();
    greenshift::store::Store::open(&empty.db).unwrap();
    let out = empty.select(&["--source", "elsewhere"]).code(2);
    assert_eq!(stdout(&out), "");
    assert_eq!(stderr(&out), "no history: run the full suite\n");

    // No store at all: the same, and nothing is created.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("sub/history.sqlite");
    let out = greenshift()
        .arg("select")
        .arg("--db")
        .arg(&db)
        .assert()
        .code(2);
    assert_eq!(stdout(&out), "");
    assert_eq!(stderr(&out), "no history: run the full suite\n");
    assert!(!dir.path().join("sub").exists());
}

#[test]
fn a_file_that_is_not_a_store_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("notes.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE notes (body TEXT);")
        .unwrap();
    drop(conn);
    let out = greenshift()
        .arg("select")
        .arg("--db")
        .arg(&db)
        .assert()
        .code(1);
    assert_eq!(stdout(&out), "");
    // An error, not the warning a store with no run from the source gets.
    assert!(
        stderr(&out).starts_with("greenshift: error: ")
            && stderr(&out).lines().count() == 1
            && stderr(&out).contains("not a greenshift history store")
            && !stderr(&out).contains("write"),
        "{}",
        stderr(&out)
    );
}

/// A store with runs, but none from the `--source` chosen: most likely a
/// mistyped source. stderr names it as a warning, not the "no history" of
/// a fresh store, and `select` then exits 2, as with no history.
#[test]
fn a_store_with_runs_but_none_from_the_source_is_a_warning() {
    let mut h = History::new();
    h.ingest(&fixture("nextest.xml"), "nextest");
    let out = h.select(&["--source", "nxtest"]).code(2);
    assert_eq!(stdout(&out), "");
    assert_eq!(
        stderr(&out),
        format!(
            "greenshift: warning: history store {} has 1 run but none from source \"nxtest\"; \
             it has runs from \"nextest\"\n",
            h.db.display()
        )
    );
    // One chosen source in the store is enough.
    h.select(&[
        "--source",
        "nxtest",
        "--source",
        "nextest",
        "--min-runs",
        "1",
    ])
    .success();
}

/// Every chosen source and every source the store has runs from is named.
#[test]
fn a_store_with_runs_from_other_sources_names_every_source() {
    let h = history();
    let out = h.select(&["--source", "lein", "--source", "jnuit"]).code(2);
    assert_eq!(stdout(&out), "");
    assert_eq!(
        stderr(&out),
        format!(
            "greenshift: warning: history store {} has 5 runs but none from sources \"lein\", \
             \"jnuit\"; it has runs from \"nextest\", \"vaelii\"\n",
            h.db.display()
        )
    );
}

#[test]
fn a_run_ingested_as_partial_is_not_full_but_its_failures_count() {
    let nextest = fixture("nextest.xml");
    let green = without(&without(&nextest, "failure"), "error");
    let mut h = History::new();
    h.ingest(&green, "nextest");
    // Every test, two failing, but recorded as one pass of several.
    h.ingest_with(&nextest, "nextest", &["--partial"]);
    let out = h.select(&["--min-runs", "1"]).success();
    let out = stdout(&out);
    // One green full run and one row, which the 12 ms cog covers.
    assert_eq!(
        out,
        "rich\t100.0\t20.7\tsprocket-works\twidgets::rejects_a_bent_cog\n\
         poor\t100.0\t20.7\tsprocket-works::assembly\tlists_parts\n\
         poor\t100.0\t20.7\tsprocket-works\twidgets::parses_a_sprocket\n\
         poor\t100.0\t20.7\tsprocket-works\twidgets::spins_eventually\n\
         poor\t100.0\t20.7\tsprocket-works::assembly\tassembles_a_gearbox\n"
    );
    // Both runs count towards min-runs.
    assert_eq!(
        h.select(&["--min-runs", "2"]).success().get_output().stdout,
        out.as_bytes()
    );
}

/// 125 whole green runs of two tests of one speed, then a run in which only
/// the first fails and one in which only the second does. The tests are new
/// to the store in the order given, so that is their order in it.
fn two_that_tie(tests: [(&str, &str); 2]) -> History {
    let h = History::new();
    let green = std::iter::repeat_n(None, 125);
    record_two(&h, tests, green.chain([Some(0), Some(1)]));
    h
}

/// Record a whole run of two tests for each of `reds`, which says which of
/// them failed in it, if one did.
fn record_two(h: &History, tests: [(&str, &str); 2], reds: impl Iterator<Item = Option<usize>>) {
    use greenshift::junit::{Outcome, TestCase};
    use greenshift::store::{NewRun, Store};
    use greenshift::tainted::Tainted;

    let mut store = Store::open(&h.db).unwrap();
    for red in reds {
        let cases: Vec<TestCase> = (0..2)
            .map(|i| {
                let (suite, name) = tests[i];
                let outcome = match red == Some(i) {
                    true => Outcome::Failed,
                    false => Outcome::Passed,
                };
                TestCase::new(Tainted::raw(suite), Tainted::raw(name), outcome, Some(10))
            })
            .collect();
        let run = NewRun {
            commit: None,
            source: "ci",
            files: &[],
            partial: false,
            branch: None,
            tag: None,
            ci_run: None,
            started_at: None,
        };
        store.record_run(&run, &cases).unwrap();
    }
}

/// Ask for 95% and for 97% in two commands, which the first and the second
/// of two tests that tie reach, and check that the two agree on the first.
fn assert_the_tie_goes_to(h: &History, first: &str, second: &str) {
    use greenshift::select::{Estimator, Wilson};

    let scores = [2, 1, 0].map(|missed| format!("{:.2}", 100.0 * Wilson.p_green(125, missed)));
    assert_eq!(scores, ["94.44", "95.64", "97.02"]);
    let rich = |confidence: &str| -> Vec<String> {
        // As many runs as no test has, so that only rich tests are listed.
        let args = ["--confidence", confidence, "--min-runs", "1000"];
        let out = h.select(&args).success();
        assert_eq!(stderr(&out), "");
        // Once more: the same history gives the same lines.
        assert_eq!(stdout(&out), stdout(&h.select(&args).success()));
        stdout(&out).lines().map(String::from).collect()
    };
    let (at_95, at_97) = (rich("95"), rich("97"));
    for (i, pair) in at_95.iter().zip(&at_97).enumerate() {
        assert_eq!(pair.0, pair.1, "the lists first differ at line {}", i + 1);
    }
    assert_eq!(at_95, [format!("rich\t50.0\t95.6\t{first}")]);
    assert_eq!(
        at_97,
        [
            format!("rich\t50.0\t95.6\t{first}"),
            format!("rich\t100.0\t97.0\t{second}"),
        ]
    );
}

#[test]
fn name_beats_insertion_order() {
    let h = two_that_tie([("s", "B"), ("s", "A")]);
    assert_the_tie_goes_to(&h, "s\tA", "s\tB");
}

#[test]
fn suite_beats_name() {
    let h = two_that_tie([("z", "A"), ("a", "B")]);
    assert_the_tie_goes_to(&h, "a\tB", "z\tA");
}

#[test]
fn a_suite_taken_to_be_smaller_is_named_with_what_to_do() {
    let case = |name: &str| format!("<testcase classname=\"s\" name=\"{name}\" time=\"0.005\"/>");
    let report = |names: &[&str]| {
        let cases: String = names.iter().map(|name| case(name)).collect();
        format!("<testsuites><testsuite name=\"run\">{cases}</testsuite></testsuites>")
    };
    let names = |out: &assert_cmd::assert::Assert| -> Vec<String> {
        stdout(out)
            .lines()
            .map(|line| line.rsplit('\t').next().unwrap().to_owned())
            .collect()
    };
    let mut h = History::new();
    for _ in 0..3 {
        h.ingest(&report(&["a", "b", "c"]), "ci");
    }
    for _ in 0..9 {
        h.ingest(&report(&["a", "b"]), "ci");
    }
    let out = h.select(&["--min-runs", "1"]).success();
    assert_eq!(names(&out), ["a", "b", "c"]);
    assert_eq!(stderr(&out), "");
    h.ingest(&report(&["a", "b"]), "ci");
    let out = h.select(&["--min-runs", "1"]).success();
    assert_eq!(names(&out), ["a", "b"]);
    assert_eq!(
        stderr(&out),
        "greenshift: the suite looks smaller than in its last full run: the latest runs have fewer \
         than 3 results, so none of them counts as green and there are still 3 green full runs. If \
         those runs were of only some of the tests, one run of them all puts this right. If a test \
         stopped reporting, fix that. If the suite is smaller for good, record its runs under a new \
         --source and select from that one, which counts green runs from zero\n"
    );
    // What it says to do: runs of the smaller suite count there.
    for _ in 0..4 {
        h.ingest(&report(&["a", "b"]), "smaller");
    }
    let out = h
        .select(&["--min-runs", "1", "--source", "smaller"])
        .success();
    assert_eq!(names(&out), ["a", "b"]);
    assert_eq!(stderr(&out), "");
    // Four green runs: 4 / (4 + 1.96^2).
    assert!(
        stdout(&out).starts_with("poor\t100.0\t51.0\t"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn a_confidence_out_of_reach_says_how_many_green_runs_it_takes() {
    let tests = [("s", "A"), ("s", "B")];
    let green = |n| std::iter::repeat_n(None, n);
    let h = History::new();
    let err = |args: &[&str]| stderr(&h.select(args).success());
    record_two(&h, tests, [Some(0), Some(1)].into_iter().chain(green(10)));
    assert_eq!(
        err(&["--confidence", "100"]),
        "greenshift: confidence 100% not reached; the highest is 72.2%: the picks caught every \
         run where a currently listed test failed, and no number of green full runs is enough\n"
    );
    // The hint does not count up to a number that no history has.
    assert_eq!(
        err(&["--confidence", "99.99999999999999"]),
        "greenshift: confidence 99.99999999999999% not reached; the highest is 72.2%: the picks \
         caught every run where a currently listed test failed, and it takes more than a billion \
         green full runs\n"
    );
    // The other estimators have no such count.
    assert_eq!(
        err(&["--confidence", "99", "--estimator", "smoothed"]),
        "greenshift: confidence 99% not reached; the highest is 91.7%\n"
    );
    record_two(&h, tests, green(370));
    // 380 green runs give 98.99917%, which is not shown as 99.00%.
    assert_eq!(
        err(&["--confidence", "99"]),
        "greenshift: confidence 99% not reached; the highest is 98.999%: the picks caught every \
         run where a currently listed test failed, and it takes 381 green full runs, of which there are 380\n"
    );
    record_two(&h, tests, green(1));
    assert_eq!(err(&["--confidence", "99"]), "");
}
