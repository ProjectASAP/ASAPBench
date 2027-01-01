//! The metrics an AsapDB workload file describes, as endless series.
//!
//! The file lists each metric in `data_workload.sources` with its type, number
//! of series, label value counts and sample interval. [`workload_metrics`]
//! turns each into a [`TimeSeriesDescription`] and adds what that type does not
//! hold: histogram buckets, and labels whose values depend on each other.
//!
//! Every value is a function of the metric, the series and the time
//! ([`TimeSeriesDescription::values_by_time`]), so two processes with the same
//! file send the same samples, and a counter goes on after a restart.

use std::collections::{BTreeMap, HashSet};
use std::f64::consts::TAU;

use serde::Deserialize;

use crate::dist::{DataDistribution, UniformParameter};
use crate::error::{bad, DataGenError};
use crate::table::splitmix64;
use crate::timeseries::{SeriesLabelSpec, TimeSeriesDescription, ValuesByTime};

/// How often a series gets a sample when the file does not say.
const DEFAULT_SAMPLE_INTERVAL_MS: u64 = 1_000;

/// When every counter starts from zero: 2026-01-01T00:00:00Z.
const COUNTERS_START_MS: i64 = 1_767_225_600_000;

/// How long a counter grows before it passes a declared largest value: 20
/// years.
const COUNTER_LIFETIME_MS: f64 = 20.0 * 365.0 * 86_400_000.0;

/// Series count 1 to this many times [`EVENTS_PER_SECOND`], so that they differ.
const SERIES_WEIGHTS: u64 = 20;

const EVENTS_PER_SECOND: f64 = 5.0;

/// The mean duration of a histogram's events is between these, by series.
const SHORTEST_MEAN_DURATION_S: f64 = 0.05;
const LONGEST_MEAN_DURATION_S: f64 = 0.5;

/// The finite bucket bounds of Prometheus' client libraries, in seconds.
const DEFAULT_BUCKET_BOUNDS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// How long a gauge takes to rise and fall once. Longer than the windows of usual
/// queries: a window of a whole wave has the same values wherever it starts.
const GAUGE_WAVE_MS: i64 = 1_800_000;

/// The label added when the declared labels allow too few series; with a number
/// (`instance_2`) when it is declared itself.
const EXTRA_LABEL: &str = "instance";

/// The parts of an AsapDB workload file read here; the rest is ignored.
#[derive(Debug, Clone, Deserialize)]
pub struct Workload {
    query_workload: Queries,
    #[serde(default)]
    data_workload: Option<Data>,
}

