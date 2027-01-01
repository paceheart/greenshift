//! Partial runs distinguish a passing test from one the runner never reached.
use greenshift::{
    junit::{Outcome, TestCase},
    select::{self, Analysis, Class, Thresholds, Wilson},
    store::{NewRun, Store},
    tainted::Tainted,
};
use Outcome::{Error, Failed, Passed, Skipped};

fn record(store: &mut Store, partial: bool, results: &[(&str, Outcome)]) {
    let cases: Vec<_> = results
        .iter()
        .map(|&(name, outcome)| {
            let ms = match name {
                "E" => 1000,
                "F" => 1,
                "G" => 10,
                _ => 5,
            };
            TestCase::new(Tainted::raw("suite"), Tainted::raw(name), outcome, Some(ms))
        })
        .collect();
    store
        .record_run(
            &NewRun {
                commit: None,
                source: "ci",
                files: &[],
                partial,
                branch: None,
                tag: None,
                ci_run: None,
                started_at: None,
            },
            &cases,
        )
        .unwrap();
}

// E, F and G fail together on both full days. F is the fastest witness.
// H joins on day two. A through D always pass.
fn rich(day_three: &[(&str, Outcome)]) -> Vec<String> {
    rich_after(&[day_three])
}

fn rich_after(partials: &[&[(&str, Outcome)]]) -> Vec<String> {
    picks(&history(0, partials), None)
}

fn history(green: usize, partials: &[&[(&str, Outcome)]]) -> Analysis {
    let mut store = Store::open_in_memory().unwrap();
    let mut full = vec![("A", Passed), ("B", Passed), ("C", Passed), ("D", Passed)];
    let passing = full.clone();
    let mut baseline = passing.clone();
    baseline.extend([("E", Passed), ("F", Passed), ("G", Passed)]);
    for _ in 0..green {
        record(&mut store, false, &baseline);
    }
    full.extend([("E", Failed), ("F", Failed), ("G", Failed)]);
    record(&mut store, false, &full);
    full.push(("H", Passed));
    record(&mut store, false, &full);
    for day in partials {
        let mut partial = passing.clone();
        partial.extend_from_slice(day);
        record(&mut store, true, &partial);
    }

    select::analyse(&store.history(&[]).unwrap()).unwrap()
}

fn picks(analysis: &Analysis, confidence: Option<f64>) -> Vec<String> {
    let split = select::split(
        &select::cover_coverages(analysis),
        &select::cover_confidences(analysis, &Wilson),
        Thresholds {
            coverage: None,
            confidence,
        },
    );
    assert!(split.unreached().is_empty());
    select::lines(analysis, &Wilson, split.rich(), 0)
        .iter()
        .filter(|line| line.class() == Class::Rich)
        .map(|line| line.name().as_raw().to_owned())
        .collect()
}

#[test]
fn two_full_days_need_only_the_fastest_witness() {
    assert_eq!(rich_after(&[]), ["F"]);
}

// With no flags, only an observed failure can cover the partial run.
// With 100 greens, F alone clears 95% Wilson confidence but not 96%.
// G passing lowers that confidence from 95.45% to 95.03%, just over 95%.
fn unobserved_f(day_three: &[(&str, Outcome)], at_95_1: &[&str]) {
    assert_eq!(rich(day_three), ["F", "E"]);
    let analysis = history(100, &[day_three]);
    assert_eq!(analysis.green(), 100);
    assert_eq!(picks(&analysis, None), ["F", "E"]);
    assert_eq!(picks(&analysis, Some(95.0)), ["F"]);
    assert_eq!(picks(&analysis, Some(95.1)), at_95_1);
    assert_eq!(picks(&analysis, Some(96.0)), ["F", "E"]);
}

#[test]
fn stopping_after_e_leaves_f_unobserved() {
    unobserved_f(&[("E", Failed)], &["F"]);
}

#[test]
fn skipped_witnesses_are_not_passes() {
    unobserved_f(&[("E", Failed), ("F", Skipped), ("G", Skipped)], &["F"]);
}

#[test]
fn g_passing_weakens_the_case_for_an_unobserved_f() {
    unobserved_f(&[("E", Failed), ("G", Passed)], &["F", "E"]);
}

#[test]
fn f_passing_cannot_cover_e_on_its_own() {
    let day = [("E", Failed), ("F", Passed)];
    assert_eq!(rich(&day), ["F", "E"]);
    assert_eq!(picks(&history(100, &[&day]), Some(95.0)), ["F", "E"]);
}

#[test]
fn both_witnesses_passed_so_e_is_needed() {
    let day = [("E", Failed), ("F", Passed), ("G", Passed)];
    assert_eq!(rich(&day), ["F", "E"]);
    let analysis = history(100, &[&day]);
    assert_eq!(picks(&analysis, Some(95.0)), ["F", "E"]);
    assert_eq!(picks(&analysis, Some(96.0)), ["F", "E"]);
}

#[test]
fn f_still_covers_an_observed_pair_of_failures() {
    assert_eq!(rich(&[("E", Failed), ("F", Failed), ("G", Passed)]), ["F"]);
}

#[test]
fn a_new_failure_without_a_witness_is_not_lost() {
    let mut picks = rich(&[("H", Error)]);
    picks.sort();
    assert_eq!(picks, ["F", "H"]);
}

#[test]
fn neither_f_nor_g_was_seen_to_catch_the_last_failure() {
    // F missed E when G caught it. This time G passed and F did not run.
    // Neither can explain away E's last failure.
    let picks = rich_after(&[
        &[("E", Failed), ("F", Passed), ("G", Failed)],
        &[("E", Failed), ("G", Passed)],
    ]);
    assert!(picks.iter().any(|t| t == "E"), "{picks:?}");
}
