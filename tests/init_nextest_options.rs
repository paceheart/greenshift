//! The workflow options `greenshift init nextest` shares with `init lein`
//! (`--setup`, `--test-args-file`, `--timeout-minutes`,
//! `--default-branch` and `--branches`), its triggers, which are lein's,
//! and its own `--nextest-version`, on scratch repositories, on both
//! forges. Needs bash and mikefarah's yq v4, as the other workflow tests
//! do.
//!
//! With every option at once, the workflows are compared with
//! `tests/golden/init-nextest-github-every-option.yml` and
//! `tests/golden/init-nextest-forgejo-every-option.yml`; after a
//! deliberate change to a template, rewrite them with
//! `GREENSHIFT_BLESS=1 cargo nextest run --test init_nextest_options` and
//! review the diff.

use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::{json, Value};

#[path = "common/test_step.rs"]
mod test_step;
use test_step::{assert_runs_its_group, run_test_step, TEST_JOBS};

const RELEASE: &str = "v0.15.0";
const SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// Each forge, as `--ci` names it, with where its workflow goes.
const FORGES: [(&str, &str); 2] = [
    ("github", ".github/workflows/greenshift.yml"),
    ("forgejo", ".forgejo/workflows/greenshift.yml"),
];

/// `greenshift init nextest --ci <forge>` in `dir` with the test pin and
/// `args`.
fn init(dir: &Path, forge: &str, args: &[&str]) -> Command {
    let mut cmd = Command::cargo_bin("greenshift").expect("binary builds");
    cmd.current_dir(dir)
        .args(["init", "nextest", "--ci", forge, "--release", RELEASE])
        .args(["--sha256", SHA256])
        .args(args);
    cmd
}

/// The YAML file at `path`, as JSON.
fn yaml(path: &Path) -> Value {
    let out = std::process::Command::new("yq")
        .args(["-o=json", "."])
        .arg(path)
        .output()
        .expect("mikefarah yq installed as for cache_guard tests");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// What `init nextest` writes for each forge with `args`, in a scratch
/// repository `repo` makes: the workflow as JSON, its text, and stdout.
fn written(args: &[&str], repo: impl Fn() -> tempfile::TempDir) -> Vec<(Value, String, String)> {
    FORGES
        .iter()
        .map(|(forge, path)| {
            let dir = repo();
            let out = init(dir.path(), forge, args).assert().success();
            let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
            let path = dir.path().join(path);
            (yaml(&path), std::fs::read_to_string(&path).unwrap(), stdout)
        })
        .collect()
}

fn scratch() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn step_names(workflow: &Value, job: &str) -> Vec<String> {
    workflow["jobs"][job]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|step| step["name"].as_str().map(str::to_owned))
        .collect()
}

fn step<'w>(workflow: &'w Value, job: &str, name: &str) -> &'w Value {
    workflow["jobs"][job]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == name)
        .unwrap_or_else(|| panic!("{job} has no step {name:?}"))
}

