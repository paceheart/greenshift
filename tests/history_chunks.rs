//! The published form of history: packed chunks behind a manifest.

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;

use greenshift::backfill;
use greenshift::history::{Remote, RestoreOutcome, HISTORY_REF};
use greenshift::junit::{Outcome, TestCase};
use greenshift::report_key::{CommitId, ReportKey, ReportKeySet};
use greenshift::store::{NewRun, Store};
use greenshift::tainted::Tainted;
use rusqlite::Connection;
use serde_json::Value;

#[cfg(unix)]
#[path = "common/history_cas.rs"]
mod history_cas;

// Only the repository: these runs have results.
#[allow(dead_code)]
#[path = "common/history_fixtures.rs"]
mod history_fixtures;
use history_fixtures::repository;

fn git(repo: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_text(repo: &Path, args: &[&str]) -> String {
    String::from_utf8(git(repo, args))
        .unwrap()
        .trim()
        .to_owned()
}

/// `git` with `input` on its standard input.
fn git_fed(repo: &Path, args: &[&str], input: &[u8]) -> String {
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), input).unwrap();
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .stdin(std::fs::File::open(file.path()).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn remote(repo: &Path, chunk_bytes: usize) -> Remote {
    Remote::new(repo.to_str().unwrap())
        .unwrap()
        .with_chunk_bytes(NonZeroUsize::new(chunk_bytes).unwrap())
}

/// A chunk size nothing here reaches.
const ROOMY: usize = 1 << 20;

/// The manifest at the tip of `repo`'s history.
fn manifest(repo: &Path) -> Value {
    let text = git(
        repo,
        &["cat-file", "blob", &format!("{HISTORY_REF}:manifest.json")],
    );
    serde_json::from_slice(&text).unwrap()
}

fn listed<'a>(manifest: &'a Value, tier: &str) -> &'a Vec<Value> {
    manifest[tier].as_array().unwrap()
}

fn chunk_file(chunk: &Value) -> String {
    format!("chunk-{}.gz", chunk["sha256"].as_str().unwrap())
}

/// The parents the commit object at `commit` names.
fn parents(repo: &Path, commit: &str) -> Vec<String> {
    git_text(repo, &["cat-file", "commit", commit])
        .lines()
        .take_while(|line| !line.is_empty())
        .filter_map(|line| line.strip_prefix("parent "))
        .map(str::to_owned)
        .collect()
}

