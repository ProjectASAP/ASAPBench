//! Labelled time series: `series_num` series, each with one value per sample
//! interval over a duration.
//!
//! A series is a set of `(label name, label value)` pairs. Each label has a
//! cardinality, the number of values it can take, and a Zipf skewness over
//! those values, so a skewed label puts most series on its first few values.
//! Every series draws its values independently from the same
//! [`DataDistribution`]; in counter mode the emitted value is the running sum
//! of the draws, the way a Prometheus counter grows.
//!
//! ```
//! use aqpbm_datagen::{
//!     DataDistribution, ParetoParameter, SeriesLabelSpec, TimeSeriesDescription,
//! };
//!
//! let description = TimeSeriesDescription {
//!     // 50 series over `host` (100 values, uniform) x `endpoint` (8 values,
//!     // Zipf 1.1, so `endpoint_0` is the most common).
//!     labels: vec![
//!         SeriesLabelSpec { name: "host".into(), cardinality: 100, skewness: 0.0 },
//!         SeriesLabelSpec { name: "endpoint".into(), cardinality: 8, skewness: 1.1 },
//!     ],
//!     series_num: 50,
//!     start_ms: 1_700_000_000_000,
//!     // One sample every 10 s for 60 s: 6 samples per series.
//!     sample_interval_ms: 10_000,
//!     duration_ms: 60_000,
//!     // Heavy-tailed latencies of at least 1 ms. The distribution's own seed
//!     // is mixed with `seed` below; 0 leaves `seed` in charge.
//!     value_distribution: DataDistribution::Pareto(ParetoParameter {
//!         alpha: 1.5,
//!         scale: 1.0,
//!         seed: 0,
//!     }),
//!     counter: false,
//!     seed: 42,
//! };
//! let generated = description.generate().unwrap();
//! assert_eq!(generated.labels.len(), 50);
//!
//! let mut samples = 0;
//! for sample in generated.samples() {
//!     // Only a counter can fail (its sum passed 2^53); this one is plain.
//!     let (labels, timestamp_ms, value) = sample.unwrap();
//!     // labels: [("host", "host_17"), ("endpoint", "endpoint_0")], in
//!     // `description.labels` order.
//!     assert_eq!(labels[0].0, "host");
//!     assert!((timestamp_ms - 1_700_000_000_000) % 10_000 == 0);
//!     assert!(value >= 1.0);
//!     samples += 1;
//! }
//! assert_eq!(samples, 50 * 6);
//! ```

use std::collections::HashSet;

use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use serde::{Deserialize, Serialize};

use crate::dist::{DataDistribution, Sampler, ZipfParameter};
use crate::error::{bad, DataGenError};
use crate::rule::MonotonicAcc;
use crate::table::splitmix64;

/// One label of a series: its name, how many values it takes, and how skewed
/// the draws are over those values.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesLabelSpec {
    /// The label name, such as `host`.
    pub name: String,
    /// How many values the label takes: `{name}_0` to `{name}_{cardinality-1}`.
    pub cardinality: u64,
    /// Zipf skewness of each draw over the values, by index: a draw picks value
    /// `i` with probability `∝ (i + 1)^-skewness`. `0.0`, the default, is
    /// uniform. The skew is that of the draws, not of the series returned:
    /// series are distinct label sets, so once a heavy set is taken the next
    /// series must use another one. With 200 series over `code` (5 values,
    /// skewness 1.5) x `host` (1000 values), about 57% of the series carry
    /// `code_0`, as one draw would; as `series_num` approaches the product of
    /// the cardinalities the series approach uniform, and at the product every
    /// label set is used once.
    #[serde(default)]
    pub skewness: f64,
}

/// What to generate: which series, at which timestamps, with which values.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimeSeriesDescription {
    /// The labels every series carries, in output order.
    pub labels: Vec<SeriesLabelSpec>,
    /// How many distinct series (distinct label sets) to generate. At most the
    /// product of the label cardinalities.
    pub series_num: u64,
    /// The start of the generated window, in milliseconds (default 0). The
    /// first sample is one interval after it.
    #[serde(default)]
    pub start_ms: i64,
    /// Milliseconds between two samples of one series.
    pub sample_interval_ms: u64,
    /// Milliseconds covered. Samples sit at `start_ms + k * sample_interval_ms`
    /// for every `k >= 1` with `k * sample_interval_ms <= duration_ms`, the
    /// grid of [`sample_offsets_ms`]. At least one interval.
    pub duration_ms: u64,
    /// The distribution each series draws its values from, independently of
    /// the other series. Its own seed is mixed with `seed` for the values
    /// (`seed ^ value_distribution.seed`), so changing either changes every
    /// value; at 0 it leaves `seed` alone in charge.
    pub value_distribution: DataDistribution,
    /// Counter mode: the value at sample `k` is the sum of the first `k + 1`
    /// draws, each floored at zero, so the series never decreases. A sum past
    /// 2^53, where an `f64` stops counting by ones, is an error item from
    /// [`GeneratedTimeSeries::samples`].
    #[serde(default)]
    pub counter: bool,
    /// Fixes the label sets and, mixed with `value_distribution`'s seed, every
    /// value: the same description generates the same series.
    pub seed: u64,
}

/// The generated series. Values are drawn lazily by [`GeneratedTimeSeries::samples`].
pub struct GeneratedTimeSeries {
    /// Each series' label set, as `(name, value)` pairs in
    /// [`TimeSeriesDescription::labels`] order. Series `i` is `labels[i]`.
    pub labels: Vec<Vec<(String, String)>>,
    /// The description the series were generated from; `samples` reads the
    /// timestamps, counter mode and seeds from it.
    description: TimeSeriesDescription,
    /// `description.value_distribution`'s sampler, built once.
    sampler: Sampler,
}

