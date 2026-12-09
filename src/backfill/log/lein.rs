//! `lein test` output (clojure.test, with Leiningen's report hook).
//!
//! clojure.test names only the tests that fail. Leiningen prints, for each
//! namespace it tests, `lein test <ns>`; for each failed assertion,
//! `lein test :only <ns>/<var>` and then `FAIL in (<vars>) (<file>:<line>)`,
//! or `ERROR in` for an exception; and at the end of each `lein test`,
//! `Ran N tests containing M assertions.` and `F failures, E errors.`.
//!
//! Each failure is the test var `lein test :only` names, or, without that
//! line, the innermost var in the `FAIL in` parentheses, in the namespace
//! being tested. A failure outside any var (an assertion in a fixture) or
//! in lein's stand-in for a fixture that threw (a var named after the
//! namespace) is the test `fixtures`, as `greenshift run lein`'s JUnit
//! names it. Its suite is the namespace and its name the var, as in that
//! JUnit too, so a backfilled verdict and a recorded one are one test.
//!
//! The reading is checked against lein's own counts: a `lein test` whose
//! `FAIL` and `ERROR` lines are not exactly its summary's failures and
//! errors is unreadable, and one that never reaches its summary (the JVM
//! died, the job timed out or was cancelled) is cut off. Passing tests
//! are never named, so the reading is never
//! [complete](super::Reading::Read).

use super::{Reading, Verdicts};
use crate::junit::Outcome;

/// The name `greenshift run lein` gives a namespace's fixture failures.
pub const FIXTURES: &str = "fixtures";

/// Read the `lein test` output in a cleaned log.
pub fn read(lines: &[String]) -> Reading {
    let mut verdicts = Verdicts::default();
    let mut seen = false;
    // Inside a `lein test` that has not reached its summary yet.
    let mut open = false;
    let mut namespace: Option<&str> = None;
    let mut only: Option<(&str, &str)> = None;
    let (mut fails, mut errors) = (0u64, 0u64);
    let mut lines = lines.iter().map(String::as_str);
    while let Some(line) = lines.next() {
        if let Some(rest) = line.strip_prefix("lein test ") {
            if let Some(var) = rest.strip_prefix(":only ") {
                only = var.trim().split_once('/');
            } else if is_symbol(rest) {
                namespace = Some(rest);
                only = None;
            } else {
                continue;
            }
            seen = true;
            open = true;
        } else if let Some((outcome, rest)) = line
            .strip_prefix("FAIL in ")
            .map(|rest| (Outcome::Failed, rest))
            .or_else(|| {
                line.strip_prefix("ERROR in ")
                    .map(|rest| (Outcome::Error, rest))
            })
        {
            let (suite, name) = match only.take() {
                Some((ns, var)) if var == ns => (ns, FIXTURES),
                Some((ns, var)) => (ns, var),
                None => {
                    // Outside any `lein test`, not lein's (webpack prints
                    // `ERROR in <module>`). Were it clojure.test's, the
                    // summary it ends with counts it, and the counts disagree.
                    let Some(ns) = namespace else {
                        continue;
                    };
                    (ns, innermost(rest).unwrap_or(FIXTURES))
                }
            };
            match outcome {
                Outcome::Failed => fails += 1,
                _ => errors += 1,
            }
            verdicts.note(suite, name, outcome, None);
            seen = true;
            open = true;
        } else if line.starts_with("Ran ") && line.contains(" tests containing ") {
            let counts = lines.find(|line| !line.trim().is_empty()).and_then(summary);
            let Some((summary_fails, summary_errors)) = counts else {
                return Reading::Unreadable(format!(
                    "`{line}` is not followed by lein's `F failures, E errors.`"
                ));
            };
            if (fails, errors) != (summary_fails, summary_errors) {
                return Reading::Unreadable(format!(
                    "the log shows {fails} FAIL and {errors} ERROR, but lein counted \
                     {summary_fails} failures and {summary_errors} errors"
                ));
            }
            (fails, errors) = (0, 0);
            namespace = None;
            only = None;
            seen = true;
            open = false;
        }
    }
    if open {
        return Reading::CutOff(
            "the log ends inside a `lein test` run, before its summary".to_owned(),
        );
    }
    if !seen {
        return Reading::NoTests;
    }
    Reading::Read {
        cases: verdicts.into_cases(),
        complete: false,
    }
}

/// Whether `text` is one Clojure symbol, as a namespace name is: not a
/// script line such as `lein test $nss 2>&1 | tee log`.
fn is_symbol(text: &str) -> bool {
    !text.is_empty()
        && !text.starts_with(':')
        && text.chars().all(|c| {
            c.is_alphanumeric()
                || matches!(
                    c,
                    '.' | '-' | '_' | '*' | '+' | '!' | '?' | '<' | '>' | '=' | '\''
                )
        })
}

/// The innermost var of `(outer inner) (file:line)`, or `None` for `()`.
fn innermost(rest: &str) -> Option<&str> {
    let vars = rest.strip_prefix('(')?.split_once(')')?.0;
    vars.split_whitespace().last()
}

