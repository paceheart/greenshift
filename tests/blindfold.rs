//! Runs `greenshift select`, `plan` and `nextest-filter` with
//! `--blindfold RUN`, and compares each with the same command on a copy of
//! the store from which that run and every run after it were deleted.

use std::path::{Path, PathBuf};
use std::process::Output;

use assert_cmd::Command;
use rusqlite::Connection;

use greenshift::junit::{Outcome, TestCase};
use greenshift::store::{NewRun, Store};
use greenshift::tainted::Tainted;

const SUITE: &str = "gearbox";
const DB: &str = "history.sqlite";

/// The tests that exist now: `sprocket` has no result in any run, and
/// `ratchet` has results in the last two runs only.
const LISTED: &[&str] = &[
    "axle", "belt", "cog", "dial", "pawl", "ratchet", "spring", "sprocket",
];

/// One run to store: when it started, its source, whether it is partial,
/// and its results as `(name, failed, milliseconds)`.
type Run<'a> = (&'a str, &'a str, bool, Vec<(&'a str, bool, i64)>);

/// Every test but `ratchet` passing, `cog` in `cog_ms` and `axle` in 50 ms,
/// but for those in `failing`.
fn full<'a>(cog_ms: i64, failing: &[&str]) -> Vec<(&'a str, bool, i64)> {
    [
        ("axle", 50),
        ("belt", 30),
        ("cog", cog_ms),
        ("dial", 20),
        ("pawl", 40),
        ("spring", 60),
    ]
    .into_iter()
    .map(|(name, ms)| (name, failing.contains(&name), ms))
    .collect()
}

/// Runs in the order they are recorded, so the first has id 1. Runs 4 and 6
/// started before runs recorded earlier, and 3 and 5 started together.
/// `cog` takes 10 ms in the runs that started first and 900 ms in the rest.
fn runs() -> Vec<Run<'static>> {
    let with_ratchet = |mut results: Vec<_>, failed| {
        results.push(("ratchet", failed, 5));
        results
    };
    vec![
        ("01", "nightly", false, full(10, &[])),
        (
            "03",
            "hourly",
            true,
            vec![("belt", true, 30), ("dial", false, 20)],
        ),
        ("05", "nightly", false, full(10, &["axle", "cog"])),
        ("02", "weekly", false, full(10, &["dial"])),
        ("05", "hourly", false, full(10, &["pawl", "spring"])),
        ("04", "nightly", true, vec![("axle", false, 50)]),
        ("07", "nightly", false, full(900, &[])),
        ("08", "hourly", false, full(900, &["axle", "cog"])),
        ("09", "nightly", false, full(900, &[])),
        (
            "10",
            "weekly",
            false,
            with_ratchet(full(900, &["belt"]), true),
        ),
        ("11", "nightly", false, with_ratchet(full(900, &[]), false)),
    ]
}

/// A directory with the store of [`runs`] and the inventories.
struct Replay {
    dir: tempfile::TempDir,
    /// The run ids in history order: by start time, then id.
    order: Vec<i64>,
}

impl Replay {
    fn new() -> Replay {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join(DB)).unwrap();
        let mut order = Vec::new();
        for (day, source, partial, results) in runs() {
            let started = format!("2026-01-{day}T00:00:00.000Z");
            let cases: Vec<TestCase> = results
                .into_iter()
                .map(|(name, failed, ms)| {
                    let outcome = if failed {
                        Outcome::Failed
                    } else {
                        Outcome::Passed
                    };
                    TestCase::new(Tainted::raw(SUITE), Tainted::raw(name), outcome, Some(ms))
                })
                .collect();
            let run = NewRun {
                commit: None,
                source,
                files: &[PathBuf::from("junit.xml")],
                partial,
                branch: None,
                tag: None,
                ci_run: None,
                started_at: Some(&started),
            };
            let recorded = store.record_run(&run, &cases).unwrap();
            order.push((started, recorded.run_id));
        }
        drop(store);
        order.sort();
        let replay = Replay {
            dir,
            order: order.into_iter().map(|(_, id)| id).collect(),
        };
        replay.write_inventories();
        replay
    }

    fn write_inventories(&self) {
        let lines: String = LISTED
            .iter()
            .map(|name| serde_json::json!({"suite": SUITE, "name": name}).to_string() + "\n")
            .collect();
        std::fs::write(self.dir.path().join("plan.jsonl"), lines).unwrap();
        let testcases: serde_json::Map<String, serde_json::Value> = LISTED
            .iter()
            .map(|name| (name.to_string(), serde_json::json!({})))
            .collect();
        let listing = serde_json::json!({"rust-suites": {SUITE: {
            "binary-id": SUITE, "status": "listed", "testcases": testcases,
        }}});
        std::fs::write(self.dir.path().join("nextest.json"), listing.to_string()).unwrap();
    }

    /// A copy without `run`, every run after it, and the tests only they
    /// have results for.
    fn without_from(&self, run: i64) -> Replay {
        let at = self.order.iter().position(|&id| id == run).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join(DB);
        std::fs::copy(self.dir.path().join(DB), &db).unwrap();
        let conn = Connection::open(&db).unwrap();
        for id in &self.order[at..] {
            for (table, column) in [
                ("results", "run_id"),
                ("run_files", "run_id"),
                ("runs", "id"),
            ] {
                conn.execute(&format!("DELETE FROM {table} WHERE {column} = ?1"), [id])
                    .unwrap();
            }
        }
        conn.execute(
            "DELETE FROM tests WHERE id NOT IN (SELECT test_id FROM results)",
            [],
        )
        .unwrap();
        let left: i64 = conn
            .query_row("SELECT count(*) FROM runs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, at as i64);
        let copy = Replay {
            dir,
            order: self.order[..at].to_vec(),
        };
        copy.write_inventories();
        copy
    }

    fn run(&self, args: &[&str]) -> Output {
        greenshift_in(self.dir.path(), args)
    }

    /// `select`'s stdout.
    fn select(&self, args: &[&str]) -> String {
        let out = self.run(&[&["select"], args].concat());
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }
}

