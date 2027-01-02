//! The rich and poor jobs `greenshift init nextest` and `init lein --ci`
//! write, on both forges: when each job runs, what one hands the next, what
//! the publisher takes, what `init` says to require, and the one job
//! `--single-job` writes instead. Needs bash, git and mikefarah's yq v4.
//!
//! The one job is compared with `tests/golden/init-*-single-job.yml`; after a
//! deliberate change to a template, rewrite them with
//! `GREENSHIFT_BLESS=1 cargo nextest run --test init_two_jobs` and review the
//! diff.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::{json, Value};

const RELEASE: &str = "v0.15.0";
const SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

const BACKENDS: [&str; 2] = ["nextest", "lein"];
const FORGES: [&str; 2] = ["github", "forgejo"];

const TEST_STEP: &str = "Run tests and export data";

/// A scratch repository `init <backend>` can set up.
fn repository(backend: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    if backend == "lein" {
        std::fs::write(
            dir.path().join("project.clj"),
            "(defproject sprockets \"0.0.0\")\n",
        )
        .unwrap();
    }
    dir
}

/// `greenshift init <backend> --ci <forge>` in `dir`, pinned to `release`,
/// with `args`.
fn init(dir: &Path, backend: &str, forge: &str, release: &str, args: &[&str]) -> Command {
    let mut cmd = Command::cargo_bin("greenshift").expect("binary builds");
    cmd.current_dir(dir)
        .args(["init", backend, "--ci", forge, "--release", release])
        .args(["--sha256", SHA256])
        .args(args);
    cmd
}

/// Where the workflow for `forge` is in the repository `dir`.
fn workflow_path(dir: &Path, forge: &str) -> PathBuf {
    dir.join(format!(".{forge}/workflows/greenshift.yml"))
}

/// What `init` wrote.
struct Written {
    /// The backend and forge, to name in a failure.
    of: String,
    backend: &'static str,
    forge: &'static str,
    workflow: Value,
    text: String,
    stdout: String,
}

/// What `init` writes with `args` for each backend on each forge.
fn written(args: &[&str]) -> Vec<Written> {
    let mut all = Vec::new();
    for backend in BACKENDS {
        for forge in FORGES {
            let dir = repository(backend);
            let out = init(dir.path(), backend, forge, RELEASE, args)
                .assert()
                .success();
            let path = workflow_path(dir.path(), forge);
            all.push(Written {
                of: format!("{backend} {forge}"),
                backend,
                forge,
                workflow: yaml(&path),
                text: std::fs::read_to_string(&path).unwrap(),
                stdout: String::from_utf8(out.get_output().stdout.clone()).unwrap(),
            });
        }
    }
    all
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

/// The names of the jobs of `workflow`, sorted.
fn jobs(workflow: &Value) -> Vec<&str> {
    let mut jobs: Vec<&str> = workflow["jobs"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    jobs.sort();
    jobs
}

fn step<'w>(workflow: &'w Value, job: &str, name: &str) -> &'w Value {
    workflow["jobs"][job]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == name)
        .unwrap_or_else(|| panic!("{job} has no step {name:?}"))
}

/// Whether the `if` of a job or step holds when each of `facts`, a term of
/// it, is as given. A term it has beside them fails the test.
fn holds(condition: &Value, facts: &[(&str, bool)]) -> bool {
    let condition = condition.as_str().expect("an `if`");
    let mut terms = condition
        .strip_prefix("${{")
        .and_then(|rest| rest.strip_suffix("}}"))
        .unwrap()
        .to_owned();
    for (term, is) in facts {
        terms = terms.replace(term, if *is { "1" } else { "0" });
    }
    assert!(
        terms.chars().all(|c| "01&|()! ".contains(c)),
        "a term of {condition} is not in {facts:?}: {terms}"
    );
    std::process::Command::new("bash")
        .args(["-c", &format!("(( {terms} ))")])
        .status()
        .unwrap()
        .success()
}

/// Whether `job` runs in a run of a push to a branch, once the rich job
/// ended as `rich` says, in a run that was `cancelled` or not.
fn runs_after(workflow: &Value, job: &str, rich: &str, cancelled: bool) -> bool {
    holds(
        &workflow["jobs"][job]["if"],
        &[
            ("always()", true),
            ("cancelled()", cancelled),
            ("needs.rich.result == 'success'", rich == "success"),
            ("needs.rich.result == 'failure'", rich == "failure"),
            ("github.event_name == 'push'", true),
            ("startsWith(github.ref, 'refs/heads/')", true),
        ],
    )
}

#[test]
fn the_poor_job_runs_once_rich_has_passed_or_failed_and_not_when_it_was_cancelled() {
    for Written { of, workflow, .. } in written(&[]) {
        assert_eq!(jobs(&workflow), ["poor", "publish", "rich"], "{of}");
        assert!(workflow["jobs"]["rich"]["needs"].is_null(), "{of}");
        assert_eq!(workflow["jobs"]["poor"]["needs"], "rich", "{of}");
        for (rich, runs) in [
            ("success", true),
            ("failure", true),
            ("cancelled", false),
            ("skipped", false),
        ] {
            assert_eq!(
                runs_after(&workflow, "poor", rich, false),
                runs,
                "{of}: {rich}"
            );
        }
    }
}