/// The values of a series at any time, from
/// [`TimeSeriesDescription::values_by_time`].
pub struct ValuesByTime {
    sampler: Sampler,
    seed: u64,
    start_ms: i64,
    sample_interval_ms: u64,
    counting: Counting,
}

/// What a sample's value is made of.
enum Counting {
    /// One draw.
    Draw,
    /// This much for every sample so far, and one draw.
    Step(f64),
    /// The sum of one increase per sample so far.
    Increases(Increases),
}

/// How many different increases a counter has ([`Increases`]).
const INCREASES: usize = 1 << 16;

/// Increases whose sum over any number of samples takes few reads, so that a
/// counter's value needs no earlier value.
///
/// All series share one circle of [`INCREASES`] draws. A series goes through it
/// in two walks at once: one gives the increases of its even samples, the other
/// those of its odd samples. A walk starts each round at another place, a
/// function of the series, the walk and the round. With one walk, about 15 of
/// 1,000,000 series would start at each place and grow alike; two walks have
/// 2^32 pairs of places.
///
/// A round always adds the same total, so the sum of a walk is that total for
/// each full round, and a part of the circle.
struct Increases {
    /// `sums[i]` is the sum of the first `i` increases. Whole numbers, which an
    /// `f64` adds without rounding up to 2^53.
    sums: Vec<f64>,
}

impl Increases {
    /// The sum of the increases of samples 0 to `sample`; `stream` is the
    /// series' seed.
    fn sum(&self, stream: u64, sample: u64) -> f64 {
        let even = self.sum_of_walk(series_stream_seed(stream, 0), sample / 2 + 1);
        let odd = self.sum_of_walk(series_stream_seed(stream, 1), sample.div_ceil(2));
        even + odd
    }

    /// The sum of the first `steps` increases of the walk with seed `walk`.
    fn sum_of_walk(&self, walk: u64, steps: u64) -> f64 {
        let round = steps / INCREASES as u64;
        let start = series_stream_seed(walk, round) as usize % INCREASES;
        let end = start + (steps % INCREASES as u64) as usize;
        let total = self.sums[INCREASES];
        let part = if end <= INCREASES {
            self.sums[end] - self.sums[start]
        } else {
            total - self.sums[start] + self.sums[end - INCREASES]
        };
        round as f64 * total + part
    }
}

impl ValuesByTime {
    /// Series `series`' value at `timestamp_ms`, the same for every time within
    /// one sample interval. A time before `start_ms` counts as `start_ms`.
    pub fn value(&self, series: u64, timestamp_ms: i64) -> f64 {
        let elapsed_ms = timestamp_ms.saturating_sub(self.start_ms).max(0) as u64;
        let sample = elapsed_ms / self.sample_interval_ms;
        let stream = series_stream_seed(self.seed, series);
        let draw = || {
            let mut rng = Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(stream, sample));
            self.sampler.sample(&mut rng)
        };
        match &self.counting {
            Counting::Draw => draw(),
            Counting::Step(step) => sample as f64 * step + draw(),
            Counting::Increases(increases) => increases.sum(stream, sample),
        }
    }
}

/// One sample: the series' label set, the timestamp in milliseconds, and the value.
pub type TimeSeriesSample<'a> = (&'a [(String, String)], i64, f64);

/// The seed of stream `stream`'s random generator under `seed`:
/// `splitmix64(seed ^ splitmix64(stream))`. Every generator in the workspace
/// seeds its per-series streams through this, so two generators that describe
/// the same series draw the same values. Example: series 3 of a description
/// whose value seed is 22 draws from `series_stream_seed(22, 3)`.
pub fn series_stream_seed(seed: u64, stream: u64) -> u64 {
    splitmix64(seed ^ splitmix64(stream))
}

/// Offsets in ms from the window start of one series' samples: one interval,
/// two intervals, ..., up to and including `duration_ms`. The samples cover
/// `(start, start + duration]`, the left-open window every evaluation uses, so
/// each sample falls in exactly one window of a grid of windows. Example:
/// interval 10_000 and duration 60_000 give 10_000, 20_000, ..., 60_000.
/// An interval of 0 gives no offsets.
pub fn sample_offsets_ms(sample_interval_ms: u64, duration_ms: u64) -> impl Iterator<Item = u64> {
    let count = duration_ms.checked_div(sample_interval_ms).unwrap_or(0);
    (1..=count).map(move |k| k * sample_interval_ms)
}

/// Label draws use one stream; series `i`'s values use stream `i`.
const LABEL_STREAM: u64 = u64::MAX;

/// Give up on finding distinct label sets after this many draws per series:
/// only a skew so steep that the tail values are almost never drawn gets here.
const DRAWS_PER_SERIES: u64 = 1000;

/// When the product of the cardinalities is at most this many times
/// `series_num`, label sets are chosen by weighted sampling without
/// replacement over every set instead of by repeated draws: for 1000 series
/// over 1000 sets, repeated draws would hunt for the last rare sets, while
/// sampling every set once is O(product) and always succeeds.
const WEIGHTED_SAMPLING_SETS_PER_SERIES: u64 = 4;

