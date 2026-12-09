//! Reading per-test verdicts from a CI job's log, for jobs that left no
//! JUnit behind.
//!
//! A log is first cleaned as a forge writes it: a UTF-8 byte order mark,
//! the timestamp GitHub Actions puts before every line, terminal colour
//! codes and carriage returns are taken off, and the step's own script,
//! which GitHub Actions echoes before it runs folded into a `##[group]Run
//! ...`, is dropped, so a `lein test ns` there is not taken for lein's
//! output. A group the workflow opens itself (`::group::Tests`) may hold
//! the runner's output, and is kept; one it titles `Run ...` cannot be
//! told from a step's script, so a log with a runner's own output there
//! is unreadable. Then
//! each runner's reader looks for its own output: [`lein`] for `lein
//! test` (clojure.test) and [`nextest`] for `cargo nextest run`.
//!
//! A log either holds no test runner's output at all ([`Reading::NoTests`]:
//! a lint job, say), or output a reader understood end to end
//! ([`Reading::Read`]), or output that ends before its runner's summary
//! ([`Reading::CutOff`]: a job cancelled or crashed partway), or output it
//! could not read otherwise ([`Reading::Unreadable`]). A cut off or
//! unreadable log yields no verdicts at all, so none of its tests is ever
//! counted as passing.

use std::collections::BTreeMap;

use crate::junit::{Outcome, TestCase};
use crate::store::severity;
use crate::tainted::Tainted;

pub mod lein;
pub mod nextest;

/// What a job's log says about its tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    /// No test runner's output.
    NoTests,
    /// Every test the log names, with its verdict.
    Read {
        cases: Vec<TestCase>,
        /// The log names every test that ran, passing ones included. False
        /// for clojure.test, which names only the tests that fail.
        complete: bool,
    },
    /// Test output that ends inside a runner's run, before its summary,
    /// and why: a job cancelled partway stops so, as does one that crashed.
    CutOff(String),
    /// Test output that could not be read, and why: raw, quoting the log
    /// as it is, for whoever shows it to escape once.
    Unreadable(String),
}

/// Read a job's log, whatever runner wrote it.
pub fn read(bytes: &[u8]) -> Reading {
    let text = String::from_utf8_lossy(bytes);
    let (lines, script) = split(&text);
    // A group the workflow titles `Run ...` is written as a step's echoed
    // script is, and dropped as one: output in it would go unread.
    if let Some(line) = script.iter().find(|line| is_runner_output(line)) {
        return Reading::Unreadable(format!(
            "test output `{}` is in a group titled as a step's script is",
            line.trim()
        ));
    }
    let readings = [lein::read(&lines), nextest::read(&lines)];
    let mut cases = Vec::new();
    let mut complete = true;
    let mut any = false;
    // Output one runner cut off, unless another's is unreadable.
    let mut cut_off = None;
    for reading in readings {
        match reading {
            Reading::NoTests => {}
            Reading::Unreadable(why) => return Reading::Unreadable(why),
            Reading::CutOff(why) => {
                cut_off.get_or_insert(why);
            }
            Reading::Read {
                cases: read,
                complete: whole,
            } => {
                any = true;
                complete &= whole;
                cases.extend(read);
            }
        }
    }
    if let Some(why) = cut_off {
        Reading::CutOff(why)
    } else if any {
        Reading::Read { cases, complete }
    } else {
        Reading::NoTests
    }
}

/// The log's lines as the runner printed them: see the module docs.
pub fn clean(text: &str) -> Vec<String> {
    split(text).0
}

/// The log's lines as the runner printed them, and the lines dropped as
/// steps' echoed scripts.
fn split(text: &str) -> (Vec<String>, Vec<String>) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = Vec::new();
    let mut scripts = Vec::new();
    let mut script = false;
    for line in text.split('\n') {
        let line = strip_ansi(strip_timestamp(line.trim_end_matches('\r')));
        if let Some(title) = line.strip_prefix("##[group]") {
            script = title.starts_with("Run ");
            continue;
        }
        if line.starts_with("##[endgroup]") {
            script = false;
            continue;
        }
        if script {
            scripts.push(line);
        } else {
            lines.push(line);
        }
    }
    (lines, scripts)
}

/// Whether `line` is one only a test runner prints, never a script that
/// runs one: nextest's start or summary, or clojure.test's failure or
/// summary.
fn is_runner_output(line: &str) -> bool {
    let line = line.trim();
    (line.starts_with("Starting ") && line.contains(" across "))
        || line.starts_with("Summary [")
        || line.starts_with("FAIL in (")
        || line.starts_with("ERROR in (")
        || (line.starts_with("Ran ") && line.contains(" tests containing "))
}