#[derive(Debug, Clone, Deserialize)]
struct Queries {
    language: Language,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum Language {
    /// Such as `promql`.
    Name(String),
    /// A SQL dialect is a map.
    Other(serde::de::IgnoredAny),
}

#[derive(Debug, Clone, Deserialize)]
struct Data {
    #[serde(default)]
    sources: BTreeMap<String, Source>,
}

/// What the file says about one metric.
#[derive(Debug, Clone, Default, Deserialize)]
struct Source {
    #[serde(default)]
    series_count: Option<u64>,
    #[serde(default)]
    metric_type: Option<MetricType>,
    /// Milliseconds.
    #[serde(default)]
    sample_interval: Option<u64>,
    #[serde(default)]
    distinct_values_per_label: BTreeMap<String, u64>,
    #[serde(default)]
    distinct_values_per_label_set: Vec<DependentLabels>,
    /// Per column; a metric's column is `value`.
    #[serde(default)]
    column_magnitudes: BTreeMap<String, Magnitudes>,
    #[serde(default)]
    column_signs: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MetricType {
    Counter,
    Gauge,
    Histogram,
    NativeHistogram,
    Summary,
}

/// Labels that take only `distinct_values` combinations together.
#[derive(Debug, Clone, Deserialize)]
struct DependentLabels {
    labels: Vec<String>,
    distinct_values: u64,
}

#[derive(Debug, Clone, Copy, Deserialize)]
struct Magnitudes {
    min_abs: f64,
    max_abs: f64,
}

/// The metrics `workload` describes. `Err` when it describes none, is not a
/// PromQL or MetricsQL workload, or asks for data that is not made here:
/// native histograms, Prometheus summaries, a label in two entries of
/// `distinct_values_per_label_set` or `le` in one, and a histogram with a
/// `min_abs` above its smallest values. `Err` also for facts that contradict
/// each other: entries of one histogram that disagree, an entry of
/// `distinct_values_per_label_set` that names a label twice or has more
/// combinations than its labels' counts allow, a label without values, and a
/// `min_abs` above `max_abs`.
pub fn workload_metrics(workload: &Workload) -> Result<Vec<WorkloadMetric>, DataGenError> {
    if !matches!(&workload.query_workload.language, Language::Name(name) if name == "promql" || name == "metricsql")
    {
        return Err(bad(
            "only PromQL and MetricsQL workloads: this one is in another language".into(),
        ));
    }
    let sources = match &workload.data_workload {
        Some(data) if !data.sources.is_empty() => &data.sources,
        _ => {
            return Err(bad(
                "the workload does not describe its data: list its metrics in \
                 data_workload.sources"
                    .into(),
            ))
        }
    };
    let mut metrics: Vec<WorkloadMetric> = Vec::new();
    for name in sources.keys() {
        let of_source = metrics_of_source(sources, name)
            .map_err(|error| bad(format!("sources.{name}: {error}")))?;
        for metric in of_source {
            // A histogram's family and its series may both be listed.
            if metrics.iter().all(|known| known.name != metric.name) {
                metrics.push(metric);
            }
        }
    }
    Ok(metrics)
}

/// The metrics of the source `name`: one, or the three of a histogram.
fn metrics_of_source(
    sources: &BTreeMap<String, Source>,
    name: &str,
) -> Result<Vec<WorkloadMetric>, DataGenError> {
    let source = &sources[name];
    // The declared histogram `name` is the `suffix` series of.
    let histogram_of = |suffix: &str| {
        let family = name.strip_suffix(suffix)?;
        let is_histogram = sources.get(family)?.metric_type == Some(MetricType::Histogram);
        is_histogram.then_some(family)
    };
    if let Some(magnitudes) = source.column_magnitudes.get("value") {
        if magnitudes.min_abs > magnitudes.max_abs {
            return Err(bad("column_magnitudes: min_abs is above max_abs".into()));
        }
    }
    if source.metric_type == Some(MetricType::Histogram)
        || histogram_of("_bucket").is_some()
        || (name.ends_with("_bucket") && source.distinct_values_per_label.contains_key("le"))
    {
        let family = name.strip_suffix("_bucket").unwrap_or(name);
        return histogram(sources, family);
    }
    if histogram_of("_sum").or(histogram_of("_count")).is_some() {
        return Ok(Vec::new()); // Made with the family.
    }
    let magnitudes = source.column_magnitudes.get("value");
    let range = magnitudes.map(|m| (m.min_abs, m.max_abs));
    let kind = match source.metric_type {
        Some(MetricType::Counter) => Kind::Counter { range },
        Some(MetricType::Gauge) | None => {
            let negative = source.column_signs.get("value").map(String::as_str);
            let sign = if negative == Some("non_positive") {
                -1.0
            } else {
                1.0
            };
            Kind::Gauge {
                sign,
                range: range.unwrap_or((1.0, 100.0)),
            }
        }
        Some(MetricType::NativeHistogram) => {
            return Err(bad("native histograms are not made here".into()))
        }
        Some(MetricType::Summary) => {
            return Err(bad("Prometheus summaries are not made here".into()))
        }
        Some(MetricType::Histogram) => unreachable!("handled above"),
    };
    let labels = Labels::of(source)?;
    let metric = WorkloadMetric::new(name, name, &labels, source.sample_interval, kind)?;
    Ok(vec![metric])
}

/// `family`'s `_bucket`, `_sum` and `_count`. Each may have its own entry in
/// `sources`, and so may `family`: what one leaves out is in another.
fn histogram(
    sources: &BTreeMap<String, Source>,
    family: &str,
) -> Result<Vec<WorkloadMetric>, DataGenError> {
    let part = |suffix: &str| sources.get(&format!("{family}{suffix}"));
    let (whole, buckets) = (part(""), part("_bucket"));
    let (sum, count) = (part("_sum"), part("_count"));
    let entries = || [whole, buckets, sum, count].into_iter().flatten();
    let mut labels = BTreeMap::new();
    let mut label_sets: Vec<DependentLabels> = Vec::new();
    for entry in entries() {
        for (label, &values) in &entry.distinct_values_per_label {
            let known = labels.insert(label.clone(), values);
            one_value(
                &format!("how many values `{label}` has"),
                [known, Some(values)],
            )?;
        }
        for set in &entry.distinct_values_per_label_set {
            let mut set = set.clone();
            set.labels.sort();
            if set.labels.iter().any(|label| label == "le") {
                return Err(bad(
                    "a histogram whose `le` is in distinct_values_per_label_set is not made here"
                        .into(),
                ));
            }
            match label_sets.iter().find(|known| known.labels == set.labels) {
                Some(known) => {
                    let values = [known.distinct_values, set.distinct_values];
                    let what = format!("the combinations of {}", set.labels.join(", "));
                    one_value(&what, values.map(Some))?;
                }
                None => label_sets.push(set),
            }
        }
    }
    let sample_interval = one_value("sample_interval", entries().map(|e| e.sample_interval))?;

    let series_of = |entry: Option<&Source>| entry.and_then(|entry| entry.series_count);
    // `_sum` and `_count` have one series per label set, `_bucket` has one per
    // label set and bound. The histogram's own entry counts as `_bucket`'s.
    let sets = one_value(
        "how many series `_sum` and `_count` have",
        [series_of(sum), series_of(count)],
    )?;
    // It may also say how many label sets there are, as `_count` does.
    let whole_series = series_of(whole).filter(|series| Some(*series) != sets);
    let bucket_series = one_value(
        "how many series `_bucket` has",
        [whole_series, series_of(buckets)],
    )?;
    let bounds = match (labels.remove("le"), sets, bucket_series) {
        (Some(0), ..) => return Err(bad("`le` needs at least one value, +Inf".into())),
        (Some(count), ..) => bucket_bounds(count as usize),
        // One bound would be `+Inf` alone.
        (None, Some(sets), Some(series)) if sets > 0 && series / sets >= 2 => {
            bucket_bounds((series / sets) as usize)
        }
        _ => bucket_bounds(DEFAULT_BUCKET_BOUNDS.len() + 1),
    };
    let sets_of_buckets = bucket_series.map(|series| (series / bounds.len() as u64).max(1));
    let labels = Labels::of(&Source {
        series_count: one_value("the number of series", [sets, sets_of_buckets])?,
        distinct_values_per_label: labels,
        distinct_values_per_label_set: label_sets,
        ..Source::default()
    })?;

    let mut most_events = f64::INFINITY;
    for (entry, seconds_per_event) in [
        (buckets, None),
        (count, None),
        (
            sum,
            Some((SHORTEST_MEAN_DURATION_S, LONGEST_MEAN_DURATION_S)),
        ),
    ] {
        let Some(range) = entry.and_then(|entry| entry.column_magnitudes.get("value")) else {
            continue;
        };
        let (lowest, highest) = seconds_per_event.unwrap_or((1.0, 1.0));
        if range.min_abs > lowest {
            return Err(bad(format!(
                "column_magnitudes: this histogram's values start at {lowest}, below min_abs"
            )));
        }
        most_events = most_events.min(range.max_abs / highest);
    }
    [
        ("_bucket", Kind::Buckets { bounds }),
        ("_sum", Kind::DurationSum),
        ("_count", Kind::EventCount),
    ]
    .into_iter()
    .map(|(suffix, kind)| {
        // The three share `family`'s events.
        let name = format!("{family}{suffix}");
        let mut metric = WorkloadMetric::new(&name, family, &labels, sample_interval, kind)?;
        metric.share_of_events = (most_events / metric.most_events).min(1.0);
        Ok(metric)
    })
    .collect()
}

/// The one value among those declared; `Err` when they differ.
fn one_value(
    what: &str,
    declared: impl IntoIterator<Item = Option<u64>>,
) -> Result<Option<u64>, DataGenError> {
    let mut known = None;
    for value in declared.into_iter().flatten() {
        if *known.get_or_insert(value) != value {
            return Err(bad(format!(
                "the entries of this histogram (its name, _bucket, _sum and _count) disagree on \
                 {what}: {} and {value}",
                known.expect("just set")
            )));
        }
    }
    Ok(known)
}

/// `count` bucket bounds, the last one infinite.
fn bucket_bounds(count: usize) -> Vec<f64> {
    let finite = count - 1;
    let mut bounds = if finite == DEFAULT_BUCKET_BOUNDS.len() {
        DEFAULT_BUCKET_BOUNDS.to_vec()
    } else {
        // Evenly spaced on a log scale from 5 ms to 10 s.
        let step = |i: usize| i as f64 / (finite.max(2) - 1) as f64;
        (0..finite).map(|i| 0.005 * 2000f64.powf(step(i))).collect()
    };
    bounds.push(f64::INFINITY);
    bounds
}

/// The label sets of a metric's series, without a histogram's `le`.
#[derive(Debug, Clone)]
struct Labels {
    /// What each label of the [`TimeSeriesDescription`] stands for: one label,
    /// or several that depend on each other, with their value counts.
    groups: Vec<Vec<(String, u64)>>,
    specs: Vec<SeriesLabelSpec>,
    series_num: u64,
}

impl Labels {
    fn of(source: &Source) -> Result<Self, DataGenError> {
        let counts = &source.distinct_values_per_label;
        let sets = &source.distinct_values_per_label_set;
        let sets_with = |label: &String| sets.iter().filter(|s| s.labels.contains(label)).count();
        if let Some(label) = sets
            .iter()
            .flat_map(|s| &s.labels)
            .find(|label| sets_with(label) > 1)
        {
            return Err(bad(format!(
                "label {label} is in two entries of distinct_values_per_label_set, which is not \
                 made here"
            )));
        }
        for set in sets {
            let names: HashSet<_> = set.labels.iter().collect();
            if names.len() < set.labels.len() {
                return Err(bad(format!(
                    "an entry of distinct_values_per_label_set names a label twice: {}",
                    set.labels.join(", ")
                )));
            }
        }
        // Each group, and how many combinations of values it takes.
        let mut groups: Vec<(Vec<(String, u64)>, u64)> = Vec::new();
        for set in sets {
            let count = |label: &String| {
                let declared = counts.get(label).copied();
                (label.clone(), declared.unwrap_or(set.distinct_values))
            };
            let labels: Vec<_> = set.labels.iter().map(count).collect();
            let most = labels.iter().fold(1u64, |n, l| n.saturating_mul(l.1));
            if set.distinct_values > most {
                return Err(bad(format!(
                    "distinct_values_per_label_set gives {} together {} combinations, but \
                     distinct_values_per_label allows only {most}",
                    set.labels.join(", "),
                    set.distinct_values
                )));
            }
            groups.push((labels, set.distinct_values));
        }
        for (label, &count) in counts.iter().filter(|(label, _)| sets_with(label) == 0) {
            groups.push((vec![(label.clone(), count)], count));
        }
        if groups
            .iter()
            .flat_map(|(labels, _)| labels)
            .any(|l| l.1 == 0)
        {
            return Err(bad("a label needs at least one value".into()));
        }
        let combinations = groups.iter().fold(1u64, |n, g| n.saturating_mul(g.1));
        let series_num = source.series_count.unwrap_or(combinations);
        if series_num > combinations {
            let taken = |label: &String| counts.contains_key(label) || sets_with(label) > 0;
            let label = std::iter::once(EXTRA_LABEL.to_owned())
                .chain((2..).map(|number| format!("{EXTRA_LABEL}_{number}")))
                .find(|label| !taken(label))
                .expect("there is always another number");
            let instances = series_num.div_ceil(combinations.max(1));
            groups.push((vec![(label, instances)], instances));
        }
        let specs = groups.iter().enumerate().map(|(i, group)| SeriesLabelSpec {
            name: i.to_string(),
            cardinality: group.1,
            skewness: 0.0,
        });
        Ok(Self {
            specs: specs.collect(),
            groups: groups.into_iter().map(|(labels, _)| labels).collect(),
            series_num,
        })
    }

