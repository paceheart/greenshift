//! `greenshift import rtptorrent` on a few HikariCP jobs cut from the
//! RTPTorrent dataset (fixtures/rtptorrent, see ATTRIBUTION there): the
//! history holds what the job table says, `select` reads it, and a second
//! import adds nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;
use rusqlite::Connection;

const PROJECT: &str = "brettwooldridge@HikariCP";

fn project_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("rtptorrent")
        .join(PROJECT)
}

fn greenshift() -> Command {
    let mut cmd = Command::cargo_bin("greenshift").expect("binary builds");
    for var in greenshift::cli::CI_REF_VARS {
        cmd.env_remove(var);
    }
    cmd
}

fn import(db: &Path) -> assert_cmd::assert::Assert {
    greenshift()
        .args(["import", "rtptorrent"])
        .arg(project_dir())
        .arg("--history")
        .arg(db)
        .assert()
}

/// What the job table says, read here on its own: each job's verdict per
/// test class, a class failing in a job when any of its rows there has a
/// failure, else erroring when any has an error, else skipped when every
/// method of every row was, else passing.
fn source_verdicts() -> BTreeMap<(u64, String), &'static str> {
    let table = std::fs::read_to_string(project_dir().join(format!("{PROJECT}.csv"))).unwrap();
    let rank = |verdict: &str| {
        ["skipped", "passed", "error", "failed"]
            .iter()
            .position(|v| *v == verdict)
    };
    let mut verdicts = BTreeMap::new();
    for line in table.lines().skip(1) {
        let fields: Vec<&str> = line.split(',').collect();
        let number = |i: usize| fields[i].parse::<u64>().unwrap();
        let verdict = if number(5) > 0 {
            "failed"
        } else if number(6) > 0 {
            "error"
        } else if number(7) >= number(4) {
            "skipped"
        } else {
            "passed"
        };
        let slot = verdicts
            .entry((number(0), fields[1].to_owned()))
            .or_insert(verdict);
        if rank(verdict) > rank(slot) {
            *slot = verdict;
        }
    }
    verdicts
}

/// The history's results: (job, class) to outcome, the job read back from
/// the run's recorded file entry.
fn stored_verdicts(db: &Path) -> BTreeMap<(u64, String), String> {
    let conn = Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT f.path, t.suite, t.name, r.outcome FROM results r
             JOIN tests t ON t.id = r.test_id
             JOIN run_files f ON f.run_id = r.run_id",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, Vec<u8>>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .unwrap();
    rows.map(|row| {
        let (path, suite, name, outcome) = row.unwrap();
        assert_eq!(name, "*", "a row is a whole test class");
        ((job_of(&path), suite), outcome)
    })
    .collect()
}

/// The job id in a run's file entry, `<table>#travisJobId=<id>&granularity=class`.
fn job_of(path: &[u8]) -> u64 {
    let path = std::str::from_utf8(path).unwrap();
    let rest = path
        .strip_prefix(&format!("{PROJECT}.csv#travisJobId="))
        .unwrap();
    rest.strip_suffix("&granularity=class")
        .unwrap()
        .parse()
        .unwrap()
}

/// A run's job, commit, source, whether partial, and branch.
type Run = (u64, Option<String>, String, bool, Option<String>);

fn table_counts(db: &Path) -> Vec<i64> {
    let conn = Connection::open(db).unwrap();
    [
        "runs",
        "run_files",
        "tests",
        "results",
        "report_memberships",
    ]
    .iter()
    .map(|table| {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    })
    .collect()
}