/// Every row of every table a snapshot carries, named by history id and test
/// name rather than by SQLite's row numbers.
fn rows(db: &Path) -> Vec<String> {
    let conn = Connection::open(db).unwrap();
    let mut rows = Vec::new();
    for sql in [
        "SELECT 'test',quote(suite),quote(name) FROM tests ORDER BY suite,name",
        "SELECT 'run',quote(history_id),quote(commit_sha),quote(source),quote(ingested_at),
                quote(partial),quote(branch),quote(tag),quote(ci_run),quote(started_at)
         FROM runs ORDER BY history_id",
        "SELECT 'file',history_id,position,quote(path) FROM run_files
         JOIN runs ON runs.id=run_id ORDER BY history_id,position",
        "SELECT 'report',history_id,namespace,fingerprint_version,digest FROM report_memberships
         JOIN runs ON runs.id=run_id ORDER BY history_id,namespace,digest",
        "SELECT 'result',history_id,quote(suite),quote(name),outcome,quote(duration_ms) FROM results
         JOIN runs ON runs.id=run_id JOIN tests ON tests.id=test_id
         ORDER BY history_id,suite,name",
    ] {
        let mut statement = conn.prepare(sql).unwrap();
        let columns = statement.column_count();
        let read = statement
            .query_map([], |row| {
                (0..columns)
                    .map(|column| {
                        Ok(match row.get_ref(column)? {
                            rusqlite::types::ValueRef::Integer(number) => number.to_string(),
                            value => value.as_str().unwrap().to_owned(),
                        })
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap();
        rows.extend(read.map(|row| row.unwrap().join("|")));
    }
    rows
}

fn count(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row("SELECT count(*) FROM runs", [], |row| row.get(0))
        .unwrap()
}

fn history_ids(db: &Path) -> Vec<String> {
    Connection::open(db)
        .unwrap()
        .prepare("SELECT history_id FROM runs ORDER BY history_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// What `select` answers from `db`, its diagnostics included.
fn select(db: &Path, sources: &[&str]) -> String {
    let mut command = assert_cmd::Command::cargo_bin("greenshift").unwrap();
    command.args(["select", "--min-runs", "3", "--db"]).arg(db);
    for source in sources {
        command.args(["--source", source]);
    }
    let output = command.output().unwrap();
    format!(
        "{:?}\n{}\n{}",
        output.status.code(),
        String::from_utf8(output.stdout).unwrap(),
        String::from_utf8(output.stderr)
            .unwrap()
            .replace(db.to_str().unwrap(), "DB")
    )
}

/// Record run `index` of an invented history of `tests` tests: which ones
/// are there, how they end and how long they take all vary with `index`.
fn record_run(db: &Path, index: usize, tests: usize) {
    let cases: Vec<_> = (0..tests)
        .filter(|test| !(test + index).is_multiple_of(11))
        .map(|test| {
            let outcome = match (test * 7 + index * 3) % 23 {
                0 => Outcome::Failed,
                1 if test % 2 == 0 => Outcome::Error,
                2 => Outcome::Skipped,
                _ => Outcome::Passed,
            };
            TestCase::new(
                Tainted::raw(format!("gears.module-{}", test % 3)),
                Tainted::raw(format!("turns-{test:03}")),
                outcome,
                (!(test + index).is_multiple_of(5)).then_some((test * 131 + index * 17) as i64),
            )
        })
        .collect();
    let commit = format!("{:040x}", index + 1).parse::<CommitId>().unwrap();
    let started = format!("2024-01-{:02}T{:02}:00:00.000Z", 1 + index / 24, index % 24);
    Store::open(db)
        .unwrap()
        .record_run(
            &NewRun {
                commit: Some(&commit),
                source: if index % 3 == 2 { "disk" } else { "memory" },
                files: &[PathBuf::from(format!("out/run-{index}.xml"))],
                partial: index % 13 == 12,
                branch: Some("main"),
                tag: None,
                ci_run: None,
                started_at: Some(&started),
            },
            &cases,
        )
        .unwrap();
}

/// A store of its own holding run `index` alone.
fn one_run(dir: &Path, index: usize, tests: usize) -> PathBuf {
    let db = dir.join(format!("run-{index}.sqlite"));
    record_run(&db, index, tests);
    db
}

/// Point the history ref at a commit of `files`, and return the commit.
fn plant(repo: &Path, files: &[(&str, &[u8])], parents: &[&str]) -> String {
    let tree: String = files
        .iter()
        .map(|(name, bytes)| {
            let blob = git_fed(repo, &["hash-object", "-w", "--stdin"], bytes);
            format!("100644 blob {blob}\t{name}\n")
        })
        .collect();
    let tree = git_fed(repo, &["mktree"], tree.as_bytes());
    let mut args = vec!["commit-tree", &tree];
    for parent in parents {
        args.extend(["-p", parent]);
    }
    let commit = git_fed(repo, &args, b"planted\n");
    git(repo, &["update-ref", HISTORY_REF, &commit]);
    commit
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn the_first_publish_has_no_previous_manifest_and_restores() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let db = one_run(dir.path(), 0, 20);
    let oid = remote(&repo, ROOMY).publish(&db, None).unwrap();
    assert_eq!(parents(&repo, oid.oid()), Vec::<String>::new());
    let manifest = manifest(&repo);
    assert_eq!(manifest["format"], 1);
    assert_eq!(manifest["archive"], Value::Null);
    assert_eq!(listed(&manifest, "archived").len(), 0);
    let recent = listed(&manifest, "recent");
    assert_eq!(recent.len(), 1);
    assert_eq!(
        git_text(&repo, &["ls-tree", "--name-only", HISTORY_REF]),
        format!("{}\nmanifest.json", chunk_file(&recent[0]))
    );
    let restored = dir.path().join("restored.sqlite");
    remote(&repo, ROOMY).restore(&restored, None).unwrap();
    assert_eq!(rows(&restored), rows(&db));
}

#[test]
fn a_first_publish_larger_than_a_chunk_has_its_archive_as_its_only_parent() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let db = one_run(dir.path(), 0, 40);
    let oid = remote(&repo, 100).publish(&db, None).unwrap();
    let manifest = manifest(&repo);
    let archive = manifest["archive"].as_str().unwrap();
    assert_eq!(parents(&repo, oid.oid()), [archive]);
    assert_eq!(parents(&repo, archive), Vec::<String>::new());
    let restored = dir.path().join("restored.sqlite");
    remote(&repo, ROOMY).restore(&restored, None).unwrap();
    assert_eq!(rows(&restored), rows(&db));
}

#[test]
fn a_later_tip_names_the_previous_manifest_and_its_archive_as_parents() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, 900);
    let mut tips: Vec<String> = Vec::new();
    let mut archives = std::collections::BTreeSet::new();
    let mut sealed: Vec<Value> = Vec::new();
    for index in 0..20 {
        let db = one_run(dir.path(), index, 20);
        let oid = transport.publish(&db, None).unwrap().oid().to_owned();
        let manifest = manifest(&repo);
        let mut expected: Vec<String> = tips.last().cloned().into_iter().collect();
        if let Some(archive) = manifest["archive"].as_str() {
            expected.push(archive.to_owned());
            archives.insert(archive.to_owned());
            // The archive holds the sealed chunks and nothing else; the tip
            // holds none of them.
            let mut names: Vec<_> = listed(&manifest, "archived")
                .iter()
                .map(chunk_file)
                .collect();
            names.sort();
            names.dedup();
            assert_eq!(
                git_text(&repo, &["ls-tree", "--name-only", archive]),
                names.join("\n")
            );
            let tip = git_text(&repo, &["ls-tree", "--name-only", HISTORY_REF]);
            assert!(names.iter().all(|name| !tip.contains(name)));
        }
        assert_eq!(parents(&repo, &oid), expected);
        // A sealed chunk never changes, moves or goes.
        assert!(listed(&manifest, "archived").starts_with(&sealed));
        sealed = listed(&manifest, "archived").clone();
        tips.push(oid);
    }
    assert!(archives.len() > 1 && archives.len() < 20, "{archives:?}");
    // Every publish was a fast-forward from the one before.
    git(
        &repo,
        &["merge-base", "--is-ancestor", &tips[0], HISTORY_REF],
    );
}

#[test]
fn the_same_history_split_ten_ways_selects_the_same() {
    const RUNS: usize = 18;
    let dir = tempfile::tempdir().unwrap();
    let whole = dir.path().join("whole.sqlite");
    for index in 0..RUNS {
        record_run(&whole, index, 24);
    }
    let sources: [&[&str]; 4] = [&["memory"], &["disk"], &["memory", "disk"], &[]];
    let expected: Vec<_> = sources.map(|sources| select(&whole, sources)).into();
    // Control: the answers are rankings, and differ between sources.
    assert!(expected[0].lines().count() > 5, "{}", expected[0]);
    assert_ne!(expected[0], expected[1]);
    let ids: Vec<String> = Connection::open(&whole)
        .unwrap()
        .prepare("SELECT history_id FROM runs ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut layouts = std::collections::BTreeSet::new();
    let mut database = None;
    // Chunk size, and how many runs each publish adds.
    for (split, (chunk_bytes, batch)) in [
        (17, RUNS),
        (64, RUNS),
        (150, 6),
        (333, 5),
        (700, 3),
        (1_000, RUNS),
        (1_500, 2),
        (4_000, 2),
        (ROOMY, RUNS),
        (ROOMY, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let repo = dir.path().join(format!("split-{split}.git"));
        repository(&repo);
        let transport = remote(&repo, chunk_bytes);
        for (number, runs) in ids.chunks(batch).enumerate() {
            let delta = dir.path().join(format!("delta-{split}-{number}.sqlite"));
            std::fs::copy(&whole, &delta).unwrap();
            let conn = Connection::open(&delta).unwrap();
            conn.pragma_update(None, "foreign_keys", true).unwrap();
            let kept: Vec<_> = runs.iter().map(|id| format!("'{id}'")).collect();
            conn.execute(
                &format!(
                    "DELETE FROM runs WHERE history_id NOT IN ({})",
                    kept.join(",")
                ),
                [],
            )
            .unwrap();
            // A publish brings only the names its own runs use.
            conn.execute(
                "DELETE FROM tests WHERE id NOT IN (SELECT test_id FROM results)",
                [],
            )
            .unwrap();
            drop(conn);
            transport.publish(&delta, None).unwrap();
        }
        let manifest = manifest(&repo);
        let mut sizes = Vec::new();
        for tier in ["archived", "recent"] {
            for chunk in listed(&manifest, tier) {
                let bytes = chunk["bytes"].as_u64().unwrap();
                assert!((1..=chunk_bytes as u64).contains(&bytes), "{chunk}");
                sizes.push(bytes);
            }
        }
        layouts.insert(sizes);
        let restored = dir.path().join(format!("restored-{split}.sqlite"));
        remote(&repo, ROOMY).restore(&restored, None).unwrap();
        assert_eq!(rows(&restored), rows(&whole), "split {split}");
        // The very same database, row numbers and all.
        let bytes = std::fs::read(&restored).unwrap();
        assert!(
            *database.get_or_insert_with(|| bytes.clone()) == bytes,
            "split {split}"
        );
        for (sources, expected) in sources.iter().zip(&expected) {
            assert_eq!(
                &select(&restored, sources),
                expected,
                "split {split}, sources {sources:?}"
            );
        }
    }
    // Control: ten layouts, no two alike.
    assert_eq!(layouts.len(), 10);
}

#[test]
fn a_run_spanning_chunks_is_restored_whole_or_not_at_all() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, 200);
    let db = one_run(dir.path(), 0, 60);
    transport.publish(&db, None).unwrap();
    let manifest = manifest(&repo);
    let archived = listed(&manifest, "archived");
    assert!(archived.len() >= 3, "one run spans chunks: {manifest}");
    let cold = dir.path().join("cold.sqlite");
    remote(&repo, ROOMY).restore(&cold, None).unwrap();
    assert_eq!(rows(&cold), rows(&db), "control: every chunk is there");

    let local = dir.path().join("local.sqlite");
    record_run(&local, 7, 5);
    let before = rows(&local);
    let archive = manifest["archive"].as_str().unwrap();
    let second = git_text(
        &repo,
        &[
            "rev-parse",
            &format!("{archive}:{}", chunk_file(&archived[1])),
        ],
    );
    // As a forge that lost the object would serve it: not at all.
    std::fs::remove_file(repo.join("objects").join(&second[..2]).join(&second[2..])).unwrap();
    for db in [&dir.path().join("absent.sqlite"), &local] {
        let existed = db.exists();
        let error = remote(&repo, ROOMY).restore(db, None).unwrap_err();
        assert!(error.to_string().contains("incomplete"), "{error}");
        assert_eq!(db.exists(), existed);
    }
    assert_eq!(rows(&local), before);
    // A publisher that cannot read all of history adds nothing to it.
    let tip = git_text(&repo, &["rev-parse", HISTORY_REF]);
    let next = one_run(dir.path(), 1, 5);
    assert!(remote(&repo, 200).publish(&next, None).is_err());
    assert_eq!(git_text(&repo, &["rev-parse", HISTORY_REF]), tip);
}

#[test]
fn a_manifest_naming_a_chunk_that_is_not_there_is_refused_as_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, ROOMY);
    for index in 0..2 {
        transport
            .publish(&one_run(dir.path(), index, 10), None)
            .unwrap();
    }
    let manifest = manifest(&repo);
    let read = |chunk: &Value| {
        let name = chunk_file(chunk);
        let bytes = git(
            &repo,
            &["cat-file", "blob", &format!("{HISTORY_REF}:{name}")],
        );
        (name, bytes)
    };
    let chunks: Vec<_> = listed(&manifest, "recent").iter().map(read).collect();
    let text = manifest.to_string();
    let output = dir.path().join("restored.sqlite");
    let whole = [
        ("manifest.json", text.as_bytes()),
        (&chunks[0].0, &chunks[0].1),
        (&chunks[1].0, &chunks[1].1),
    ];
    plant(&repo, &whole, &[]);
    transport.restore(&output, None).unwrap();
    assert_eq!(count(&output), 2, "control: the planted commit is readable");
    std::fs::remove_file(&output).unwrap();

    plant(&repo, &whole[..2], &[]);
    let error = transport.restore(&output, None).unwrap_err().to_string();
    assert!(error.contains("incomplete"), "{error}");
    // Another chunk's bytes under the missing one's name are not it.
    plant(
        &repo,
        &[whole[0], whole[1], (&chunks[1].0, &chunks[0].1)],
        &[],
    );
    let error = transport.restore(&output, None).unwrap_err().to_string();
    assert!(error.contains("does not match"), "{error}");
    assert!(!output.exists());
}

/// A re-run of a publish job, say, whose run is already in history.
#[test]
fn a_publish_with_nothing_to_add_leaves_the_tip_and_names_it() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, ROOMY);
    let first = one_run(dir.path(), 0, 10);
    transport.publish(&first, None).unwrap();
    let second = one_run(dir.path(), 1, 10);
    let tip = transport.publish(&second, None).unwrap().oid().to_owned();
    // A push would fail: this remote refuses every one.
    git(&repo, &["config", "receive.maxInputSize", "1"]);
    assert!(
        transport
            .publish(&one_run(dir.path(), 2, 10), None)
            .is_err(),
        "control"
    );
    let cache = dir.path().join("cache");
    for db in [&first, &second] {
        assert_eq!(transport.publish(db, Some(&cache)).unwrap().oid(), tip);
    }
    assert_eq!(git_text(&repo, &["rev-parse", HISTORY_REF]), tip);
    // The cache copy is as good as after a push.
    let restored = dir.path().join("restored.sqlite");
    transport.restore(&restored, Some(&cache)).unwrap();
    assert_eq!(count(&restored), 2);
    assert!(cache.join(&tip).join("manifest.json").exists());

    // A pending run that history holds already is still cleared away.
    git(&repo, &["config", "--unset", "receive.maxInputSize"]);
    let pending = transport.publish_pending(&second).unwrap();
    let published = transport
        .publish_folding(
            &first,
            None,
            Some("trunk"),
            "github.com",
            std::time::Duration::from_secs(86_400),
            &greenshift::history::PublishBackoff::default(),
        )
        .unwrap();
    assert_eq!(parents(&repo, published.oid()), [tip.as_str()]);
    let left = git_text(&repo, &["for-each-ref", pending.reference()]);
    assert_eq!(left, "");
}

