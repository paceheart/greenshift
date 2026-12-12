//! `greenshift init lein` on scratch projects: the `:greenshift` selector
//! merged into project.clj, the workflow only with `--ci`, that a second
//! run changes nothing, `--force`, and what it refuses.
//!
//! The generated workflows are compared with `tests/golden/init-lein-github.yml`
//! and `tests/golden/init-lein-forgejo.yml`, and with `--setup` and
//! `--project-dir` as an overlay repository such as vaelii-lacuna gives
//! them, `tests/golden/init-lein-forgejo-overlay.yml`, and with
//! `--test-args-file`, `tests/golden/init-lein-github-test-args.yml` and
//! `tests/golden/init-lein-forgejo-overlay-test-args.yml`, and with every
//! workflow option at once, `tests/golden/init-lein-github-every-option.yml`
//! and `tests/golden/init-lein-forgejo-every-option.yml`; after a deliberate
//! change to a template, rewrite them with
//! `GREENSHIFT_BLESS=1 cargo test --test init_lein` and review the diff.
//!
//! With `GREENSHIFT_VAELII_PROJECT_CLJ` naming a vaelii checkout's
//! project.clj, one test also merges into the real file.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

#[path = "common/action_pins.rs"]
mod action_pins;
#[path = "common/publish_job.rs"]
mod publish_job;

const RELEASE: &str = "v0.3.0";
const SHA256: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const WORKFLOW: &str = ".github/workflows/greenshift.yml";
const FORGEJO_WORKFLOW: &str = ".forgejo/workflows/greenshift.yml";

const VAELII: &str = include_str!("../fixtures/lein/vaelii-project.clj");

/// The entry the #35 scope card shows, keys at column 19.
const CARD_ENTRY: &str = r#"                   ;; Added by `greenshift init lein`: exactly the tests named, one ns/var
                   ;; per line, in the file -Dgreenshift.names gives (`greenshift run lein`
                   ;; writes it). Plain `lein test` never reads it.
                   :greenshift (let [names (delay (->> (.split ^String (slurp (or (System/getProperty "greenshift.names")
                                                                                  (throw (ex-info "lein test :greenshift needs -Dgreenshift.names=FILE" {}))))
                                                               "\n")
                                                       (remove empty?) set))
                                     nss   (delay (set (keep #(let [i (.indexOf ^String % "/")] (when (pos? i) (subs ^String % 0 i))) @names)))]
                                 [(fn [ns & _] (contains? @nss (str ns)))
                                  (fn [m & _] (contains? @names (str (ns-name (:ns m)) "/" (:name m))))])"#;

const VAELII_LAST: &str =
    "                   :all       (fn [m & _] (not (or (:multi-jvm m) (:fuzz m) (:full-kb m) (:red m))))}";

fn init(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::cargo_bin("greenshift").expect("binary builds");
    cmd.current_dir(dir).args(["init", "lein"]).args(args);
    cmd
}

fn ci_args() -> [&'static str; 5] {
    ["--ci", "--release", RELEASE, "--sha256", SHA256]
}

fn forgejo_args() -> [&'static str; 6] {
    ["--ci", "forgejo", "--release", RELEASE, "--sha256", SHA256]
}

/// Assert `written` is the golden file `name`, rewriting it first under
/// `GREENSHIFT_BLESS`.
fn assert_golden(written: &str, name: &str) {
    let golden = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(name);
    if std::env::var_os("GREENSHIFT_BLESS").is_some() {
        std::fs::write(&golden, written).unwrap();
    }
    let expected = std::fs::read_to_string(&golden).unwrap();
    assert!(
        written == expected,
        "differs from {}; rerun with GREENSHIFT_BLESS=1 if meant\n{written}",
        golden.display()
    );
}

/// The YAML file at `path` as JSON, by mikefarah's yq v4, which the
/// other workflow tests need too: without it the test fails rather than
/// passing having checked nothing.
fn yaml(path: &Path) -> serde_json::Value {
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

fn project(text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("project.clj"), text).unwrap();
    dir
}

fn read(dir: &Path, path: &str) -> String {
    std::fs::read_to_string(dir.join(path)).unwrap()
}

/// Every file under `dir`, with its content, sorted by path.
fn snapshot(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                out.push((
                    path.strip_prefix(root).unwrap().to_owned(),
                    std::fs::read(&path).unwrap(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn merged_vaelii(text: &str) -> String {
    let last = VAELII_LAST.trim_end_matches('}');
    text.replacen(VAELII_LAST, &format!("{last}\n{CARD_ENTRY}}}"), 1)
}

#[test]
fn init_adds_exactly_the_cards_selector_and_nothing_else() {
    let dir = project(VAELII);
    init(dir.path(), &[])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "added the :greenshift test selector to project.clj",
        ));
    assert_eq!(read(dir.path(), "project.clj"), merged_vaelii(VAELII));
    assert_eq!(read(dir.path(), ".gitignore"), ".greenshift/\n");
    assert_eq!(
        snapshot(dir.path()).len(),
        2,
        "only project.clj and .gitignore are there"
    );
}

#[test]
fn init_says_it_ignores_the_greenshift_directory_and_leaves_it_ignored() {
    let dir = project(VAELII);
    std::fs::write(dir.path().join(".gitignore"), "/target\n").unwrap();
    init(dir.path(), &[])
        .assert()
        .success()
        .stdout(predicate::str::contains("added .greenshift/ to .gitignore"));
    assert_eq!(read(dir.path(), ".gitignore"), "/target\n.greenshift/\n");
    init(dir.path(), &[])
        .assert()
        .success()
        .stdout(predicate::str::contains(".gitignore is already up to date"))
        .stdout(predicate::str::contains("nothing to change"));
    assert_eq!(read(dir.path(), ".gitignore"), "/target\n.greenshift/\n");
}

#[test]
fn the_real_vaelii_project_clj_gets_exactly_the_cards_selector() {
    let Some(path) = std::env::var_os("GREENSHIFT_VAELII_PROJECT_CLJ") else {
        eprintln!("skipped: GREENSHIFT_VAELII_PROJECT_CLJ is not set");
        return;
    };
    let original = std::fs::read_to_string(path).unwrap();
    let dir = project(&original);
    init(dir.path(), &[]).assert().success();
    assert_eq!(read(dir.path(), "project.clj"), merged_vaelii(&original));
}

#[test]
fn a_second_run_changes_nothing() {
    let dir = project(VAELII);
    init(dir.path(), &ci_args()).assert().success();
    let before = snapshot(dir.path());
    init(dir.path(), &ci_args())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "project.clj is already up to date",
        ))
        .stdout(predicate::str::contains("nothing to change"));
    assert_eq!(snapshot(dir.path()), before);
}

#[test]
fn a_different_selector_is_left_alone_unless_forced() {
    let dir = project(VAELII);
    init(dir.path(), &[]).assert().success();
    let merged = read(dir.path(), "project.clj");
    let edited = merged.replace("(remove empty?) set))", "(remove empty?) (into #{})))");
    std::fs::write(dir.path().join("project.clj"), &edited).unwrap();
    init(dir.path(), &[])
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "project.clj has a :greenshift test selector that differs",
        ))
        .stderr(predicate::str::contains("nothing written"));
    assert_eq!(read(dir.path(), "project.clj"), edited);
    init(dir.path(), &["--force"]).assert().success();
    assert_eq!(read(dir.path(), "project.clj"), merged);
}

#[test]
fn with_no_map_init_adds_one_and_plain_selection_is_unchanged() {
    let text = "(defproject demo \"0.0.0\"\n  :dependencies [[org.clojure/clojure \"1.12.6\"]])\n";
    let dir = project(text);
    init(dir.path(), &[]).assert().success();
    let merged = read(dir.path(), "project.clj");
    assert!(
        merged.contains("\n  :test-selectors {:greenshift (let [names"),
        "{merged}"
    );
    assert!(!merged.contains(":default"));
    init(dir.path(), &[])
        .assert()
        .success()
        .stdout(predicate::str::contains("already up to date"));
}

#[test]
fn a_computed_map_is_refused_and_left_alone() {
    let text = "(defproject demo \"0.0.0\"\n  :test-selectors ~(merge {} {:fast :fast}))\n";
    let dir = project(text);
    init(dir.path(), &[])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("computed"))
        // run lein cannot see an entry added by hand to a computed map.
        .stderr(predicate::str::contains("by hand").not());
    assert_eq!(read(dir.path(), "project.clj"), text);
}

#[test]
fn no_project_clj_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    init(dir.path(), &[])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no project.clj"));
    assert!(snapshot(dir.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn a_symlinked_project_clj_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real.clj");
    std::fs::write(&real, VAELII).unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join("project.clj")).unwrap();
    init(dir.path(), &[])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("symlink"));
    assert_eq!(std::fs::read_to_string(&real).unwrap(), VAELII);
    assert!(std::fs::symlink_metadata(dir.path().join("project.clj"))
        .unwrap()
        .file_type()
        .is_symlink());
}

#[test]
fn the_workflow_is_written_only_with_ci_and_matches_the_golden() {
    let dir = project(VAELII);
    init(dir.path(), &ci_args())
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("wrote {WORKFLOW}")));
    let written = read(dir.path(), WORKFLOW);
    assert_golden(&written, "init-lein-github.yml");
    assert!(written.contains("run lein --history-remote"));
    assert!(written.contains(&format!("GREENSHIFT_RELEASE: '{RELEASE}'")));
    assert!(written.contains("java-version: '25'"));
    assert!(written.contains("lein: 2.12.0"));
    for name in ["RELEASE", "SHA256", "RUNS_ON", "INSTALL", "JAVA", "LEIN"] {
        assert!(!written.contains(&format!("@{name}@")), "{name}");
    }
}

#[test]
fn the_java_version_and_runner_reach_the_workflow() {
    let dir = project(VAELII);
    let mut args = ci_args().to_vec();
    args.extend(["--java-version", "21", "--runs-on", "self-hosted"]);
    init(dir.path(), &args).assert().success();
    let written = read(dir.path(), WORKFLOW);
    assert!(written.contains("java-version: '21'"));
    assert!(written.contains("jdk21-"));
    assert_eq!(written.matches("runs-on: 'self-hosted'").count(), 2);
    for bad in ["", "2 1", "'21'", "x\ny"] {
        let mut args = ci_args().to_vec();
        args.extend(["--java-version", bad]);
        init(dir.path(), &args).assert().code(2);
    }
}

#[test]
fn ci_options_need_ci_and_ci_needs_its_pin() {
    let dir = project(VAELII);
    for args in [
        &["--release", RELEASE][..],
        &["--sha256", SHA256],
        &["--runs-on", "x"],
        &["--java-version", "21"],
        &["--ci"],
        &["--ci", "--release", RELEASE],
        &["--ci", "--sha256", SHA256],
        &["--ci", "forgejo"],
        &["--ci", "forgejo", "--release", RELEASE],
        &["--ci", "forgejo", "--sha256", SHA256],
        &["--ci", "gitlab", "--release", RELEASE, "--sha256", SHA256],
        // Releases up to v0.2.0 have no `run lein`.
        &["--ci", "--release", "v0.2.0", "--sha256", SHA256],
        &["--ci", "--release", "v0.1.1", "--sha256", SHA256],
        &["--ci", "forgejo", "--release", "v0.2.0", "--sha256", SHA256],
    ] {
        init(dir.path(), args).assert().code(2);
    }
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert!(!dir.path().join(".github").exists());
    assert!(!dir.path().join(".forgejo").exists());
    init(
        dir.path(),
        &["--ci", "github", "--release", RELEASE, "--sha256", SHA256],
    )
    .assert()
    .success();
    init(dir.path(), &forgejo_args()).assert().success();
}

#[test]
fn a_conflicting_workflow_means_project_clj_is_not_written_either() {
    let dir = project(VAELII);
    std::fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    std::fs::write(dir.path().join(WORKFLOW), "mine\n").unwrap();
    init(dir.path(), &ci_args())
        .assert()
        .code(1)
        .stderr(predicate::str::contains("nothing written"));
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert_eq!(read(dir.path(), WORKFLOW), "mine\n");
}