#[test]
fn the_poor_job_takes_the_split_the_rich_job_hands_on_and_reads_no_history() {
    for Written {
        of,
        backend,
        workflow,
        ..
    } in written(&[])
    {
        let given = step(&workflow, "rich", "Upload the split for the poor job");
        let taken = step(&workflow, "poor", "Download the split");
        for key in ["name", "path"] {
            assert_eq!(given["with"][key], taken["with"][key], "{of}: {key}");
        }
        // With no split there is nothing to run: the job fails.
        assert!(taken["continue-on-error"].is_null(), "{of}");
        let path = given["with"]["path"].as_str().unwrap();
        let rich = step(&workflow, "rich", TEST_STEP)["run"].as_str().unwrap();
        assert!(
            rich.contains(&format!(" --rich-to {path} ")),
            "{of}: {rich}"
        );
        let poor = step(&workflow, "poor", TEST_STEP);
        let run = poor["run"].as_str().unwrap();
        assert!(
            run.contains(&format!("run {backend} --poor-from {path} ")),
            "{of}: {run}"
        );
        assert!(!run.contains("--history-remote"), "{of}: {run}");
        assert!(poor["env"].is_null(), "{of}: no history token");
    }
}

#[test]
fn the_poor_job_outlives_its_branch_and_later_pushes() {
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&[])
    {
        let poor = &workflow["jobs"]["poor"];
        // The tested commit, whether or not its branch is still there.
        let checkout = poor["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|step| step["uses"].as_str().unwrap_or("").contains("/checkout@"))
            .unwrap();
        assert_eq!(checkout["with"]["ref"], "${{ github.sha }}", "{of}");
        let run = step(&workflow, "poor", TEST_STEP)["run"].as_str().unwrap();
        assert!(run.contains("--commit \"$GITHUB_SHA\""), "{of}: {run}");
        // No group a later push could cancel it in.
        assert!(poor["concurrency"].is_null(), "{of}");
        // Forgejo cancels a branch's earlier run on a push unless the
        // workflow says not to.
        let whole = if forge == "forgejo" {
            json!({ "cancel-in-progress": false })
        } else {
            Value::Null
        };
        assert_eq!(workflow["concurrency"], whole, "{of}");
    }
}

#[test]
fn the_publish_job_runs_when_poor_was_cancelled_but_not_when_rich_was() {
    for Written { of, workflow, .. } in written(&[]) {
        assert_eq!(
            workflow["jobs"]["publish"]["needs"],
            json!(["rich", "poor"]),
            "{of}"
        );
        for cancelled in [false, true] {
            for (rich, runs) in [
                ("success", true),
                ("failure", true),
                ("cancelled", false),
                ("skipped", false),
            ] {
                assert_eq!(
                    runs_after(&workflow, "publish", rich, cancelled),
                    runs,
                    "{of}: {rich}, cancelled={cancelled}"
                );
            }
        }
    }
}

/// The artifact the step of `job` that uploads its run names.
fn run_artifact<'w>(workflow: &'w Value, job: &str) -> &'w str {
    step(workflow, job, "Upload SQLite data only")["with"]["name"]
        .as_str()
        .unwrap()
}

/// The steps of a job that have run so far, for the next one's `if`.
#[derive(Default)]
struct Progress {
    failed: bool,
    /// What each `if` may name, and whether it holds.
    facts: Vec<(String, bool)>,
}

impl Progress {
    /// At the start of `job`: no step with an id has run.
    fn of(job: &Value) -> Progress {
        let mut progress = Progress::default();
        for step in job["steps"].as_array().unwrap() {
            if let Some(id) = step["id"].as_str() {
                progress.ended(id, "skipped", "");
            }
        }
        progress
    }

    /// Say how the step `id` ended, and what it wrote to `$GITHUB_OUTPUT`.
    fn ended(&mut self, id: &str, outcome: &str, output: &str) {
        let of = format!("steps.{id}.");
        self.facts.retain(|(fact, _)| !fact.starts_with(&of));
        for other in ["success", "failure"] {
            self.facts
                .push((format!("{of}outcome == '{other}'"), outcome == other));
        }
        let cleared = output.lines().any(|line| line == "cleared=true");
        self.facts
            .push((format!("{of}outputs.cleared == 'true'"), cleared));
        for key in ["run", "key"] {
            let set = output
                .lines()
                .any(|line| line.starts_with(&format!("{key}=")));
            self.facts.push((format!("{of}outputs.{key} == ''"), !set));
            self.facts.push((format!("{of}outputs.{key} != ''"), set));
        }
    }

    /// Whether `step` runs next: with no status function in its `if`, only
    /// while no step has failed the job.
    fn runs(&self, step: &Value) -> bool {
        let Some(condition) = step["if"].as_str() else {
            return !self.failed;
        };
        let mut facts = vec![
            ("failure()", self.failed),
            ("success()", !self.failed),
            ("cancelled()", false),
            ("always()", true),
        ];
        let asks = facts.iter().any(|(status, _)| condition.contains(status));
        facts.extend(self.facts.iter().map(|(fact, is)| (fact.as_str(), *is)));
        (asks || !self.failed) && holds(&step["if"], &facts)
    }
}