/// The commands under the README's "Repairing published history", run as they
/// are written there. Whether they succeeded.
#[cfg(unix)]
fn repair(repo: &Path) -> bool {
    let readme = concat!(env!("CARGO_MANIFEST_DIR"), "/README.md");
    let readme = std::fs::read_to_string(readme).unwrap();
    let (_, section) = readme
        .split_once("### Repairing published history")
        .unwrap();
    let (_, block) = section.split_once("```sh\n").unwrap();
    let (commands, _) = block.split_once("```").unwrap();
    let directory = tempfile::tempdir().unwrap();
    Command::new("sh")
        .args(["-c", commands])
        .current_dir(directory.path())
        .env("url", format!("file://{}", repo.display()))
        .env("HOME", directory.path())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[cfg(unix)]
#[test]
fn a_tip_with_a_missing_chunk_is_repaired_as_the_readme_says() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    git(&repo, &["config", "uploadpack.allowFilter", "true"]);
    let transport = remote(&repo, ROOMY);
    let runs: Vec<_> = (0..3).map(|index| one_run(dir.path(), index, 10)).collect();
    let first = transport.publish(&runs[0], None).unwrap().oid().to_owned();
    // Control: the one publication there is has none to go back to.
    assert!(!repair(&repo));
    assert_eq!(git_text(&repo, &["rev-parse", HISTORY_REF]), first);
    transport.publish(&runs[1], None).unwrap();
    let newest = chunk_file(listed(&manifest(&repo), "recent").last().unwrap());
    let blob = git_text(&repo, &["rev-parse", &format!("{HISTORY_REF}:{newest}")]);
    std::fs::remove_file(repo.join("objects").join(&blob[..2]).join(&blob[2..])).unwrap();
    assert!(transport.publish(&runs[2], None).is_err());

    assert!(repair(&repo));
    assert_eq!(git_text(&repo, &["rev-parse", HISTORY_REF]), first);
    // Publishing works again, and brings back the run the repair removed.
    for run in [&runs[2], &runs[1]] {
        transport.publish(run, None).unwrap();
    }
    let restored = dir.path().join("restored.sqlite");
    transport.restore(&restored, None).unwrap();
    let mut expected: Vec<_> = runs.iter().flat_map(|run| history_ids(run)).collect();
    expected.sort();
    assert_eq!(history_ids(&restored), expected);
}

