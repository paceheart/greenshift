//! Runs `greenshift nextest-filter` on history ingested from real
//! cargo-nextest runs of a scratch project, and checks with
//! `cargo nextest list -E` which tests its filtersets select.
//!
//! The scratch project's test binaries use a custom harness, so test names
//! can hold characters that mean something in a filterset. Needs
//! cargo-nextest installed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Output};

use assert_cmd::Command;
use greenshift::store::Store;

const PACKAGE: &str = "odd-names";

/// The `odd` binary's tests. `FRESH` in the environment adds
/// [`FRESH_TEST`].
const ODD: &[&str] = &[
    "plain::passes",
    "a (b) | c & d, e",
    "x) | all() | test(=y",
    r#"back\slash/and"quote'"#,
    " leading and trailing ",
    "uni::ünï ✓",
    "shared::same",
    "comma,and::colons",
];

/// The `plain` binary's tests. `shared::same` is in both binaries.
const PLAIN: &[&str] = &["shared::same", "plain::fast"];

/// The `gone` binary's tests; it is in the project only while
/// [`Project::with_gone`] says so.
const GONE: &[&str] = &["gone::flaky", "gone::steady"];

const FRESH_TEST: &str = "fresh::arrival";

/// A test binary that lists `names` (and [`FRESH_TEST`] for `fresh`, when
/// `FRESH` is set), and fails a test when `FAIL` has a `binary<TAB>name`
/// line for it.
fn harness(binary: &str, names: &[&str], fresh: bool) -> String {
    format!(
        r#"const BINARY: &str = {binary:?};
const NAMES: &[&str] = &{names:?};
const FRESH: Option<&str> = {fresh:?};

fn main() {{
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--list") {{
        if !args.iter().any(|a| a == "--ignored") {{
            let fresh = FRESH.filter(|_| std::env::var_os("FRESH").is_some());
            for name in NAMES.iter().copied().chain(fresh) {{
                println!("{{name}}: test");
            }}
        }}
        return;
    }}
    let name = args.iter().find(|a| !a.starts_with("--")).expect("a test name");
    let fail = std::env::var("FAIL").unwrap_or_default();
    if fail.lines().any(|line| line == format!("{{BINARY}}\t{{name}}")) {{
        eprintln!("failing {{name}} as asked");
        std::process::exit(101);
    }}
}}
"#,
        fresh = fresh.then_some(FRESH_TEST),
    )
}

/// `fail`'s `(binary, name)`s as the harness reads `FAIL`.
fn fail_lines(fail: &[(&str, &str)]) -> String {
    fail.iter().map(|(b, n)| format!("{b}\t{n}\n")).collect()
}

/// The two filtersets of one [`Project::run_passes`] run.
#[derive(Debug, PartialEq)]
struct Passes {
    poor: String,
    rich: String,
}

struct Project {
    dir: tempfile::TempDir,
    db: PathBuf,
    runs: usize,
}

impl Project {
    fn new() -> Project {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("tests")).unwrap();
        std::fs::create_dir_all(root.join(".config")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        std::fs::write(root.join("tests/odd.rs"), harness("odd", ODD, true)).unwrap();
        std::fs::write(root.join("tests/plain.rs"), harness("plain", PLAIN, false)).unwrap();
        std::fs::write(root.join("tests/gone.rs"), harness("gone", GONE, false)).unwrap();
        // greenshift's own nextest config, with CI's two-pass profiles.
        std::fs::write(
            root.join(".config/nextest.toml"),
            include_str!("../.config/nextest.toml"),
        )
        .unwrap();
        let db = dir.path().join("history.sqlite");
        let project = Project { dir, db, runs: 0 };
        project.with_gone(false);
        project
    }

    /// Write the manifest, with the `gone` test binary or without it.
    fn with_gone(&self, gone: bool) {
        let mut manifest = format!(
            "[package]\nname = \"{PACKAGE}\"\nversion = \"0.0.0\"\nedition = \"2021\"\n\
             publish = false\nautotests = false\n\n[workspace]\n\n\
             [lib]\ntest = false\ndoctest = false\n"
        );
        let binaries: &[&str] = if gone {
            &["odd", "plain", "gone"]
        } else {
            &["odd", "plain"]
        };
        for binary in binaries {
            manifest.push_str(&format!(
                "\n[[test]]\nname = \"{binary}\"\nharness = false\n"
            ));
        }
        std::fs::write(self.root().join("Cargo.toml"), manifest).unwrap();
    }

