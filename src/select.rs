//! Choosing tests from history: what `greenshift select` prints.
//!
//! Everything is computed from [`History`] first ([`analyse`]); deciding
//! how much of the cover counts as rich ([`split`]) and rendering lines
//! ([`lines`]) are separate steps over those numbers.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

mod misses;
mod payload;
pub use misses::{Doubt, Misses};
pub use payload::{Analysis, Line, Lines, Pick, Split, TestInfo, Unreached};

use crate::junit::Outcome;
use crate::store::{History, StoredRun};
use crate::tainted::Tainted;

/// A run is full when it has at least this share of the largest result
/// count among the [`FULL_WINDOW`] full runs before it, as a fraction
/// `numerator / denominator`.
const FULL_SHARE: (u64, u64) = (9, 10);

/// How many of the latest full runs a run is compared with.
const FULL_WINDOW: usize = 3;

/// How many short runs in a row, none of them partial, are taken to be a
/// suite that shrank for good. It is a guess: no history has been measured
/// to choose it.
const SHORT_RUNS: usize = 10;

/// A row missed for certain, in the whole numbers chances of missing a row
/// are added up and compared in.
const WHOLE: u64 = 1 << 32;

/// How many of a test's latest durations its median is taken over.
const MEDIAN_OF: usize = 5;

/// Estimates P(suite green | the tests so far passed).
pub trait Estimator {
    /// `green` is the number of full runs in which no universe test failed;
    /// `rows_left` the number of matrix rows (runs, full or not, in which a
    /// universe test failed) that the tests so far miss. Returns a
    /// probability in `[0, 1]`. When that number is in doubt,
    /// [`cover_confidences`] averages this over it.
    fn p_green(&self, green: u64, rows_left: u64) -> f64;
}

/// The lower bound of the Wilson score interval for the share of green runs
/// among the `n = green + rows_left` runs that the tests so far miss,
/// with `z` = [`Wilson::Z`]:
///
/// ```text
/// p = green / n
/// (p + z²/2n − z·sqrt(p(1 − p)/n + z²/4n²)) / (1 + z²/n)
/// ```
///
/// It is 0 when no such run was green, including when there is no such
/// run at all.
#[derive(Debug, Clone, Copy, Default)]
pub struct Wilson;

impl Wilson {
    /// The normal quantile for a two-sided 95% interval.
    pub const Z: f64 = 1.96;

    /// The most green runs that [`Wilson::green_needed`] answers with: more
    /// than any history has, and few enough to be told apart as `f64`.
    pub const MOST_GREEN: u64 = 1_000_000_000;

    /// The fewest green runs with which the estimate, as a percentage,
    /// reaches `wanted` once no row is missed; `None` when
    /// [`Wilson::MOST_GREEN`] of them do not.
    pub fn green_needed(wanted: f64) -> Option<u64> {
        let reached = |green| 100.0 * Self.p_green(green, 0) >= wanted;
        if reached(0) {
            return Some(0);
        }
        // `short` runs are too few and `enough` are not.
        let (mut short, mut enough) = (0, Self::MOST_GREEN);
        if !reached(enough) {
            return None;
        }
        while enough - short > 1 {
            let middle = short + (enough - short) / 2;
            if reached(middle) {
                enough = middle;
            } else {
                short = middle;
            }
        }
        Some(enough)
    }
}

impl Estimator for Wilson {
    fn p_green(&self, green: u64, rows_left: u64) -> f64 {
        if green == 0 {
            return 0.0;
        }
        let z2 = Self::Z * Self::Z;
        if rows_left == 0 {
            // The same bound at p = 1. Each step rounds the same way for
            // more green runs, so it never falls, as the long form can.
            return 1.0 / (1.0 + z2 / green as f64);
        }
        let n = (green + rows_left) as f64;
        let p = green as f64 / n;
        let spread = Self::Z * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
        (p + z2 / (2.0 * n) - spread) / (1.0 + z2 / n)
    }
}

