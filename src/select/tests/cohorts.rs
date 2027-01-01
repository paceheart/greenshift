//! Tests that always fail together, and runs that stop partway through them.
//!
//! In the named cases E is slow, and F and G are fast, F the faster. All
//! three fail together while every run is whole. What F alone is worth once
//! a run stops after E fails depends on what the run saw of F and G, and on
//! how often E and F have been seen to fail together.

use std::collections::{BTreeMap, HashMap};

use super::*;
use crate::store::{StoredResult, StoredRun};

fn e(outcome: Outcome) -> TestCase {
    t("E", outcome, 1000)
}
fn f(outcome: Outcome) -> TestCase {
    t("F", outcome, 5)
}
fn g(outcome: Outcome) -> TestCase {
    t("G", outcome, 10)
}

/// `green` whole runs in which `names` pass, then the whole `runs`, then
/// the `stopped` ones.
fn history(green: usize, runs: &[Vec<TestCase>], stopped: &[Vec<TestCase>]) -> Store {
    let passing = |case: &TestCase| {
        TestCase::new(
            case.suite().clone(),
            case.name().clone(),
            P,
            case.duration_ms(),
        )
    };
    let suite: Vec<TestCase> = runs[0].iter().map(passing).collect();
    let mut store = store_of(&vec![suite; green]);
    for run in runs {
        record(&mut store, "ci", run);
    }
    for run in stopped {
        record_as(&mut store, "ci", true, run);
    }
    store
}

/// 100 green runs, two in which E and F both fail, and one that stopped
/// after E failed, having seen `day_3` besides.
fn a_hundred_green(day_3: &[TestCase]) -> Store {
    let both = vec![e(F), f(F)];
    history(100, &[both.clone(), both], &[with(vec![e(F)], day_3)])
}

/// Each pick of the cover with the Wilson confidence after it, to three
/// decimals.
fn scores(store: &Store) -> Vec<(String, String)> {
    let a = analysis(store, &[]).unwrap();
    let scores = cover_confidences(&a, &Wilson);
    picks(&a)
        .into_iter()
        .zip(scores)
        .map(|(name, score)| (name.to_string(), format!("{score:.3}")))
        .collect()
}

/// The tests `select --confidence N` makes rich, with no coverage asked for.
fn rich_at_confidence(store: &Store, n: f64) -> Vec<String> {
    let only_confidence = Thresholds {
        coverage: None,
        confidence: Some(n),
    };
    let (lines, unreached) = select(store, &[], &Wilson, only_confidence, 0).unwrap();
    assert_eq!(unreached, [], "{n}");
    rich(&lines).into_iter().map(String::from).collect()
}

/// What the picks after the first add to the confidence.
fn bought_after_the_first(store: &Store) -> f64 {
    let scores = cover_confidences(&analysis(store, &[]).unwrap(), &Wilson);
    scores.last().unwrap() - scores[0]
}

pub(super) fn assert_close(got: f64, want: f64) {
    assert!((got - want).abs() < 1e-9, "{got} is not {want}");
}

/// The chance that one more run is missed, when of `ran` runs in which both
/// tests ran `caught` were caught: the mean of Beta(ran - caught + 2,
/// caught).
fn miss(caught: f64, ran: f64) -> f64 {
    (ran - caught + 2.0) / (ran + 2.0)
}

#[test]
fn the_confidence_asked_for_decides_whether_the_slow_test_of_a_cohort_is_rich() {
    // F has failed both times it ran beside a failing E, so it misses the
    // run it was not in with a chance of 2 in 4.
    let store = a_hundred_green(&[]);
    assert_eq!(
        scores(&store),
        [("F".into(), "95.452".into()), ("E".into(), "96.301".into())]
    );
    assert_eq!(rich_at_confidence(&store, 95.0), ["F"]);
    assert_eq!(rich_at_confidence(&store, 96.0), ["F", "E"]);
    // With no threshold, rich leaves no doubt.
    assert_eq!(rich(&out(&store, 0)), ["F", "E"]);
}