/// A manifest made by hand can leave chunks out and still be whole by its own
/// account. A publish on top of one is refused while the manifest before it
/// says more was there.
#[test]
fn a_publish_on_a_manifest_that_lists_less_than_the_one_before_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, ROOMY);
    for index in 0..3 {
        transport
            .publish(&one_run(dir.path(), index, 10), None)
            .unwrap();
    }
    let tip = git_text(&repo, &["rev-parse", HISTORY_REF]);
    let whole = manifest(&repo);
    let files: Vec<_> = listed(&whole, "recent")
        .iter()
        .map(|chunk| {
            let name = chunk_file(chunk);
            let bytes = git(
                &repo,
                &["cat-file", "blob", &format!("{HISTORY_REF}:{name}")],
            );
            (name, bytes)
        })
        .collect();
    let plant_first = |kept: usize, parents: &[&str]| {
        let mut manifest = whole.clone();
        manifest["recent"].as_array_mut().unwrap().truncate(kept);
        let text = manifest.to_string();
        let mut planted = vec![("manifest.json", text.as_bytes())];
        for (name, bytes) in &files[..kept] {
            planted.push((name, bytes));
        }
        plant(&repo, &planted, parents)
    };
    let next = one_run(dir.path(), 3, 10);
    for kept in [0, 2] {
        let planted = plant_first(kept, &[&tip]);
        let error = transport.publish(&next, None).unwrap_err().to_string();
        assert!(error.contains("incomplete"), "{error}");
        assert!(
            error.contains(&format!("before it, at commit {tip}")),
            "{error}"
        );
        assert_eq!(git_text(&repo, &["rev-parse", HISTORY_REF]), planted);
    }
    // Nothing is missing from the same chunks under a new commit, and
    // history begun anew has no manifest before it.
    for (kept, parents, runs) in [(3, &[tip.as_str()][..], 4), (2, &[], 3)] {
        plant_first(kept, parents);
        transport.publish(&next, None).unwrap();
        let restored = dir.path().join(format!("restored-{kept}.sqlite"));
        transport.restore(&restored, None).unwrap();
        assert_eq!(count(&restored), runs);
    }
}