/// `line` without the `2026-10-02T09:14:01.1022341Z ` GitHub Actions puts
/// before it, when it has one.
fn strip_timestamp(line: &str) -> &str {
    let Some((stamp, rest)) = line.split_once(' ') else {
        return line;
    };
    let bytes = stamp.as_bytes();
    let looks_like_stamp = bytes.len() >= 20
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes[10] == b'T'
        && bytes.last() == Some(&b'Z')
        && bytes[..4].iter().all(u8::is_ascii_digit);
    if looks_like_stamp {
        rest
    } else {
        line
    }
}

/// `line` without terminal escape sequences (CSI: ESC `[` ... final byte).
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// Verdicts gathered while reading, one per test: a test named twice
/// keeps its most severe verdict (failed, then error, then passed), as
/// the store combines them, and the duration of the last.
#[derive(Debug, Default)]
struct Verdicts(BTreeMap<(String, String), (Outcome, Option<i64>)>);

impl Verdicts {
    fn note(&mut self, suite: &str, name: &str, outcome: Outcome, duration_ms: Option<i64>) {
        let entry = self
            .0
            .entry((suite.to_owned(), name.to_owned()))
            .or_insert((outcome, duration_ms));
        if severity(outcome) >= severity(entry.0) {
            entry.0 = outcome;
        }
        entry.1 = duration_ms.or(entry.1);
    }

    /// Set the verdict, replacing any earlier one: a retry's result
    /// replaces the attempt before it.
    fn set(&mut self, suite: &str, name: &str, outcome: Outcome, duration_ms: Option<i64>) {
        self.0
            .insert((suite.to_owned(), name.to_owned()), (outcome, duration_ms));
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn into_cases(self) -> Vec<TestCase> {
        self.0
            .into_iter()
            .map(|((suite, name), (outcome, duration_ms))| {
                TestCase::new(
                    Tainted::raw(suite),
                    Tainted::raw(name),
                    outcome,
                    duration_ms,
                )
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_bom_timestamps_colours_and_folded_step_scripts() {
        let text = "\u{feff}2026-10-02T09:14:01.1022341Z first\r\n\
                    2026-10-02T09:14:03.4410008Z ##[group]Run lein test a-test\n\
                    2026-10-02T09:14:03.4410612Z lein test a-test\n\
                    2026-10-02T09:14:03.4411402Z ##[endgroup]\n\
                    2026-10-02T09:14:04.0000000Z \u{1b}[32;1mPASS\u{1b}[0m [ 0.1s] b c\n\
                    no stamp here";
        assert_eq!(clean(text), ["first", "PASS [ 0.1s] b c", "no stamp here"]);
    }

    #[test]
    fn test_read_output_in_a_group_the_workflow_opened_is_read() {
        // `echo "::group::Tests"` folds the runner's own output into a
        // group: only the step's echoed script is dropped, not that.
        let log = "##[group]Run cargo nextest run\n\
                   cargo nextest run\n\
                   ##[endgroup]\n\
                   ##[group]Tests\n\
                   \x20   Starting 1 test across 1 binary\n\
                   \x20       FAIL [   0.012s] crate-a mod::fails\n\
                   \x20    Summary [   0.020s] 1 test run: 0 passed, 1 failed, 0 skipped\n\
                   ##[endgroup]\n";
        assert_eq!(
            read(log.as_bytes()),
            Reading::Read {
                cases: vec![TestCase::new(
                    Tainted::raw("crate-a"),
                    Tainted::raw("mod::fails"),
                    Outcome::Failed,
                    Some(12)
                )],
                complete: true,
            }
        );
    }

    #[test]
    fn test_read_runner_output_in_a_group_titled_like_a_step_script_is_unreadable() {
        // `echo "::group::Run tests"` is written `##[group]Run tests`, as a
        // step's echoed script is: dropped as one, its output would vanish
        // and leave a failing job's tests out of a run read as whole.
        let nextest = "##[group]Run tests\n\
                       \x20   Starting 1 test across 1 binary\n\
                       \x20       FAIL [   0.012s] crate-a mod::fails\n\
                       \x20    Summary [   0.020s] 1 test run: 0 passed, 1 failed, 0 skipped\n\
                       ##[endgroup]\n";
        assert!(matches!(read(nextest.as_bytes()), Reading::Unreadable(_)));
        let lein = "##[group]Run tests\n\
                    lein test a.b-test\n\
                    lein test :only a.b-test/adds\n\
                    FAIL in (adds) (b_test.clj:3)\n\
                    ##[endgroup]\n";
        assert!(matches!(read(lein.as_bytes()), Reading::Unreadable(_)));
        // A step's echoed script naming a runner is still no output.
        let script = "##[group]Run lein test a.b-test\n\
                      lein test a.b-test\n\
                      shell: /usr/bin/bash -e {0}\n\
                      ##[endgroup]\n";
        assert_eq!(read(script.as_bytes()), Reading::NoTests);
    }

    #[test]
    fn a_log_with_no_runner_output_holds_no_tests() {
        assert_eq!(read(b"linting 41 files\nerrors: 0\n"), Reading::NoTests);
    }
}