/// `green / (green + rows_left)`: the share of green runs among the green
/// runs and rows that the tests so far miss. With no such run
/// at all (no green run and no row left) nothing in history contradicts a
/// green suite, so it is 1.
#[derive(Debug, Clone, Copy, Default)]
pub struct Empirical;

impl Estimator for Empirical {
    fn p_green(&self, green: u64, rows_left: u64) -> f64 {
        let runs = green + rows_left;
        if runs == 0 {
            1.0
        } else {
            green as f64 / runs as f64
        }
    }
}

/// `(green + 1) / (green + rows_left + 2)`: [`Empirical`] with one green
/// and one red run added, so it never reaches 0 or 1.
#[derive(Debug, Clone, Copy, Default)]
pub struct Smoothed;

impl Estimator for Smoothed {
    fn p_green(&self, green: u64, rows_left: u64) -> f64 {
        (green as f64 + 1.0) / ((green + rows_left) as f64 + 2.0)
    }
}

/// Analyse `history`, which holds only the runs from the chosen sources.
/// `None` when it has no full run.
pub fn analyse(history: &History) -> Option<Analysis> {
    analyse_among(history, |_, _| true)
}

/// [`analyse_listed`] with nothing listed: the universe is the tests that
/// `eligible` keeps, by suite and name, of the run that stands for the suite
/// ([`Sizes`]), which is the newest full run until a suite shrinks.
pub fn analyse_among(
    history: &History,
    eligible: impl Fn(&Tainted, &Tainted) -> bool,
) -> Option<Analysis> {
    analyse_listed(history, &[], eligible)
}