#[test]
fn the_workflow_is_yaml_with_the_two_job_shape() {
    let dir = project(VAELII);
    init(dir.path(), &ci_args()).assert().success();
    let workflow = yaml(&dir.path().join(WORKFLOW));
    assert_two_jobs(&workflow);
    assert_eq!(workflow["jobs"]["test"]["permissions"]["contents"], "read");
    assert_eq!(
        workflow["jobs"]["publish"]["permissions"]["contents"],
        "write"
    );
}

/// What every lein workflow has, whatever the forge: on pushes and by
/// hand only, a publisher that needs the test job and runs no lein, and
/// every action pinned to a commit.
fn assert_two_jobs(workflow: &serde_json::Value) {
    assert_eq!(workflow["jobs"]["publish"]["needs"], "test");
    // Pushes to the branches init chose (the default branch, in a
    // scratch repository with no git), and by hand.
    assert_eq!(
        workflow["on"],
        serde_json::json!({"push": {"branches": ["main"]}, "workflow_dispatch": null})
    );
    for step in workflow["jobs"]["publish"]["steps"].as_array().unwrap() {
        assert!(!step["uses"].as_str().unwrap_or("").contains("checkout"));
        assert!(!step["run"].as_str().unwrap_or("").contains("lein"));
    }
    for job in ["test", "publish"] {
        for step in workflow["jobs"][job]["steps"].as_array().unwrap() {
            if let Some(uses) = step["uses"].as_str() {
                let (_, rev) = uses.rsplit_once('@').unwrap();
                assert!(
                    rev.len() == 40 && rev.bytes().all(|b| b.is_ascii_hexdigit()),
                    "{uses} is not pinned to a commit"
                );
            }
        }
    }
}

#[test]
fn forgejo_writes_the_golden_workflow_and_says_it_is_not_isolated() {
    let dir = project(VAELII);
    let out = init(dir.path(), &forgejo_args()).assert().success();
    let out = String::from_utf8(out.get_output().stdout.clone()).unwrap();
    assert!(out.contains(&format!("wrote {FORGEJO_WORKFLOW}")), "{out}");
    assert!(
        out.contains("added the :greenshift test selector to project.clj"),
        "{out}"
    );
    assert_eq!(
        out.lines()
            .filter(|line| line.contains("not isolated"))
            .count(),
        1,
        "{out}"
    );
    assert!(!dir.path().join(".github").exists());
    let written = read(dir.path(), FORGEJO_WORKFLOW);
    assert_golden(&written, "init-lein-forgejo.yml");
    assert!(written.starts_with("# Generated by `greenshift init lein --ci forgejo`"));
    assert!(
        written.contains("THIS WORKFLOW IS NOT ISOLATED"),
        "{written}"
    );
    assert!(
        !written.contains("permissions:"),
        "permissions would be ignored"
    );
    assert!(written.contains("run lein --history-remote"));
    assert!(written.contains("java-version: '25'"));
    assert!(written.contains("lein_version=2.12.0"));
    assert_eq!(written.matches("runs-on: 'docker'").count(), 2);
    for name in [
        "RELEASE",
        "SHA256",
        "RUNS_ON",
        "INSTALL",
        "JAVA",
        "LEIN",
        "LEIN_SHA256",
        "NOT_ISOLATED",
        "FORGEJO_ACTIONS",
    ] {
        assert!(!written.contains(&format!("@{name}@")), "{name}");
    }
}

#[test]
fn forgejo_names_every_action_by_url_and_claims_no_permissions() {
    let dir = project(VAELII);
    init(dir.path(), &forgejo_args()).assert().success();
    let workflow = yaml(&dir.path().join(FORGEJO_WORKFLOW));
    assert_two_jobs(&workflow);
    assert!(workflow["permissions"].is_null());
    let mut seen = Vec::new();
    for job in ["test", "publish"] {
        assert!(workflow["jobs"][job]["permissions"].is_null(), "{job}");
        assert_eq!(workflow["jobs"][job]["runs-on"], "docker", "{job}");
        for step in workflow["jobs"][job]["steps"].as_array().unwrap() {
            if let Some(uses) = step["uses"].as_str() {
                // Not resolved against the instance's DEFAULT_ACTIONS_URL.
                assert!(uses.starts_with("https://"), "{uses}");
                if uses.contains("artifact@") {
                    // Stock v4 artifact actions refuse to run on Forgejo.
                    assert!(uses.contains("/forgejo/"), "{uses}");
                }
                seen.push(uses.rsplit_once('@').unwrap().0.to_owned());
            }
        }
    }
    for action in ["setup-java", "actions/cache"] {
        assert!(seen.iter().any(|uses| uses.contains(action)), "{seen:?}");
    }
}

#[test]
fn forgejo_takes_the_runner_and_java_version_and_is_idempotent() {
    let dir = project(VAELII);
    let mut args = forgejo_args().to_vec();
    args.extend(["--java-version", "21", "--runs-on", "self-hosted"]);
    init(dir.path(), &args).assert().success();
    let written = read(dir.path(), FORGEJO_WORKFLOW);
    assert!(written.contains("java-version: '21'"));
    assert!(written.contains("jdk21-"));
    assert_eq!(written.matches("runs-on: 'self-hosted'").count(), 2);
    let before = snapshot(dir.path());
    init(dir.path(), &args)
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing to change"))
        .stdout(predicate::str::contains("not isolated"));
    assert_eq!(snapshot(dir.path()), before);
}

#[test]
fn forgejo_says_when_its_workflow_would_stop_the_github_ones_running() {
    let dir = project(VAELII);
    std::fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    std::fs::write(dir.path().join(".github/workflows/ci.yml"), "on: push\n").unwrap();
    init(dir.path(), &forgejo_args())
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "stops running the workflows in .github/workflows",
        ));
    init(dir.path(), &forgejo_args())
        .assert()
        .success()
        .stdout(predicate::str::contains("stops running").not());
}

#[test]
fn a_conflicting_forgejo_workflow_means_project_clj_is_not_written_either() {
    let dir = project(VAELII);
    std::fs::create_dir_all(dir.path().join(".forgejo/workflows")).unwrap();
    std::fs::write(dir.path().join(FORGEJO_WORKFLOW), "mine\n").unwrap();
    init(dir.path(), &forgejo_args())
        .assert()
        .code(1)
        .stderr(predicate::str::contains("nothing written"));
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert_eq!(read(dir.path(), FORGEJO_WORKFLOW), "mine\n");
    init(dir.path(), &[&forgejo_args()[..], &["--force"]].concat())
        .assert()
        .success();
    assert!(read(dir.path(), FORGEJO_WORKFLOW).contains("THIS WORKFLOW IS NOT ISOLATED"));
}

#[test]
fn the_forgejo_workflow_is_the_github_one_but_for_what_forgejo_needs() {
    assert_forges_agree(&[], || project(VAELII));
}

/// The workflows `init lein --ci github` and `--ci forgejo` write with
/// `extra` arguments, into a fresh `repo()` each, as JSON.
fn both_forges(extra: &[&str], repo: impl Fn() -> tempfile::TempDir) -> [serde_json::Value; 2] {
    let mut workflows = Vec::new();
    for args in [&ci_args()[..], &forgejo_args()[..]] {
        let dir = repo();
        init(dir.path(), &[args, extra].concat()).assert().success();
        let path = if args.contains(&"forgejo") {
            FORGEJO_WORKFLOW
        } else {
            WORKFLOW
        };
        workflows.push(yaml(&dir.path().join(path)));
    }
    workflows.try_into().unwrap()
}

/// The Forgejo workflow `init lein` writes with `extra` arguments is the
/// GitHub one, step for step, but for what Forgejo needs.
fn assert_forges_agree(extra: &[&str], repo: impl Fn() -> tempfile::TempDir) {
    let [github, forgejo] = both_forges(extra, repo);
    let (github, forgejo) = (&github, &forgejo);
    // Everything but the jobs is the same; `permissions` are GitHub's
    // alone, as Forgejo ignores them.
    assert_eq!(
        without(github, &["jobs", "permissions"]),
        without(forgejo, &["jobs", "permissions"])
    );
    assert_eq!(
        github["jobs"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        forgejo["jobs"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>()
    );
    for job in ["test", "publish"] {
        let (github, forgejo) = (&github["jobs"][job], &forgejo["jobs"][job]);
        // `if`, `needs`, `concurrency`, `env` and the rest; `runs-on` is
        // each forge's default runner.
        assert_eq!(
            without(github, &["steps", "permissions", "runs-on"]),
            without(forgejo, &["steps", "permissions", "runs-on"]),
            "{job}"
        );
        let github = github["steps"].as_array().unwrap();
        let forgejo = forgejo["steps"].as_array().unwrap();
        assert_eq!(github.len(), forgejo.len(), "{job}");
        for (github, forgejo) in github.iter().zip(forgejo) {
            let (mut github_step, forgejo_step) =
                (without(github, &["uses"]), without(forgejo, &["uses"]));
            if forgejo["name"] == "Set up Leiningen" {
                // The setup-clojure action on GitHub; a direct install,
                // pinned by checksum, on Forgejo.
                assert_eq!(github["name"], forgejo["name"]);
                assert!(github["uses"].as_str().unwrap().contains("setup-clojure"));
                assert!(forgejo["uses"].is_null());
                assert_eq!(forgejo["shell"], "bash");
                continue;
            }
            let (Some(github), Some(forgejo)) = (github["uses"].as_str(), forgejo["uses"].as_str())
            else {
                assert!(github["uses"].is_null() && forgejo["uses"].is_null());
                assert_eq!(github_step, forgejo_step, "{job}");
                continue;
            };
            if github.starts_with("actions/") && github.contains("-artifact@") {
                // Forgejo's own forks: stock v4 refuses to run there.
                assert!(
                    forgejo.starts_with("https://code.forgejo.org/forgejo/"),
                    "{forgejo}"
                );
                if github.contains("upload-artifact@") {
                    // The fork, v4.3.1, has no such input: it predates
                    // leaving hidden files out by default.
                    let with = github_step["with"].as_object_mut().unwrap();
                    assert_eq!(with.remove("include-hidden-files"), Some(true.into()));
                }
            } else if github.starts_with("actions/checkout@") || github.starts_with("actions/cache")
            {
                // Forgejo's mirror: the same repository, pinned to the v4
                // commit Forgejo's runners have run, where GitHub's is the
                // current release.
                let (action, _) = github.rsplit_once('@').unwrap();
                let (mirror, rev) = forgejo.rsplit_once('@').unwrap();
                assert_eq!(mirror, format!("https://data.forgejo.org/{action}"));
                assert_eq!(Some(rev), forgejo_v4_pin(action), "{forgejo}");
            } else {
                assert_eq!(forgejo, format!("https://github.com/{github}"));
            }
            // Name, `id`, `if`, `with`, `env`, `run` and the rest.
            assert_eq!(github_step, forgejo_step, "{job}: {github}");
        }
    }
}

/// The commit Forgejo's workflows pin `action` (on its mirror) to: the
/// v4 releases they were first written with, kept there while the GitHub
/// workflows move to current releases.
fn forgejo_v4_pin(action: &str) -> Option<&'static str> {
    match action
        .split('/')
        .take(2)
        .collect::<Vec<_>>()
        .join("/")
        .as_str()
    {
        "actions/checkout" => Some("11d5960a326750d5838078e36cf38b85af677262"),
        "actions/cache" => Some("0057852bfaa89a56745cba8c7296529d2fc39830"),
        _ => None,
    }
}

/// `value`, a JSON object, without `keys`.
fn without(value: &serde_json::Value, keys: &[&str]) -> serde_json::Value {
    let mut value = value.clone();
    let object = value.as_object_mut().unwrap();
    for key in keys {
        object.remove(*key);
    }
    value
}

/// A repository with no project.clj at its root, and `text` as the
/// project.clj of the project in `subdir`.
fn nested(subdir: &str, text: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(subdir)).unwrap();
    std::fs::write(dir.path().join(subdir).join("project.clj"), text).unwrap();
    dir
}

/// The step of `job` named `name`.
fn step<'w>(workflow: &'w serde_json::Value, job: &str, name: &str) -> &'w serde_json::Value {
    workflow["jobs"][job]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|step| step["name"] == name)
        .unwrap_or_else(|| panic!("{job} has no step {name:?}"))
}