    /// The first label sets, which together have every value of every group,
    /// as far as there are enough series; then those of `drawn`.
    fn covering(&self, drawn: Vec<Vec<u64>>) -> Vec<Vec<u64>> {
        let largest = self.specs.iter().map(|spec| spec.cardinality).max();
        let covering = (0..largest.unwrap_or(0).min(self.series_num)).map(|i| {
            let values = self.specs.iter().map(|spec| i % spec.cardinality);
            values.collect::<Vec<u64>>()
        });
        let mut sets: Vec<_> = covering.collect();
        let known: HashSet<_> = sets.iter().cloned().collect();
        sets.extend(drawn.into_iter().filter(|set| !known.contains(set)));
        sets.truncate(self.series_num as usize);
        sets
    }

    /// The labels of the label set `set`, a value index per group. Each has the
    /// index of its value, 5 for `job_5`.
    fn value_indexes<'a>(&'a self, set: &'a [u64]) -> impl Iterator<Item = (&'a str, u64)> {
        let groups = self.groups.iter().zip(set);
        groups.flat_map(|(group, &combination)| {
            let labels = group.iter().map(|(label, _)| label.as_str());
            labels.zip(dependent_values(combination, group))
        })
    }
}

/// The value index of each label of `group` in its combination `combination`:
/// different for each combination, and with each label's values all used when
/// there are as many combinations as the largest count. Example: with 50
/// endpoints and 5 services, 50 combinations put each endpoint in one service.
fn dependent_values(combination: u64, group: &[(String, u64)]) -> Vec<u64> {
    let Some(largest) = (0..group.len()).max_by_key(|&i| group[i].1) else {
        return Vec::new();
    };
    let first = combination % group[largest].1;
    let mut rest = combination / group[largest].1;
    let mut values = Vec::with_capacity(group.len());
    for (i, (_, count)) in group.iter().enumerate() {
        if i == largest {
            values.push(first);
        } else {
            values.push((rest % count + first) % count);
            rest /= count;
        }
    }
    values
}

/// Where in its range, from 0 to 1, the labels of a gauge's series put it. Every
/// value of a label has its own level with a slow wave around it, so that groups
/// by any label differ; a series is at the mean of its labels' values.
struct GaugeLevel {
    mean: f64,
    /// The waves all have the same length, so their sum is one wave.
    sine: f64,
    cosine: f64,
}

impl GaugeLevel {
    /// `None` without labels.
    fn of(seed: u64, labels: Vec<(&str, u64)>) -> Option<Self> {
        if labels.is_empty() {
            return None;
        }
        let fraction = |hash: u64| hash as f64 / u64::MAX as f64;
        let (mut mean, mut sine, mut cosine) = (0.0, 0.0, 0.0);
        let share = 1.0 / labels.len() as f64;
        for (label, value) in labels {
            let label_seed = name_seed(seed, label);
            // Steps of the golden ratio keep the levels of a label's values apart,
            // however many there are; hashes could put two next to each other.
            let steps = value as f64 * 0.618_033_988_749_895;
            let level = (fraction(label_seed) + steps).fract();
            let phase = TAU * fraction(splitmix64(label_seed ^ value));
            mean += share * (0.75 * level + 0.125);
            sine += share * 0.125 * phase.cos();
            cosine += share * 0.125 * phase.sin();
        }
        Some(Self { mean, sine, cosine })
    }