/// What a download of an artifact comes to.
#[derive(Clone, Copy, PartialEq)]
enum Download {
    Works,
    Fails,
    /// The server never answers: only a step timeout ends it, as a failure.
    Hangs,
}

/// An artifact of a run, by its name.
type Artifact<'a> = (&'a str, Download);

/// What the publish job did.
struct Published {
    /// The name of the artifact whose run it published, if it did.
    run: Option<String>,
    failed: bool,
    /// What its `run` steps printed.
    said: String,
    /// The names of the steps that ran.
    ran: Vec<String>,
}

/// Run the publish job with `artifacts` in the run, on a runner that still has
/// the data of an earlier one. Its downloads do what the pinned actions do: by
/// name, an artifact that is not there is an error; by pattern it is none, but
/// that on Forgejo a run with no artifact at all cannot be listed.
fn publish(workflow: &Value, forge: &str, artifacts: &[Artifact]) -> Published {
    let job = &workflow["jobs"]["publish"];
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data/publish.sqlite");
    std::fs::create_dir(data.parent().unwrap()).unwrap();
    std::fs::write(&data, "an earlier run").unwrap();
    let mut progress = Progress::of(job);
    let mut published = Published {
        run: None,
        failed: false,
        said: String::new(),
        ran: Vec::new(),
    };
    for step in job["steps"].as_array().unwrap() {
        if !progress.runs(step) {
            continue;
        }
        published
            .ran
            .push(step["name"].as_str().unwrap().to_owned());
        let (mut ok, mut output) = (true, String::new());
        let uses = step["uses"].as_str().unwrap_or("");
        if uses.contains("/download-artifact@") {
            let with = &step["with"];
            let by_name = with["name"].as_str();
            let wanted = by_name.or(with["pattern"].as_str()).unwrap();
            match artifacts.iter().find(|(name, _)| *name == wanted) {
                Some((name, Download::Works)) => {
                    let to = dir.path().join(with["path"].as_str().unwrap());
                    assert!(by_name.is_some() || with["merge-multiple"] == true);
                    std::fs::create_dir_all(&to).unwrap();
                    std::fs::write(to.join("publish.sqlite"), name).unwrap();
                }
                Some((_, Download::Fails)) => ok = false,
                Some((_, Download::Hangs)) => {
                    let minutes = step["timeout-minutes"].as_i64();
                    assert_eq!(minutes, Some(10), "{}: holds the job", step["name"]);
                    ok = false;
                }
                None => ok = by_name.is_none() && !(forge == "forgejo" && artifacts.is_empty()),
            }
        } else if step["id"] == "save" {
            published.run = Some(std::fs::read_to_string(&data).unwrap());
        } else if step["name"] != "Install pinned greenshift release" && uses.is_empty() {
            let to = dir.path().join("output");
            std::fs::write(&to, "").unwrap();
            let ran = std::process::Command::new("bash")
                .args(["--noprofile", "--norc", "-eo", "pipefail", "-c"])
                .arg(step["run"].as_str().unwrap())
                .current_dir(dir.path())
                .env("GITHUB_OUTPUT", &to)
                .output()
                .unwrap();
            ok = ran.status.success();
            published
                .said
                .push_str(&String::from_utf8(ran.stdout).unwrap());
            output = std::fs::read_to_string(&to).unwrap();
        }
        if let Some(id) = step["id"].as_str() {
            progress.ended(id, if ok { "success" } else { "failure" }, &output);
        }
        progress.failed |= !ok && step["continue-on-error"] != true;
    }
    published.failed = progress.failed;
    published
}

/// How a job that runs tests goes wrong.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    /// The checkout fails, so the tests never start.
    Checkout,
    /// An earlier job's output cannot be removed.
    Removal,
    /// greenshift ends before it writes anything.
    BeforeWriting,
    /// A test fails: greenshift writes what it should, and exits with 100.
    FailedTest,
}

/// What a job that runs tests did.
struct Tested {
    /// Each uploaded file: its artifact, its name and what it holds.
    uploaded: Vec<(String, String, String)>,
    /// The files of the split greenshift was given, if it was.
    split: Option<Vec<String>>,
}

/// The stand-in greenshift of [`run_tests`]. Like the real one, it refuses an
/// output path that is occupied.
const WRITER: &str = r#"#!/usr/bin/env bash
[[ $FAULT == BeforeWriting ]] && exit 2
while [[ $# -gt 0 ]]; do
  case $1 in
    --history-artifact) [[ ! -e $2 ]] || exit 2; echo new > "$2" ;;
    --rich-to) [[ -z $(ls -A "$2" 2>/dev/null) ]] || exit 2
      mkdir -p "$2"; echo new > "$2/plan.json" ;;
    --poor-from) ls "$2" > "$SPLIT" ;;
  esac
  shift
done
exit 100
"#;

/// Write `text` to `path` as a program.
#[cfg(unix)]
fn program(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// The files of `dir`, by name, with what they hold, in order.
#[cfg(unix)]
fn files(dir: &Path) -> Vec<(String, String)> {
    let mut files: Vec<(String, String)> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let text = std::fs::read_to_string(entry.path()).unwrap();
            (entry.file_name().into_string().unwrap(), text)
        })
        .collect();
    files.sort();
    files
}

