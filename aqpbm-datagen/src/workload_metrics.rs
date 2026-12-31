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

use std::collections::BTreeMap;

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

/// The finite bucket bounds of Prometheus' client libraries, in seconds.
const DEFAULT_BUCKET_BOUNDS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// The label added when the declared labels allow too few series.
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
/// `distinct_values_per_label_set`, or `le` in one.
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
    if source.metric_type == Some(MetricType::Histogram)
        || histogram_of("_bucket").is_some()
        || (name.ends_with("_bucket") && source.distinct_values_per_label.contains_key("le"))
    {
        let family = name.strip_suffix("_bucket").unwrap_or(name);
        // The type and the interval may be the family's, but counts differ
        // per series name: those of the buckets are in the buckets' entry.
        let mut buckets = sources
            .get(&format!("{family}_bucket"))
            .unwrap_or(source)
            .clone();
        let interval = sources
            .get(family)
            .and_then(|family| family.sample_interval);
        buckets.sample_interval = interval.or(buckets.sample_interval);
        return histogram(family, buckets);
    }
    if histogram_of("_sum").or(histogram_of("_count")).is_some() {
        return Ok(Vec::new()); // Made with the family.
    }
    let magnitudes = source.column_magnitudes.get("value");
    let (counter, range, kind) = match source.metric_type {
        Some(MetricType::Counter) => {
            let largest = magnitudes.map(|m| m.max_abs);
            (true, None, Kind::Counter { largest })
        }
        Some(MetricType::Gauge) | None => {
            let negative = source.column_signs.get("value").map(String::as_str);
            let sign = if negative == Some("non_positive") {
                -1.0
            } else {
                1.0
            };
            let range = magnitudes.map_or((1.0, 100.0), |m| (m.min_abs, m.max_abs));
            (false, Some(range), Kind::Gauge { sign })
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
    let metric = WorkloadMetric::new(name, name, &labels, source, counter, range, kind)?;
    Ok(vec![metric])
}

/// `family`'s `_bucket`, `_sum` and `_count`; `buckets` is what the file says
/// about `_bucket`.
fn histogram(family: &str, mut buckets: Source) -> Result<Vec<WorkloadMetric>, DataGenError> {
    let sets = &buckets.distinct_values_per_label_set;
    if sets.iter().any(|set| set.labels.iter().any(|l| l == "le")) {
        return Err(bad(
            "a histogram whose `le` is in distinct_values_per_label_set is not made here".into(),
        ));
    }
    let bounds = match buckets.distinct_values_per_label.remove("le") {
        Some(0) => return Err(bad("`le` needs at least one value, +Inf".into())),
        Some(count) => bucket_bounds(count as usize),
        None => bucket_bounds(DEFAULT_BUCKET_BOUNDS.len() + 1),
    };
    if let Some(series) = &mut buckets.series_count {
        *series = (*series / bounds.len() as u64).max(1);
    }
    let labels = Labels::of(&buckets)?;
    [
        ("_bucket", Kind::Buckets { bounds }),
        ("_sum", Kind::DurationSum),
        ("_count", Kind::Counter { largest: None }),
    ]
    .into_iter()
    .map(|(suffix, kind)| {
        // The three share `family`'s events.
        let name = format!("{family}{suffix}");
        WorkloadMetric::new(&name, family, &labels, &buckets, true, None, kind)
    })
    .collect()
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
        // Each group, and how many combinations of values it takes.
        let mut groups: Vec<(Vec<(String, u64)>, u64)> = Vec::new();
        for set in sets {
            let count = |label: &String| {
                let declared = counts.get(label).copied();
                (label.clone(), declared.unwrap_or(set.distinct_values))
            };
            groups.push((set.labels.iter().map(count).collect(), set.distinct_values));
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
            if counts.contains_key(EXTRA_LABEL) || sets_with(&EXTRA_LABEL.to_owned()) > 0 {
                return Err(bad(format!(
                    "series_count is {series_num}, but the declared labels, `{EXTRA_LABEL}` \
                     among them, allow only {combinations} series"
                )));
            }
            let instances = series_num.div_ceil(combinations.max(1));
            groups.push((vec![(EXTRA_LABEL.to_owned(), instances)], instances));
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

    /// The labels of the label set `set`, a value index per group.
    fn values(&self, set: &[u64]) -> Vec<(String, String)> {
        let mut labels = Vec::new();
        for (group, &combination) in self.groups.iter().zip(set) {
            for ((label, _), value) in group.iter().zip(dependent_values(combination, group)) {
                labels.push((label.clone(), format!("{label}_{value}")));
            }
        }
        labels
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

/// What a metric makes of its [`TimeSeriesDescription`]'s values.
#[derive(Debug, Clone)]
enum Kind {
    Gauge {
        /// 1, or -1 for values declared never positive.
        sign: f64,
    },
    /// The events so far; with a declared largest value, a share of them that
    /// stays below it.
    Counter { largest: Option<f64> },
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
    /// Each label set, as value indexes ([`Labels::values`]).
    label_sets: Vec<Vec<u64>>,
    values: ValuesByTime,
    kind: Kind,
    /// Counters: the most events one label set can have after
    /// [`COUNTER_LIFETIME_MS`].
    most_events: f64,
}

impl WorkloadMetric {
    /// `seed_name` fixes the values. `gauge_range` is a gauge's lowest and
    /// highest value.
    fn new(
        name: &str,
        seed_name: &str,
        labels: &Labels,
        source: &Source,
        counter: bool,
        gauge_range: Option<(f64, f64)>,
        kind: Kind,
    ) -> Result<Self, DataGenError> {
        let sample_interval_ms = source.sample_interval.unwrap_or(DEFAULT_SAMPLE_INTERVAL_MS);
        // A counter's events per sample are drawn from 0 to this many, and as
        // many are added besides (`values_by_time`).
        let events_per_sample = (EVENTS_PER_SECOND * sample_interval_ms as f64 / 1000.0).max(1.0);
        let (lower_bound, upper_bound) = gauge_range.unwrap_or((0.0, events_per_sample));
        let seed = seed_name
            .bytes()
            .fold(0, |seed, byte| splitmix64(seed ^ u64::from(byte)));
        let description = TimeSeriesDescription {
            labels: labels.specs.clone(),
            series_num: labels.series_num,
            start_ms: COUNTERS_START_MS,
            sample_interval_ms,
            duration_ms: sample_interval_ms, // Not read: the series are endless.
            // A range of one value is a constant, which no Uniform draws.
            value_distribution: DataDistribution::Uniform(UniformParameter {
                lower_bound,
                upper_bound: upper_bound.max(lower_bound.next_up()),
                seed,
            }),
            counter,
            // The same for every metric: metrics with the same labels have the
            // same label sets, so queries can join them.
            seed: 0,
        };
        Ok(Self {
            name: name.to_owned(),
            sample_interval_ms,
            label_sets: description.label_sets()?,
            values: description.values_by_time()?,
            labels: labels.clone(),
            kind,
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
        let mut labels = self.labels.values(&self.label_sets[index]);
        labels.push(("__name__".to_owned(), self.name.clone()));
        let value = self.values.value(index as u64, timestamp_ms);
        let events = value.floor() * (index as u64 % SERIES_WEIGHTS + 1) as f64;
        // 50 to 500 ms, exponentially distributed.
        let mean_duration_s = 0.05 * (index as u64 * 3 % 10 + 1) as f64;
        let value = match &self.kind {
            Kind::Gauge { sign } => value * sign,
            Kind::Counter { largest: None } => events,
            Kind::Counter {
                largest: Some(largest),
            } => events / self.most_events * largest,
            Kind::DurationSum => events * mean_duration_s,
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
                    (labels, (events * share).floor())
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
        for (declared, instances) in [(5000, 250), (20, 0), (15, 0)] {
            let metrics = promql(json!({"requests": {"metric_type": "counter",
                "series_count": declared, "distinct_values_per_label": {"job": 4, "region": 5}}}));
            let series = series(&metrics[0], NOW_MS);
            assert_eq!(series.len(), declared);
            assert_eq!(values_of(&series, "job").len(), 4);
            assert_eq!(values_of(&series, "region").len(), 5);
            assert_eq!(values_of(&series, "instance").len(), instances);
        }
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
                "column_magnitudes": {"value": {"min_abs": 0.001, "max_abs": 1000.0}}},
        }));
        for metric in metrics {
            let mut earlier = series(&metric, NOW_MS);
            for second in 1..=600 {
                let now = series(&metric, NOW_MS + second * 1000);
                assert!(now.iter().all(|(labels, value)| *value >= earlier[labels]));
                assert!(metric.name != "small" || now.values().all(|value| *value <= 1000.0));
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
                json!({"d": {"series_count": 9, "distinct_values_per_label": {"instance": 3}}}),
                "allow only 3 series",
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
