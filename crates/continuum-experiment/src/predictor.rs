//! A validation cost predictor learned from features known before the run. Pure.
//!
//! The model is a one-feature table: the training rows are split at the
//! feature's quartiles, and a job is predicted the median training cost of its
//! bin. Cross-validation on the training rows alone picks the feature, or none
//! when no feature beats the plain median. Integer arithmetic only, so every
//! platform learns the same model.

use crate::workloads::quartiles;
use std::fmt;

/// Cross-validation folds: contiguous blocks of the training rows.
pub const FOLDS: usize = 8;

/// What is known about a job when it arrives. It holds no cost, so
/// [`Model::predict`] cannot read one.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Features {
    /// Paths the change touches.
    pub footprint: Option<i64>,
    /// Commits on the change's head.
    pub commits: Option<i64>,
    /// Execution seconds of the change's latest passing pull-request CI run
    /// that ended before arrival.
    pub pr_ci_s: Option<i64>,
}

/// One feature of [`Features`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Feature {
    Footprint,
    Commits,
    PrCi,
}

impl Feature {
    pub const ALL: [Feature; 3] = [Feature::Footprint, Feature::Commits, Feature::PrCi];

    pub fn name(self) -> &'static str {
        match self {
            Feature::Footprint => "footprint",
            Feature::Commits => "commits",
            Feature::PrCi => "pr-ci",
        }
    }

    fn of(self, f: &Features) -> Option<i64> {
        match self {
            Feature::Footprint => f.footprint,
            Feature::Commits => f.commits,
            Feature::PrCi => f.pr_ci_s,
        }
    }
}

/// One training row: a job's features and the cost it turned out to have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    pub features: Features,
    pub cost_s: i64,
}

/// Training was refused: fewer rows than [`FOLDS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooFewSamples(pub usize);

impl fmt::Display for TooFewSamples {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} training rows, need at least {FOLDS}", self.0)
    }
}

impl std::error::Error for TooFewSamples {}

/// Median training cost per quartile bin of one feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Table {
    pub feature: Feature,
    /// The feature's training quartiles.
    pub cuts: [i64; 3],
    /// Predicted seconds, from the lowest bin to the highest.
    pub bins: [i64; 4],
}

/// Cross-validated mean absolute error of one candidate, seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Score {
    /// `None` is the plain median.
    pub feature: Option<Feature>,
    pub mae_s: i64,
}

/// A fitted predictor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Model {
    /// Training cost quartiles; the middle one is the fallback prediction.
    pub cost_cuts: [i64; 3],
    /// `None` when no feature beat the plain median.
    pub table: Option<Table>,
    pub scores: Vec<Score>,
    pub trained_on: usize,
}

fn cost_cuts(rows: &[Sample]) -> [i64; 3] {
    quartiles(rows.iter().map(|s| s.cost_s).collect())
}

fn bin(value: i64, cuts: [i64; 3]) -> usize {
    cuts.iter().filter(|c| value > **c).count()
}

impl Table {
    fn fit(feature: Feature, rows: &[Sample]) -> Table {
        let known: Vec<(i64, i64)> = rows
            .iter()
            .filter_map(|s| Some((feature.of(&s.features)?, s.cost_s)))
            .collect();
        let cuts = quartiles(known.iter().map(|(v, _)| *v).collect());
        let [_, fallback, _] = cost_cuts(rows);
        let bins = std::array::from_fn(|b| {
            let costs: Vec<i64> = known
                .iter()
                .filter(|(v, _)| bin(*v, cuts) == b)
                .map(|(_, c)| *c)
                .collect();
            match costs.is_empty() {
                true => fallback,
                false => quartiles(costs)[1],
            }
        });
        Table {
            feature,
            cuts,
            bins,
        }
    }

    fn predict(&self, f: &Features) -> Option<i64> {
        let value = self.feature.of(f)?;
        self.bins.get(bin(value, self.cuts)).copied()
    }
}

/// Mean absolute error of `predict` over `rows`, seconds, rounded down.
pub fn mean_abs_error(rows: &[Sample], predict: impl Fn(&Features) -> i64) -> i64 {
    let total: i64 = rows
        .iter()
        .map(|s| (predict(&s.features) - s.cost_s).abs())
        .sum();
    total / i64::try_from(rows.len()).unwrap_or(i64::MAX).max(1)
}

