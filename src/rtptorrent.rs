//! Reading one project of the RTPTorrent dataset (Mattis et al., MSR 2020,
//! <https://zenodo.org/records/3712290>) as greenshift runs: what
//! `greenshift import rtptorrent` records.
//!
//! A project directory `<user>@<project>` holds the job table
//! `<user>@<project>.csv`, with one row per test class per Travis CI job:
//!
//! ```text
//! travisJobId,testName,index,duration,count,failures,errors,skipped
//! ```
//!
//! The dataset's readme says `testName` is the "Java class name of the
//! test case" and `count` the "Total number of test methods executed", so
//! a row is a test class, not a method. The jobs' commits are in
//! `tr_all_built_commits.csv` (`tr_job_id,git_commit_id`), one row per
//! commit a job built, at the dataset's root, beside the project
//! directories.
//!
//! Each job becomes one [`Job`]:
//!
//! - **Tests.** A row is the test with suite `testName` and name
//!   [`CLASS_NAME`]: the whole class, whose methods the dataset does not
//!   name.
//! - **Verdict.** `failures` above 0 is failed, else `errors` above 0 is
//!   error, else every method skipped (or none run) is skipped, else
//!   passed. A class can have several rows in one job (one per build of
//!   the project in the job, say); the store combines them as it
//!   combines a repeated test: the most severe outcome, durations summed.
//! - **Duration.** `duration`, in seconds, rounded to whole milliseconds.
//! - **Commit.** The job's commit when it built exactly one. A job that
//!   built several (a push of several commits) has none: the dataset does
//!   not say which of them the job tested. Neither does it give a job's
//!   branch or start time, so runs have neither.
//! - **Order.** Jobs in ascending `travisJobId`, Travis's job ids being
//!   one increasing sequence, whatever order the table lists them in.

use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use crate::junit::{seconds_to_ms, Outcome, TestCase};
use crate::store::CommitId;
use crate::tainted::Tainted;

/// The test name every row gets: the row is the whole class.
pub const CLASS_NAME: &str = "*";

/// The name of the commits table, at the dataset's root.
pub const COMMITS_FILE: &str = "tr_all_built_commits.csv";

/// The job table's header, exactly.
const JOB_HEADER: &str = "travisJobId,testName,index,duration,count,failures,errors,skipped";

/// The commits table's header, exactly.
const COMMITS_HEADER: &str = "tr_job_id,git_commit_id";

/// What every job's identity starts with, before the project and the job.
const KEY_PREFIX: &str = "greenshift rtptorrent job v1\n";

/// Why a project could not be read.
#[derive(Debug, thiserror::Error)]
pub enum RtptorrentError {
    #[error("{path}: give the project directory by its name, e.g. ../<user>@<project>")]
    NoProjectName { path: Tainted },
    #[error("{path}: directory name is not UTF-8")]
    ProjectNameNotUtf8 { path: Tainted },
    #[error("could not read {path}")]
    Io {
        path: Tainted,
        #[source]
        source: std::io::Error,
    },
    #[error("{path}: not UTF-8")]
    NotUtf8 { path: Tainted },
    #[error("{path}: first line is \"{found}\", expected \"{expected}\"")]
    Header {
        path: Tainted,
        found: Tainted,
        expected: &'static str,
    },
    #[error("{path} line {line}: {why}: \"{text}\"")]
    Row {
        path: Tainted,
        line: usize,
        why: &'static str,
        text: Tainted,
    },
    #[error("{path}: no jobs")]
    Empty { path: Tainted },
}

/// One Travis CI job of the project, as a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    id: u64,
    commit: Option<CommitId>,
    commits_built: usize,
    cases: Vec<TestCase>,
    rows: Vec<String>,
}

impl Job {
    /// `travisJobId`.
    pub fn id(&self) -> u64 {
        self.id
    }
    /// The commit the job built, when it built exactly one.
    pub fn commit(&self) -> Option<&CommitId> {
        self.commit.as_ref()
    }
    /// How many commits the commits table lists for the job.
    pub fn commits_built(&self) -> usize {
        self.commits_built
    }
    /// One test case per row, in the table's order; a class with several
    /// rows has several cases.
    pub fn cases(&self) -> &[TestCase] {
        &self.cases
    }
    /// Whether any row failed or errored.
    pub fn failed(&self) -> bool {
        self.cases
            .iter()
            .any(|c| matches!(c.outcome(), Outcome::Failed | Outcome::Error))
    }
    /// The bytes that identify the job's results in `project`: the
    /// project, the job id and the job's rows as the table has them, in
    /// its order, each ended by a newline.
    pub fn key_bytes(&self, project: &str) -> Vec<u8> {
        let mut bytes = format!("{KEY_PREFIX}{project}\n{}\n", self.id).into_bytes();
        for row in &self.rows {
            bytes.extend_from_slice(row.as_bytes());
            bytes.push(b'\n');
        }
        bytes
    }
}

