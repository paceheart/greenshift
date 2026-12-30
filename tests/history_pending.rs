//! `history publish --pending`: a branch push run saves its delta artifact
//! as `refs/greenshift/pending/<run-id>`, create-only.

use std::path::Path;
use std::process::Command;

use greenshift::history::Remote;
use greenshift::store::Store;
use predicates::prelude::*;
use rusqlite::Connection;

#[path = "common/history_fixtures.rs"]
mod history_fixtures;
use history_fixtures::repository;

fn record(path: &Path, name: &str) {
    history_fixtures::record_on(path, name, "feature");
}

fn history_ids(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare("SELECT history_id FROM runs ORDER BY history_id")
        .unwrap();
    let ids = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    ids
}

/// Run Git on `repo` with a fixed fake identity, so a test that commits
/// does not depend on one being configured where it runs.
fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?} failed");
    output.stdout
}

/// Every greenshift ref in `repo`, as `(name, object)` pairs.
fn greenshift_refs(repo: &Path) -> Vec<(String, String)> {
    let listed = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/greenshift/",
        ],
    );
    String::from_utf8(listed)
        .unwrap()
        .lines()
        .map(|line| {
            let (name, oid) = line.split_once(' ').unwrap();
            (name.to_owned(), oid.to_owned())
        })
        .collect()
}

/// The history ids of the runs the snapshot at `reference` holds.
fn runs_at(repo: &Path, reference: &str, scratch: &Path) -> Vec<String> {
    use std::io::Read;
    let path = scratch.join(format!("read-{}.sqlite", reference.replace('/', "-")));
    if reference == "refs/greenshift/history" {
        // Published as chunks, unlike a pending run.
        let _ = std::fs::remove_file(&path);
        Remote::new(repo.to_str().unwrap())
            .unwrap()
            .restore(&path, None)
            .unwrap();
        return history_ids(&path);
    }
    let compressed = git(
        repo,
        &[
            "cat-file",
            "blob",
            &format!("{reference}:history.sqlite.gz"),
        ],
    );
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(compressed.as_slice())
        .read_to_end(&mut bytes)
        .unwrap();
    std::fs::write(&path, bytes).unwrap();
    history_ids(&path)
}

/// `history publish --pending` of `db` to `repo`, as a CI job on `event`
/// for `git_ref` would run it.
fn pending(repo: &Path, db: &Path, event: &str, git_ref: &str) -> assert_cmd::assert::Assert {
    pending_with(repo, db, event, git_ref, |_| {})
}

/// [`pending`], with `adjust` applied to the command before it runs.
fn pending_with(
    repo: &Path,
    db: &Path,
    event: &str,
    git_ref: &str,
    adjust: impl FnOnce(&mut assert_cmd::Command),
) -> assert_cmd::assert::Assert {
    let mut command = assert_cmd::Command::cargo_bin("greenshift").unwrap();
    command
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_EVENT_NAME", event)
        .env("GITHUB_REF", git_ref)
        .args(["history", "publish", "--pending", "--remote"])
        .arg(repo)
        .arg("--db")
        .arg(db);
    adjust(&mut command);
    command.assert()
}

#[test]
fn branch_push_saves_exactly_its_pending_ref_holding_its_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    let reference = format!("refs/greenshift/pending/{id}");
    let output = pending(&repo, &delta, "push", "refs/heads/feature")
        .success()
        .stderr(predicates::str::contains(format!("saved {reference}")))
        .get_output()
        .stdout
        .clone();
    let refs = greenshift_refs(&repo);
    assert_eq!(
        refs.iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec![reference.as_str()]
    );
    assert_eq!(String::from_utf8(output).unwrap().trim(), refs[0].1);
    assert_eq!(runs_at(&repo, &reference, dir.path()), vec![id]);
}

#[test]
fn repushing_the_same_run_is_a_no_op_success() {
    // A save repeated within the same second builds the very same commit,
    // which Git reports as already up to date rather than lease-rejected;
    // one in a later second takes the lease-rejected path. Either way the
    // run was already saved, so each save starts on a fresh second and the
    // second save must say so.
    for _ in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("remote.git");
        repository(&repo);
        let delta = dir.path().join("delta.sqlite");
        record(&delta, "branch");
        let since_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        std::thread::sleep(std::time::Duration::from_nanos(
            1_000_000_000 - u64::from(since_epoch.subsec_nanos()),
        ));
        pending(&repo, &delta, "push", "refs/heads/feature").success();
        let before = greenshift_refs(&repo);
        let output = pending(&repo, &delta, "push", "refs/heads/feature")
            .success()
            .stderr(predicates::str::contains("already holds this run"))
            .get_output()
            .stdout
            .clone();
        assert_eq!(greenshift_refs(&repo), before);
        assert_eq!(String::from_utf8(output).unwrap().trim(), before[0].1);
    }
}

#[test]
fn a_different_object_at_the_pending_ref_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    let other = dir.path().join("other.sqlite");
    record(&other, "other");
    pending(&repo, &other, "push", "refs/heads/feature").success();
    let [(other_ref, other_oid)] = <[_; 1]>::try_from(greenshift_refs(&repo)).unwrap();
    let reference = format!("refs/greenshift/pending/{id}");
    git(&repo, &["update-ref", &reference, &other_oid]);
    git(&repo, &["update-ref", "-d", &other_ref]);
    let before = greenshift_refs(&repo);
    pending(&repo, &delta, "push", "refs/heads/feature")
        .code(1)
        .stderr(predicates::str::contains(format!(
            "{reference} already holds something other than this run's snapshot"
        )));
    assert_eq!(greenshift_refs(&repo), before);
}

#[test]
fn pull_requests_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    // Refused by event alone, so a fork's pull request is refused too.
    for (event, git_ref) in [
        ("pull_request", "refs/pull/1/merge"),
        ("pull_request_target", "refs/heads/main"),
    ] {
        pending(&repo, &delta, event, git_ref)
            .code(2)
            .stderr(predicates::str::contains("refused"));
    }
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn only_branch_pushes_may_save_a_pending_run() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    for (event, git_ref) in [
        ("push", "refs/tags/v1.0.0"),
        ("push", "refs/heads/"),
        ("workflow_dispatch", "refs/heads/feature"),
        ("schedule", "refs/heads/main"),
    ] {
        pending(&repo, &delta, event, git_ref)
            .code(2)
            .stderr(predicates::str::contains("only branch pushes"));
    }
    // A CI job that does not say what it is for is not a branch push either.
    for unset in ["GITHUB_EVENT_NAME", "GITHUB_REF"] {
        pending_with(&repo, &delta, "push", "refs/heads/feature", |command| {
            command.env_remove(unset);
        })
        .code(2)
        .stderr(predicates::str::contains("only branch pushes"));
    }
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn an_artifact_not_holding_exactly_one_run_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let full = dir.path().join("full.sqlite");
    record(&full, "first");
    record(&full, "second");
    let empty = dir.path().join("empty.sqlite");
    Store::open(&empty).unwrap();
    for artifact in [&full, &empty] {
        pending(&repo, artifact, "push", "refs/heads/feature")
            .code(2)
            .stderr(predicates::str::contains(
                "usage error: history artifact: a pending save needs exactly one run",
            ));
    }
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn outside_ci_a_pending_save_is_not_policed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    assert_cmd::Command::cargo_bin("greenshift")
        .unwrap()
        .env_remove("GITHUB_ACTIONS")
        .env_remove("GITHUB_EVENT_NAME")
        .env_remove("GITHUB_REF")
        .args(["history", "publish", "--pending", "--remote"])
        .arg(&repo)
        .arg("--db")
        .arg(&delta)
        .assert()
        .success();
    assert_eq!(greenshift_refs(&repo).len(), 1);
}

#[test]
fn a_non_commit_at_the_pending_ref_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    let reference = format!("refs/greenshift/pending/{id}");
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    let tree = String::from_utf8(git(&repo, &["rev-parse", &format!("{reference}^{{tree}}")]))
        .unwrap()
        .trim()
        .to_owned();
    let blob = String::from_utf8(git(
        &repo,
        &["rev-parse", &format!("{reference}:history.sqlite.gz")],
    ))
    .unwrap()
    .trim()
    .to_owned();
    // The very snapshot this run would save, but as a bare tree; and its
    // blob alone. Neither is a saved run.
    for object in [tree, blob] {
        git(&repo, &["update-ref", &reference, &object]);
        let before = greenshift_refs(&repo);
        pending(&repo, &delta, "push", "refs/heads/feature")
            .code(1)
            .stderr(predicates::str::contains(
                "already holds something other than this run's snapshot",
            ));
        assert_eq!(greenshift_refs(&repo), before);
    }
}

#[test]
fn the_same_snapshot_committed_differently_is_found_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    let reference = format!("refs/greenshift/pending/{id}");
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    // Another commit of the same tree, so it differs from any commit this
    // publish could build itself, whatever the clock says.
    let planted = String::from_utf8(git(
        &repo,
        &[
            "commit-tree",
            &format!("{reference}^{{tree}}"),
            "-m",
            "saved earlier",
        ],
    ))
    .unwrap()
    .trim()
    .to_owned();
    git(&repo, &["update-ref", &reference, &planted]);
    let output = pending(&repo, &delta, "push", "refs/heads/feature")
        .success()
        .stderr(predicates::str::contains("already holds this run"))
        .get_output()
        .stdout
        .clone();
    assert_eq!(String::from_utf8(output).unwrap().trim(), planted);
    assert_eq!(greenshift_refs(&repo), vec![(reference, planted)]);
}