/// Analyse `history` for the tests that can run now. `None` when it has no
/// full run.
///
/// The universe is every test of `listed`, by suite and name, whether or
/// not the history knows it, and with them the tests that `eligible` keeps of
/// the run that stands for the suite ([`Sizes`]). `eligible` says whether a
/// stored test can run now: a listing that names every test keeps exactly
/// those it names, and one that names only some binaries keeps the rest of
/// that run for the others. A stored test that is neither listed nor kept is
/// retired: it is not in the universe, so it is never picked, while its
/// results stay in the store and count again once it is listed again.
///
/// A listed test that no run has reported is [`TestInfo::is_reported`]
/// `false`: it has no pass and no failure, and [`lines`] leaves it out as
/// new.
///
/// Which runs are full is decided on the whole runs, every test in them, so
/// leaving tests out never makes a run that was cut short count as full. A
/// run in which any test failed is never green, whatever the universe is. One
/// in which only tests outside it failed is not a matrix row either, as no
/// test that can run now caught its failure.
///
/// Whether a run is full decides which runs can be green and what catches
/// its row, not whether its results count. An unfinished run,
/// recorded as partial or too short to be full, adds its passes to
/// [`TestInfo::passes`] and is a matrix row when a universe test failed in
/// it. A universe test it did not reach gets neither from it; what such a
/// test says of the run once picked is [`Cover`]'s to say. It is never
/// green, as the tests it leaves out may have failed.
pub fn analyse_listed(
    history: &History,
    listed: &[(Tainted, Tainted)],
    eligible: impl Fn(&Tainted, &Tainted) -> bool,
) -> Option<Analysis> {
    let Sizes {
        full,
        newest_full,
        suite,
        green_bar,
    } = sizes(history.runs())?;
    let tests_of = |run: usize| history.runs()[run].results().iter().map(|r| r.test_id());

    // The universe, by suite and name; `index` maps a test id into it.
    let no_name = (Tainted::default(), Tainted::default());
    let name_of = |id: &i64| history.tests().get(id).unwrap_or(&no_name);
    // The names of the listed tests that some run has reported with their
    // suite. What a run without suites says of such a name is not known to be
    // about the listed test, which has results of its own, so it is left out.
    let named: HashSet<&(Tainted, Tainted)> = listed.iter().collect();
    let own_results: HashSet<&str> = history
        .runs()
        .iter()
        .flat_map(|run| run.results())
        .map(|r| name_of(&r.test_id()))
        .filter(|test| !test.0.as_raw().is_empty() && named.contains(test))
        .map(|(_, name)| name.as_raw())
        .collect();
    let kept = tests_of(suite)
        .map(|id| name_of(&id))
        .filter(|(suite, name)| eligible(suite, name))
        .filter(|(suite, name)| !suite.as_raw().is_empty() || !own_results.contains(name.as_raw()));
    let universe: BTreeMap<(&str, &str), &(Tainted, Tainted)> = listed
        .iter()
        .chain(kept)
        .map(|test| ((test.0.as_raw(), test.1.as_raw()), test))
        .collect();
    let places: HashMap<(&str, &str), usize> = universe
        .keys()
        .enumerate()
        .map(|(place, &key)| (key, place))
        .collect();
    let universe: Vec<&(Tainted, Tainted)> = universe.into_values().collect();
    let index: HashMap<i64, usize> = history
        .tests()
        .iter()
        .filter_map(|(&id, (suite, name))| {
            let place = places.get(&(suite.as_raw(), name.as_raw()))?;
            Some((id, *place))
        })
        .collect();

    // The matrix: the runs, full or not, in which a universe test failed.
    let mut passes = vec![0u64; universe.len()];
    let mut matrix: Vec<Row> = Vec::new();
    let mut green = 0;
    for (run, &full) in history.runs().iter().zip(&full) {
        let mut row = Row {
            full,
            failing: Vec::new(),
            failed: vec![None; universe.len()],
        };
        // Whether a test that is not in the universe failed in the run.
        let mut left_out_failed = false;
        for r in run.results() {
            let failed = matches!(r.outcome(), Outcome::Failed | Outcome::Error);
            let Some(&i) = index.get(&r.test_id()) else {
                left_out_failed |= failed;
                continue;
            };
            match r.outcome() {
                Outcome::Passed => {
                    row.failed[i] = Some(false);
                    passes[i] += 1;
                }
                Outcome::Failed | Outcome::Error => {
                    row.failed[i] = Some(true);
                    row.failing.push(i);
                }
                Outcome::Skipped => {}
            }
        }
        if !row.failing.is_empty() {
            row.failing.sort_unstable();
            matrix.push(row);
        } else if full && !left_out_failed {
            green += 1;
        }
    }

    // Result counts and the latest durations, newest first, over every run,
    // full or not: each result is a real run of its test. A skip
    // is not a run of the test, so it adds neither a count nor a duration.
    let mut results = vec![0u64; universe.len()];
    let mut reported = vec![false; universe.len()];
    let mut latest: Vec<Vec<u64>> = vec![Vec::new(); universe.len()];
    for run in history.runs().iter().rev() {
        for r in run.results() {
            let Some(&i) = index.get(&r.test_id()) else {
                continue;
            };
            reported[i] = true;
            if r.outcome() == Outcome::Skipped {
                continue;
            }
            results[i] += 1;
            if let Some(ms) = r.duration_ms() {
                if latest[i].len() < MEDIAN_OF {
                    // 0 ms counts as 1 ms, so nothing divides by zero.
                    latest[i].push(ms.max(1) as u64);
                }
            }
        }
    }
    let medians: Vec<Option<u128>> = latest
        .into_iter()
        .map(|ms| median_eighths(ms.into_iter().map(|m| 8 * u128::from(m)).collect()))
        .collect();
    let fallback = median_eighths(medians.iter().flatten().copied().collect()).unwrap_or(8);

    let tests: Vec<TestInfo> = universe
        .iter()
        .enumerate()
        .map(|(i, test)| {
            let (suite, name) = (*test).clone();
            if reported[i] {
                TestInfo::new(
                    suite,
                    name,
                    medians[i].unwrap_or(fallback),
                    passes[i],
                    results[i],
                )
            } else {
                TestInfo::never_reported(suite, name, fallback)
            }
        })
        .collect();
    let cover = greedy_cover(&tests, &matrix);
    let analysis = Analysis::new(tests, cover, matrix.len() as u64, green);
    Some(if suite == newest_full {
        analysis
    } else {
        analysis.with_suite_under(green_bar)
    })
}