#[cfg(unix)]
#[test]
fn of_two_publishers_from_one_tip_the_loser_retries_and_both_runs_are_kept_once() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    let other = dir.path().join("other.git");
    repository(&repo);
    let transport = remote(&repo, ROOMY);
    let baseline = one_run(dir.path(), 0, 20);
    let start = transport.publish(&baseline, None).unwrap().oid().to_owned();
    // The winner publishes from the same tip, in a copy of the repository,
    // and its tip lands between the loser's read and the loser's push.
    assert!(Command::new("cp")
        .arg("-r")
        .args([&repo, &other])
        .status()
        .unwrap()
        .success());
    // Each store holds the run they share, restored, beside its own.
    let [winning, losing] = [1, 2].map(|index| {
        let db = dir.path().join(format!("writer-{index}.sqlite"));
        transport.restore(&db, None).unwrap();
        record_run(&db, index, 20);
        db
    });
    let winner = remote(&other, ROOMY)
        .publish(&winning, None)
        .unwrap()
        .oid()
        .to_owned();
    assert_eq!(parents(&other, &winner), [start.as_str()]);
    let (mut command, log) = history_cas::command(dir.path(), &repo, &other, &winner, &losing);
    let output = command.assert().success().get_output().stdout.clone();
    let loser = String::from_utf8(output).unwrap().trim().to_owned();
    assert_eq!(std::fs::read_to_string(log).unwrap().lines().count(), 2);
    assert_eq!(git_text(&repo, &["rev-parse", HISTORY_REF]), loser);
    assert_eq!(parents(&repo, &loser), [winner.as_str()]);

    let fresh = dir.path().join("fresh.sqlite");
    remote(&repo, ROOMY).restore(&fresh, None).unwrap();
    let mut expected = history_ids(&winning);
    expected.extend(history_ids(&losing));
    expected.sort();
    expected.dedup();
    assert_eq!(expected.len(), 3);
    assert_eq!(history_ids(&fresh), expected);

    // The winner's snapshot outlives an immediate garbage collection.
    git(&repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&repo, &["gc", "--quiet", "--prune=now"]);
    git(&repo, &["update-ref", HISTORY_REF, &winner]);
    let earlier = dir.path().join("earlier.sqlite");
    remote(&repo, ROOMY).restore(&earlier, None).unwrap();
    assert_eq!(history_ids(&earlier), history_ids(&winning));
}

