//! Every small history there is, and small ones repeated a thousand times.

use std::collections::HashMap;

use super::cohorts::{assert_close, history_of, Seen};
use super::*;
use crate::store::{StoredResult, StoredRun};

/// Every run of `tests` tests in which one failed: whole ones, in which
/// all ran, then those that stopped.
fn red_rows(tests: u32) -> Vec<Row> {
    let (mut whole, mut stopped) = (Vec::new(), Vec::new());
    for code in 0..3usize.pow(tests) {
        let failed: Vec<Option<bool>> = (0..tests)
            .map(|t| [Some(false), Some(true), None][code / 3usize.pow(t) % 3])
            .collect();
        let failing: Vec<usize> = (0..failed.len())
            .filter(|&t| failed[t] == Some(true))
            .collect();
        if failing.is_empty() {
            continue;
        }
        let full = failed.iter().all(Option::is_some);
        let to = if full { &mut whole } else { &mut stopped };
        to.push(Row {
            full,
            failing,
            failed,
        });
    }
    whole.extend(stopped);
    whole
}

/// Call `check` with every choice of `n` of `rows`, repeats allowed.
fn each_choice(rows: &[Row], n: usize, chosen: &mut Vec<Row>, check: &mut impl FnMut(&[Row])) {
    if n == 0 {
        return check(chosen);
    }
    for (i, row) in rows.iter().enumerate() {
        chosen.push(row.clone());
        each_choice(&rows[i..], n - 1, chosen, check);
        chosen.pop();
    }
}

fn shown(rows: &[Row]) -> String {
    rows.iter()
        .map(|row| {
            let of = |f: &Option<bool>| match f {
                Some(true) => 'F',
                Some(false) => 'P',
                None => '.',
            };
            let run: String = row.failed.iter().map(of).collect();
            format!("{run}{} ", if row.full { "" } else { "(stopped)" })
        })
        .collect()
}

/// What the tests of `set`, a bit each, miss of `matrix`.
fn missed_by(set: usize, tests: usize, matrix: &[Row]) -> Misses {
    let mut cover = Cover::new(tests, matrix);
    for t in (0..tests).filter(|t| set >> t & 1 == 1) {
        cover.pick(t);
    }
    cover.misses()
}

#[test]
fn one_more_test_never_lowers_the_confidence_in_a_small_history() {
    // Every history of one or two red runs of four tests, and of up to four
    // of three, and every set of the tests against the set with one more.
    let (mut histories, mut additions) = (0, 0);
    for (tests, runs) in [(4, 1), (4, 2), (3, 1), (3, 2), (3, 3), (3, 4)] {
        let rows = red_rows(tests as u32);
        each_choice(&rows, runs, &mut Vec::new(), &mut |matrix| {
            histories += 1;
            let sets: Vec<Misses> = (0..1 << tests)
                .map(|set| missed_by(set, tests, matrix))
                .collect();
            for set in 0..1usize << tests {
                for more in (0..tests).map(|t| set | 1 << t).filter(|&m| m != set) {
                    additions += 1;
                    let (before, after) = (&sets[set], &sets[more]);
                    let what = || format!("{set:04b} to {more:04b}: {}", shown(matrix));
                    assert!(after.expected() <= before.expected() + 1e-12, "{}", what());
                    for green in [1, 5, 100] {
                        let score = |misses| mean_confidence(green, misses, &Wilson);
                        assert!(score(after) >= score(before) - 1e-12, "{green} {}", what());
                    }
                }
            }
        });
    }
    println!("{histories} histories, {additions} additions");
    assert!(additions > histories);
}