impl TimeSeriesDescription {
    /// Check the description without drawing anything.
    pub fn validate(&self) -> Result<(), DataGenError> {
        if self.series_num == 0 {
            return Err(bad("time series: series_num must be > 0".into()));
        }
        if self.sample_interval_ms == 0 || self.duration_ms == 0 {
            return Err(bad(format!(
                "time series: sample_interval_ms ({}) and duration_ms ({}) must be > 0",
                self.sample_interval_ms, self.duration_ms
            )));
        }
        if self.duration_ms < self.sample_interval_ms {
            return Err(bad(format!(
                "time series: duration_ms ({}) is shorter than one sample_interval_ms ({}), so no sample fits",
                self.duration_ms, self.sample_interval_ms
            )));
        }
        let last_offset = self
            .samples_per_series()
            .checked_mul(self.sample_interval_ms);
        if last_offset
            .and_then(|o| i64::try_from(o).ok())
            .and_then(|o| self.start_ms.checked_add(o))
            .is_none()
        {
            return Err(bad("time series: the last timestamp overflows i64".into()));
        }
        let mut names = HashSet::new();
        for label in &self.labels {
            if label.name.is_empty() || !names.insert(label.name.as_str()) {
                return Err(bad(format!(
                    "time series: label name '{}' is empty or used twice",
                    label.name
                )));
            }
            if label.cardinality == 0 {
                return Err(bad(format!(
                    "time series: label '{}' needs a cardinality > 0",
                    label.name
                )));
            }
            if !label.skewness.is_finite() || label.skewness < 0.0 {
                return Err(bad(format!(
                    "time series: label '{}' needs a finite skewness >= 0, got {}",
                    label.name, label.skewness
                )));
            }
        }
        if let Some(label_sets) = self.label_set_count() {
            if label_sets < self.series_num {
                return Err(bad(format!(
                    "time series: {} series asked for, but the label cardinalities allow only {label_sets} distinct label sets",
                    self.series_num,
                )));
            }
        }
        self.value_distribution.sampler().map(|_| ())
    }

    /// How many samples each series has: `floor(duration_ms / sample_interval_ms)`.
    pub fn samples_per_series(&self) -> u64 {
        self.duration_ms
            .checked_div(self.sample_interval_ms)
            .unwrap_or(0)
    }

    /// The product of the label cardinalities, or `None` past `u64::MAX`.
    fn label_set_count(&self) -> Option<u64> {
        self.labels
            .iter()
            .try_fold(1u64, |n, l| n.checked_mul(l.cardinality))
    }

    /// Draw the series' label sets. Values come later, from
    /// [`GeneratedTimeSeries::samples`].
    pub fn generate(&self) -> Result<GeneratedTimeSeries, DataGenError> {
        let labels = self
            .label_sets()?
            .iter()
            .map(|set| {
                self.labels
                    .iter()
                    .zip(set)
                    .map(|(label, i)| (label.name.clone(), format!("{}_{i}", label.name)))
                    .collect()
            })
            .collect();
        Ok(GeneratedTimeSeries {
            labels,
            sampler: self.value_distribution.sampler()?,
            description: self.clone(),
        })
    }