#[test]
fn project_dir_names_the_project_clj_init_edits() {
    let dir = nested("upstream/app", VAELII);
    init(dir.path(), &["--project-dir", "upstream/app"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "added the :greenshift test selector to upstream/app/project.clj",
        ));
    assert_eq!(
        read(dir.path(), "upstream/app/project.clj"),
        merged_vaelii(VAELII)
    );
    // The repository's .gitignore, in the root, where init runs.
    assert_eq!(read(dir.path(), ".gitignore"), ".greenshift/\n");
    assert_eq!(
        snapshot(dir.path()).len(),
        2,
        "only the project.clj and .gitignore are there"
    );
    init(dir.path(), &["--project-dir", "./upstream/app/"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "upstream/app/project.clj is already up to date",
        ));
    // Without it, the root's project.clj is the one, and there is none.
    init(dir.path(), &[])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no project.clj"));
}

#[test]
fn project_dir_without_a_project_clj_is_an_error_naming_it() {
    let dir = project(VAELII);
    init(
        dir.path(),
        &[&ci_args()[..], &["--project-dir", "vaelii"]].concat(),
    )
    .assert()
    .code(1)
    .stderr(predicate::str::contains("no vaelii/project.clj"))
    .stderr(
        predicate::str::contains("nothing written").or(predicate::str::contains("Nothing written")),
    );
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert!(!dir.path().join(".github").exists());
}

#[cfg(unix)]
#[test]
fn a_symlinked_project_dir_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("real")).unwrap();
    std::fs::write(dir.path().join("real/project.clj"), VAELII).unwrap();
    std::os::unix::fs::symlink("real", dir.path().join("vaelii")).unwrap();
    init(dir.path(), &["--project-dir", "vaelii"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("symlink"));
    assert_eq!(read(dir.path(), "real/project.clj"), VAELII);
}

#[test]
fn a_bad_project_dir_is_a_usage_error_and_nothing_is_written() {
    let dir = project(VAELII);
    for (bad, why) in [
        ("", "relative to the repository root"),
        ("/srv/vaelii", "not an absolute path"),
        ("../vaelii", "no `..` parts"),
        ("vaelii/../..", "no `..` parts"),
        ("vaelii/..", "no `..` parts"),
        ("my project", "letters, digits"),
    ] {
        for forge in [&ci_args()[..], &forgejo_args()[..], &[]] {
            init(dir.path(), &[forge, &["--project-dir", bad]].concat())
                .assert()
                .code(2)
                .stderr(predicate::str::contains(why));
        }
    }
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert_eq!(snapshot(dir.path()).len(), 1);
}

#[test]
fn project_dir_dot_is_the_root_and_writes_the_golden_workflows() {
    for (args, path, golden) in [
        (&ci_args()[..], WORKFLOW, "init-lein-github.yml"),
        (
            &forgejo_args()[..],
            FORGEJO_WORKFLOW,
            "init-lein-forgejo.yml",
        ),
    ] {
        let dir = project(VAELII);
        init(dir.path(), &[args, &["--project-dir", "."]].concat())
            .assert()
            .success();
        assert_golden(&read(dir.path(), path), golden);
        assert_eq!(read(dir.path(), "project.clj"), merged_vaelii(VAELII));
    }
}

#[test]
fn project_dir_runs_lein_there_on_both_forges() {
    let workflows = both_forges(&["--project-dir", "vaelii"], || nested("vaelii", VAELII));
    for workflow in &workflows {
        assert_two_jobs(workflow);
        let run = step(workflow, "test", "Run tests and export data");
        assert_eq!(run["working-directory"], "vaelii");
        // greenshift's own files stay at the repository root, where the
        // cache steps and the publisher look for them.
        let command = run["run"].as_str().unwrap();
        assert!(
            command.contains(r#"--history-cache-dir "$GITHUB_WORKSPACE/.greenshift/cache""#),
            "{command}"
        );
        assert!(
            command
                .contains(r#"--history-artifact "$GITHUB_WORKSPACE/.greenshift/publish.sqlite""#),
            "{command}"
        );
        assert_eq!(
            step(workflow, "test", "Restore fast copy")["with"]["path"],
            ".greenshift/cache"
        );
        assert_eq!(
            step(workflow, "test", "Upload SQLite data only")["with"]["path"],
            ".greenshift/publish.sqlite"
        );
        let key = step(workflow, "test", "Cache Maven dependencies")["with"]["key"]
            .as_str()
            .unwrap();
        assert!(
            key.ends_with("${{ hashFiles('vaelii/project.clj') }}"),
            "{key}"
        );
        // Only the step that runs lein runs elsewhere.
        for job in ["test", "publish"] {
            for other in workflow["jobs"][job]["steps"].as_array().unwrap() {
                if other["name"] != "Run tests and export data" {
                    assert!(other["working-directory"].is_null(), "{other}");
                }
            }
        }
    }
    assert_forges_agree(&["--project-dir", "vaelii"], || nested("vaelii", VAELII));
}

/// The names of `job`'s steps, in order.
fn step_names(workflow: &serde_json::Value, job: &str) -> Vec<String> {
    workflow["jobs"][job]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|step| step["name"].as_str().unwrap_or("").to_owned())
        .collect()
}

#[test]
fn setup_runs_in_the_root_after_the_toolchain_and_before_the_tests_on_both_forges() {
    let without = both_forges(&[], || project(VAELII));
    let workflows = both_forges(&["--setup", "make assemble"], || project(VAELII));
    for (workflow, without) in workflows.iter().zip(&without) {
        assert_two_jobs(workflow);
        let names = step_names(workflow, "test");
        let at = |name: &str| names.iter().position(|n| n == name).unwrap();
        let setup = at("Set up the project");
        assert!(at("Set up Leiningen") < setup, "{names:?}");
        assert!(setup < at("Cache Maven dependencies"), "{names:?}");
        assert!(setup < at("Run tests and export data"), "{names:?}");
        // One step more, and nothing else changed.
        let mut names_without = step_names(without, "test");
        names_without.insert(setup, "Set up the project".to_owned());
        assert_eq!(names, names_without);
        let step = step(workflow, "test", "Set up the project");
        assert_eq!(step["run"], "make assemble\n");
        assert_eq!(step["shell"], "bash");
        assert!(step["working-directory"].is_null());
        assert!(step["uses"].is_null() && step["if"].is_null());
        assert_eq!(
            step_names(workflow, "publish"),
            step_names(without, "publish")
        );
    }
    assert_forges_agree(&["--setup", "make assemble"], || project(VAELII));
    assert_forges_agree(
        &["--setup", "make assemble", "--project-dir", "vaelii"],
        || nested("vaelii", VAELII),
    );
}

#[test]
fn the_setup_command_reaches_the_workflow_as_given() {
    let command = "set -x\n# a comment: with 'quotes' and \"more\"\nif true; then\n\techo @RELEASE@ ${{ 1 }} |\n  cat\n\nfi";
    for (args, path) in [
        (&ci_args()[..], WORKFLOW),
        (&forgejo_args()[..], FORGEJO_WORKFLOW),
    ] {
        let dir = project(VAELII);
        init(
            dir.path(),
            &[args, &["--setup", &format!("\n  {command}  \n\n")]].concat(),
        )
        .assert()
        .success();
        let workflow = yaml(&dir.path().join(path));
        assert_eq!(
            step(&workflow, "test", "Set up the project")["run"],
            format!("{command}\n")
        );
        // The command's own `@RELEASE@` is its own, not a placeholder.
        assert_eq!(read(dir.path(), path).matches(RELEASE).count(), 1);
    }
}

#[test]
fn a_bad_setup_is_a_usage_error_and_nothing_is_written() {
    let dir = project(VAELII);
    for (bad, why) in [
        ("", "not an empty one"),
        (" \n\t", "not an empty one"),
        ("make\r\nall", "no carriage returns"),
    ] {
        for forge in [&ci_args()[..], &forgejo_args()[..]] {
            init(dir.path(), &[forge, &["--setup", bad]].concat())
                .assert()
                .code(2)
                .stderr(predicate::str::contains(why));
        }
    }
    // Only a workflow runs it.
    init(dir.path(), &["--setup", "make"]).assert().code(2);
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert_eq!(snapshot(dir.path()).len(), 1);
}

/// vaelii-lacuna's setup, as its own Forgejo CI does it: check out
/// upstream vaelii at the commit overlay.sh pins, then apply the overlay.
const LACUNA_SETUP: &str = r#"pin="$(sed -n 's/^PINNED_BASE_SHA="\([0-9a-f]\{40\}\)"$/\1/p' overlay.sh)"
[ "${#pin}" -eq 40 ] || { echo "no PINNED_BASE_SHA in overlay.sh" >&2; exit 1; }
git init -q vaelii
git -C vaelii fetch -q --depth 1 https://github.com/vaelii/vaelii.git "$pin"
git -C vaelii checkout -q --detach FETCH_HEAD
VAELII_UPSTREAM="$PWD/vaelii" ./overlay.sh"#;

#[test]
fn an_overlay_repository_assembles_its_project_in_setup() {
    // No project at the root, nor in vaelii/ until the setup makes it.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("overlay.sh"), "#!/bin/sh\n").unwrap();
    let args = [
        &forgejo_args()[..],
        &["--setup", LACUNA_SETUP, "--project-dir", "vaelii"],
    ]
    .concat();
    init(dir.path(), &args)
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "no vaelii/project.clj here, so the :greenshift test selector is not added",
        ));
    let written = read(dir.path(), FORGEJO_WORKFLOW);
    assert_golden(&written, "init-lein-forgejo-overlay.yml");
    assert!(!dir.path().join("vaelii").exists());
    let workflow = yaml(&dir.path().join(FORGEJO_WORKFLOW));
    assert_eq!(
        step(&workflow, "test", "Set up the project")["run"],
        format!("{LACUNA_SETUP}\n")
    );
    assert_eq!(
        step(&workflow, "test", "Run tests and export data")["working-directory"],
        "vaelii"
    );
    let before = snapshot(dir.path());
    init(dir.path(), &args)
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing to change"));
    assert_eq!(snapshot(dir.path()), before);
    // Without a setup to make it, a missing project.clj is still an error.
    init(
        dir.path(),
        &[&forgejo_args()[..], &["--project-dir", "vaelii", "--force"]].concat(),
    )
    .assert()
    .code(1)
    .stderr(predicate::str::contains("no vaelii/project.clj"));
    assert_eq!(snapshot(dir.path()), before);
}

#[test]
fn the_header_names_the_flags_to_give_init_again() {
    let setup_line = "# Give it the same --setup too, or the new workflow goes without it.\n";
    let dir_line = "# Give it the same --project-dir too, or the new workflow goes without it.\n";
    let both_lines = "# Give it the same --setup and --project-dir too, or the new workflow goes\n\
                      # without them.\n";
    for (extra, repo, wanted) in [
        (
            &["--setup", "make"][..],
            project as fn(&str) -> tempfile::TempDir,
            setup_line,
        ),
        (
            &["--project-dir", "vaelii"][..],
            |text| nested("vaelii", text),
            dir_line,
        ),
        (
            &["--setup", "make", "--project-dir", "vaelii"][..],
            |text| nested("vaelii", text),
            both_lines,
        ),
    ] {
        for (args, path) in [
            (&ci_args()[..], WORKFLOW),
            (&forgejo_args()[..], FORGEJO_WORKFLOW),
        ] {
            let dir = repo(VAELII);
            init(dir.path(), &[args, extra].concat()).assert().success();
            let written = read(dir.path(), path);
            let header: String = written
                .lines()
                .take_while(|line| line.starts_with('#'))
                .take(5)
                .map(|line| format!("{line}\n"))
                .collect();
            assert!(header.contains(wanted), "{extra:?}: {header}");
            for other in [setup_line, dir_line, both_lines] {
                if other != wanted {
                    assert!(!written.contains(other), "{extra:?}: {header}");
                }
            }
        }
    }
}

/// The arguments file of the flag the tests below give.
const TEST_ARGS: &str = "test-selection";