    fn root(&self) -> PathBuf {
        self.dir.path().join("project")
    }

    /// `cargo nextest <args>` in the project, away from the nextest or
    /// cargo run this test is part of.
    fn cargo_nextest(&self, args: &[&str]) -> Process {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let mut cmd = self.isolated(cargo);
        cmd.arg("nextest").args(args);
        cmd
    }

    /// `program` in the project, without the environment of the nextest or
    /// cargo run this test is part of.
    fn isolated(&self, program: impl AsRef<std::ffi::OsStr>) -> Process {
        let mut cmd = Process::new(program);
        for (key, _) in std::env::vars_os() {
            let key = key.to_string_lossy().into_owned();
            let inherited =
                key.starts_with("NEXTEST_") || (key.starts_with("CARGO_") && key != "CARGO_HOME");
            if inherited {
                cmd.env_remove(&key);
            }
        }
        cmd.current_dir(self.root());
        cmd
    }

    /// `scripts/check-partition.sh` in the project, on the `poor` and
    /// `rich` filtersets.
    fn check_partition(&self, poor: &str, rich: &str) -> Output {
        let [poor_file, rich_file] = [("poor", poor), ("rich", rich)].map(|(class, expr)| {
            let file = self.dir.path().join(format!("{class}.expr"));
            std::fs::write(&file, expr).unwrap();
            file
        });
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/check-partition.sh");
        self.isolated("bash")
            .arg(script)
            .arg(poor_file)
            .arg(rich_file)
            .output()
            .expect("bash runs")
    }

    /// Run every test with nextest, failing `fail` (`(binary, name)`), and
    /// ingest its JUnit as one run.
    fn run(&mut self, fail: &[(&str, &str)]) {
        self.runs += 1;
        let kept = self.dir.path().join(format!("run{}.xml", self.runs));
        self.pass("default", &["--no-fail-fast"], &fail_lines(fail), &kept);
        self.ingest(&[kept]);
    }

    /// One run as CI makes it (see `.github/workflows/ci.yml`): the rich
    /// and then the poor filterset from the history so far, with
    /// `--min-runs 3`, each run by nextest as a pass of its own under CI's
    /// profile for it (`ci-rich`, `ci-poor`), failing `fail`, and both
    /// passes' JUnit ingested together as one run. Returns both
    /// filtersets. Keep `--min-runs` in step with the workflow's.
    fn run_passes(&mut self, fail: &[(&str, &str)]) -> Passes {
        let [rich, poor] = ["--rich", "--poor"]
            .map(|class| self.filter(&["--source", "nextest", "--min-runs", "3", class]));
        let fail = fail_lines(fail);
        self.runs += 1;
        let mut kept = Vec::new();
        for (profile, expr) in [("ci-rich", &rich), ("ci-poor", &poor)] {
            let file = self
                .dir
                .path()
                .join(format!("run{}-{profile}.xml", self.runs));
            // Either pass can be empty, which nextest fails by default.
            // One test at a time, so a profile that stopped at the first
            // failure would leave the tests after it out of the pass, and
            // its JUnit short of the pass's selection.
            let out = self.pass(
                profile,
                &["--no-tests=pass", "--test-threads", "1", "-E", expr],
                &fail,
                &file,
            );
            // Green, or failing only a test asked to fail (nextest's exit
            // code 100); never refusing to run, say an empty pass (4).
            let failed_as_asked = !fail.is_empty() && out.status.code() == Some(100);
            assert!(
                out.status.success() || failed_as_asked,
                "nextest exited {:?} for {expr:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                junit_tests(&file),
                self.selected(expr, false),
                "the {profile} pass ran every test {expr:?} selects"
            );
            kept.push(file);
        }
        self.ingest(&kept);
        Passes { poor, rich }
    }

