//! How many matrix rows a set of picks misses, as far as history tells.

/// Rows of unfinished runs in which one stand-in may have failed at one
/// rate, unknown but the same for all of them: Beta(caught, missed).
#[derive(Debug, Clone, PartialEq)]
pub struct Doubt {
    caught: f64,
    missed: f64,
    /// For each row, the chance that nothing seen in its run rules the
    /// stand-in out; when it is ruled out the row is missed.
    stands: Vec<f64>,
}

impl Doubt {
    /// Rows whose stand-in failed in `caught` of the `ran` runs that tell:
    /// its rate has the mean caught / (ran + 2). One that never failed there
    /// is no stand-in: its rows are missed for certain.
    pub fn shared(caught: u64, ran: u64, mut stands: Vec<f64>) -> Self {
        assert!(caught > 0, "a stand-in has failed beside the failing test");
        stands.sort_by(f64::total_cmp);
        Self {
            caught: caught as f64,
            missed: (ran - caught) as f64 + 2.0,
            stands,
        }
    }

    /// One row, caught with a chance of its own.
    pub fn alone(chance: f64) -> Self {
        Self {
            caught: 1.0,
            missed: 0.0,
            stands: vec![chance],
        }
    }

    /// The chance of missing 0, 1, 2... of the rows.
    ///
    /// Of the rows in which the stand-in is not ruled out, the number missed
    /// is beta-binomial. That is built a row at a time: a row missed counts
    /// as seen for the next, which makes missing that one likelier.
    fn weights(&self) -> Vec<f64> {
        let rows = self.stands.len();
        // The chance that 0, 1, 2... of the rows are not ruled out.
        let mut standing = vec![1.0];
        for stands in &self.stands {
            let mut next = vec![0.0; standing.len() + 1];
            for (n, chance) in standing.iter().enumerate() {
                next[n] += chance * (1.0 - stands);
                next[n + 1] += chance * stands;
            }
            standing = next;
        }
        let mut weights = vec![0.0; rows + 1];
        // The chance of missing 0, 1, 2... of `n` rows not ruled out.
        let mut of_n = vec![1.0];
        for (n, chance) in standing.iter().enumerate() {
            for (missed, weight) in of_n.iter().enumerate() {
                weights[rows - n + missed] += chance * weight;
            }
            let seen = self.caught + self.missed + n as f64;
            let mut next = vec![0.0; of_n.len() + 1];
            for (missed, weight) in of_n.into_iter().enumerate() {
                next[missed] += weight * (self.caught + (n - missed) as f64) / seen;
                next[missed + 1] += weight * (self.missed + missed as f64) / seen;
            }
            of_n = next;
        }
        weights
    }

    /// The mean of the rows missed.
    fn expected(&self) -> f64 {
        let rate = self.caught / (self.caught + self.missed);
        self.stands.len() as f64 - rate * self.stands.iter().sum::<f64>()
    }
}

/// The number of matrix rows that some picks miss: a random variable, as a
/// run that stopped before a pick cannot say whether it would have failed.
#[derive(Debug, Clone, PartialEq)]
pub struct Misses {
    certain: u64,
    doubtful: u64,
    expected: f64,
    /// The chance of missing 0, 1, 2... of the doubtful rows.
    weights: Vec<f64>,
}

impl Misses {
    /// `certain` rows missed without a doubt, and those of `doubts`, each of
    /// which is taken to be independent of the others.
    pub fn new(certain: u64, doubts: impl IntoIterator<Item = Doubt>) -> Self {
        let mut misses = Self {
            certain,
            doubtful: 0,
            expected: certain as f64,
            weights: vec![1.0],
        };
        for doubt in doubts {
            misses.doubtful += doubt.stands.len() as u64;
            misses.expected += doubt.expected();
            let (ours, theirs) = (misses.weights, doubt.weights());
            misses.weights = vec![0.0; ours.len() + theirs.len() - 1];
            for (i, a) in ours.iter().enumerate() {
                for (j, b) in theirs.iter().enumerate() {
                    misses.weights[i + j] += a * b;
                }
            }
        }
        misses
    }

    /// Rows missed for certain.
    pub fn certain(&self) -> u64 {
        self.certain
    }
    /// The most rows that may be missed: 0 only when none can be.
    pub fn at_most(&self) -> u64 {
        self.certain + self.doubtful
    }
    /// The mean number of rows missed.
    pub fn expected(&self) -> f64 {
        self.expected
    }
    /// The chance of missing [`Self::certain`] rows, one more, two more...
    /// up to [`Self::at_most`].
    pub fn weights(&self) -> &[f64] {
        &self.weights
    }
    /// The mean of `value` over the number of rows missed.
    pub fn mean(&self, value: impl Fn(u64) -> f64) -> f64 {
        let rows = self.certain..;
        self.weights
            .iter()
            .zip(rows)
            .map(|(w, r)| w * value(r))
            .sum()
    }
}