#[test]
fn what_the_stopped_run_saw_of_the_quick_test_sets_its_score() {
    // Only F's result on day 3 changes.
    let passed = a_hundred_green(&[f(P)]);
    assert_eq!(scores(&passed)[0], ("F".into(), "94.603".into()));
    assert_eq!(rich_at_confidence(&passed, 95.0), ["F", "E"]);
    let unseen = a_hundred_green(&[]);
    assert_eq!(scores(&unseen)[0], ("F".into(), "95.452".into()));
    let failed = a_hundred_green(&[f(F)]);
    assert_eq!(scores(&failed), [("F".into(), "96.301".into())]);
    assert_eq!(rich_at_confidence(&failed, 96.0), ["F"]);
    // A skipped test was not seen.
    assert_eq!(scores(&a_hundred_green(&[f(S)])), scores(&unseen));
}

#[test]
fn a_slow_test_that_failed_when_the_run_stopped_before_its_cohort_is_not_rich() {
    // Day 1 runs A to G and day 2 adds H; E, F and G fail on both. Day 3
    // stops after E fails.
    let a_to_d = ["A", "B", "C", "D"].map(|name| t(name, P, 20)).to_vec();
    let day_1 = with(a_to_d.clone(), &[e(F), f(F), g(F)]);
    let day_2 = with(day_1.clone(), &[t("H", P, 20)]);
    let days = |day_3: &[TestCase]| {
        let runs = [day_1.clone(), day_2.clone()];
        history(100, &runs, &[with(a_to_d.clone(), day_3)])
    };
    let after_f = |store: &Store| {
        let a = analysis(store, &[]).unwrap();
        assert_eq!(picks(&a)[0], "F");
        cover_confidences(&a, &Wilson)[0]
    };
    let unseen = days(&[e(F)]);
    assert_eq!(rich_at_confidence(&unseen, 95.0), ["F"]);
    // The same day 3, but F and G ran and passed: E is needed.
    let passed = days(&[e(F), f(P), g(P)]);
    assert_eq!(rich_at_confidence(&passed, 95.0), ["F", "E"]);
    // G passed, and failed both times F did: F may well have passed too,
    // with a chance of 2 in 4, on top of the 2 in 4 that E says.
    let g_passed = days(&[e(F), g(P)]);
    let c = |rows| 100.0 * Wilson.p_green(100, rows);
    assert_close(after_f(&g_passed), 0.25 * c(0) + 0.75 * c(1));
    assert!(after_f(&passed) < after_f(&g_passed));
    assert!(after_f(&g_passed) < after_f(&unseen));
    // G failed as E did: that says no more of F than E alone does.
    assert_close(after_f(&days(&[e(F), g(F)])), after_f(&unseen));
}

#[test]
fn one_odd_day_does_not_undo_what_a_passing_test_says() {
    // U has failed with F in all but `odd` of 300 whole runs, in which E
    // fails too. In the stopped run E fails and U passes, so F would
    // probably have passed.
    let score = |odd: usize| {
        let day = |u: Outcome| vec![e(F), f(F), t("U", u, 2000)];
        let mut runs = vec![day(F); 300 - odd];
        runs.extend(vec![day(P); odd]);
        let store = history(100, &runs, &[vec![e(F), t("U", P, 2000)]]);
        let a = analysis(&store, &[]).unwrap();
        assert_eq!(picks(&a), ["F", "E"]);
        cover_confidences(&a, &Wilson)[0]
    };
    let missed = 100.0 * Wilson.p_green(100, 1);
    assert!(score(0) - missed < 0.03);
    assert!(score(1) - score(0) < 0.01);
    assert!(score(1) > score(0));
}

#[test]
fn with_no_green_run_the_confidence_is_zero_and_every_pick_is_rich() {
    let both = vec![e(F), f(F)];
    let store = history(0, &[both.clone(), both], &[vec![e(F)]]);
    assert_eq!(
        scores(&store),
        [("F".into(), "0.000".into()), ("E".into(), "0.000".into())]
    );
    let (lines, unreached) = select(&store, &[], &Wilson, confidence(1.0), 0).unwrap();
    assert_eq!(rich(&lines), ["F", "E"]);
    assert_eq!(unreached, [Unreached::new(Measure::Confidence, 1.0, 0.0)]);
}