#[test]
fn a_stand_in_that_is_barely_better_can_cost_a_little_confidence() {
    // Why the test above stops at small histories. X has failed beside E
    // both times it ran, and two stopped runs need it: it misses both or
    // neither more often than not, as they share its rate. Y has failed
    // beside E in 202 of 400 runs, a chance of 202 in 402 against X's 2 in 4,
    // and can stand in for one of the two. The run it takes over is caught a
    // little oftener, but no longer with the other, and a confidence falls
    // faster from 0 runs missed to 1 than from 1 to 2. Of the runs missed on
    // average, there are never more.
    const Y_RAN: usize = 399;
    let (e, x, y, z) = (0, 1, 2, 3);
    let tests = z + Y_RAN;
    let row = |full: bool, seen: &[(usize, bool)]| {
        let mut failed = vec![full.then_some(false); tests];
        for &(t, f) in seen {
            failed[t] = Some(f);
        }
        if full {
            failed[y] = None;
        }
        let failing = (0..tests).filter(|&t| failed[t] == Some(true)).collect();
        Row {
            full,
            failing,
            failed,
        }
    };
    let mut matrix = vec![row(true, &[(e, true), (x, true)]); 2];
    // Each of the runs Y ran in has a test of its own that failed there.
    matrix.extend((0..Y_RAN).map(|i| row(false, &[(e, true), (y, i < 202), (z + i, true)])));
    matrix.push(row(false, &[(e, true), (y, false)]));
    matrix.push(row(false, &[(e, true)]));
    let mut cover = Cover::new(tests, &matrix);
    for t in std::iter::once(x).chain(z..tests) {
        cover.pick(t);
    }
    let before = cover.misses();
    cover.pick(y);
    let after = cover.misses();
    assert!(after.expected() < before.expected());
    for green in [5, 100] {
        let fall =
            mean_confidence(green, &before, &Wilson) - mean_confidence(green, &after, &Wilson);
        println!("{green} green: falls by {:.4} points", 100.0 * fall);
        assert!(fall > 0.0, "{green} {fall}");
    }
}

#[test]
fn rich_stops_at_the_first_pick_to_reach_the_confidence_though_the_next_lowers_it() {
    // The same in the order that tests are picked in. Y has a little of its
    // own to catch, the run in which it failed alone, which W most likely
    // would have caught; so it is picked, after X. It takes one of nine
    // stopped runs over from X.
    let ms = [1_000_000_000, 5, 1000, 1, 1];
    let names = ["E", "X", "Y", "W", "V"];
    let days: [(usize, bool, [Seen; 5]); 7] = [
        //  partial    E        X        Y        W        V
        (1, false, [Some(P), Some(P), Some(P), Some(P), Some(P)]),
        (2, false, [Some(F), Some(F), Some(S), Some(P), Some(P)]),
        (11, true, [Some(F), None, Some(F), Some(F), Some(P)]),
        (10, true, [Some(F), None, None, Some(P), Some(F)]),
        (8, true, [Some(F), None, Some(P), None, None]),
        (1, true, [Some(F), None, None, None, None]),
        (1, true, [None, None, Some(F), None, None]),
    ];
    let runs: Vec<(bool, Vec<Seen>)> = days
        .iter()
        .flat_map(|(n, partial, seen)| vec![(*partial, seen.to_vec()); *n])
        .collect();
    let a = analyse(&history_of(&ms, &runs)).unwrap();
    let order: Vec<&str> = picks(&a)
        .iter()
        .map(|t| names[t[1..].parse::<usize>().unwrap()])
        .collect();
    let scores = cover_confidences(&a, &Wilson);
    println!("{order:?} {scores:?}");
    // The history does walk through the dip: X, then Y, and lower after Y.
    assert_eq!(order, ["W", "V", "X", "Y", "E"]);
    let (after_x, after_y) = (scores[2], scores[3]);
    assert!(after_y < after_x, "{after_y} {after_x}");
    assert!(scores[1] < after_y);

    let knob = Thresholds {
        coverage: None,
        confidence: Some((after_x + after_y) / 2.0),
    };
    let decided = split(&cover_coverages(&a), &scores, knob);
    assert_eq!((decided.rich(), decided.unreached()), (3, &[][..]));
    // With a coverage that only Y reaches, neither stop will do: X is under
    // the coverage and Y under the confidence. Only E has both.
    let coverages = cover_coverages(&a);
    let both = Thresholds {
        coverage: Some((coverages[2] + coverages[3]) / 2.0),
        ..knob
    };
    let decided_both = split(&coverages, &scores, both);
    assert_eq!(
        (decided_both.rich(), decided_both.unreached()),
        (5, &[][..])
    );
    // What is printed for the last rich test is the score of those three.
    let lines = lines(&a, &Wilson, decided.rich(), 1000);
    assert_eq!(lines.len(), 3);
    assert_close(lines.as_slice()[2].confidence(), after_x);
    assert_eq!(lines.as_slice()[2].name().as_raw(), "t1");
}

/// What two tests did in a run: `None` for one that did not run.
type Day = (Option<Outcome>, Option<Outcome>);