/// One project's jobs, oldest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    name: String,
    table: PathBuf,
    jobs: Vec<Job>,
}

impl Project {
    /// `<user>@<project>`, the directory's name.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The job table read.
    pub fn table(&self) -> &Path {
        &self.table
    }
    /// The jobs, in ascending job id.
    pub fn jobs(&self) -> &[Job] {
        &self.jobs
    }
}

/// The commits table for the project at `dir` when none is given: the
/// dataset's root, the directory above `dir` as spelled (`.` for a bare
/// name), never `<dir>/..`, which leads above a symlink's target.
pub fn default_commits(dir: &Path) -> PathBuf {
    match dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(COMMITS_FILE),
        _ => Path::new(".").join(COMMITS_FILE),
    }
}

/// Read the project at `dir`, with the jobs' commits from `commits`. The
/// project's name is the last component of `dir` as spelled (a symlink
/// keeps its own name; a trailing `/` or `/.` is no component). A path
/// that does not end in a name, such as `.`, `<dir>/..` or `/`, is
/// refused: where it leads (through a symlink, say) is not how it is
/// spelled.
pub fn read_project(dir: &Path, commits: &Path) -> Result<Project, RtptorrentError> {
    let Some(std::path::Component::Normal(name)) = dir.components().next_back() else {
        return Err(RtptorrentError::NoProjectName {
            path: Tainted::from(dir),
        });
    };
    let name = name
        .to_str()
        .ok_or_else(|| RtptorrentError::ProjectNameNotUtf8 {
            path: Tainted::from(dir),
        })?
        .to_owned();
    let table = dir.join(format!("{name}.csv"));
    let text = std::fs::read(&table).map_err(|source| RtptorrentError::Io {
        path: Tainted::from(table.as_path()),
        source,
    })?;
    let text = String::from_utf8(text).map_err(|_| RtptorrentError::NotUtf8 {
        path: Tainted::from(table.as_path()),
    })?;
    let mut jobs = read_jobs(&text, &table)?;
    let built = read_commits(commits, &jobs)?;
    for (id, job) in &mut jobs {
        let listed = built.get(id).map_or(&[][..], Vec::as_slice);
        job.commits_built = listed.len();
        job.commit = match listed {
            [only] => Some(only.clone()),
            _ => None,
        };
    }
    Ok(Project {
        name,
        table,
        jobs: jobs.into_values().collect(),
    })
}

/// The job table's rows, by job.
fn read_jobs(text: &str, path: &Path) -> Result<BTreeMap<u64, Job>, RtptorrentError> {
    let shown = || Tainted::from(path);
    let mut lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l));
    let header = lines.next().unwrap_or_default();
    if header != JOB_HEADER {
        return Err(RtptorrentError::Header {
            path: shown(),
            found: Tainted::raw(header),
            expected: JOB_HEADER,
        });
    }
    let mut jobs: BTreeMap<u64, Job> = BTreeMap::new();
    for (number, line) in lines.enumerate().map(|(i, l)| (i + 2, l)) {
        if line.is_empty() {
            continue;
        }
        let bad = |why| RtptorrentError::Row {
            path: shown(),
            line: number,
            why,
            text: Tainted::raw(line),
        };
        let (id, case) = parse_row(line).map_err(bad)?;
        let job = jobs.entry(id).or_insert_with(|| Job {
            id,
            commit: None,
            commits_built: 0,
            cases: Vec::new(),
            rows: Vec::new(),
        });
        job.cases.push(case);
        job.rows.push(line.to_owned());
    }
    if jobs.is_empty() {
        return Err(RtptorrentError::Empty { path: shown() });
    }
    Ok(jobs)
}