#[test]
fn more_shared_failures_lower_what_the_slow_test_buys() {
    let both = vec![e(F), f(F)];
    let after = |shared: usize| {
        let store = history(100, &vec![both.clone(); shared], &[vec![e(F)]]);
        assert_eq!(picks(&analysis(&store, &[]).unwrap()), ["F", "E"]);
        bought_after_the_first(&store)
    };
    assert!(after(1) > after(2) && after(2) > after(3) && after(3) > after(10));
    assert!(after(10) > 0.0);
}

#[test]
fn a_failure_the_quick_test_passed_beside_raises_what_the_slow_one_buys() {
    let both = vec![e(F), f(F)];
    let runs = [both.clone(), both, vec![e(F), f(P)]];
    let alone = history(100, &runs[..2], &[vec![e(F)]]);
    let missed = history(100, &runs, &[vec![e(F)]]);
    assert!(bought_after_the_first(&missed) > bought_after_the_first(&alone));
    // Beyond the run F is known to miss, it is trusted less in the stopped
    // one: it failed in 2 of 3.
    let c = |rows| 100.0 * Wilson.p_green(100, rows);
    let p = miss(2.0, 3.0);
    let a = analysis(&missed, &[]).unwrap();
    assert_close(
        cover_confidences(&a, &Wilson)[0],
        (1.0 - p) * c(1) + p * c(2),
    );
}

#[test]
fn a_failure_probably_caught_already_counts_for_less_in_the_order() {
    // After F, E is left with three stopped runs, each missed with 2
    // chances in 4, and Q with one whole run, missed for certain. E takes
    // twice as long as Q: by the runs it would be first, by the 1.5 that it
    // is expected to add it is last.
    let slow = |outcome| t("E", outcome, 40);
    let day = |e_: Outcome, q: Outcome| vec![slow(e_), f(e_), t("Q", q, 20)];
    let runs = [day(F, P), day(F, P), day(P, F)];
    let store = history(100, &runs, &vec![vec![slow(F)]; 3]);
    assert_eq!(picks(&analysis(&store, &[]).unwrap()), ["F", "Q", "E"]);
}

/// Run 1 finished: A and B fail, C passes. Run 2 stopped: A never ran, and
/// `stopped` failed.
fn a_stranger_in_the_run(ms: [i64; 3], stopped: &[&str]) -> Store {
    let [a, b, c] = ms;
    let run_1 = vec![t("A", F, a), t("B", F, b), t("C", P, c)];
    let run_2: Vec<TestCase> = [("B", b), ("C", c)]
        .iter()
        .filter(|(name, _)| stopped.contains(name))
        .map(|&(name, ms)| t(name, F, ms))
        .collect();
    history(100, &[run_1], &[run_2])
}

#[test]
fn a_test_never_seen_to_fail_beside_another_does_not_stand_in_for_it() {
    let c = |rows| 100.0 * Wilson.p_green(100, rows);
    let scored = |store: &Store| {
        let a = analysis(store, &[]).unwrap();
        (
            cover_confidences(&a, &Wilson),
            picks(&a).join(" "),
            a.cover()[0].misses().certain(),
        )
    };
    // Run 1 does not show that A fails when C does: C passed in it. The
    // stopped run is the only time C failed, and A was not there. No run
    // has both, so A misses it for certain.
    let (got, picked, certain) = scored(&a_stranger_in_the_run([2, 60, 60], &["C"]));
    assert_eq!((&picked[..], certain), ("A C", 1));
    assert_close(got[0], c(1));
    // The same when A ran beside a failing C, and passed.
    let day = |a: Outcome, c: Outcome| vec![t("A", a, 2), t("C", c, 60)];
    let store = history(100, &[day(F, P), day(P, F)], &[vec![t("C", F, 60)]]);
    let (got, picked, certain) = scored(&store);
    assert_eq!((&picked[..], certain), ("A C", 2));
    assert_close(got[0], c(2));
    // B failing beside C gives A its chance for B, halved by C.
    let (got, picked, _) = scored(&a_stranger_in_the_run([2, 60, 60], &["B", "C"]));
    assert_eq!(picked, "A B");
    let chance = (1.0 / 3.0 + 0.0) / 2.0;
    assert_close(got[0], chance * c(0) + (1.0 - chance) * c(1));
}