/// Run `job` with `fault`, on a runner that still has an earlier job's run and
/// split: its steps in their order, each when its `if` holds, the scripts that
/// touch those files in bash.
#[cfg(unix)]
fn run_tests(workflow: &Value, job: &str, fault: Fault) -> Tested {
    let job = &workflow["jobs"][job];
    let dir = tempfile::tempdir().unwrap();
    let at = |name: &str| dir.path().join(name);
    for name in ["bin", "runner-temp", "work/.greenshift/handoff"] {
        std::fs::create_dir_all(at(name)).unwrap();
    }
    for name in ["publish.sqlite", "handoff/plan.json", "handoff/rich-9.xml"] {
        std::fs::write(at("work/.greenshift").join(name), "old\n").unwrap();
    }
    program(&at("runner-temp/greenshift"), WRITER);
    if fault == Fault::Removal {
        program(&at("bin/rm"), "#!/bin/sh\nexit 1\n");
    }
    let path = format!(
        "{}:{}",
        at("bin").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut progress = Progress::of(job);
    let mut uploaded = Vec::new();
    for step in job["steps"].as_array().unwrap() {
        if !progress.runs(step) {
            continue;
        }
        let (mut ok, mut output) = (true, String::new());
        let uses = step["uses"].as_str().unwrap_or("");
        let name = step["name"].as_str().unwrap_or("");
        let with = |key: &str| step["with"][key].as_str().unwrap();
        if uses.contains("/checkout@") {
            ok = fault != Fault::Checkout;
        } else if uses.contains("/upload-artifact@") {
            let from = at("work").join(with("path"));
            let found = if from.is_dir() {
                files(&from)
            } else if from.exists() {
                let text = std::fs::read_to_string(&from).unwrap();
                vec![(String::new(), text)]
            } else {
                Vec::new()
            };
            uploaded.extend(
                found
                    .into_iter()
                    .map(|(file, text)| (with("name").to_owned(), file, text.trim().to_owned())),
            );
        } else if uses.contains("/download-artifact@") {
            let to = at("work").join(with("path"));
            std::fs::create_dir_all(&to).unwrap();
            std::fs::write(to.join("plan.json"), "new\n").unwrap();
        } else if name == TEST_STEP || (name == "Clear an old split" && fault != Fault::Removal) {
            std::fs::write(at("output"), "").unwrap();
            let ran = std::process::Command::new("bash")
                .args(["--noprofile", "--norc", "-eo", "pipefail", "-c"])
                .arg(step["run"].as_str().unwrap())
                .current_dir(at("work"))
                .env("PATH", &path)
                .env("RUNNER_TEMP", at("runner-temp"))
                .env("GITHUB_WORKSPACE", at("work"))
                .env("GITHUB_OUTPUT", at("output"))
                .env("GITHUB_SHA", "f".repeat(40))
                .env("HISTORY_REMOTE", "https://forge.invalid/sprockets.git")
                .env("FAULT", format!("{fault:?}"))
                .env("SPLIT", at("split"))
                .output()
                .unwrap();
            ok = ran.status.success();
            output = std::fs::read_to_string(at("output")).unwrap();
        }
        if let Some(id) = step["id"].as_str() {
            progress.ended(id, if ok { "success" } else { "failure" }, &output);
        }
        progress.failed |= !ok && step["continue-on-error"] != true;
    }
    assert!(progress.failed, "{fault:?} fails the job");
    Tested {
        uploaded,
        split: std::fs::read_to_string(at("split"))
            .ok()
            .map(|names| names.lines().map(str::to_owned).collect()),
    }
}

/// Each workflow with each of its jobs that run tests, the one job of
/// `--single-job` too.
fn testing_jobs() -> Vec<(Written, &'static str)> {
    let two = ["rich", "poor"].into_iter().flat_map(|job| {
        written(&[])
            .into_iter()
            .map(move |workflow| (workflow, job))
    });
    let one = written(&["--single-job"])
        .into_iter()
        .map(|workflow| (workflow, "test"));
    two.chain(one).collect()
}

/// The artifacts `tested` uploaded, each of which can be downloaded.
fn artifacts(tested: &Tested) -> Vec<Artifact<'_>> {
    let mut names: Vec<&str> = tested.uploaded.iter().map(|(name, ..)| &**name).collect();
    names.dedup();
    names
        .into_iter()
        .map(|name| (name, Download::Works))
        .collect()
}

#[cfg(unix)]
#[test]
fn an_old_run_is_not_uploaded_when_the_checkout_fails_and_the_rich_run_is_published() {
    for (Written { of, workflow, .. }, job) in testing_jobs() {
        let tested = run_tests(&workflow, job, Fault::Checkout);
        assert!(tested.split.is_none(), "{of} {job}: no test ran");
        assert!(tested.uploaded.is_empty(), "{of} {job}");
    }
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&[])
    {
        let rich = run_tests(&workflow, "rich", Fault::FailedTest);
        let poor = run_tests(&workflow, "poor", Fault::Checkout);
        let there = [artifacts(&rich), artifacts(&poor)].concat();
        let published = publish(&workflow, forge, &there);
        let rich = run_artifact(&workflow, "rich");
        assert_published(&published, Some(rich), Some(PARTIAL), &of);
    }
}