#[test]
fn a_live_run_read_again_from_its_logs_counts_once_and_a_rerun_counts_again() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, 300);
    let commit = "406d3a0678406d3a0678406d3a0678406d3a0678"
        .parse::<CommitId>()
        .unwrap();
    let live = |attempt: u64| {
        let db = dir.path().join(format!("live-{attempt}.sqlite"));
        let identity = backfill::github::run_identity("github.com", 102, attempt);
        Store::open(&db)
            .unwrap()
            .record_run(
                &NewRun {
                    commit: Some(&commit),
                    source: "nextest",
                    files: &[],
                    partial: false,
                    branch: Some("main"),
                    tag: None,
                    ci_run: Some(&backfill::ci_run(&identity)),
                    started_at: None,
                },
                &[TestCase::new(
                    Tainted::raw("sprocket-works"),
                    Tainted::raw("widgets::parses_a_sprocket"),
                    Outcome::Passed,
                    Some(4),
                )],
            )
            .unwrap();
        db
    };
    let on_commit = |db: &Path| -> i64 {
        Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT count(*) FROM runs WHERE commit_sha=?1",
                [commit.as_str()],
                |row| row.get(0),
            )
            .unwrap()
    };
    // The recording's run 102 is attempt 2 of that commit's run.
    let read_logs = |db: &Path| {
        assert_cmd::Command::cargo_bin("greenshift")
            .unwrap()
            .env_remove("GITHUB_TOKEN")
            .args(["backfill", "--repo", "acme/widgets", "--db"])
            .arg(db)
            .arg("--recorded")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/backfill/github"))
            .assert()
            .success();
    };
    transport.publish(&live(2), None).unwrap();
    let restored = dir.path().join("restored.sqlite");
    transport.restore(&restored, None).unwrap();
    read_logs(&restored);
    assert!(count(&restored) > 1, "control: the logs gave other runs");
    assert_eq!(on_commit(&restored), 1);
    transport.publish(&restored, None).unwrap();
    // Another attempt at the same commit is another run.
    transport.publish(&live(3), None).unwrap();
    let fresh = dir.path().join("fresh.sqlite");
    transport.restore(&fresh, None).unwrap();
    assert_eq!(on_commit(&fresh), 2);
    assert_eq!(count(&fresh), count(&restored) + 1);
}

#[test]
fn a_gzipped_sqlite_history_is_read_and_converted_with_the_same_picks() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let old = dir.path().join("old.sqlite");
    for index in 0..20 {
        record_run(&old, index, 24);
    }
    let database = gzip(&std::fs::read(&old).unwrap());
    let planted = plant(&repo, &[("history.sqlite.gz", &database)], &[]);
    let before = dir.path().join("before.sqlite");
    let transport = remote(&repo, 2_000);
    transport.restore(&before, None).unwrap();
    assert_eq!(rows(&before), rows(&old), "control: the old form is read");

    // Publishing what is already there converts it and adds nothing.
    let converted = transport.publish(&old, None).unwrap().oid().to_owned();
    assert_eq!(manifest(&repo)["format"], 1);
    assert!(!parents(&repo, &converted).contains(&planted));
    let after = dir.path().join("after.sqlite");
    transport.restore(&after, None).unwrap();
    assert_eq!(rows(&after), rows(&old));
    for sources in [&["memory"][..], &["disk"], &["memory", "disk"]] {
        assert_eq!(select(&after, sources), select(&old, sources));
    }
    // The converted history grows as any other.
    transport
        .publish(&one_run(dir.path(), 21, 24), None)
        .unwrap();
    let grown = dir.path().join("grown.sqlite");
    transport.restore(&grown, None).unwrap();
    assert_eq!(count(&grown), 21);
}

#[test]
fn every_stored_value_survives_the_packed_form() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let db = dir.path().join("awkward.sqlite");
    record_run(&db, 3, 30);
    // A keyed import, which has report memberships.
    let xml = br#"<testsuite name="gears"><testcase name="meshes"/></testsuite>"#;
    let commit = "ab".repeat(20).parse::<CommitId>().unwrap();
    let keys = ReportKeySet::new([ReportKey::from_bytes(Some(&commit), xml)]).unwrap();
    Store::open(&db)
        .unwrap()
        .record_import(
            &NewRun {
                commit: Some(&commit),
                source: "",
                files: &[],
                partial: true,
                branch: None,
                tag: Some("v1.0\n\u{1f980}"),
                ci_run: Some(&"0f".repeat(32)),
                started_at: Some("1970-01-01T00:00:00.000Z"),
            },
            &keys,
            &[TestCase::new(
                Tainted::raw(""),
                Tainted::raw(""),
                Outcome::Skipped,
                None,
            )],
        )
        .unwrap();
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO tests(suite,name) VALUES ('unused','named by no result'),('\u{e9}'||char(0)||'x','{}');
         INSERT INTO runs(commit_sha,source,ingested_at,history_id,started_at)
             VALUES ('not a commit; $(echo)','s','whenever','{}',''),(NULL,'s','','{}',NULL);
         INSERT INTO run_files SELECT id,7,X'FF002F0A' FROM runs;
         INSERT INTO results SELECT (SELECT max(id) FROM runs),id,'passed',{} FROM tests WHERE suite='unused';
         INSERT INTO results SELECT (SELECT max(id) FROM runs),id,'error',0 FROM tests WHERE name='meshes' OR name LIKE 'turns-00%';",
        "long".repeat(5_000),
        "0".repeat(32),
        "f".repeat(32),
        i64::MAX,
    ))
    .unwrap();
    // A start never recorded is read, everywhere, as the time of recording.
    let mut expected = rows(&db);
    for row in &mut expected {
        if row.starts_with(&format!("run|'{}'", "f".repeat(32))) {
            *row = row.replace("|NULL|NULL|NULL|NULL", "|NULL|NULL|NULL|''");
        }
    }
    drop(conn);
    for chunk_bytes in [50, ROOMY] {
        let transport = remote(&repo, chunk_bytes);
        transport.publish(&db, None).unwrap();
        let restored = dir.path().join(format!("restored-{chunk_bytes}.sqlite"));
        transport.restore(&restored, None).unwrap();
        assert_eq!(rows(&restored), expected);
        git(&repo, &["update-ref", "-d", HISTORY_REF]);
    }
}