#[test]
fn a_pick_that_failed_in_every_run_leaves_no_doubt() {
    // The same history with B the quickest: it was seen to fail in both
    // runs, so neither A nor C is needed.
    let a = analysis(&a_stranger_in_the_run([60, 2, 60], &["B", "C"]), &[]).unwrap();
    assert_eq!(picks(&a), ["B"]);
    assert_eq!(
        (a.cover()[0].rows_left(), cover_coverages(&a)),
        (0, vec![100.0])
    );
}

#[test]
fn two_stopped_runs_share_what_is_not_known_of_the_quick_test() {
    // F missed neither of the two runs it was in. If it would miss one of
    // the two stopped ones it is likelier to miss the other: it misses 0,
    // 1 and 2 of them with chances 3, 4 and 3 in 10.
    let both = vec![e(F), f(F)];
    let store = history(5, &[both.clone(), both], &[vec![e(F)], vec![e(F)]]);
    let a = analysis(&store, &[]).unwrap();
    let got = cover_confidences(&a, &Wilson)[0];
    let c = |rows| 100.0 * Wilson.p_green(5, rows);
    let weights = a.cover()[0].misses().weights();
    assert_eq!(weights.len(), 3);
    for (got, want) in weights.iter().zip([0.3, 0.4, 0.3]) {
        assert_close(*got, want);
    }
    assert_close(got, 0.3 * c(0) + 0.4 * c(1) + 0.3 * c(2));
    // Not as if each were missed on its own account, with 2 chances in 4.
    let apart = (c(0) + 2.0 * c(1) + c(2)) / 4.0;
    assert!((got - apart).abs() > 0.1, "{got} {apart}");
    // Nor the confidence after the one run missed on average.
    assert!((got - c(1)).abs() > 0.1, "{got} {}", c(1));
    // The coverage is the average.
    assert_close(cover_coverages(&a)[0], 100.0 * (4.0 - 1.0) / 4.0);
}

#[test]
fn a_run_with_two_failures_takes_the_best_pick_by_its_mean_chance() {
    // E and F fail together twice, X and Y once. A run stops after E and X
    // fail. F has 2 chances in 4 beside E and none beside X, which is 1 in
    // 4 for the run. Y has none beside E and 1 in 3 beside X: 1 in 6.
    let day = |e_: Outcome, x: Outcome| vec![e(e_), f(e_), t("X", x, 1000), t("Y", x, 50)];
    let runs = [day(F, P), day(F, P), day(P, F)];
    let store = history(100, &runs, &[vec![e(F), t("X", F, 1000)]]);
    let a = analysis(&store, &[]).unwrap();
    assert_eq!(picks(&a)[..2], ["F", "Y"]);
    let c = |rows| 100.0 * Wilson.p_green(100, rows);
    let got = cover_confidences(&a, &Wilson);
    // F misses the day Y and X fail.
    assert_close(got[0], 0.25 * c(1) + 0.75 * c(2));
    // With Y that is caught, and F is still the better for the stopped run.
    assert_close(got[1], 0.25 * c(0) + 0.75 * c(1));
    assert_eq!(picks(&a).len(), 3);
}

#[test]
fn a_whole_run_without_the_quick_test_is_missed_for_certain() {
    // Day 3 is a whole run of a suite without F. While F is gone E is the
    // only test that catches anything.
    let suite = |more: &[TestCase]| with(fillers(30), more);
    let day = suite(&[e(F), f(F)]);
    let mut store = store_of(&[day.clone(), day]);
    record(&mut store, "ci", &suite(&[e(F)]));
    assert_eq!(picks(&analysis(&store, &[]).unwrap()), ["E"]);
    // With F back on day 4, day 3 still was a whole run, in which nothing
    // was left to run: F could not have caught it.
    record(&mut store, "ci", &suite(&[e(P), f(P)]));
    let a = analysis(&store, &[]).unwrap();
    assert_eq!(picks(&a), ["F", "E"]);
    assert_close(cover_coverages(&a)[0], 100.0 * 2.0 / 3.0);
}