#[cfg(unix)]
#[test]
fn an_old_run_is_not_uploaded_when_the_tests_start_and_fail_before_writing() {
    for (Written { of, workflow, .. }, job) in testing_jobs() {
        // Also when what is there cannot be removed.
        for fault in [Fault::BeforeWriting, Fault::Removal] {
            let tested = run_tests(&workflow, job, fault);
            assert!(tested.uploaded.is_empty(), "{of} {job}: {fault:?}");
        }
    }
}

#[cfg(unix)]
#[test]
fn a_failed_tests_own_run_is_uploaded_in_place_of_an_old_one() {
    for (Written { of, workflow, .. }, job) in testing_jobs() {
        let tested = run_tests(&workflow, job, Fault::FailedTest);
        let run = (
            run_artifact(&workflow, job).to_owned(),
            String::new(),
            "new".to_owned(),
        );
        assert!(
            tested.uploaded.contains(&run),
            "{of} {job}: {:?}",
            tested.uploaded
        );
        assert!(
            tested.uploaded.iter().all(|(.., text)| text == "new"),
            "{of} {job}: {:?}",
            tested.uploaded
        );
    }
}

#[cfg(unix)]
#[test]
fn an_old_split_is_never_handed_on_nor_mixed_with_the_one_downloaded() {
    for Written { of, workflow, .. } in written(&[]) {
        let split = step(&workflow, "rich", "Upload the split for the poor job");
        let split = split["with"]["name"].as_str().unwrap();
        for (fault, handed) in [
            (Fault::Checkout, &[][..]),
            (Fault::Removal, &[]),
            (Fault::BeforeWriting, &[]),
            (Fault::FailedTest, &[("plan.json", "new")]),
        ] {
            let rich = run_tests(&workflow, "rich", fault);
            let files: Vec<(&str, &str)> = rich
                .uploaded
                .iter()
                .filter(|(artifact, ..)| artifact == split)
                .map(|(_, file, text)| (&**file, &**text))
                .collect();
            assert_eq!(files, handed, "{of}: {fault:?}");
        }
        let poor = run_tests(&workflow, "poor", Fault::FailedTest);
        assert_eq!(poor.split.unwrap(), ["plan.json"], "{of}");
    }
}

const PARTIAL: &str =
    "::warning::⚠ The poor job uploaded no run; publishing the rich results alone";
const NONE: &str = "::warning::⚠ No history artifact available";
const UNREADABLE: &str = "::error::Artifacts could not be listed or read, so nothing was published";

/// Assert that `published` published the run of `run`, and failed or not, and
/// printed `said` of the three messages and neither other.
fn assert_published(published: &Published, run: Option<&str>, said: Option<&str>, of: &str) {
    assert_eq!(published.run.as_deref(), run, "{of}");
    assert_eq!(published.failed, said == Some(UNREADABLE), "{of}");
    for message in [PARTIAL, NONE, UNREADABLE] {
        assert_eq!(
            published.said.contains(message),
            said == Some(message),
            "{of}: {}",
            published.said
        );
    }
}

#[test]
fn a_poor_run_that_was_uploaded_and_can_be_read_is_the_one_published() {
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&[])
    {
        let (both, rich) = (
            run_artifact(&workflow, "poor"),
            run_artifact(&workflow, "rich"),
        );
        assert_ne!(both, rich, "{of}: a name can be uploaded once");
        for rich_download in [Download::Works, Download::Fails] {
            let artifacts = [
                ("greenshift-handoff", Download::Works),
                (rich, rich_download),
                (both, Download::Works),
            ];
            let published = publish(&workflow, forge, &artifacts);
            assert_published(&published, Some(both), None, &of);
        }
    }
}

#[test]
fn a_failed_poor_jobs_run_that_cannot_be_read_fails_the_publish_job_which_can_run_again() {
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&[])
    {
        // A poor job that failed a test uploads its run (the test above). No
        // `if` of a step asks how that job ended: `holds` refuses a term it is
        // not given, and is given none of `needs`.
        let (both, rich) = (
            run_artifact(&workflow, "poor"),
            run_artifact(&workflow, "rich"),
        );
        let handoff = ("greenshift-handoff", Download::Works);
        let first = publish(
            &workflow,
            forge,
            &[handoff, (rich, Download::Works), (both, Download::Fails)],
        );
        assert_published(&first, None, Some(UNREADABLE), &of);
        let again = publish(
            &workflow,
            forge,
            &[handoff, (rich, Download::Works), (both, Download::Works)],
        );
        assert_published(&again, Some(both), None, &of);
    }
}

#[test]
fn with_no_poor_run_uploaded_the_rich_run_is_published_alone_or_fails_when_it_cannot_be_read() {
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&[])
    {
        let rich = run_artifact(&workflow, "rich");
        let handoff = ("greenshift-handoff", Download::Works);
        let alone = publish(&workflow, forge, &[handoff, (rich, Download::Works)]);
        assert_published(&alone, Some(rich), Some(PARTIAL), &of);
        let unreadable = publish(&workflow, forge, &[handoff, (rich, Download::Fails)]);
        assert_published(&unreadable, None, Some(UNREADABLE), &of);
    }
}

