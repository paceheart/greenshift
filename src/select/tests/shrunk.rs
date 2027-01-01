//! A suite that shrank for good, with no listing to say so: what
//! [`SHORT_RUNS`] short runs in a row change, and what they never do.

use super::cohorts::draw;
use super::*;

/// `n` runs of `cases` each.
fn times(n: usize, cases: &[TestCase]) -> Vec<Vec<TestCase>> {
    vec![cases.to_vec(); n]
}

fn abc() -> Vec<TestCase> {
    vec![t("a", P, 10), t("b", P, 20), t("c", P, 30)]
}

fn ab() -> Vec<TestCase> {
    abc()[..2].to_vec()
}

/// How many tests are in the suite, and how many runs are green.
fn suite_and_green(store: &Store) -> (usize, u64) {
    let a = analysis(store, &[]).unwrap();
    (a.tests().len(), a.green())
}

#[test]
fn ten_short_runs_in_a_row_are_the_suite_and_nine_are_not() {
    let mut store = store_of(&times(3, &fillers(20)));
    for _ in 0..9 {
        record(&mut store, "ci", &fillers(15));
        assert_eq!(suite_and_green(&store), (20, 3));
    }
    record(&mut store, "ci", &fillers(15));
    assert_eq!(suite_and_green(&store), (15, 3));
}

#[test]
fn a_partial_a_full_or_an_empty_run_ends_the_row() {
    for (partial, between, green) in [
        (true, fillers(15), 3),
        (false, fillers(20), 4),
        (false, vec![], 3),
    ] {
        let mut store = store_of(&times(3, &fillers(20)));
        for _ in 0..9 {
            record(&mut store, "ci", &fillers(15));
        }
        record_as(&mut store, "ci", partial, &between);
        for _ in 0..9 {
            record(&mut store, "ci", &fillers(15));
        }
        assert_eq!(suite_and_green(&store), (20, green));
        record(&mut store, "ci", &fillers(15));
        assert_eq!(suite_and_green(&store), (15, green));
    }
}

#[test]
fn ten_empty_runs_do_not_make_an_empty_suite() {
    let mut store = store_of(&times(3, &fillers(20)));
    for _ in 0..12 {
        record(&mut store, "ci", &[]);
    }
    assert_eq!(suite_and_green(&store), (20, 3));
}

#[test]
fn a_run_cut_short_last_of_the_ten_is_not_the_suite() {
    let mut store = store_of(&times(3, &fillers(20)));
    for _ in 0..9 {
        record(&mut store, "ci", &fillers(15));
    }
    record(&mut store, "ci", &fillers(2));
    assert_eq!(suite_and_green(&store), (15, 3));
    // Nor is one just after them.
    record(&mut store, "ci", &fillers(2));
    assert_eq!(suite_and_green(&store), (15, 3));
}

#[test]
fn deleting_a_test_and_hanging_in_it_give_the_same_answer_and_no_green() {
    // c is deleted; or c hangs every night, and the run is stopped before it
    // reports. Either way the report is [a, b].
    let (deleted, hung) = (ab(), ab());
    let after = |report: Vec<TestCase>| {
        let mut runs = times(5, &abc());
        runs.extend(times(10, &report));
        analysis(&store_of(&runs), &[]).unwrap()
    };
    let a = after(deleted);
    assert_eq!(a, after(hung));
    assert_eq!((a.tests().len(), a.green()), (2, 5));
}

#[test]
fn a_smaller_suite_makes_no_red_run_green() {
    // c alone failed in two of five full runs, and then left the reports.
    let mut c_failed = abc();
    c_failed[2] = t("c", F, 30);
    let mut runs = times(3, &abc());
    runs.extend(times(2, &c_failed));
    let before = analysis(&store_of(&runs), &[]).unwrap();
    assert_eq!((before.rows(), before.green()), (2, 3));
    runs.extend(times(10, &ab()));
    let after = analysis(&store_of(&runs), &[]).unwrap();
    assert_eq!(after.tests().len(), 2);
    assert_eq!((after.rows(), after.green()), (0, 3));
}

#[test]
fn run_11_is_not_green_before_or_after_a_reload() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("history.sqlite");
    let mut store = Store::open(&db).unwrap();
    for cases in [times(5, &abc()), times(10, &ab())].concat() {
        record(&mut store, "ci", &cases);
    }
    assert_eq!(suite_and_green(&store), (2, 5));
    // It is as large as the suite is now taken to be.
    record(&mut store, "ci", &ab());
    let held = analysis(&store, &[]).unwrap();
    assert_eq!((held.tests().len(), held.green()), (2, 5));
    assert_eq!(passed_and_failed(&held, "a"), (16, 0));
    drop(store);
    let reloaded = Store::open_read_only(&db).unwrap().unwrap();
    assert_eq!(analysis(&reloaded, &[]), Some(held));
}