    /// `cargo nextest run --profile <profile> <args>`, failing the tests
    /// `fail` lists, with its JUnit moved to `kept`.
    fn pass(&self, profile: &str, args: &[&str], fail: &str, kept: &Path) -> Output {
        let out = self
            .cargo_nextest(&["run", "--profile", profile])
            .args(args)
            .env("FAIL", fail)
            .env_remove("FRESH")
            .output()
            .expect("cargo nextest runs (is cargo-nextest installed?)");
        let junit = self
            .root()
            .join(format!("target/nextest/{profile}/junit.xml"));
        assert!(
            junit.exists(),
            "nextest wrote no JUnit for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::rename(&junit, kept).unwrap();
        out
    }

    /// Ingest `files` into the store as one run.
    fn ingest(&self, files: &[PathBuf]) {
        greenshift()
            .arg("ingest")
            .arg("--db")
            .arg(&self.db)
            .args(["--source", "nextest"])
            .args(files)
            .assert()
            .success();
    }

    /// Every run in the store, oldest first, as the `(binary, name)` of
    /// each of its results.
    fn stored_runs(&self) -> Vec<BTreeSet<(String, String)>> {
        let store = Store::open_read_only(&self.db)
            .unwrap()
            .expect("a store to read");
        let history = store.history(&[]).unwrap();
        let prefix = format!("{PACKAGE}::");
        history
            .runs()
            .iter()
            .map(|run| {
                run.results()
                    .iter()
                    .map(|result| {
                        let (suite, name) = &history.tests()[&result.test_id()];
                        let binary = suite.as_raw().strip_prefix(&prefix).expect("a test binary");
                        (binary.to_owned(), name.as_raw().to_owned())
                    })
                    .collect()
            })
            .collect()
    }

    /// The project's current `cargo nextest list --list-type binaries-only
    /// --message-format json`, in a file.
    fn inventory(&self) -> PathBuf {
        let out = self
            .cargo_nextest(&[
                "list",
                "--list-type",
                "binaries-only",
                "--message-format",
                "json",
            ])
            .output()
            .expect("cargo nextest runs (is cargo-nextest installed?)");
        assert!(
            out.status.success(),
            "nextest could not list: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let file = self.dir.path().join("inventory.json");
        std::fs::write(&file, out.stdout).unwrap();
        file
    }

    /// `greenshift nextest-filter` with `args` and the current inventory.
    fn filter(&self, args: &[&str]) -> String {
        let out = greenshift()
            .arg("nextest-filter")
            .arg("--db")
            .arg(&self.db)
            .arg("--inventory")
            .arg(self.inventory())
            .args(args)
            .assert()
            .success();
        let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        let expr = stdout
            .strip_suffix('\n')
            .expect("the filterset ends its line");
        assert!(!expr.contains('\n'), "more than one line: {stdout:?}");
        assert!(!expr.is_empty(), "an empty filterset");
        expr.to_owned()
    }

    /// The tests `cargo nextest list -E expr` selects, as `(binary, name)`,
    /// with [`FRESH_TEST`] in the inventory.
    fn list(&self, expr: &str) -> BTreeSet<(String, String)> {
        self.selected(expr, true)
    }

    /// The tests `cargo nextest list -E expr` selects, as `(binary, name)`,
    /// with [`FRESH_TEST`] in the inventory when `fresh` says so.
    fn selected(&self, expr: &str, fresh: bool) -> BTreeSet<(String, String)> {
        let mut cmd = self.cargo_nextest(&["list", "--message-format", "oneline", "-E", expr]);
        if fresh {
            cmd.env("FRESH", "1");
        } else {
            cmd.env_remove("FRESH");
        }
        let out = cmd
            .output()
            .expect("cargo nextest runs (is cargo-nextest installed?)");
        assert!(
            out.status.success(),
            "nextest refused {expr:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let prefix = format!("{PACKAGE}::");
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .map(|line| {
                let (binary, name) = line.split_once(' ').expect("binary and name");
                let binary = binary.strip_prefix(&prefix).expect("a test binary");
                (binary.to_owned(), name.to_owned())
            })
            .collect()
    }
}

/// The tests in the JUnit file `path`, as `(binary, name)`.
fn junit_tests(path: &Path) -> BTreeSet<(String, String)> {
    let prefix = format!("{PACKAGE}::");
    greenshift::junit::parse_file(path)
        .unwrap()
        .cases()
        .iter()
        .map(|case| {
            let binary = case
                .suite()
                .as_raw()
                .strip_prefix(&prefix)
                .expect("a test binary");
            (binary.to_owned(), case.name().as_raw().to_owned())
        })
        .collect()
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

fn tests(binary: &str, names: &[&str]) -> Vec<(String, String)> {
    names
        .iter()
        .map(|n| (binary.to_owned(), (*n).to_owned()))
        .collect()
}

fn set(groups: &[Vec<(String, String)>]) -> BTreeSet<(String, String)> {
    groups.iter().flatten().cloned().collect()
}

#[test]
fn filtersets_select_rich_and_poor_tests_in_nextest() {
    let mut p = Project::new();
    // One row per run of the first three, each its own failing test, so
    // all three are picked; the fourth run is green.
    let rich = [
        ("odd", "a (b) | c & d, e"),
        ("odd", r#"back\slash/and"quote'"#),
        ("plain", "shared::same"),
    ];
    for fail in &rich {
        p.run(&[*fail]);
    }
    p.run(&[]);

    let poor = set(&[
        tests(
            "odd",
            &[
                "plain::passes",
                "x) | all() | test(=y",
                " leading and trailing ",
                "uni::ünï ✓",
                "shared::same",
                "comma,and::colons",
            ],
        ),
        tests("plain", &["plain::fast"]),
    ]);
    let mut rich_and_fresh = set(&[tests("odd", &[FRESH_TEST])]);
    rich_and_fresh.extend(rich.iter().map(|(b, n)| ((*b).to_owned(), (*n).to_owned())));

    let rich_expr = p.filter(&["--source", "nextest", "--min-runs", "1", "--rich"]);
    assert!(rich_expr.starts_with("not ("), "{rich_expr}");
    assert_eq!(p.list(&rich_expr), rich_and_fresh, "{rich_expr}");
    assert_eq!(
        p.filter(&["--source", "nextest", "--min-runs", "1"]),
        rich_expr,
        "--rich is the default"
    );

    let poor_expr = p.filter(&["--source", "nextest", "--min-runs", "1", "--poor"]);
    assert_eq!(p.list(&poor_expr), poor, "{poor_expr}");
}

#[test]
fn empty_selections_match_nothing_or_everything() {
    let mut p = Project::new();
    p.run(&[]);
    // One green run: no rich test, and with the default --min-runs every
    // test is new, so none is poor either.
    let poor_expr = p.filter(&["--poor"]);
    assert_eq!(poor_expr, "none()");
    assert_eq!(p.list(&poor_expr), BTreeSet::new());

    let rich_expr = p.filter(&["--rich"]);
    assert_eq!(rich_expr, "all()");
    let everything = set(&[
        tests("odd", ODD),
        tests("odd", &[FRESH_TEST]),
        tests("plain", PLAIN),
    ]);
    assert_eq!(p.list(&rich_expr), everything);
}

#[test]
fn a_binary_gone_from_the_inventory_is_left_out() {
    let mut p = Project::new();
    p.with_gone(true);
    // gone::flaky and plain::passes each fail in a run of their own, so
    // both are rich; every other test is poor.
    p.run(&[("gone", "gone::flaky")]);
    p.run(&[("odd", "plain::passes")]);
    p.run(&[]);
    p.with_gone(false);

    // Kept in, binary_id(=odd-names::gone) would make nextest refuse the
    // whole filterset.
    let rich_expr = p.filter(&["--source", "nextest", "--min-runs", "1", "--rich"]);
    assert!(!rich_expr.contains("gone"), "{rich_expr}");
    assert_eq!(
        p.list(&rich_expr),
        set(&[tests("odd", &["plain::passes", FRESH_TEST])]),
        "{rich_expr}"
    );

    let poor_expr = p.filter(&["--source", "nextest", "--min-runs", "1", "--poor"]);
    assert!(!poor_expr.contains("gone"), "{poor_expr}");
    let mut poor = set(&[tests("odd", ODD), tests("plain", PLAIN)]);
    poor.remove(&("odd".to_owned(), "plain::passes".to_owned()));
    assert_eq!(p.list(&poor_expr), poor, "{poor_expr}");
}

#[test]
fn the_cover_is_chosen_from_the_inventory_not_cut_down_to_it() {
    let mut p = Project::new();
    p.with_gone(true);
    // gone::flaky fails in both failing runs, so over the whole store it
    // alone is the cover; plain::passes and plain::fast each fail with it
    // once.
    p.run(&[("gone", "gone::flaky"), ("odd", "plain::passes")]);
    p.run(&[("gone", "gone::flaky"), ("plain", "plain::fast")]);
    p.run(&[]);
    p.with_gone(false);

    // With the gone binary out of the inventory, plain::passes is the
    // witness left for the first run and plain::fast for the second: both
    // rich, so neither is poor.
    let witnesses = set(&[
        tests("odd", &["plain::passes"]),
        tests("plain", &["plain::fast"]),
    ]);
    let rich_expr = p.filter(&["--source", "nextest", "--min-runs", "1", "--rich"]);
    let mut rich = witnesses.clone();
    rich.extend(tests("odd", &[FRESH_TEST]));
    assert_eq!(p.list(&rich_expr), rich, "{rich_expr}");

    let poor_expr = p.filter(&["--source", "nextest", "--min-runs", "1", "--poor"]);
    let mut poor = set(&[tests("odd", ODD), tests("plain", PLAIN)]);
    poor.retain(|test| !witnesses.contains(test));
    assert_eq!(p.list(&poor_expr), poor, "{poor_expr}");
}

/// A JUnit report of suite `s`'s `tests` as `(name, failed)`.
fn junit_of(tests: &[(&str, bool)]) -> String {
    let cases: String = tests
        .iter()
        .map(|&(name, failed)| {
            let failure = if failed { "<failure/>" } else { "" };
            format!("<testcase classname=\"s\" name=\"{name}\" time=\"0.005\">{failure}</testcase>")
        })
        .collect();
    format!("<testsuites><testsuite name=\"run\">{cases}</testsuite></testsuites>")
}

#[test]
fn a_full_listing_leaves_out_tests_gone_from_a_binary_it_lists() {
    // As in the_cover_is_chosen_from_the_inventory_not_cut_down_to_it, but
    // A is gone from binary s itself, which a full listing shows.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    let runs: [&[(&str, bool)]; 3] = [
        &[("A", true), ("B", true), ("C", false)],
        &[("A", true), ("B", false), ("C", true)],
        &[("A", false), ("B", false), ("C", false)],
    ];
    for (i, run) in runs.iter().enumerate() {
        let file = dir.path().join(format!("run{i}.xml"));
        std::fs::write(&file, junit_of(run)).unwrap();
        greenshift()
            .arg("ingest")
            .arg("--db")
            .arg(&db)
            .arg(&file)
            .assert()
            .success();
    }
    let inventory = dir.path().join("inventory.json");
    std::fs::write(
        &inventory,
        r#"{"rust-suites":{"s":{"binary-id":"s","status":"listed","testcases":{"B":{},"C":{}}}}}"#,
    )
    .unwrap();
    let filter = |class: &str| {
        let out = greenshift()
            .arg("nextest-filter")
            .arg("--db")
            .arg(&db)
            .arg("--inventory")
            .arg(&inventory)
            .args(["--min-runs", "1", class])
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    };
    // B and C are both rich: rich is every test, and none is poor.
    assert_eq!(filter("--rich"), "all()\n");
    assert_eq!(filter("--poor"), "none()\n");
}

#[test]
fn a_full_listing_adds_the_tests_the_newest_full_run_lacks() {
    // No run after the first is full, and `later` is in none that is.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    let runs: [&[(&str, bool)]; 3] = [
        &[("A", false), ("B", false), ("C", false), ("D", false)],
        &[("A", false), ("later", false)],
        &[("A", false), ("later", false)],
    ];
    for (i, run) in runs.iter().enumerate() {
        let file = dir.path().join(format!("run{i}.xml"));
        std::fs::write(&file, junit_of(run)).unwrap();
        greenshift()
            .arg("ingest")
            .arg("--db")
            .arg(&db)
            .args(["--commit", &format!("{i:07x}")])
            .arg(&file)
            .assert()
            .success();
    }
    let poor = |listing: &str| {
        let out = greenshift()
            .arg("nextest-filter")
            .arg("--db")
            .arg(&db)
            .args(["--inventory", "-", "--min-runs", "2", "--poor"])
            .write_stdin(listing)
            .assert()
            .success();
        String::from_utf8(out.get_output().stdout.clone()).unwrap()
    };
    assert_eq!(
        poor(
            r#"{"rust-suites":{"s":{"binary-id":"s","status":"listed","testcases":{"A":{},"later":{}}}}}"#
        ),
        "(binary_id(=s) & test(=A)) | (binary_id(=s) & test(=later))\n"
    );
    // A binaries-only listing names no test, so the newest full run does.
    assert_eq!(
        poor(r#"{"rust-binaries":{"s":{"binary-id":"s"}}}"#),
        "(binary_id(=s) & test(=A))\n"
    );
}

/// A test's suite, name, whether it failed, and its seconds.
type Case<'a> = (&'a str, &'a str, bool, &'a str);

/// The filterset `class` gets from `listing` and a store of `runs`, each its
/// cases and whether it is partial.
fn filter_after(runs: &[(Vec<Case<'_>>, bool)], listing: &str, class: &str) -> String {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    for (i, (cases, partial)) in runs.iter().enumerate() {
        let cases: String = cases
            .iter()
            .map(|(suite, name, failed, time)| {
                let suite = if suite.is_empty() {
                    String::new()
                } else {
                    format!(" classname=\"{suite}\"")
                };
                let body = if *failed { "<failure/>" } else { "" };
                format!("<testcase{suite} name=\"{name}\" time=\"{time}\">{body}</testcase>")
            })
            .collect();
        let file = dir.path().join(format!("run{i}.xml"));
        let xml = format!("<testsuites><testsuite name=\"\">{cases}</testsuite></testsuites>");
        std::fs::write(&file, xml).unwrap();
        let mut ingest = greenshift();
        ingest.arg("ingest").arg("--db").arg(&db);
        ingest.args(["--commit", &format!("{i:07x}")]);
        if *partial {
            ingest.arg("--partial");
        }
        ingest.arg(&file).assert().success();
    }
    let out = greenshift()
        .arg("nextest-filter")
        .arg("--db")
        .arg(&db)
        .args(["--inventory", "-", "--min-runs", "1", class])
        .write_stdin(listing)
        .assert()
        .success();
    String::from_utf8(out.get_output().stdout.clone()).unwrap()
}

#[test]
fn a_listed_test_that_cannot_run_is_not_picked_for_one_that_can() {
    // A and B failed together and B is the quicker, but B is ignored now.
    let listing = |b: &str| {
        format!(
            r#"{{"rust-suites":{{"s":{{"binary-id":"s","status":"listed","testcases":{{
            "A":{{"ignored":false,"filter-match":{{"status":"matches"}}}},
            "B":{b}}}}}}}}}"#
        )
    };
    let runs = [
        (vec![("s", "A", false, "1.0")], false),
        (
            vec![("s", "A", true, "1.0"), ("s", "B", true, "0.001")],
            true,
        ),
    ];
    let ignored = r#"{"ignored":true,"filter-match":{"status":"mismatch","reason":"ignored"}}"#;
    assert_eq!(filter_after(&runs, &listing(ignored), "--poor"), "none()\n");
    // While B can run, it is the pick, and A can wait.
    let runnable = r#"{"ignored":false,"filter-match":{"status":"matches"}}"#;
    assert_eq!(
        filter_after(&runs, &listing(runnable), "--poor"),
        "(binary_id(=s) & test(=A))\n"
    );
}