#[test]
fn with_no_run_uploaded_the_publish_job_publishes_nothing_and_says_so() {
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&[])
    {
        let none = publish(&workflow, forge, &[("greenshift-handoff", Download::Works)]);
        assert_published(&none, None, Some(NONE), &of);
        // With no artifact at all, Forgejo's list is an error like any other.
        let said = if forge == "forgejo" { UNREADABLE } else { NONE };
        let none = publish(&workflow, forge, &[]);
        assert_published(&none, None, Some(said), &of);
    }
}

#[test]
fn a_download_that_is_never_answered_times_out_and_then_no_history_is_written() {
    let alone = "Download the rich tests' data alone";
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&[])
    {
        let (both, rich) = (
            run_artifact(&workflow, "poor"),
            run_artifact(&workflow, "rich"),
        );
        let handoff = ("greenshift-handoff", Download::Works);
        for (artifacts, fell_back) in [
            (
                &[handoff, (rich, Download::Works), (both, Download::Hangs)][..],
                false,
            ),
            (&[handoff, (rich, Download::Hangs)], true),
        ] {
            let published = publish(&workflow, forge, artifacts);
            assert_published(&published, None, Some(UNREADABLE), &of);
            let ran = |name: &str| published.ran.iter().any(|step| step == name);
            assert_eq!(ran(alone), fell_back, "{of}: {:?}", published.ran);
            assert!(!ran("Validate, merge and publish"), "{of}");
        }
    }
    for Written {
        of,
        forge,
        workflow,
        ..
    } in written(&["--single-job"])
    {
        let run = run_artifact(&workflow, "test");
        let published = publish(&workflow, forge, &[(run, Download::Hangs)]);
        assert_published(&published, None, Some(NONE), &of);
    }
}

/// The tests the stand-in cargo lists, and reports as run.
const TESTS: [&str; 2] = ["fits_a_cog", "turns"];

/// A machine on which each job's test step runs, with the real greenshift and
/// a `cargo` that lists [`TESTS`] and, run, reports every one of them. The
/// history remote is an empty repository.
#[cfg(unix)]
struct Machine {
    dir: tempfile::TempDir,
}