/// The header: the comment lines the file begins with, as one line.
fn header(text: &str) -> String {
    text.lines()
        .take_while(|line| line.starts_with('#'))
        .map(|line| line.trim_start_matches('#').trim())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn it_runs_on_pushes_to_the_default_branch_and_by_hand_not_on_pull_requests() {
    for (workflow, text, stdout) in written(&[], scratch) {
        assert_eq!(workflow["on"]["push"]["branches"], json!(["main"]));
        assert!(workflow["on"]["pull_request"].is_null(), "{text}");
        assert!(
            workflow["on"]
                .as_object()
                .unwrap()
                .contains_key("workflow_dispatch"),
            "{text}"
        );
        assert!(
            header(&text).contains("It runs on pushes to main (taken for the default branch"),
            "{text}"
        );
        assert!(
            stdout.contains("greenshift: default branch: main (guessed)"),
            "{stdout}"
        );
        // Nothing given that the header would have init asked for again.
        assert!(!text.contains("Give it the same"), "{text}");
    }
}

#[test]
fn a_test_workflows_push_filter_is_copied_as_for_lein() {
    let repo = || {
        let dir = scratch();
        for forge_dir in [".github", ".forgejo"] {
            let workflows = dir.path().join(forge_dir).join("workflows");
            std::fs::create_dir_all(&workflows).unwrap();
            std::fs::write(
                workflows.join("test.yml"),
                "on:\n  push:\n    branches: [main, release-next]\njobs: {}\n",
            )
            .unwrap();
        }
        dir
    };
    for (workflow, text, _) in written(&[], repo) {
        assert_eq!(
            workflow["on"]["push"]["branches"],
            json!(["main", "release-next"]),
            "{text}"
        );
    }
}

#[test]
fn default_branch_and_branches_set_the_pushed_branches_and_are_asked_for_again() {
    let args = ["--default-branch", "trunk", "--branches", "develop"];
    for (workflow, text, stdout) in written(&args, scratch) {
        assert_eq!(
            workflow["on"]["push"]["branches"],
            json!(["develop", "trunk"]),
            "{text}"
        );
        assert!(
            stdout.contains("greenshift: default branch: trunk (from --default-branch)"),
            "{stdout}"
        );
        let header = header(&text);
        assert!(
            header.contains(
                "Give it the same --default-branch and --branches too, or the new workflow \
                 goes without them."
            ),
            "{header}"
        );
        assert!(
            header.contains(
                "It runs on pushes to develop and trunk (from --branches, and added trunk"
            ),
            "{header}"
        );
    }
}

#[test]
fn a_branch_name_with_filter_syntax_is_a_usage_error_and_nothing_is_written() {
    for (forge, _) in FORGES {
        for flag in ["--default-branch", "--branches"] {
            let dir = scratch();
            init(dir.path(), forge, &[flag, "release-*"])
                .assert()
                .code(2)
                .stderr(predicate::str::contains(
                    "would not match that branch alone",
                ));
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }
}

#[test]
fn each_test_job_stops_after_timeout_minutes_and_rich_runs_one_at_a_time_a_branch() {
    for (args, minutes) in [(&[][..], 120), (&["--timeout-minutes", "45"][..], 45)] {
        for (workflow, text, _) in written(args, scratch) {
            for job in TEST_JOBS {
                assert_eq!(workflow["jobs"][job]["timeout-minutes"], minutes, "{text}");
            }
            assert_eq!(
                workflow["jobs"]["rich"]["concurrency"]["group"],
                "greenshift-test-${{ github.ref }}"
            );
            assert!(
                header(&text).contains(&format!(
                    "The rich and poor jobs each stop after {minutes} minutes (--timeout-minutes)."
                )),
                "{text}"
            );
            assert_eq!(
                text.contains("Give it the same --timeout-minutes too"),
                !args.is_empty(),
                "{text}"
            );
        }
    }
    for (forge, _) in FORGES {
        init(scratch().path(), forge, &["--timeout-minutes", "0"])
            .assert()
            .code(2);
    }
}

/// A setup step that gives the later steps job environment, as one that
/// limits cargo's build jobs would.
const SETUP: &str =
    "echo CARGO_BUILD_JOBS=2 >> \"$GITHUB_ENV\"\necho CARGO_INCREMENTAL=0 >> \"$GITHUB_ENV\"";

#[test]
fn setup_runs_in_the_root_after_installing_nextest_and_before_the_tests() {
    let without = written(&[], scratch);
    let with = written(&["--setup", SETUP], scratch);
    for ((workflow, text, _), (without, _, _)) in with.iter().zip(&without) {
        for job in TEST_JOBS {
            let names = step_names(workflow, job);
            let at = |name: &str| names.iter().position(|n| n == name).unwrap();
            let setup = at("Set up the project");
            assert!(at("Install cargo-nextest") < setup, "{names:?}");
            assert!(setup < at("Run tests and export data"), "{names:?}");
            // One step more, and nothing else changed.
            let mut names_without = step_names(without, job);
            names_without.insert(setup, "Set up the project".to_owned());
            assert_eq!(names, names_without);
            let step = step(workflow, job, "Set up the project");
            assert_eq!(step["run"], format!("{SETUP}\n"));
            assert_eq!(step["shell"], "bash");
            assert!(step["working-directory"].is_null());
        }
        assert_eq!(
            step_names(workflow, "publish"),
            step_names(without, "publish")
        );
        assert!(
            text.contains("# Give it the same --setup too, or the new workflow goes without it.\n"),
            "{text}"
        );
    }
}

#[test]
fn the_setup_command_reaches_the_workflow_as_given() {
    let command = "set -x\n# 'quotes' and \"more\"\n\techo @RELEASE@ @NEXTEST@ ${{ 1 }}";
    for (workflow, text, _) in written(&["--setup", &format!("\n  {command}  \n")], scratch) {
        for job in TEST_JOBS {
            assert_eq!(
                step(&workflow, job, "Set up the project")["run"],
                format!("{command}\n")
            );
        }
        // The command's own `@RELEASE@` is its own, not a placeholder.
        assert_eq!(text.matches(RELEASE).count(), 1, "{text}");
    }
}

#[test]
fn a_bad_setup_or_test_args_file_is_a_usage_error_and_nothing_is_written() {
    for (forge, _) in FORGES {
        for (flag, bad, why) in [
            ("--setup", " \n", "not an empty one"),
            ("--setup", "make\r\nall", "no carriage returns"),
            ("--test-args-file", "../args", "no `..` parts"),
            ("--test-args-file", "ci/", "not a directory"),
            ("--test-args-file", "", "relative to the repository root"),
            ("--test-args-file", "/args", "not an absolute path"),
        ] {
            let dir = scratch();
            // `init nextest` has no --project-dir: its refusals name the
            // repository root, not a project directory.
            init(dir.path(), forge, &[flag, bad])
                .assert()
                .code(2)
                .stderr(predicate::str::contains(why))
                .stderr(predicate::str::contains("project dir").not())
                .stderr(predicate::str::contains("--project-dir").not());
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }
}

/// The arguments `run nextest` was given after `--`, which it gives
/// `cargo nextest run`, checking that what comes before is
/// `job`'s own.
fn nextest_args(argv: &[String], job: &str) -> Vec<String> {
    let at = argv
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or_else(|| panic!("no -- in {argv:?}"));
    assert_runs_its_group(argv, "nextest", job);
    assert_eq!(argv[at - 2..at], ["--commit".to_owned(), "f".repeat(40)]);
    argv[at + 1..].to_vec()
}

#[test]
fn without_test_args_file_cargo_nextest_run_gets_only_no_fail_fast() {
    for (workflow, text, _) in written(&[], scratch) {
        for job in TEST_JOBS {
            let ran = run_test_step(&workflow, job, &[]);
            assert!(ran.ok, "{job}: {}", ran.stdout);
            assert_eq!(nextest_args(&ran.argv.unwrap(), job), ["--no-fail-fast"]);
        }
        assert!(
            header(&text).contains(
                "greenshift runs the Rust tests (`cargo nextest run`'s default \
                 selection), those most likely to fail first"
            ),
            "{text}"
        );
    }
}

#[test]
fn test_args_file_passes_each_line_to_cargo_nextest_run_after_no_fail_fast() {
    for (workflow, text, _) in written(&["--test-args-file", "ci/nextest-args"], scratch) {
        for job in TEST_JOBS {
            let lines = ["--workspace", "--locked", "--features", "fake-clock"];
            let ran = run_test_step(
                &workflow,
                job,
                &[(
                    "ci/nextest-args",
                    b"--workspace\n--locked\n\n--features\nfake-clock\n",
                )],
            );
            assert!(ran.ok, "{}", ran.stdout);
            let argv = nextest_args(&ran.argv.unwrap(), job);
            assert_eq!(argv[0], "--no-fail-fast");
            assert_eq!(argv[1..], lines);
            // Nothing in a line is the shell's: each is one literal argument.
            let literal = ["$(touch x) `touch y`", "*", "-E 'test(=a b)'"];
            let ran = run_test_step(
                &workflow,
                job,
                &[("ci/nextest-args", literal.join("\n").as_bytes())],
            );
            assert!(ran.ok, "{}", ran.stdout);
            assert_eq!(nextest_args(&ran.argv.unwrap(), job)[1..], literal);
            for made in ["x", "y"] {
                assert!(!ran.project.join(made).exists(), "{made}");
            }
            for (files, why) in [
                (&[][..], "is missing"),
                (
                    &[("ci/nextest-args", &b"\n \n"[..])][..],
                    "has no arguments",
                ),
                (&[("ci/nextest-args", &b"a\r\n"[..])][..], "carriage return"),
            ] {
                let ran = run_test_step(&workflow, job, files);
                assert!(!ran.ok, "{files:?}: {}", ran.stdout);
                assert!(ran.argv.is_none(), "greenshift ran: {files:?}");
                assert!(
                    ran.stdout
                        .contains("::error::ci/nextest-args (from --test-args-file)"),
                    "{}",
                    ran.stdout
                );
                assert!(ran.stdout.contains(why), "{}", ran.stdout);
            }
        }
        let header = header(&text);
        assert!(
            header.contains(
                "greenshift runs the Rust tests (those `cargo nextest run` \
                 selects with the arguments in ci/nextest-args, one per line, from \
                 --test-args-file)"
            ),
            "{header}"
        );
        assert!(
            header.contains("Give it the same --test-args-file too"),
            "{header}"
        );
        assert!(
            text.contains(
                "leave out --test-args-file to run cargo nextest run's default selection"
            ),
            "{text}"
        );
    }
}

#[test]
fn nextest_version_names_the_cargo_nextest_installed() {
    for (args, version) in [
        (&[][..], "0.9.143"),
        (&["--nextest-version", "0.9.100"][..], "0.9.100"),
    ] {
        for (workflow, _, _) in written(args, scratch) {
            for job in TEST_JOBS {
                assert_eq!(
                    step(&workflow, job, "Install cargo-nextest")["run"],
                    format!("cargo install --locked cargo-nextest --version {version}")
                );
            }
        }
    }
    for (forge, _) in FORGES {
        for bad in ["", "0.9", "v0.9.100", "0.9.100 --force", "0.9.x", "0.09.1"] {
            init(scratch().path(), forge, &["--nextest-version", bad])
                .assert()
                .code(2)
                .stderr(predicate::str::contains("--nextest-version"));
        }
    }
}

#[test]
fn every_workflow_option_writes_the_golden_workflows() {
    let args = [
        "--runs-on",
        "self-hosted-x64",
        "--nextest-version",
        "0.9.100",
        "--setup",
        SETUP,
        "--test-args-file",
        "ci/nextest-args",
        "--timeout-minutes",
        "45",
        "--default-branch",
        "trunk",
        "--branches",
        "develop",
        "--branches",
        "trunk",
    ];
    for ((_, text, _), golden) in written(&args, scratch).iter().zip([
        "init-nextest-github-every-option.yml",
        "init-nextest-forgejo-every-option.yml",
    ]) {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(golden);
        if std::env::var_os("GREENSHIFT_BLESS").is_some() {
            std::fs::write(&path, text).unwrap();
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("{}: {err}", path.display()));
        assert!(
            *text == expected,
            "differs from {}; rerun with GREENSHIFT_BLESS=1 if meant\n{text}",
            path.display()
        );
    }
}