#[test]
fn canonical_only_options_are_ignored_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let cache = dir.path().join("cache");
    assert_cmd::Command::cargo_bin("greenshift")
        .unwrap()
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_EVENT_NAME", "push")
        .env("GITHUB_REF", "refs/heads/feature")
        .args(["history", "publish", "--pending", "--remote"])
        .arg(&repo)
        .arg("--db")
        .arg(&delta)
        .arg("--cache-dir")
        .arg(&cache)
        .args(["--default-branch", "main"])
        .args(["--pending-ttl-days", "3"])
        .args(["--test-workflow", ".github/workflows/test.yml"])
        .args(["--vouched-fork", "fork-owner-example/example-repo"])
        .assert()
        .success()
        .stderr(predicates::str::contains("--cache-dir"))
        .stderr(predicates::str::contains("--default-branch"))
        .stderr(predicates::str::contains("--pending-ttl-days"))
        .stderr(predicates::str::contains(
            "--test-workflow governs workflow_run pending saves only; ignored",
        ))
        .stderr(predicates::str::contains(
            "--vouched-fork governs workflow_run pending saves only; ignored",
        ));
    assert!(!cache.exists());
    // Outside a workflow_run job, a branch push's run is saved as ever.
    let refs = greenshift_refs(&repo);
    assert_eq!(refs.len(), 1);
    assert!(
        refs[0].0.starts_with("refs/greenshift/pending/"),
        "{refs:?}"
    );
}

/// Storage trouble during a pending save warns and leaves the job's exit
/// status alone, as for every other history operation; only policy
/// refusals (2) and an occupied pending ref (1) fail it.
#[cfg(unix)]
#[test]
fn storage_failures_while_saving_warn_and_succeed_without_a_ref() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let missing = dir.path().join("missing.sqlite");
    let garbage = dir.path().join("garbage.sqlite");
    std::fs::write(&garbage, b"not a database").unwrap();
    for (remote, artifact) in [
        (repo.as_path(), missing.as_path()),
        (repo.as_path(), garbage.as_path()),
        (dir.path().join("absent.git").as_path(), delta.as_path()),
    ] {
        pending(remote, artifact, "push", "refs/heads/feature")
            .success()
            .stdout("")
            .stderr(predicates::str::contains("⚠"));
    }
    assert_eq!(greenshift_refs(&repo), vec![]);

    // The remote refuses the push outright, not for its lease.
    let hook = repo.join("hooks/pre-receive");
    std::fs::write(&hook, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    pending(&repo, &delta, "push", "refs/heads/feature")
        .success()
        .stdout("")
        .stderr(predicates::str::contains("git operation failed"));
    std::fs::remove_file(&hook).unwrap();
    assert_eq!(greenshift_refs(&repo), vec![]);

    // The lease is rejected, yet the ref is gone when looked up again: there
    // is nothing to compare, so the push failure itself is what is reported.
    let wrapper = dir.path().join("bin");
    std::fs::create_dir(&wrapper).unwrap();
    std::fs::write(
        wrapper.join("git"),
        "#!/bin/sh\nfor arg in \"$@\"; do\n if [ \"$arg\" = push ]; then\n  printf '!\\tx:refs/greenshift/pending/x\\t[rejected] (stale info)\\n'\n  exit 1\n fi\ndone\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(wrapper.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(real.status.success());
    let real_git = String::from_utf8(real.stdout).unwrap();
    pending_with(&repo, &delta, "push", "refs/heads/feature", |command| {
        command
            .env(
                "PATH",
                format!("{}:{}", wrapper.display(), std::env::var("PATH").unwrap()),
            )
            .env("REAL_GIT", real_git.trim());
    })
    .success()
    .stdout("")
    .stderr(predicates::str::contains("git operation failed"));
    assert_eq!(greenshift_refs(&repo), vec![]);
}

/// A push Git reports as already up to date (`=`) found this very commit
/// at the ref: already saved, not created. Forced with a stand-in Git, as a
/// real save only gets there when it builds the same commit as an earlier
/// save, which takes the same clock second.
#[cfg(unix)]
#[test]
fn a_push_already_up_to_date_is_already_saved() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    let wrapper = dir.path().join("bin");
    std::fs::create_dir(&wrapper).unwrap();
    std::fs::write(
        wrapper.join("git"),
        "#!/bin/sh\nfor arg in \"$@\"; do\n if [ \"$arg\" = push ]; then\n  printf 'To remote\\n=\\tx:refs/greenshift/pending/x\\t[up to date]\\nDone\\n'\n  exit 0\n fi\ndone\nexec \"$REAL_GIT\" \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(wrapper.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(real.status.success());
    let real_git = String::from_utf8(real.stdout).unwrap();
    pending_with(&repo, &delta, "push", "refs/heads/feature", |command| {
        command
            .env(
                "PATH",
                format!("{}:{}", wrapper.display(), std::env::var("PATH").unwrap()),
            )
            .env("REAL_GIT", real_git.trim());
    })
    .success()
    .stderr(predicates::str::contains(format!(
        "refs/greenshift/pending/{id} already holds this run"
    )))
    .stderr(predicates::str::contains("saved ").not());
}

/// Two jobs saving at once meet at the remote's create-only check: one
/// creates the ref, and the other finds its run already there.
#[cfg(unix)]
#[test]
fn simultaneous_saves_of_one_run_create_its_ref_once() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    // Hold both receive-pack processes after advertisement, so both pushes
    // expect the ref absent and the server's create-only check decides.
    // The wait gives up after about 30 s, under the 60 s Git timeout, so a
    // slow second save on a loaded host still meets the first.
    let hook = repo.join("hooks/pre-receive");
    std::fs::write(&hook,"#!/bin/sh\nmkdir -p \"$GIT_DIR/race-barrier\"\ntouch \"$GIT_DIR/race-barrier/$$\"\ni=0\nwhile [ \"$(ls \"$GIT_DIR/race-barrier\" | wc -l)\" -lt 2 ]; do\n i=$((i+1)); [ \"$i\" -lt 3000 ] || exit 1\n sleep .01\ndone\n").unwrap();
    std::fs::set_permissions(hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    let barrier = std::sync::Barrier::new(2);
    let outcomes: Vec<_> = std::thread::scope(|scope| {
        let saves: Vec<_> = (0..2)
            .map(|_| {
                let (repo, delta, barrier) = (&repo, &delta, &barrier);
                scope.spawn(move || {
                    let remote = Remote::new(repo.to_str().unwrap()).unwrap();
                    barrier.wait();
                    remote.publish_pending(delta).unwrap()
                })
            })
            .collect();
        saves.into_iter().map(|save| save.join().unwrap()).collect()
    });
    let reference = format!("refs/greenshift/pending/{id}");
    let refs = greenshift_refs(&repo);
    assert_eq!(refs.len(), 1);
    assert_eq!(refs[0].0, reference);
    assert_eq!(
        outcomes.iter().filter(|outcome| outcome.created()).count(),
        1
    );
    for outcome in &outcomes {
        assert_eq!(outcome.reference(), reference);
        assert_eq!(outcome.oid(), refs[0].1);
    }
    assert_eq!(runs_at(&repo, &reference, dir.path()), vec![id]);
}

/// The object at `reference` in `repo`.
fn object_at(repo: &Path, reference: &str) -> String {
    String::from_utf8(git(repo, &["rev-parse", reference]))
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn canonical_history_is_neither_read_nor_changed() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let canonical = dir.path().join("canonical.sqlite");
    record(&canonical, "main");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&canonical, None)
        .unwrap();
    let published = object_at(&repo, "refs/greenshift/history");
    let delta = dir.path().join("delta.sqlite");
    record(&delta, "branch");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    assert_eq!(object_at(&repo, "refs/greenshift/history"), published);
    // Only this run, not merged with canonical history as plain publish would.
    let reference = format!("refs/greenshift/pending/{id}");
    assert_eq!(runs_at(&repo, &reference, dir.path()), vec![id]);

    // Canonical history that could not even be read does not stop a save.
    let blob = String::from_utf8(git(
        &repo,
        &["rev-parse", "refs/greenshift/history:manifest.json"],
    ))
    .unwrap()
    .trim()
    .to_owned();
    git(&repo, &["update-ref", "refs/greenshift/history", &blob]);
    let other = dir.path().join("other.sqlite");
    record(&other, "other");
    pending(&repo, &other, "push", "refs/heads/feature")
        .success()
        .stderr(predicates::str::contains("saved "));
    assert_eq!(object_at(&repo, "refs/greenshift/history"), blob);
    assert_eq!(greenshift_refs(&repo).len(), 3);
}

#[test]
fn a_delta_exported_from_a_store_saves_its_one_run() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let db = dir.path().join("history.sqlite");
    record(&db, "earlier");
    record(&db, "latest");
    let latest: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT history_id FROM runs WHERE source='latest'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    // The artifact `run --history-artifact-mode delta` writes.
    let delta = dir.path().join("delta.sqlite");
    greenshift::history::snapshot::snapshot_run(&db, &latest, &delta).unwrap();
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    let reference = format!("refs/greenshift/pending/{latest}");
    assert_eq!(
        greenshift_refs(&repo)
            .into_iter()
            .map(|(name, _)| name)
            .collect::<Vec<_>>(),
        vec![reference.clone()]
    );
    assert_eq!(runs_at(&repo, &reference, dir.path()), vec![latest]);
}

