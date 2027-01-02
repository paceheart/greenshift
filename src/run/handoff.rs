//! What the rich job hands the poor job when one plan runs as two: a
//! directory that `--rich-to` writes and `--poor-from` reads.
//!
//! It holds `plan.json` and the rich group's JUnit files, `rich-1.xml`,
//! `rich-2.xml` and so on. `plan.json` is one JSON object:
//!
//! - `format`: [`FORMAT`].
//! - `backend`, `source`, `commit`: what the tests run with, are recorded
//!   as from, and run against.
//! - `partial_run`: the history id of the partial run the rich job recorded,
//!   or null when it recorded none. The run of both groups takes this id.
//! - `rich_junit`: for each rich invocation, in order, the SHA-256 of the
//!   JUnit it wrote, or null when it wrote none.
//! - `rich_stopped`: whether a signal ended a rich invocation.
//! - `rich`, `poor`: the groups, as `greenshift plan` prints them.
//!
//! `plan.json` is written last: a directory without it was not finished.
//!
//! It comes from another job. Before a test runs, the poor job refuses a
//! directory that is missing or damaged, a report that is not the one handed
//! on or cannot be read, a plan of another commit, backend or source, one
//! that does not name exactly the tests listed now, each once, and one whose
//! rich reports hold a result of a test it does not list as rich
//! ([`Backend::outside_group`]; lein's reports are not checked for that).
//!
//! The rest shows only once the poor group has run, and is recorded, as a
//! partial run: a planned test with no result in any report, as when a
//! runner stopped early or the plan lists as rich a test the rich job did
//! not run; an invocation that wrote no JUnit; one that a signal ended.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::Backend;
use crate::junit::{self, JunitError};
use crate::plan::InventoryTest;
use crate::report_key::lower_hex;
use crate::store::{is_history_id, CommitId};
use crate::tainted::Tainted;

/// The version of the directory's layout.
pub const FORMAT: u64 = 1;

/// The plan's file name.
const PLAN: &str = "plan.json";

/// The name of the JUnit file of the rich invocation at index `at`.
fn report_name(at: usize) -> String {
    format!("rich-{}.xml", at + 1)
}

/// Why a directory cannot be handed on, or what it holds cannot be used.
#[derive(Debug, thiserror::Error)]
pub enum HandoffError {
    #[error("{0} is not an empty directory; remove it or choose another path")]
    Occupied(Tainted),
    #[error("could not write {path}: {source}")]
    Write {
        path: Tainted,
        source: std::io::Error,
    },
    #[error("could not read {path}: {source}")]
    Read {
        path: Tainted,
        source: std::io::Error,
    },
    #[error("the plan {path} is damaged: {why}")]
    Damaged { path: Tainted, why: String },
    #[error("{0} is not the report the plan was handed on with")]
    Report(Tainted),
    #[error("{path} cannot be read as JUnit: {source}")]
    Junit { path: Tainted, source: JunitError },
    #[error("{path} holds a result of {suite} {name}, which the plan does not list as rich")]
    Stray {
        path: Tainted,
        suite: Tainted,
        name: Tainted,
    },
    #[error("the plan {path} is of {what} {theirs}, not {ours}")]
    Other {
        path: Tainted,
        what: &'static str,
        theirs: String,
        ours: String,
    },
    #[error("the plan {path} does not match the tests listed now: {why}")]
    Listing { path: Tainted, why: String },
}

/// One plan and its rich group's results, as handed from job to job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Handoff {
    pub backend: String,
    pub source: String,
    pub commit: CommitId,
    pub partial_run: Option<String>,
    /// Each rich invocation's JUnit, `None` for one that wrote none.
    pub rich_junit: Vec<Option<Vec<u8>>>,
    /// Whether a signal ended a rich invocation.
    pub rich_stopped: bool,
    pub rich: Vec<InventoryTest>,
    pub poor: Vec<InventoryTest>,
}

/// Make `dir`, unless it is there and empty.
pub fn prepare(dir: &Path) -> Result<(), HandoffError> {
    let write = |source| HandoffError::Write {
        path: dir.into(),
        source,
    };
    match std::fs::read_dir(dir) {
        Ok(mut entries) => match entries.next() {
            None => Ok(()),
            Some(_) => Err(HandoffError::Occupied(dir.into())),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::create_dir_all(dir).map_err(write)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => {
            Err(HandoffError::Occupied(dir.into()))
        }
        Err(err) => Err(write(err)),
    }
}

/// The JUnit files at `paths`, as [`Handoff::rich_junit`] holds them.
pub fn reports(paths: &[PathBuf]) -> Result<Vec<Option<Vec<u8>>>, HandoffError> {
    paths
        .iter()
        .map(|path| match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(source) => Err(HandoffError::Read {
                path: path.as_path().into(),
                source,
            }),
        })
        .collect()
}

