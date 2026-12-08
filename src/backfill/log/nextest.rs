//! `cargo nextest run` output.
//!
//! nextest prints a status line as each test ends, `PASS [   0.004s]
//! <binary id> <test name>` (newer releases put a `(3/40)` counter before
//! the binary id), and ends each run with `Summary [ 3.774s] N tests run:
//! ...`. The binary id is the suite and the test name the name, as in
//! nextest's JUnit, so a backfilled verdict and an ingested one are one
//! test. A test's verdict is its last status line before the summary: a
//! retried test's last try (`TRY 2 PASS`, or `FLAKY`) stands. Lines that
//! do not end a test (`START`, `SLOW`, `RETRY`) are passed over, and so is
//! the list of failures the summary repeats.
//!
//! PASS, a passing retry, `FLAKY` and `LEAK` passed; every other ending
//! (`FAIL`, `TIMEOUT`, `LEAK-FAIL`, `SIGSEGV`, `ABORT`, ...) failed.
//! Skipped tests are only counted, never named, so they are left out.
//!
//! A run whose tests named do not number its summary's `N tests run`, or
//! that never reaches its summary, is unreadable: its tests are not
//! recorded, so a test seen passing before the log was cut off is never
//! counted as green.

use super::{Reading, Verdicts};
use crate::junit::Outcome;

/// Read the `cargo nextest run` output in a cleaned log.
pub fn read(lines: &[String]) -> Reading {
    let mut verdicts = Verdicts::default();
    let mut seen = false;
    // The run that has started but not reached its summary yet.
    let mut run: Option<Verdicts> = None;
    for line in lines {
        let line = line.trim();
        if line.starts_with("Starting ") && line.contains(" across ") {
            if run.is_some() {
                return Reading::Unreadable(
                    "a nextest run starts before the one before it reached its summary".to_owned(),
                );
            }
            run = Some(Verdicts::default());
            seen = true;
        } else if let Some(rest) = line.strip_prefix("Summary [") {
            let Some(current) = run.take() else {
                continue;
            };
            let Some(ran) = tests_run(rest) else {
                return Reading::Unreadable(format!("cannot read nextest's summary `{line}`"));
            };
            if ran != current.len() {
                return Reading::Unreadable(format!(
                    "the log shows {} tests ending, but nextest's summary says {ran} ran",
                    current.len()
                ));
            }
            for ((suite, name), (outcome, duration_ms)) in current.0 {
                verdicts.note(&suite, &name, outcome, duration_ms);
            }
        } else if let Some(current) = run.as_mut() {
            if let Some((outcome, duration_ms, suite, name)) = status(line) {
                current.set(suite, name, outcome, duration_ms);
            }
        }
    }
    if run.is_some() {
        return Reading::Unreadable(
            "the log ends inside a nextest run, before its summary".to_owned(),
        );
    }
    if !seen {
        return Reading::NoTests;
    }
    Reading::Read {
        cases: verdicts.into_cases(),
        complete: true,
    }
}

/// The verdict, duration, binary id and test name of a line that ends a
/// test, or `None` for any other line.
fn status(line: &str) -> Option<(Outcome, Option<i64>, &str, &str)> {
    let (status, rest) = line.split_once('[')?;
    let (time, rest) = rest.split_once(']')?;
    let words: Vec<&str> = status.split_whitespace().collect();
    let ending = match words.as_slice() {
        [word] => *word,
        ["TRY", n, word] if n.parse::<u32>().is_ok() => *word,
        ["FLAKY", _] => "PASS",
        _ => return None,
    };
    let outcome = match ending {
        "PASS" | "LEAK" => Outcome::Passed,
        "FAIL" | "LEAK-FAIL" | "TIMEOUT" | "ABORT" | "EXECFAIL" => Outcome::Failed,
        signal if signal.starts_with("SIG") && signal.len() > 3 => Outcome::Failed,
        _ => return None,
    };
    let duration_ms = time
        .trim()
        .trim_start_matches('>')
        .trim()
        .strip_suffix('s')
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0)
        .map(|seconds| (seconds * 1000.0).round() as i64);
    let mut rest = rest.trim();
    if let Some(counted) = rest.strip_prefix('(') {
        rest = counted.split_once(')')?.1.trim();
    }
    let (suite, name) = rest.split_once(char::is_whitespace)?;
    let name = name.trim();
    (!name.is_empty()).then_some((outcome, duration_ms, suite, name))
}