/// Which runs are full, and which run's tests are the suite when no listing
/// names it.
///
/// These are two questions with a bar each. Both bars are [`FULL_SHARE`] of
/// the largest result count among the latest [`FULL_WINDOW`] runs that
/// passed them, and they are the same until a suite shrinks by more than a
/// tenth at once, and again from the next full run on.
///
/// - The *green bar* says which runs are full. Only runs that pass it move
///   it, so short runs never lower it, however many there are.
/// - The *size estimate* says how large the suite is. [`SHORT_RUNS`] runs in
///   a row under it replace it: the largest of them is then the size to
///   compare with.
///
/// A run over the size estimate and under the green bar is as large as the
/// suite is taken to be, but it is not full: the same reports come from a
/// suite that lost a test and from one that hangs in that test every night,
/// so their number says nothing of whether the whole suite passed.
struct Sizes {
    /// Whether each run is full.
    full: Vec<bool>,
    /// The newest full run.
    newest_full: usize,
    /// The newest run that passed the size estimate: its tests are the
    /// suite. Never older than `newest_full`.
    suite: usize,
    /// The fewest results a run must have to be full.
    green_bar: u64,
}

/// Judge `runs`, oldest first. `None` when none is full.
///
/// A run recorded as partial is never full, whatever its size. Of the rest,
/// the first is full. A partial run or one with no result ends a row of short
/// runs, as it does not say how large the suite is.
fn sizes(runs: &[StoredRun]) -> Option<Sizes> {
    let (num, den) = FULL_SHARE;
    let largest = |counts: &[u64]| counts.iter().rev().take(FULL_WINDOW).max().copied();
    let passes = |count: u64, largest: u64| count * den >= largest * num;
    // The result counts of the runs that passed each bar so far.
    let (mut over_green, mut over_size): (Vec<u64>, Vec<u64>) = (Vec::new(), Vec::new());
    // The short runs in a row so far: each one's place and result count.
    let mut short: Vec<(usize, u64)> = Vec::new();
    let mut full = vec![false; runs.len()];
    let (mut newest_full, mut suite) = (None, None);
    for (at, run) in runs.iter().enumerate() {
        if run.partial() {
            short.clear();
            continue;
        }
        let count = run.results().len() as u64;
        full[at] = largest(&over_green).is_none_or(|largest| passes(count, largest));
        if full[at] {
            over_green.push(count);
            newest_full = Some(at);
            let latest = over_green.len().saturating_sub(FULL_WINDOW);
            over_size = over_green[latest..].to_vec();
            suite = Some(at);
            short.clear();
        } else if largest(&over_size).is_some_and(|largest| passes(count, largest)) {
            over_size.push(count);
            suite = Some(at);
            short.clear();
        } else if count == 0 {
            short.clear();
        } else {
            short.push((at, count));
            if short.len() == SHORT_RUNS {
                let most = short.iter().map(|&(_, count)| count).max().unwrap_or(0);
                over_size.clear();
                // One of the ten may itself have been cut short.
                for (at, count) in short.drain(..).filter(|&(_, count)| passes(count, most)) {
                    over_size.push(count);
                    suite = Some(at);
                }
            }
        }
    }
    Some(Sizes {
        full,
        newest_full: newest_full?,
        suite: suite?,
        green_bar: (largest(&over_green)? * num).div_ceil(den),
    })
}

/// The median of `values`; the mean of the middle two for an even count.
/// The values are in eighths of a millisecond, and medians of them always
/// are whole eighths: per test they are multiples of 8, so a mean of two
/// is a multiple of 4, and a mean of two of those is whole.
fn median_eighths(mut values: Vec<u128>) -> Option<u128> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let mid = values.len() / 2;
    Some(if values.len() % 2 == 1 {
        values[mid]
    } else {
        (values[mid - 1] + values[mid]) / 2
    })
}

