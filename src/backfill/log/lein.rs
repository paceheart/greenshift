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
//!
//! A suite run in shards (several `lein test`s, each writing its output to
//! a file of its own) may print only their summed summary, followed by
//! `across N shard(s) in Ts`, and then the shards' `FAIL in` blocks,
//! which name a file but no namespace. Such a summary's failures are the
//! `lein test :only <ns>/<var>` lines after it, indented or not, each
//! failed or in error as the blocks naming its var say; when the blocks
//! were cut short (a failure cut short outweighs the errors shown), or
//! name a var two such lines share, a test they do not tell apart failed
//! if lein counted no errors, erred if it counted no failures, and, when
//! every block lein counted is shown, failed or erred as every block
//! naming its var agrees. A summed summary with failures
//! but no such line is unreadable, as it names no namespace: the shards'
//! own logs, where a run's artifacts keep them, do.

use std::collections::BTreeSet;

use super::{Reading, Verdicts};
use crate::junit::Outcome;

/// The name `greenshift run lein` gives a namespace's fixture failures.
pub const FIXTURES: &str = "fixtures";

/// What a summed summary of sharded `lein test`s says, and the lines after
/// it, until its end.
struct Sharded<'a> {
    fails: u64,
    errors: u64,
    shards: u64,
    /// Each `FAIL in` or `ERROR in` block, by its innermost var.
    blocks: Vec<(Outcome, Option<&'a str>)>,
    /// Each `lein test :only` line, by namespace and var.
    reruns: BTreeSet<(&'a str, &'a str)>,
}

impl Sharded<'_> {
    /// Note the failures the summary and the lines after it name, or say
    /// why they cannot be read.
    fn settle(self, verdicts: &mut Verdicts) -> Result<(), String> {
        let (fails, errors) = (self.fails, self.errors);
        let shown = |kind| self.blocks.iter().filter(|(o, _)| *o == kind).count() as u64;
        let (shown_fails, shown_errors) = (shown(Outcome::Failed), shown(Outcome::Error));
        if shown_fails > fails || shown_errors > errors {
            return Err(format!(
                "the log shows {shown_fails} FAIL and {shown_errors} ERROR, but lein counted \
                 {fails} failures and {errors} errors"
            ));
        }
        if self.reruns.is_empty() {
            if fails == 0 && errors == 0 {
                return Ok(());
            }
            return Err(format!(
                "sharded summary names no namespace: lein counted {fails} failures and \
                 {errors} errors across {} shard(s), and the log names no `lein test :only` \
                 line for them (each shard's own log does)",
                self.shards
            ));
        }
        if self.reruns.len() as u64 > fails + errors {
            return Err(format!(
                "the log names {} failing tests, but lein counted {fails} failures and \
                 {errors} errors",
                self.reruns.len()
            ));
        }
        // A block's innermost var is the rerun line's var, or, for a
        // fixture, none or the namespace.
        let names = |(ns, var): (&str, &str), block: Option<&str>| {
            if var == ns {
                block.is_none_or(|block| block == ns)
            } else {
                block == Some(var)
            }
        };
        if let Some((_, block)) = self
            .blocks
            .iter()
            .find(|(_, block)| !self.reruns.iter().any(|&rerun| names(rerun, *block)))
        {
            return Err(format!(
                "`FAIL in ({})` names a test no `lein test :only` line names",
                block.unwrap_or_default()
            ));
        }
        // A block another rerun line's var names too names no namespace:
        // which of them it belongs to, it does not say.
        let shared = |block: Option<&str>| {
            self.reruns
                .iter()
                .filter(|&&rerun| names(rerun, block))
                .count()
                > 1
        };
        for &(ns, var) in &self.reruns {
            let name = if var == ns { FIXTURES } else { var };
            let mine: Vec<_> = self
                .blocks
                .iter()
                .filter(|(_, b)| names((ns, var), *b))
                .collect();
            // A failure outweighs an error, so a test whose blocks shown
            // all erred may have failed in one cut short.
            let told = shown_fails == fails || mine.iter().any(|(o, _)| *o == Outcome::Failed);
            if told && !mine.is_empty() && !mine.iter().any(|(_, b)| shared(*b)) {
                for (outcome, _) in mine {
                    verdicts.note(ns, name, *outcome, None);
                }
                continue;
            }
            // With every block shown, each line sharing the var has its
            // own among them: when they all agree, so did each line.
            let agreed = mine
                .first()
                .map(|(outcome, _)| *outcome)
                .filter(|&first| mine.iter().all(|(outcome, _)| *outcome == first))
                .filter(|_| (shown_fails, shown_errors) == (fails, errors));
            let outcome = match (fails, errors, agreed) {
                (_, 0, _) => Outcome::Failed,
                (0, _, _) => Outcome::Error,
                (_, _, Some(outcome)) => outcome,
                _ => {
                    return Err(format!(
                        "the log does not show whether {ns}/{var} failed or erred"
                    ))
                }
            };
            verdicts.note(ns, name, outcome, None);
        }
        Ok(())
    }
}