/// N of the summary's `N tests run` or `N/M tests run`.
fn tests_run(summary: &str) -> Option<usize> {
    let (_, counts) = summary.split_once(']')?;
    let ran = counts.trim().split_once(' ')?.0;
    ran.split('/').next()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backfill::log::clean;
    use crate::junit::TestCase;
    use crate::tainted::Tainted;

    fn case(suite: &str, name: &str, outcome: Outcome, ms: i64) -> TestCase {
        TestCase::new(Tainted::raw(suite), Tainted::raw(name), outcome, Some(ms))
    }

    #[test]
    fn every_test_that_ran_is_named_with_its_last_verdict() {
        let log = "    Starting 5 tests across 2 binaries (1 test skipped)\n\
                   \x20       PASS [   0.004s] crate-a mod::passes\n\
                   \x20       FAIL [   0.012s] crate-a mod::fails\n\
                   ──── STDOUT:             crate-a mod::fails\n\
                   test mod::fails ... FAILED\n\
                   \x20       SLOW [>  0.500s] crate-a mod::retried\n\
                   \x20  TRY 1 FAIL [   1.204s] crate-a mod::retried\n\
                   \x20 RETRY 2/2 [         ] crate-a mod::retried\n\
                   \x20 TRY 2 PASS [   1.150s] crate-a mod::retried\n\
                   \x20       PASS [   0.002s] (4/5) crate-a::it other\n\
                   \x20    TIMEOUT [   1.000s] (5/5) crate-a::it slow one\n\
                   ────────────\n\
                   \x20    Summary [   3.774s] 5 tests run: 3 passed (1 flaky), 2 failed, 1 skipped\n\
                   \x20       FAIL [   0.012s] crate-a mod::fails\n\
                   error: test run failed\n";
        assert_eq!(
            read(&clean(log)),
            Reading::Read {
                cases: vec![
                    case("crate-a", "mod::fails", Outcome::Failed, 12),
                    case("crate-a", "mod::passes", Outcome::Passed, 4),
                    case("crate-a", "mod::retried", Outcome::Passed, 1150),
                    case("crate-a::it", "other", Outcome::Passed, 2),
                    case("crate-a::it", "slow one", Outcome::Failed, 1000),
                ],
                complete: true,
            }
        );
    }

    #[test]
    fn a_run_cut_off_before_its_summary_is_unreadable() {
        let log = "    Starting 3 tests across 1 binary\n        PASS [   0.003s] crate-a passes\n";
        assert!(matches!(read(&clean(log)), Reading::Unreadable(_)));
    }

    #[test]
    fn a_summary_that_counts_other_tests_is_unreadable() {
        let log = "    Starting 2 tests across 1 binary\n        PASS [   0.003s] crate-a passes\n\
                   \x20    Summary [   0.010s] 2 tests run: 2 passed, 0 skipped\n";
        assert!(matches!(read(&clean(log)), Reading::Unreadable(_)));
    }

    #[test]
    fn a_cancelled_run_counts_the_tests_it_ran() {
        let log = "    Starting 4 tests across 1 binary\n        FAIL [   0.003s] crate-a fails\n\
                   \x20  Cancelling due to test failure\n\
                   \x20    Summary [   0.010s] 1/4 tests run: 0 passed, 1 failed, 0 skipped\n";
        assert_eq!(
            read(&clean(log)),
            Reading::Read {
                cases: vec![case("crate-a", "fails", Outcome::Failed, 3)],
                complete: true,
            }
        );
    }

    #[test]
    fn a_log_without_nextest_output_holds_no_tests() {
        assert_eq!(
            read(&clean("cargo build\n   Compiling x\n")),
            Reading::NoTests
        );
    }
}