/// Plain `history publish` of `db` to `repo`, as the default-branch
/// publisher runs it for a push to `main`.
fn publish(repo: &Path, db: &Path) -> assert_cmd::assert::Assert {
    publish_with(repo, db, |_| {})
}

/// [`publish`], with `adjust` applied to the command before it runs.
fn publish_with(
    repo: &Path,
    db: &Path,
    adjust: impl FnOnce(&mut assert_cmd::Command),
) -> assert_cmd::assert::Assert {
    let mut command = assert_cmd::Command::cargo_bin("greenshift").unwrap();
    command
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_EVENT_NAME", "push")
        .env("GITHUB_REF", "refs/heads/main")
        // Retry a lost compare-and-swap at once, not after a real backoff.
        .env("GREENSHIFT_TEST_PUBLISH_BACKOFF_MS", "0")
        .args(["history", "publish", "--default-branch", "main", "--remote"])
        .arg(repo)
        .arg("--db")
        .arg(db);
    adjust(&mut command);
    command.assert()
}

/// A one-run delta recorded from `source` on `branch`, saved as pending
/// history from a push to `feature`; its run's history id.
fn save_pending(repo: &Path, dir: &Path, source: &str, branch: &str) -> String {
    let delta = dir.join(format!("{source}.sqlite"));
    history_fixtures::record_on(&delta, source, branch);
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    pending(repo, &delta, "push", "refs/heads/feature").success();
    id
}

/// The names of every greenshift ref in `repo`.
fn ref_names(repo: &Path) -> Vec<String> {
    greenshift_refs(repo)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

fn sorted(mut ids: Vec<String>) -> Vec<String> {
    ids.sort();
    ids
}

#[test]
fn default_branch_publish_folds_a_pending_run_and_deletes_its_ref() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let branch_run = save_pending(&repo, dir.path(), "branch", "feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let output = publish(&repo, &main).success().get_output().stdout.clone();
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        String::from_utf8(output).unwrap().trim(),
        object_at(&repo, "refs/greenshift/history")
    );
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![branch_run]].concat())
    );
}

#[test]
fn two_pending_runs_both_fold() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let first = save_pending(&repo, dir.path(), "first", "feature");
    let second = save_pending(&repo, dir.path(), "second", "other-feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main).success();
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![first, second]].concat())
    );
}

#[test]
fn a_pending_run_already_in_history_is_deleted_without_a_second_copy() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("branch.sqlite");
    history_fixtures::record_on(&delta, "branch", "feature");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&delta, None)
        .unwrap();
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main)
        .success()
        .stderr(predicates::str::contains("replays reports").not());
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![id]].concat())
    );
}

#[test]
fn unreadable_pending_entries_are_skipped_with_a_warning_and_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let planted = save_pending(&repo, dir.path(), "planted", "feature");
    let planted_ref = format!("refs/greenshift/pending/{planted}");
    let commit = object_at(&repo, &planted_ref);
    let blob = object_at(&repo, &format!("{planted_ref}:history.sqlite.gz"));
    git(&repo, &["update-ref", "-d", &planted_ref]);
    let two = dir.path().join("two.sqlite");
    history_fixtures::record_on(&two, "one", "feature");
    history_fixtures::record_on(&two, "two", "feature");
    let elsewhere = dir.path().join("elsewhere.git");
    repository(&elsewhere);
    let several = Remote::new(elsewhere.to_str().unwrap())
        .unwrap()
        .publish(&two, None)
        .unwrap()
        .oid()
        .to_owned();
    git(&repo, &["fetch", &elsewhere.to_string_lossy(), &several]);
    let bad = [
        // Not a snapshot commit at all.
        (format!("refs/greenshift/pending/{}", "a".repeat(32)), blob),
        // A run's snapshot, but under another run's name.
        (
            format!("refs/greenshift/pending/{}", "b".repeat(32)),
            commit.clone(),
        ),
        // A name no run can have.
        ("refs/greenshift/pending/not-a-run".to_owned(), commit),
        // Two runs.
        (
            format!("refs/greenshift/pending/{}", "c".repeat(32)),
            several,
        ),
    ];
    for (reference, object) in &bad {
        git(&repo, &["update-ref", reference, object]);
    }
    let good = save_pending(&repo, dir.path(), "good", "feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let assert = publish(&repo, &main).success();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    for (reference, _) in &bad {
        assert!(
            stderr.contains(&format!("⚠ pending history {reference} was skipped")),
            "{stderr}"
        );
    }
    let mut left = bad.to_vec();
    left.push((
        "refs/greenshift/history".to_owned(),
        object_at(&repo, "refs/greenshift/history"),
    ));
    left.sort();
    assert_eq!(greenshift_refs(&repo), left);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![good]].concat())
    );
}

/// Issue #80: a pending run's branch is the pusher's unverified claim, so a
/// run claiming the default branch is never folded in as one of its runs.
#[test]
fn a_pending_run_claiming_the_default_branch_is_skipped_and_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let claimed = save_pending(&repo, dir.path(), "claimed", "main");
    let claimed_ref = format!("refs/greenshift/pending/{claimed}");
    let before = object_at(&repo, &claimed_ref);
    let branch_run = save_pending(&repo, dir.path(), "branch", "feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main)
        .success()
        .stderr(predicates::str::contains(format!(
            "⚠ pending history {claimed_ref} was skipped"
        )));
    assert_eq!(
        ref_names(&repo),
        vec!["refs/greenshift/history".to_owned(), claimed_ref.clone()]
    );
    assert_eq!(object_at(&repo, &claimed_ref), before);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![branch_run]].concat())
    );
}

/// Without a default branch to tell its own runs from claims of it, publish
/// folds nothing in.
#[test]
fn a_publish_naming_no_default_branch_leaves_pending_runs_alone() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let branch_run = save_pending(&repo, dir.path(), "branch", "feature");
    let pending_ref = format!("refs/greenshift/pending/{branch_run}");
    let before = object_at(&repo, &pending_ref);
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    assert_cmd::Command::cargo_bin("greenshift")
        .unwrap()
        .env_remove("GITHUB_ACTIONS")
        .env_remove("GITHUB_EVENT_NAME")
        .env_remove("GITHUB_REF")
        .args(["history", "publish", "--remote"])
        .arg(&repo)
        .arg("--db")
        .arg(&main)
        .assert()
        .success();
    assert_eq!(object_at(&repo, &pending_ref), before);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        history_ids(&main)
    );
}

/// A publish whose first `times` pushes each find `reference` moved on just
/// before them, by a stand-in Git that commits its tree anew; returns what
/// it printed on stdout and how many pushes it made.
#[cfg(unix)]
fn publish_racing(
    repo: &Path,
    db: &Path,
    dir: &Path,
    times: usize,
    reference: &str,
) -> (String, usize) {
    publish_racing_failing_fetch(repo, db, dir, times, reference, "")
}

/// [`publish_racing`], where once a push has been made every fetch naming
/// `fail_fetch` fails, as a remote that stops serving an object would.
#[cfg(unix)]
fn publish_racing_failing_fetch(
    repo: &Path,
    db: &Path,
    dir: &Path,
    times: usize,
    reference: &str,
    fail_fetch: &str,
) -> (String, usize) {
    let (assert, pushes) = race(repo, db, dir, times, reference, fail_fetch);
    let output = assert.success().get_output().clone();
    (String::from_utf8(output.stdout).unwrap(), pushes)
}

/// The publish [`publish_racing_failing_fetch`] makes, however it ends,
/// and how many pushes it made.
#[cfg(unix)]
fn race(
    repo: &Path,
    db: &Path,
    dir: &Path,
    times: usize,
    reference: &str,
    fail_fetch: &str,
) -> (assert_cmd::assert::Assert, usize) {
    race_with(repo, db, dir, times, reference, fail_fetch, |_| {})
}