/// One test's outcome in one run, or `None` when the run did not reach it.
pub(super) type Seen = Option<Outcome>;

/// A history of runs of the tests `t0`, `t1`..., which take `ms`. Each run
/// is whether it is unfinished and what it saw of each test.
pub(super) fn history_of(ms: &[i64], runs: &[(bool, Vec<Seen>)]) -> History {
    let stored = runs
        .iter()
        .zip(1..)
        .map(|((partial, seen), id)| {
            let results = seen
                .iter()
                .zip(ms)
                .zip(0..)
                .filter_map(|((seen, &ms), test)| {
                    seen.map(|outcome| StoredResult::new(test, outcome, Some(ms)))
                })
                .collect();
            StoredRun::new(id, "ci".into(), *partial, results)
        })
        .collect();
    let tests: HashMap<i64, (Tainted, Tainted)> = (0..ms.len())
        .map(|i| (i as i64, (Tainted::raw("s"), Tainted::raw(format!("t{i}")))))
        .collect();
    History::new(stored, tests)
}

#[test]
fn a_hundred_runs_that_stop_at_mostly_different_failures_make_each_test_rich() {
    // 1,000 whole green runs, then 100 runs that stop at their one
    // failure: 90 different tests, the first 10 of them twice. Each fails
    // alone, so nothing stands in for any of them.
    let mut runs = vec![(false, vec![Some(P); 120]); 1000];
    runs.extend((0..100).map(|run| {
        let stops_at = run % 90;
        let seen = (0..120)
            .map(|test| match test.cmp(&stops_at) {
                Ordering::Less => Some(P),
                Ordering::Equal => Some(F),
                Ordering::Greater => None,
            })
            .collect();
        (true, seen)
    }));
    let history = history_of(&[10; 120], &runs);
    let a = analyse(&history).unwrap();
    assert_eq!((a.rows(), a.green(), a.cover().len()), (100, 1000, 90));
}

/// The next number of a fixed sequence, below `limit`.
pub(super) fn draw(state: &mut u64, limit: usize) -> usize {
    *state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    ((*state >> 33) % limit as u64) as usize
}

fn shuffled(state: &mut u64, n: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..n).collect();
    for i in (1..n).rev() {
        order.swap(i, draw(state, i + 1));
    }
    order
}

/// Whole runs of a suite in cohorts, and the same runs with some cut short.
#[derive(Debug)]
struct Cut {
    ms: Vec<i64>,
    /// The cohort of each test; a test in none always passes.
    cohort: Vec<Option<usize>>,
    whole: Vec<(bool, Vec<Seen>)>,
    cut: Vec<(bool, Vec<Seen>)>,
}

/// Whether a run failed a test while another of its cohort was cut off.
fn stranded(cohort: &[Option<usize>], seen: &[Seen]) -> bool {
    (0..seen.len()).any(|test| {
        seen[test] == Some(F)
            && (0..seen.len()).any(|other| seen[other].is_none() && cohort[other] == cohort[test])
    })
}