    /// Each series' label set as value indexes, in `labels` order: `[17, 0]`
    /// is `host_17`, `endpoint_0`.
    pub fn label_sets(&self) -> Result<Vec<Vec<u64>>, DataGenError> {
        self.validate()?;
        let mut rng =
            Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(self.seed, LABEL_STREAM));
        let weighted_label_sets = self.label_set_count().filter(|&n| {
            n <= self
                .series_num
                .saturating_mul(WEIGHTED_SAMPLING_SETS_PER_SERIES)
        });
        match weighted_label_sets {
            Some(label_sets) => Ok(self.weighted_label_sets(label_sets, &mut rng)),
            None => self.drawn_label_sets(&mut rng),
        }
    }

    /// The values as a function of the series and the time, for a generator
    /// that runs without end: two processes, started at any times, give the
    /// same value at the same timestamp. The values are not those of
    /// [`GeneratedTimeSeries::samples`], whose draws follow one another.
    /// `duration_ms` is not read.
    ///
    /// In counter mode, sample `k` is `k * b` plus a draw, `b` the
    /// distribution's upper bound, so it never decreases and grows by `b` per
    /// sample on average. That needs a distribution within `0..=b`: Zipf, or a
    /// Uniform from 0 or more.
    pub fn values_by_time(&self) -> Result<ValuesByTime, DataGenError> {
        self.validate()?;
        let counting = match (self.counter, &self.value_distribution) {
            (false, _) => Counting::Draw,
            (true, DataDistribution::Zipf(p)) => Counting::Step(p.population_size as f64),
            (true, DataDistribution::Uniform(p)) if p.lower_bound >= 0.0 => {
                Counting::Step(p.upper_bound)
            }
            (true, other) => {
                return Err(bad(format!(
                    "time series: a counter by time needs values from 0 to an upper bound, \
                     which this {} distribution does not give",
                    other.tag()
                )))
            }
        };
        self.by_time(counting)
    }

    /// Counters as [`Self::values_by_time`] gives them, whose *increases* per
    /// sample follow the distribution, each rounded to a whole number and
    /// floored at zero. In [`Self::values_by_time`]'s counter mode they do not:
    /// there nearly the whole increase is the same for every sample.
    ///
    /// The increases are [`INCREASES`] draws that every series takes in
    /// another order, so a tail rarer than that is cut off, and all series grow
    /// by the same total over twice that many samples. `counter` is not read.
    pub fn counters_by_time(&self) -> Result<ValuesByTime, DataGenError> {
        self.validate()?;
        let sampler = self.value_distribution.sampler()?;
        let seed = self.seed ^ self.value_distribution.seed();
        let mut rng = Xoshiro256PlusPlus::seed_from_u64(seed);
        let mut sums = vec![0.0];
        let mut sum = 0.0;
        for _ in 0..INCREASES {
            sum += sampler.sample(&mut rng).round().max(0.0);
            sums.push(sum);
        }
        if sum == 0.0 {
            return Err(bad(
                "time series: a counter grows by whole numbers, and every increase drawn \
                 rounds to 0"
                    .into(),
            ));
        }
        self.by_time(Counting::Increases(Increases { sums }))
    }

    fn by_time(&self, counting: Counting) -> Result<ValuesByTime, DataGenError> {
        Ok(ValuesByTime {
            sampler: self.value_distribution.sampler()?,
            seed: self.seed ^ self.value_distribution.seed(),
            start_ms: self.start_ms,
            sample_interval_ms: self.sample_interval_ms,
            counting,
        })
    }

    /// Label sets by repeated draws, keeping each new one, for `series_num`
    /// well below the number of label sets. Each label draws its value index
    /// from Zipf(cardinality, skewness).
    fn drawn_label_sets(
        &self,
        rng: &mut Xoshiro256PlusPlus,
    ) -> Result<Vec<Vec<u64>>, DataGenError> {
        let samplers = self
            .labels
            .iter()
            .map(|label| {
                DataDistribution::Zipf(ZipfParameter {
                    skewness: label.skewness,
                    population_size: label.cardinality,
                    seed: 0,
                })
                .sampler()
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut seen = HashSet::new();
        let mut sets = Vec::with_capacity(self.series_num as usize);
        let mut draws = 0u64;
        while (sets.len() as u64) < self.series_num {
            if draws >= self.series_num.saturating_mul(DRAWS_PER_SERIES) {
                return Err(bad(format!(
                    "time series: found {} distinct label sets in {draws} draws, short of \
                     series_num {}; lower the skewness or series_num",
                    sets.len(),
                    self.series_num
                )));
            }
            draws += 1;
            // Zipf ranks run 1..=cardinality; value `i` is rank `i + 1`.
            let set: Vec<u64> = samplers.iter().map(|s| s.sample(rng) as u64 - 1).collect();
            if seen.insert(set.clone()) {
                sets.push(set);
            }
        }
        Ok(sets)
    }

    /// Label sets by weighted sampling without replacement over all
    /// `label_sets` sets, the same distribution as [`Self::drawn_label_sets`]
    /// but in one pass that always succeeds. Set `(i, j, ...)` weighs
    /// `w = (i + 1)^-s_1 (j + 1)^-s_2 ...`, and the `series_num` sets with the
    /// largest key `u^(1/w)`, `u` uniform in (0, 1), win (Efraimidis and
    /// Spirakis), returned largest key first, the order sequential draws would
    /// pick them in. The key is compared as `ln(-ln u) - ln w`, smallest
    /// first, so a weight below the smallest `f64` still ranks.
    fn weighted_label_sets(&self, label_sets: u64, rng: &mut Xoshiro256PlusPlus) -> Vec<Vec<u64>> {
        // Set `code` lists its indexes in mixed radix, the last label fastest.
        let indexes = |code: u64| {
            let mut rest = code;
            let mut set = vec![0; self.labels.len()];
            for (slot, label) in set.iter_mut().zip(&self.labels).rev() {
                *slot = rest % label.cardinality;
                rest /= label.cardinality;
            }
            set
        };
        let mut keyed: Vec<(f64, u64)> = (0..label_sets)
            .map(|code| {
                let log_weight: f64 = self
                    .labels
                    .iter()
                    .zip(indexes(code))
                    .map(|(label, i)| -label.skewness * ((i + 1) as f64).ln())
                    .sum();
                let u: f64 = rng.random();
                ((-u.ln()).ln() - log_weight, code)
            })
            .collect();
        let series_num = self.series_num as usize;
        if series_num < keyed.len() {
            keyed.select_nth_unstable_by(series_num - 1, |a, b| a.0.total_cmp(&b.0));
            keyed.truncate(series_num);
        }
        keyed.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        keyed.into_iter().map(|(_, code)| indexes(code)).collect()
    }
}

impl GeneratedTimeSeries {
    /// Every sample of every series, time-major, on the grid of
    /// [`sample_offsets_ms`]: all series at the first
    /// timestamp in series order, then all at the second, and so on.
    /// Calling it again replays the same samples. Plain mode never fails; in
    /// counter mode, a running sum past 2^53 yields one `Err` naming the
    /// series and timestamp, and the iterator ends there.
    pub fn samples(&self) -> TimeSeriesSamples<'_> {
        TimeSeriesSamples {
            series: self,
            cursor: self.cursor(),
        }
    }

    /// The samples of [`GeneratedTimeSeries::samples`], from an iterator
    /// that owns the series, each as `(series index, timestamp ms, value)`;
    /// series `i`'s labels are `labels[i]` of the series. Example: a reader
    /// that cuts the samples into refresh chunks keeps this iterator, with
    /// no borrow to tie it to the series.
    pub fn into_samples(self) -> OwnedTimeSeriesSamples {
        OwnedTimeSeriesSamples {
            cursor: self.cursor(),
            series: self,
        }
    }

    pub fn samples_of_series(
        &self,
        series: std::ops::Range<usize>,
    ) -> Result<SeriesRangeSamples<'_>, DataGenError> {
        let series_num = self.description.series_num as usize;
        if series.start > series.end || series.end > series_num {
            return Err(bad(format!(
                "time series: series {}..{} is outside 0..{series_num}",
                series.start, series.end
            )));
        }
        Ok(SeriesRangeSamples {
            series: self,
            cursor: self.cursor_of(series),
        })
    }

    /// The position and random state of an iterator over the samples.
    fn cursor(&self) -> TimeSeriesCursor {
        self.cursor_of(0..self.labels.len())
    }

    fn cursor_of(&self, series: std::ops::Range<usize>) -> TimeSeriesCursor {
        let value_seed = self.description.seed ^ self.description.value_distribution.seed();
        let first = series.start;
        let streams: Vec<SeriesStream> = (series.start as u64..series.end as u64)
            .map(|i| SeriesStream {
                rng: Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(value_seed, i)),
                counter: self.description.counter.then(|| {
                    // Primed at zero: `MonotonicAcc` returns its start for the
                    // first push and adds every later draw floored at zero, so
                    // the first sample is the first draw floored at zero.
                    let mut acc = MonotonicAcc::new(0.0);
                    acc.push(0.0).expect("zero is in range");
                    acc
                }),
            })
            .collect();
        TimeSeriesCursor {
            sample_count: streams.len() as u64 * self.description.samples_per_series(),
            streams,
            first,
            next: 0,
        }
    }
}

struct SeriesStream {
    rng: Xoshiro256PlusPlus,
    counter: Option<MonotonicAcc>,
}