/// A matrix row: a run in which a universe test failed.
#[derive(Clone)]
struct Row {
    /// Whether the run is full.
    full: bool,
    /// The universe tests failing in it, in the universe's order.
    failing: Vec<usize>,
    /// For each universe test, whether it failed or passed; `None` when it
    /// did not run, which a skipped test did not.
    failed: Vec<Option<bool>>,
}

/// How a test did in the rows in which another failed and it ran: it failed
/// in `caught` of the `ran`.
#[derive(Debug, Clone, Copy)]
struct Beside {
    caught: u64,
    ran: u64,
}

impl Beside {
    /// The chance that the test fails where the other does: the mean of
    /// Beta(caught, ran - caught + 2). One never seen to, whether it passed
    /// or never ran, gets no credit: there is no such distribution then.
    fn chance(self) -> f64 {
        if self.caught == 0 {
            return 0.0;
        }
        self.caught as f64 / (self.ran as f64 + 2.0)
    }
}

/// A pick standing in for the failures of an unfinished run that did not
/// reach it.
#[derive(Debug, Clone, Copy)]
struct StandIn {
    test: usize,
    /// The chance that it would have failed there.
    chance: f64,
    /// The chance that nothing that passed there rules it out.
    stands: f64,
}

/// What the picks so far say of each matrix row.
///
/// - A pick that failed in the row's run catches it, for certain.
/// - A full run in which no pick failed is missed, for certain: a test it
///   does not hold was not in the suite, so it could not have caught it.
/// - An unfinished run in which no pick failed may have stopped before one
///   that would have. Each pick that did not run there *stands in*: for each
///   test that failed there it has a chance of failing too, by how often it
///   did when both ran ([`Beside::chance`]), and its chance for the row is
///   the mean of those, less what the tests that passed there say against it
///   ([`Cover::stands`]). The row is caught with the chance of its best
///   stand-in. With none that has a chance, it is missed for certain.
///
/// Rows with one failing test, the same one, and the same best stand-in
/// share one unknown rate of missing ([`Doubt::shared`]). All else is taken
/// to be independent, though it is not quite: pairs can have a test in
/// common, and so can rows with several failing tests, for which there is no
/// one rate to share.
struct Cover<'a> {
    matrix: &'a [Row],
    /// The rows each test fails in.
    rows_of: Vec<Vec<usize>>,
    /// For each row, whether a pick failed in it, and if not the best
    /// stand-in so far.
    rows: Vec<Caught>,
    /// The chance that each row is missed, in parts of [`WHOLE`].
    missed: Vec<u64>,
    /// For each test, `missed` summed over the rows it fails in: how many
    /// failures it is expected to newly catch.
    catches: Vec<u64>,
}

#[derive(Debug, Clone, Copy)]
enum Caught {
    Yes,
    Perhaps(StandIn),
    No,
}

impl<'a> Cover<'a> {
    fn new(tests: usize, matrix: &'a [Row]) -> Self {
        let mut rows_of = vec![Vec::new(); tests];
        for (i, row) in matrix.iter().enumerate() {
            for &t in &row.failing {
                rows_of[t].push(i);
            }
        }
        Self {
            matrix,
            rows: vec![Caught::No; matrix.len()],
            missed: vec![WHOLE; matrix.len()],
            catches: rows_of
                .iter()
                .map(|rows| WHOLE * rows.len() as u64)
                .collect(),
            rows_of,
        }
    }

    /// Whether every row has a pick that failed in it.
    fn is_done(&self) -> bool {
        self.rows.iter().all(|row| matches!(row, Caught::Yes))
    }

    /// How `test` did in the rows in which `other` failed.
    fn beside(&self, test: usize, other: usize) -> Beside {
        let mut beside = Beside { caught: 0, ran: 0 };
        for &row in &self.rows_of[other] {
            if let Some(failed) = self.matrix[row].failed[test] {
                beside.ran += 1;
                beside.caught += u64::from(failed);
            }
        }
        beside
    }