/// One row of the job table: its job and its test case.
fn parse_row(line: &str) -> Result<(u64, TestCase), &'static str> {
    if line.contains('"') {
        return Err("quoted fields are not supported");
    }
    let fields: Vec<&str> = line.split(',').collect();
    let [job, test, _index, duration, count, failures, errors, skipped] = fields[..] else {
        return Err("expected 8 fields");
    };
    let number = |text: &str| text.parse::<u64>().map_err(|_| "expected a whole number");
    let id = job_id(job.as_bytes()).ok_or("expected a whole number")?;
    if test.is_empty() {
        return Err("empty testName");
    }
    let duration_ms = seconds_to_ms(duration).ok_or("duration is not a number of seconds")?;
    let (count, failures, errors, skipped) = (
        number(count)?,
        number(failures)?,
        number(errors)?,
        number(skipped)?,
    );
    let outcome = if failures > 0 {
        Outcome::Failed
    } else if errors > 0 {
        Outcome::Error
    } else if skipped >= count {
        Outcome::Skipped
    } else {
        Outcome::Passed
    };
    Ok((
        id,
        TestCase::new(
            Tainted::raw(test),
            Tainted::raw(CLASS_NAME),
            outcome,
            Some(duration_ms),
        ),
    ))
}

/// A job id: ASCII digits with no sign and no leading zero, as Travis
/// writes them, so that one job has one spelling.
fn job_id(text: &[u8]) -> Option<u64> {
    let leading_zero = text.len() > 1 && text[0] == b'0';
    if text.is_empty() || leading_zero || !text.iter().all(u8::is_ascii_digit) {
        return None;
    }
    // Digits only, so UTF-8; what parse can still refuse is past u64.
    std::str::from_utf8(text).ok()?.parse().ok()
}