#[test]
fn test_args_file_needs_ci_and_init_does_not_need_the_file() {
    let dir = project(VAELII);
    // Only a workflow reads it.
    init(dir.path(), &["--test-args-file", TEST_ARGS])
        .assert()
        .code(2);
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert_eq!(snapshot(dir.path()).len(), 1);
    // With --ci, the file need not be there when init runs: the setup
    // may write it, and only the workflow reads it.
    for (args, path) in [
        (&ci_args()[..], WORKFLOW),
        (&forgejo_args()[..], FORGEJO_WORKFLOW),
    ] {
        let dir = project(VAELII);
        let args = [args, &["--test-args-file", TEST_ARGS]].concat();
        init(dir.path(), &args).assert().success();
        assert!(dir.path().join(path).exists());
        assert!(!dir.path().join(TEST_ARGS).exists());
        let before = snapshot(dir.path());
        init(dir.path(), &args)
            .assert()
            .success()
            .stdout(predicate::str::contains("nothing to change"));
        assert_eq!(snapshot(dir.path()), before);
    }
}

#[test]
fn a_bad_test_args_file_is_a_usage_error_and_nothing_is_written() {
    let dir = project(VAELII);
    for (bad, why) in [
        ("", "relative to the project directory"),
        ("/srv/args", "not an absolute path"),
        ("../args", "no `..` parts"),
        ("ci/../../args", "no `..` parts"),
        (".", "a file, not a directory"),
        ("./", "a file, not a directory"),
        ("ci/", "a file, not a directory"),
        ("my args", "letters, digits"),
        ("args'", "letters, digits"),
        ("a\nb", "letters, digits"),
    ] {
        for forge in [&ci_args()[..], &forgejo_args()[..]] {
            init(dir.path(), &[forge, &["--test-args-file", bad]].concat())
                .assert()
                .code(2)
                .stderr(predicate::str::contains(why));
        }
    }
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert_eq!(snapshot(dir.path()).len(), 1);
}

#[test]
fn test_args_file_writes_the_golden_workflows() {
    let dir = project(VAELII);
    init(
        dir.path(),
        &[&ci_args()[..], &["--test-args-file", TEST_ARGS]].concat(),
    )
    .assert()
    .success();
    assert_golden(
        &read(dir.path(), WORKFLOW),
        "init-lein-github-test-args.yml",
    );
    // vaelii-lacuna's shape: the setup assembles the project, and the
    // arguments file is in it.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("overlay.sh"), "#!/bin/sh\n").unwrap();
    let args = [
        &forgejo_args()[..],
        &[
            "--setup",
            LACUNA_SETUP,
            "--project-dir",
            "vaelii",
            "--test-args-file",
            "ci/test-selection",
        ],
    ]
    .concat();
    init(dir.path(), &args).assert().success();
    assert_golden(
        &read(dir.path(), FORGEJO_WORKFLOW),
        "init-lein-forgejo-overlay-test-args.yml",
    );
}