#[test]
fn history_with_no_suite_does_not_make_a_test_with_its_own_poor() {
    // b::x caught the one failure. Ten later runs of x say no suite, and a
    // term for them would match b::x too.
    let mut runs = vec![(
        vec![("b", "x", true, "0.01"), ("b", "y", false, "0.01")],
        false,
    )];
    runs.extend((0..10).map(|_| (vec![("", "x", false, "0.01")], false)));
    let listing = |names: &[&str]| {
        let cases: Vec<String> = names
            .iter()
            .map(|n| format!(r#""{n}":{{"ignored":false,"filter-match":{{"status":"matches"}}}}"#))
            .collect();
        format!(
            r#"{{"rust-suites":{{"b":{{"binary-id":"b","status":"listed","testcases":{{{}}}}}}}}}"#,
            cases.join(",")
        )
    };
    assert_eq!(
        filter_after(&runs, &listing(&["x", "y"]), "--poor"),
        "(binary_id(=b) & test(=y))\n"
    );
    // A test that no run names with its suite still goes by its name alone.
    let unnamed = [(vec![("", "x", false, "0.01")], false)];
    assert_eq!(
        filter_after(&unnamed, &listing(&["x"]), "--poor"),
        "test(=x)\n"
    );
}

#[test]
fn the_inventory_can_come_from_stdin() {
    let mut p = Project::new();
    p.run(&[]);
    let inventory = std::fs::read(p.inventory()).unwrap();
    greenshift()
        .arg("nextest-filter")
        .arg("--db")
        .arg(&p.db)
        .args(["--inventory", "-", "--poor"])
        .write_stdin(inventory)
        .assert()
        .success()
        .stdout("none()\n");
}

/// A `--inventory` file listing no binaries, in `dir`.
fn empty_inventory(dir: &Path) -> PathBuf {
    let file = dir.join("inventory.json");
    std::fs::write(&file, r#"{"rust-build-meta":{},"rust-binaries":{}}"#).unwrap();
    file
}

#[test]
fn an_inventory_is_required_and_must_be_a_nextest_listing() {
    let dir = tempfile::tempdir().unwrap();
    greenshift()
        .args(["nextest-filter", "--poor"])
        .assert()
        .code(2)
        .stdout("")
        .stderr(predicates::str::contains("--inventory"));
    let bad = dir.path().join("bad.json");
    std::fs::write(&bad, "[]").unwrap();
    greenshift()
        .arg("nextest-filter")
        .arg("--inventory")
        .arg(&bad)
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains("not cargo nextest list JSON"));
    greenshift()
        .arg("nextest-filter")
        .arg("--inventory")
        .arg(dir.path().join("missing.json"))
        .assert()
        .code(1)
        .stdout("");
}

#[test]
fn rich_and_poor_are_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    greenshift()
        .args(["nextest-filter", "--rich", "--poor"])
        .arg("--inventory")
        .arg(empty_inventory(dir.path()))
        .assert()
        .failure()
        .code(2)
        .stdout("")
        .stderr(predicates::str::contains("cannot be used with"));
}

#[test]
fn no_history_matches_every_test_as_rich() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("missing.sqlite");
    for (class, expr) in [("--rich", "all()\n"), ("--poor", "none()\n")] {
        greenshift()
            .arg("nextest-filter")
            .arg("--db")
            .arg(&db)
            .arg("--inventory")
            .arg(empty_inventory(dir.path()))
            .arg(class)
            .assert()
            .success()
            .stdout(expr)
            .stderr("no history: run the full suite\n");
    }
    assert!(!Path::new(&db).exists());
}