/// The binary's output, run in `dir` so that a relative path in a message
/// is the same for every store.
fn greenshift_in(dir: &Path, args: &[&str]) -> Output {
    Command::cargo_bin("greenshift")
        .expect("binary builds")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

/// The commands that take `--blindfold`, each reading [`DB`].
const COMMANDS: &[&[&str]] = &[
    &["select", "--db", DB],
    &["plan", "--db", DB, "--inventory", "plan.jsonl"],
    &["nextest-filter", "--db", DB, "--inventory", "nextest.json"],
    &[
        "nextest-filter",
        "--db",
        DB,
        "--inventory",
        "nextest.json",
        "--poor",
    ],
];

const LISTS_ALL: &[&str] = &["--min-runs", "1"];
const CUTOFF: &[&str] = &[
    "--min-runs",
    "1",
    "--estimator",
    "empirical",
    "--confidence",
    "50",
    "--coverage",
    "40",
];

/// What [`COMMANDS`] are given besides: the thresholds, met and not, and
/// each way of choosing sources, a mistyped one included.
const OPTIONS: &[&[&str]] = &[
    &[],
    LISTS_ALL,
    CUTOFF,
    &["--min-runs", "3", "--confidence", "99", "--coverage", "50"],
    &["--min-runs", "1", "--source", "nightly"],
    &["--min-runs", "1", "--source", "hourly"],
    &[
        "--min-runs",
        "1",
        "--source",
        "weekly",
        "--source",
        "hourly",
        "--confidence",
        "30",
        "--estimator",
        "smoothed",
    ],
    &["--source", "nightyl"],
];

#[test]
fn blindfold_is_the_same_as_deleting_the_run_and_every_later_one() {
    let whole = Replay::new();
    for &run in &whole.order {
        let deleted = whole.without_from(run);
        let id = run.to_string();
        for command in COMMANDS {
            for options in OPTIONS {
                let args = [*command, *options].concat();
                let blindfolded = whole.run(&[&args[..], &["--blindfold", &id]].concat());
                let expected = deleted.run(&args);
                // Status, stdout and stderr.
                assert_eq!(blindfolded, expected, "{args:?} --blindfold {run}");
            }
        }
    }
}

#[test]
fn the_cut_is_in_start_order_not_id_order() {
    let whole = Replay::new();
    assert_eq!(whole.order, [1, 4, 2, 6, 3, 5, 7, 8, 9, 10, 11]);
    // Before run 2 come runs 1 and 4, and dial failed in run 4.
    assert_eq!(
        whole.select(&["--db", DB, "--blindfold", "2"]),
        "rich\t100.0\t20.7\tgearbox\tdial\n"
    );
    // Run 1 alone comes before run 4, and nothing failed in it.
    assert_eq!(whole.select(&["--db", DB, "--blindfold", "4"]), "");
}

#[test]
fn durations_are_of_the_runs_before_the_blindfold_only() {
    let whole = Replay::new();
    let picks = |args: &[&str]| -> Vec<String> {
        let args = [&["--db", DB], args].concat();
        whole
            .select(&args)
            .lines()
            .map(|line| line.rsplit('\t').next().unwrap().to_owned())
            .collect()
    };
    // cog and axle fail together: the faster one is picked, cog at 10 ms
    // until the later runs make its median 900 ms.
    let before = picks(&["--blindfold", "7"]);
    assert!(before.contains(&"cog".to_owned()), "{before:?}");
    assert!(!before.contains(&"axle".to_owned()), "{before:?}");
    let now = picks(&[]);
    assert!(now.contains(&"axle".to_owned()), "{now:?}");
    assert!(!now.contains(&"cog".to_owned()), "{now:?}");
}

#[test]
fn a_test_only_later_runs_report_is_not_selected() {
    let whole = Replay::new();
    let args = [&["--db", DB], LISTS_ALL].concat();
    assert!(whole.select(&args).contains("ratchet"));
    let before = whole.select(&[&args[..], &["--blindfold", "10"]].concat());
    assert!(before.contains("dial"), "{before}");
    assert!(!before.contains("ratchet"), "{before}");
}

#[test]
fn the_thresholds_cut_rich_short_under_a_blindfold() {
    let whole = Replay::new();
    let rich = |options: &[&str]| {
        whole
            .select(&[&["--db", DB, "--blindfold", "9"], options].concat())
            .lines()
            .filter(|line| line.starts_with("rich"))
            .count()
    };
    assert!(rich(CUTOFF) < rich(LISTS_ALL));
    assert!(rich(CUTOFF) > 0);
}

#[test]
fn blindfolding_the_oldest_run_leaves_no_history() {
    let whole = Replay::new();
    let out = whole.run(&["select", "--db", DB, "--blindfold", "1"]);
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stdout, b"");
    assert_eq!(out.stderr, b"no history: run the full suite\n");
}