/// [`race`], with `adjust` applied to the command before it runs. Each
/// push also leaves a file `push.log.<n>` in `dir`, made as push `n`
/// starts, so a test can tell how far apart the pushes were.
#[cfg(unix)]
fn race_with(
    repo: &Path,
    db: &Path,
    dir: &Path,
    times: usize,
    reference: &str,
    fail_fetch: &str,
    adjust: impl FnOnce(&mut assert_cmd::Command),
) -> (assert_cmd::assert::Assert, usize) {
    use std::os::unix::fs::PermissionsExt;
    let wrapper = dir.join("bin");
    std::fs::create_dir(&wrapper).unwrap();
    std::fs::write(
        wrapper.join("git"),
        r#"#!/bin/sh
if [ -n "$FAIL_FETCH" ] && [ -s "$PUSH_LOG" ]; then
 fetching=
 for arg in "$@"; do
  [ "$arg" = fetch ] && fetching=1
  [ -n "$fetching" ] && [ "$arg" = "$FAIL_FETCH" ] && exit 1
 done
fi
for arg in "$@"; do
 if [ "$arg" = push ]; then
  echo push >> "$PUSH_LOG"
  pushes=$(($(wc -l < "$PUSH_LOG")))
  : > "$PUSH_LOG.$pushes"
  if [ "$pushes" -le "$TIMES" ]; then
   moved=$(echo "competitor $pushes" | GIT_AUTHOR_NAME=fixture GIT_AUTHOR_EMAIL=fixture@example.invalid GIT_COMMITTER_NAME=fixture GIT_COMMITTER_EMAIL=fixture@example.invalid "$REAL_GIT" --git-dir="$TARGET_REPO" commit-tree "$RACE_TREE") || exit 98
   "$REAL_GIT" --git-dir="$TARGET_REPO" update-ref "$RACE_REF" "$moved" || exit 98
  fi
  break
 fi
done
exec "$REAL_GIT" "$@"
"#,
    )
    .unwrap();
    std::fs::set_permissions(wrapper.join("git"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    assert!(real.status.success());
    let real_git = String::from_utf8(real.stdout).unwrap();
    let log = dir.join("push.log");
    let assert = publish_with(repo, db, |command| {
        command
            .env(
                "PATH",
                format!("{}:{}", wrapper.display(), std::env::var("PATH").unwrap()),
            )
            .env("REAL_GIT", real_git.trim())
            .env("PUSH_LOG", &log)
            .env("TIMES", times.to_string())
            .env("TARGET_REPO", repo)
            .env("FAIL_FETCH", fail_fetch)
            .env("RACE_REF", reference)
            .env(
                "RACE_TREE",
                object_at(repo, &format!("{reference}^{{tree}}")),
            );
        adjust(command);
    });
    let pushes = std::fs::read_to_string(&log).unwrap().lines().count();
    (assert, pushes)
}

#[cfg(unix)]
#[test]
fn a_lost_compare_and_swap_deletes_no_pending_ref() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let baseline = dir.path().join("baseline.sqlite");
    history_fixtures::record_on(&baseline, "baseline", "main");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    save_pending(&repo, dir.path(), "first", "feature");
    save_pending(&repo, dir.path(), "second", "feature");
    let pending_before: Vec<_> = greenshift_refs(&repo)
        .into_iter()
        .filter(|(name, _)| name.starts_with("refs/greenshift/pending/"))
        .collect();
    assert_eq!(pending_before.len(), 2);
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let (assert, pushes) = race(
        &repo,
        &main,
        dir.path(),
        ATTEMPTS,
        "refs/greenshift/history",
        "",
    );
    assert.code(1).stdout("");
    assert_eq!(pushes, ATTEMPTS);
    let refs = greenshift_refs(&repo);
    assert_eq!(&refs[1..], pending_before.as_slice());
    // Canonical history is where the competitor left it.
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        history_ids(&baseline)
    );
}

/// How many times a canonical publish tries its compare-and-swap.
const ATTEMPTS: usize = greenshift::history::PUBLISH_ATTEMPTS;

/// A canonical history ref with one baseline run in it, and a one-run
/// store recorded on `main` to publish over it: the baseline's run ids,
/// and the store's path.
fn baseline_and_main(repo: &Path, dir: &Path) -> (Vec<String>, std::path::PathBuf) {
    repository(repo);
    let baseline = dir.join("baseline.sqlite");
    history_fixtures::record_on(&baseline, "baseline", "main");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let main = dir.join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    (history_ids(&baseline), main)
}

/// A publish that loses all but its last compare-and-swap publishes.
#[cfg(unix)]
#[test]
fn a_publish_losing_all_but_its_last_attempt_publishes() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    let (stdout, pushes) = publish_racing(
        &repo,
        &main,
        dir.path(),
        ATTEMPTS - 1,
        "refs/greenshift/history",
    );
    assert_eq!(pushes, ATTEMPTS);
    assert_eq!(stdout.trim(), object_at(&repo, "refs/greenshift/history"));
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([baseline, history_ids(&main)].concat())
    );
}

/// A default-branch publish that loses every compare-and-swap fails,
/// naming its run and saying to re-run the job, and saves it nowhere
/// else: no pending ref, and canonical history as the competitor left it.
#[cfg(unix)]
#[test]
fn a_publish_losing_every_attempt_fails_naming_its_run() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    let [run] = <[String; 1]>::try_from(history_ids(&main)).unwrap();
    let (assert, pushes) = race(
        &repo,
        &main,
        dir.path(),
        ATTEMPTS + 2,
        "refs/greenshift/history",
        "",
    );
    assert
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(format!("run {run}")))
        .stderr(predicates::str::contains(format!(
            "on each of {ATTEMPTS} attempts"
        )))
        .stderr(predicates::str::contains("re-run this job to publish it"))
        .stderr(predicates::str::contains(&baseline[0]).not());
    assert_eq!(pushes, ATTEMPTS);
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        baseline
    );
}

/// A publish that loses a compare-and-swap waits out its backoff before
/// it tries again: each push starts at least the backoff's delay after
/// the one before it.
#[cfg(unix)]
#[test]
fn a_lost_publish_waits_out_its_backoff_before_each_retry() {
    const DELAY: std::time::Duration = std::time::Duration::from_millis(1000);
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (_, main) = baseline_and_main(&repo, dir.path());
    let (assert, pushes) = race_with(
        &repo,
        &main,
        dir.path(),
        ATTEMPTS,
        "refs/greenshift/history",
        "",
        |command| {
            command.env(
                "GREENSHIFT_TEST_PUBLISH_BACKOFF_MS",
                DELAY.as_millis().to_string(),
            );
        },
    );
    assert.code(1);
    assert_eq!(pushes, ATTEMPTS);
    let started: Vec<_> = (1..=ATTEMPTS)
        .map(|push| {
            std::fs::metadata(dir.path().join(format!("push.log.{push}")))
                .unwrap()
                .modified()
                .unwrap()
        })
        .collect();
    for pair in started.windows(2) {
        let gap = pair[1].duration_since(pair[0]).unwrap();
        assert!(gap >= DELAY, "pushes only {gap:?} apart");
    }
}

/// A test backoff that is not a count of milliseconds is a usage error,
/// not a silent fall back to the real one: the publish exits 2 and
/// pushes nothing.
#[test]
fn a_malformed_test_backoff_is_a_usage_error() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    publish_with(&repo, &main, |command| {
        command.env("GREENSHIFT_TEST_PUBLISH_BACKOFF_MS", "1s");
    })
    .code(2)
    .stdout("")
    .stderr(predicates::str::contains("usage error"))
    .stderr(predicates::str::contains(
        "GREENSHIFT_TEST_PUBLISH_BACKOFF_MS",
    ));
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        baseline
    );
}

/// A test backoff that is not even UTF-8 is a usage error too, not taken
/// for an unset one.
#[cfg(unix)]
#[test]
fn a_non_utf8_test_backoff_is_a_usage_error() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    publish_with(&repo, &main, |command| {
        command.env(
            "GREENSHIFT_TEST_PUBLISH_BACKOFF_MS",
            std::ffi::OsStr::from_bytes(b"1\xff"),
        );
    })
    .code(2)
    .stdout("")
    .stderr(predicates::str::contains(
        "GREENSHIFT_TEST_PUBLISH_BACKOFF_MS",
    ));
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        baseline
    );
}

/// A publish whose every attempt loses because a pending ref it folds in
/// moved, while the history ref stayed put, lost a race each time: it
/// retries every attempt, then fails red, with the history ref where it
/// was. (The error's text is the same for a moved history ref.)
#[cfg(unix)]
#[test]
fn a_publish_losing_every_attempt_to_a_moved_pending_ref_fails_red() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    let branch = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "branch", "feature")
    );
    let history = object_at(&repo, "refs/greenshift/history");
    let (assert, pushes) = race(&repo, &main, dir.path(), ATTEMPTS, &branch, "");
    assert
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains("re-run this job to publish it"));
    assert_eq!(pushes, ATTEMPTS);
    assert_eq!(object_at(&repo, "refs/greenshift/history"), history);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        baseline
    );
}

/// Re-running a publish that lost every attempt publishes its run, once;
/// re-running it again adds nothing.
#[cfg(unix)]
#[test]
fn re_running_a_lost_publish_publishes_its_run_once() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    let (assert, _) = race(
        &repo,
        &main,
        dir.path(),
        ATTEMPTS,
        "refs/greenshift/history",
        "",
    );
    assert.code(1);
    let published = sorted([baseline, history_ids(&main)].concat());
    for _ in 0..2 {
        let stdout = publish(&repo, &main).success().get_output().stdout.clone();
        assert_eq!(
            String::from_utf8(stdout).unwrap().trim(),
            object_at(&repo, "refs/greenshift/history")
        );
        assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
        assert_eq!(
            runs_at(&repo, "refs/greenshift/history", dir.path()),
            published
        );
    }
}

/// A publish of a run history already holds that loses every attempt
/// names no run: history held it when last read, so a re-run has nothing
/// to add for it.
#[cfg(unix)]
#[test]
fn a_lost_publish_names_no_run_history_already_holds() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    publish(&repo, &main).success();
    let [run] = <[String; 1]>::try_from(history_ids(&main)).unwrap();
    let published = sorted([baseline, vec![run.clone()]].concat());
    // It has nothing to add, so only a pending run to fold in makes it push.
    save_pending(&repo, dir.path(), "waiting", "feature");
    let (assert, pushes) = race(
        &repo,
        &main,
        dir.path(),
        ATTEMPTS,
        "refs/greenshift/history",
        "",
    );
    assert
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(&run).not())
        .stderr(predicates::str::contains(
            "this publish's update was not published",
        ));
    assert_eq!(pushes, ATTEMPTS);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        published
    );
}