impl Handoff {
    /// Write it to `dir`, which [`prepare`] made.
    pub fn write(&self, dir: &Path) -> Result<(), HandoffError> {
        let put = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).map_err(|source| HandoffError::Write {
                path: path.as_path().into(),
                source,
            })
        };
        for (at, report) in self.rich_junit.iter().enumerate() {
            if let Some(bytes) = report {
                put(&report_name(at), bytes)?;
            }
        }
        let digests: Vec<Option<String>> = self
            .rich_junit
            .iter()
            .map(|report| report.as_deref().map(digest))
            .collect();
        let group = |tests: &[InventoryTest]| -> Vec<Value> {
            tests
                .iter()
                .map(|test| json!({"suite": test.suite().as_raw(), "name": test.name().as_raw()}))
                .collect()
        };
        let plan = json!({
            "format": FORMAT,
            "backend": self.backend,
            "source": self.source,
            "commit": self.commit.as_str(),
            "partial_run": self.partial_run,
            "rich_junit": digests,
            "rich_stopped": self.rich_stopped,
            "rich": group(&self.rich),
            "poor": group(&self.poor),
        });
        put(PLAN, format!("{plan}\n").as_bytes())
    }

    /// Read `dir`, checking that what it holds is whole and is of this
    /// `backend`, `source` and `commit`.
    pub fn read(
        dir: &Path,
        backend: &str,
        source: &str,
        commit: &CommitId,
    ) -> Result<Handoff, HandoffError> {
        let path = dir.join(PLAN);
        let text = read(&path)?;
        let plan = Fields::parse(&path, &text)?;
        if plan.get("format")?.as_u64() != Some(FORMAT) {
            return Err(plan.damaged(format!("its format is not {FORMAT}")));
        }
        let other = |what, theirs: String, ours: String| {
            if theirs == ours {
                return Ok(());
            }
            Err(HandoffError::Other {
                path: path.as_path().into(),
                what,
                theirs,
                ours,
            })
        };
        let quoted = |text: &str| format!("\"{}\"", Tainted::raw(text));
        let theirs: CommitId = plan
            .string("commit")?
            .parse()
            .map_err(|err| plan.damaged(format!("its commit: {err}")))?;
        other("commit", theirs.to_string(), commit.to_string())?;
        other("backend", quoted(plan.string("backend")?), quoted(backend))?;
        other("source", quoted(plan.string("source")?), quoted(source))?;
        let partial_run = match plan.get("partial_run")? {
            Value::Null => None,
            Value::String(id) if is_history_id(id) => Some(id.clone()),
            _ => return Err(plan.damaged("its partial_run is not a history id".to_owned())),
        };
        let rich = plan.tests("rich")?;
        let poor = plan.tests("poor")?;
        let mut planned = HashSet::new();
        if !rich
            .iter()
            .chain(&poor)
            .all(|test| planned.insert(key(test)))
        {
            return Err(plan.damaged("it names a test more than once".to_owned()));
        }
        let mut rich_junit = Vec::new();
        for (at, entry) in plan.array("rich_junit")?.iter().enumerate() {
            rich_junit.push(match entry {
                Value::Null => None,
                Value::String(expected) if expected.len() == 64 && lower_hex(expected) => {
                    let report = dir.join(report_name(at));
                    let bytes = read(&report)?;
                    if digest(&bytes) != *expected {
                        return Err(HandoffError::Report(report.as_path().into()));
                    }
                    Some(bytes)
                }
                _ => return Err(plan.damaged("its rich_junit is not a list of digests".into())),
            });
        }
        if rich_junit.is_empty() && !rich.is_empty() {
            return Err(plan.damaged("it has rich tests but no rich_junit".to_owned()));
        }
        let rich_stopped = plan
            .get("rich_stopped")?
            .as_bool()
            .ok_or_else(|| plan.damaged("its rich_stopped is not true or false".to_owned()))?;
        Ok(Handoff {
            backend: backend.to_owned(),
            source: source.to_owned(),
            commit: theirs,
            partial_run,
            rich_junit,
            rich_stopped,
            rich,
            poor,
        })
    }

    /// Check that the rich reports hold no result that says another test than
    /// the rich group's ran, as `backend` reads them. `dir` is where it was
    /// read.
    pub fn check_reports(&self, dir: &Path, backend: &dyn Backend) -> Result<(), HandoffError> {
        let rich: HashSet<_> = self.rich.iter().map(key).collect();
        for (at, report) in self.rich_junit.iter().enumerate() {
            let Some(bytes) = report else { continue };
            let path = || Tainted::from(dir.join(report_name(at)).as_path());
            let report = std::str::from_utf8(bytes)
                .map_err(|_| JunitError::NotUtf8)
                .and_then(junit::parse_str)
                .map_err(|source| HandoffError::Junit {
                    path: path(),
                    source,
                })?;
            let stray = report.cases().iter().find(|case| {
                !rich.contains(&(case.suite().as_raw(), case.name().as_raw()))
                    && backend.outside_group(case, &self.rich)
            });
            if let Some(case) = stray {
                return Err(HandoffError::Stray {
                    path: path(),
                    suite: case.suite().clone(),
                    name: case.name().clone(),
                });
            }
        }
        Ok(())
    }

    /// The planned tests, rich then poor, that no case of `cases` is a
    /// result of. Tests are told apart by suite and name, so a test with
    /// several results counts once.
    pub fn without_result<'c>(
        &self,
        cases: impl IntoIterator<Item = &'c junit::TestCase>,
    ) -> Vec<&InventoryTest> {
        let reported: HashSet<(&str, &str)> = cases
            .into_iter()
            .map(|case| (case.suite().as_raw(), case.name().as_raw()))
            .collect();
        self.rich
            .iter()
            .chain(&self.poor)
            .filter(|test| !reported.contains(&key(test)))
            .collect()
    }

    /// Check that the tests `listed` now are exactly the plan's, so that
    /// every one of them is in one group. `dir` is where it was read.
    pub fn check_listing(&self, dir: &Path, listed: &[InventoryTest]) -> Result<(), HandoffError> {
        let planned: HashSet<_> = self.rich.iter().chain(&self.poor).map(key).collect();
        let now: HashSet<_> = listed.iter().map(key).collect();
        let mut counted = HashSet::new();
        let unplanned: Vec<_> = listed
            .iter()
            .filter(|test| !planned.contains(&key(test)) && counted.insert(key(test)))
            .collect();
        let unlisted: Vec<_> = self
            .rich
            .iter()
            .chain(&self.poor)
            .filter(|test| !now.contains(&key(test)))
            .collect();
        let why: Vec<String> = [
            (unplanned, "listed", "in neither group"),
            (unlisted, "planned", "not listed"),
        ]
        .into_iter()
        .filter_map(|(tests, which, what)| {
            let first = tests.first()?;
            let (noun, verb) = if tests.len() == 1 {
                ("test", "is")
            } else {
                ("tests", "are")
            };
            Some(format!(
                "{} {which} {noun} {verb} {what} (first: {} {})",
                tests.len(),
                first.suite(),
                first.name()
            ))
        })
        .collect();
        if why.is_empty() {
            return Ok(());
        }
        Err(HandoffError::Listing {
            path: dir.join(PLAN).as_path().into(),
            why: why.join("; "),
        })
    }

    /// Write the rich group's JUnit files to `dir` and give their paths,
    /// with the path of one that was never written left absent.
    pub fn unpack(&self, dir: &Path) -> Result<Vec<PathBuf>, HandoffError> {
        self.rich_junit
            .iter()
            .enumerate()
            .map(|(at, report)| {
                let path = dir.join(report_name(at));
                if let Some(bytes) = report {
                    std::fs::write(&path, bytes).map_err(|source| HandoffError::Write {
                        path: path.as_path().into(),
                        source,
                    })?;
                }
                Ok(path)
            })
            .collect()
    }
}