/// A thousand runs of `E`, slow, and `F`, quick.
fn a_thousand(usual: Day, once: Option<Day>) -> Vec<Vec<TestCase>> {
    let run = |(e, f): Day| {
        let e = e.map(|outcome| t("E", outcome, 1_000_000));
        let f = f.map(|outcome| t("F", outcome, 5));
        e.into_iter().chain(f).collect::<Vec<_>>()
    };
    let mut runs = vec![run(usual); 1000];
    if let Some(once) = once {
        runs[500] = run(once);
    }
    runs
}

const BOTH_FAIL: Day = (Some(F), Some(F));
const ONLY_E_FAILS: Day = (Some(F), Some(P));
const ONLY_F_FAILS: Day = (Some(P), Some(F));

/// `green` whole runs of `E`, `F` and `others` more, then the thousand, then
/// a run that stopped after E failed.
fn history_with(
    green: usize,
    others: usize,
    partial: bool,
    thousand: &[Vec<TestCase>],
) -> Analysis {
    let suite = with(fillers(others), &[t("E", P, 1_000_000), t("F", P, 5)]);
    let case = |case: &TestCase, id: &mut HashMap<String, i64>, tests: &mut HashMap<i64, _>| {
        let next = id.len() as i64;
        let id = *id.entry(case.name().as_raw().to_string()).or_insert(next);
        tests.insert(id, (case.suite().clone(), case.name().clone()));
        StoredResult::new(id, case.outcome(), case.duration_ms())
    };
    let (mut ids, mut tests) = (HashMap::new(), HashMap::new());
    let stopped = vec![t("E", F, 1_000_000)];
    let runs = std::iter::repeat_n((false, &suite), green)
        .chain(thousand.iter().map(|run| (partial, run)))
        .chain([(true, &stopped)])
        .zip(1..)
        .map(|((partial, run), id)| {
            let results = run.iter().map(|c| case(c, &mut ids, &mut tests)).collect();
            StoredRun::new(id, "ci".into(), partial, results)
        })
        .collect();
    analyse(&History::new(runs, tests)).unwrap()
}

/// The Wilson confidence after F, and after F and E.
fn f_then_e(a: &Analysis) -> (f64, f64) {
    let scores = cover_confidences(a, &Wilson);
    assert_eq!(picks(a)[0], "F");
    (scores[0], *scores.last().unwrap())
}

#[test]
fn a_thousand_runs_of_two_tests_do_not_sink_the_confidence_for_one_odd_day() {
    let days = [
        (
            "always together",
            a_thousand(BOTH_FAIL, None),
            (1000, 1000),
            [96.30, 99.62],
        ),
        (
            "F passed once",
            a_thousand(BOTH_FAIL, Some(ONLY_E_FAILS)),
            (999, 1000),
            [94.60, 99.44],
        ),
        (
            "E passed once",
            a_thousand(BOTH_FAIL, Some(ONLY_F_FAILS)),
            (999, 999),
            [96.30, 99.62],
        ),
        (
            "together once",
            a_thousand(ONLY_E_FAILS, Some(BOTH_FAIL)),
            (1, 1000),
            [7.53, 47.81],
        ),
    ];
    for (name, thousand, (k, n), want) in days {
        for (green, want) in [100, 1000].into_iter().zip(want) {
            let all = 100.0 * Wilson.p_green(green as u64, 0);
            // The whole suite is the two tests, or the thousand are among
            // runs of a larger one, marked partial or only too short to be
            // full: the same every way, but that so many short runs in a row
            // that nothing marks are taken for the suite.
            for (others, partial) in [(0, false), (10, true), (10, false)] {
                let a = history_with(green, others, partial, &thousand);
                let (f, both) = f_then_e(&a);
                println!("{name}, {green} green, {} tests{}: k {k} n {n} q {:.4}; F {f:.2}, F and E {both:.2}",
                    others + 2, if partial { ", marked partial" } else { "" }, k as f64 / (n + 2) as f64);
                assert!((f - want).abs() < 0.01, "{name} {green} {partial}: {f}");
                assert_close(both, all);
                let suite = if partial { others + 2 } else { 2 };
                assert_eq!((a.tests().len(), a.green()), (suite, green as u64));
                // The chance itself: one row, less what is certain.
                let doubt = a.cover()[0].misses();
                assert_close(
                    doubt.expected() - doubt.certain() as f64,
                    1.0 - k as f64 / (n + 2) as f64,
                );
            }
        }
        // With no green run nothing is known of green ones.
        let a = history_with(0, 0, false, &thousand);
        assert_eq!(f_then_e(&a), (0.0, 0.0), "{name}");
        assert_eq!(picks(&a), ["F", "E"], "{name}");
    }
}