    /// The chance that a pick is not ruled out by what passed in `row`. Each
    /// of `companions` is a test and its chance of failing where the pick
    /// does: the likelier that is, the more its passing says that the pick
    /// would have passed too. The likeliest of them decides.
    fn stands(row: &Row, companions: &[(usize, f64)]) -> f64 {
        let passed = companions
            .iter()
            .filter(|(t, _)| row.failed[*t] == Some(false));
        1.0 - passed.map(|&(_, chance)| chance).fold(0.0, f64::max)
    }

    fn pick(&mut self, pick: usize) {
        let companions: Vec<(usize, f64)> = (0..self.rows_of.len())
            .map(|t| (t, self.beside(t, pick).chance()))
            .filter(|&(_, chance)| chance > 0.0)
            .collect();
        // The chance that the pick fails beside each failing test, once it
        // is asked for.
        let mut chances: HashMap<usize, f64> = HashMap::new();
        for (i, row) in self.matrix.iter().enumerate() {
            let old = self.rows[i];
            let new = match (old, row.failed[pick]) {
                (Caught::Yes, _) | (_, Some(true)) => Caught::Yes,
                (_, Some(false)) => old,
                (_, None) if row.full => old,
                (_, None) => {
                    let beside_each = row.failing.iter().map(|&failing| {
                        *chances
                            .entry(failing)
                            .or_insert_with(|| self.beside(pick, failing).chance())
                    });
                    let mean = beside_each.sum::<f64>() / row.failing.len() as f64;
                    let stands = Self::stands(row, &companions);
                    let new = StandIn {
                        test: pick,
                        chance: mean * stands,
                        stands,
                    };
                    // Of equals, the first of the universe, so that it does
                    // not matter in which order they are picked.
                    let better = match old {
                        Caught::Perhaps(old) => {
                            new.chance > old.chance
                                || new.chance == old.chance && new.test < old.test
                        }
                        _ => new.chance > 0.0,
                    };
                    if better {
                        Caught::Perhaps(new)
                    } else {
                        old
                    }
                }
            };
            self.rows[i] = new;
            let missed = match new {
                Caught::Yes => 0,
                Caught::Perhaps(by) => ((1.0 - by.chance) * WHOLE as f64).round() as u64,
                Caught::No => WHOLE,
            };
            let newly = self.missed[i] - missed;
            self.missed[i] = missed;
            if newly > 0 {
                for &t in &row.failing {
                    self.catches[t] -= newly;
                }
            }
        }
    }

    /// How many rows the picks so far miss.
    fn misses(&self) -> Misses {
        let mut certain = 0;
        // By stand-in and failing test; these and the chances are then in an
        // order that that of the runs does not change.
        let mut shared: BTreeMap<(usize, usize), Vec<f64>> = BTreeMap::new();
        let mut alone = Vec::new();
        for (row, caught) in self.matrix.iter().zip(&self.rows) {
            match (caught, &row.failing[..]) {
                (Caught::Yes, _) => {}
                (Caught::No, _) => certain += 1,
                (Caught::Perhaps(by), &[failing]) => {
                    shared
                        .entry((by.test, failing))
                        .or_default()
                        .push(by.stands);
                }
                (Caught::Perhaps(by), _) => alone.push(by.chance),
            }
        }
        alone.sort_by(f64::total_cmp);
        let shared = shared.into_iter().map(|((test, failing), stands)| {
            let beside = self.beside(test, failing);
            Doubt::shared(beside.caught, beside.ran, stands)
        });
        Misses::new(certain, shared.chain(alone.into_iter().map(Doubt::alone)))
    }
}