/// The members of a plan read from `path`.
struct Fields<'p> {
    path: &'p Path,
    object: serde_json::Map<String, Value>,
}

impl<'p> Fields<'p> {
    fn parse(path: &'p Path, text: &[u8]) -> Result<Fields<'p>, HandoffError> {
        let damaged = |why: String| HandoffError::Damaged {
            path: path.into(),
            why,
        };
        match serde_json::from_slice(text) {
            Ok(Value::Object(object)) => Ok(Fields { path, object }),
            Ok(_) => Err(damaged("it is not a JSON object".to_owned())),
            Err(err) => Err(damaged(err.to_string())),
        }
    }

    fn damaged(&self, why: String) -> HandoffError {
        HandoffError::Damaged {
            path: self.path.into(),
            why,
        }
    }

    fn get(&self, key: &str) -> Result<&Value, HandoffError> {
        self.object
            .get(key)
            .ok_or_else(|| self.damaged(format!("it has no {key}")))
    }

    fn string(&self, key: &str) -> Result<&str, HandoffError> {
        self.get(key)?
            .as_str()
            .ok_or_else(|| self.damaged(format!("its {key} is not a string")))
    }

    fn array(&self, key: &str) -> Result<&[Value], HandoffError> {
        self.get(key)?
            .as_array()
            .map(Vec::as_slice)
            .ok_or_else(|| self.damaged(format!("its {key} is not a list")))
    }

    fn tests(&self, key: &str) -> Result<Vec<InventoryTest>, HandoffError> {
        self.array(key)?
            .iter()
            .map(|test| {
                let member = |name: &str| test.get(name)?.as_str().map(Tainted::raw);
                Some(InventoryTest::new(member("suite")?, member("name")?))
            })
            .collect::<Option<_>>()
            .ok_or_else(|| {
                self.damaged(format!("a test in its {key} group lacks a suite or a name"))
            })
    }
}

fn key(test: &InventoryTest) -> (&str, &str) {
    (test.suite().as_raw(), test.name().as_raw())
}

fn read(path: &Path) -> Result<Vec<u8>, HandoffError> {
    std::fs::read(path).map_err(|source| HandoffError::Read {
        path: path.into(),
        source,
    })
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