#[test]
fn a_run_that_is_not_in_the_store_is_an_error_naming_it() {
    let whole = Replay::new();
    for command in COMMANDS {
        for source in [&[][..], &["--source", "nightly"], &["--source", "nightyl"]] {
            let out = whole.run(&[*command, source, &["--blindfold", "99"]].concat());
            assert_eq!(out.status.code(), Some(1), "{command:?}");
            assert_eq!(out.stdout, b"", "{command:?}");
            assert_eq!(
                String::from_utf8(out.stderr).unwrap(),
                "greenshift: error: history store history.sqlite has no run 99\n"
            );
        }
    }
}

#[test]
fn a_missing_store_is_an_error_and_is_not_created() {
    let whole = Replay::new();
    for command in COMMANDS {
        let args: Vec<&str> = command
            .iter()
            .map(|&arg| if arg == DB { "new/history.sqlite" } else { arg })
            .chain(["--blindfold", "3"])
            .collect();
        let out = whole.run(&args);
        assert_eq!(out.status.code(), Some(1), "{command:?}");
        assert_eq!(out.stdout, b"", "{command:?}");
        assert_eq!(
            String::from_utf8(out.stderr).unwrap(),
            "greenshift: error: no history in new/history.sqlite, so no run 3 to blindfold\n"
        );
        assert!(!whole.dir.path().join("new").exists(), "{command:?}");
    }
}

#[test]
fn a_store_that_cannot_be_read_is_an_error() {
    let whole = Replay::new();
    std::fs::write(whole.dir.path().join(DB), "not a database, but some text").unwrap();
    for command in COMMANDS {
        let out = whole.run(&[*command, &["--blindfold", "3"]].concat());
        assert_eq!(out.status.code(), Some(1), "{command:?}");
        assert_eq!(out.stdout, b"", "{command:?}");
    }
}

#[test]
fn the_store_is_left_byte_for_byte_as_it_was() {
    let whole = Replay::new();
    let files = || {
        let mut files: Vec<(std::ffi::OsString, Vec<u8>)> = std::fs::read_dir(whole.dir.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), std::fs::read(entry.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    };
    let before = files();
    for command in COMMANDS {
        for run in ["1", "3", "11", "99"] {
            let out = whole.run(&[*command, &["--blindfold", run]].concat());
            let read = run == "3" || run == "11";
            assert!(out.status.success() || !read, "{command:?}: {out:?}");
            assert!(files() == before, "{command:?} --blindfold {run} wrote");
        }
    }
}

#[test]
fn run_refuses_a_blindfold_and_records_nothing() {
    let whole = Replay::new();
    let before = std::fs::read(whole.dir.path().join(DB)).unwrap();
    for backend in ["nextest", "lein"] {
        for run in ["3", "99", "x"] {
            let out = whole.run(&["run", backend, "--db", DB, "--blindfold", run]);
            assert_eq!(out.status.code(), Some(2), "{backend}");
            assert_eq!(out.stdout, b"", "{backend}");
            let stderr = String::from_utf8(out.stderr).unwrap();
            assert!(
                stderr.contains(
                    "`run` records the run it plans, so it cannot plan from a blindfolded \
                     history; use `select`, `plan` or `nextest-filter`"
                ),
                "{stderr}"
            );
        }
        let help = whole.run(&["run", backend, "--help"]);
        assert!(!String::from_utf8(help.stdout)
            .unwrap()
            .contains("blindfold"));
    }
    assert!(std::fs::read(whole.dir.path().join(DB)).unwrap() == before);
}