#[test]
fn test_args_file_changes_only_the_test_step_on_both_forges() {
    for (extra, repo) in [
        (&[][..], (|| project(VAELII)) as fn() -> tempfile::TempDir),
        (&["--project-dir", "vaelii"][..], || {
            nested("vaelii", VAELII)
        }),
    ] {
        let without = both_forges(extra, repo);
        let with_args = [extra, &["--test-args-file", "./ci//args"]].concat();
        let workflows = both_forges(&with_args, repo);
        for (workflow, without) in workflows.iter().zip(&without) {
            assert_two_jobs(workflow);
            assert_eq!(step_names(workflow, "test"), step_names(without, "test"));
            for job in ["test", "publish"] {
                for (step, other) in workflow["jobs"][job]["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(without["jobs"][job]["steps"].as_array().unwrap())
                {
                    if step["name"] == "Run tests and export data" {
                        assert_eq!(without_run(step), without_run(other));
                    } else {
                        assert_eq!(step, other);
                    }
                }
            }
            let run = step(workflow, "test", "Run tests and export data")["run"]
                .as_str()
                .unwrap();
            assert!(run.contains("mapfile -t"), "{run}");
            assert!(run.contains("args_file='ci/args'"), "{run}");
            assert!(
                run.trim_end()
                    .ends_with(r#"--commit "$GITHUB_SHA" -- "${args[@]}""#),
                "{run}"
            );
            for unsafe_ in ["eval", "$(cat", "`"] {
                assert!(!run.contains(unsafe_), "{unsafe_}: {run}");
            }
        }
        assert_forges_agree(&with_args, repo);
    }
}

/// `step` without its `run`.
fn without_run(step: &serde_json::Value) -> serde_json::Value {
    without(step, &["run"])
}

#[test]
fn the_header_names_test_args_file_and_the_selection_it_runs() {
    let default = "# greenshift runs the Leiningen tests (`lein test`'s default selection),\n";
    for (extra, repo, again, file) in [
        (
            &["--test-args-file", TEST_ARGS][..],
            project as fn(&str) -> tempfile::TempDir,
            "# Give it the same --test-args-file too, or the new workflow goes without it.\n",
            TEST_ARGS,
        ),
        (
            &["--project-dir", "vaelii", "--test-args-file", TEST_ARGS][..],
            |text| nested("vaelii", text),
            "# Give it the same --project-dir and --test-args-file too, or the new workflow\n\
             # goes without them.\n",
            "vaelii/test-selection",
        ),
        (
            &[
                "--setup",
                "make",
                "--project-dir",
                "vaelii",
                "--test-args-file",
                TEST_ARGS,
            ][..],
            |text| nested("vaelii", text),
            "# Give it the same --setup, --project-dir and --test-args-file too, or the new\n\
             # workflow goes without them.\n",
            "vaelii/test-selection",
        ),
    ] {
        for (args, path) in [
            (&ci_args()[..], WORKFLOW),
            (&forgejo_args()[..], FORGEJO_WORKFLOW),
        ] {
            let dir = repo(VAELII);
            init(dir.path(), &[args, extra].concat()).assert().success();
            let written = read(dir.path(), path);
            let header: String = written
                .lines()
                .take_while(|line| line.starts_with('#'))
                .map(|line| format!("{line}\n"))
                .collect();
            assert!(header.contains(again), "{extra:?}: {header}");
            assert!(!header.contains(default), "{extra:?}: {header}");
            assert!(
                words(&header).contains(&format!(
                    "the Leiningen tests (those `lein test` selects with the arguments in {file}, \
                     one per line, from --test-args-file),"
                )),
                "{extra:?}: {header}"
            );
        }
    }
    // Without it, the header says the default selection, as before.
    let dir = project(VAELII);
    init(dir.path(), &ci_args()).assert().success();
    assert!(read(dir.path(), WORKFLOW).contains(default));
}

/// `text`'s words, one space apart, its comment markers dropped.
fn words(text: &str) -> String {
    text.split_whitespace()
        .filter(|word| *word != "#")
        .collect::<Vec<_>>()
        .join(" ")
}

/// What the workflow's test step does, run in bash as the forge runs it
/// (`bash --noprofile --norc -eo pipefail`), in a scratch workspace with
/// `files` in the project directory and a stub greenshift that records
/// its arguments.
struct TestStep {
    ok: bool,
    stdout: String,
    /// The stub's arguments, if it ran.
    argv: Option<Vec<String>>,
    /// The project directory the step ran in.
    _workspace: tempfile::TempDir,
    project: PathBuf,
}

fn run_test_step(workflow: &serde_json::Value, files: &[(&str, &[u8])]) -> TestStep {
    let run = step(workflow, "test", "Run tests and export data");
    assert_eq!(run["shell"], "bash");
    let script = run["run"].as_str().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let project = match run["working-directory"].as_str() {
        Some(dir) => workspace.path().join(dir),
        None => workspace.path().to_owned(),
    };
    std::fs::create_dir_all(&project).unwrap();
    for (name, content) in files {
        let path = project.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    let temp = workspace.path().join("runner-temp");
    std::fs::create_dir(&temp).unwrap();
    let argv_file = workspace.path().join("argv");
    let stub = temp.join("greenshift");
    std::fs::write(
        &stub,
        "#!/usr/bin/env bash\nprintf '%s\\0' \"$@\" > \"$GREENSHIFT_TEST_ARGV\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = std::process::Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail", "-c", script])
        .current_dir(&project)
        .env("RUNNER_TEMP", &temp)
        .env("GITHUB_WORKSPACE", workspace.path())
        .env("GITHUB_SHA", "f".repeat(40))
        .env("HISTORY_REMOTE", "https://example.invalid/repo.git")
        .env("GREENSHIFT_TEST_ARGV", &argv_file)
        .output()
        .unwrap();
    let argv = std::fs::read(&argv_file).ok().map(|bytes| {
        bytes
            .split(|b| *b == 0)
            .map(|arg| String::from_utf8(arg.to_vec()).unwrap())
            .collect::<Vec<_>>()
    });
    // `printf '%s\0'` ends every argument with a NUL: drop the empty
    // piece after the last.
    let argv = argv.map(|mut argv| {
        assert_eq!(argv.pop().as_deref(), Some(""));
        argv
    });
    TestStep {
        ok: output.status.success(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        argv,
        _workspace: workspace,
        project,
    }
}

/// The arguments greenshift was given after `--`, which it gives `lein
/// test`, checking that what comes before is the workflow's own.
fn lein_args(argv: &[String]) -> Vec<String> {
    let at = argv
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or_else(|| panic!("no -- in {argv:?}"));
    assert_eq!(&argv[..3], ["run", "lein", "--history-remote"], "{argv:?}");
    assert_eq!(argv[at - 2..at], ["--commit".to_owned(), "f".repeat(40)]);
    argv[at + 1..].to_vec()
}

#[test]
fn the_test_step_passes_each_line_of_the_file_as_one_argument() {
    for (extra, repo) in [
        (
            &["--test-args-file", "ci/args"][..],
            (|| project(VAELII)) as fn() -> tempfile::TempDir,
        ),
        (
            &["--project-dir", "vaelii", "--test-args-file", "ci/args"][..],
            || nested("vaelii", VAELII),
        ),
    ] {
        for workflow in &both_forges(extra, repo) {
            // Three arguments, blank lines between (one empty, one only
            // whitespace), and no newline at the end.
            let ran = run_test_step(
                workflow,
                &[(
                    "ci/args",
                    b":integration\n\nvaelii.core-test\n \t \n:only vaelii.x/y",
                )],
            );
            assert!(ran.ok, "{}", ran.stdout);
            assert_eq!(
                lein_args(&ran.argv.unwrap()),
                [":integration", "vaelii.core-test", ":only vaelii.x/y"]
            );
            // Nothing in a line is the shell's: each is one literal argument.
            let lines = [
                "has spaces $(touch x) `touch y` ${HOME}",
                "*",
                "-v",
                "--",
                "'quoted' \"too\"",
                "  padded  ",
                "a\\nb;touch z",
            ];
            let ran = run_test_step(workflow, &[("ci/args", lines.join("\n").as_bytes())]);
            assert!(ran.ok, "{}", ran.stdout);
            assert_eq!(lein_args(&ran.argv.unwrap()), lines);
            for made in ["x", "y", "z"] {
                assert!(!ran.project.join(made).exists(), "{made}");
            }
        }
    }
}

#[test]
fn a_missing_or_empty_arguments_file_fails_the_test_step() {
    for (extra, repo, shown) in [
        (
            &["--test-args-file", "ci/args"][..],
            (|| project(VAELII)) as fn() -> tempfile::TempDir,
            "ci/args",
        ),
        (
            &["--project-dir", "vaelii", "--test-args-file", "ci/args"][..],
            || nested("vaelii", VAELII),
            "vaelii/ci/args",
        ),
    ] {
        for workflow in &both_forges(extra, repo) {
            for (files, why) in [
                (&[][..], "is missing"),
                // Elsewhere than where the step looks is missing too.
                (&[("args", &b"a\n"[..])][..], "is missing"),
                (&[("ci/args/x", &b"a\n"[..])][..], "is missing"),
                (&[("ci/args", &b""[..])][..], "has no arguments"),
                (&[("ci/args", &b"\n\n\n"[..])][..], "has no arguments"),
                (&[("ci/args", &b"  \n\t\n \t "[..])][..], "has no arguments"),
                (&[("ci/args", &b"a\r\nb\r\n"[..])][..], "carriage return"),
                (&[("ci/args", &b"a\0b\n"[..])][..], "NUL"),
            ] {
                let ran = run_test_step(workflow, files);
                assert!(!ran.ok, "{files:?}: {}", ran.stdout);
                assert!(ran.argv.is_none(), "greenshift ran: {files:?}");
                assert!(
                    ran.stdout.contains(&format!("::error::{shown} ")),
                    "{files:?}: {}",
                    ran.stdout
                );
                assert!(ran.stdout.contains(why), "{files:?}: {}", ran.stdout);
                assert!(ran.stdout.contains("--test-args-file"), "{}", ran.stdout);
            }
        }
    }
}

#[test]
fn without_test_args_file_the_test_step_passes_no_lein_arguments() {
    for workflow in &both_forges(&[], || project(VAELII)) {
        let ran = run_test_step(workflow, &[]);
        assert!(ran.ok, "{}", ran.stdout);
        let argv = ran.argv.unwrap();
        assert!(!argv.contains(&"--".to_owned()), "{argv:?}");
        assert_eq!(argv.last().unwrap(), &"f".repeat(40));
    }
}

/// The sha256 of Leiningen 2.12.0's `bin/lein`, which the Forgejo
/// workflow pins.
const LEIN_SHA256: &str = "f8e1266c0c78c08bd4af6e111889ecc316c9dd56d1e8645bbee6c1703d351bc3";
const LEIN_URL: &str = "https://raw.githubusercontent.com/technomancy/leiningen/2.12.0/bin/lein";

#[test]
fn forgejo_installs_lein_itself_and_github_still_uses_setup_clojure() {
    let [github, forgejo] = both_forges(&[], || project(VAELII));
    let (github, forgejo) = (
        serde_json::to_string(&github).unwrap(),
        serde_json::to_string(&forgejo).unwrap(),
    );
    assert!(github.contains("setup-clojure"), "{github}");
    assert!(!forgejo.contains("setup-clojure"), "{forgejo}");
    // Nor in a comment, which the JSON leaves out.
    let dir = project(VAELII);
    init(dir.path(), &forgejo_args()).assert().success();
    let written = read(dir.path(), FORGEJO_WORKFLOW);
    assert!(!written.contains("setup-clojure"), "{written}");
}

/// What the Forgejo workflow's "Set up Leiningen" step does, run in bash
/// as the forge runs it, with `script` for its `run`, and a stub `curl`
/// first on PATH that records its arguments and writes `download` where
/// it is told to: nothing is fetched.
struct LeinStep {
    ok: bool,
    stdout: String,
    /// The stub curl's arguments, if it ran.
    curl: Option<Vec<String>>,
    /// What the step appended to `$GITHUB_PATH`.
    github_path: String,
    /// Every file left under `$RUNNER_TEMP`, with its content.
    temp: Vec<(PathBuf, Vec<u8>)>,
    runner_temp: PathBuf,
    _scratch: tempfile::TempDir,
}

fn lein_step_script(workflow: &serde_json::Value) -> String {
    let lein = step(workflow, "test", "Set up Leiningen");
    assert_eq!(lein["shell"], "bash");
    assert!(lein["uses"].is_null(), "{lein}");
    lein["run"].as_str().unwrap().to_owned()
}

fn run_lein_step(script: &str, download: &[u8]) -> LeinStep {
    let scratch = tempfile::tempdir().unwrap();
    let bin = scratch.path().join("bin");
    let temp = scratch.path().join("runner-temp");
    std::fs::create_dir(&bin).unwrap();
    std::fs::create_dir(&temp).unwrap();
    let download_file = scratch.path().join("download");
    std::fs::write(&download_file, download).unwrap();
    let curl_argv = scratch.path().join("curl-argv");
    let github_path = scratch.path().join("github-path");
    std::fs::write(&github_path, "").unwrap();
    let curl = bin.join("curl");
    std::fs::write(
        &curl,
        concat!(
            "#!/usr/bin/env bash\n",
            "printf '%s\\0' \"$@\" > \"$STUB_CURL_ARGV\"\n",
            "while (($#)); do\n",
            "  if [[ $1 == --output || $1 == -o ]]; then cp \"$STUB_CURL_DOWNLOAD\" \"$2\"; exit 0; fi\n",
            "  shift\n",
            "done\n",
            "echo 'stub curl: no --output' >&2; exit 2\n",
        ),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&curl, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = std::process::Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail", "-c", script])
        .current_dir(scratch.path())
        .env("PATH", path)
        .env("RUNNER_TEMP", &temp)
        .env("GITHUB_PATH", &github_path)
        .env("STUB_CURL_ARGV", &curl_argv)
        .env("STUB_CURL_DOWNLOAD", &download_file)
        .output()
        .unwrap();
    let curl = std::fs::read(&curl_argv).ok().map(|bytes| {
        let mut argv: Vec<String> = bytes
            .split(|b| *b == 0)
            .map(|arg| String::from_utf8(arg.to_vec()).unwrap())
            .collect();
        assert_eq!(argv.pop().as_deref(), Some(""));
        argv
    });
    LeinStep {
        ok: output.status.success(),
        stdout: format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
        curl,
        github_path: std::fs::read_to_string(&github_path).unwrap(),
        temp: snapshot(&temp),
        runner_temp: temp,
        _scratch: scratch,
    }
}

fn forgejo_lein_scripts() -> Vec<String> {
    // The plain workflow and vaelii-lacuna's overlay shape.
    let plain = project(VAELII);
    init(plain.path(), &forgejo_args()).assert().success();
    let overlay = tempfile::tempdir().unwrap();
    std::fs::write(overlay.path().join("overlay.sh"), "#!/bin/sh\n").unwrap();
    init(
        overlay.path(),
        &[
            &forgejo_args()[..],
            &["--setup", "./overlay.sh", "--project-dir", "vaelii"],
        ]
        .concat(),
    )
    .assert()
    .success();
    [plain, overlay]
        .iter()
        .map(|dir| lein_step_script(&yaml(&dir.path().join(FORGEJO_WORKFLOW))))
        .collect()
}

#[test]
fn the_lein_step_pins_exactly_the_real_lein_by_url_and_checksum() {
    for script in forgejo_lein_scripts() {
        assert_eq!(script.matches(LEIN_SHA256).count(), 1, "{script}");
        assert!(script.contains("sha256sum --check --strict"), "{script}");
        assert!(script.starts_with("set -euo pipefail\n"), "{script}");
        // The stub sees the URL and flags the step gives curl.
        let ran = run_lein_step(&script, b"not lein\n");
        let curl = ran.curl.unwrap();
        assert!(curl.contains(&LEIN_URL.to_owned()), "{curl:?}");
        let joined = curl.join(" ");
        for flag in [
            "--fail",
            "--location",
            "--retry 3",
            "--proto =https",
            "--proto-redir =https",
            "--tlsv1.2",
        ] {
            assert!(joined.contains(flag), "{flag}: {joined}");
        }
    }
}

#[test]
fn a_lein_download_not_matching_the_pin_fails_closed() {
    for script in forgejo_lein_scripts() {
        for download in [&b"#!/bin/sh\necho tampered\n"[..], b""] {
            let ran = run_lein_step(&script, download);
            assert!(!ran.ok, "{}", ran.stdout);
            assert!(ran.curl.is_some(), "the stub was not used: {}", ran.stdout);
            assert!(
                ran.stdout
                    .contains("::error::Leiningen 2.12.0 does not match its pinned SHA-256"),
                "{}",
                ran.stdout
            );
            // Nothing installed, nothing left behind, nothing on PATH.
            assert!(ran.temp.is_empty(), "{:?}", ran.temp);
            assert_eq!(ran.github_path, "");
            assert!(!ran.stdout.contains("tampered"), "{}", ran.stdout);
        }
    }
}

#[test]
fn a_lein_download_matching_the_pin_is_installed_on_the_path_and_run() {
    use sha2::{Digest, Sha256};
    // The real lein is not fetched: the step's pin is swapped for the
    // checksum of a stand-in, so that this shows the checksum is the
    // only gate and what happens once it passes.
    let stand_in = b"#!/usr/bin/env bash\necho \"stand-in lein $*\"\n";
    let sha256: String = Sha256::digest(stand_in)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    for script in forgejo_lein_scripts() {
        let script = script.replacen(LEIN_SHA256, &sha256, 1);
        let ran = run_lein_step(&script, stand_in);
        assert!(ran.ok, "{}", ran.stdout);
        let dir = ran.runner_temp.join("lein-bin");
        assert_eq!(ran.github_path, format!("{}\n", dir.display()));
        assert_eq!(
            ran.temp,
            vec![(PathBuf::from("lein-bin/lein"), stand_in.to_vec())]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("lein"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111, "{mode:o}");
        }
        // `lein version`, which bootstraps the standalone jar.
        assert!(
            ran.stdout.contains("stand-in lein version"),
            "{}",
            ran.stdout
        );
    }
}

#[test]
fn ci_without_a_checksum_says_how_to_fetch_it() {
    let dir = project(VAELII);
    let fetch = "curl -fsSL https://github.com/paceheart/greenshift/releases/download/v0.6.3/\
                 greenshift-v0.6.3-x86_64-unknown-linux-musl.sha256 | cut -d ' ' -f 1";
    for forge in ["github", "forgejo"] {
        let out = init(dir.path(), &["--ci", forge, "--release", "v0.6.3"])
            .assert()
            .code(2);
        let stderr = String::from_utf8(out.get_output().stderr.clone()).unwrap();
        assert!(stderr.contains("--sha256"), "{stderr}");
        assert!(stderr.contains(fetch), "{forge}: {stderr}");
    }
    // With no release, the command is shown for the TAG to be given.
    let out = init(dir.path(), &["--ci"]).assert().code(2);
    let stderr = String::from_utf8(out.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("--release and --sha256"), "{stderr}");
    assert!(
        stderr.contains("releases/download/TAG/greenshift-TAG-x86_64-unknown-linux-musl.sha256"),
        "{stderr}"
    );
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert_eq!(snapshot(dir.path()).len(), 1, "nothing written");
}

#[test]
fn ci_with_a_checksum_but_no_release_asks_for_the_release_alone() {
    let dir = project(VAELII);
    let out = init(dir.path(), &["--ci", "--sha256", SHA256])
        .assert()
        .code(2);
    let stderr = String::from_utf8(out.get_output().stderr.clone()).unwrap();
    assert!(stderr.contains("--ci needs --release too"), "{stderr}");
    assert!(!stderr.contains("curl"), "{stderr}");
    assert_eq!(snapshot(dir.path()).len(), 1, "nothing written");
}

#[test]
fn the_github_workflow_pins_the_current_releases() {
    for extra in [&[][..], &["--test-args-file", "ci/args", "--setup", "make"]] {
        let dir = project(VAELII);
        init(dir.path(), &[&ci_args()[..], extra].concat())
            .assert()
            .success();
        let written = read(dir.path(), WORKFLOW);
        assert_eq!(action_pins::assert_current("init lein", &written), 8);
    }
}

/// The workflow `init lein --ci <forge>` writes in `dir`, as JSON and as
/// text.
fn written(dir: &Path, forge: &str) -> (serde_json::Value, String) {
    let path = if forge == "forgejo" {
        FORGEJO_WORKFLOW
    } else {
        WORKFLOW
    };
    init(
        dir,
        &["--ci", forge, "--release", RELEASE, "--sha256", SHA256],
    )
    .assert()
    .success();
    (yaml(&dir.join(path)), words(&read(dir, path)))
}

/// Run git in `dir`, as a scratch identity, and assert it succeeds.
fn git_in(dir: &Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn with_no_origin_head_the_one_of_origin_main_and_master_there_is_is_taken() {
    let ci = ["--ci", "--release", RELEASE, "--sha256", SHA256];
    let note = "git remote set-head origin --auto";
    // No git at all: main is a guess, and init says so on stdout.
    let dir = project(VAELII);
    init(dir.path(), &ci)
        .assert()
        .success()
        .stdout(predicate::str::contains(note));
    // A clone with no origin/HEAD and origin/master alone: master, no
    // guess; with origin/main as well, main, a guess again.
    for (refs, want, guessed) in [
        (&["master"][..], "master", false),
        (&["master", "main"], "main", true),
    ] {
        let dir = project(VAELII);
        git_in(dir.path(), &["init", "--quiet", "--initial-branch", "work"]);
        git_in(
            dir.path(),
            &["commit", "--quiet", "--allow-empty", "-m", "first"],
        );
        for branch in refs {
            git_in(
                dir.path(),
                &[
                    "update-ref",
                    &format!("refs/remotes/origin/{branch}"),
                    "HEAD",
                ],
            );
        }
        let out = init(dir.path(), &ci).assert().success();
        let stdout = String::from_utf8(out.get_output().stdout.clone()).unwrap();
        assert_eq!(stdout.contains(note), guessed, "{refs:?}: {stdout}");
        assert_eq!(
            yaml(&dir.path().join(WORKFLOW))["on"]["push"]["branches"],
            serde_json::json!([want]),
            "{refs:?}"
        );
    }
}

#[test]
fn with_no_test_workflow_filter_pushes_run_on_the_default_branch_alone() {
    for forge in ["github", "forgejo"] {
        // No git to name the default branch: main, and the header says
        // it was taken for it.
        let dir = project(VAELII);
        let (workflow, text) = written(dir.path(), forge);
        assert_eq!(
            workflow["on"]["push"]["branches"],
            serde_json::json!(["main"]),
            "{forge}"
        );
        assert!(
            text.contains(
                "It runs on pushes to main (taken for the default branch, which git could not name"
            ),
            "{forge}: {text}"
        );
        // A clone whose origin/HEAD names trunk.
        let dir = project(VAELII);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "--quiet"]);
        git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/trunk",
        ]);
        let (workflow, text) = written(dir.path(), forge);
        assert_eq!(
            workflow["on"]["push"]["branches"],
            serde_json::json!(["trunk"]),
            "{forge}"
        );
        assert!(
            text.contains("It runs on pushes to trunk (the default branch, as the repository's test workflows have no one push branch filter for init to copy)"),
            "{forge}: {text}"
        );
        assert_eq!(workflow["on"]["workflow_dispatch"], serde_json::Value::Null);
        assert!(workflow["on"]["pull_request"].is_null());
    }
}

/// A clone, with `origin/HEAD` naming `branch`.
fn clone_whose_origin_head_names(branch: &str) -> tempfile::TempDir {
    let dir = project(VAELII);
    git_in(dir.path(), &["init", "--quiet"]);
    git_in(
        dir.path(),
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            &format!("refs/remotes/origin/{branch}"),
        ],
    );
    dir
}