/// A run whose reports history already holds under another run is taken
/// as a replay of them and never added, so a publish that loses every
/// attempt does not name it: a re-run would not publish it either.
#[cfg(unix)]
#[test]
fn a_lost_publish_does_not_name_a_run_the_merge_would_not_have_added() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let report = dir.path().join("a.xml");
    std::fs::write(
        &report,
        r#"<testsuite name="gears"><testcase name="a" time="0.025"/></testsuite>"#,
    )
    .unwrap();
    let ingest = |db: &Path, source: &str| {
        assert_cmd::Command::cargo_bin("greenshift")
            .unwrap()
            .args(["ingest", "--db"])
            .arg(db)
            .args([
                "--commit", "abcdef1", "--source", source, "--branch", "main",
            ])
            .arg(&report)
            .assert()
            .success();
    };
    let baseline = dir.path().join("baseline.sqlite");
    ingest(&baseline, "baseline");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let main = dir.path().join("main.sqlite");
    ingest(&main, "main");
    let [replay] = <[String; 1]>::try_from(history_ids(&main)).unwrap();
    // It has nothing to add, so only a pending run to fold in makes it push.
    save_pending(&repo, dir.path(), "waiting", "feature");
    let (assert, pushes) = race(
        &repo,
        &main,
        dir.path(),
        ATTEMPTS,
        "refs/greenshift/history",
        "",
    );
    assert
        .code(1)
        .stdout("")
        .stderr(predicates::str::contains(&replay).not())
        .stderr(predicates::str::contains(
            "this publish's update was not published",
        ));
    assert_eq!(pushes, ATTEMPTS);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        history_ids(&baseline)
    );
}

/// A stale lock on a pending ref the publish folds in fails the whole
/// atomic push, every ref reported `(atomic transaction failed)`, while
/// nothing has moved: that is storage trouble, not a lost race, so the
/// publish warns and exits 0 without retrying, and leaves everything in
/// place.
#[cfg(unix)]
#[test]
fn a_stale_pending_ref_lock_with_nothing_moved_warns_without_retrying() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let (baseline, main) = baseline_and_main(&repo, dir.path());
    let branch_run = save_pending(&repo, dir.path(), "branch", "feature");
    let before = greenshift_refs(&repo);
    std::fs::write(
        repo.join(format!("refs/greenshift/pending/{branch_run}.lock")),
        "",
    )
    .unwrap();
    let (assert, pushes) = race(&repo, &main, dir.path(), 0, "refs/greenshift/history", "");
    assert
        .success()
        .stdout("")
        .stderr(predicates::str::contains("git operation failed"));
    assert_eq!(pushes, 1);
    assert_eq!(greenshift_refs(&repo), before);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        baseline
    );
    assert_eq!(
        runs_at(
            &repo,
            &format!("refs/greenshift/pending/{branch_run}"),
            dir.path()
        ),
        vec![branch_run]
    );
}

#[cfg(unix)]
#[test]
fn a_retried_compare_and_swap_still_folds_pending_runs() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let baseline = dir.path().join("baseline.sqlite");
    history_fixtures::record_on(&baseline, "baseline", "main");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let branch_run = save_pending(&repo, dir.path(), "branch", "feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let (stdout, pushes) = publish_racing(&repo, &main, dir.path(), 1, "refs/greenshift/history");
    assert_eq!(pushes, 2);
    assert_eq!(stdout.trim(), object_at(&repo, "refs/greenshift/history"));
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&baseline), history_ids(&main), vec![branch_run]].concat())
    );
}

/// A pending ref that moves between being read and the push fails its
/// lease; the publish retries, folding what the ref now holds.
#[cfg(unix)]
#[test]
fn a_pending_ref_moved_before_the_push_is_retried_and_folded() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let baseline = dir.path().join("baseline.sqlite");
    history_fixtures::record_on(&baseline, "baseline", "main");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let branch_run = save_pending(&repo, dir.path(), "branch", "feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let (stdout, pushes) = publish_racing(
        &repo,
        &main,
        dir.path(),
        1,
        &format!("refs/greenshift/pending/{branch_run}"),
    );
    assert_eq!(pushes, 2);
    assert_eq!(stdout.trim(), object_at(&repo, "refs/greenshift/history"));
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&baseline), history_ids(&main), vec![branch_run]].concat())
    );
}

/// Canonical history moved after the push's ref advertisement: the remote
/// fails the whole atomic push, and the publish retries.
#[cfg(unix)]
#[test]
fn a_compare_and_swap_lost_on_the_remote_during_an_atomic_push_is_retried() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let baseline = dir.path().join("baseline.sqlite");
    history_fixtures::record_on(&baseline, "baseline", "main");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let branch_run = save_pending(&repo, dir.path(), "branch", "feature");
    let tree = object_at(&repo, "refs/greenshift/history^{tree}");
    let moved = String::from_utf8(git(&repo, &["commit-tree", &tree, "-m", "competitor"])).unwrap();
    let hook = repo.join("hooks/pre-receive");
    std::fs::write(
        &hook,
        format!(
            "#!/bin/sh\nif mkdir \"$GIT_DIR/raced\" 2>/dev/null; then\n env -u GIT_QUARANTINE_PATH git update-ref refs/greenshift/history {}\nfi\n",
            moved.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let stdout = publish(&repo, &main).success().get_output().stdout.clone();
    assert!(repo.join("raced").is_dir());
    assert_eq!(
        String::from_utf8(stdout).unwrap().trim(),
        object_at(&repo, "refs/greenshift/history")
    );
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&baseline), history_ids(&main), vec![branch_run]].concat())
    );
}

/// A pending run whose report group partly overlaps one in history would
/// lose the rest of its group if folded, so it is skipped and left in place.
#[test]
fn a_pending_run_partly_overlapping_a_report_group_is_skipped_and_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let mut reports = Vec::new();
    for name in ["a", "b"] {
        let report = dir.path().join(format!("{name}.xml"));
        std::fs::write(
            &report,
            format!(
                r#"<testsuite name="gears"><testcase name="{name}" time="0.025"/></testsuite>"#
            ),
        )
        .unwrap();
        reports.push(report);
    }
    let ingest = |db: &Path, source: &str, files: &[std::path::PathBuf]| {
        assert_cmd::Command::cargo_bin("greenshift")
            .unwrap()
            .args(["ingest", "--db"])
            .arg(db)
            .args([
                "--commit", "abcdef1", "--source", source, "--branch", "feature",
            ])
            .args(files)
            .assert()
            .success();
    };
    let baseline = dir.path().join("baseline.sqlite");
    ingest(&baseline, "baseline", &reports[..1]);
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let delta = dir.path().join("overlap.sqlite");
    ingest(&delta, "overlap", &reports);
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    let overlap_ref = format!("refs/greenshift/pending/{id}");
    let before = object_at(&repo, &overlap_ref);
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main)
        .success()
        .stderr(predicates::str::contains(format!(
            "⚠ pending history {overlap_ref} was skipped"
        )));
    assert_eq!(object_at(&repo, &overlap_ref), before);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&baseline), history_ids(&main)].concat())
    );
}

/// A pending snapshot in write-ahead-log mode leaves SQLite sidecars where
/// it was read; the pending refs listed after it must still fold.
#[test]
fn a_write_ahead_log_pending_snapshot_does_not_block_later_ones() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let wal = dir.path().join("wal.sqlite");
    history_fixtures::record_on(&wal, "wal", "feature");
    let mode: String = Connection::open(&wal)
        .unwrap()
        .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, &std::fs::read(&wal).unwrap()).unwrap();
    let gz = dir.path().join("wal.sqlite.gz");
    std::fs::write(&gz, encoder.finish().unwrap()).unwrap();
    let blob =
        String::from_utf8(git(&repo, &["hash-object", "-w", &gz.to_string_lossy()])).unwrap();
    let index = dir.path().join("index");
    let tree = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "git --git-dir=\"$0\" update-index --add --cacheinfo 100644,{},history.sqlite.gz && git --git-dir=\"$0\" write-tree",
            blob.trim()
        ))
        .arg(&repo)
        .env("GIT_INDEX_FILE", &index)
        .output()
        .unwrap();
    assert!(tree.status.success());
    let tree = String::from_utf8(tree.stdout).unwrap();
    let commit = String::from_utf8(git(&repo, &["commit-tree", tree.trim(), "-m", "wal"])).unwrap();
    // Listed before any run id.
    let planted = format!("refs/greenshift/pending/{}", "0".repeat(32));
    git(&repo, &["update-ref", &planted, commit.trim()]);
    let good = save_pending(&repo, dir.path(), "good", "feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main).success();
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![good]].concat())
    );
}

/// A pending run whose reports history already holds under another source
/// label folds in as a replay: history keeps its own run and label, so the
/// publish says so rather than dropping
/// the pending run and its ref without a word.
#[test]
fn a_pending_run_replaying_reports_already_in_history_is_warned_of() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let report = dir.path().join("a.xml");
    std::fs::write(
        &report,
        r#"<testsuite name="gears"><testcase name="a" time="0.025"/></testsuite>"#,
    )
    .unwrap();
    let ingest = |db: &Path, source: &str| {
        assert_cmd::Command::cargo_bin("greenshift")
            .unwrap()
            .args(["ingest", "--db"])
            .arg(db)
            .args([
                "--commit", "abcdef1", "--source", source, "--branch", "feature",
            ])
            .arg(&report)
            .assert()
            .success();
    };
    let baseline = dir.path().join("baseline.sqlite");
    ingest(&baseline, "baseline");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let delta = dir.path().join("replay.sqlite");
    ingest(&delta, "replay");
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main)
        .success()
        .stderr(predicates::str::contains(format!(
            "⚠ pending history refs/greenshift/pending/{id} replays reports history already holds"
        )));
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&baseline), history_ids(&main)].concat())
    );
}