/// Read the `lein test` output in a cleaned log.
pub fn read(lines: &[String]) -> Reading {
    let mut verdicts = Verdicts::default();
    let mut seen = false;
    // Inside a `lein test` that has not reached its summary yet.
    let mut open = false;
    let mut namespace: Option<&str> = None;
    let mut only: Option<(&str, &str)> = None;
    let (mut fails, mut errors) = (0u64, 0u64);
    // After a summed summary of sharded `lein test`s, until its end.
    let mut sharded: Option<Sharded> = None;
    let mut lines = lines.iter().map(String::as_str);
    while let Some(line) = lines.next() {
        if let Some(summed) = sharded.as_mut() {
            let rerun = line
                .trim_start()
                .strip_prefix("lein test :only ")
                .and_then(|var| var.trim().split_once('/'));
            if let Some(rerun) = rerun {
                summed.reruns.insert(rerun);
                continue;
            }
            if let Some(block) = block(line) {
                summed.blocks.push((block.0, innermost(block.1)));
                continue;
            }
            // Another `lein test` begins.
            let begins = line.strip_prefix("lein test ").is_some_and(is_symbol) || is_ran(line);
            if !begins {
                continue;
            }
            if let Err(why) = sharded.take().map_or(Ok(()), |s| s.settle(&mut verdicts)) {
                return Reading::Unreadable(why);
            }
        }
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
        } else if let Some((outcome, rest)) = block(line) {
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
        } else if is_ran(line) {
            let counts = lines.find(|line| !line.trim().is_empty()).and_then(summary);
            let Some((summary_fails, summary_errors)) = counts else {
                return Reading::Unreadable(format!(
                    "`{line}` is not followed by lein's `F failures, E errors.`"
                ));
            };
            // A summed summary names its failures after it.
            let mut ahead = lines.clone();
            let shards = ahead
                .find(|line| !line.trim().is_empty())
                .and_then(shard_total);
            if let (Some(shards), (0, 0)) = (shards, (fails, errors)) {
                lines = ahead;
                sharded = Some(Sharded {
                    fails: summary_fails,
                    errors: summary_errors,
                    shards,
                    blocks: Vec::new(),
                    reruns: BTreeSet::new(),
                });
            } else if (fails, errors) != (summary_fails, summary_errors) {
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
    if let Err(why) = sharded.map_or(Ok(()), |s| s.settle(&mut verdicts)) {
        return Reading::Unreadable(why);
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

/// A `FAIL in` or `ERROR in` line's outcome, and what follows `in `.
fn block(line: &str) -> Option<(Outcome, &str)> {
    line.strip_prefix("FAIL in ")
        .map(|rest| (Outcome::Failed, rest))
        .or_else(|| {
            line.strip_prefix("ERROR in ")
                .map(|rest| (Outcome::Error, rest))
        })
}

/// Whether `line` is lein's `Ran N tests containing M assertions.`.
fn is_ran(line: &str) -> bool {
    line.starts_with("Ran ") && line.contains(" tests containing ")
}

/// The shard count of a summed summary's `across N shard(s) in Ts`.
fn shard_total(line: &str) -> Option<u64> {
    let (count, rest) = line.trim().strip_prefix("across ")?.split_once(' ')?;
    rest.starts_with("shard(s) in ")
        .then(|| count.parse().ok())
        .flatten()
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

    /// A sharded suite's job log (vaelii's `scripts/test-parallel.sh`, a
    /// real job's log trimmed): lein ran in shards whose output went to
    /// files, and the log shows only their summed summary, then the
    /// `FAIL in` blocks, which name a file but no namespace.
    const SHARDED: &str = include_str!("../../../fixtures/backfill/sharded/job.log");

    /// The same log once the suite prints each failing test's rerun line
    /// after its summary, as `lein test` prints it.
    const SHARDED_RERUN: &str =
        include_str!("../../../fixtures/backfill/sharded/job-rerun-lines.log");

    #[test]
    fn test_read_sharded_summary_with_no_rerun_line_is_unreadable_for_naming_no_namespace() {
        let Reading::Unreadable(why) = read(&lines(SHARDED)) else {
            panic!("{:?}", read(&lines(SHARDED)));
        };
        assert!(
            why.starts_with("sharded summary names no namespace"),
            "{why}"
        );
        assert!(!why.contains("0 FAIL"), "{why}");
    }

    #[test]
    fn test_read_sharded_summary_names_failures_by_their_rerun_lines() {
        assert_eq!(
            read(&lines(SHARDED_RERUN)),
            Reading::Read {
                cases: vec![case(
                    "orchard.starter-test",
                    "the-constraint-only-reading-proves-every-sentence-the-entailment-derives",
                    Outcome::Failed
                )],
                complete: false,
            }
        );
    }

    /// A sharded summary counting `counts`, then `tail`.
    fn sharded(counts: &str, tail: &str) -> Vec<String> {
        lines(&format!(
            "running 9 namespaces at :all across 2 shard(s)\n\n\
             Ran 9 tests containing 30 assertions.\n{counts}\nacross 2 shard(s) in 12s\n\n\
             failing tests:\n{tail}"
        ))
    }

    #[test]
    fn test_read_sharded_summary_takes_each_failures_kind_from_its_block() {
        let tail = "FAIL in (adds) (b_test.clj:3)\nexpected: 1\n--\n\
                    FAIL in (adds) (b_test.clj:4)\nexpected: 2\n--\n\
                    ERROR in (throws) (b.clj:9)\nexpected: nil\n--\n\
                    ERROR in (a.d-test) (Store.java:2)\n\n\
                    \x20 lein test :only a.b-test/adds\n\
                    \x20 lein test :only a.b-test/throws\n\
                    \x20 lein test :only a.d-test/a.d-test\n";
        assert_eq!(
            read(&sharded("2 failures, 2 errors.", tail)),
            Reading::Read {
                cases: vec![
                    case("a.b-test", "adds", Outcome::Failed),
                    case("a.b-test", "throws", Outcome::Error),
                    case("a.d-test", FIXTURES, Outcome::Error),
                ],
                complete: false,
            }
        );
    }

    #[test]
    fn test_read_sharded_summary_whose_blocks_were_cut_short_reads_only_what_it_can_tell() {
        // The suite prints only so many lines of `FAIL in` blocks; a rerun
        // line past them failed if lein counted no error.
        let tail = "FAIL in (adds) (b_test.clj:3)\n\n\
                    \x20 lein test :only a.b-test/adds\n\
                    \x20 lein test :only a.c-test/subtracts\n";
        assert_eq!(
            read(&sharded("2 failures, 0 errors.", tail)),
            Reading::Read {
                cases: vec![
                    case("a.b-test", "adds", Outcome::Failed),
                    case("a.c-test", "subtracts", Outcome::Failed),
                ],
                complete: false,
            }
        );
        // With failures and errors both counted, which it was is unknown.
        assert!(matches!(
            read(&sharded("1 failures, 1 errors.", tail)),
            Reading::Unreadable(_)
        ));
        // A test whose only block shown erred may have failed in a block
        // cut short: a failure outweighs an error.
        let tail = "ERROR in (adds) (b_test.clj:3)\n\n\
                    \x20 lein test :only a.b-test/adds\n";
        assert!(matches!(
            read(&sharded("1 failures, 1 errors.", tail)),
            Reading::Unreadable(_)
        ));
        // One whose block shown failed did, whatever was cut short.
        let tail = "FAIL in (adds) (b_test.clj:3)\n\n\
                    \x20 lein test :only a.b-test/adds\n";
        assert_eq!(
            read(&sharded("1 failures, 1 errors.", tail)),
            Reading::Read {
                cases: vec![case("a.b-test", "adds", Outcome::Failed)],
                complete: false,
            }
        );
    }

    #[test]
    fn test_read_sharded_summary_does_not_give_a_var_shared_by_two_namespaces_the_others_block() {
        // Both namespaces' `adds` failed or erred: which did which, the
        // blocks do not say, as they name no namespace.
        let tail = "FAIL in (adds) (b_test.clj:3)\n\nERROR in (adds) (c_test.clj:5)\n\n\
                    \x20 lein test :only a.b-test/adds\n\
                    \x20 lein test :only a.c-test/adds\n";
        assert!(matches!(
            read(&sharded("1 failures, 1 errors.", tail)),
            Reading::Unreadable(_)
        ));
        // Every block shown, and each naming `adds` failed: both failed,
        // whatever else erred.
        let tail = "FAIL in (adds) (b_test.clj:3)\n\nFAIL in (adds) (c_test.clj:5)\n\n\
                    ERROR in (subs) (d_test.clj:7)\n\n\
                    \x20 lein test :only a.b-test/adds\n\
                    \x20 lein test :only a.c-test/adds\n\
                    \x20 lein test :only a.d-test/subs\n";
        assert_eq!(
            read(&sharded("2 failures, 1 errors.", tail)),
            Reading::Read {
                cases: vec![
                    case("a.b-test", "adds", Outcome::Failed),
                    case("a.c-test", "adds", Outcome::Failed),
                    case("a.d-test", "subs", Outcome::Error),
                ],
                complete: false,
            }
        );
        // The same with a block cut short: `a.c-test/adds` may have erred.
        let tail = "FAIL in (adds) (b_test.clj:3)\n\nERROR in (subs) (d_test.clj:7)\n\n\
                    \x20 lein test :only a.b-test/adds\n\
                    \x20 lein test :only a.c-test/adds\n\
                    \x20 lein test :only a.d-test/subs\n";
        assert!(matches!(
            read(&sharded("1 failures, 2 errors.", tail)),
            Reading::Unreadable(_)
        ));
        // With only failures counted, both failed.
        let tail = "FAIL in (adds) (b_test.clj:3)\n\n\
                    \x20 lein test :only a.b-test/adds\n\
                    \x20 lein test :only a.c-test/adds\n";
        assert_eq!(
            read(&sharded("2 failures, 0 errors.", tail)),
            Reading::Read {
                cases: vec![
                    case("a.b-test", "adds", Outcome::Failed),
                    case("a.c-test", "adds", Outcome::Failed),
                ],
                complete: false,
            }
        );
    }

    #[test]
    fn test_read_sharded_summary_that_disagrees_with_its_rerun_lines_is_unreadable() {
        // A block no rerun line names.
        let tail = "FAIL in (adds) (b_test.clj:3)\n\nERROR in (throws) (b.clj:9)\n\n\
                    \x20 lein test :only a.b-test/adds\n";
        assert!(matches!(
            read(&sharded("1 failures, 1 errors.", tail)),
            Reading::Unreadable(_)
        ));
        // More failing tests than lein counted failures and errors.
        let tail = "\x20 lein test :only a.b-test/adds\n\x20 lein test :only a.b-test/subtracts\n";
        assert!(matches!(
            read(&sharded("1 failures, 0 errors.", tail)),
            Reading::Unreadable(_)
        ));
        // A green summary naming a failing test.
        assert!(matches!(
            read(&sharded("0 failures, 0 errors.", tail)),
            Reading::Unreadable(_)
        ));
    }

    #[test]
    fn test_read_green_sharded_summary_reads_but_names_no_test() {
        let log = lines(
            "running 9 namespaces at :all across 2 shard(s)\n\n\
             Ran 9 tests containing 30 assertions.\n0 failures, 0 errors.\n\
             across 2 shard(s) in 12s\n",
        );
        assert_eq!(
            read(&log),
            Reading::Read {
                cases: vec![],
                complete: false,
            }
        );
    }

    #[test]
    fn a_log_without_lein_output_holds_no_tests() {
        assert_eq!(
            read(&lines("lein lint\nlinting 4 files\n")),
            Reading::NoTests
        );
    }
}