impl Cut {
    /// Draw a case that meets these conditions, which the property needs:
    ///
    /// - The tests of a cohort all fail or all pass, and at most one cohort
    ///   fails in a run. Were F to pass beside a failing E in a run cut
    ///   before F, the cut would hide that F misses the run, and leave less
    ///   doubt than there was.
    /// - A run that fails is cut after its first failure. Cut before it, it
    ///   would no longer say that anything was missed.
    /// - Each cohort that fails does so in a whole run too, where its tests
    ///   are seen to fail together, or nothing could stand in.
    /// - Every whole run, the newest run among them, has every test.
    fn draw(state: &mut u64, size: usize) -> Cut {
        let cohorts = 1 + draw(state, size.div_ceil(3));
        let mut cohort = Vec::new();
        for c in 0..cohorts {
            cohort.extend(vec![Some(c); 2 + draw(state, size.div_ceil(2))]);
        }
        cohort.extend(vec![None; draw(state, size)]);
        let tests = cohort.len();

        // Which cohort each run fails, and where it is cut. Run 0 is whole
        // and run 1 cut, both failing cohort 0; the last run is whole.
        let runs = 3 + draw(state, size);
        let mut failing: Vec<usize> = (0..runs).map(|_| draw(state, cohorts + 1)).collect();
        failing[..2].fill(0);
        let orders: Vec<Vec<usize>> = (0..runs).map(|_| shuffled(state, tests)).collect();
        let fails = |run: usize| -> Vec<usize> {
            (0..tests)
                .filter(|&at| cohort[orders[run][at]] == Some(failing[run]))
                .collect()
        };
        let mut stops: Vec<Option<usize>> = Vec::new();
        for run in 0..runs {
            let from = fails(run).first().map_or(0, |&first| first + 1);
            let cut = draw(state, 2) == 0 && from < tests;
            stops.push(cut.then(|| from + draw(state, tests - from)));
        }
        (stops[0], stops[runs - 1]) = (None, None);
        // Run 1 stops after its first failure and before its last.
        let of_1 = fails(1);
        let (first, last) = (of_1[0], of_1[of_1.len() - 1]);
        stops[1] = Some(first + 1 + draw(state, last - first));
        for c in 0..cohorts {
            let of_c: Vec<usize> = (0..runs).filter(|&run| failing[run] == c).collect();
            if !of_c.is_empty() && of_c.iter().all(|&run| stops[run].is_some()) {
                stops[of_c[0]] = None;
            }
        }

        let ms = (0..tests).map(|_| 1 + draw(state, 9) as i64).collect();
        let seen = |run: usize, stop: usize| {
            let mut seen = vec![None; tests];
            for &test in &orders[run][..stop] {
                let failed = cohort[test] == Some(failing[run]);
                seen[test] = Some(if failed { F } else { P });
            }
            seen
        };
        let whole = (0..runs).map(|run| (false, seen(run, tests))).collect();
        // A run cut too short to be full need not be marked partial.
        let cut = (0..runs)
            .map(|run| match stops[run] {
                Some(stop) => {
                    let short = stop * 10 < tests * 9;
                    (!short || draw(state, 2) == 0, seen(run, stop))
                }
                None => (false, seen(run, tests)),
            })
            .collect();
        Cut {
            ms,
            cohort,
            whole,
            cut,
        }
    }
}

#[test]
fn cutting_runs_short_leaves_the_same_picks_no_less_doubt_and_little_more() {
    let mut state = 20_270_101;
    let (mut cases, mut reached, mut doubted) = (0, 0, 0);
    for size in 1..=6 {
        for _ in 0..1000 {
            let case = Cut::draw(&mut state, size);
            cases += 1;
            reached += usize::from(
                case.cut
                    .iter()
                    .any(|(_, seen)| stranded(&case.cohort, seen)),
            );
            let a = analyse(&history_of(&case.ms, &case.cut)).unwrap();
            let picked: Vec<usize> = picks(&a).iter().map(|t| t[1..].parse().unwrap()).collect();
            let (confidences, coverages) = (cover_confidences(&a, &Wilson), cover_coverages(&a));
            // What the same picks are worth with every run whole: all is
            // known, so it is counted from the definition.
            let fails = |seen: &[Seen], tests: &[usize]| tests.iter().any(|&x| seen[x] == Some(F));
            let all: Vec<usize> = (0..case.ms.len()).collect();
            let red: Vec<usize> = (0..case.whole.len())
                .filter(|&run| fails(&case.whole[run].1, &all))
                .collect();
            let green = (case.whole.len() - red.len()) as u64;
            for n in 1..=picked.len() {
                let picked = &picked[..n];
                let missed = |runs: &[(bool, Vec<Seen>)]| {
                    red.iter()
                        .filter(|&&run| !fails(&runs[run].1, picked))
                        .count()
                };
                let whole = missed(&case.whole);
                let confidence = 100.0 * Wilson.p_green(green, whole as u64);
                let expected = red.len() as f64 * (1.0 - coverages[n - 1] / 100.0);
                assert!(confidences[n - 1] <= confidence + 1e-9, "{n} {case:#?}");
                assert!(expected >= whole as f64 - 1e-9, "{n} {case:#?}");
                // A run is missed for certain only if it would be whole. A
                // test that failed beside another once, and never passed
                // beside it, leaves it 2 chances in 3 at the most.
                let doubtful = missed(&case.cut) - whole;
                let most = whole as f64 + 2.0 * doubtful as f64 / 3.0;
                assert!(expected <= most + 1e-9, "{n} {expected} {most} {case:#?}");
                doubted += doubtful;
            }
        }
    }
    println!("{reached} of {cases} cases have a failing test whose cohort was cut off; {doubted} doubtful runs after a pick");
    assert_eq!(reached, cases);
    assert!(doubted > 0);
}