/// A pending ref's name comes from whoever pushed it, so the warning that
/// skips it shows the name escaped.
#[test]
fn a_skipped_pending_ref_name_is_shown_escaped() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let good = save_pending(&repo, dir.path(), "good", "feature");
    let commit = object_at(&repo, &format!("refs/greenshift/pending/{good}"));
    git(
        &repo,
        &[
            "update-ref",
            "refs/greenshift/pending/\u{202e}evil",
            &commit,
        ],
    );
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main)
        .success()
        .stderr(predicates::str::contains(
            r"⚠ pending history refs/greenshift/pending/\u{202e}evil was skipped",
        ));
}

/// Git allows a ref name that is not UTF-8; such a pending ref is skipped
/// like any other unreadable entry, not a failure of the whole publish.
#[cfg(unix)]
#[test]
fn a_pending_ref_name_that_is_not_utf8_is_skipped() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let good = save_pending(&repo, dir.path(), "good", "feature");
    let commit = object_at(&repo, &format!("refs/greenshift/pending/{good}"));
    let planted = Command::new("git")
        .arg("--git-dir")
        .arg(&repo)
        .arg("update-ref")
        .arg(std::ffi::OsStr::from_bytes(
            b"refs/greenshift/pending/\xffbad",
        ))
        .arg(&commit)
        .status()
        .unwrap();
    assert!(planted.success());
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main)
        .success()
        .stderr(predicates::str::contains(
            "⚠ pending history refs/greenshift/pending/\u{fffd}bad was skipped",
        ));
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![good]].concat())
    );
}

/// Listing `refs/greenshift/pending/*` also matches a branch whose name
/// ends that way; such a branch is neither folded nor deleted.
#[test]
fn a_branch_named_like_a_pending_ref_is_not_folded() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let id = save_pending(&repo, dir.path(), "branch", "feature");
    let pending = format!("refs/greenshift/pending/{id}");
    let branch = format!("refs/heads/{pending}");
    let commit = object_at(&repo, &pending);
    git(&repo, &["update-ref", &branch, &commit]);
    git(&repo, &["update-ref", "-d", &pending]);
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main).success();
    assert_eq!(object_at(&repo, &branch), commit);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        history_ids(&main)
    );
}

/// With nothing to fold, a default-branch publish does not need a remote
/// that accepts atomic pushes.
#[test]
fn a_publish_folding_nothing_needs_no_atomic_push() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    git(&repo, &["config", "receive.advertiseAtomic", "false"]);
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main).success();
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        history_ids(&main)
    );
}

/// A pending run replaying part of a report group history holds warns even
/// when every label matches history's.
#[test]
fn a_pending_run_replaying_part_of_a_report_group_is_warned_of() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let a = dir.path().join("a.xml");
    let b = dir.path().join("b.xml");
    std::fs::write(
        &a,
        r#"<testsuite name="g"><testcase name="a"/></testsuite>"#,
    )
    .unwrap();
    std::fs::write(
        &b,
        r#"<testsuite name="g"><testcase name="b"/></testsuite>"#,
    )
    .unwrap();
    let ingest = |db: &Path, reports: &[&Path]| {
        assert_cmd::Command::cargo_bin("greenshift")
            .unwrap()
            .args(["ingest", "--db"])
            .arg(db)
            .args([
                "--commit", "abcdef1", "--source", "ci", "--branch", "feature",
            ])
            .args(reports)
            .assert()
            .success();
    };
    let baseline = dir.path().join("baseline.sqlite");
    ingest(&baseline, &[&a, &b]);
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let delta = dir.path().join("replay.sqlite");
    ingest(&delta, &[&a]);
    pending(&repo, &delta, "push", "refs/heads/feature").success();
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish(&repo, &main)
        .success()
        .stderr(predicates::str::contains(
            "replays reports history already holds",
        ));
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
}

/// Commit the tree at `reference` anew, as if saved on 2000-01-01, and
/// point the ref at that commit; the new commit.
fn backdate(repo: &Path, reference: &str) -> String {
    let tree = object_at(repo, &format!("{reference}^{{tree}}"));
    let output = Command::new("git")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("GIT_AUTHOR_DATE", "2000-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2000-01-01T00:00:00Z")
        .arg("--git-dir")
        .arg(repo)
        .args(["commit-tree", &tree, "-m", "greenshift history"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let commit = String::from_utf8(output.stdout).unwrap().trim().to_owned();
    git(repo, &["update-ref", reference, &commit]);
    commit
}

/// Issue #81: a pending ref that never folds in is deleted, with a warning
/// naming it, by the first default-branch publish after it has been saved
/// for the time to live (14 days unless --pending-ttl-days says otherwise).
/// A newer one, and one with no commit to date it by, are left in place.
#[test]
fn an_unfoldable_pending_ref_past_its_time_to_live_is_deleted_with_a_warning() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let old = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "old", "main")
    );
    backdate(&repo, &old);
    let fresh = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "fresh", "main")
    );
    let undated = format!("refs/greenshift/pending/{}", "a".repeat(32));
    let blob = object_at(&repo, &format!("{fresh}:history.sqlite.gz"));
    git(&repo, &["update-ref", &undated, &blob]);
    let good = save_pending(&repo, dir.path(), "good", "feature");
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let assert = publish(&repo, &main).success();
    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(
        stderr.contains(&format!(
            "⚠ pending history {old} was skipped and deleted, unfolded for more than 14 days"
        )),
        "{stderr}"
    );
    for kept in [&fresh, &undated] {
        assert!(
            stderr.contains(&format!(
                "⚠ pending history {kept} was skipped and left in place"
            )),
            "{stderr}"
        );
    }
    assert_eq!(
        ref_names(&repo),
        sorted(vec!["refs/greenshift/history".to_owned(), fresh, undated])
    );
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), vec![good]].concat())
    );
}

#[test]
fn the_pending_time_to_live_is_set_in_days() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let old = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "old", "main")
    );
    backdate(&repo, &old);
    let fresh = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "fresh", "main")
    );
    let first = dir.path().join("first.sqlite");
    history_fixtures::record_on(&first, "first", "main");
    publish_with(&repo, &first, |command| {
        command.args(["--pending-ttl-days", "100000"]);
    })
    .success();
    assert_eq!(
        ref_names(&repo),
        sorted(vec![
            "refs/greenshift/history".to_owned(),
            old.clone(),
            fresh.clone()
        ])
    );
    let second = dir.path().join("second.sqlite");
    history_fixtures::record_on(&second, "second", "main");
    publish_with(&repo, &second, |command| {
        command.args(["--pending-ttl-days", "0"]);
    })
    .success()
    .stderr(predicates::str::contains(format!(
        "⚠ pending history {fresh} was skipped and deleted, unfolded for more than 0 days"
    )));
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
}

/// Outside CI, a canonical publish naming no default branch (or an empty
/// one) expires nothing, so --pending-ttl-days is ignored with a warning;
/// naming one, it governs that publish and nothing is said of ignoring it.
#[test]
fn the_pending_time_to_live_is_ignored_with_a_warning_without_a_default_branch() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let old = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "old", "main")
    );
    let commit = backdate(&repo, &old);
    let local = |source: &str, default_branch: &[&str]| {
        let db = dir.path().join(format!("{source}.sqlite"));
        history_fixtures::record_on(&db, source, "main");
        assert_cmd::Command::cargo_bin("greenshift")
            .unwrap()
            .env_remove("GITHUB_ACTIONS")
            .env_remove("GITHUB_EVENT_NAME")
            .env_remove("GITHUB_REF")
            .args(["history", "publish", "--remote"])
            .arg(&repo)
            .arg("--db")
            .arg(&db)
            .args(default_branch)
            .args(["--pending-ttl-days", "0"])
            .assert()
            .success()
    };
    let ignored = "--pending-ttl-days expires pending refs only on a default-branch publish; ignored without --default-branch";
    for (source, default_branch) in [("none", &[][..]), ("empty", &["--default-branch", ""][..])] {
        local(source, default_branch).stderr(predicates::str::contains(ignored));
        assert_eq!(object_at(&repo, &old), commit, "{source}");
    }
    local("named", &["--default-branch", "main"])
        .stderr(predicates::str::contains(ignored).not())
        .stderr(predicates::str::contains(format!(
            "⚠ pending history {old} was skipped and deleted"
        )));
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
}

/// An expired pending ref that moves between being read and the push fails
/// its lease; the publish retries, and what the ref now holds is newer.
#[cfg(unix)]
#[test]
fn an_expired_pending_ref_moved_before_the_push_is_retried_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let old = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "old", "main")
    );
    backdate(&repo, &old);
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let (stdout, pushes) = publish_racing(&repo, &main, dir.path(), 1, &old);
    assert_eq!(pushes, 2);
    assert_eq!(stdout.trim(), object_at(&repo, "refs/greenshift/history"));
    assert_eq!(
        ref_names(&repo),
        vec!["refs/greenshift/history".to_owned(), old]
    );
}