/// What init writes on stdout for `args` in `dir`, as it succeeds.
fn init_stdout(dir: &Path, args: &[&str]) -> String {
    let out = init(dir, args).assert().success();
    String::from_utf8(out.get_output().stdout.clone()).unwrap()
}

/// The one line of `stdout` that says the default branch.
fn default_branch_line(stdout: &str) -> &str {
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("default branch: "))
        .collect();
    match lines.as_slice() {
        [line] => line,
        _ => panic!("not one default branch line: {stdout}"),
    }
}

/// What init adds to the line when git named the default branch.
const HINT: &str =
    "; if that is not the default branch, init again with --default-branch NAME and --force";

/// #95: a mirror's `origin/HEAD` may name a branch that is not the forge's
/// default; init says which branch it took, and from where, on every run.
#[test]
fn init_says_which_default_branch_it_took_and_from_where() {
    for args in [&ci_args()[..], &forgejo_args()] {
        let dir = clone_whose_origin_head_names("agent/first-draft");
        let stdout = init_stdout(dir.path(), args);
        assert_eq!(
            default_branch_line(&stdout),
            format!("greenshift: default branch: agent/first-draft (from origin/HEAD){HINT}"),
            "{args:?}"
        );
        // A clone with no origin/HEAD and origin/master alone.
        let dir = project(VAELII);
        git_in(dir.path(), &["init", "--quiet", "--initial-branch", "work"]);
        git_in(
            dir.path(),
            &["commit", "--quiet", "--allow-empty", "-m", "first"],
        );
        git_in(
            dir.path(),
            &["update-ref", "refs/remotes/origin/master", "HEAD"],
        );
        let stdout = init_stdout(dir.path(), args);
        assert_eq!(
            default_branch_line(&stdout),
            format!(
                "greenshift: default branch: master (from origin/master, as there is no \
                 origin/HEAD){HINT}"
            ),
            "{args:?}"
        );
        // No git at all: a guess, said on the same line.
        let dir = project(VAELII);
        let stdout = init_stdout(dir.path(), args);
        let line = default_branch_line(&stdout);
        assert!(
            line.starts_with(
                "greenshift: default branch: main (guessed): git names no default branch here"
            ),
            "{args:?}: {line}"
        );
        assert!(
            line.contains("or init again with --default-branch NAME and --force"),
            "{args:?}: {line}"
        );
    }
    // A branch git names is shown escaped, as text from outside is.
    let dir = clone_whose_origin_head_names("agent/\u{202e}tfard");
    let stdout = init_stdout(dir.path(), &ci_args());
    assert_eq!(
        default_branch_line(&stdout),
        format!(r"greenshift: default branch: agent/\u{{202e}}tfard (from origin/HEAD){HINT}")
    );
    // So is a branch a guessed line copies from a test workflow's filter.
    let dir = project(VAELII);
    let workflows = dir.path().join(".github/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(
        workflows.join("test.yml"),
        "on:\n  push:\n    branches: [agent/\u{202e}x]\njobs: {}\n",
    )
    .unwrap();
    let stdout = init_stdout(dir.path(), &ci_args());
    let line = default_branch_line(&stdout);
    assert!(
        line.contains(r"runs on pushes to agent/\u{202e}x and main;"),
        "{line}"
    );
    assert!(!line.contains('\u{202e}'), "{line}");
    // Without --ci, init writes no workflow and takes no default branch.
    let dir = clone_whose_origin_head_names("agent/first-draft");
    let stdout = init_stdout(dir.path(), &[]);
    assert!(!stdout.contains("default branch"), "{stdout}");
}

#[test]
fn default_branch_overrides_origin_head_and_the_header_asks_for_it_again() {
    let again = "# Give it the same --default-branch too, or the new workflow goes without it.\n";
    for (args, path) in [
        (&ci_args()[..], WORKFLOW),
        (&forgejo_args()[..], FORGEJO_WORKFLOW),
    ] {
        let dir = clone_whose_origin_head_names("agent/first-draft");
        let stdout = init_stdout(dir.path(), &[args, &["--default-branch", "trunk"]].concat());
        assert_eq!(
            default_branch_line(&stdout),
            "greenshift: default branch: trunk (from --default-branch)",
            "{args:?}"
        );
        assert!(!stdout.contains("agent/first-draft"), "{args:?}: {stdout}");
        assert_eq!(
            yaml(&dir.path().join(path))["on"]["push"]["branches"],
            serde_json::json!(["trunk"]),
            "{args:?}"
        );
        assert!(read(dir.path(), path).contains(again), "{args:?}");
        // Without the flag, origin/HEAD's branch, and no such line.
        let dir = clone_whose_origin_head_names("agent/first-draft");
        init_stdout(dir.path(), args);
        assert!(!read(dir.path(), path).contains(again), "{args:?}");
    }
    // A copied push filter gets the given branch added, as the default.
    let dir = clone_whose_origin_head_names("agent/first-draft");
    let workflows = dir.path().join(".github/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(
        workflows.join("test.yml"),
        "on:\n  push:\n    branches: [main, develop]\njobs: {}\n",
    )
    .unwrap();
    init_stdout(
        dir.path(),
        &[&ci_args()[..], &["--default-branch", "trunk"]].concat(),
    );
    assert_eq!(
        yaml(&dir.path().join(WORKFLOW))["on"]["push"]["branches"],
        serde_json::json!(["main", "develop", "trunk"])
    );
    let text = read(dir.path(), WORKFLOW);
    assert!(
        text.contains("and added trunk, the default\n# branch, so that pushes there"),
        "{text}"
    );
    assert!(text.contains(again), "{text}");
    // It needs --ci, and a name that can go into the workflow.
    let dir = project(VAELII);
    for bad in [
        &["--default-branch", "trunk"][..],
        &[&ci_args()[..], &["--default-branch", ""]].concat(),
        &[&ci_args()[..], &["--default-branch", "two words"]].concat(),
        &[&ci_args()[..], &["--default-branch", "x@y"]].concat(),
    ] {
        init(dir.path(), bad).assert().code(2);
    }
    // The refusal says what a name may not hold, a byte order mark too.
    init(
        dir.path(),
        &[&ci_args()[..], &["--default-branch", "x\u{feff}"]].concat(),
    )
    .assert()
    .code(2)
    .stderr(predicate::str::contains(
        "no whitespace, `@`, control character, U+FEFF, U+FFFE or U+FFFF",
    ));
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert!(!dir.path().join(".github").exists());
}

/// A given default branch is no guess, even where git names none.
#[test]
fn default_branch_given_where_git_names_none_is_no_guess() {
    let dir = project(VAELII);
    let stdout = init_stdout(
        dir.path(),
        &[&ci_args()[..], &["--default-branch", "trunk"]].concat(),
    );
    assert_eq!(
        default_branch_line(&stdout),
        "greenshift: default branch: trunk (from --default-branch)"
    );
    assert_eq!(
        yaml(&dir.path().join(WORKFLOW))["on"]["push"]["branches"],
        serde_json::json!(["trunk"])
    );
    let header = read(dir.path(), WORKFLOW).replace("\n# ", " ");
    assert!(!header.contains("could not name"), "{header}");
    assert!(
        header.contains("the default branch, as the repository's"),
        "{header}"
    );
}

/// A clone whose `origin` is a GitHub mirror with `origin/HEAD` naming
/// `agent/first-draft`, and with a second remote, `name` at `url`, whose
/// HEAD names `head`.
fn mirror_clone_with_remote(name: &str, url: &str, head: &str) -> tempfile::TempDir {
    let dir = clone_whose_origin_head_names("agent/first-draft");
    git_in(
        dir.path(),
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/example-org/mirror.git",
        ],
    );
    git_in(dir.path(), &["remote", "add", name, url]);
    git_in(
        dir.path(),
        &[
            "symbolic-ref",
            &format!("refs/remotes/{name}/HEAD"),
            &format!("refs/remotes/{name}/{head}"),
        ],
    );
    dir
}

/// #95: a mirror `origin` whose HEAD names another branch loses to the
/// remote on the `--ci` forge, and else to the branch's push remote.
#[test]
fn the_remote_on_the_ci_forge_or_the_push_remote_names_the_default_branch() {
    // A Forgejo remote beside a GitHub mirror: --ci forgejo takes the
    // Forgejo remote's HEAD, --ci github the mirror's.
    let forge_url = "https://forge.example.org/team/project.git";
    let dir = mirror_clone_with_remote("forge", forge_url, "main");
    let stdout = init_stdout(dir.path(), &forgejo_args());
    assert_eq!(
        default_branch_line(&stdout),
        format!("greenshift: default branch: main (from forge/HEAD, the remote on the --ci forge){HINT}")
    );
    assert_eq!(
        yaml(&dir.path().join(FORGEJO_WORKFLOW))["on"]["push"]["branches"],
        serde_json::json!(["main"])
    );
    let dir = mirror_clone_with_remote("forge", forge_url, "main");
    let stdout = init_stdout(dir.path(), &ci_args());
    assert_eq!(
        default_branch_line(&stdout),
        format!("greenshift: default branch: agent/first-draft (from origin/HEAD){HINT}")
    );
    // With no remote on the forge, the branch's push remote is taken
    // over origin.
    let dir = mirror_clone_with_remote("upstream", "../elsewhere.git", "trunk");
    git_in(dir.path(), &["config", "remote.pushDefault", "upstream"]);
    let stdout = init_stdout(dir.path(), &forgejo_args());
    assert_eq!(
        default_branch_line(&stdout),
        format!(
            "greenshift: default branch: trunk (from upstream/HEAD, the branch's push remote){HINT}"
        )
    );
    // The remote on the forge comes first, push remote or not; with no
    // HEAD there, the one of its main and master there is.
    let dir = mirror_clone_with_remote("upstream", "../elsewhere.git", "trunk");
    git_in(dir.path(), &["config", "remote.pushDefault", "upstream"]);
    git_in(dir.path(), &["remote", "add", "forge", forge_url]);
    git_in(
        dir.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "first"],
    );
    git_in(
        dir.path(),
        &["update-ref", "refs/remotes/forge/develop", "HEAD"],
    );
    git_in(
        dir.path(),
        &["update-ref", "refs/remotes/forge/master", "HEAD"],
    );
    let stdout = init_stdout(dir.path(), &forgejo_args());
    assert_eq!(
        default_branch_line(&stdout),
        format!(
            "greenshift: default branch: master (from forge/master, the remote on the --ci \
             forge, as there is no forge/HEAD){HINT}"
        )
    );
}