/// A store that cannot be used is an error, not a fallback: nothing is
/// printed, so no filterset runs the tests unselected.
#[test]
fn a_file_that_is_not_a_store_is_an_error() {
    use predicates::prelude::*;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("notes.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE notes (body TEXT);")
        .unwrap();
    drop(conn);
    for class in ["--rich", "--poor"] {
        greenshift()
            .arg("nextest-filter")
            .arg("--db")
            .arg(&db)
            .arg("--inventory")
            .arg(empty_inventory(dir.path()))
            .args(["--source", "nextest", class])
            .assert()
            .code(1)
            .stdout("")
            .stderr(
                predicates::str::starts_with("greenshift: error: ")
                    .and(predicates::str::contains("not a greenshift history store"))
                    .and(predicates::str::contains("warning").not()),
            );
    }
}

#[test]
fn a_fresh_project_runs_everything() {
    let p = Project::new();
    // No store yet.
    let everything = set(&[
        tests("odd", ODD),
        tests("odd", &[FRESH_TEST]),
        tests("plain", PLAIN),
    ]);
    assert_eq!(p.filter(&["--rich"]), "all()");
    assert_eq!(p.list(&p.filter(&[])), everything);
    assert_eq!(p.filter(&["--poor"]), "none()");
}

/// A store with runs, but none from the `--source` chosen: most likely a
/// mistyped source. stderr names it as a warning, not the "no history" of
/// a fresh store, and every test is rich, as with no history, so the
/// tests still run.
#[test]
fn a_store_with_runs_but_none_from_the_source_is_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    let report = dir.path().join("report.xml");
    std::fs::write(
        &report,
        r#"<testsuite name="gears"><testcase name="turns"/></testsuite>"#,
    )
    .unwrap();
    // Distinct commits, so the same report counts as two runs.
    for (commit, source) in [("aaaaaaa", "nextest"), ("bbbbbbb", "junit")] {
        greenshift()
            .arg("ingest")
            .arg("--db")
            .arg(&db)
            .args(["--commit", commit, "--source", source])
            .arg(&report)
            .assert()
            .success();
    }
    let filter = |args: &[&str]| {
        greenshift()
            .arg("nextest-filter")
            .arg("--db")
            .arg(&db)
            .arg("--inventory")
            .arg(empty_inventory(dir.path()))
            .args(args)
            .assert()
    };
    for (class, expr) in [("--rich", "all()\n"), ("--poor", "none()\n")] {
        filter(&["--source", "nxtest", class])
            .code(0)
            .stdout(expr)
            .stderr(format!(
                "greenshift: warning: history store {} has 2 runs but none from source \"nxtest\"; \
                 it has runs from \"junit\", \"nextest\"\n",
                db.display()
            ));
    }
    // One chosen source in the store is enough.
    filter(&["--source", "nxtest", "--source", "nextest", "--rich"])
        .success()
        .stdout("all()\n");
    // Runs from the source, none of them full, are no history yet.
    greenshift()
        .arg("ingest")
        .arg("--db")
        .arg(&db)
        .args(["--commit", "ccccccc", "--source", "half", "--partial"])
        .arg(&report)
        .assert()
        .success();
    filter(&["--source", "half", "--rich"])
        .success()
        .stdout("all()\n")
        .stderr("no history: run the full suite\n");
}

