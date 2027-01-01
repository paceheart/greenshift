//! The suite taken from a listing of the tests that can run now.

use super::*;

/// Suite and name of each of `cases`: a listing that holds exactly them.
fn listing_of(cases: &[TestCase]) -> Vec<(Tainted, Tainted)> {
    cases
        .iter()
        .map(|case| (case.suite().clone(), case.name().clone()))
        .collect()
}

/// The analysis of every run in `store` with exactly `listed` listed.
fn analysis_of(store: &Store, listed: &[(Tainted, Tainted)]) -> Option<Analysis> {
    let history = store.history(&[]).unwrap();
    analyse_listed(&history, listed, |suite, name| {
        listed.iter().any(|(s, n)| s == suite && n == name)
    })
}

/// The lines for `analysis`, its whole cover rich.
fn lines_of(analysis: &Analysis, min_runs: u64) -> Vec<String> {
    lines(analysis, &Wilson, analysis.cover().len(), min_runs)
        .iter()
        .map(Line::to_string)
        .collect()
}

#[test]
fn a_suite_that_drops_from_20_to_15_is_the_15_listed_but_no_later_run_is_green() {
    // 15 of 20 is under 90%, so no later run is full.
    let mut store = store_of(&vec![fillers(20); 3]);
    for _ in 0..4 {
        record(&mut store, "ci", &fillers(15));
    }
    let a = analysis_of(&store, &listing_of(&fillers(15))).unwrap();
    assert_eq!((a.tests().len(), a.green()), (15, 3));

    // The same, with one of the 15 written since the suite shrank.
    let now = with(fillers(14), &[t("written_since", P, 10)]);
    let mut store = store_of(&vec![fillers(20); 3]);
    for _ in 0..4 {
        record(&mut store, "ci", &now);
    }
    let a = analysis_of(&store, &listing_of(&now)).unwrap();
    assert_eq!((a.tests().len(), a.green()), (15, 3));
    assert_eq!(passed_and_failed(&a, "written_since"), (4, 0));
}

#[test]
fn a_listed_test_never_reported_is_new_and_not_passing() {
    let store = store_of(&[vec![t("a", P, 10), t("b", P, 30)]]);
    let listed = listing_of(&[t("a", P, 0), t("b", P, 0), t("first_day", P, 0)]);
    let a = analysis_of(&store, &listed).unwrap();
    assert_eq!(a.tests().len(), 3);
    assert_eq!(passed_and_failed(&a, "first_day"), (0, 0));
    // No number of runs asked for, not even none, puts it on a line.
    for min_runs in [0, 1] {
        let lines = lines_of(&a, min_runs);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(!lines.iter().any(|l| l.contains("first_day")), "{lines:?}");
    }
}

#[test]
fn a_listed_test_the_newest_full_run_lacks_is_picked_for_its_failures() {
    let mut store = store_of(&[with(fillers(10), &[t("a", P, 10)])]);
    // Too short to be full, and the only run with `later` in it.
    record(&mut store, "ci", &[t("a", P, 10), t("later", F, 10)]);
    let listed = listing_of(&with(fillers(10), &[t("a", P, 0), t("later", P, 0)]));
    let a = analysis_of(&store, &listed).unwrap();
    assert_eq!(picks(&a), ["later"]);
    assert_eq!((a.rows(), a.green()), (1, 1));
}

#[test]
fn a_test_in_the_history_but_not_listed_is_retired_until_it_is_listed_again() {
    let both = [t("kept", P, 10), t("retired", F, 10)];
    let store = store_of(&[both.to_vec(), vec![t("kept", P, 10), t("retired", P, 10)]]);
    let a = analysis_of(&store, &listing_of(&both[..1])).unwrap();
    assert_eq!(picks(&a), Vec::<&str>::new());
    assert!(!lines_of(&a, 0).iter().any(|l| l.contains("retired")));
    // The run it failed in did fail.
    assert_eq!((a.rows(), a.green()), (0, 1));
    // Nothing of it was lost.
    let a = analysis_of(&store, &listing_of(&both)).unwrap();
    assert_eq!(picks(&a), ["retired"]);
    assert_eq!(passed_and_failed(&a, "retired"), (1, 1));
}

#[test]
fn one_failure_and_then_a_crash_is_red() {
    let suite = with(fillers(10), &[t("a", P, 10), t("unreached", P, 10)]);
    let mut store = store_of(std::slice::from_ref(&suite));
    record(&mut store, "ci", &[t("a", F, 10)]);
    let a = analysis_of(&store, &listing_of(&suite)).unwrap();
    assert_eq!((a.rows(), a.green()), (1, 1));
    assert_eq!(picks(&a), ["a"]);
    assert_eq!(passed_and_failed(&a, "unreached"), (1, 0));
}

#[test]
fn a_listing_with_no_full_run_is_still_no_history() {
    let mut store = Store::open_in_memory().unwrap();
    record_as(&mut store, "ci", true, &[t("a", F, 10)]);
    assert_eq!(analysis_of(&store, &listing_of(&[t("a", P, 0)])), None);
}

#[test]
fn a_test_listed_twice_is_in_the_suite_once() {
    let store = store_of(&[vec![t("a", P, 10)]]);
    let listed = listing_of(&[t("new", P, 0), t("a", P, 0), t("new", P, 0), t("a", P, 0)]);
    assert_eq!(analysis_of(&store, &listed).unwrap().tests().len(), 2);
}