fn predict_with(table: Option<&Table>, fallback: i64, f: &Features) -> i64 {
    table.and_then(|t| t.predict(f)).unwrap_or(fallback)
}

fn cross_validate(feature: Option<Feature>, rows: &[Sample]) -> Score {
    let fold = |i: usize| i * FOLDS / rows.len().max(1);
    let total: i64 = (0..FOLDS)
        .map(|k| {
            let part = |held: bool| -> Vec<Sample> {
                rows.iter()
                    .enumerate()
                    .filter(|(i, _)| (fold(*i) == k) == held)
                    .map(|(_, s)| *s)
                    .collect()
            };
            let (train, held) = (part(false), part(true));
            let [_, fallback, _] = cost_cuts(&train);
            let table = feature.map(|f| Table::fit(f, &train));
            let error =
                |s: &Sample| (predict_with(table.as_ref(), fallback, &s.features) - s.cost_s).abs();
            held.iter().map(error).sum::<i64>()
        })
        .sum();
    Score {
        feature,
        mae_s: total / i64::try_from(rows.len()).unwrap_or(i64::MAX).max(1),
    }
}

impl Model {
    /// Learns from `rows` only. A feature is used when its cross-validated
    /// error is strictly below the plain median's; ties keep the earlier one.
    pub fn fit(rows: &[Sample]) -> Result<Model, TooFewSamples> {
        if rows.len() < FOLDS {
            return Err(TooFewSamples(rows.len()));
        }
        let scores: Vec<Score> = std::iter::once(None)
            .chain(Feature::ALL.map(Some))
            .map(|f| cross_validate(f, rows))
            .collect();
        let best = scores
            .iter()
            .min_by_key(|s| s.mae_s)
            .and_then(|s| s.feature);
        Ok(Model {
            cost_cuts: cost_cuts(rows),
            table: best.map(|f| Table::fit(f, rows)),
            scores,
            trained_on: rows.len(),
        })
    }

    /// Predicted cost, seconds. A job without the feature gets the median.
    pub fn predict(&self, f: &Features) -> i64 {
        predict_with(self.table.as_ref(), self.cost_cuts[1], f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(footprint: i64, pr_ci_s: i64, cost_s: i64) -> Sample {
        Sample {
            features: Features {
                footprint: Some(footprint),
                commits: None,
                pr_ci_s: Some(pr_ci_s),
            },
            cost_s,
        }
    }

    /// Cost follows PR CI exactly; footprint alternates and says nothing.
    fn informative() -> Vec<Sample> {
        (0..64)
            .map(|i| sample(i % 2, 100 * (i % 4 + 1), 1000 * (i % 4 + 1)))
            .collect()
    }

    #[test]
    fn learns_the_feature_that_carries_the_cost() {
        let model = Model::fit(&informative()).unwrap();
        let table = model.table.unwrap();
        assert_eq!(table.feature, Feature::PrCi);
        assert_eq!(table.bins, [1000, 2000, 3000, 4000]);
        assert_eq!(model.predict(&sample(0, 400, 0).features), 4000);
        // Outside the training range: the nearest bin.
        assert_eq!(model.predict(&sample(0, 9_999, 0).features), 4000);
    }

    #[test]
    fn a_constant_feature_falls_back_to_the_median() {
        let rows: Vec<Sample> = (0..32).map(|i| sample(5, 5, 100 + i)).collect();
        let model = Model::fit(&rows).unwrap();
        assert_eq!(model.table, None);
        assert_eq!(model.predict(&rows[0].features), model.cost_cuts[1]);
    }

    #[test]
    fn a_missing_feature_falls_back_to_the_median() {
        let model = Model::fit(&informative()).unwrap();
        assert_eq!(model.predict(&Features::default()), model.cost_cuts[1]);
    }

    #[test]
    fn refuses_too_few_rows() {
        assert_eq!(
            Model::fit(&informative()[..FOLDS - 1]),
            Err(TooFewSamples(FOLDS - 1))
        );
        assert!(Model::fit(&informative()[..FOLDS]).is_ok());
    }

    #[test]
    fn mean_abs_error_averages_both_signs() {
        let rows = [sample(0, 0, 90), sample(0, 0, 130)];
        assert_eq!(mean_abs_error(&rows, |_| 100), 20);
        assert_eq!(mean_abs_error(&[], |_| 100), 0);
    }
}