/// The iterator [`GeneratedTimeSeries::samples`] returns.
pub struct TimeSeriesSamples<'a> {
    series: &'a GeneratedTimeSeries,
    cursor: TimeSeriesCursor,
}

impl<'a> Iterator for TimeSeriesSamples<'a> {
    type Item = Result<TimeSeriesSample<'a>, DataGenError>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.cursor.next_sample(self.series)?;
        Some(item.map(|(index, timestamp_ms, value)| {
            (&self.series.labels[index][..], timestamp_ms, value)
        }))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let left = self.cursor.sample_count.saturating_sub(self.cursor.next) as usize;
        // A counter can end early on an error, so only plain mode knows the
        // exact count.
        let lower = if self.series.description.counter {
            0
        } else {
            left
        };
        (lower, Some(left))
    }
}

pub struct SeriesRangeSamples<'a> {
    series: &'a GeneratedTimeSeries,
    cursor: TimeSeriesCursor,
}

impl Iterator for SeriesRangeSamples<'_> {
    type Item = Result<(usize, i64, f64), DataGenError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.cursor.next_sample(self.series)
    }
}

/// The iterator [`GeneratedTimeSeries::into_samples`] returns.
pub struct OwnedTimeSeriesSamples {
    series: GeneratedTimeSeries,
    cursor: TimeSeriesCursor,
}

impl Iterator for OwnedTimeSeriesSamples {
    /// `(series index, timestamp ms, value)`.
    type Item = Result<(usize, i64, f64), DataGenError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.cursor.next_sample(&self.series)
    }
}

/// Where an iterator over the samples is: per series its random stream, and
/// the next sample's index. Private, so it only ever reads the series it was
/// made from.
struct TimeSeriesCursor {
    streams: Vec<SeriesStream>,
    first: usize,
    /// Samples in all: series times samples per series.
    sample_count: u64,
    /// Index of the next sample, time-major.
    next: u64,
}