#[test]
fn a_failure_in_one_two_pass_run_is_rich_in_the_next() {
    let mut p = Project::new();
    let everything = set(&[
        tests("odd", ODD),
        tests("odd", &[FRESH_TEST]),
        tests("plain", PLAIN),
    ]);
    let ran = set(&[tests("odd", ODD), tests("plain", PLAIN)]);
    // With fewer than 3 runs on record every test is new, so the poor pass
    // is empty and every test runs in the rich one. The first run fails
    // the test nextest runs first there (one at a time, by binary and
    // then name), so a rich pass that stopped at it would be cut short.
    let first = ("odd", " leading and trailing ");
    let owned = |(binary, name): (&str, &str)| (binary.to_owned(), name.to_owned());
    assert_eq!(ran.first(), Some(&owned(first)), "runs first");
    for fail in [&[first][..], &[], &[]] {
        let passes = Passes {
            poor: "none()".to_owned(),
            rich: "all()".to_owned(),
        };
        assert_eq!(p.run_passes(fail), passes);
    }

    // Three runs, one failing `first`: it is rich, and every other test on
    // record is poor. One of those fails in this run's poor pass, with
    // tests run after it there, so a poor pass that stopped at it would be
    // cut short too.
    let failing = ("odd", "uni::ünï ✓");
    let passes = p.run_passes(&[failing]);
    let mut poor = ran.clone();
    poor.remove(&owned(first));
    let mut rich = set(&[tests("odd", &[FRESH_TEST]), vec![owned(first)]]);
    assert_eq!(p.list(&passes.poor), poor, "{passes:?}");
    assert_eq!(p.list(&passes.rich), rich, "{passes:?}");

    // The next run reads that failure back: the test that failed is rich
    // now, and the two passes still split every test between them.
    let passes = p.run_passes(&[]);
    poor.remove(&owned(failing));
    rich.insert(owned(failing));
    assert_eq!(p.list(&passes.poor), poor, "{passes:?}");
    assert_eq!(p.list(&passes.rich), rich, "{passes:?}");
    assert!(poor.is_disjoint(&rich));
    assert_eq!(&poor | &rich, everything);

    // Both of that run's passes ran tests, and their JUnit went into the
    // store as one run holding the results of both, not a run per pass.
    let runs = p.stored_runs();
    assert_eq!(runs.len(), 5, "a run per run_passes: {runs:?}");
    assert_eq!(runs[4], ran, "the last run holds both passes' results");
}