#[test]
fn test_import_matches_the_job_table_and_select_reads_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    import(&db).success().stdout(predicate::str::starts_with(
        "greenshift: imported 8 runs (4 failing, 2 with no commit) with 151 results",
    ));

    let source = source_verdicts();
    let stored = stored_verdicts(&db);
    assert_eq!(
        stored
            .iter()
            .map(|(key, outcome)| (key.clone(), outcome.as_str()))
            .collect::<BTreeMap<_, _>>(),
        source
    );
    let count = |verdicts: &mut dyn Iterator<Item = &str>| {
        let mut counts = BTreeMap::new();
        for verdict in verdicts {
            *counts.entry(verdict.to_owned()).or_insert(0) += 1;
        }
        counts
    };
    let source_counts = count(&mut source.values().copied());
    assert_eq!(
        count(&mut stored.values().map(String::as_str)),
        source_counts
    );
    assert_eq!(
        source_counts,
        BTreeMap::from([
            ("error".to_owned(), 15),
            ("failed".to_owned(), 6),
            ("passed".to_owned(), 130),
        ])
    );
    let jobs: BTreeSet<u64> = source.keys().map(|(job, _)| *job).collect();
    let failing: BTreeSet<u64> = source
        .iter()
        .filter(|(_, verdict)| matches!(**verdict, "failed" | "error"))
        .map(|((job, _), _)| *job)
        .collect();
    assert_eq!((jobs.len(), failing.len()), (8, 4));

    let conn = Connection::open(&db).unwrap();
    let runs: Vec<Run> = conn
        .prepare(
            "SELECT f.path, u.commit_sha, u.source, u.partial, u.branch
             FROM runs u JOIN run_files f ON f.run_id = u.id ORDER BY u.id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((
                job_of(&row.get::<_, Vec<u8>>(0)?),
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    // One run per job, oldest job first, whatever the table's order.
    assert_eq!(
        runs.iter().map(|run| run.0).collect::<Vec<_>>(),
        jobs.iter().copied().collect::<Vec<_>>()
    );
    let failing_runs: BTreeSet<u64> = conn
        .prepare(
            "SELECT DISTINCT f.path FROM results r JOIN run_files f ON f.run_id = r.run_id
             WHERE r.outcome IN ('failed', 'error')",
        )
        .unwrap()
        .query_map([], |row| Ok(job_of(&row.get::<_, Vec<u8>>(0)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(failing_runs, failing);
    assert!(runs
        .iter()
        .all(|run| run.2 == "rtptorrent" && !run.3 && run.4.is_none()));
    let commit = |job: u64| runs.iter().find(|run| run.0 == job).unwrap().1.clone();
    assert_eq!(
        commit(16923567).as_deref(),
        Some("e35c939ed2298580a975d20344d66dd713f8cf8f")
    );
    // Built two commits: which one it tested is not known.
    assert_eq!(commit(61885623), None);
    // In no row of the commits table.
    assert_eq!(commit(61566686), None);

    greenshift()
        .args(["select", "--min-runs", "1", "--db"])
        .arg(&db)
        .assert()
        .success()
        .stdout(predicate::str::starts_with("rich\t"))
        .stdout(predicate::str::contains(
            "\tcom.zaxxer.hikari.TestMetrics\t*\n",
        ));
}

#[test]
fn test_importing_again_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    import(&db).success();
    let before = table_counts(&db);
    let bytes = std::fs::read(&db).unwrap();
    import(&db)
        .success()
        .stdout(predicate::str::starts_with(
            "greenshift: imported 0 runs (0 failing, 0 with no commit) with 0 results",
        ))
        .stdout(predicate::str::contains("; 8 jobs already recorded\n"));
    assert_eq!(table_counts(&db), before);
    assert_eq!(before, [8, 8, 22, 151, 8]);
    assert_eq!(std::fs::read(&db).unwrap(), bytes);
}

#[test]
fn test_a_malformed_table_records_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("someone@gadget");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(
        project.join("someone@gadget.csv"),
        "travisJobId,testName,index,duration,count,failures,errors,skipped\n\
         1,org.example.Gears,0,1,1,0,0,0\n\
         2,org.example.Gears,0,soon,1,0,0,0\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("tr_all_built_commits.csv"),
        "tr_job_id,git_commit_id\n",
    )
    .unwrap();
    let db = dir.path().join("history.sqlite");
    greenshift()
        .args(["import", "rtptorrent"])
        .arg(&project)
        .arg("--db")
        .arg(&db)
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "line 3: duration is not a number of seconds",
        ));
    assert!(!db.exists());
}

#[test]
fn test_commits_and_source_options_are_the_ones_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let commits = dir.path().join("other_commits.csv");
    // Job 61566686 is in no row of the dataset's commits table; this one
    // gives it a commit, and no other job one.
    std::fs::write(
        &commits,
        "tr_job_id,git_commit_id\n61566686,0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    let db = dir.path().join("history.sqlite");
    greenshift()
        .args(["import", "rtptorrent"])
        .arg(project_dir())
        .arg("--db")
        .arg(&db)
        .arg("--commits")
        .arg(&commits)
        .args(["--source", "elsewhere"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "greenshift: imported 8 runs (4 failing, 7 with no commit)",
        ));
    let conn = Connection::open(&db).unwrap();
    let runs: Vec<(u64, Option<String>, String)> = conn
        .prepare(
            "SELECT f.path, u.commit_sha, u.source
             FROM runs u JOIN run_files f ON f.run_id = u.id ORDER BY u.id",
        )
        .unwrap()
        .query_map([], |row| {
            Ok((job_of(&row.get::<_, Vec<u8>>(0)?), row.get(1)?, row.get(2)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(runs.len(), 8);
    assert!(runs.iter().all(|run| run.2 == "elsewhere"));
    let with_commit: Vec<(u64, &str)> = runs
        .iter()
        .filter_map(|run| run.1.as_deref().map(|sha| (run.0, sha)))
        .collect();
    assert_eq!(
        with_commit,
        [(61566686, "0123456789abcdef0123456789abcdef01234567")]
    );
}

#[test]
fn test_importing_again_under_another_source_warns_and_keeps_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    import(&db).success();
    // The same source again: nothing to warn of.
    import(&db).success().stderr("");
    greenshift()
        .args(["import", "rtptorrent"])
        .arg(project_dir())
        .arg("--db")
        .arg(&db)
        .args(["--source", "elsewhere"])
        .assert()
        .success()
        .stdout(predicate::str::contains("; 8 jobs already recorded\n"))
        .stderr(predicate::str::contains(
            "greenshift: warning: existing metadata retained, including source",
        ));
    let conn = Connection::open(&db).unwrap();
    let sources: Vec<String> = conn
        .prepare("SELECT DISTINCT source FROM runs")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(sources, ["rtptorrent"]);
}

#[test]
fn test_the_project_dir_given_as_dot_is_refused_with_how_to_name_it() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    greenshift()
        .current_dir(project_dir())
        .args(["import", "rtptorrent", "."])
        .arg("--db")
        .arg(&db)
        .assert()
        .failure()
        .stderr(
            "greenshift: error: .: give the project directory by its name, \
             e.g. ../<user>@<project>\n",
        );
    assert!(!db.exists());
}

/// Inside a symlinked project directory, `.` and `..` lead where the
/// kernel says, the link's target, not the name as spelled; both are
/// refused rather than read under the target's name.
#[cfg(unix)]
#[test]
fn test_dot_and_dot_dot_through_a_symlinked_project_dir_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let target = root.path().join("store").join("x");
    std::fs::create_dir_all(target.join("sub")).unwrap();
    std::fs::copy(
        project_dir().join(format!("{PROJECT}.csv")),
        target.join("someone@gadget.csv"),
    )
    .unwrap();
    let data = root.path().join("ds");
    std::fs::create_dir(&data).unwrap();
    std::os::unix::fs::symlink(
        Path::new("..").join("store").join("x"),
        data.join("someone@gadget"),
    )
    .unwrap();
    let db = root.path().join("history.sqlite");
    for (cwd, spelling) in [
        (data.join("someone@gadget"), "."),
        (root.path().to_path_buf(), "ds/someone@gadget/sub/.."),
    ] {
        greenshift()
            .current_dir(&cwd)
            .args(["import", "rtptorrent", spelling])
            .arg("--db")
            .arg(&db)
            .assert()
            .failure()
            .stderr(format!(
                "greenshift: error: {spelling}: give the project directory by its name, \
                 e.g. ../<user>@<project>\n"
            ));
    }
    assert!(!db.exists());
}

/// A job's key is its commit and its rows, so a job imported again with
/// another commit (or none) is another report and is recorded again. This
/// pins that; changing the key model has to change it on purpose.
#[test]
fn test_importing_again_with_a_changed_commit_records_the_job_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    import(&db).success();
    assert_eq!(table_counts(&db)[0], 8);
    // Gives job 61566686, with no commit before, a commit, and takes away
    // the commit of the six jobs that had one: seven changed, one not.
    let commits = dir.path().join("one_commit.csv");
    std::fs::write(
        &commits,
        "tr_job_id,git_commit_id\n61566686,0123456789abcdef0123456789abcdef01234567\n",
    )
    .unwrap();
    greenshift()
        .args(["import", "rtptorrent"])
        .arg(project_dir())
        .arg("--db")
        .arg(&db)
        .arg("--commits")
        .arg(&commits)
        .assert()
        .success()
        .stdout(predicate::str::starts_with(
            "greenshift: imported 7 runs (4 failing, 6 with no commit)",
        ))
        .stdout(predicate::str::contains("; 1 job already recorded\n"));
    assert_eq!(table_counts(&db)[0], 15);
}