#[test]
fn the_green_bar_stays_where_it_was_and_runs_over_it_still_count() {
    let mut runs = times(3, &fillers(20));
    runs.extend(times(12, &fillers(15)));
    assert_eq!(suite_and_green(&store_of(&runs)), (15, 3));
    // 17 is under 90% of 20, though well over the 15 of the runs before it.
    runs.push(fillers(17));
    assert_eq!(suite_and_green(&store_of(&runs)), (17, 3));
    runs.push(fillers(18));
    assert_eq!(suite_and_green(&store_of(&runs)), (18, 4));
    runs.push(fillers(20));
    assert_eq!(suite_and_green(&store_of(&runs)), (20, 5));
}

#[test]
fn a_suite_can_shrink_for_good_twice() {
    let mut runs = times(3, &fillers(20));
    runs.extend(times(10, &fillers(15)));
    runs.extend(times(9, &fillers(8)));
    assert_eq!(suite_and_green(&store_of(&runs)), (15, 3));
    runs.push(fillers(8));
    assert_eq!(suite_and_green(&store_of(&runs)), (8, 3));
}

#[test]
fn a_failure_in_the_smaller_suite_is_a_row_and_a_pick() {
    let mut runs = times(3, &fillers(20));
    runs.extend(times(10, &with(fillers(14), &[t("since", P, 10)])));
    runs.push(with(fillers(14), &[t("since", F, 10)]));
    let a = analysis(&store_of(&runs), &[]).unwrap();
    assert_eq!(picks(&a), ["since"]);
    assert_eq!((a.tests().len(), a.rows(), a.green()), (15, 1, 3));
}

/// Which runs are full by the 90% rule alone.
fn full_by_the_rule(runs: &[StoredRun]) -> Vec<bool> {
    let mut counts: Vec<usize> = Vec::new();
    runs.iter()
        .map(|run| {
            let count = run.results().len();
            let largest = counts.iter().rev().take(3).max();
            let full = !run.partial() && largest.is_none_or(|&most| count * 10 >= most * 9);
            if full {
                counts.push(count);
            }
            full
        })
        .collect()
}

#[test]
fn without_ten_short_runs_in_a_row_the_newest_full_run_is_the_suite() {
    let mut state = 37;
    let (mut with_ten, mut without_ten) = (0, 0);
    for _ in 0..400 {
        // Mostly whole runs or mostly short ones, and a few partial.
        let short = [2, 9][draw(&mut state, 2)];
        let mut store = Store::open_in_memory().unwrap();
        for _ in 0..30 {
            let size = if draw(&mut state, 10) < short {
                draw(&mut state, 18)
            } else {
                18 + draw(&mut state, 3)
            };
            record_as(&mut store, "ci", draw(&mut state, 40) == 0, &fillers(size));
        }
        let history = store.history(&[]).unwrap();
        let rule = full_by_the_rule(history.runs());
        let Some(sizes) = sizes(history.runs()) else {
            assert!(!rule.contains(&true));
            continue;
        };
        // The bar for a full run is the rule's, whatever the suite is.
        assert_eq!(sizes.full, rule);
        let newest = rule.iter().rposition(|&full| full).unwrap();
        assert_eq!(sizes.newest_full, newest);
        assert!(sizes.suite >= newest);
        let in_a_row = history.runs()[newest + 1..]
            .split(|run| run.partial() || run.results().is_empty())
            .map(<[_]>::len)
            .max()
            .unwrap();
        if in_a_row < SHORT_RUNS {
            assert_eq!(sizes.suite, newest);
            without_ten += 1;
        } else {
            assert!(sizes.suite > newest);
            with_ten += 1;
        }
    }
    assert!(
        with_ten > 20 && without_ten > 20,
        "{with_ten}, {without_ten}"
    );
}

#[test]
fn a_listing_given_now_makes_no_earlier_run_green() {
    // Every run since the reset holds every test listed now.
    let mut runs = times(5, &abc());
    runs.extend(times(12, &ab()));
    let store = store_of(&runs);
    let history = store.history(&[]).unwrap();
    let listed: Vec<(Tainted, Tainted)> = ab()
        .iter()
        .map(|case| (case.suite().clone(), case.name().clone()))
        .collect();
    let a = analyse_listed(&history, &listed, among(&["a", "b"])).unwrap();
    assert_eq!((a.tests().len(), a.green()), (2, 5));
    assert_eq!(a.suite_under(), Some(3));
}

#[test]
fn a_run_that_failed_is_never_green_whatever_the_suite_becomes() {
    // c alone fails in the first run, and the newest full run has no c. The
    // ten short runs bring c back into the suite, the next drops it again,
    // and the last brings it back.
    let day = |names: &[&str]| -> Vec<TestCase> { names.iter().map(|n| t(n, P, 10)).collect() };
    let mut c_failed = day(&["a", "b", "c"]);
    c_failed[2] = t("c", F, 10);
    let mut runs = vec![c_failed, day(&["a", "b", "d"])];
    assert_eq!(analysis(&store_of(&runs), &[]).unwrap().green(), 1);
    runs.extend(times(10, &day(&["a", "c"])));
    for next in [&["a", "b"], &["a", "c"]] {
        assert_eq!(analysis(&store_of(&runs), &[]).unwrap().green(), 1);
        runs.push(day(next));
    }
    assert_eq!(analysis(&store_of(&runs), &[]).unwrap().green(), 1);
}