/// The failures and errors of `F failures, E errors.`.
fn summary(line: &str) -> Option<(u64, u64)> {
    let (fails, errors) = line
        .trim()
        .strip_suffix(" errors.")?
        .split_once(" failures, ")?;
    Some((fails.parse().ok()?, errors.parse().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backfill::log::clean;
    use crate::junit::TestCase;
    use crate::tainted::Tainted;

    fn lines(text: &str) -> Vec<String> {
        clean(text)
    }

    fn case(suite: &str, name: &str, outcome: Outcome) -> TestCase {
        TestCase::new(Tainted::raw(suite), Tainted::raw(name), outcome, None)
    }

    #[test]
    fn failures_and_errors_are_named_by_lein_only_lines() {
        let log = "\nlein test a.b-test\n\nlein test :only a.b-test/adds\n\nFAIL in (adds) (b_test.clj:3)\n\
                   expected: 1\n  actual: 2\n\nlein test :only a.b-test/adds\n\nFAIL in (adds) (b_test.clj:4)\n\
                   expected: 1\n\nlein test :only a.b-test/throws\n\nERROR in (throws) (b.clj:9)\n\
                   expected: nil\n\nRan 3 tests containing 5 assertions.\n2 failures, 1 errors.\nTests failed.\n";
        assert_eq!(
            read(&lines(log)),
            Reading::Read {
                cases: vec![
                    case("a.b-test", "adds", Outcome::Failed),
                    case("a.b-test", "throws", Outcome::Error),
                ],
                complete: false,
            }
        );
    }

    #[test]
    fn without_an_only_line_the_innermost_var_in_the_current_namespace_failed() {
        let log = "lein test a.c-test\nFAIL in (outer inner) (c_test.clj:3)\n\
                   Ran 1 tests containing 1 assertions.\n1 failures, 0 errors.\n";
        assert_eq!(
            read(&lines(log)),
            Reading::Read {
                cases: vec![case("a.c-test", "inner", Outcome::Failed)],
                complete: false,
            }
        );
    }

    #[test]
    fn fixture_failures_are_the_fixtures_test() {
        let log = "lein test a.d-test\n\nlein test :only a.d-test/a.d-test\n\n\
                   ERROR in (a.d-test) (Store.java:2)\nUncaught exception in test fixture\n\
                   lein test a.e-test\nFAIL in () (e_test.clj:7)\n\
                   Ran 0 tests containing 1 assertions.\n1 failures, 1 errors.\n";
        assert_eq!(
            read(&lines(log)),
            Reading::Read {
                cases: vec![
                    case("a.d-test", FIXTURES, Outcome::Error),
                    case("a.e-test", FIXTURES, Outcome::Failed),
                ],
                complete: false,
            }
        );
    }

    #[test]
    fn a_green_run_reads_but_names_no_test() {
        let log =
            "lein test a.b-test\n\nRan 4 tests containing 9 assertions.\n0 failures, 0 errors.\n";
        assert_eq!(
            read(&lines(log)),
            Reading::Read {
                cases: vec![],
                complete: false,
            }
        );
    }

    #[test]
    fn a_run_cut_off_before_its_summary_is_cut_off() {
        let log =
            "lein test a.b-test\nlein test :only a.b-test/adds\nFAIL in (adds) (b_test.clj:3)\n\
                   # A fatal error has been detected by the Java Runtime Environment:\n";
        assert!(matches!(read(&lines(log)), Reading::CutOff(_)));
    }

    #[test]
    fn counts_that_disagree_with_the_summary_are_unreadable() {
        let log = "lein test a.b-test\nFAIL in (adds) (b_test.clj:3)\n\
                   Ran 2 tests containing 2 assertions.\n2 failures, 0 errors.\n";
        assert!(matches!(read(&lines(log)), Reading::Unreadable(_)));
    }

    #[test]
    fn each_lein_test_in_a_log_is_read() {
        let log = "lein test a.roster-test\nRan 1 tests containing 1 assertions.\n0 failures, 0 errors.\n\
                   lein test a.b-test\nlein test :only a.b-test/adds\nFAIL in (adds) (b_test.clj:3)\n\
                   Ran 2 tests containing 2 assertions.\n1 failures, 0 errors.\n";
        assert_eq!(
            read(&lines(log)),
            Reading::Read {
                cases: vec![case("a.b-test", "adds", Outcome::Failed)],
                complete: false,
            }
        );
    }

    #[test]
    fn test_read_error_in_outside_any_lein_test_holds_no_tests() {
        // webpack's own `ERROR in <module>`, in a job lein never ran in.
        let log = "npm run build\nERROR in ./src/index.js\nModule not found: Error: \
                   Can't resolve './cogs'\nwebpack compiled with 1 error\n";
        assert_eq!(read(&lines(log)), Reading::NoTests);
    }

    #[test]
    fn test_read_failures_with_no_lein_test_before_them_are_unreadable() {
        // clojure.test's summary counts failures the log names no
        // namespace for: they cannot be read, and the log is unreadable.
        let log = "FAIL in (adds) (b_test.clj:3)\n\
                   Ran 1 tests containing 1 assertions.\n1 failures, 0 errors.\n";
        assert!(matches!(read(&lines(log)), Reading::Unreadable(_)));
    }

    #[test]
    fn a_log_without_lein_output_holds_no_tests() {
        assert_eq!(
            read(&lines("lein lint\nlinting 4 files\n")),
            Reading::NoTests
        );
    }
}