#[test]
fn a_published_format_from_a_later_release_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let db = one_run(dir.path(), 0, 5);
    let transport = remote(&repo, ROOMY);
    transport.publish(&db, None).unwrap();
    let mut later = manifest(&repo);
    let chunk = chunk_file(&listed(&later, "recent")[0]);
    let bytes = git(
        &repo,
        &["cat-file", "blob", &format!("{HISTORY_REF}:{chunk}")],
    );
    let plant_manifest = |manifest: &Value| {
        plant(
            &repo,
            &[
                ("manifest.json", manifest.to_string().as_bytes()),
                (&chunk, &bytes),
            ],
            &[],
        )
    };
    let output = dir.path().join("restored.sqlite");
    // Room for what a later release adds beside the chunks: a field this
    // one does not know changes nothing about reading them.
    later["summary"] = "summary.gz".into();
    plant_manifest(&later);
    transport.restore(&output, None).unwrap();
    std::fs::remove_file(&output).unwrap();

    later["format"] = 2.into();
    let planted = plant_manifest(&later);
    for error in [
        transport.restore(&output, None).unwrap_err(),
        transport.publish(&db, None).unwrap_err(),
    ] {
        let error = error.to_string();
        assert!(error.contains("format 2"), "{error}");
        assert!(error.contains("upgrade greenshift"), "{error}");
    }
    assert!(!output.exists());
    assert_eq!(git_text(&repo, &["rev-parse", HISTORY_REF]), planted);
}

#[test]
fn an_archive_that_is_not_a_parent_of_its_tip_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, 100);
    transport
        .publish(&one_run(dir.path(), 0, 30), None)
        .unwrap();
    let text = manifest(&repo).to_string();
    let archive = manifest(&repo)["archive"].as_str().unwrap().to_owned();
    let output = dir.path().join("restored.sqlite");
    let files = [("manifest.json", text.as_bytes())];
    plant(&repo, &files, &[&archive]);
    transport.restore(&output, None).unwrap();
    std::fs::remove_file(&output).unwrap();
    plant(&repo, &files, &[]);
    let error = transport.restore(&output, None).unwrap_err().to_string();
    assert!(error.contains("not a parent"), "{error}");
}

/// A shallow fetch of the tip brings the manifest and the recent chunks but
/// no archived one; the archive can then be fetched by its commit id alone.
#[test]
fn a_shallow_fetch_of_the_tip_leaves_the_archive_behind() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, 900);
    for index in 0..12 {
        transport
            .publish(&one_run(dir.path(), index, 20), None)
            .unwrap();
    }
    let manifest = manifest(&repo);
    let client = dir.path().join("client.git");
    repository(&client);
    let has = |reference: &str, chunk: &Value| {
        let blob = git_text(
            &repo,
            &["rev-parse", &format!("{reference}:{}", chunk_file(chunk))],
        );
        Command::new("git")
            .arg("--git-dir")
            .arg(&client)
            .args(["cat-file", "-e", &blob])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let url = format!("file://{}", repo.display());
    git(
        &client,
        &["fetch", "--quiet", "--depth=1", &url, HISTORY_REF],
    );
    let archive = manifest["archive"].as_str().unwrap();
    let (archived, recent) = (listed(&manifest, "archived"), listed(&manifest, "recent"));
    assert!(!archived.is_empty() && !recent.is_empty(), "{manifest}");
    assert!(recent.iter().all(|chunk| has(HISTORY_REF, chunk)));
    assert!(archived.iter().all(|chunk| !has(archive, chunk)));
    git(&client, &["fetch", "--quiet", "--depth=1", &url, archive]);
    assert!(archived.iter().all(|chunk| has(archive, chunk)));
}