/// #108: under `--ci forgejo`, a mirror on GitLab or Bitbucket is not the
/// remote on the forge, push remote or not: the Forgejo remote names the
/// default branch, and with none, the mirror is taken as what it is.
#[test]
fn a_gitlab_or_bitbucket_mirror_is_not_the_remote_on_the_forgejo_forge() {
    for mirror in [
        "https://gitlab.com/example-team/project.git",
        "git@bitbucket.org:example-team/project.git",
    ] {
        let dir = mirror_clone_with_remote("mirror", mirror, "trunk");
        git_in(dir.path(), &["config", "remote.pushDefault", "mirror"]);
        git_in(
            dir.path(),
            &[
                "remote",
                "add",
                "forge",
                "https://forge.example.org/team/project.git",
            ],
        );
        git_in(
            dir.path(),
            &[
                "symbolic-ref",
                "refs/remotes/forge/HEAD",
                "refs/remotes/forge/main",
            ],
        );
        let stdout = init_stdout(dir.path(), &forgejo_args());
        assert_eq!(
            default_branch_line(&stdout),
            format!(
                "greenshift: default branch: main (from forge/HEAD, the remote on the --ci \
                 forge){HINT}"
            ),
            "{mirror}"
        );
        // With no Forgejo remote, the mirror is the branch's push remote,
        // and init says so rather than that it is on the forge.
        let dir = mirror_clone_with_remote("mirror", mirror, "trunk");
        git_in(dir.path(), &["config", "remote.pushDefault", "mirror"]);
        let stdout = init_stdout(dir.path(), &forgejo_args());
        assert_eq!(
            default_branch_line(&stdout),
            format!(
                "greenshift: default branch: trunk (from mirror/HEAD, the branch's push \
                 remote){HINT}"
            ),
            "{mirror}"
        );
    }
}

#[test]
fn pushes_run_on_the_branches_the_test_workflow_filters_pushes_to() {
    // vaelii's test.yml, in short, and a release workflow that is not a
    // test workflow and is not read.
    let test_yml = "name: test\non:\n  push:\n    branches: [main, develop]\n  pull_request:\n\
                    \n  workflow_dispatch:\njobs: {}\n";
    let release_yml = "on:\n  push:\n    branches: [release]\njobs: {}\n";
    for (forge, dir_name) in [("github", ".github"), ("forgejo", ".forgejo")] {
        let dir = project(VAELII);
        let workflows = dir.path().join(dir_name).join("workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("test.yml"), test_yml).unwrap();
        std::fs::write(workflows.join("release.yml"), release_yml).unwrap();
        let (workflow, text) = written(dir.path(), forge);
        assert_eq!(
            workflow["on"]["push"]["branches"],
            serde_json::json!(["main", "develop"]),
            "{forge}"
        );
        assert!(
            text.contains(&format!(
                "It runs on pushes to main and develop (as {dir_name}/workflows/test.yml does: \
                 init copied its push branch filter)"
            )),
            "{forge}: {text}"
        );
        // Run again, it finds its own workflow as it would write it.
        init(
            dir.path(),
            &["--ci", forge, "--release", RELEASE, "--sha256", SHA256],
        )
        .assert()
        .success()
        .stdout(predicate::str::contains("nothing to change"));
        // A block list, quoted, reads the same.
        std::fs::write(
            workflows.join("test.yml"),
            "on:\n  push:\n    branches:\n      - 'main'\n      - \"release/**\"\n",
        )
        .unwrap();
        init(
            dir.path(),
            &[
                "--ci",
                forge,
                "--release",
                RELEASE,
                "--sha256",
                SHA256,
                "--force",
            ],
        )
        .assert()
        .success();
        let path = dir.path().join(dir_name).join("workflows/greenshift.yml");
        assert_eq!(
            yaml(&path)["on"]["push"]["branches"],
            serde_json::json!(["main", "release/**"]),
            "{forge}"
        );
    }
}

/// #107: a copied filter holding a pattern is not called a list of
/// branches: the header and the guessed default branch's line say the
/// pushes run on the branches matching the filter.
#[test]
fn a_copied_filter_with_patterns_is_called_a_filter_not_branches() {
    let filter = "main, release/** and !release/old";
    for (forge, dir_name) in [("github", ".github"), ("forgejo", ".forgejo")] {
        let dir = project(VAELII);
        let workflows = dir.path().join(dir_name).join("workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(
            workflows.join("test.yml"),
            "on:\n  push:\n    branches: [main, 'release/**', '!release/old']\njobs: {}\n",
        )
        .unwrap();
        let stdout = init_stdout(
            dir.path(),
            &["--ci", forge, "--release", RELEASE, "--sha256", SHA256],
        );
        let path = if forge == "forgejo" {
            FORGEJO_WORKFLOW
        } else {
            WORKFLOW
        };
        let text = words(&read(dir.path(), path));
        assert!(
            text.contains(&format!(
                "It runs on pushes to branches matching the filter {filter} (as \
                 {dir_name}/workflows/test.yml does: init copied its push branch filter)"
            )),
            "{forge}: {text}"
        );
        assert!(
            default_branch_line(&stdout).contains(&format!(
                "runs on pushes to branches matching the filter {filter};"
            )),
            "{forge}: {stdout}"
        );
    }
}

/// #97: `--branches` sets the branches pushes run on, over a copied
/// filter, and the header asks for it again, so that init run again with
/// the same flags writes the same workflow.
#[test]
fn branches_set_the_pushed_branches_and_the_header_asks_for_them_again() {
    let again = "# Give it the same --branches too, or the new workflow goes without it.\n";
    for (args, path, dir_name) in [
        (&ci_args()[..], WORKFLOW, ".github"),
        (&forgejo_args()[..], FORGEJO_WORKFLOW, ".forgejo"),
    ] {
        let dir = clone_whose_origin_head_names("trunk");
        let workflows = dir.path().join(dir_name).join("workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(
            workflows.join("test.yml"),
            "on:\n  push:\n    branches: [main, develop]\njobs: {}\n",
        )
        .unwrap();
        let flags = [
            args,
            &["--branches", "develop", "--branches", "release-next"],
        ]
        .concat();
        let stdout = init_stdout(dir.path(), &flags);
        assert_eq!(
            default_branch_line(&stdout),
            format!("greenshift: default branch: trunk (from origin/HEAD){HINT}")
        );
        assert_eq!(
            yaml(&dir.path().join(path))["on"]["push"]["branches"],
            serde_json::json!(["develop", "release-next", "trunk"]),
            "{args:?}"
        );
        let text = read(dir.path(), path);
        assert!(text.contains(again), "{text}");
        assert!(
            text.replace("\n# ", " ").contains(
                "It runs on pushes to develop, release-next and trunk (from --branches, and \
                 added trunk, the default branch, so that pushes there run and publish the \
                 history)"
            ),
            "{text}"
        );
        // The same flags again: nothing to change.
        init(dir.path(), &flags)
            .assert()
            .success()
            .stdout(predicate::str::contains("nothing to change"));
        // With --default-branch, both are asked for; a branch given twice
        // is listed once, and the default branch among them stays put.
        let dir = clone_whose_origin_head_names("trunk");
        let flags = [
            args,
            &[
                "--branches",
                "main",
                "--branches",
                "develop",
                "--branches",
                "main",
                "--default-branch",
                "main",
            ],
        ]
        .concat();
        init_stdout(dir.path(), &flags);
        assert_eq!(
            yaml(&dir.path().join(path))["on"]["push"]["branches"],
            serde_json::json!(["main", "develop"]),
            "{args:?}"
        );
        let text = read(dir.path(), path);
        assert!(
            text.contains(
                "# Give it the same --default-branch and --branches too, or the new workflow\n# \
                 goes without them.\n"
            ),
            "{text}"
        );
        assert!(
            text.replace("\n# ", " ")
                .contains("It runs on pushes to main and develop (from --branches)"),
            "{text}"
        );
        init(dir.path(), &flags)
            .assert()
            .success()
            .stdout(predicate::str::contains("nothing to change"));
    }
    // It needs --ci, and names that can go into the workflow.
    let dir = project(VAELII);
    for bad in [
        &["--branches", "main"][..],
        &[&ci_args()[..], &["--branches", ""]].concat(),
        &[&ci_args()[..], &["--branches", "two words"]].concat(),
    ] {
        init(dir.path(), bad).assert().code(2);
    }
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert!(!dir.path().join(".github").exists());
}

/// #104: a branch name that GitHub or Forgejo would read in `branches`
/// as filter syntax (a leading `!`, or a pattern character) would match
/// other branches than the one it names, or none: it is refused, from
/// the command line and from git, with the reason said.
#[test]
fn a_branch_name_with_filter_syntax_is_refused_with_the_reason() {
    let reason = "GitHub and Forgejo read in a push branch filter as pattern syntax";
    let dir = project(VAELII);
    for (flag, name) in [
        ("--default-branch", "!main"),
        ("--default-branch", "v*"),
        ("--default-branch", "what?"),
        ("--branches", "fix+more"),
        ("--branches", "rel[1]"),
        ("--branches", "rel]"),
        ("--branches", r"a\b"),
    ] {
        init(dir.path(), &[&ci_args()[..], &[flag, name]].concat())
            .assert()
            .code(2)
            .stderr(predicate::str::contains(reason));
    }
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
    assert!(!dir.path().join(".github").exists());
    // A `!` or `+` within a name is a plain character.
    let dir = project(VAELII);
    init_stdout(
        dir.path(),
        &[
            &ci_args()[..],
            &["--default-branch", "wow!", "--branches", "c"],
        ]
        .concat(),
    );
    assert_eq!(
        yaml(&dir.path().join(WORKFLOW))["on"]["push"]["branches"],
        serde_json::json!(["c", "wow!"])
    );
    // A remote HEAD naming such a branch is not taken, and init says why.
    for head in ["!main", "+hotfix"] {
        let dir = clone_whose_origin_head_names(head);
        let stdout = init_stdout(dir.path(), &ci_args());
        assert!(
            stdout.contains(&format!(
                "greenshift: note: origin/HEAD names {head}, which {reason}, not as that \
                 branch alone, so init does not take it for the default branch"
            )),
            "{head}: {stdout}"
        );
        let line = default_branch_line(&stdout);
        assert!(
            line.starts_with("greenshift: default branch: main (guessed)"),
            "{head}: {stdout}"
        );
        // origin/HEAD is there, refused: the guess does not say it is not.
        assert!(!line.contains("no origin/HEAD"), "{head}: {line}");
        assert!(
            line.contains("git names no default branch init can take here (see the note above)"),
            "{head}: {line}"
        );
        // Nor does the header say git could not name one.
        let header = read(dir.path(), WORKFLOW).replace("\n# ", " ");
        assert!(!header.contains("could not name"), "{head}: {header}");
        assert!(
            header.contains("taken for the default branch, which git named none init can take, as"),
            "{head}: {header}"
        );
        assert_eq!(
            yaml(&dir.path().join(WORKFLOW))["on"]["push"]["branches"],
            serde_json::json!(["main"]),
            "{head}"
        );
    }
    // A test workflow's filter holds patterns, and is copied as it is.
    let dir = clone_whose_origin_head_names("main");
    let workflows = dir.path().join(".github/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(
        workflows.join("test.yml"),
        "on:\n  push:\n    branches: [main, 'release/**', '!release/old']\njobs: {}\n",
    )
    .unwrap();
    init_stdout(dir.path(), &ci_args());
    assert_eq!(
        yaml(&dir.path().join(WORKFLOW))["on"]["push"]["branches"],
        serde_json::json!(["main", "release/**", "!release/old"])
    );
}

/// A remote HEAD naming a branch `branch_ok` refuses for a reason other
/// than filter syntax (here, `@`, which git allows but init does not, as
/// the header could take it for a placeholder) is refused the same way:
/// init says why, on its own line, and the guess does not say there is
/// no such HEAD when there is one, just an unusable one.
#[test]
fn a_remote_head_naming_an_otherwise_unusable_branch_is_refused_with_the_reason() {
    let dir = clone_whose_origin_head_names("rel@1");
    let stdout = init_stdout(dir.path(), &ci_args());
    assert!(
        stdout.contains(
            "greenshift: note: origin/HEAD names rel@1, which cannot go into the workflow as \
             it is (not 1 to 255 bytes, or with whitespace, `@`, a control character, U+FEFF, \
             U+FFFE or U+FFFF), so init does not take it for the default branch"
        ),
        "{stdout}"
    );
    let line = default_branch_line(&stdout);
    assert!(
        line.starts_with("greenshift: default branch: main (guessed)"),
        "{line}"
    );
    // origin/HEAD is there, refused: the guess does not say it is not.
    assert!(!line.contains("no origin/HEAD"), "{line}");
    assert!(line.contains("(see the note above)"), "{line}");
    assert_eq!(
        yaml(&dir.path().join(WORKFLOW))["on"]["push"]["branches"],
        serde_json::json!(["main"])
    );
    // With --branches, the header does not say git could not name it.
    let dir = clone_whose_origin_head_names("rel@1");
    init_stdout(
        dir.path(),
        &[&ci_args()[..], &["--branches", "develop"]].concat(),
    );
    let header = read(dir.path(), WORKFLOW).replace("\n# ", " ");
    assert!(!header.contains("could not name"), "{header}");
    assert!(
        header
            .contains("the default branch as far as init can tell (git named none init can take)"),
        "{header}"
    );
}

/// When more than one remote's `HEAD` is refused, init notes each on its
/// own line, and the guess's parenthetical points at all of them, not
/// just the one.
#[test]
fn two_refused_remote_heads_are_both_noted_and_the_guess_says_notes_plural() {
    let dir = project(VAELII);
    git_in(dir.path(), &["init", "--quiet"]);
    git_in(
        dir.path(),
        &["remote", "add", "upstream", "../elsewhere.git"],
    );
    git_in(dir.path(), &["config", "remote.pushDefault", "upstream"]);
    git_in(
        dir.path(),
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/!main",
        ],
    );
    git_in(
        dir.path(),
        &[
            "symbolic-ref",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/!also",
        ],
    );
    let stdout = init_stdout(dir.path(), &ci_args());
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.contains("which GitHub and Forgejo read"))
            .count(),
        2,
        "{stdout}"
    );
    let line = default_branch_line(&stdout);
    assert!(line.contains("(see the notes above)"), "{line}");
    assert!(!line.contains("(see the note above)"), "{line}");
}