/// Pick universe tests until every row of `matrix` has a picked test
/// failing in it; see [`better`] for which comes first, and [`Cover`] for
/// what is known in between. A pick stays when later ones catch all its
/// rows, as it was the best test to run at its place in the order.
fn greedy_cover(tests: &[TestInfo], matrix: &[Row]) -> Vec<Pick> {
    let mut so_far = Cover::new(tests.len(), matrix);
    let mut cover = Vec::new();
    while !so_far.is_done() {
        // A test already picked catches nothing new.
        let best = (0..tests.len())
            .filter(|&t| so_far.catches[t] > 0)
            .min_by(|&a, &b| better(tests, &so_far.catches, a, b))
            .expect("every row left has a failing test that is not picked");
        so_far.pick(best);
        cover.push(Pick::new(best, so_far.misses()));
    }
    cover
}

/// `Less` when test `a` is to be picked before `b`: the higher failure
/// chance per second, f / (f + p) / median, where f is the failures it is
/// expected to newly catch ([`Cover::catches`]) and p its passes in any
/// run read; then the shorter median, then suite, then name. Chances are
/// compared exactly, by cross-multiplying. The only rounding is of the
/// chance that a row is missed, to parts of [`WHOLE`], so the sums do not
/// depend on the order of the runs.
fn better(tests: &[TestInfo], catches: &[u64], a: usize, b: usize) -> Ordering {
    let (ta, tb) = (&tests[a], &tests[b]);
    let (fa, fb) = (u128::from(catches[a]), u128::from(catches[b]));
    let passes = |t: &TestInfo| u128::from(WHOLE) * u128::from(t.passes());
    let (ra, rb) = (fa + passes(ta), fb + passes(tb));
    // a's chance is fa / (ra * ma), b's is fb / (rb * mb).
    let lhs = fa
        .checked_mul(rb)
        .and_then(|x| x.checked_mul(tb.median_eighths()));
    let rhs = fb
        .checked_mul(ra)
        .and_then(|x| x.checked_mul(ta.median_eighths()));
    let chance = match (lhs, rhs) {
        (Some(l), Some(r)) => r.cmp(&l),
        // Only for absurd counts and durations: compare approximately.
        _ => {
            let c = |f: u128, r: u128, m: u128| f as f64 / r as f64 / m as f64;
            c(fb, rb, tb.median_eighths()).total_cmp(&c(fa, ra, ta.median_eighths()))
        }
    };
    chance
        .then(ta.median_eighths().cmp(&tb.median_eighths()))
        .then_with(|| ta.suite().as_raw().cmp(tb.suite().as_raw()))
        .then_with(|| ta.name().as_raw().cmp(tb.name().as_raw()))
}

/// The coverage after each pick of the cover, as a percentage of the
/// matrix rows: those expected to be caught, as [`Cover`] has it. It is
/// exactly 100 only once no row can be missed, however close to it a pick
/// before comes.
pub fn cover_coverages(analysis: &Analysis) -> Vec<f64> {
    let rows = analysis.rows() as f64;
    analysis
        .cover()
        .iter()
        .map(|pick| {
            if pick.rows_left() == 0 {
                100.0
            } else {
                let caught = 100.0 * (rows - pick.misses().expected()) / rows;
                caught.min(100f64.next_down())
            }
        })
        .collect()
}

/// The confidence after each pick of the cover, as a percentage: what
/// `estimator` makes of each number of rows the picks may miss, averaged by
/// how likely that number is. What a pick adds to it is what the pick is
/// worth.
pub fn cover_confidences(analysis: &Analysis, estimator: &dyn Estimator) -> Vec<f64> {
    analysis
        .cover()
        .iter()
        .map(|pick| 100.0 * mean_confidence(analysis.green(), pick.misses(), estimator))
        .collect()
}

fn mean_confidence(green: u64, misses: &Misses, estimator: &dyn Estimator) -> f64 {
    // The weights add up to 1 but for rounding.
    misses.mean(|rows| estimator.p_green(green, rows)).min(1.0)
}

/// A number a split can be decided on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measure {
    Coverage,
    Confidence,
}

impl fmt::Display for Measure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Measure::Coverage => "coverage",
            Measure::Confidence => "confidence",
        })
    }
}