#[cfg(unix)]
impl Machine {
    /// One whose `cargo nextest run` reports `turns` failed, and fails, if
    /// `fails`.
    fn new(fails: bool) -> Machine {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for name in ["bin", "runner-temp", "rich", "poor"] {
            std::fs::create_dir(at(name)).unwrap();
        }
        for (repository, args) in [
            ("remote.git", &["init", "--quiet", "--bare"][..]),
            ("rich", &["init", "--quiet"]),
            ("poor", &["init", "--quiet"]),
        ] {
            let git = std::process::Command::new("git")
                .args(args)
                .arg(at(repository))
                .status()
                .unwrap();
            assert!(git.success());
        }
        for job in ["rich", "poor"] {
            std::fs::write(at(job).join(".gitignore"), ".greenshift/\n").unwrap();
        }
        std::os::unix::fs::symlink(
            assert_cmd::cargo::cargo_bin("greenshift"),
            at("runner-temp/greenshift"),
        )
        .unwrap();
        let testcases: serde_json::Map<String, Value> = TESTS
            .iter()
            .map(|name| {
                let case = json!({
                    "kind": "test", "ignored": false, "filter-match": {"status": "matches"}
                });
                (name.to_string(), case)
            })
            .collect();
        let listing = json!({
            "rust-build-meta": {"target-directory": "/t"},
            "test-count": TESTS.len(),
            "rust-suites": {"sprockets": {
                "package-name": "sprockets", "binary-id": "sprockets",
                "binary-name": "sprockets", "kind": "lib", "status": "listed",
                "testcases": testcases
            }}
        });
        std::fs::write(at("listing.json"), listing.to_string()).unwrap();
        let cases: String = TESTS
            .iter()
            .map(|name| {
                let failure = if fails && *name == "turns" {
                    "<failure type=\"test failure\">stuck</failure>"
                } else {
                    ""
                };
                format!(
                    "<testcase name=\"{name}\" classname=\"sprockets\" time=\"0.1\">{failure}\
                     </testcase>"
                )
            })
            .collect();
        std::fs::write(
            at("report.xml"),
            format!(
                "<testsuites name=\"nextest-run\"><testsuite name=\"sprockets\">{cases}\
                 </testsuite></testsuites>"
            ),
        )
        .unwrap();
        // `run` writes the report where the tool config file, `greenshift:PATH`,
        // says.
        let status = if fails { 100 } else { 0 };
        let root = dir.path().display();
        let cargo = at("bin/cargo");
        std::fs::write(
            &cargo,
            format!(
                "#!/usr/bin/env bash\n\
                 echo \"$2\" >> '{root}/calls'\n\
                 if [[ $2 == list ]]; then exec cat '{root}/listing.json'; fi\n\
                 junit=$(sed -n 's/^path = \"\\(.*\\)\"$/\\1/p' \"${{4#greenshift:}}\")\n\
                 cp '{root}/report.xml' \"$junit\"\n\
                 exit {status}\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
        Machine { dir }
    }

    /// Run the steps of `job` that touch its workspace, in their order, and
    /// give what the test step did.
    fn run(&self, workflow: &Value, job: &str) -> std::process::Output {
        let workspace = self.dir.path().join(job);
        let mut tested = None;
        for step in workflow["jobs"][job]["steps"].as_array().unwrap() {
            match step["name"].as_str().unwrap_or("") {
                "Restore fast copy" => {
                    let cache = workspace.join(step["with"]["path"].as_str().unwrap());
                    std::fs::create_dir_all(&cache).unwrap();
                    std::fs::write(cache.join("copy"), "").unwrap();
                }
                "Set up the project" => {
                    let setup = self.bash(step, job);
                    let said = String::from_utf8_lossy(&setup.stderr);
                    assert!(setup.status.success(), "{job}: {said}");
                }
                "Download the split" => self.hand_on(workflow, step),
                TEST_STEP => tested = Some(self.bash(step, job)),
                _ => {}
            }
        }
        tested.expect("a test step")
    }

    /// Run the script of `step` in the workspace of `job`, as the forge runs it.
    fn bash(&self, step: &Value, job: &str) -> std::process::Output {
        let at = |name: &str| self.dir.path().join(name);
        let path = format!(
            "{}:{}",
            at("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let mut cmd = std::process::Command::new("bash");
        for name in greenshift::cli::CI_REF_VARS {
            cmd.env_remove(name);
        }
        cmd.args(["--noprofile", "--norc", "-eo", "pipefail", "-c"])
            .arg(step["run"].as_str().unwrap())
            .current_dir(at(job))
            .env_remove("NEXTEST_PROFILE")
            .env("PATH", path)
            .env("RUNNER_TEMP", at("runner-temp"))
            .env("GITHUB_WORKSPACE", at(job))
            .env("GITHUB_SHA", "f".repeat(40))
            .env("GITHUB_OUTPUT", at("output"))
            .env("GITHUB_REF_NAME", "main")
            .env("HISTORY_REMOTE", at("remote.git"))
            .output()
            .unwrap()
    }

    /// Carry what the rich job's step uploads to where `taken`, the poor
    /// job's, downloads it.
    fn hand_on(&self, workflow: &Value, taken: &Value) {
        let given = step(workflow, "rich", "Upload the split for the poor job");
        let from = self
            .dir
            .path()
            .join("rich")
            .join(given["with"]["path"].as_str().unwrap());
        let to = self
            .dir
            .path()
            .join("poor")
            .join(taken["with"]["path"].as_str().unwrap());
        std::fs::create_dir_all(&to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }

    /// The runs in the data `job` uploads: each one's history id, whether it
    /// is partial, and how many results it has.
    fn uploaded(&self, workflow: &Value, job: &str) -> Vec<(String, bool, i64)> {
        let upload = step(workflow, job, "Upload SQLite data only");
        let path = upload["with"]["path"].as_str().unwrap();
        let data = self.dir.path().join(job).join(path);
        assert!(data.is_file(), "{job} recorded no run");
        let conn = rusqlite::Connection::open(data).unwrap();
        let mut runs = conn
            .prepare(
                "SELECT history_id, partial, \
                 (SELECT count(*) FROM results r WHERE r.run_id = runs.id) FROM runs",
            )
            .unwrap();
        let runs: Vec<(String, bool, i64)> = runs
            .query_map([], |row| {
                Ok((row.get(0)?, row.get::<_, i64>(1)? == 1, row.get(2)?))
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        runs
    }

    /// The `cargo nextest` commands run so far, in order.
    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls"))
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

/// A setup that cleans what git ignores, `.greenshift/` too.
const CLEAN: &str = "git clean -ffdX --quiet";

#[cfg(unix)]
#[test]
fn with_no_history_the_poor_job_runs_no_test_and_passes_also_when_rich_failed() {
    for setup in [None, Some(CLEAN)] {
        let args: Vec<&str> = setup.iter().flat_map(|cmd| ["--setup", *cmd]).collect();
        for written in written(&args) {
            // The stand-in is a cargo; lein's steps differ only in the backend.
            if written.backend != "nextest" {
                continue;
            }
            let workflow = &written.workflow;
            for fails in [false, true] {
                let of = format!("{}, setup={setup:?}, fails={fails}", written.of);
                let machine = Machine::new(fails);
                let rich = machine.run(workflow, "rich");
                let said = String::from_utf8_lossy(&rich.stderr);
                assert_eq!(rich.status.success(), !fails, "{of}: {said}");
                assert!(said.contains("no durable history"), "{of}: {said}");
                assert_eq!(machine.calls(), ["list", "run"], "{of}");
                // The setup took the restored cache, which the run does not need.
                let cache = machine.dir.path().join("rich/.greenshift/cache/copy");
                assert_eq!(cache.exists(), setup.is_none(), "{of}");
                let partial = machine.uploaded(workflow, "rich");
                assert_eq!(partial.len(), 1, "{of}");
                let (id, is_partial, results) = &partial[0];
                assert!(*is_partial, "{of}");
                assert_eq!(*results, 2, "{of}: every test is rich");

                let poor = machine.run(workflow, "poor");
                let said = String::from_utf8_lossy(&poor.stderr);
                assert!(poor.status.success(), "{of}: {said}");
                assert!(said.contains("no poor tests to run"), "{of}: {said}");
                // It listed the tests again, and ran none.
                assert_eq!(machine.calls(), ["list", "run", "list"], "{of}");
                assert_eq!(
                    machine.uploaded(workflow, "poor"),
                    [(id.clone(), false, 2)],
                    "{of}: both groups are one full run"
                );
            }
        }
    }
}

#[test]
fn nothing_of_the_projects_runs_between_the_split_and_the_tests() {
    for Written { of, workflow, .. } in written(&["--setup", CLEAN]) {
        let names: Vec<&str> = workflow["jobs"]["poor"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| step["name"].as_str().unwrap_or(""))
            .collect();
        let split = names.iter().position(|n| *n == "Download the split");
        let tests = names.iter().position(|n| *n == TEST_STEP);
        assert_eq!(split.unwrap() + 1, tests.unwrap(), "{of}: {names:?}");
    }
}

#[test]
fn init_says_to_require_the_rich_check_and_to_stop_requiring_the_whole_suite() {
    for Written {
        of, forge, stdout, ..
    } in written(&[])
    {
        let (push, pull_request) = if forge == "github" {
            ("rich", "rich")
        } else {
            (
                "greenshift / rich (push)",
                "greenshift / rich (pull_request)",
            )
        };
        for said in [
            format!("make `{push}` a required check, and neither `poor` nor `publish`"),
            "a workflow of your own that runs the whole suite must stop being a required check \
             first"
                .to_owned(),
            format!(
                "the workflow runs on pushes to main only; for a pull request from another \
                 branch, add `pull_request` under its `on`, or the required check \
                 `{pull_request}` never reports there"
            ),
        ] {
            assert_eq!(stdout.matches(&said).count(), 1, "{of}: {said}\n{stdout}");
        }
    }
}

#[test]
fn the_header_says_which_check_to_require() {
    for Written {
        of, forge, text, ..
    } in written(&[])
    {
        let header: Vec<&str> = text
            .lines()
            .take_while(|line| line.starts_with('#'))
            .flat_map(|line| line.trim_start_matches('#').split_whitespace())
            .collect();
        let header = header.join(" ");
        let check = if forge == "github" {
            "rich"
        } else {
            "greenshift / rich (push)"
        };
        assert!(
            header.contains(&format!(
                "Make the check `{check}` a required one, and neither `poor` nor `publish`"
            )),
            "{of}: {header}"
        );
        assert!(
            header.contains("that runs the whole suite must stop being one"),
            "{of}: {header}"
        );
    }
}

#[test]
fn init_says_nothing_to_require_when_it_writes_no_workflow() {
    for backend in BACKENDS {
        for forge in FORGES {
            let dir = repository(backend);
            let path = workflow_path(dir.path(), forge);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "# mine\n").unwrap();
            init(dir.path(), backend, forge, RELEASE, &[])
                .assert()
                .code(1)
                .stdout(predicate::str::contains("required check").not());
        }
    }
    Command::cargo_bin("greenshift")
        .unwrap()
        .current_dir(repository("lein").path())
        .args(["init", "lein"])
        .assert()
        .success()
        .stdout(predicate::str::contains("required check").not());
}

#[test]
fn single_job_writes_one_job_that_runs_every_test() {
    for Written {
        of,
        backend,
        forge,
        workflow,
        text,
        stdout,
    } in written(&["--single-job"])
    {
        assert_eq!(jobs(&workflow), ["publish", "test"], "{of}");
        assert_eq!(workflow["jobs"]["publish"]["needs"], "test", "{of}");
        let run = step(&workflow, "test", TEST_STEP)["run"].as_str().unwrap();
        assert!(
            run.contains(&format!("run {backend} --history-remote")),
            "{of}: {run}"
        );
        for group in ["--rich-to", "--poor-from"] {
            assert!(!text.contains(group), "{of}: {group}");
        }
        assert!(workflow["concurrency"].is_null(), "{of}");
        assert!(
            text.contains("# Give it the same --single-job too, or the new workflow goes"),
            "{of}"
        );
        assert!(!stdout.contains("required check"), "{of}: {stdout}");
        let golden = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/golden")
            .join(format!("init-{backend}-{forge}-single-job.yml"));
        if std::env::var_os("GREENSHIFT_BLESS").is_some() {
            std::fs::write(&golden, &text).unwrap();
        }
        let expected = std::fs::read_to_string(&golden)
            .unwrap_or_else(|err| panic!("{}: {err}", golden.display()));
        assert!(
            text == expected,
            "differs from {}; rerun with GREENSHIFT_BLESS=1 if meant\n{text}",
            golden.display()
        );
    }
}

#[test]
fn a_release_without_the_two_jobs_options_is_refused_unless_there_is_one_job() {
    for backend in BACKENDS {
        for forge in FORGES {
            let dir = repository(backend);
            init(dir.path(), backend, forge, "v0.14.0", &[])
                .assert()
                .code(2)
                .stderr(predicate::str::contains("v0.14.0 and earlier"))
                .stderr(predicate::str::contains("--single-job"));
            assert!(!dir.path().join(".gitignore").exists());
            assert!(!workflow_path(dir.path(), forge).exists());
            init(dir.path(), backend, forge, "v0.14.0", &["--single-job"])
                .assert()
                .success();
            assert!(workflow_path(dir.path(), forge).is_file());
        }
    }
}