#[test]
fn the_doubt_is_as_defined_whatever_the_outcomes() {
    // Any outcomes at all, in runs of every kind, against the definition
    // worked out from the outcomes.
    let mut state = 20_270_102;
    let (mut doubtful, mut shared, mut alone, mut against) = (0, 0, 0, 0);
    for _ in 0..10_000 {
        let tests = 2 + draw(&mut state, 4);
        let mut runs: Vec<(bool, Vec<Seen>)> = (0..1 + draw(&mut state, 7))
            .map(|_| {
                let partial = draw(&mut state, 3) > 0;
                let seen = (0..tests)
                    .map(|_| [Some(P), Some(F), Some(F), Some(S), None][draw(&mut state, 5)])
                    .map(|seen| if partial { seen } else { seen.or(Some(P)) })
                    .collect();
                (partial, seen)
            })
            .collect();
        runs.push((false, vec![Some(P); tests]));
        let ms: Vec<i64> = (0..tests).map(|_| 1 + draw(&mut state, 9) as i64).collect();
        let a = analyse(&history_of(&ms, &runs)).unwrap();
        let picked: Vec<usize> = picks(&a).iter().map(|t| t[1..].parse().unwrap()).collect();
        let confidences = cover_confidences(&a, &Smoothed);

        // (k, n): of the n runs in which y failed and x ran, x failed in k.
        let beside = |x: usize, y: usize| {
            let ran = runs.iter().filter(|(_, seen)| seen[y] == Some(F));
            let ran = ran.filter(|(_, seen)| matches!(seen[x], Some(P | F)));
            let caught = ran.clone().filter(|(_, seen)| seen[x] == Some(F)).count();
            (caught as f64, ran.count() as f64)
        };
        let q = |x: usize, y: usize| {
            let (caught, ran) = beside(x, y);
            caught / (ran + 2.0)
        };
        for n in 1..=picked.len() {
            let mut certain = 0;
            // The stands of the runs that share a rate, by (x, e), and the
            // chances of those on their own.
            let mut groups: BTreeMap<(usize, usize), Vec<f64>> = BTreeMap::new();
            let mut own = Vec::new();
            for (partial, seen) in &runs {
                let having = |outcome| (0..tests).filter(move |&y| seen[y] == Some(outcome));
                let failing: Vec<usize> = having(F).collect();
                if failing.is_empty() || picked[..n].iter().any(|x| failing.contains(x)) {
                    continue;
                }
                // The chance and stand of the best pick, the first test of
                // equals.
                let mut best = (0.0, 0.0, None);
                for (x, outcome) in seen.iter().enumerate() {
                    let reached = matches!(outcome, Some(P | F));
                    if !picked[..n].contains(&x) || !partial || reached {
                        continue;
                    }
                    let mean = failing.iter().map(|&y| q(x, y)).sum::<f64>() / failing.len() as f64;
                    let stands = 1.0 - having(P).map(|u| q(u, x)).fold(0.0, f64::max);
                    against += usize::from(mean > 0.0 && stands < 1.0);
                    if mean * stands > best.0 + 1e-12 {
                        best = (mean * stands, stands, Some(x));
                    }
                }
                match (best, &failing[..]) {
                    ((_, _, None), _) => certain += 1,
                    ((_, stands, Some(x)), &[y]) => groups.entry((x, y)).or_default().push(stands),
                    ((chance, _, _), _) => own.push(chance),
                }
            }
            doubtful += own.len() + groups.values().map(Vec::len).sum::<usize>();
            alone += own.len();
            shared += groups.values().filter(|stands| stands.len() > 1).count();
            // Every way the doubtful runs can go, run by run, as (chance,
            // runs missed).
            let mut ways = vec![(1.0, certain)];
            let and = |ways: &[(f64, u64)], more: &[(f64, u64)]| -> Vec<(f64, u64)> {
                ways.iter()
                    .flat_map(|&(p, r)| more.iter().map(move |&(q, m)| (p * q, r + m)))
                    .collect()
            };
            for chance in own {
                ways = and(&ways, &[(chance, 0), (1.0 - chance, 1)]);
            }
            for ((x, y), stands) in groups {
                // (chance, missed, seen to fail, seen to run): a run in
                // which x is ruled out says nothing of its rate.
                let (caught, ran) = beside(x, y);
                let mut of_group = vec![(1.0, 0, caught, ran)];
                for stands in stands {
                    of_group = of_group
                        .iter()
                        .flat_map(|&(p, missed, caught, ran)| {
                            let miss = miss(caught, ran);
                            [
                                (p * (1.0 - stands), missed + 1, caught, ran),
                                (p * stands * miss, missed + 1, caught, ran + 1.0),
                                (p * stands * (1.0 - miss), missed, caught + 1.0, ran + 1.0),
                            ]
                        })
                        .collect();
                }
                let more: Vec<(f64, u64)> = of_group.iter().map(|w| (w.0, w.1)).collect();
                ways = and(&ways, &more);
            }
            let want: f64 = ways
                .iter()
                .map(|&(p, r)| p * Smoothed.p_green(a.green(), r))
                .sum();
            assert_close(confidences[n - 1], 100.0 * want);
        }
    }
    println!("{doubtful} doubtful runs, {alone} of them on their own, {shared} groups of more than one; {against} stand-ins a passing test speaks against");
    assert!(shared > 0 && alone > 0 && against > 0);
}