/// A pending ref whose object cannot be fetched has no time to count from
/// and is left in place, even when a lost compare-and-swap left a copy of
/// it, fetched by the first pass, in the publish's scratch repository.
#[cfg(unix)]
#[test]
fn an_expired_pending_ref_the_retry_cannot_fetch_is_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let baseline = dir.path().join("baseline.sqlite");
    history_fixtures::record_on(&baseline, "baseline", "main");
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .publish(&baseline, None)
        .unwrap();
    let branch = format!(
        "refs/greenshift/pending/{}",
        save_pending(&repo, dir.path(), "branch", "feature")
    );
    let commit = backdate(&repo, &branch);
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    let (stdout, pushes) = publish_racing_failing_fetch(
        &repo,
        &main,
        dir.path(),
        1,
        "refs/greenshift/history",
        &commit,
    );
    assert_eq!(pushes, 2);
    assert_eq!(stdout.trim(), object_at(&repo, "refs/greenshift/history"));
    assert_eq!(
        ref_names(&repo),
        vec!["refs/greenshift/history".to_owned(), branch.clone()]
    );
    assert_eq!(object_at(&repo, &branch), commit);
}

// Pull request runs, saved by a trusted `workflow_run` follow-up job on the
// base repository as `refs/greenshift/pending-pr/<run id>-<attempt>`.

/// The workflow whose pull request runs may be saved.
const TEST_WORKFLOW: &str = ".github/workflows/test.yml";
/// The base repository, as its `workflow_run` event names it.
const BASE: (u64, &str) = (7001, "example-org/example-repo");
/// A pull request head commit.
const HEAD_SHA: &str = "0123456789abcdef0123456789abcdef01234567";

/// The tests of `fixtures/nextest.xml`, one failing and one erroring, or,
/// when `green`, with every failure and error taken out.
fn nextest_junit(green: bool) -> String {
    let xml =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/nextest.xml"))
            .unwrap();
    if !green {
        return xml;
    }
    let mut out = xml;
    for tag in ["failure", "error"] {
        let (open, close) = (format!("<{tag} "), format!("</{tag}>"));
        while let Some(start) = out.find(&open) {
            let end = start + out[start..].find(&close).unwrap() + close.len();
            out.replace_range(start..end, "");
        }
    }
    out
}

/// `greenshift ingest` of the nextest fixture into a fresh store at `db`,
/// as a pull request's test job does it: inside attempt `attempt` of
/// GitHub Actions run `id`, at `commit`, on branch `feature`.
fn record_pull_request_run(db: &Path, id: u64, attempt: u64, commit: &str, green: bool) {
    let junit = db.with_extension("xml");
    std::fs::write(&junit, nextest_junit(green)).unwrap();
    let mut command = assert_cmd::Command::cargo_bin("greenshift").unwrap();
    for var in greenshift::cli::CI_REF_VARS {
        command.env_remove(var);
    }
    command
        .env_remove("GITHUB_SERVER_URL")
        .env("GITHUB_RUN_ID", id.to_string())
        .env("GITHUB_RUN_ATTEMPT", attempt.to_string())
        .env("GITHUB_HEAD_REF", "feature")
        .args(["ingest", "--source", "nextest", "--commit", commit, "--db"])
        .arg(db)
        .arg(&junit)
        .assert()
        .success();
}

/// A `workflow_run` event payload for attempt `attempt` of run `id` of the
/// workflow at `path`, triggered by `event` for a head at `head_sha` in
/// the repository `head`, as the base repository's follow-up job gets it.
fn workflow_run_payload(
    event: &str,
    path: &str,
    head: (u64, &str),
    id: u64,
    attempt: u64,
    head_sha: &str,
) -> String {
    serde_json::json!({
        "action": "completed",
        "workflow_run": {
            "id": id,
            "run_attempt": attempt,
            "event": event,
            "path": path,
            "head_sha": head_sha,
            "head_branch": "feature",
            "conclusion": "failure",
            "head_repository": {"id": head.0, "full_name": head.1},
            "repository": {"id": BASE.0, "full_name": BASE.1},
        },
        "repository": {"id": BASE.0, "full_name": BASE.1},
    })
    .to_string()
}

/// `history publish --pending --test-workflow` of `db` to `repo`, as the
/// base repository's `workflow_run` job runs it, on the default branch in a
/// run of its own, with `payload` as its event; `event` is the follow-up
/// job's own event name.
fn pending_pr(repo: &Path, db: &Path, event: &str, payload: &str) -> assert_cmd::assert::Assert {
    pending_pr_with(repo, db, event, payload, &[])
}

/// [`pending_pr`], with `extra` appended to its arguments.
fn pending_pr_with(
    repo: &Path,
    db: &Path,
    event: &str,
    payload: &str,
    extra: &[&str],
) -> assert_cmd::assert::Assert {
    let path = db.with_extension("event.json");
    std::fs::write(&path, payload).unwrap();
    let mut command = assert_cmd::Command::cargo_bin("greenshift").unwrap();
    command
        .env("GITHUB_ACTIONS", "true")
        .env("GITHUB_EVENT_NAME", event)
        .env("GITHUB_EVENT_PATH", &path)
        .env("GITHUB_REF", "refs/heads/main")
        .env("GITHUB_RUN_ID", "9001")
        .env("GITHUB_RUN_ATTEMPT", "1")
        .env_remove("GITHUB_SERVER_URL")
        .args([
            "history",
            "publish",
            "--pending",
            "--test-workflow",
            TEST_WORKFLOW,
        ])
        .arg("--remote")
        .arg(repo)
        .arg("--db")
        .arg(db)
        .args(extra);
    command.assert()
}

/// The commit of each run the snapshot at `reference` holds.
fn commits_at(repo: &Path, reference: &str, scratch: &Path) -> Vec<Option<String>> {
    runs_at(repo, reference, scratch);
    let path = scratch.join(format!("read-{}.sqlite", reference.replace('/', "-")));
    let conn = Connection::open(path).unwrap();
    let mut statement = conn.prepare("SELECT commit_sha FROM runs").unwrap();
    let commits = statement
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    commits
}

#[test]
fn a_same_repository_pull_request_run_is_saved_under_its_run_id_and_attempt_at_its_head() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 2, HEAD_SHA, false);
    let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4001, 2, HEAD_SHA);
    let reference = "refs/greenshift/pending-pr/4001-2";
    let output = pending_pr(&repo, &delta, "workflow_run", &payload)
        .success()
        .stderr(predicates::str::contains(format!("saved {reference}")))
        .get_output()
        .stdout
        .clone();
    let refs = greenshift_refs(&repo);
    assert_eq!(
        refs.iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        vec![reference]
    );
    assert_eq!(String::from_utf8(output).unwrap().trim(), refs[0].1);
    assert_eq!(runs_at(&repo, reference, dir.path()), vec![id]);
    assert_eq!(
        commits_at(&repo, reference, dir.path()),
        vec![Some(HEAD_SHA.to_owned())]
    );
    // Saved again, it is already there.
    pending_pr(&repo, &delta, "workflow_run", &payload)
        .success()
        .stderr(predicates::str::contains("already holds this run"));
    assert_eq!(greenshift_refs(&repo), refs);
}

#[test]
fn a_pull_request_run_from_a_fork_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let fork = (7002, "example-fork/example-repo");
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, fork, 4001, 1, HEAD_SHA);
    pending_pr(&repo, &delta, "workflow_run", &payload)
        .code(2)
        .stderr(predicates::str::contains("usage error"))
        .stderr(predicates::str::contains("fork"));
    assert_eq!(greenshift_refs(&repo), vec![]);
}

/// A fork, as its pull request run's `workflow_run` event names it.
const FORK: (u64, &str) = (7002, "fork-owner-example/example-repo");

#[test]
fn a_fork_run_without_a_vouched_fork_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, FORK, 4001, 1, HEAD_SHA);
    pending_pr(&repo, &delta, "workflow_run", &payload)
        .code(2)
        .stderr(predicates::str::contains(
            "pull request runs from forks are refused",
        ));
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn the_vouched_fork_run_is_saved_whatever_the_case_of_its_name() {
    for vouched in [FORK.1, "Fork-Owner-Example/EXAMPLE-repo"] {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("remote.git");
        repository(&repo);
        let delta = dir.path().join("pr.sqlite");
        record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
        let [id] = <[String; 1]>::try_from(history_ids(&delta)).unwrap();
        let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, FORK, 4001, 1, HEAD_SHA);
        let reference = "refs/greenshift/pending-pr/4001-1";
        pending_pr_with(
            &repo,
            &delta,
            "workflow_run",
            &payload,
            &["--vouched-fork", vouched],
        )
        .success()
        .stderr(predicates::str::contains(format!("saved {reference}")));
        assert_eq!(ref_names(&repo), vec![reference], "{vouched}");
        assert_eq!(runs_at(&repo, reference, dir.path()), vec![id]);
    }
}

#[test]
fn a_fork_other_than_the_vouched_one_is_refused_naming_both() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, FORK, 4001, 1, HEAD_SHA);
    pending_pr_with(
        &repo,
        &delta,
        "workflow_run",
        &payload,
        &["--vouched-fork", "ada-example/example-repo"],
    )
    .code(2)
    .stderr(predicates::str::contains(
        "the pull request head is in fork-owner-example/example-repo, a fork of example-org/example-repo, \
         not the vouched fork ada-example/example-repo; it is refused",
    ));
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn a_vouched_fork_changes_nothing_for_a_same_repository_run() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4001, 1, HEAD_SHA);
    let reference = "refs/greenshift/pending-pr/4001-1";
    pending_pr_with(
        &repo,
        &delta,
        "workflow_run",
        &payload,
        &["--vouched-fork", FORK.1],
    )
    .success()
    .stderr(predicates::str::contains(format!("saved {reference}")))
    .stderr(predicates::str::contains("⚠").not());
    assert_eq!(ref_names(&repo), vec![reference]);
}

