//! Partial runs distinguish a passing test from one the runner never reached.
use greenshift::{
    junit::{Outcome, TestCase},
    select::{self, Class, Thresholds, Wilson},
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
    let mut store = Store::open_in_memory().unwrap();
    let mut full = vec![("A", Passed), ("B", Passed), ("C", Passed), ("D", Passed)];
    let passing = full.clone();
    full.extend([("E", Failed), ("F", Failed), ("G", Failed)]);
    record(&mut store, false, &full);
    full.push(("H", Passed));
    record(&mut store, false, &full);
    for day in partials {
        let mut partial = passing.clone();
        partial.extend_from_slice(day);
        record(&mut store, true, &partial);
    }

    let analysis = select::analyse(&store.history(&[]).unwrap()).unwrap();
    let split = select::split(
        &select::cover_coverages(&analysis),
        &select::cover_confidences(&analysis, &Wilson),
        Thresholds::default(),
    );
    select::lines(&analysis, &Wilson, split.rich(), 0)
        .iter()
        .filter(|line| line.class() == Class::Rich)
        .map(|line| line.name().as_raw().to_owned())
        .collect()
}

#[test]
fn two_full_days_need_only_the_fastest_witness() {
    assert_eq!(rich_after(&[]), ["F"]);
}

#[test]
fn stopping_after_e_does_not_disprove_f() {
    assert_eq!(rich(&[("E", Failed)]), ["F"]);
}

#[test]
fn skipped_witnesses_are_not_passes() {
    assert_eq!(
        rich(&[("E", Failed), ("F", Skipped), ("G", Skipped)]),
        ["F"]
    );
}

#[test]
fn g_passing_does_not_disprove_an_unobserved_f() {
    assert_eq!(rich(&[("E", Failed), ("G", Passed)]), ["F"]);
}

#[test]
fn f_passing_cannot_cover_e_on_its_own() {
    let picks = rich(&[("E", Failed), ("F", Passed)]);
    assert!(picks.iter().any(|t| t == "E" || t == "G"), "{picks:?}");
}

#[test]
fn both_witnesses_passed_so_e_is_needed() {
    let picks = rich(&[("E", Failed), ("F", Passed), ("G", Passed)]);
    assert!(picks.iter().any(|t| t == "E"), "{picks:?}");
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
fn an_earlier_partial_pass_rules_out_f_as_a_witness_for_e() {
    // F missed E when G caught it. This time G passed and F did not run.
    // Neither can explain away E's last failure.
    let picks = rich_after(&[
        &[("E", Failed), ("F", Passed), ("G", Failed)],
        &[("E", Failed), ("G", Passed)],
    ]);
    assert!(picks.iter().any(|t| t == "E"), "{picks:?}");
}
