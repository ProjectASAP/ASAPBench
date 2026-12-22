use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SeriesValue {
    Absent,
    WithoutNumber,
    Number(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SeriesMissingPoints {
    #[default]
    DropSeries,
    DropPoints,
}

impl SeriesMissingPoints {
    pub fn name(self) -> &'static str {
        match self {
            SeriesMissingPoints::DropSeries => "drop-series",
            SeriesMissingPoints::DropPoints => "drop-points",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesFidelity {
    pub series_missing_points: SeriesMissingPoints,
    pub truth_series: u64,
    pub scored_series: u64,
    pub truth_points: u64,
    pub answered_points: u64,
    #[serde(with = "number_or_infinity")]
    pub correlation: Option<f64>,
    #[serde(with = "number_or_infinity")]
    pub l1: Option<f64>,
    #[serde(with = "number_or_infinity")]
    pub l2: Option<f64>,
    #[serde(with = "number_or_infinity")]
    pub mean_absolute_percentage_error: Option<f64>,
    #[serde(with = "number_or_infinity")]
    pub root_mean_square_percentage_error: Option<f64>,
}

pub const SERIES_FIDELITY_CSV_HEADER: &str = "series_missing_points,truth_series,scored_series,truth_points,answered_points,correlation,l1,l2,mean_absolute_percentage_error,root_mean_square_percentage_error";

impl SeriesFidelity {
    pub fn csv_fields(&self) -> String {
        let field = |value: Option<f64>| value.map(|v| v.to_string()).unwrap_or_default();
        format!(
            "{},{},{},{},{},{},{},{},{},{}",
            self.series_missing_points.name(),
            self.truth_series,
            self.scored_series,
            self.truth_points,
            self.answered_points,
            field(self.correlation),
            field(self.l1),
            field(self.l2),
            field(self.mean_absolute_percentage_error),
            field(self.root_mean_square_percentage_error)
        )
    }
}

#[derive(Debug, Clone, Default)]
struct SeriesSums {
    truth_points: u64,
    gap: bool,
    last_slot: u64,
    slots_answered: u64,
    points: u64,
    truth_mean: f64,
    answer_mean: f64,
    truth_squared_deviations: f64,
    answer_squared_deviations: f64,
    deviation_products: f64,
    l1: f64,
    l2: f64,
    nonzero_truth_points: u64,
    absolute_relative_errors: f64,
    squared_relative_errors: f64,
    zero_truth_answer_differs: bool,
}

struct SeriesScores {
    correlation: f64,
    l1: f64,
    l2: f64,
    mean_absolute_percentage_error: f64,
    root_mean_square_percentage_error: f64,
}

impl SeriesSums {
    fn add(&mut self, slot: u64, truth: f64, answer: f64) {
        if self.last_slot != slot {
            self.last_slot = slot;
            self.slots_answered += 1;
        }
        self.points += 1;
        let n = self.points as f64;
        let truth_deviation = truth - self.truth_mean;
        self.truth_mean += truth_deviation / n;
        let answer_deviation = answer - self.answer_mean;
        self.answer_mean += answer_deviation / n;
        self.truth_squared_deviations += truth_deviation * (truth - self.truth_mean);
        self.answer_squared_deviations += answer_deviation * (answer - self.answer_mean);
        self.deviation_products += truth_deviation * (answer - self.answer_mean);
        let difference = truth - answer;
        if truth != answer {
            if truth == 0.0 {
                self.l1 += f64::INFINITY;
                self.l2 += f64::INFINITY;
            } else {
                self.l1 += difference.abs() / truth.abs();
                self.l2 += difference * difference / truth.abs();
            }
        }
        if truth != 0.0 {
            let relative = difference / truth;
            self.nonzero_truth_points += 1;
            self.absolute_relative_errors += relative.abs();
            self.squared_relative_errors += relative * relative;
        } else if answer != truth {
            self.zero_truth_answer_differs = true;
        }
    }

    fn scores(&self, slots: u64, missing_points: SeriesMissingPoints) -> Option<SeriesScores> {
        if self.truth_points == 0 || self.points == 0 {
            return None;
        }
        let complete = !self.gap && self.slots_answered == slots;
        if missing_points == SeriesMissingPoints::DropSeries && !complete {
            return None;
        }
        let correlation =
            if self.truth_squared_deviations == 0.0 || self.answer_squared_deviations == 0.0 {
                f64::NAN
            } else {
                (self.deviation_products
                    / (self.truth_squared_deviations * self.answer_squared_deviations).sqrt())
                .clamp(-1.0, 1.0)
            };
        let (mean_absolute_percentage_error, root_mean_square_percentage_error) =
            if self.nonzero_truth_points == 0 {
                let all_zero = if self.zero_truth_answer_differs {
                    f64::INFINITY
                } else {
                    0.0
                };
                (all_zero, all_zero)
            } else {
                let n = self.nonzero_truth_points as f64;
                (
                    self.absolute_relative_errors / n * 100.0,
                    (self.squared_relative_errors / n).sqrt() * 100.0,
                )
            };
        Some(SeriesScores {
            correlation,
            l1: self.l1,
            l2: self.l2,
            mean_absolute_percentage_error,
            root_mean_square_percentage_error,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SeriesFidelityTally<K: Ord> {
    slots: u64,
    slot_started: bool,
    series: BTreeMap<K, SeriesSums>,
}

impl<K: Ord> Default for SeriesFidelityTally<K> {
    fn default() -> Self {
        SeriesFidelityTally {
            slots: 0,
            slot_started: true,
            series: BTreeMap::new(),
        }
    }
}

impl<K: Ord> SeriesFidelityTally<K> {
    pub fn start_slot(&mut self) {
        self.slot_started = true;
    }

    pub fn add(&mut self, key: K, truth: SeriesValue, answer: SeriesValue) {
        if self.slot_started {
            self.slots += 1;
            self.slot_started = false;
        }
        let slot = self.slots;
        let sums = self.series.entry(key).or_default();
        if truth != SeriesValue::Absent {
            sums.truth_points += 1;
        }
        match (truth, answer) {
            (SeriesValue::Number(truth), SeriesValue::Number(answer)) => {
                sums.add(slot, truth, answer)
            }
            _ => sums.gap = true,
        }
    }

    pub fn finish(&self, missing_points: SeriesMissingPoints) -> Option<SeriesFidelity> {
        let truth_series = self.series.values().filter(|s| s.truth_points > 0).count();
        if truth_series == 0 {
            return None;
        }
        let scored: Vec<SeriesScores> = self
            .series
            .values()
            .filter_map(|s| s.scores(self.slots, missing_points))
            .collect();
        let divisor = match missing_points {
            SeriesMissingPoints::DropSeries => truth_series,
            SeriesMissingPoints::DropPoints => scored.len(),
        };
        let mean = |score: fn(&SeriesScores) -> f64| -> Option<f64> {
            if scored.is_empty() {
                return None;
            }
            let total = scored
                .iter()
                .fold(0.0, |total, s| total + score(s) / divisor as f64);
            (!total.is_nan()).then_some(total)
        };
        Some(SeriesFidelity {
            series_missing_points: missing_points,
            truth_series: truth_series as u64,
            scored_series: scored.len() as u64,
            truth_points: self.series.values().map(|s| s.truth_points).sum(),
            answered_points: self.series.values().map(|s| s.points).sum(),
            correlation: mean(|s| s.correlation),
            l1: mean(|s| s.l1),
            l2: mean(|s| s.l2),
            mean_absolute_percentage_error: mean(|s| s.mean_absolute_percentage_error),
            root_mean_square_percentage_error: mean(|s| s.root_mean_square_percentage_error),
        })
    }
}

mod number_or_infinity {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Option<f64>, serializer: S) -> Result<S::Ok, S::Error> {
        match value {
            Some(v) if *v == f64::INFINITY => serializer.serialize_str("inf"),
            Some(v) if *v == f64::NEG_INFINITY => serializer.serialize_str("-inf"),
            Some(v) => serializer.serialize_f64(*v),
            None => serializer.serialize_none(),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Written {
        Number(f64),
        Text(String),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<f64>, D::Error> {
        match Option::<Written>::deserialize(deserializer)? {
            None => Ok(None),
            Some(Written::Number(v)) => Ok(Some(v)),
            Some(Written::Text(text)) => match text.as_str() {
                "inf" => Ok(Some(f64::INFINITY)),
                "-inf" => Ok(Some(f64::NEG_INFINITY)),
                _ => Err(D::Error::custom(format!(
                    "expected a number, inf or -inf, not {text}"
                ))),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(got: Option<f64>, want: f64) {
        let got = got.expect("a value");
        assert!(
            (got - want).abs() <= 1e-12 * want.abs().max(1.0),
            "got {got}, want {want}"
        );
    }

    fn one_series(truth: &[f64], answer: &[f64]) -> SeriesFidelity {
        let mut tally = SeriesFidelityTally::default();
        for (t, a) in truth.iter().zip(answer) {
            tally.start_slot();
            tally.add("s", SeriesValue::Number(*t), SeriesValue::Number(*a));
        }
        tally
            .finish(SeriesMissingPoints::DropSeries)
            .expect("a truth series")
    }

    #[test]
    fn hand_computed_series() {
        let f = one_series(&[1.0, 2.0, 3.0], &[3.0, 2.0, 1.0]);
        assert_eq!((f.truth_series, f.scored_series), (1, 1));
        close(f.correlation, -1.0);
        close(f.l1, 2.0 + 0.0 + 2.0 / 3.0);
        close(f.l2, 4.0 + 0.0 + 4.0 / 3.0);
        close(
            f.mean_absolute_percentage_error,
            (2.0 + 0.0 + 2.0 / 3.0) / 3.0 * 100.0,
        );
        close(
            f.root_mean_square_percentage_error,
            ((4.0 + 0.0 + 4.0 / 9.0) / 3.0_f64).sqrt() * 100.0,
        );

        let f = one_series(&[1.0, 2.0, 3.0], &[1.0, 2.0, 4.0]);
        close(f.correlation, 9.0 / 84.0_f64.sqrt());
        close(f.l1, 1.0 / 3.0);
        close(f.l2, 1.0 / 3.0);
        close(f.mean_absolute_percentage_error, 100.0 / 9.0);
        close(
            f.root_mean_square_percentage_error,
            (1.0 / 27.0_f64).sqrt() * 100.0,
        );
    }

    #[test]
    fn constant_or_single_point_series_has_no_correlation() {
        let f = one_series(&[5.0, 5.0, 5.0], &[5.0, 5.0, 5.0]);
        assert_eq!(f.correlation, None);
        assert_eq!(f.l1, Some(0.0));
        assert_eq!(f.l2, Some(0.0));
        assert_eq!(f.mean_absolute_percentage_error, Some(0.0));
        assert_eq!(f.root_mean_square_percentage_error, Some(0.0));

        let f = one_series(&[1.0, 2.0, 3.0], &[4.0, 4.0, 4.0]);
        assert_eq!(f.correlation, None);
        close(f.l1, 3.0 + 1.0 + 1.0 / 3.0);

        let f = one_series(&[2.0], &[3.0]);
        assert_eq!(f.correlation, None);
        close(f.mean_absolute_percentage_error, 50.0);
    }

    #[test]
    fn zero_truth_points() {
        let f = one_series(&[0.0, 2.0, 0.0], &[0.0, 1.0, 1.0]);
        close(f.correlation, 0.5);
        assert_eq!(f.l1, Some(f64::INFINITY));
        assert_eq!(f.l2, Some(f64::INFINITY));
        close(f.mean_absolute_percentage_error, 50.0);
        close(f.root_mean_square_percentage_error, 50.0);

        let f = one_series(&[0.0, 0.0], &[0.0, 0.0]);
        assert_eq!(f.correlation, None);
        assert_eq!(f.l1, Some(0.0));
        assert_eq!(f.mean_absolute_percentage_error, Some(0.0));
        assert_eq!(f.root_mean_square_percentage_error, Some(0.0));

        let f = one_series(&[0.0, 0.0], &[0.0, 1.0]);
        assert_eq!(f.l1, Some(f64::INFINITY));
        assert_eq!(f.mean_absolute_percentage_error, Some(f64::INFINITY));
        assert_eq!(f.root_mean_square_percentage_error, Some(f64::INFINITY));
    }

    #[test]
    fn a_series_with_a_missing_point_is_skipped_but_counted() {
        let mut tally = SeriesFidelityTally::default();
        let n = SeriesValue::Number;
        tally.start_slot();
        tally.add("a", n(1.0), n(1.0));
        tally.add("b", n(1.0), n(2.0));
        tally.add("only-answer", SeriesValue::Absent, n(9.0));
        tally.start_slot();
        tally.add("a", n(2.0), SeriesValue::Absent);
        tally.add("b", n(2.0), n(2.0));
        tally.add("late", n(5.0), n(5.0));
        tally.start_slot();
        tally.add("a", n(3.0), n(3.0));
        tally.add("b", n(3.0), n(6.0));
        tally.add("late", n(6.0), n(6.0));
        tally.add("text", SeriesValue::WithoutNumber, n(1.0));
        let f = tally.finish(SeriesMissingPoints::DropSeries).unwrap();
        assert_eq!((f.truth_series, f.scored_series), (4, 1));
        let b = one_series(&[1.0, 2.0, 3.0], &[2.0, 2.0, 6.0]);
        close(f.correlation, b.correlation.unwrap() / 4.0);
        close(f.l1, (1.0 + 0.0 + 1.0) / 4.0);
        close(f.l2, (1.0 + 0.0 + 3.0) / 4.0);
        close(f.mean_absolute_percentage_error, 200.0 / 3.0 / 4.0);
    }

    #[test]
    fn a_constant_series_leaves_the_query_without_correlation() {
        let mut tally = SeriesFidelityTally::default();
        let n = SeriesValue::Number;
        for (flat, moving) in [(1.0, 1.0), (1.0, 2.0)] {
            tally.start_slot();
            tally.add("flat", n(flat), n(flat));
            tally.add("moving", n(moving), n(moving * 2.0));
        }
        let f = tally.finish(SeriesMissingPoints::DropSeries).unwrap();
        assert_eq!(f.correlation, None);
        close(f.l1, (0.0 + 1.0 + 1.0) / 2.0);
    }

    #[test]
    fn several_points_of_one_series_in_one_slot() {
        let mut tally = SeriesFidelityTally::default();
        let n = SeriesValue::Number;
        tally.start_slot();
        tally.add("s", n(1.0), n(1.0));
        tally.add("s", n(2.0), n(3.0));
        tally.start_slot();
        tally.add("s", n(4.0), n(4.0));
        let f = tally.finish(SeriesMissingPoints::DropSeries).unwrap();
        assert_eq!(f.scored_series, 1);
        close(f.l1, 0.5);
    }

    #[test]
    fn a_slot_where_neither_side_has_a_series_is_not_counted() {
        let mut tally = SeriesFidelityTally::default();
        let n = SeriesValue::Number;
        tally.start_slot();
        tally.start_slot();
        tally.add("s", n(1.0), n(1.0));
        tally.start_slot();
        tally.start_slot();
        tally.add("s", n(2.0), n(4.0));
        tally.start_slot();
        let f = tally.finish(SeriesMissingPoints::DropSeries).unwrap();
        assert_eq!(f.scored_series, 1);
        close(f.l1, 1.0);
        close(f.correlation, 1.0);
    }

    #[test]
    fn nothing_scored_or_no_truth() {
        let mut tally = SeriesFidelityTally::default();
        tally.start_slot();
        tally.add("s", SeriesValue::Number(1.0), SeriesValue::Absent);
        let f = tally.finish(SeriesMissingPoints::DropSeries).unwrap();
        assert_eq!((f.truth_series, f.scored_series), (1, 0));
        assert_eq!(f.l1, None);
        assert_eq!(f.correlation, None);

        let mut tally = SeriesFidelityTally::default();
        tally.start_slot();
        tally.add("s", SeriesValue::Absent, SeriesValue::Number(1.0));
        assert_eq!(tally.finish(SeriesMissingPoints::DropSeries), None);
        assert_eq!(
            SeriesFidelityTally::<&str>::default().finish(SeriesMissingPoints::DropSeries),
            None
        );
    }

    #[test]
    fn dropping_missing_points_scores_a_series_on_the_points_both_sides_answered() {
        let mut tally = SeriesFidelityTally::default();
        let n = SeriesValue::Number;
        for (slot, (truth, a, b)) in [
            (1.0, Some(1.0), None),
            (2.0, None, None),
            (4.0, Some(6.0), None),
        ]
        .into_iter()
        .enumerate()
        {
            tally.start_slot();
            tally.add("a", n(truth), a.map_or(SeriesValue::Absent, n));
            tally.add("never-answered", n(truth), b.map_or(SeriesValue::Absent, n));
            tally.add("complete", n(truth), n(truth + 1.0));
            if slot == 0 {
                tally.add("only-answer", SeriesValue::Absent, n(9.0));
            }
        }
        let kept = tally.finish(SeriesMissingPoints::DropPoints).unwrap();
        assert_eq!(kept.series_missing_points, SeriesMissingPoints::DropPoints);
        assert_eq!((kept.truth_series, kept.scored_series), (3, 2));
        assert_eq!((kept.truth_points, kept.answered_points), (9, 5));
        close(kept.correlation, 1.0);
        close(kept.l1, (0.5 + 1.75) / 2.0);
        close(kept.l2, (1.0 + 1.75) / 2.0);
        close(
            kept.mean_absolute_percentage_error,
            (25.0 + 175.0 / 3.0) / 2.0,
        );

        let whole = tally.finish(SeriesMissingPoints::DropSeries).unwrap();
        assert_eq!((whole.truth_series, whole.scored_series), (3, 1));
        assert_eq!((whole.truth_points, whole.answered_points), (9, 5));
        close(whole.l1, 1.75 / 3.0);
    }

    #[test]
    fn without_missing_points_both_settings_score_alike() {
        let mut tally = SeriesFidelityTally::default();
        let n = SeriesValue::Number;
        for (truth, answer) in [(1.0, 3.0), (2.0, 2.0), (3.0, 1.0)] {
            tally.start_slot();
            tally.add("a", n(truth), n(answer));
            tally.add("b", n(truth), n(truth));
        }
        let whole = tally.finish(SeriesMissingPoints::DropSeries).unwrap();
        let kept = tally.finish(SeriesMissingPoints::DropPoints).unwrap();
        assert_eq!(whole.truth_points, whole.answered_points);
        assert_eq!(
            SeriesFidelity {
                series_missing_points: SeriesMissingPoints::DropSeries,
                ..kept
            },
            whole
        );
    }

    #[test]
    fn infinity_is_written_as_text_in_json() {
        let f = one_series(&[0.0, 2.0], &[1.0, 2.0]);
        let text = serde_json::to_string(&f).unwrap();
        assert!(text.contains("\"l1\":\"inf\""), "{text}");
        assert!(text.contains("\"correlation\":"), "{text}");
        let back: SeriesFidelity = serde_json::from_str(&text).unwrap();
        assert_eq!(back, f);
        assert_eq!(f.csv_fields().split(',').nth(6), Some("inf"));
    }
}