/// A malformed `--vouched-fork` is refused before the event, the store or
/// the remote is read: none of them exists here.
#[test]
fn a_malformed_vouched_fork_is_refused_before_anything_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing");
    for malformed in [
        "noslash",
        "a/b/c",
        "/repo",
        "owner/",
        "owner/re po",
        "owner/..",
    ] {
        assert_cmd::Command::cargo_bin("greenshift")
            .unwrap()
            .env("GITHUB_ACTIONS", "true")
            .env("GITHUB_EVENT_NAME", "workflow_run")
            .env("GITHUB_EVENT_PATH", missing.join("event.json"))
            .env("GITHUB_REF", "refs/heads/main")
            .args([
                "history",
                "publish",
                "--pending",
                "--test-workflow",
                TEST_WORKFLOW,
                "--vouched-fork",
                malformed,
            ])
            .arg("--remote")
            .arg(missing.join("remote.git"))
            .arg("--db")
            .arg(missing.join("pr.sqlite"))
            .assert()
            .code(2)
            .stderr(predicates::str::contains("--vouched-fork"))
            .stderr(predicates::str::contains("OWNER/REPO"))
            .stderr(predicates::str::contains("could not be read").not());
    }
    assert!(!missing.exists());
}

#[test]
fn a_vouched_fork_run_not_triggered_by_a_pull_request_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload("push", TEST_WORKFLOW, FORK, 4001, 1, HEAD_SHA);
    pending_pr_with(
        &repo,
        &delta,
        "workflow_run",
        &payload,
        &["--vouched-fork", FORK.1],
    )
    .code(2)
    .stderr(predicates::str::contains(
        "only workflow runs triggered by pull_request may save pending history",
    ));
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn a_pull_request_run_of_another_workflow_is_refused_and_nothing_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload(
        "pull_request",
        ".github/workflows/lint.yml",
        BASE,
        4001,
        1,
        HEAD_SHA,
    );
    pending_pr(&repo, &delta, "workflow_run", &payload)
        .code(2)
        .stderr(predicates::str::contains("is not the test workflow"));
    assert_eq!(greenshift_refs(&repo), vec![]);
}

/// A fast job that runs only part of the suite on draft pull requests is a
/// workflow of its own, so its runs never record, from the same repository
/// or not.
#[test]
fn a_draft_only_fast_job_never_records() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("draft.sqlite");
    record_pull_request_run(&delta, 4005, 1, HEAD_SHA, true);
    let payload = workflow_run_payload(
        "pull_request",
        ".github/workflows/draft-fast.yml",
        BASE,
        4005,
        1,
        HEAD_SHA,
    );
    pending_pr(&repo, &delta, "workflow_run", &payload)
        .code(2)
        .stderr(predicates::str::contains(
            "workflow run of .github/workflows/draft-fast.yml is not the test workflow",
        ));
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn pull_request_events_stay_refused_with_a_test_workflow() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4001, 1, HEAD_SHA);
    for event in ["pull_request", "pull_request_target"] {
        pending_pr(&repo, &delta, event, &payload)
            .code(2)
            .stderr(predicates::str::contains(
                "publishing history from pull requests is refused",
            ));
    }
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn a_workflow_run_not_triggered_by_a_pull_request_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    for event in ["pull_request_target", "push", "workflow_dispatch"] {
        let payload = workflow_run_payload(event, TEST_WORKFLOW, BASE, 4001, 1, HEAD_SHA);
        pending_pr(&repo, &delta, "workflow_run", &payload)
            .code(2)
            .stderr(predicates::str::contains(
                "only workflow runs triggered by pull_request may save pending history",
            ));
    }
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn a_workflow_run_save_needs_its_test_workflow_and_event() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4001, 1, HEAD_SHA);
    let event = dir.path().join("event.json");
    std::fs::write(&event, &payload).unwrap();
    pending_with(
        &repo,
        &delta,
        "workflow_run",
        "refs/heads/main",
        |command| {
            command.env("GITHUB_EVENT_PATH", &event);
        },
    )
    .code(2)
    .stderr(predicates::str::contains("requires --test-workflow"));
    pending_with(
        &repo,
        &delta,
        "workflow_run",
        "refs/heads/main",
        |command| {
            command
                .env_remove("GITHUB_EVENT_PATH")
                .args(["--test-workflow", TEST_WORKFLOW]);
        },
    )
    .code(2)
    .stderr(predicates::str::contains("GITHUB_EVENT_PATH"));
    for broken in [
        "not json",
        "{}",
        r#"{"workflow_run": {"event": "pull_request"}}"#,
    ] {
        pending_pr(&repo, &delta, "workflow_run", broken)
            .code(2)
            .stderr(predicates::str::contains("workflow_run event"));
    }
    assert_eq!(greenshift_refs(&repo), vec![]);
}

#[test]
fn a_pull_request_artifact_not_recorded_in_that_run_at_its_head_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    // Recorded at the ephemeral merge commit, not the head.
    let merge = dir.path().join("merge.sqlite");
    record_pull_request_run(
        &merge,
        4001,
        1,
        "89abcdef0123456789abcdef0123456789abcdef",
        false,
    );
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4001, 1, HEAD_SHA);
    pending_pr(&repo, &merge, "workflow_run", &payload)
        .code(2)
        .stderr(predicates::str::contains("not at the head commit"));
    // Recorded in another attempt of the run than the event names.
    let other = dir.path().join("other.sqlite");
    record_pull_request_run(&other, 4001, 2, HEAD_SHA, false);
    pending_pr(&repo, &other, "workflow_run", &payload)
        .code(2)
        .stderr(predicates::str::contains(
            "not recorded in the workflow run",
        ));
    // A run recorded outside any CI run names none.
    let local = dir.path().join("local.sqlite");
    history_fixtures::record_on(&local, "nextest", "feature");
    pending_pr(&repo, &local, "workflow_run", &payload).code(2);
    assert_eq!(greenshift_refs(&repo), vec![]);
}

/// A pull request's red run, then the green run of its fix: once both fold
/// in, the test that failed is still rich, as it is for branch pushes.
#[test]
fn a_folded_red_pull_request_run_keeps_its_failing_test_rich() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let red = dir.path().join("red.sqlite");
    record_pull_request_run(&red, 4001, 1, HEAD_SHA, false);
    let red_payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4001, 1, HEAD_SHA);
    pending_pr(&repo, &red, "workflow_run", &red_payload).success();
    let fix_sha = "fedcba9876543210fedcba9876543210fedcba98";
    let green = dir.path().join("green.sqlite");
    record_pull_request_run(&green, 4002, 1, fix_sha, true);
    let green_payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4002, 1, fix_sha);
    pending_pr(&repo, &green, "workflow_run", &green_payload).success();
    assert_eq!(
        ref_names(&repo),
        vec![
            "refs/greenshift/pending-pr/4001-1",
            "refs/greenshift/pending-pr/4002-1"
        ]
    );
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish_with(&repo, &main, |command| {
        command.env_remove("GITHUB_SERVER_URL");
    })
    .success();
    assert_eq!(ref_names(&repo), vec!["refs/greenshift/history"]);
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        sorted([history_ids(&main), history_ids(&red), history_ids(&green)].concat())
    );
    let restored = dir.path().join("restored.sqlite");
    assert_cmd::Command::cargo_bin("greenshift")
        .unwrap()
        .args(["history", "restore", "--remote"])
        .arg(&repo)
        .arg("--db")
        .arg(&restored)
        .assert()
        .success();
    let selected = assert_cmd::Command::cargo_bin("greenshift")
        .unwrap()
        .args(["select", "--source", "nextest", "--min-runs", "1", "--db"])
        .arg(&restored)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let selected = String::from_utf8(selected).unwrap();
    assert!(
        selected.lines().any(|line| line.starts_with("rich\t")
            && line.ends_with("\tsprocket-works\twidgets::rejects_a_bent_cog")),
        "{selected}"
    );
}

/// A pending pull request run must name its run in its contents as its ref
/// does, as a branch push's must: one moved to another run's ref stays out.
#[test]
fn a_pending_pull_request_ref_holding_another_run_is_skipped_and_left_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let delta = dir.path().join("pr.sqlite");
    record_pull_request_run(&delta, 4001, 1, HEAD_SHA, false);
    let payload = workflow_run_payload("pull_request", TEST_WORKFLOW, BASE, 4001, 1, HEAD_SHA);
    pending_pr(&repo, &delta, "workflow_run", &payload).success();
    let saved = object_at(&repo, "refs/greenshift/pending-pr/4001-1");
    let moved = "refs/greenshift/pending-pr/4001-2";
    git(&repo, &["update-ref", moved, &saved]);
    git(
        &repo,
        &["update-ref", "-d", "refs/greenshift/pending-pr/4001-1"],
    );
    let main = dir.path().join("main.sqlite");
    history_fixtures::record_on(&main, "main", "main");
    publish_with(&repo, &main, |command| {
        command.env_remove("GITHUB_SERVER_URL");
    })
    .success()
    .stderr(predicates::str::contains(format!(
        "pending history {moved} was skipped and left in place"
    )));
    assert_eq!(
        ref_names(&repo),
        vec!["refs/greenshift/history".to_owned(), moved.to_owned()]
    );
    assert_eq!(
        runs_at(&repo, "refs/greenshift/history", dir.path()),
        history_ids(&main)
    );
}