    fn at(&self, timestamp_ms: i64) -> f64 {
        let wave = timestamp_ms.rem_euclid(GAUGE_WAVE_MS) as f64 / GAUGE_WAVE_MS as f64;
        let (sine, cosine) = (TAU * wave).sin_cos();
        self.mean + self.sine * sine + self.cosine * cosine
    }
}

/// The value at `position`, 0 to 1, of the range from `lowest` to `highest`: on a
/// log scale, so that high values are rare, or evenly when the range has zero.
fn value_in_range((lowest, highest): (f64, f64), position: f64) -> f64 {
    let value = if lowest > 0.0 {
        lowest * (highest / lowest).powf(position)
    } else {
        lowest + (highest - lowest) * position
    };
    value.clamp(lowest, highest)
}

/// A seed from `seed` and `name`.
fn name_seed(seed: u64, name: &str) -> u64 {
    name.bytes()
        .fold(seed, |seed, byte| splitmix64(seed ^ u64::from(byte)))
}

/// What a metric makes of its [`TimeSeriesDescription`]'s values.
#[derive(Debug, Clone)]
enum Kind {
    Gauge {
        /// 1, or -1 for values declared never positive.
        sign: f64,
        /// The lowest and highest value, before `sign`.
        range: (f64, f64),
    },
    /// The events so far; with a declared range, moved into it so that the
    /// counter reaches its end after [`COUNTER_LIFETIME_MS`].
    Counter { range: Option<(f64, f64)> },
    /// The events of a histogram so far.
    EventCount,
    /// Per bound, the events so far that took at most that many seconds.
    Buckets { bounds: Vec<f64> },
    /// The seconds all events so far took.
    DurationSum,
}

/// One metric of a workload and its series.
pub struct WorkloadMetric {
    pub name: String,
    pub sample_interval_ms: u64,
    labels: Labels,
    /// Each label set, as value indexes ([`Labels::value_indexes`]).
    label_sets: Vec<Vec<u64>>,
    /// Gauges: noise from 0 to 1. Else the events so far.
    values: ValuesByTime,
    /// Gauges: of each label set.
    gauge_levels: Vec<Option<GaugeLevel>>,
    kind: Kind,
    /// Histograms: the share of the events that is counted, so that the
    /// values stay in the declared range. 1 when none is declared.
    share_of_events: f64,
    /// Counters: the most events one label set can have after
    /// [`COUNTER_LIFETIME_MS`].
    most_events: f64,
}

impl WorkloadMetric {
    /// `seed_name` fixes the values.
    fn new(
        name: &str,
        seed_name: &str,
        labels: &Labels,
        sample_interval_ms: Option<u64>,
        kind: Kind,
    ) -> Result<Self, DataGenError> {
        let sample_interval_ms = sample_interval_ms.unwrap_or(DEFAULT_SAMPLE_INTERVAL_MS);
        // A counter's events per sample are drawn from 0 to this many, and as
        // many are added besides (`values_by_time`).
        let events_per_sample = (EVENTS_PER_SECOND * sample_interval_ms as f64 / 1000.0).max(1.0);
        let (counter, upper_bound) = match &kind {
            Kind::Gauge { .. } => (false, 1.0),
            _ => (true, events_per_sample),
        };
        let seed = name_seed(0, seed_name);
        let description = TimeSeriesDescription {
            labels: labels.specs.clone(),
            series_num: labels.series_num,
            start_ms: COUNTERS_START_MS,
            sample_interval_ms,
            duration_ms: sample_interval_ms, // Not read: the series are endless.
            value_distribution: DataDistribution::Uniform(UniformParameter {
                lower_bound: 0.0,
                upper_bound,
                seed,
            }),
            counter,
            // The same for every metric: metrics with the same labels have the
            // same label sets, so queries can join them.
            seed: 0,
        };
        let label_sets = labels.covering(description.label_sets()?);
        let gauge_levels = match &kind {
            Kind::Gauge { .. } => label_sets
                .iter()
                .map(|set| GaugeLevel::of(seed, labels.value_indexes(set).collect()))
                .collect(),
            _ => Vec::new(),
        };
        Ok(Self {
            name: name.to_owned(),
            sample_interval_ms,
            label_sets,
            values: description.values_by_time()?,
            labels: labels.clone(),
            gauge_levels,
            kind,
            share_of_events: 1.0,
            most_events: COUNTER_LIFETIME_MS / sample_interval_ms as f64
                * events_per_sample
                * SERIES_WEIGHTS as f64,
        })
    }