/// The percentages rich has to reach. With neither, rich has to reach
/// 100% coverage: the whole cover.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Thresholds {
    pub coverage: Option<f64>,
    pub confidence: Option<f64>,
}

/// Decide the rich prefix of a cover from its per-pick `coverage` and
/// `confidence` percentages, in pick order.
///
/// Rich ends at the first pick at or over every threshold given, all at
/// once: a pick can lower the confidence, so one that reaches the last of
/// them may have lost another. If any threshold is never reached, the whole
/// cover is rich and [`Split::unreached`] says which and how high it got. An
/// empty cover has nothing to split.
pub fn split(coverage: &[f64], confidence: &[f64], thresholds: Thresholds) -> Split {
    if coverage.is_empty() {
        return Split::new(0, Vec::new());
    }
    let wanted = match thresholds {
        Thresholds {
            coverage: None,
            confidence: None,
        } => Thresholds {
            coverage: Some(100.0),
            confidence: None,
        },
        given => given,
    };
    // For each pick, whether it is at or over every threshold.
    let mut holds = vec![true; coverage.len()];
    let mut unreached = Vec::new();
    for (measure, values, threshold) in [
        (Measure::Coverage, coverage, wanted.coverage),
        (Measure::Confidence, confidence, wanted.confidence),
    ] {
        let Some(threshold) = threshold else {
            continue;
        };
        if !values.iter().any(|&v| v >= threshold) {
            unreached.push(Unreached::new(
                measure,
                threshold,
                values.iter().copied().fold(f64::NEG_INFINITY, f64::max),
            ));
        }
        for (holds, &v) in holds.iter_mut().zip(values) {
            *holds &= v >= threshold;
        }
    }
    let rich = holds
        .iter()
        .position(|&holds| holds)
        .map_or(coverage.len(), |last| last + 1);
    Split::new(rich, unreached)
}

/// Whether a line's test is to run first or after.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Rich,
    Poor,
}

/// The output lines: the first `rich` picks of the cover in pick order,
/// then poor tests (every other universe test that a run has reported, with
/// at least `min_runs` results) by median duration, suite and name. The
/// rest are new and not listed.
pub fn lines<'a>(
    analysis: &'a Analysis,
    estimator: &dyn Estimator,
    rich: usize,
    min_runs: u64,
) -> Lines<'a> {
    let line = |class, coverage, confidence, test: &'a TestInfo| {
        Line::new(class, coverage, confidence, test.suite(), test.name())
    };
    let mut out: Vec<Line<'a>> = analysis.cover()[..rich]
        .iter()
        .zip(cover_coverages(analysis))
        .map(|(pick, coverage)| {
            // Only a cover with no row left prints as 100.0.
            let coverage = if pick.rows_left() > 0 {
                coverage.min(99.9)
            } else {
                coverage
            };
            let confidence = 100.0 * mean_confidence(analysis.green(), pick.misses(), estimator);
            line(
                Class::Rich,
                coverage,
                confidence,
                &analysis.tests()[pick.test()],
            )
        })
        .collect();
    let mut is_rich = vec![false; analysis.tests().len()];
    for pick in &analysis.cover()[..rich] {
        is_rich[pick.test()] = true;
    }
    let mut poor: Vec<&TestInfo> = analysis
        .tests()
        .iter()
        .zip(&is_rich)
        .filter(|(t, &rich)| !rich && t.is_reported() && t.results() >= min_runs)
        .map(|(t, _)| t)
        .collect();
    poor.sort_by(|a, b| {
        a.median_eighths()
            .cmp(&b.median_eighths())
            .then_with(|| a.suite().as_raw().cmp(b.suite().as_raw()))
            .then_with(|| a.name().as_raw().cmp(b.name().as_raw()))
    });
    // Poor lines come after the whole cover, which leaves no row.
    let confidence = 100.0 * estimator.p_green(analysis.green(), 0);
    out.extend(
        poor.into_iter()
            .map(|t| line(Class::Poor, 100.0, confidence, t)),
    );
    Lines::new(out)
}

#[cfg(test)]
mod tests;