/// The commits table's commits for `jobs`, by job, in its order. Rows of
/// other jobs are skipped unread beyond their job id, as the table covers
/// every project of the dataset.
fn read_commits(
    path: &Path,
    jobs: &BTreeMap<u64, Job>,
) -> Result<HashMap<u64, Vec<CommitId>>, RtptorrentError> {
    let shown = || Tainted::from(path);
    let io = |source| RtptorrentError::Io {
        path: shown(),
        source,
    };
    let file = std::fs::File::open(path).map_err(io)?;
    let mut reader = std::io::BufReader::new(file);
    let mut built: HashMap<u64, Vec<CommitId>> = HashMap::new();
    let mut line = Vec::new();
    let mut number = 0;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).map_err(io)? == 0 {
            break;
        }
        number += 1;
        let bytes = line.strip_suffix(b"\n").unwrap_or(&line);
        let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        if number == 1 {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| RtptorrentError::NotUtf8 { path: shown() })?;
            if text != COMMITS_HEADER {
                return Err(RtptorrentError::Header {
                    path: shown(),
                    found: Tainted::raw(text),
                    expected: COMMITS_HEADER,
                });
            }
            continue;
        }
        if bytes.is_empty() {
            continue;
        }
        let bad = |why| RtptorrentError::Row {
            path: shown(),
            line: number,
            why,
            text: Tainted::raw(String::from_utf8_lossy(bytes)),
        };
        // Only the job id is read before the job is known to be ours.
        let Some(comma) = bytes.iter().position(|&b| b == b',') else {
            return Err(bad("expected 2 fields"));
        };
        let (job, sha) = (&bytes[..comma], &bytes[comma + 1..]);
        let job = job_id(job).ok_or_else(|| bad("expected a whole number"))?;
        if !jobs.contains_key(&job) {
            continue;
        }
        let sha = std::str::from_utf8(sha).map_err(|_| bad("not UTF-8"))?;
        let sha: CommitId = sha.parse().map_err(|_| bad("not a commit id"))?;
        let listed = built.entry(job).or_default();
        if !listed.contains(&sha) {
            listed.push(sha);
        }
    }
    if number == 0 {
        return Err(RtptorrentError::Header {
            path: shown(),
            found: Tainted::raw(""),
            expected: COMMITS_HEADER,
        });
    }
    Ok(built)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = "travisJobId,testName,index,duration,count,failures,errors,skipped";

    fn project(table: &str, commits: &str) -> Result<Project, RtptorrentError> {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("someone@gadget");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("someone@gadget.csv"), table).unwrap();
        std::fs::write(root.path().join(COMMITS_FILE), commits).unwrap();
        read_project(&dir, &default_commits(&dir))
    }

    fn outcomes(job: &Job) -> Vec<(&str, Outcome, Option<i64>)> {
        job.cases()
            .iter()
            .map(|c| (c.suite().as_raw(), c.outcome(), c.duration_ms()))
            .collect()
    }

    #[test]
    fn test_rows_become_class_cases_with_verdicts_and_jobs_sort_by_id() {
        let table = format!(
            "{HEADER}\r\n\
             20,org.example.Gears,0,1.5,3,0,0,0\r\n\
             10,org.example.Gears,0,0.0004,3,1,2,0\r\n\
             10,org.example.Levers,1,2,2,0,1,0\r\n\
             10,org.example.Springs,2,0,4,0,0,4\r\n\
             10,org.example.Empty,3,0,0,0,0,0\r\n\
             10,org.example.Pulleys,4,0.25,4,0,0,1\r\n"
        );
        let commits = "tr_job_id,git_commit_id\r\n10,ABCDEF0\r\n99,HEAD\r\n";
        let project = project(&table, commits).unwrap();
        assert_eq!(project.name(), "someone@gadget");
        let ids: Vec<u64> = project.jobs().iter().map(Job::id).collect();
        assert_eq!(ids, [10, 20]);
        let first = &project.jobs()[0];
        assert_eq!(
            outcomes(first),
            [
                ("org.example.Gears", Outcome::Failed, Some(0)),
                ("org.example.Levers", Outcome::Error, Some(2000)),
                ("org.example.Springs", Outcome::Skipped, Some(0)),
                ("org.example.Empty", Outcome::Skipped, Some(0)),
                ("org.example.Pulleys", Outcome::Passed, Some(250)),
            ]
        );
        assert!(first
            .cases()
            .iter()
            .all(|c| c.name().as_raw() == CLASS_NAME));
        assert!(first.failed());
        assert_eq!(first.commit().map(CommitId::as_str), Some("abcdef0"));
        let second = &project.jobs()[1];
        assert!(!second.failed());
        assert_eq!(second.commit(), None);
        assert_eq!(second.commits_built(), 0);
    }

    #[test]
    fn test_a_job_that_built_several_commits_has_none() {
        let table = format!("{HEADER}\n7,org.example.Gears,0,1,1,0,0,0\n");
        let commits = "tr_job_id,git_commit_id\n7,1111111\n7,2222222\n7,1111111\n";
        let project = project(&table, commits).unwrap();
        let job = &project.jobs()[0];
        assert_eq!(job.commit(), None);
        assert_eq!(job.commits_built(), 2);
    }

    #[test]
    fn test_key_bytes_name_project_job_and_rows_in_table_order() {
        let table = format!(
            "{HEADER}\r\n5,org.example.B,0,1,1,0,0,0\r\n6,org.example.C,0,1,1,0,0,0\r\n5,org.example.A,1,1,1,0,0,0\r\n"
        );
        let project = project(&table, "tr_job_id,git_commit_id\n").unwrap();
        assert_eq!(
            project.jobs()[0].key_bytes(project.name()),
            format!(
                "{KEY_PREFIX}someone@gadget\n5\n5,org.example.B,0,1,1,0,0,0\n5,org.example.A,1,1,1,0,0,0\n"
            )
            .into_bytes()
        );
    }

    #[test]
    fn test_a_trailing_slash_or_dot_keeps_the_directory_s_name() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("someone@gadget");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("someone@gadget.csv"),
            format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n"),
        )
        .unwrap();
        std::fs::write(root.path().join(COMMITS_FILE), "tr_job_id,git_commit_id\n").unwrap();
        let mut slashed = dir.clone().into_os_string();
        slashed.push("/");
        for spelling in [dir.join("."), PathBuf::from(slashed)] {
            let project = read_project(&spelling, &default_commits(&spelling))
                .unwrap_or_else(|e| panic!("{spelling:?}: {e}"));
            assert_eq!(project.name(), "someone@gadget");
        }
    }

    #[test]
    fn test_a_path_ending_in_dot_dot_or_root_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("someone@gadget");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(
            dir.join("someone@gadget.csv"),
            format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n"),
        )
        .unwrap();
        std::fs::write(root.path().join(COMMITS_FILE), "tr_job_id,git_commit_id\n").unwrap();
        for spelling in [
            PathBuf::from("."),
            PathBuf::from("./"),
            PathBuf::from(".."),
            dir.join("sub").join(".."),
            PathBuf::from("/"),
        ] {
            let err = read_project(&spelling, &default_commits(&spelling)).unwrap_err();
            assert!(
                matches!(err, RtptorrentError::NoProjectName { .. }),
                "{spelling:?}: {err:?}"
            );
            assert_eq!(
                err.to_string(),
                format!(
                    "{}: give the project directory by its name, e.g. ../<user>@<project>",
                    Tainted::from(spelling.as_path())
                )
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_a_symlink_to_a_differently_named_directory_is_named_as_spelled() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("store").join("x");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("someone@gadget.csv"),
            format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n"),
        )
        .unwrap();
        let data = root.path().join("ds2");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(data.join(COMMITS_FILE), "tr_job_id,git_commit_id\n").unwrap();
        let link = data.join("someone@gadget");
        std::os::unix::fs::symlink(Path::new("..").join("store").join("x"), &link).unwrap();
        let mut slashed = link.clone().into_os_string();
        slashed.push("/");
        for spelling in [link.clone(), link.join("."), PathBuf::from(slashed)] {
            let project = read_project(&spelling, &data.join(COMMITS_FILE))
                .unwrap_or_else(|e| panic!("{spelling:?}: {e}"));
            assert_eq!(project.name(), "someone@gadget");
            assert_eq!(project.table(), spelling.join("someone@gadget.csv"));
        }
    }

    #[test]
    fn test_the_default_commits_table_is_in_the_parent_as_spelled() {
        let at = |dir: &str| default_commits(Path::new(dir));
        assert_eq!(at("someone@gadget"), Path::new(".").join(COMMITS_FILE));
        assert_eq!(at("ds/someone@gadget"), Path::new("ds").join(COMMITS_FILE));
        assert_eq!(at("ds/someone@gadget/"), Path::new("ds").join(COMMITS_FILE));
        assert_eq!(
            at("ds/someone@gadget/."),
            Path::new("ds").join(COMMITS_FILE)
        );
        assert_eq!(at("/someone@gadget"), Path::new("/").join(COMMITS_FILE));
    }

    /// The kernel resolves `<link>/..` to the link's target's parent; the
    /// default commits table is the spelled parent's, whether or not the
    /// target's parent holds one too.
    #[cfg(unix)]
    #[test]
    fn test_a_symlinked_project_takes_its_commits_from_the_spelled_parent() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("store").join("x");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(
            target.join("someone@gadget.csv"),
            format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n"),
        )
        .unwrap();
        let data = root.path().join("ds");
        std::fs::create_dir(&data).unwrap();
        std::fs::write(
            data.join(COMMITS_FILE),
            "tr_job_id,git_commit_id\n1,2222222\n",
        )
        .unwrap();
        let link = data.join("someone@gadget");
        std::os::unix::fs::symlink(Path::new("..").join("store").join("x"), &link).unwrap();
        let mut slashed = link.clone().into_os_string();
        slashed.push("/");
        let spellings = [link.clone(), link.join("."), PathBuf::from(slashed)];
        for target_parent_has_one in [false, true] {
            if target_parent_has_one {
                std::fs::write(
                    root.path().join("store").join(COMMITS_FILE),
                    "tr_job_id,git_commit_id\n1,1111111\n",
                )
                .unwrap();
            }
            for spelling in &spellings {
                let project = read_project(spelling, &default_commits(spelling))
                    .unwrap_or_else(|e| panic!("{spelling:?}, {target_parent_has_one}: {e}"));
                assert_eq!(
                    project.jobs()[0].commit().map(CommitId::as_str),
                    Some("2222222"),
                    "{spelling:?}, {target_parent_has_one}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_a_directory_name_that_is_not_utf8_is_named_as_such() {
        use std::os::unix::ffi::OsStrExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root
            .path()
            .join(std::ffi::OsStr::from_bytes(b"someone@gad\xffget"));
        std::fs::create_dir(&dir).unwrap();
        let err = read_project(&dir, &default_commits(&dir)).unwrap_err();
        assert!(
            matches!(err, RtptorrentError::ProjectNameNotUtf8 { .. }),
            "{err:?}"
        );
        assert!(
            err.to_string().ends_with(": directory name is not UTF-8"),
            "{err}"
        );
    }

    #[test]
    fn test_bytes_that_are_not_utf8_in_another_job_s_commit_row_are_skipped() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("someone@gadget");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("someone@gadget.csv"),
            format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n"),
        )
        .unwrap();
        let commits = root.path().join(COMMITS_FILE);
        std::fs::write(
            &commits,
            b"tr_job_id,git_commit_id\n999,\xff\xff\n1,abcdef0\n",
        )
        .unwrap();
        let project = read_project(&dir, &commits).unwrap();
        assert_eq!(
            project.jobs()[0].commit().map(CommitId::as_str),
            Some("abcdef0")
        );
        // In a row the project uses, they are refused with the line.
        std::fs::write(
            &commits,
            b"tr_job_id,git_commit_id\n999,abcdef0\n1,\xff\xff\n",
        )
        .unwrap();
        assert!(matches!(
            read_project(&dir, &commits),
            Err(RtptorrentError::Row {
                line: 3,
                why: "not UTF-8",
                ..
            })
        ));
    }

    #[test]
    fn test_a_job_id_must_be_plain_digits_with_no_leading_zero() {
        let whole = |l| (l, "expected a whole number");
        for id in ["+1", "01", "00", " 1", "1 ", "\u{0661}"] {
            let table = format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n{id},a.B,0,1,1,0,0,0\n");
            match project(&table, "tr_job_id,git_commit_id\n") {
                Err(RtptorrentError::Row { line, why, .. }) => {
                    assert_eq!((line, why), whole(3), "{id:?}")
                }
                other => panic!("{id:?}: {other:?}"),
            }
            // In the commits table, a row of the project's job or any other.
            let table = format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n");
            for other in [id.to_owned(), format!("{id}999")] {
                let commits = format!("tr_job_id,git_commit_id\n1,abcdef0\n{other},abcdef0\n");
                match project(&table, &commits) {
                    Err(RtptorrentError::Row { line, why, .. }) => {
                        assert_eq!((line, why), whole(3), "{other:?}")
                    }
                    other => panic!("{id:?}: {other:?}"),
                }
            }
        }
        // 0 itself is a plain number.
        let table = format!("{HEADER}\n0,a.B,0,1,1,0,0,0\n");
        let project = project(&table, "tr_job_id,git_commit_id\n0,abcdef0\n").unwrap();
        assert_eq!(project.jobs()[0].id(), 0);
        assert_eq!(
            project.jobs()[0].commit().map(CommitId::as_str),
            Some("abcdef0")
        );
    }

    #[test]
    fn test_malformed_tables_are_refused_with_the_line() {
        for (table, line, why) in [
            (
                format!("{HEADER}\n1,a.B,0,1,1,0,0\n"),
                2,
                "expected 8 fields",
            ),
            (
                format!("{HEADER}\n1,a.B,0,1,1,0,0,0\nx,a.B,0,1,1,0,0,0\n"),
                3,
                "expected a whole number",
            ),
            (
                format!("{HEADER}\n1,a.B,0,-1,1,0,0,0\n"),
                2,
                "duration is not a number of seconds",
            ),
            (format!("{HEADER}\n1,,0,1,1,0,0,0\n"), 2, "empty testName"),
            (
                format!("{HEADER}\n1,\"a,B\",0,1,1,0,0,0\n"),
                2,
                "quoted fields are not supported",
            ),
        ] {
            match project(&table, "tr_job_id,git_commit_id\n") {
                Err(RtptorrentError::Row {
                    line: l, why: w, ..
                }) => assert_eq!((l, w), (line, why)),
                other => panic!("{table:?}: {other:?}"),
            }
        }
        assert!(matches!(
            project("job,test\n", "tr_job_id,git_commit_id\n"),
            Err(RtptorrentError::Header { .. })
        ));
        assert!(matches!(
            project(&format!("{HEADER}\n"), "tr_job_id,git_commit_id\n"),
            Err(RtptorrentError::Empty { .. })
        ));
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("someone@gadget");
        std::fs::create_dir(&dir).unwrap();
        let mut table = format!("{HEADER}\n1,a.").into_bytes();
        table.extend_from_slice(b"\xff,0,1,1,0,0,0\n");
        std::fs::write(dir.join("someone@gadget.csv"), table).unwrap();
        std::fs::write(root.path().join(COMMITS_FILE), "tr_job_id,git_commit_id\n").unwrap();
        assert!(matches!(
            read_project(&dir, &default_commits(&dir)),
            Err(RtptorrentError::NotUtf8 { .. })
        ));
        let table = format!("{HEADER}\n1,a.B,0,1,1,0,0,0\n");
        assert!(matches!(
            project(&table, "tr_job_id,git_commit_id\n1,HEAD\n"),
            Err(RtptorrentError::Row {
                line: 2,
                why: "not a commit id",
                ..
            })
        ));
        assert!(matches!(
            project(&table, "tr_job_id,git_commit_id\nnotanumber,abcdef0\n"),
            Err(RtptorrentError::Row {
                line: 2,
                why: "expected a whole number",
                ..
            })
        ));
        assert!(matches!(
            project(&table, "job,sha\n"),
            Err(RtptorrentError::Header { .. })
        ));
        assert!(matches!(
            project(&table, ""),
            Err(RtptorrentError::Header {
                expected: COMMITS_HEADER,
                ..
            })
        ));
    }
}