    /// How many label sets there are, a histogram's `le` left out.
    pub fn label_set_count(&self) -> usize {
        self.label_sets.len()
    }

    /// How many series each label set has: a histogram's buckets, else one.
    pub fn series_per_label_set(&self) -> usize {
        match &self.kind {
            Kind::Buckets { bounds } => bounds.len(),
            _ => 1,
        }
    }

    /// The series of the label set numbered `index`: the labels of each, in
    /// the order of their names and with `__name__`, and its value at
    /// `timestamp_ms`.
    pub fn series(&self, index: usize, timestamp_ms: i64) -> Vec<(Vec<(String, String)>, f64)> {
        let value_indexes = self.labels.value_indexes(&self.label_sets[index]);
        let mut labels: Vec<(String, String)> = value_indexes
            .map(|(label, value)| (label.to_owned(), format!("{label}_{value}")))
            .collect();
        labels.push(("__name__".to_owned(), self.name.clone()));
        let value = self.values.value(index as u64, timestamp_ms);
        let events = value.floor() * (index as u64 % SERIES_WEIGHTS + 1) as f64;
        let of_histogram = (events * self.share_of_events).floor();
        // By series; the durations are exponentially distributed.
        let mean_duration_s = SHORTEST_MEAN_DURATION_S * (index as u64 * 3 % 10 + 1) as f64;
        let value = match &self.kind {
            Kind::Gauge { sign, range } => {
                let position = match &self.gauge_levels[index] {
                    Some(level) => 0.75 * level.at(timestamp_ms) + 0.25 * value,
                    None => value,
                };
                value_in_range(*range, position) * sign
            }
            Kind::Counter { range: None } => events,
            Kind::Counter {
                range: Some((lowest, highest)),
            } => lowest + events / self.most_events * (highest - lowest),
            Kind::EventCount => of_histogram,
            Kind::DurationSum => of_histogram * mean_duration_s,
            Kind::Buckets { bounds } => {
                let bucket = |bound: &f64| {
                    let mut labels = labels.clone();
                    let le = if bound.is_finite() {
                        bound.to_string()
                    } else {
                        "+Inf".to_owned()
                    };
                    labels.push(("le".to_owned(), le));
                    labels.sort_unstable();
                    let share = 1.0 - (-bound / mean_duration_s).exp();
                    (labels, (of_histogram * share).floor())
                };
                return bounds.iter().map(bucket).collect();
            }
        };
        labels.sort_unstable();
        vec![(labels, value)]
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{json, Value};

    use super::*;

    /// 2026-12-31, in ms.
    const NOW_MS: i64 = 1_798_700_000_000;

    fn metrics(language: Value, sources: Value) -> Result<Vec<WorkloadMetric>, DataGenError> {
        let workload = json!({
            "query_workload": {"language": language, "repeating_queries": []},
            "data_workload": {"arrival": "unknown", "sources": sources},
        });
        workload_metrics(&serde_json::from_value(workload).unwrap())
    }

    fn promql(sources: Value) -> Vec<WorkloadMetric> {
        metrics(json!("promql"), sources).unwrap()
    }

    type Series = BTreeMap<Vec<(String, String)>, f64>;

    /// Every series of `metric` at `timestamp_ms`: labels to value.
    fn series(metric: &WorkloadMetric, timestamp_ms: i64) -> Series {
        let mut all = BTreeMap::new();
        for index in 0..metric.label_set_count() {
            for (labels, value) in metric.series(index, timestamp_ms) {
                assert!(labels.windows(2).all(|pair| pair[0].0 < pair[1].0));
                let earlier = all.insert(labels, value);
                assert_eq!(earlier, None, "two series with the same labels");
            }
        }
        all
    }

    fn values_of(series: &Series, label: &str) -> BTreeSet<String> {
        let labels = series.keys().flatten();
        let values = labels.filter(|(name, _)| name == label);
        values.map(|(_, value)| value.clone()).collect()
    }

    /// There are as many series as declared, all different; an `instance`
    /// label is added when the declared labels allow too few.
    #[test]
    fn series_are_as_many_as_declared() {
        for (declared, instances) in [(5000, 250), (20, 0), (5, 0)] {
            let metrics = promql(json!({"requests": {"metric_type": "counter",
                "series_count": declared, "distinct_values_per_label": {"job": 4, "region": 5}}}));
            let series = series(&metrics[0], NOW_MS);
            assert_eq!(series.len(), declared);
            // Every declared value, even with as few series as values.
            assert_eq!(values_of(&series, "job").len(), 4);
            assert_eq!(values_of(&series, "region").len(), 5);
            assert_eq!(values_of(&series, "instance").len(), instances);
        }
    }

    /// A declared `instance` does not stand in the way of more series than the
    /// declared labels allow; the counts are those of an AsapDB test workload.
    #[test]
    fn a_declared_instance_label_allows_more_series() {
        let metrics = promql(json!({"m": {"series_count": 1000,
            "distinct_values_per_label": {"instance": 50, "job": 5, "region": 3}}}));
        let series = series(&metrics[0], NOW_MS);
        assert_eq!(series.len(), 1000);
        for (label, count) in [
            ("instance", 50),
            ("job", 5),
            ("region", 3),
            ("instance_2", 2),
        ] {
            assert_eq!(values_of(&series, label).len(), count, "{label}");
        }
    }

    /// Many values in few series: each value has one.
    #[test]
    fn every_declared_value_is_used() {
        let metrics = promql(json!({"up": {"series_count": 1000,
            "distinct_values_per_label": {"host": 1000, "region": 4}}}));
        let series = series(&metrics[0], NOW_MS);
        assert_eq!(series.len(), 1000);
        assert_eq!(values_of(&series, "host").len(), 1000);
        assert_eq!(values_of(&series, "region").len(), 4);
    }

    /// Labels declared to depend on each other take no more combinations
    /// than declared: here each endpoint belongs to one service.
    #[test]
    fn dependent_labels_take_the_declared_combinations() {
        let metrics = promql(json!({"requests": {"series_count": 200,
            "distinct_values_per_label": {"service": 5, "endpoint": 50, "region": 4},
            "distinct_values_per_label_set":
                [{"labels": ["service", "endpoint"], "distinct_values": 50}]}}));
        let series = series(&metrics[0], NOW_MS);
        assert_eq!(series.len(), 200);
        let pair = |labels: &Vec<(String, String)>| {
            let of = |name| labels.iter().find(|l| l.0 == name).unwrap().1.clone();
            (of("endpoint"), of("service"))
        };
        assert_eq!(series.keys().map(pair).collect::<BTreeSet<_>>().len(), 50);
        assert_eq!(values_of(&series, "service").len(), 5);
    }

    /// A counter never decreases; one that declares its largest value stays
    /// below it.
    #[test]
    fn counters_never_decrease() {
        let metrics = promql(json!({
            "requests": {"metric_type": "counter", "series_count": 40},
            "small": {"metric_type": "counter", "series_count": 40,
                "column_magnitudes": {"value": {"min_abs": 100.0, "max_abs": 1000.0}}},
        }));
        for metric in metrics {
            let mut earlier = series(&metric, NOW_MS);
            for second in 1..=600 {
                let now = series(&metric, NOW_MS + second * 1000);
                assert!(now.iter().all(|(labels, value)| *value >= earlier[labels]));
                let in_range = |value: &f64| (100.0..=1000.0).contains(value);
                assert!(metric.name != "small" || now.values().all(in_range));
                earlier = now;
            }
            assert!(earlier.values().all(|value| *value > 0.0));
        }
    }

    /// A gauge stays inside the declared magnitudes, with the declared sign.
    #[test]
    fn gauges_stay_in_the_declared_range() {
        for (sign, expected) in [("non_negative", 1.0), ("non_positive", -1.0)] {
            let metrics = promql(
                json!({"latency": {"metric_type": "gauge", "series_count": 30,
                "column_signs": {"value": sign},
                "column_magnitudes": {"value": {"min_abs": 0.001, "max_abs": 10.0}}}}),
            );
            let mut seen = BTreeSet::new();
            for second in 0..100 {
                for value in series(&metrics[0], NOW_MS + second * 1000).values() {
                    assert_eq!(value.signum(), expected);
                    assert!((0.001..=10.0).contains(&value.abs()), "{value}");
                    seen.insert(value.to_bits());
                }
            }
            assert!(seen.len() > 2900);
        }
    }

    /// The range may start at zero or have one value only.
    #[test]
    fn gauges_take_any_range() {
        for (lowest, highest) in [(0.0, 5.0), (0.0, 0.0), (7.3, 7.3), (1e-9, 1e9)] {
            let metrics = promql(json!({"m": {"distinct_values_per_label": {"job": 20},
                "column_magnitudes": {"value": {"min_abs": lowest, "max_abs": highest}}}}));
            let values: Vec<f64> = series(&metrics[0], NOW_MS).into_values().collect();
            assert!(values.iter().all(|v| (lowest..=highest).contains(v)));
            let equal = values.iter().all(|value| *value == values[0]);
            assert_eq!(equal, lowest == highest);
        }
    }

    /// Groups of series by any one label have clearly different p99 at each
    /// time, also by a label that depends on another, and they change with time.
    #[test]
    fn gauge_quantiles_differ_between_groups() {
        let metrics = promql(json!({
            "independent": {"distinct_values_per_label": {"region": 10, "service": 10, "host": 10},
                "column_magnitudes": {"value": {"min_abs": 1.0, "max_abs": 1000.0}}},
            "dependent": {"distinct_values_per_label": {"service": 5, "endpoint": 50, "region": 20},
                "distinct_values_per_label_set":
                    [{"labels": ["service", "endpoint"], "distinct_values": 50}],
                "column_magnitudes": {"value": {"min_abs": 1.0, "max_abs": 1000.0}}},
        }));
        for metric in metrics {
            for label in ["region", "service"] {
                let p99_by_group = |timestamp_ms| -> Vec<f64> {
                    let mut groups: BTreeMap<String, Vec<f64>> = BTreeMap::new();
                    for (labels, value) in series(&metric, timestamp_ms) {
                        let of_label = labels.into_iter().find(|l| l.0 == label).unwrap();
                        groups.entry(of_label.1).or_default().push(value);
                    }
                    let p99 = |mut values: Vec<f64>| {
                        values.sort_by(f64::total_cmp);
                        values[(values.len() * 99).div_ceil(100) - 1]
                    };
                    groups.into_values().map(p99).collect()
                };
                let largest_ratio = |values: &[f64]| {
                    let (lowest, highest) = values
                        .iter()
                        .fold((f64::MAX, 0f64), |(l, h), v| (l.min(*v), h.max(*v)));
                    highest / lowest
                };
                let over_time: Vec<_> = (0..10)
                    .map(|step| p99_by_group(NOW_MS + step * GAUGE_WAVE_MS / 10))
                    .collect();
                for groups in &over_time {
                    let ratio = largest_ratio(groups);
                    assert!(ratio > 1.5, "{} by {label}: {ratio}", metric.name);
                }
                let first_group: Vec<f64> = over_time.iter().map(|groups| groups[0]).collect();
                assert!(largest_ratio(&first_group) > 1.1);
            }
        }
    }

    /// A histogram declared by its buckets or by its family gives the same
    /// `_bucket`, `_sum` and `_count`: cumulative in `le`, `+Inf` equal to the
    /// count, and never decreasing.
    #[test]
    fn histograms_are_cumulative_and_never_decrease() {
        let by_buckets = json!({"d_bucket": {"metric_type": "histogram", "series_count": 240,
            "sample_interval": 5000, "distinct_values_per_label": {"job": 4, "le": 12}}});
        let by_family = json!({"d": {"metric_type": "histogram", "sample_interval": 5000},
            "d_bucket": {"series_count": 240, "distinct_values_per_label": {"job": 4, "le": 12}},
            "d_sum": {"series_count": 20}});
        for sources in [by_buckets, by_family] {
            let metrics = promql(sources);
            let names: BTreeSet<_> = metrics.iter().map(|m| m.name.as_str()).collect();
            assert_eq!(names, BTreeSet::from(["d_bucket", "d_count", "d_sum"]));
            let metric = |name| metrics.iter().find(|m| m.name == name).unwrap();
            let bucket = metric("d_bucket");
            assert_eq!(bucket.sample_interval_ms, 5000);
            let mut earlier = series(bucket, NOW_MS);
            assert_eq!(earlier.len(), 240);
            assert_eq!(values_of(&earlier, "le").len(), 12);
            for sample in 1..200 {
                let time = NOW_MS + sample * 5000;
                for index in 0..bucket.label_set_count() {
                    let counts = bucket.series(index, time);
                    assert!(counts.is_sorted_by(|a, b| a.1 <= b.1), "{counts:?}");
                    let (labels, last) = &counts[11];
                    assert!(labels.contains(&("le".into(), "+Inf".into())));
                    assert_eq!(*last, metric("d_count").series(index, time)[0].1);
                }
                let now = series(bucket, time);
                assert!(now.iter().all(|(labels, value)| *value >= earlier[labels]));
                earlier = now;
            }
        }
        for count in [1, 2, 5, 12, 40] {
            let bounds = bucket_bounds(count);
            assert_eq!(bounds.len(), count);
            assert!(bounds.windows(2).all(|pair| pair[0] < pair[1]));
        }
    }

    /// What one entry of a histogram leaves out is in another, and its parts
    /// stay in their declared ranges.
    #[test]
    fn a_histogram_takes_its_facts_from_all_its_entries() {
        let only_count = json!({"d": {"metric_type": "histogram"}, "d_count":
            {"series_count": 20, "sample_interval": 5000, "distinct_values_per_label": {"job": 4}}});
        let all = json!({"d": {"metric_type": "histogram", "distinct_values_per_label": {"job": 4}},
            "d_bucket": {"series_count": 100, "column_magnitudes":
                {"value": {"min_abs": 1.0, "max_abs": 1e6}}},
            "d_sum": {"column_magnitudes": {"value": {"min_abs": 0.01, "max_abs": 1e5}}},
            "d_count": {"series_count": 20, "sample_interval": 5000}});
        for (sources, bounds) in [(only_count, 12), (all, 5)] {
            let limited = bounds == 5;
            for metric in promql(sources) {
                assert_eq!(metric.sample_interval_ms, 5000);
                let (now, later) = (
                    series(&metric, NOW_MS),
                    series(&metric, NOW_MS + 1_000_000_000),
                );
                let is_bucket = metric.name == "d_bucket";
                assert_eq!(now.len(), if is_bucket { 20 * bounds } else { 20 });
                assert_eq!(values_of(&now, "job").len(), 4);
                assert!(later.iter().all(|(labels, value)| *value >= now[labels]));
                assert!(later.values().sum::<f64>() > now.values().sum());
                let largest = if metric.name == "d_sum" { 1e5 } else { 1e6 };
                assert!(!limited || later.values().all(|value| *value <= largest));
            }
        }
    }

    /// A histogram's own entry may say how many label sets it has, as `_count`
    /// does; that says nothing about its buckets, which are the default ones.
    #[test]
    fn a_histogram_entry_may_count_its_label_sets() {
        let metrics = promql(
            json!({"d": {"metric_type": "histogram", "series_count": 20},
            "d_count": {"series_count": 20}}),
        );
        for metric in metrics {
            let buckets = if metric.name == "d_bucket" { 12 } else { 1 };
            assert_eq!(
                series(&metric, NOW_MS).len(),
                20 * buckets,
                "{}",
                metric.name
            );
        }
    }

    /// Two generators of the same file agree at every time, whatever each made
    /// before, so one can feed AsapDB and another the system it is compared
    /// with; and metrics with the same labels have the same label sets.
    #[test]
    fn two_generators_of_one_file_agree() {
        let sources = json!({
            "up": {"series_count": 30},
            "a": {"metric_type": "counter", "series_count": 30,
                "distinct_values_per_label": {"job": 7, "region": 9}},
            "b": {"metric_type": "counter", "series_count": 30,
                "distinct_values_per_label": {"job": 7, "region": 9}},
            "d_bucket": {"metric_type": "histogram", "series_count": 240},
        });
        let (first, second) = (promql(sources.clone()), promql(sources));
        for time in (0..50).map(|sample| NOW_MS + sample * 1000) {
            first.iter().for_each(|metric| drop(series(metric, time)));
        }
        for (first, second) in first.iter().zip(&second) {
            let time = NOW_MS + 50_000;
            assert_eq!(series(first, time), series(second, time));
        }
        let label_sets = |metric: &WorkloadMetric| -> BTreeSet<Vec<(String, String)>> {
            let labels = series(metric, NOW_MS).into_keys();
            labels.map(|labels| labels[1..].to_vec()).collect()
        };
        let metric = |name| first.iter().find(|m| m.name == name).unwrap();
        assert_eq!(label_sets(metric("a")), label_sets(metric("b")));
        assert_ne!(
            metric("a").series(0, NOW_MS)[0].1,
            metric("b").series(0, NOW_MS)[0].1
        );
    }

    #[test]
    fn data_that_is_not_made_here_is_refused() {
        let refusal = |language: Value, sources: Value| {
            let error = metrics(language, sources).err().expect("refused");
            error.to_string()
        };
        for (sources, reason) in [
            (json!({}), "does not describe its data"),
            (
                json!({"d": {"metric_type": "native_histogram"}}),
                "native histograms",
            ),
            (json!({"d": {"metric_type": "summary"}}), "summaries"),
            (
                json!({"d": {"distinct_values_per_label": {"a": 2, "b": 3},
                    "distinct_values_per_label_set":
                        [{"labels": ["a", "b"], "distinct_values": 7}]}}),
                "allows only 6",
            ),
            (
                json!({"d": {"distinct_values_per_label_set":
                    [{"labels": ["a", "a"], "distinct_values": 4}]}}),
                "names a label twice: a, a",
            ),
            (
                json!({"d": {"metric_type": "histogram", "distinct_values_per_label": {"job": 4}},
                    "d_count": {"distinct_values_per_label": {"job": 5}}}),
                "disagree on how many values `job` has: 4 and 5",
            ),
            (
                json!({"d_bucket": {"metric_type": "histogram", "series_count": 240,
                    "distinct_values_per_label": {"le": 12}},
                    "d": {"metric_type": "histogram"}, "d_sum": {"series_count": 30}}),
                "disagree on the number of series: 30 and 20",
            ),
            (
                json!({"d": {"metric_type": "histogram"}, "d_count":
                    {"column_magnitudes": {"value": {"min_abs": 5.0, "max_abs": 1e9}}}}),
                "below min_abs",
            ),
            (
                json!({"d": {"column_magnitudes": {"value": {"min_abs": 5.0, "max_abs": 1.0}}}}),
                "min_abs is above max_abs",
            ),
            (
                json!({"d": {"distinct_values_per_label_set": [
                    {"labels": ["a", "b"], "distinct_values": 4},
                    {"labels": ["b", "c"], "distinct_values": 4}]}}),
                "two entries",
            ),
            (
                json!({"d": {"metric_type": "histogram", "distinct_values_per_label_set": [
                    {"labels": ["job", "le"], "distinct_values": 4}]}}),
                "`le`",
            ),
            (json!({"d": {"sample_interval": 0}}), "sample_interval_ms"),
        ] {
            let error = refusal(json!("promql"), sources);
            assert!(error.contains(reason), "{error}");
        }
        let sql = refusal(json!({"sql": {"clickhouse": null}}), json!({"t": {}}));
        assert!(sql.contains("PromQL and MetricsQL"), "{sql}");
    }
}