#[test]
fn a_thousand_runs_of_one_test_say_nothing_of_another() {
    for green in [100, 1000] {
        let c = |rows| 100.0 * Wilson.p_green(green as u64, rows);
        let scored = |day: Day| {
            let a = history_with(green, 10, true, &a_thousand(day, None));
            assert_eq!((a.tests().len(), a.green()), (12, green as u64));
            let of_picks: Vec<String> = picks(&a).iter().map(|p| p.to_string()).collect();
            (of_picks, cover_confidences(&a, &Wilson))
        };
        // E alone, failing: F has never been seen beside it and is not
        // picked; E is known to have caught them all.
        let (picked, got) = scored((Some(F), None));
        assert_eq!((picked, got), (vec!["E".into()], vec![c(0)]));
        // E alone, passing: only the stopped run is left.
        let (picked, got) = scored((Some(P), None));
        assert_eq!((picked, got), (vec!["E".into()], vec![c(0)]));
        // F alone, failing: it says nothing of E.
        let (picked, got) = scored((None, Some(F)));
        assert_eq!(
            (picked, got),
            (vec!["F".into(), "E".into()], vec![c(1), c(0)])
        );
    }
    // Marked by nothing, the thousand are taken for a suite of their one
    // test. They are no more green for it.
    for (day, only) in [((Some(F), None), "E"), ((None, Some(F)), "F")] {
        let a = history_with(100, 10, false, &a_thousand(day, None));
        assert_eq!(
            (picks(&a), a.tests().len(), a.green()),
            (vec![only], 1, 100)
        );
    }
    // The only history: a suite of the one test.
    let a = history_with(0, 0, false, &a_thousand((Some(F), None), None));
    assert_eq!(picks(&a), ["E"]);
    assert_eq!((a.rows(), a.green(), a.tests().len()), (1001, 0, 1));
    assert_eq!(cover_confidences(&a, &Wilson), [0.0]);
}

#[test]
fn a_thousand_stopped_runs_the_quick_test_never_reached_weigh_on_it() {
    // E fails alone in a thousand stopped runs. F failed beside it in the
    // two runs that had both, which is little to go on for so many: it may
    // well miss most of them, as they share its one unknown rate.
    let mut thousand = a_thousand((Some(F), None), None);
    thousand.splice(0..2, a_thousand(BOTH_FAIL, None).drain(..2));
    let a = history_with(100, 10, true, &thousand);
    let (f, both) = f_then_e(&a);
    println!("two shared failures, 999 stopped runs: F {f:.2}, F and E {both:.2}");
    let doubt = a.cover()[0].misses();
    assert_close(doubt.expected(), 999.0 / 2.0);
    assert!(f < 50.0);
    assert_close(both, 100.0 * Wilson.p_green(100, 0));
}

#[test]
fn one_more_run_missed_costs_at_most_the_first_one() {
    for (green, first) in [
        (1, None),
        (5, None),
        (100, Some("1.70")),
        (1000, Some("0.18")),
    ] {
        let cost = |rows| 100.0 * (Wilson.p_green(green, rows) - Wilson.p_green(green, rows + 1));
        for rows in 0..3000 {
            assert!(
                cost(rows) > 0.0 && cost(rows + 1) <= cost(rows),
                "{green} {rows}"
            );
        }
        if let Some(first) = first {
            assert_eq!(format!("{:.2}", cost(0)), first);
        }
    }
    // That is one more run missed with all else as it was. One in which F
    // passes beside a failing E also counts against F in the stopped runs.
    let both = vec![t("E", F, 1_000_000), t("F", F, 5)];
    let one_more = [both.clone(), both, vec![t("E", F, 1_000_000), t("F", P, 5)]];
    let score = |runs: &[Vec<TestCase>], stopped: usize| {
        let mut thousand: Vec<Vec<TestCase>> = runs.to_vec();
        thousand.extend(vec![vec![t("E", F, 1_000_000)]; stopped]);
        f_then_e(&history_with(100, 10, true, &thousand)).0
    };
    let cost = |stopped| score(&one_more[..2], stopped) - score(&one_more, stopped);
    println!(
        "one day F passed costs {:.2} with 1 stopped run, {:.2} with 20",
        cost(0),
        cost(19)
    );
    assert!(cost(19) > 1.70);
}