impl TimeSeriesCursor {
    /// The next sample as `(series index, timestamp ms, value)`; `series` is
    /// the series the cursor came from.
    fn next_sample(
        &mut self,
        series: &GeneratedTimeSeries,
    ) -> Option<Result<(usize, i64, f64), DataGenError>> {
        if self.next >= self.sample_count {
            return None;
        }
        let series_num = self.streams.len() as u64;
        let (step, local) = (self.next / series_num, (self.next % series_num) as usize);
        let index = self.first + local;
        self.next += 1;
        let description = &series.description;
        let timestamp_ms =
            description.start_ms + ((step + 1) * description.sample_interval_ms) as i64;
        let stream = &mut self.streams[local];
        let draw = series.sampler.sample(&mut stream.rng);
        let value = match &mut stream.counter {
            Some(acc) => match acc.push(draw) {
                Ok(sum) => sum,
                Err(_) => {
                    self.next = self.sample_count;
                    return Some(Err(bad(format!(
                        "time series: the counter of series {index} passed 2^53 at timestamp \
                         {timestamp_ms} ms, past the range an f64 counts by ones; use a \
                         lighter-tailed value_distribution or a shorter duration"
                    ))));
                }
            },
            None => draw,
        };
        Some(Ok((index, timestamp_ms, value)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dist::{ParetoParameter, UniformParameter};
    use std::collections::HashMap;

    fn label(name: &str, cardinality: u64, skewness: f64) -> SeriesLabelSpec {
        SeriesLabelSpec {
            name: name.into(),
            cardinality,
            skewness,
        }
    }

    fn uniform(seed: u64) -> DataDistribution {
        DataDistribution::Uniform(UniformParameter {
            lower_bound: 0.0,
            upper_bound: 4.0,
            seed,
        })
    }

    fn description(counter: bool) -> TimeSeriesDescription {
        TimeSeriesDescription {
            labels: vec![label("host", 20, 0.0), label("code", 5, 1.5)],
            series_num: 30,
            start_ms: 1000,
            sample_interval_ms: 10,
            duration_ms: 95,
            value_distribution: uniform(0),
            counter,
            seed: 7,
        }
    }

    type OwnedSample = (Vec<(String, String)>, i64, f64);

    fn collect(d: &TimeSeriesDescription) -> Vec<OwnedSample> {
        d.generate()
            .unwrap()
            .samples()
            .map(|s| s.map(|(l, t, v)| (l.to_vec(), t, v)))
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// How many of the series carry `value` for label `position`.
    fn count(g: &GeneratedTimeSeries, position: usize, value: &str) -> usize {
        g.labels.iter().filter(|l| l[position].1 == value).count()
    }

    /// The owning iterator yields the samples of `samples()`, with the
    /// series index in place of the labels, in plain and counter mode.
    #[test]
    fn into_samples_yields_the_samples_by_series_index() {
        for counter in [false, true] {
            let d = description(counter);
            let generated = d.generate().unwrap();
            let labels = generated.labels.clone();
            let owned: Vec<OwnedSample> = generated
                .into_samples()
                .map(|s| s.map(|(i, t, v)| (labels[i].clone(), t, v)))
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(owned, collect(&d));
        }
    }

    #[test]
    fn samples_of_a_series_range_are_those_series_samples_in_the_full_order() {
        for counter in [false, true] {
            let generated = description(counter).generate().unwrap();
            let all: Vec<(usize, i64, f64)> = generated
                .samples_of_series(0..30)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let full: Vec<(usize, i64, f64)> = description(counter)
                .generate()
                .unwrap()
                .into_samples()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(all, full);
            let part: Vec<(usize, i64, f64)> = generated
                .samples_of_series(7..19)
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            let expected: Vec<(usize, i64, f64)> = full
                .into_iter()
                .filter(|(index, _, _)| (7..19).contains(index))
                .collect();
            assert_eq!(part, expected);
            assert!(generated.samples_of_series(5..5).unwrap().next().is_none());
        }
    }

    #[test]
    fn samples_of_a_series_range_outside_the_series_is_an_error() {
        let generated = description(false).generate().unwrap();
        assert!(generated.samples_of_series(25..31).is_err());
    }

    #[test]
    fn the_same_description_generates_the_same_samples_and_the_seed_changes_them() {
        let d = description(false);
        assert_eq!(collect(&d), collect(&d));
        let reseeded = TimeSeriesDescription {
            seed: 8,
            ..d.clone()
        };
        assert_ne!(collect(&d), collect(&reseeded));
    }

    /// Series `i`'s values come from stream `i` under `seed ^ value seed`: a
    /// value seed of 0 leaves `seed` alone in charge, and any other value seed
    /// changes every value but no label set.
    #[test]
    fn the_value_distributions_seed_is_mixed_into_the_values_only() {
        let d = description(false);
        let g = d.generate().unwrap();
        let sampler = d.value_distribution.sampler().unwrap();
        let first_values = |value_seed: u64| -> Vec<f64> {
            (0..30)
                .map(|i| {
                    let mut rng =
                        Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(value_seed, i));
                    sampler.sample(&mut rng)
                })
                .collect()
        };
        let first_step = |d: &TimeSeriesDescription| -> Vec<f64> {
            collect(d).iter().take(30).map(|s| s.2).collect()
        };
        assert_eq!(first_step(&d), first_values(7));

        let mixed = TimeSeriesDescription {
            value_distribution: uniform(3),
            ..d.clone()
        };
        assert_eq!(first_step(&mixed), first_values(7 ^ 3));
        assert_eq!(mixed.generate().unwrap().labels, g.labels);
        let (plain, reseeded) = (collect(&d), collect(&mixed));
        assert!(plain.iter().zip(&reseeded).all(|(a, b)| a.2 != b.2));
    }

    /// 30 distinct label sets, each sampled at 1010, 1020, ..., 1090 (95 ms
    /// holds 9 whole 10 ms intervals), time-major.
    #[test]
    fn every_series_is_distinct_and_sampled_on_the_interval() {
        let d = description(false);
        let samples = collect(&d);
        assert_eq!(samples.len(), 30 * 9);
        let mut by_series: HashMap<_, Vec<i64>> = HashMap::new();
        for (labels, t, v) in &samples {
            assert!((0.0..4.0).contains(v));
            assert_eq!(labels[0].0, "host");
            assert_eq!(labels[1].0, "code");
            by_series.entry(labels.clone()).or_default().push(*t);
        }
        assert_eq!(by_series.len(), 30);
        let expected: Vec<i64> = (1..10).map(|k| 1000 + 10 * k).collect();
        assert!(by_series.values().all(|ts| *ts == expected));
        assert!(samples.windows(2).all(|w| w[0].1 <= w[1].1));
    }

    /// 200 series over 5000 label sets: almost every draw is new, so the
    /// series keep the draw skew. Zipf 1.5 over 5 values gives `code_0`
    /// 1 / (1 + 2^-1.5 + 3^-1.5 + 4^-1.5 + 5^-1.5) = 57% of the draws, 114 of
    /// 200 series (standard deviation 7).
    #[test]
    fn far_below_the_label_set_count_the_series_keep_the_draw_skew() {
        let d = TimeSeriesDescription {
            labels: vec![label("host", 1000, 0.0), label("code", 5, 1.5)],
            series_num: 200,
            ..description(false)
        };
        let g = d.generate().unwrap();
        let head = count(&g, 1, "code_0");
        assert!((90..=138).contains(&head), "code_0 on {head} of 200");
        assert!(count(&g, 1, "code_4") < head / 4);
    }

    /// 100 of 200 label sets goes through weighted sampling without
    /// replacement: `code_0` has only 40 sets and most are taken, while the
    /// light `code_4` sets are mostly left.
    #[test]
    fn near_the_label_set_count_heavy_sets_are_taken_first() {
        let d = TimeSeriesDescription {
            labels: vec![label("host", 40, 0.0), label("code", 5, 1.5)],
            series_num: 100,
            ..description(false)
        };
        let g = d.generate().unwrap();
        let distinct: HashSet<_> = g.labels.iter().collect();
        assert_eq!(distinct.len(), 100);
        let (head, tail) = (count(&g, 1, "code_0"), count(&g, 1, "code_4"));
        assert!(head >= 30 && tail <= 15, "head {head} tail {tail}");
    }

    /// Asking for every label set returns each one once, however steep the
    /// skew: 50 x 20 values at skewness 3 puts the rarest set at about one
    /// draw in 10^9, which repeated draws would never find.
    #[test]
    fn series_num_equal_to_the_label_set_count_always_succeeds() {
        let d = TimeSeriesDescription {
            labels: vec![label("a", 50, 3.0), label("b", 20, 3.0)],
            series_num: 1000,
            ..description(false)
        };
        let g = d.generate().unwrap();
        let distinct: HashSet<_> = g.labels.iter().collect();
        assert_eq!(distinct.len(), 1000);
    }

    #[test]
    fn a_counter_is_the_running_sum_of_the_plain_draws() {
        let plain = collect(&description(false));
        let counter = collect(&description(true));
        let mut sums: HashMap<Vec<(String, String)>, f64> = HashMap::new();
        for (p, c) in plain.iter().zip(&counter) {
            assert_eq!((&p.0, p.1), (&c.0, c.1));
            let sum = sums.entry(p.0.clone()).or_default();
            *sum += p.2;
            assert_eq!(*sum, c.2);
        }
    }

    /// Pareto(alpha 0.3) has no mean, so a counter of it passes 2^53 within a
    /// few thousand steps: the iterator yields one error naming the series and
    /// the timestamp, as its last item, instead of stopping without a word.
    #[test]
    fn a_counter_past_two_to_the_53_ends_with_an_error() {
        let d = TimeSeriesDescription {
            series_num: 10,
            duration_ms: 1_000_000,
            sample_interval_ms: 10,
            value_distribution: DataDistribution::Pareto(ParetoParameter {
                alpha: 0.3,
                scale: 1.0,
                seed: 0,
            }),
            ..description(true)
        };
        let g = d.generate().unwrap();
        let items: Vec<_> = g.samples().collect();
        assert!(items.len() < 10 * 100_000);
        let (last, before) = items.split_last().unwrap();
        assert!(before.iter().all(Result::is_ok));
        let err = last.as_ref().expect_err("an overflow error").to_string();
        assert!(
            err.contains("counter of series") && err.contains("2^53"),
            "{err}"
        );
        assert!(g.samples().nth(items.len()).is_none());
    }

    #[test]
    fn bad_descriptions_are_refused_by_name() {
        type Edit = fn(&mut TimeSeriesDescription);
        let cases: Vec<(&str, Edit)> = vec![
            ("series_num must be > 0", |d| d.series_num = 0),
            ("must be > 0", |d| d.sample_interval_ms = 0),
            ("must be > 0", |d| d.duration_ms = 0),
            ("shorter than one sample_interval_ms", |d| d.duration_ms = 9),
            ("only 100 distinct", |d| d.series_num = 101),
            ("used twice", |d| d.labels[1].name = "host".into()),
            ("cardinality > 0", |d| d.labels[0].cardinality = 0),
            ("skewness >= 0", |d| d.labels[0].skewness = -1.0),
            ("overflows", |d| d.start_ms = i64::MAX),
            ("uniform", |d| {
                d.value_distribution = DataDistribution::Uniform(UniformParameter {
                    lower_bound: 1.0,
                    upper_bound: 0.0,
                    seed: 0,
                })
            }),
        ];
        for (want, edit) in cases {
            let mut d = description(false);
            edit(&mut d);
            let err = d.generate().err().expect(want).to_string();
            assert!(err.contains(want), "wanted '{want}' in: {err}");
        }
    }

    #[test]
    fn no_labels_means_one_series() {
        let d = TimeSeriesDescription {
            labels: Vec::new(),
            series_num: 1,
            ..description(false)
        };
        let samples = collect(&d);
        assert_eq!(samples.len(), 9);
        assert!(samples.iter().all(|(l, _, _)| l.is_empty()));
    }

    #[test]
    fn a_description_round_trips_through_yaml() {
        let d = description(true);
        let text = serde_norway::to_string(&d).unwrap();
        let back: TimeSeriesDescription = serde_norway::from_str(&text).unwrap();
        assert_eq!(d, back);
    }

    /// The one sample grid: one interval after the start, then every
    /// interval, up to and including the duration.
    #[test]
    fn sample_offsets_are_one_interval_apart_and_end_at_the_duration() {
        let offsets: Vec<u64> = sample_offsets_ms(10_000, 60_000).collect();
        assert_eq!(
            offsets,
            vec![10_000, 20_000, 30_000, 40_000, 50_000, 60_000]
        );
    }

    /// 100 ms at 7 ms is 14 whole intervals (7 ... 98); 101 ms at 10 ms is
    /// 10 (10 ... 100). The partial interval at the end has no sample.
    #[test]
    fn a_duration_that_is_not_a_multiple_of_the_interval_stops_at_the_last_whole_interval() {
        let sevens: Vec<u64> = sample_offsets_ms(7, 100).collect();
        assert_eq!(sevens, (1..=14).map(|k| 7 * k).collect::<Vec<_>>());
        let tens: Vec<u64> = sample_offsets_ms(10, 101).collect();
        assert_eq!(tens, (1..=10).map(|k| 10 * k).collect::<Vec<_>>());
    }

    /// A duration below one interval would hold no sample: refused, naming
    /// both fields.
    #[test]
    fn a_duration_shorter_than_one_interval_is_refused_by_name() {
        for (interval, duration) in [(1000, 1), (10, 9)] {
            let d = TimeSeriesDescription {
                sample_interval_ms: interval,
                duration_ms: duration,
                ..description(false)
            };
            let err = d.generate().err().expect("refused").to_string();
            assert!(
                err.contains("duration_ms") && err.contains("sample_interval_ms"),
                "{err}"
            );
        }
    }

    /// Values by time depend on the series and the timestamp alone; a counter
    /// never decreases and grows by the upper bound per sample on average.
    #[test]
    fn values_by_time_need_no_earlier_draw() {
        let gauge = TimeSeriesDescription {
            value_distribution: uniform(7),
            ..grid_description()
        };
        let counter = TimeSeriesDescription {
            counter: true,
            ..gauge.clone()
        };
        let UniformParameter { upper_bound, .. } = match uniform(7) {
            DataDistribution::Uniform(p) => p,
            _ => unreachable!(),
        };
        let interval = gauge.sample_interval_ms as i64;
        let (first, second) = (gauge.values_by_time(), gauge.values_by_time());
        let (first, second) = (first.unwrap(), second.unwrap());
        let sums = counter.values_by_time().unwrap();
        let time = |k: i64| gauge.start_ms + k * interval;
        for series in 0..5 {
            let forward: Vec<f64> = (0..500).map(|k| first.value(series, time(k))).collect();
            let backward: Vec<f64> = (0..500)
                .rev()
                .map(|k| second.value(series, time(k)))
                .collect();
            assert!(forward.iter().eq(backward.iter().rev()));
            let sum: Vec<f64> = (0..500).map(|k| sums.value(series, time(k))).collect();
            assert!(sum.is_sorted());
            let growth = (sum[499] - sum[0]) / 499.0;
            assert!((growth / upper_bound - 1.0).abs() < 0.01, "{growth}");
        }
        assert_ne!(first.value(0, time(1)), first.value(1, time(1)));
        let unbounded = TimeSeriesDescription {
            value_distribution: DataDistribution::Pareto(ParetoParameter {
                alpha: 1.5,
                scale: 1.0,
                seed: 0,
            }),
            ..counter
        };
        assert!(unbounded.values_by_time().is_err());
    }

    /// The increases of a counter by time are draws of the distribution, for
    /// any series and across the end of a round; its value needs no earlier
    /// one.
    #[test]
    fn counters_by_time_grow_by_draws_of_the_distribution() {
        let description = TimeSeriesDescription {
            value_distribution: DataDistribution::Zipf(ZipfParameter {
                skewness: 1.1,
                population_size: 1000,
                seed: 7,
            }),
            ..grid_description()
        };
        let counters = description.counters_by_time().unwrap();
        let again = description.counters_by_time().unwrap();
        let interval = description.sample_interval_ms as i64;
        let time = |sample: i64| description.start_ms + sample * interval;
        // Of Zipf(1.1) over 1000 values, the share of value 1.
        let ones = 1.0 / (1..=1000).map(|i| f64::from(i).powf(-1.1)).sum::<f64>();
        // Each of the two walks takes every other sample.
        let round = 2 * INCREASES as i64;
        for series in 0..5 {
            for first in [0, round - 10_000, 7 * round - 10_000] {
                let increases: Vec<f64> = (first + 1..first + 20_000)
                    .map(|k| counters.value(series, time(k)) - counters.value(series, time(k - 1)))
                    .collect();
                assert!(increases
                    .iter()
                    .all(|i| (1.0..=1000.0).contains(i) && i.fract() == 0.0));
                let share = increases.iter().filter(|i| **i == 1.0).count() as f64 / 20_000.0;
                assert!((share / ones - 1.0).abs() < 0.1, "{share} {ones}");
            }
            let later = time(3 * round + 5);
            assert_eq!(counters.value(series, later), again.value(series, later));
        }
        assert_ne!(counters.value(0, time(99)), counters.value(1, time(99)));
        let none = TimeSeriesDescription {
            value_distribution: DataDistribution::Uniform(UniformParameter {
                lower_bound: 0.0,
                upper_bound: 0.1,
                seed: 0,
            }),
            ..description
        };
        assert!(none.counters_by_time().is_err());
    }

    /// The series that grow most differ in how much, so a top-k has one answer.
    #[test]
    fn the_largest_increases_of_many_counters_differ() {
        let description = TimeSeriesDescription {
            value_distribution: DataDistribution::Zipf(ZipfParameter {
                skewness: 1.1,
                population_size: 1_000_000,
                seed: 7,
            }),
            ..grid_description()
        };
        let counters = description.counters_by_time().unwrap();
        let time =
            |sample: i64| description.start_ms + sample * description.sample_interval_ms as i64;
        let mut increases: Vec<f64> = (0..1_000_000)
            .map(|series| counters.value(series, time(160)) - counters.value(series, time(100)))
            .collect();
        increases.sort_by(|a, b| b.total_cmp(a));
        let largest = &increases[..12];
        assert!(
            largest.windows(2).all(|pair| pair[0] > pair[1]),
            "{largest:?}"
        );
    }

    fn grid_description() -> TimeSeriesDescription {
        TimeSeriesDescription {
            labels: vec![label("host", 100, 0.0)],
            series_num: 50,
            start_ms: 1_700_000_000_000,
            sample_interval_ms: 10_000,
            duration_ms: 60_000,
            ..description(false)
        }
    }

    /// 60 s at 10 s: 6 samples per series at start + 10 s ... start + 60 s.
    #[test]
    fn time_series_samples_sit_on_the_left_open_grid() {
        let d = grid_description();
        assert_eq!(d.samples_per_series(), 6);
        let samples = collect(&d);
        assert_eq!(samples.len(), 300);
        let mut by_series: HashMap<_, Vec<i64>> = HashMap::new();
        for (labels, t, _) in &samples {
            by_series.entry(labels.clone()).or_default().push(*t);
        }
        let expected: Vec<i64> = (1..=6).map(|k| 1_700_000_000_000 + 10_000 * k).collect();
        assert_eq!(by_series.len(), 50);
        assert!(by_series.values().all(|ts| *ts == expected));
    }

    /// Evaluation windows are left-open, `(t - w, t]`. With w = interval,
    /// windows ending at start + 10 s ... start + 60 s each hold exactly one
    /// sample of each series, and no sample falls outside them.
    #[test]
    fn every_sample_falls_in_exactly_one_left_open_window() {
        let d = grid_description();
        let start = d.start_ms;
        let windows: Vec<(i64, i64)> = (1..=6)
            .map(|j| (start + (j - 1) * 10_000, start + j * 10_000))
            .collect();
        let mut per_window_series: Vec<HashMap<Vec<(String, String)>, usize>> =
            vec![HashMap::new(); windows.len()];
        for (labels, t, _) in collect(&d) {
            let inside: Vec<usize> = windows
                .iter()
                .enumerate()
                .filter(|(_, (open, closed))| *open < t && t <= *closed)
                .map(|(j, _)| j)
                .collect();
            assert_eq!(inside.len(), 1, "sample at {t} is in windows {inside:?}");
            *per_window_series[inside[0]].entry(labels).or_default() += 1;
        }
        for (j, series) in per_window_series.iter().enumerate() {
            assert_eq!(series.len(), 50, "window {j}");
            assert!(series.values().all(|&n| n == 1), "window {j}");
        }
    }

    /// The public stream seed is the splitmix mix. The old use-case seed,
    /// `seed ^ stream * 0x9E37_79B9_7F4A_7C15`, gave (0, 1) and
    /// (0x9E37_79B9_7F4A_7C15, 0) the same seed; this one does not.
    #[test]
    fn series_stream_seed_is_the_splitmix_mix_and_has_no_linear_collision() {
        assert_eq!(series_stream_seed(0, 1), splitmix64(splitmix64(1)));
        assert_ne!(
            series_stream_seed(0, 1),
            series_stream_seed(0x9E37_79B9_7F4A_7C15, 0)
        );
    }
}