#[test]
fn an_unfinished_run_that_reached_every_test_that_ever_failed_counts_as_a_full_one() {
    // Whether a run is finished matters only for the tests it did not run. Of
    // 12 tests the last never fails, and one run with a failure leaves it
    // out: marked partial or not, it says the same of every test.
    let mut state = 20_270_103;
    for _ in 0..2000 {
        let any = |state: &mut u64| {
            let mut seen: Vec<Seen> = (0..11)
                .map(|_| Some([P, P, F, S][draw(state, 4)]))
                .collect();
            seen.push(Some(P));
            seen
        };
        let mut runs: Vec<(bool, Vec<Seen>)> = (0..2 + draw(&mut state, 4))
            .map(|_| (false, any(&mut state)))
            .collect();
        let at = 1 + draw(&mut state, runs.len() - 1);
        // A skipped test was not reached either, so none is skipped there.
        for seen in &mut runs[at].1 {
            if *seen == Some(S) {
                *seen = Some(P);
            }
        }
        runs[at].1[draw(&mut state, 11)] = Some(F);
        runs[at].1[11] = None;
        runs.push((false, vec![Some(P); 12]));
        let ms: Vec<i64> = (0..12).map(|_| 1 + draw(&mut state, 9) as i64).collect();
        let finished = analyse(&history_of(&ms, &runs)).unwrap();
        runs[at].0 = true;
        let unfinished = analyse(&history_of(&ms, &runs)).unwrap();
        assert_eq!(unfinished, finished, "run {at} of {runs:#?}");
    }
}