/// What a publish sends is its own run and the chunks it rewrote, never the
/// archive the remote already holds.
#[test]
fn a_publish_does_not_send_the_archive_again() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    // Keep every push as the pack it came in.
    git(&repo, &["config", "transfer.unpackLimit", "1"]);
    let packs = || -> std::collections::BTreeMap<PathBuf, u64> {
        std::fs::read_dir(repo.join("objects/pack"))
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.path().extension().is_some_and(|kind| kind == "pack"))
            .map(|entry| (entry.path(), entry.metadata().unwrap().len()))
            .collect()
    };
    let big = dir.path().join("big.sqlite");
    for index in 0..30 {
        record_run(&big, index, 200);
    }
    remote(&repo, 4_000).publish(&big, None).unwrap();
    let first = packs();
    assert_eq!(first.len(), 1);
    let archive = manifest(&repo)["archive"].clone();
    remote(&repo, 4_000)
        .publish(&one_run(dir.path(), 31, 10), None)
        .unwrap();
    assert_eq!(manifest(&repo)["archive"], archive);
    let sent: u64 = packs()
        .iter()
        .filter(|(path, _)| !first.contains_key(*path))
        .map(|(_, bytes)| bytes)
        .sum();
    let whole: u64 = first.values().sum();
    assert!(
        0 < sent && sent * 5 < whole,
        "sent {sent} bytes to a remote that already had {whole}"
    );
}

/// Publishing one small run at a time neither piles up recent chunks nor
/// seals small ones.
#[test]
fn many_small_publishes_keep_few_recent_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let transport = remote(&repo, ROOMY);
    let mut most = 0;
    for index in 0..24 {
        transport
            .publish(&one_run(dir.path(), index, 2), None)
            .unwrap();
        let manifest = manifest(&repo);
        assert!(listed(&manifest, "archived").is_empty());
        most = most.max(listed(&manifest, "recent").len());
    }
    // Seven alone and two merged, never the 24 there were publishes.
    assert_eq!(most, 9);
    let restored = dir.path().join("restored.sqlite");
    transport.restore(&restored, None).unwrap();
    assert_eq!(count(&restored), 24);
}

#[test]
fn a_cache_copy_holds_the_archive_and_a_damaged_one_falls_back_to_the_ref() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let cache = dir.path().join("cache");
    let db = one_run(dir.path(), 0, 40);
    let transport = remote(&repo, 200);
    let oid = transport
        .publish(&db, Some(&cache))
        .unwrap()
        .oid()
        .to_owned();
    let expected = rows(&db);
    let restored = dir.path().join("restored.sqlite");
    let restore = || {
        let _ = std::fs::remove_file(&restored);
        assert!(matches!(
            remote(&repo, ROOMY)
                .restore(&restored, Some(&cache))
                .unwrap(),
            RestoreOutcome::Restored(_)
        ));
        rows(&restored)
    };
    // With the remote's objects gone, only the cache can answer.
    let objects = repo.join("objects");
    let aside = dir.path().join("objects-aside");
    let tip = objects.join(&oid[..2]).join(&oid[2..]);
    std::fs::create_dir(&aside).unwrap();
    let archive = manifest(&repo)["archive"].as_str().unwrap().to_owned();
    let archived = objects.join(&archive[..2]).join(&archive[2..]);
    std::fs::rename(&archived, aside.join("archive")).unwrap();
    assert!(remote(&repo, ROOMY)
        .restore(&dir.path().join("uncached.sqlite"), None)
        .is_err());
    assert_eq!(restore(), expected);
    std::fs::rename(aside.join("archive"), &archived).unwrap();
    assert!(tip.exists());

    let entry = cache.join(&oid);
    let names: Vec<_> = std::fs::read_dir(&entry)
        .unwrap()
        .map(|file| file.unwrap().path())
        .collect();
    assert!(names.len() > 5, "{names:?}");
    for path in names {
        let bytes = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"damaged").unwrap();
        assert_eq!(restore(), expected, "{path:?} damaged");
        std::fs::remove_file(&path).unwrap();
        assert_eq!(restore(), expected, "{path:?} missing");
        std::fs::write(&path, bytes).unwrap();
    }
}

/// An older release cached history as the one database it published. Such a
/// copy of the current tip still answers, checked as it was.
#[test]
fn a_cache_copy_of_a_gzipped_sqlite_history_is_read_and_checked() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("remote.git");
    repository(&repo);
    let db = one_run(dir.path(), 0, 10);
    let database = gzip(&std::fs::read(&db).unwrap());
    let oid = plant(&repo, &[("history.sqlite.gz", &database)], &[]);
    let copy = dir.path().join("cache").join(&oid);
    std::fs::create_dir_all(&copy).unwrap();
    std::fs::write(
        copy.join("commit"),
        git(&repo, &["cat-file", "commit", &oid]),
    )
    .unwrap();
    std::fs::write(copy.join("history.sqlite.gz"), &database).unwrap();
    let blob = git_text(&repo, &["rev-parse", &format!("{oid}:history.sqlite.gz")]);
    std::fs::remove_file(repo.join("objects").join(&blob[..2]).join(&blob[2..])).unwrap();
    let restored = dir.path().join("restored.sqlite");
    let cache = dir.path().join("cache");
    assert!(remote(&repo, ROOMY).restore(&restored, None).is_err());
    remote(&repo, ROOMY)
        .restore(&restored, Some(&cache))
        .unwrap();
    assert_eq!(rows(&restored), rows(&db));
    std::fs::remove_file(&restored).unwrap();
    let other = gzip(&std::fs::read(one_run(dir.path(), 1, 10)).unwrap());
    std::fs::write(copy.join("history.sqlite.gz"), other).unwrap();
    assert!(remote(&repo, ROOMY)
        .restore(&restored, Some(&cache))
        .is_err());
}