#[test]
fn check_partition_names_tests_in_both_passes_or_neither() {
    let p = Project::new();
    // A listing writes Cargo.lock, which the script's --locked needs.
    p.inventory();
    let check = |poor: &str, rich: &str| {
        let out = p.check_partition(poor, rich);
        let stdout = String::from_utf8(out.stdout).unwrap();
        let stderr = String::from_utf8(out.stderr).unwrap();
        (out.status.code(), stdout, stderr)
    };
    let counts = |poor: usize, rich: usize| format!("tests: 10 in all, {poor} poor, {rich} rich\n");

    let (code, stdout, stderr) = check("binary(plain)", "not binary(plain)");
    assert_eq!(
        (code, stdout.as_str()),
        (Some(0), &*counts(2, 8)),
        "{stderr}"
    );
    assert!(!stderr.contains("error"), "{stderr}");

    let (code, stdout, stderr) = check("binary(plain)", "all()");
    assert_eq!(
        (code, stdout.as_str()),
        (Some(1), &*counts(2, 10)),
        "{stderr}"
    );
    assert!(!stderr.contains("neither"), "{stderr}");
    assert!(
        stderr.ends_with(
            "error: tests in both passes:\n\
             odd-names::plain plain::fast\n\
             odd-names::plain shared::same\n"
        ),
        "{stderr}"
    );

    let (code, stdout, stderr) = check("none()", "binary(odd) and not test(=shared::same)");
    assert_eq!(
        (code, stdout.as_str()),
        (Some(1), &*counts(0, 7)),
        "{stderr}"
    );
    assert!(!stderr.contains("both"), "{stderr}");
    assert!(
        stderr.ends_with(
            "error: tests in neither pass:\n\
             odd-names::odd shared::same\n\
             odd-names::plain plain::fast\n\
             odd-names::plain shared::same\n"
        ),
        "{stderr}"
    );
}