/// #96: a test workflow with no push branch filter runs on every branch,
/// so another one's filter is not the project's CI's and is not copied.
#[test]
fn a_test_workflow_with_no_branch_filter_keeps_another_ones_from_being_copied() {
    for unfiltered in [
        "name: tests\non: [push, pull_request, workflow_dispatch]\njobs: {}\n",
        "on:\n  push:\n  pull_request:\njobs: {}\n",
        "on: push\njobs: {}\n",
    ] {
        let dir = project(VAELII);
        let workflows = dir.path().join(".github/workflows");
        std::fs::create_dir_all(&workflows).unwrap();
        std::fs::write(workflows.join("test.yml"), unfiltered).unwrap();
        // Its `name:` has no `test` in it: the file name is what counts.
        std::fs::write(
            workflows.join("ci.yml"),
            "name: Report probe\non:\n  push:\n    branches: [main, stale-pin]\njobs: {}\n",
        )
        .unwrap();
        let (workflow, text) = written(dir.path(), "github");
        assert_eq!(
            workflow["on"]["push"]["branches"],
            serde_json::json!(["main"]),
            "{unfiltered}"
        );
        assert!(
            text.contains(
                "as the repository's test workflows have no one push branch filter for init to copy"
            ),
            "{text}"
        );
    }
}

#[test]
fn test_workflows_whose_filters_differ_run_on_the_default_branch_and_say_why() {
    let dir = project(VAELII);
    let workflows = dir.path().join(".github/workflows");
    std::fs::create_dir_all(&workflows).unwrap();
    std::fs::write(
        workflows.join("test.yml"),
        "on:\n  push:\n    branches: [main, develop]\njobs: {}\n",
    )
    .unwrap();
    std::fs::write(
        workflows.join("ci.yml"),
        "on:\n  push:\n    branches: [main]\njobs: {}\n",
    )
    .unwrap();
    let (workflow, text) = written(dir.path(), "github");
    assert_eq!(
        workflow["on"]["push"]["branches"],
        serde_json::json!(["main"])
    );
    // Both limit their pushes: the header must not say none does.
    assert!(
        text.contains(
            "as the repository's test workflows have no one push branch filter for init to copy"
        ),
        "{text}"
    );
    assert!(!text.contains("no test workflow whose pushes"), "{text}");
}

#[test]
fn the_test_job_times_out_and_a_push_cancels_its_branchs_run_but_on_the_default_branch() {
    for forge in ["github", "forgejo"] {
        let dir = project(VAELII);
        let (workflow, text) = written(dir.path(), forge);
        let test = &workflow["jobs"]["test"];
        assert_eq!(test["timeout-minutes"], 120, "{forge}");
        assert_eq!(
            test["concurrency"],
            serde_json::json!({
                "group": "greenshift-test-${{ github.ref }}",
                "cancel-in-progress": "${{ github.ref != format('refs/heads/{0}', github.event.repository.default_branch) }}"
            }),
            "{forge}"
        );
        assert!(
            text.contains("The test job stops after 120 minutes"),
            "{forge}: {text}"
        );
        // GitHub follows the job's group; Forgejo follows one only for a
        // whole workflow, and the header says what holds there.
        // On GitHub, the group keeps one run waiting: a newer push there
        // replaces it, so not every default-branch run publishes.
        let github_claim = "A push cancels its branch's run still going, but on the default \
                            branch, where a run that has started goes on to publish; there a \
                            newer push replaces only a run still waiting to start.";
        let forgejo_says = "has no effect on Forgejo, which follows `concurrency` only for a \
                            whole workflow: a push there may cancel the run still going on its \
                            branch, the default branch's too";
        if forge == "forgejo" {
            assert!(!text.contains(github_claim), "{text}");
            assert!(text.contains(forgejo_says), "{text}");
        } else {
            assert!(text.contains(github_claim), "{text}");
            assert!(!text.contains(forgejo_says), "{text}");
        }
        // The publisher keeps its own group, never cancelled.
        assert_eq!(
            workflow["jobs"]["publish"]["concurrency"]["cancel-in-progress"],
            false
        );
        let dir = project(VAELII);
        init(
            dir.path(),
            &[
                "--ci",
                forge,
                "--release",
                RELEASE,
                "--sha256",
                SHA256,
                "--timeout-minutes",
                "45",
            ],
        )
        .assert()
        .success();
        let path = if forge == "forgejo" {
            FORGEJO_WORKFLOW
        } else {
            WORKFLOW
        };
        assert_eq!(
            yaml(&dir.path().join(path))["jobs"]["test"]["timeout-minutes"],
            45
        );
        let text = words(&read(dir.path(), path));
        assert!(
            text.contains("Give it the same --timeout-minutes too"),
            "{text}"
        );
        assert!(
            text.contains("The test job stops after 45 minutes"),
            "{text}"
        );
    }
    let dir = project(VAELII);
    for bad in ["0", "-1", "abc", "", "1.5"] {
        init(
            dir.path(),
            &[
                "--ci",
                "--release",
                RELEASE,
                "--sha256",
                SHA256,
                "--timeout-minutes",
                bad,
            ],
        )
        .assert()
        .code(2);
    }
    init(dir.path(), &["--timeout-minutes", "45"])
        .assert()
        .code(2);
    assert_eq!(read(dir.path(), "project.clj"), VAELII);
}

#[test]
fn a_copied_filter_without_the_default_branch_gets_it_added_so_the_publisher_runs() {
    for (forge, dir_name) in [("github", ".github"), ("forgejo", ".forgejo")] {
        for with_git in [false, true] {
            let dir = project(VAELII);
            let workflows = dir.path().join(dir_name).join("workflows");
            std::fs::create_dir_all(&workflows).unwrap();
            std::fs::write(
                workflows.join("test.yml"),
                "on:\n  push:\n    branches: [develop, 'release/**']\njobs: {}\n",
            )
            .unwrap();
            let default = if with_git {
                for args in [
                    &["init", "--quiet"][..],
                    &[
                        "symbolic-ref",
                        "refs/remotes/origin/HEAD",
                        "refs/remotes/origin/trunk",
                    ],
                ] {
                    let out = std::process::Command::new("git")
                        .current_dir(dir.path())
                        .args(args)
                        .output()
                        .unwrap();
                    assert!(
                        out.status.success(),
                        "{}",
                        String::from_utf8_lossy(&out.stderr)
                    );
                }
                "trunk"
            } else {
                "main"
            };
            let (workflow, text) = written(dir.path(), forge);
            assert_eq!(
                workflow["on"]["push"]["branches"],
                serde_json::json!(["develop", "release/**", default]),
                "{forge} git={with_git}"
            );
            assert!(
                text.contains(&format!(
                    "It runs on pushes to branches matching the filter develop, release/** and \
                     {default} (as \
                     {dir_name}/workflows/test.yml does: init copied its push branch filter, \
                     and added {default}, the default branch"
                )),
                "{forge} git={with_git}: {text}"
            );
            // Without git the branch is a guess, and the header says so.
            let how = if with_git {
                format!("and added {default}, the default branch, so that pushes there")
            } else {
                format!(
                    "and added {default}, the default branch as far as init can tell (git could \
                     not name it)"
                )
            };
            assert!(text.contains(&how), "{forge} git={with_git}: {text}");
            // A second run finds its own workflow as it would write it.
            init(
                dir.path(),
                &["--ci", forge, "--release", RELEASE, "--sha256", SHA256],
            )
            .assert()
            .success()
            .stdout(predicate::str::contains("nothing to change"));
        }
    }
}

/// #22: every branch push publishes, the default branch's into canonical
/// history and every other branch's as pending history.
#[test]
fn every_branch_push_publishes_its_run_and_only_the_default_branch_canonically() {
    for forge in ["github", "forgejo"] {
        let dir = project(VAELII);
        let (workflow, _) = written(dir.path(), forge);
        publish_job::assert_publishes_every_branch_push(&workflow);
        publish_job::assert_exports_a_delta(&workflow);
    }
}

/// Every option the workflow takes, given at once, so that the goldens
/// pin the whole of what `init lein --ci` writes, byte for byte.
fn every_workflow_option() -> [&'static str; 18] {
    [
        "--runs-on",
        "self-hosted-x64",
        "--java-version",
        "21",
        "--project-dir",
        "app",
        "--setup",
        "make assemble",
        "--test-args-file",
        "ci/args",
        "--timeout-minutes",
        "45",
        "--default-branch",
        "trunk",
        "--branches",
        "develop",
        "--branches",
        "trunk",
    ]
}

#[test]
fn every_workflow_option_writes_the_golden_workflows() {
    for (args, path, golden) in [
        (
            &ci_args()[..],
            WORKFLOW,
            "init-lein-github-every-option.yml",
        ),
        (
            &forgejo_args()[..],
            FORGEJO_WORKFLOW,
            "init-lein-forgejo-every-option.yml",
        ),
    ] {
        let dir = nested("app", VAELII);
        init(dir.path(), &[args, &every_workflow_option()].concat())
            .assert()
            .success();
        assert_golden(&read(dir.path(), path), golden);
    }
}
