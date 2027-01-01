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
//!
//! A [`DataDescription`] adds what the workload file does not say.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use serde::Deserialize;

use crate::data_description::{CounterResets, DataDescription, MetricDescription};
use crate::dist::{DataDistribution, UniformParameter};
use crate::error::{bad, DataGenError};
use crate::table::splitmix64;
use crate::timeseries::{series_stream_seed, SeriesLabelSpec, TimeSeriesDescription, ValuesByTime};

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

/// The largest whole number up to which an `f64` holds every whole number.
const LARGEST_EXACT: f64 = (1u64 << 53) as f64;

/// The mean duration of a histogram's events is between these, by series.
const SHORTEST_MEAN_DURATION_S: f64 = 0.05;
const LONGEST_MEAN_DURATION_S: f64 = 0.5;

/// The finite bucket bounds of Prometheus' client libraries, in seconds.
const DEFAULT_BUCKET_BOUNDS: [f64; 11] = [
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// With a skewed label, how many label sets there are for each series of the
/// label set drawn most often. Series differ in their labels, so with few to
/// choose from the most common values would get fewer series than declared.
/// With this many the most common value still gets a little fewer: measured, at
/// most 2 of 100 series less than declared, for exponents 0.5 to 3.
const LABEL_SETS_PER_SKEWED_SERIES: f64 = 10.0;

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
    /// Value `i` (from 1) of the label is in a share of the samples, here of
    /// the series, proportional to `1 / i^exponent`.
    #[serde(default)]
    zipf_exponent_per_label: BTreeMap<String, f64>,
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
/// `distinct_values_per_label_set` that names a label twice, has more
/// combinations than its labels' counts allow, or fewer than one that is a
/// parent has values; a label without values, a `zipf_exponent_per_label` that
/// no such label can have, and a
/// `min_abs` above `max_abs`; and when `description` contradicts the workload
/// or describes a metric it does not have.
pub fn workload_metrics(
    workload: &Workload,
    description: &DataDescription,
) -> Result<Vec<WorkloadMetric>, DataGenError> {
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
    check_parent_labels(&description.parent_labels, sources)?;
    let mut metrics: Vec<WorkloadMetric> = Vec::new();
    for name in sources.keys() {
        let of_source = metrics_of_source(sources, name, description)
            .map_err(|error| bad(format!("sources.{name}: {error}")))?;
        for metric in of_source {
            // A histogram's family and its series may both be listed.
            if metrics.iter().all(|known| known.name != metric.name) {
                metrics.push(metric);
            }
        }
    }
    check_same_ancestors(&metrics)?;
    for name in description.metrics.keys() {
        if metrics.iter().all(|metric| metric.family != *name) {
            return Err(bad(format!(
                "the data description has the metric {name}, which the workload does not list in \
                 data_workload.sources (a histogram is described under its name without `_bucket`)"
            )));
        }
    }
    Ok(metrics)
}

/// Refuses parents that form a circle, and labels that no metric declares.
fn check_parent_labels(
    parents: &BTreeMap<String, String>,
    sources: &BTreeMap<String, Source>,
) -> Result<(), DataGenError> {
    for (label, parent) in parents {
        for label in [label, parent] {
            let counts = |source: &Source| source.distinct_values_per_label.contains_key(label);
            if !sources.values().any(counts) {
                return Err(bad(format!(
                    "parent_labels: no metric of the workload has the label {label} in \
                     distinct_values_per_label"
                )));
            }
        }
        let mut ancestors = std::iter::successors(Some(label), |label| parents.get(*label));
        if ancestors.nth(parents.len() + 1).is_some() {
            return Err(bad(format!(
                "parent_labels: {label} is its own parent, or its parents are"
            )));
        }
    }
    Ok(())
}

/// Refuses metrics in which the same value of a label would belong to different
/// values of its parent, or of the parent's parent. Value `i` belongs to value
/// `i / n` of an ancestor with `n` values of the label each, so `n` has to be
/// the same in all metrics with both labels.
fn check_same_ancestors(metrics: &[WorkloadMetric]) -> Result<(), DataGenError> {
    let mut known = BTreeMap::new();
    for metric in metrics {
        for (label, ancestor, values) in metric.labels.values_per_ancestor() {
            let first = known.entry((label, ancestor));
            let (other, others) = *first.or_insert((&metric.name, values));
            if values != others {
                return Err(bad(format!(
                    "parent_labels: each {ancestor} has {others} values of {label} in {other} and \
                     {values} in {}, so the same {label} would have different values of \
                     {ancestor}. Change distinct_values_per_label so that both have as many, or \
                     remove {label} from parent_labels",
                    metric.name
                )));
            }
        }
    }
    Ok(())
}

/// The metrics of the source `name`: one, or the three of a histogram.
fn metrics_of_source(
    sources: &BTreeMap<String, Source>,
    name: &str,
    description: &DataDescription,
) -> Result<Vec<WorkloadMetric>, DataGenError> {
    let source = &sources[name];
    let described = |family: &str| {
        let metric = description.metrics.get(family);
        metric.cloned().unwrap_or_default()
    };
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
        let parents = &description.parent_labels;
        return histogram(sources, family, parents, &described(family));
    }
    if histogram_of("_sum").or(histogram_of("_count")).is_some() {
        return Ok(Vec::new()); // Made with the family.
    }
    let magnitudes = source.column_magnitudes.get("value");
    let range = magnitudes.map(|m| (m.min_abs, m.max_abs));
    let kind = match source.metric_type {
        Some(MetricType::Counter) => Kind::Counter { range },
        Some(MetricType::Gauge) | None => {
            let declared_sign = source.column_signs.get("value").map(String::as_str);
            let sign = if declared_sign == Some("non_positive") {
                -1.0
            } else {
                1.0
            };
            let lowest = match declared_sign {
                None | Some("unknown") => f64::NEG_INFINITY,
                Some(_) => 0.0,
            };
            Kind::Gauge {
                sign,
                range: range.unwrap_or((lowest, f64::INFINITY)),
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
    let labels = Labels::of(source, &description.parent_labels)?;
    let metric = WorkloadMetric::new(
        name,
        name,
        &labels,
        source.sample_interval,
        &described(name),
        kind,
    )?;
    Ok(vec![metric])
}

/// `family`'s `_bucket`, `_sum` and `_count`. Each may have its own entry in
/// `sources`, and so may `family`: what one leaves out is in another.
fn histogram(
    sources: &BTreeMap<String, Source>,
    family: &str,
    parents: &BTreeMap<String, String>,
    described: &MetricDescription,
) -> Result<Vec<WorkloadMetric>, DataGenError> {
    if described.values.is_some() {
        return Err(bad(
            "`values` in the data description is for gauges and counters, not for histograms"
                .into(),
        ));
    }
    let part = |suffix: &str| sources.get(&format!("{family}{suffix}"));
    let (whole, buckets) = (part(""), part("_bucket"));
    let (sum, count) = (part("_sum"), part("_count"));
    let entries = || [whole, buckets, sum, count].into_iter().flatten();
    let mut labels = BTreeMap::new();
    let mut label_sets: Vec<DependentLabels> = Vec::new();
    let mut zipf_exponents = BTreeMap::new();
    for entry in entries() {
        for (label, &exponent) in &entry.zipf_exponent_per_label {
            if label == "le" {
                return Err(bad(
                    "zipf_exponent_per_label has `le`, but each label set of a histogram has \
                     every bound once. Remove it there"
                        .into(),
                ));
            }
            let known = zipf_exponents.insert(label.clone(), exponent);
            one_value(
                &format!("the exponent of {label} in zipf_exponent_per_label"),
                [known, Some(exponent)],
            )?;
        }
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
    let of_histogram = Source {
        series_count: one_value("the number of series", [sets, sets_of_buckets])?,
        distinct_values_per_label: labels,
        distinct_values_per_label_set: label_sets,
        zipf_exponent_per_label: zipf_exponents,
        ..Source::default()
    };
    let labels = Labels::of(&of_histogram, parents)?;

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
        let mut metric =
            WorkloadMetric::new(&name, family, &labels, sample_interval, described, kind)?;
        metric.share_of_events = (most_events / metric.most_events).min(1.0);
        Ok(metric)
    })
    .collect()
}

/// The one value among those declared; `Err` when they differ.
fn one_value<T: PartialEq + Copy + std::fmt::Display>(
    what: &str,
    declared: impl IntoIterator<Item = Option<T>>,
) -> Result<Option<T>, DataGenError> {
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
    /// What each label of the [`TimeSeriesDescription`] stands for. A parent
    /// comes before its children.
    groups: Vec<LabelGroup>,
    specs: Vec<SeriesLabelSpec>,
    series_num: u64,
}

/// Labels whose values one draw gives.
#[derive(Debug, Clone)]
enum LabelGroup {
    /// One label, or several that depend on each other, with their value
    /// counts.
    Together(Vec<(String, u64)>),
    /// The draw is one of the `per_parent` values that `label` has for the
    /// value of `parent`, which has `parents` values.
    Child {
        label: String,
        parent: String,
        parents: u64,
        per_parent: u64,
    },
}

impl Labels {
    fn of(source: &Source, parents: &BTreeMap<String, String>) -> Result<Self, DataGenError> {
        let counts = &source.distinct_values_per_label;
        // The nearest ancestor that this metric has.
        let parent_of = |label: &String| {
            counts.get(label)?;
            let mut ancestors = std::iter::successors(parents.get(label), |l| parents.get(*l));
            ancestors.find(|ancestor| counts.contains_key(*ancestor))
        };
        let (parented, sets): (Vec<_>, Vec<_>) = source
            .distinct_values_per_label_set
            .iter()
            .partition(|set| set.labels.iter().any(|label| parent_of(label).is_some()));
        let sets_with = |label: &String| sets.iter().filter(|s| s.labels.contains(label)).count();
        if let Some(label) = sets
            .iter()
            .flat_map(|s| &s.labels)
            .find(|label| sets_with(label) > 1)
        {
            return Err(bad(format!(
                "label {label} is in two entries of distinct_values_per_label_set, which is not \
                 made here unless parent_labels in the data description explains them"
            )));
        }
        for set in &source.distinct_values_per_label_set {
            let names: HashSet<_> = set.labels.iter().collect();
            if names.len() < set.labels.len() {
                return Err(bad(format!(
                    "an entry of distinct_values_per_label_set names a label twice: {}",
                    set.labels.join(", ")
                )));
            }
        }
        // Each group, and how many combinations of values it takes.
        let mut groups: Vec<(LabelGroup, u64)> = Vec::new();
        for set in sets.iter() {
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
            // With fewer combinations than values of a label, some of its
            // values are left out. Their children would be missing, and
            // `covering` would make some label sets twice.
            let is_parent = |label: &String| counts.keys().any(|l| parent_of(l) == Some(label));
            let too_many =
                |(label, count): &&(String, u64)| *count > set.distinct_values && is_parent(label);
            if let Some((label, count)) = labels.iter().find(too_many) {
                return Err(bad(format!(
                    "distinct_values_per_label_set gives {} together {} combinations, but \
                     {label}, a parent in parent_labels, alone has {count} values in \
                     distinct_values_per_label. Raise the one, lower the other, or remove \
                     {label} from parent_labels",
                    set.labels.join(", "),
                    set.distinct_values
                )));
            }
            groups.push((LabelGroup::Together(labels), set.distinct_values));
        }
        let single = |(label, _): &(&String, &u64)| sets_with(label) == 0;
        let (children, roots): (Vec<_>, Vec<_>) = counts
            .iter()
            .filter(single)
            .partition(|(label, _)| parent_of(label).is_some());
        for (label, &count) in roots {
            groups.push((LabelGroup::Together(vec![(label.clone(), count)]), count));
        }
        if groups.iter().any(|(group, _)| match group {
            LabelGroup::Together(labels) => labels.iter().any(|l| l.1 == 0),
            LabelGroup::Child { .. } => false,
        }) {
            return Err(bad("a label needs at least one value".into()));
        }
        let children = children_after_parents(children, parent_of, counts)?;
        check_parented_sets(&parented, &children, source)?;
        groups.extend(children.into_iter().map(|child| {
            let LabelGroup::Child { per_parent, .. } = child else {
                unreachable!("only children")
            };
            (child, per_parent)
        }));

        let skewness = skewness_of_groups(source, &groups)?;
        let combinations = groups.iter().fold(1u64, |n, g| n.saturating_mul(g.1));
        let series_num = source.series_count.unwrap_or(combinations);
        let mut instances = series_num.div_ceil(combinations.max(1));
        if skewness.iter().any(|skewness| *skewness > 0.0) {
            // How often the label set of the most common values is drawn.
            let share = |(group, skewness): (&(LabelGroup, u64), &f64)| {
                let weights = (1..=group.1).map(|i| (i as f64).powf(-skewness));
                1.0 / weights.sum::<f64>()
            };
            let most_common: f64 = groups.iter().zip(&skewness).map(share).product();
            let needed = most_common * series_num as f64 * LABEL_SETS_PER_SKEWED_SERIES;
            instances = instances.max(needed.ceil() as u64);
        }
        if instances > 1 {
            let taken = |label: &String| counts.contains_key(label) || sets_with(label) > 0;
            let label = std::iter::once(EXTRA_LABEL.to_owned())
                .chain((2..).map(|number| format!("{EXTRA_LABEL}_{number}")))
                .find(|label| !taken(label))
                .expect("there is always another number");
            groups.push((LabelGroup::Together(vec![(label, instances)]), instances));
        }
        let skewness = skewness.into_iter().chain([0.0]);
        let specs = groups.iter().zip(skewness).enumerate();
        let specs = specs.map(|(i, (group, skewness))| SeriesLabelSpec {
            name: i.to_string(),
            cardinality: group.1,
            skewness,
        });
        Ok(Self {
            specs: specs.collect(),
            groups: groups.into_iter().map(|(group, _)| group).collect(),
            series_num,
        })
    }

    /// The first label sets, which together have every value of every label,
    /// as far as there are enough series; then those of `drawn`. Only `drawn`
    /// with a skewed label, whose rare values may have no series.
    fn covering(&self, drawn: Vec<Vec<u64>>) -> Vec<Vec<u64>> {
        if self.specs.iter().any(|spec| spec.skewness > 0.0) {
            return drawn;
        }
        // A child's draw counts up each time `i` has gone through the parent's
        // values, so as many `i` as a label has values give it each of them.
        let parents = |group: &LabelGroup| match group {
            LabelGroup::Together(_) => 1,
            LabelGroup::Child { parents, .. } => *parents,
        };
        let groups = || self.groups.iter().map(parents).zip(&self.specs);
        let largest = groups().map(|(parents, spec)| parents * spec.cardinality);
        let covering = (0..largest.max().unwrap_or(0).min(self.series_num)).map(|i| {
            let values = groups().map(|(parents, spec)| i / parents % spec.cardinality);
            values.collect::<Vec<u64>>()
        });
        let mut sets: Vec<_> = covering.collect();
        let known: HashSet<_> = sets.iter().cloned().collect();
        sets.extend(drawn.into_iter().filter(|set| !known.contains(set)));
        sets.truncate(self.series_num as usize);
        sets
    }

    /// Each label with a parent, each of its ancestors, and how many values of
    /// the label each value of that ancestor has.
    fn values_per_ancestor(&self) -> Vec<(&String, &String, u64)> {
        let mut found: Vec<(&String, &String, u64)> = Vec::new();
        for group in &self.groups {
            if let LabelGroup::Child {
                label,
                parent,
                per_parent,
                ..
            } = group
            {
                // The parent comes first, so its ancestors are known.
                let of_parent = found.iter().filter(|(child, ..)| *child == parent);
                let further: Vec<_> = of_parent
                    .map(|(_, ancestor, values)| (label, *ancestor, values * per_parent))
                    .collect();
                found.push((label, parent, *per_parent));
                found.extend(further);
            }
        }
        found
    }

    /// The labels of the label set `set`, a value index per group.
    fn values(&self, set: &[u64]) -> Vec<(String, String)> {
        let mut indexes: Vec<(&String, u64)> = Vec::new();
        for (group, &drawn) in self.groups.iter().zip(set) {
            match group {
                LabelGroup::Together(labels) => {
                    let values = dependent_values(drawn, labels);
                    indexes.extend(labels.iter().map(|(label, _)| label).zip(values));
                }
                LabelGroup::Child {
                    label,
                    parent,
                    per_parent,
                    ..
                } => {
                    let parent = indexes.iter().find(|(label, _)| *label == parent);
                    let (_, parent) = parent.expect("a parent comes before its children");
                    indexes.push((label, parent * per_parent + drawn));
                }
            }
        }
        let text = |(label, index)| (String::clone(label), format!("{label}_{index}"));
        indexes.into_iter().map(text).collect()
    }
}

/// The groups of the labels `children`, each after its parent.
fn children_after_parents<'a>(
    mut children: Vec<(&'a String, &'a u64)>,
    parent_of: impl Fn(&String) -> Option<&'a String>,
    counts: &BTreeMap<String, u64>,
) -> Result<Vec<LabelGroup>, DataGenError> {
    let ancestors = |label: &'a String| std::iter::successors(Some(label), |l| parent_of(l));
    children.sort_by_key(|(label, _)| ancestors(label).count());
    let group = |(label, count): (&String, &u64)| {
        let parent = parent_of(label).expect("a child has a parent");
        let of_parent = counts[parent];
        if *count == 0 || count % of_parent != 0 {
            return Err(bad(format!(
                "parent_labels: {label} has {count} values and its parent {parent} has \
                 {of_parent}; the number has to be a multiple, so that each {parent} gets as many"
            )));
        }
        Ok(LabelGroup::Child {
            label: label.clone(),
            parent: parent.clone(),
            parents: of_parent,
            per_parent: count / of_parent,
        })
    };
    children.into_iter().map(group).collect()
}

/// Refuses a declared number of combinations in `sets`, the entries of
/// `distinct_values_per_label_set` with a label in `children`, that the parents
/// do not give.
fn check_parented_sets(
    sets: &[&DependentLabels],
    children: &[LabelGroup],
    source: &Source,
) -> Result<(), DataGenError> {
    for set in sets {
        // A label's ancestors follow from it, so they add no combinations, and
        // each child multiplies those of its parent.
        let mut labels: BTreeSet<&String> = set.labels.iter().collect();
        let mut combinations = 1;
        for child in children.iter().rev() {
            if let LabelGroup::Child {
                label,
                parent,
                per_parent,
                ..
            } = child
            {
                if labels.remove(label) {
                    combinations *= per_parent;
                    labels.insert(parent);
                }
            }
        }
        for label in labels {
            let count = source.distinct_values_per_label.get(label);
            combinations *= count.ok_or_else(|| {
                bad(format!(
                    "distinct_values_per_label does not have {label}, which \
                     distinct_values_per_label_set lists with a label that has a parent"
                ))
            })?;
        }
        if combinations != set.distinct_values {
            return Err(bad(format!(
                "parent_labels give {} together {combinations} combinations of values, but \
                 distinct_values_per_label_set says {}",
                set.labels.join(", "),
                set.distinct_values
            )));
        }
    }
    Ok(())
}

/// The Zipf skewness of the draws of each of `groups`
/// (`zipf_exponent_per_label`), 0 when none is declared.
fn skewness_of_groups(
    source: &Source,
    groups: &[(LabelGroup, u64)],
) -> Result<Vec<f64>, DataGenError> {
    // Per group, the label that gives it its skewness, and that.
    let mut skewed: Vec<Option<(&String, f64)>> = vec![None; groups.len()];
    for (label, &exponent) in &source.zipf_exponent_per_label {
        if !exponent.is_finite() || exponent < 0.0 {
            return Err(bad(format!(
                "zipf_exponent_per_label: the exponent of {label} must be 0 or more, not {exponent}"
            )));
        }
        // With as many values as the group has combinations, the label's value
        // is the draw (`dependent_values`).
        let drawn = groups.iter().position(|(group, combinations)| match group {
            LabelGroup::Together(labels) => labels.contains(&(label.clone(), *combinations)),
            LabelGroup::Child { .. } => false,
        });
        let Some(drawn) = drawn else {
            let is_child = |(group, _): &(LabelGroup, u64)| matches!(group, LabelGroup::Child { label: child, .. } if child == label);
            let sets = &source.distinct_values_per_label_set;
            let problem = if groups.iter().any(is_child) {
                "its values depend on its parent's. Remove it from zipf_exponent_per_label in \
                 the workload, or from parent_labels in the data description"
                    .to_owned()
            } else if let Some(set) = sets.iter().find(|set| set.labels.contains(label)) {
                format!(
                    "its values depend on those of the other labels in the entry [{}] of \
                     distinct_values_per_label_set. Remove it from zipf_exponent_per_label, or \
                     remove that entry",
                    set.labels.join(", ")
                )
            } else {
                "distinct_values_per_label does not have it. Add its number of values there, or \
                 remove it from zipf_exponent_per_label"
                    .to_owned()
            };
            return Err(bad(format!(
                "no skew can be made for the label {label} of zipf_exponent_per_label: {problem}"
            )));
        };
        if let Some((other, others)) = skewed[drawn].filter(|known| known.1 != exponent) {
            return Err(bad(format!(
                "zipf_exponent_per_label: {other} and {label} always occur together \
                 (distinct_values_per_label_set), so they need the same exponent, not {others} \
                 and {exponent}"
            )));
        }
        skewed[drawn] = Some((label, exponent));
    }
    let exponent = |skewed: Option<(&String, f64)>| skewed.map_or(0.0, |(_, exponent)| exponent);
    Ok(skewed.into_iter().map(exponent).collect())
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
        /// The lowest and highest value declared, before `sign`; infinite
        /// where none is.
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

/// What the values of each series are multiplied by, so that series differ.
#[derive(Debug, Clone, Copy)]
enum SeriesFactors {
    /// 1 for every series.
    One,
    /// 1 to [`SERIES_WEIGHTS`], over and over.
    Weights,
    /// [`MetricDescription::series_skewness`].
    Skewed { skewness: f64, series: f64 },
}

impl SeriesFactors {
    /// The factor of the label set numbered `index`.
    fn of(self, index: u64) -> f64 {
        match self {
            Self::One => 1.0,
            Self::Weights => (index % SERIES_WEIGHTS + 1) as f64,
            Self::Skewed { skewness, series } => {
                (series / (index + 1) as f64).powf(skewness).round()
            }
        }
    }

    fn largest(self) -> f64 {
        match self {
            Self::Weights => SERIES_WEIGHTS as f64,
            Self::One | Self::Skewed { .. } => self.of(0),
        }
    }
}

/// When each series of a counter resets: [`CounterResets`] in samples.
struct ResetSchedule {
    share_of_series: f64,
    min_samples: u64,
    max_samples: u64,
    seed: u64,
}

impl ResetSchedule {
    /// `family_seed` is the same for the parts of a histogram, which reset
    /// together.
    fn new(
        resets: &CounterResets,
        sample_interval_ms: u64,
        family_seed: u64,
    ) -> Result<Self, DataGenError> {
        if !(0.0..=1.0).contains(&resets.share_of_series) {
            return Err(bad(format!(
                "resets: share_of_series must be from 0 to 1, not {}",
                resets.share_of_series
            )));
        }
        let ms = |seconds: u64| seconds.saturating_mul(1000);
        let schedule = Self {
            share_of_series: resets.share_of_series,
            // Rounded to samples inside the declared range.
            min_samples: ms(resets.min_interval_s).div_ceil(sample_interval_ms),
            max_samples: ms(resets.max_interval_s) / sample_interval_ms,
            seed: splitmix64(family_seed),
        };
        if schedule.min_samples < 2 || resets.max_interval_s < resets.min_interval_s {
            return Err(bad(format!(
                "resets: min_interval_s must be at least two samples ({sample_interval_ms} ms \
                 each) and at most max_interval_s"
            )));
        }
        if schedule.max_samples < schedule.min_samples {
            return Err(bad(format!(
                "resets: a series resets after a whole number of samples ({sample_interval_ms} ms \
                 each), and none fits between min_interval_s {} and max_interval_s {}",
                resets.min_interval_s, resets.max_interval_s
            )));
        }
        Ok(schedule)
    }

    /// The sample at which series `series` last reset, up to sample `sample`.
    fn last_reset(&self, series: u64, sample: u64) -> Option<u64> {
        let mut rng = Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(self.seed, series));
        if rng.random::<f64>() >= self.share_of_series {
            return None;
        }
        let interval = rng.random_range(self.min_samples..=self.max_samples);
        // So that series with the same interval reset at different times.
        let first = rng.random_range(1..=interval);
        let since_first = sample.checked_sub(first)?;
        Some(first + since_first / interval * interval)
    }
}

/// Refuses a described distribution, times a factor up to `largest_factor`,
/// that goes past what the workload declares for the values, or a counter that
/// would decrease.
fn check_range(
    distribution: &DataDistribution,
    largest_factor: f64,
    kind: &Kind,
) -> Result<(), DataGenError> {
    let allowed = match kind {
        Kind::Gauge { range, .. } => *range,
        _ => (0.0, f64::INFINITY),
    };
    let (lowest, highest) = distribution.usual_range();
    // A factor of 1 or more moves a negative value down and another one up.
    let lowest = lowest.min(lowest * largest_factor);
    let highest = highest.max(highest * largest_factor);
    if lowest < allowed.0 || highest > allowed.1 {
        let sign_note = match kind {
            Kind::Gauge { sign, .. } if *sign < 0.0 => {
                " before the minus sign, which comes from column_signs: describe the values \
                 without it"
            }
            _ => "",
        };
        return Err(bad(format!(
            "the data description gives values from {lowest} to {highest}, but the workload \
             (metric_type, column_signs, column_magnitudes) allows only {} to {}{sign_note}",
            allowed.0, allowed.1
        )));
    }
    Ok(())
}

/// One metric of a workload and its series.
pub struct WorkloadMetric {
    pub name: String,
    /// `name`, or the histogram's that this is a part of.
    family: String,
    pub sample_interval_ms: u64,
    labels: Labels,
    /// Each label set, as value indexes ([`Labels::values`]).
    label_sets: Vec<Vec<u64>>,
    values: ValuesByTime,
    kind: Kind,
    /// Histograms: the share of the events that is counted, so that the
    /// values stay in the declared range. 1 when none is declared.
    share_of_events: f64,
    factors: SeriesFactors,
    /// A counter whose increases are described: what it starts from.
    counter_start: f64,
    resets: Option<ResetSchedule>,
    /// Counters: the most events one label set can have after
    /// [`COUNTER_LIFETIME_MS`].
    most_events: f64,
}

impl WorkloadMetric {
    /// `family` fixes the values, with the seed in `described`.
    fn new(
        name: &str,
        family: &str,
        labels: &Labels,
        sample_interval_ms: Option<u64>,
        described: &MetricDescription,
        mut kind: Kind,
    ) -> Result<Self, DataGenError> {
        let sample_interval_ms = sample_interval_ms.unwrap_or(DEFAULT_SAMPLE_INTERVAL_MS);
        // A counter's events per sample are drawn from 0 to this many, and as
        // many are added besides (`values_by_time`).
        let events_per_sample = (EVENTS_PER_SECOND * sample_interval_ms as f64 / 1000.0).max(1.0);
        let is_gauge = matches!(kind, Kind::Gauge { .. });
        let mut distribution = described.values.clone().unwrap_or_else(|| {
            let (lower_bound, upper_bound) = match &kind {
                Kind::Gauge { range, .. } if range.1.is_finite() => *range,
                Kind::Gauge { .. } => (1.0, 100.0),
                _ => (0.0, events_per_sample),
            };
            DataDistribution::Uniform(UniformParameter {
                lower_bound,
                // A range of one value is a constant, which no Uniform draws.
                upper_bound: upper_bound.max(lower_bound.next_up()),
                seed: 0,
            })
        });
        let family_seed = family
            .bytes()
            .fold(0, |seed, byte| splitmix64(seed ^ u64::from(byte)));
        distribution.set_seed(family_seed ^ distribution.seed());
        let description = TimeSeriesDescription {
            labels: labels.specs.clone(),
            series_num: labels.series_num,
            start_ms: COUNTERS_START_MS,
            sample_interval_ms,
            duration_ms: sample_interval_ms, // Not read: the series are endless.
            value_distribution: distribution,
            counter: !is_gauge,
            // The same for every metric: metrics with the same labels have the
            // same label sets, so queries can join them.
            seed: 0,
        };
        let label_sets = labels.covering(description.label_sets()?);
        let factors = match described.series_skewness {
            Some(skewness) if !skewness.is_finite() || skewness < 0.0 => {
                return Err(bad(format!(
                    "series_skewness must be 0 or more, not {skewness}"
                )))
            }
            Some(skewness) => SeriesFactors::Skewed {
                skewness,
                series: label_sets.len() as f64,
            },
            None if is_gauge || described.values.is_some() => SeriesFactors::One,
            None => SeriesFactors::Weights,
        };
        let is_described = described.values.is_some() || described.series_skewness.is_some();
        if is_described {
            check_range(&description.value_distribution, factors.largest(), &kind)?;
        }
        let most_events =
            COUNTER_LIFETIME_MS / sample_interval_ms as f64 * events_per_sample * factors.largest();
        if is_gauge && described.resets.is_some() {
            return Err(bad("resets: only counters and histograms reset".into()));
        }
        let resets = described.resets.as_ref();
        let resets = resets
            .map(|resets| ResetSchedule::new(resets, sample_interval_ms, family_seed))
            .transpose()?;
        if let (Some(_), Kind::Counter { range: Some(range) }) = (&resets, &mut kind) {
            // One event, in the unit that the value has.
            let smallest = match described.values {
                Some(_) => 1.0,
                None => range.1 / most_events,
            };
            if range.0 > smallest {
                return Err(bad(format!(
                    "resets: a counter can be as low as {smallest:e} after a reset, but the \
                     workload (column_magnitudes) allows only {:e} and more",
                    range.0
                )));
            }
            range.0 = 0.0;
        }
        let mut counter_start = 0.0;
        let values = match &mut kind {
            Kind::Counter { range } if described.values.is_some() => {
                let counters = description.counters_by_time()?;
                // Described increases are not scaled to fit a declared range,
                // as the default ones are.
                let (lowest, highest) = range.take().unwrap_or((0.0, LARGEST_EXACT));
                counter_start = lowest;
                let end_ms = COUNTERS_START_MS + COUNTER_LIFETIME_MS as i64;
                let reached = lowest + counters.value(0, end_ms) * factors.largest();
                if reached > highest.min(LARGEST_EXACT) {
                    return Err(bad(format!(
                        "with the described `values`, this counter reaches {reached:e} in 20 \
                         years, past the largest value declared (column_magnitudes) or possible, \
                         {highest:e}"
                    )));
                }
                counters
            }
            _ => description.values_by_time()?,
        };
        Ok(Self {
            name: name.to_owned(),
            family: family.to_owned(),
            sample_interval_ms,
            label_sets,
            values,
            labels: labels.clone(),
            kind,
            share_of_events: 1.0,
            factors,
            counter_start,
            resets,
            most_events,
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

    /// Counters: what series `series` counted before its last reset, which its
    /// value at `timestamp_ms` leaves out. So the increases from sample to
    /// sample are those of a counter that never resets.
    fn counted_before_last_reset(&self, series: u64, timestamp_ms: i64) -> f64 {
        let Some(resets) = &self.resets else {
            return 0.0;
        };
        let interval_ms = self.sample_interval_ms as i64;
        let sample = (timestamp_ms - COUNTERS_START_MS).max(0) / interval_ms;
        resets.last_reset(series, sample as u64).map_or(0.0, |at| {
            let before_ms = COUNTERS_START_MS + (at as i64 - 1) * interval_ms;
            self.values.value(series, before_ms).floor()
        })
    }

    /// The series of the label set numbered `index`: the labels of each, in
    /// the order of their names and with `__name__`, and its value at
    /// `timestamp_ms`.
    pub fn series(&self, index: usize, timestamp_ms: i64) -> Vec<(Vec<(String, String)>, f64)> {
        let mut labels = self.labels.values(&self.label_sets[index]);
        labels.push(("__name__".to_owned(), self.name.clone()));
        let value = self.values.value(index as u64, timestamp_ms);
        let factor = self.factors.of(index as u64);
        let counted = value.floor() * factor;
        let counted_before = self.counted_before_last_reset(index as u64, timestamp_ms) * factor;
        let events = counted - counted_before;
        let of_histogram = |events: f64| (events * self.share_of_events).floor();
        // Rounded before the difference is taken, so that a reset does not
        // change what the histogram counts.
        let of_histogram = of_histogram(counted) - of_histogram(counted_before);
        // By series; the durations are exponentially distributed.
        let mean_duration_s = SHORTEST_MEAN_DURATION_S * (index as u64 * 3 % 10 + 1) as f64;
        let value = match &self.kind {
            // The few values outside the declared range are moved to its ends:
            // those of an unbounded distribution (`check_range`), and of a
            // range of one value, which is drawn a little wider.
            Kind::Gauge { sign, range } => (value * factor).clamp(range.0, range.1) * sign,
            Kind::Counter { range: None } => self.counter_start + events,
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
    use serde_json::{json, Value};

    use super::*;

    /// 2026-12-31, in ms.
    const NOW_MS: i64 = 1_798_700_000_000;

    fn metrics(language: Value, sources: Value) -> Result<Vec<WorkloadMetric>, DataGenError> {
        let workload = json!({
            "query_workload": {"language": language, "repeating_queries": []},
            "data_workload": {"arrival": "unknown", "sources": sources},
        });
        let workload = serde_json::from_value(workload).unwrap();
        workload_metrics(&workload, &DataDescription::default())
    }

    /// The metrics of `sources` with the data description `description`.
    fn with_description(
        sources: Value,
        description: Value,
    ) -> Result<Vec<WorkloadMetric>, DataGenError> {
        let workload = json!({"query_workload": {"language": "promql"},
            "data_workload": {"sources": sources}});
        workload_metrics(
            &serde_json::from_value(workload).unwrap(),
            &serde_json::from_value(description).unwrap(),
        )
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

    /// Fewer combinations of two labels than one of them has values: the series
    /// are as many as declared and all different, and some values have none.
    #[test]
    fn labels_may_have_more_values_than_combinations() {
        for series_count in [625, 5000] {
            let metrics = promql(json!({"m": {"series_count": series_count,
                "distinct_values_per_label": {"endpoint": 630, "service": 25},
                "distinct_values_per_label_set":
                    [{"labels": ["service", "endpoint"], "distinct_values": 625}]}}));
            let series = series(&metrics[0], NOW_MS);
            assert_eq!(series.len(), series_count);
            assert_eq!(values_of(&series, "endpoint").len(), 625);
            assert_eq!(values_of(&series, "service").len(), 25);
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

    /// A described gauge takes its values from the distribution, inside the
    /// declared magnitudes: the rare values past them become the largest.
    #[test]
    fn a_described_gauge_follows_its_distribution() {
        let values = |sources: Value, values: Value| -> Vec<f64> {
            let description = json!({"metrics": {"latency": {"values": values}}});
            let metrics = with_description(json!({"latency": sources}), description).unwrap();
            let at = |second: i64| series(&metrics[0], NOW_MS + second * 1000).into_values();
            (0..100).flat_map(at).collect()
        };
        let share = |values: &[f64], test: fn(f64) -> bool| {
            values.iter().filter(|v| test(**v)).count() as f64 / values.len() as f64
        };
        let zipf = values(
            json!({"series_count": 100}),
            json!({"kind": "zipf", "skewness": 1.1, "population_size": 1000, "seed": 1}),
        );
        // The share of value 1 in Zipf(1.1) over 1000 values.
        let ones = 1.0 / (1..=1000).map(|i| f64::from(i).powf(-1.1)).sum::<f64>();
        assert!((share(&zipf, |v| v == 1.0) - ones).abs() < 0.02);
        assert!(zipf.iter().any(|v| *v > 500.0));

        let latency = json!({"kind": "log_normal", "median": 50.0, "sigma": 0.5, "seed": 1});
        let declared = json!({"series_count": 100, "column_signs": {"value": "non_positive"},
            "column_magnitudes": {"value": {"min_abs": 1.0, "max_abs": 235.0}}});
        let latency = values(declared, latency);
        assert!((share(&latency, |v| v > -50.0) - 0.5).abs() < 0.02);
        assert!(latency.iter().all(|v| (-235.0..=-1.0).contains(v)));
        assert!(latency.contains(&-235.0));
    }

    /// A described counter grows by draws of the distribution, and two
    /// generators of the same files agree on it at any time.
    #[test]
    fn a_described_counter_grows_by_its_distribution() {
        let make = |seed: u64| {
            let sources = json!({"requests": {"metric_type": "counter", "series_count": 100}});
            let values =
                json!({"kind": "zipf", "skewness": 1.1, "population_size": 1000, "seed": seed});
            let description = json!({"metrics": {"requests": {"values": values}}});
            with_description(sources, description).unwrap().remove(0)
        };
        let (metric, again) = (make(1), make(1));
        let (earlier, now) = (series(&metric, NOW_MS), series(&metric, NOW_MS + 1000));
        let increases: Vec<f64> = now.iter().map(|(l, value)| value - earlier[l]).collect();
        assert!(increases.iter().all(|i| (1.0..=1000.0).contains(i)));
        assert!(increases.iter().filter(|i| **i < 10.0).count() > 30);
        assert!(increases.iter().any(|i| *i > 100.0));
        assert_eq!(series(&again, NOW_MS + 1000), now);
        assert_ne!(series(&make(2), NOW_MS + 1000), now);
    }

    /// `series_skewness` makes the first series the largest.
    #[test]
    fn skewed_series_differ_in_size() {
        let sources = json!({"busy": {"series_count": 100},
            "d_bucket": {"metric_type": "histogram", "series_count": 1200}});
        let description = json!({"metrics": {"busy": {"series_skewness": 1.0},
            "d": {"series_skewness": 1.0}}});
        for metric in with_description(sources, description).unwrap() {
            let mean = |index| {
                let value = |second: i64| metric.series(index, NOW_MS + second * 1000)[0].1;
                (0..500).map(value).sum::<f64>()
            };
            if metric.name == "busy" || metric.name == "d_count" {
                let ratio = mean(0) / mean(9);
                assert!((ratio / 10.0 - 1.0).abs() < 0.1, "{} {ratio}", metric.name);
            }
        }
    }

    /// The described share of the series resets, each at its own interval in
    /// the described range. With the resets corrected as `increase` does, the
    /// counter is the one that never resets. A histogram's parts reset at the
    /// same time and stay cumulative.
    #[test]
    fn counters_reset_and_keep_their_increases() {
        let sources = json!({
            "requests": {"metric_type": "counter", "series_count": 200, "sample_interval": 5000},
            "skewed": {"metric_type": "counter", "series_count": 200, "sample_interval": 5000},
            "d": {"metric_type": "histogram", "sample_interval": 5000},
            "d_bucket": {"series_count": 2400}});
        let make = |resets: Value| {
            let values = json!({"kind": "zipf", "skewness": 1.1, "population_size": 50, "seed": 1});
            let description = json!({"metrics": {"requests": {"resets": resets},
                "skewed": {"values": values, "resets": resets}, "d": {"resets": resets}}});
            with_description(sources.clone(), description).unwrap()
        };
        // 120 to 240 samples.
        let resets = json!({"share_of_series": 0.3, "min_interval_s": 600, "max_interval_s": 1200});
        let (with, without) = (make(resets), make(json!(null)));
        for (with, without) in with.iter().zip(&without) {
            let mut resetting = 0;
            for index in 0..200 {
                let at = |metric: &WorkloadMetric, sample: i64| -> Vec<f64> {
                    let series = metric.series(index, NOW_MS + sample * 5000);
                    series.into_iter().map(|(_, value)| value).collect()
                };
                let first = at(with, 0);
                let mut earlier = first.clone();
                let mut increase = vec![0.0; first.len()];
                let mut reset_at = Vec::new();
                for sample in 1..=1000 {
                    let now = at(with, sample);
                    assert!(now.is_sorted());
                    let last = now.len() - 1;
                    if now[last] < earlier[last] {
                        reset_at.push(sample);
                    }
                    for (i, value) in now.iter().enumerate() {
                        let before = if *value < earlier[i] { 0.0 } else { earlier[i] };
                        increase[i] += value - before;
                    }
                    earlier = now;
                }
                let between: Vec<i64> = reset_at.windows(2).map(|r| r[1] - r[0]).collect();
                assert!(
                    between.iter().all(|n| (120..=240).contains(n)),
                    "{between:?}"
                );
                assert!(between.windows(2).all(|n| n[0] == n[1]), "{between:?}");
                resetting += usize::from(!reset_at.is_empty());
                let (start, end) = (at(without, 0), at(without, 1000));
                let last = first.len() - 1;
                // Buckets round down, and so do not add up exactly.
                let error = (increase[last] - (end[last] - start[last])).abs();
                assert!(error <= 1e-9 * end[last], "{} {error}", with.name);
            }
            assert!((40..=80).contains(&resetting), "{} {resetting}", with.name);
        }
        let series_at = |name: &str, sample: i64| {
            let metric = with.iter().find(|m| m.name == name).unwrap();
            metric.series(7, NOW_MS + sample * 5000).pop().unwrap().1
        };
        assert!((0..1000).all(|s| series_at("d_bucket", s) == series_at("d_count", s)));
    }

    /// Each value of a label belongs to one value of its parent, also where a
    /// metric does not have the parent itself, and every metric puts it in the
    /// same one.
    #[test]
    fn a_label_value_has_one_parent() {
        let counts = json!({"region": 4, "service": 20, "job": 200, "host": 40, "code": 3});
        let sources = json!({
            "all": {"series_count": 3000, "distinct_values_per_label": counts,
                "distinct_values_per_label_set": [
                    {"labels": ["region", "service"], "distinct_values": 20},
                    {"labels": ["job", "region"], "distinct_values": 200},
                    {"labels": ["host", "job"], "distinct_values": 400}]},
            "jobs": {"series_count": 200,
                "distinct_values_per_label": {"region": 4, "job": 200}},
        });
        let parents = json!({"service": "region", "job": "service", "host": "service"});
        let description = json!({"parent_labels": parents});
        let metrics = with_description(sources, description).unwrap();
        let pairs = |metric: &WorkloadMetric, child: &str, parent: &str| {
            let of = |labels: &Vec<(String, String)>, name: &str| {
                labels.iter().find(|l| l.0 == name).unwrap().1.clone()
            };
            let series = series(metric, NOW_MS).into_keys();
            let pairs = series.map(|labels| (of(&labels, child), of(&labels, parent)));
            pairs
                .collect::<BTreeMap<_, _>>()
                .into_iter()
                .collect::<BTreeSet<_>>()
        };
        let combinations = |metric: &WorkloadMetric, labels: [&str; 2]| {
            let series = series(metric, NOW_MS).into_keys();
            let values = series.map(|all| {
                let named = all.into_iter().filter(|l| labels.contains(&l.0.as_str()));
                named.collect::<Vec<_>>()
            });
            values.collect::<BTreeSet<_>>().len()
        };
        let [all, jobs] = &metrics[..] else {
            panic!("two metrics")
        };
        assert_eq!(series(all, NOW_MS).len(), 3000);
        assert_eq!(combinations(all, ["region", "service"]), 20);
        assert_eq!(combinations(all, ["region", "job"]), 200);
        assert_eq!(combinations(all, ["service", "job"]), 200);
        assert_eq!(combinations(all, ["host", "job"]), 400);
        assert_eq!(pairs(all, "job", "region"), pairs(jobs, "job", "region"));
        // Every value, even with as few series as jobs.
        assert_eq!(pairs(jobs, "job", "region").len(), 200);
    }

    /// A label declared as skewed gets that share of the series per value.
    #[test]
    fn a_declared_skew_sets_the_series_per_value() {
        // Alone; with every label set needed; with `instance` declared; and with
        // a label that depends on it.
        let host = json!({"host": 100});
        let host_and_code = json!({"host": 100, "code": 50});
        let racks = json!([{"labels": ["host", "rack"], "distinct_values": 100}]);
        for (counts, sets) in [
            (&host, json!([])),
            (&host_and_code, json!([])),
            (&json!({"host": 100, "instance": 2}), json!([])),
            (&host, racks),
        ] {
            let metrics = promql(json!({"up": {"series_count": 5000,
                "distinct_values_per_label": counts, "distinct_values_per_label_set": sets,
                "zipf_exponent_per_label": {"host": 1.0}}}));
            let series = series(&metrics[0], NOW_MS);
            assert_eq!(series.len(), 5000);
            let weights: f64 = (1..=100).map(|i| 1.0 / f64::from(i)).sum();
            for (host, rank) in [("host_0", 1.0), ("host_1", 2.0), ("host_9", 10.0)] {
                let has = |labels: &&Vec<(String, String)>| labels.iter().any(|l| l.1 == host);
                let share = series.keys().filter(has).count() as f64 / 5000.0;
                let declared = 1.0 / rank / weights;
                assert!(
                    (share - declared).abs() < 0.02,
                    "{host}: {share} {declared}"
                );
            }
        }
    }

    /// The entries of a histogram share a declared skew, as they do counts.
    #[test]
    fn a_declared_skew_holds_for_a_histogram() {
        let metrics = promql(json!({
            "d": {"metric_type": "histogram", "zipf_exponent_per_label": {"job": 2.0},
                "distinct_values_per_label": {"job": 10, "le": 4}},
            "d_count": {"series_count": 2000, "zipf_exponent_per_label": {"job": 2.0}}}));
        let declared = 1.0 / (1..=10).map(|i| f64::from(i).powi(-2)).sum::<f64>();
        for (metric, all) in metrics.iter().zip([8000, 2000, 2000]) {
            let series = series(metric, NOW_MS);
            assert_eq!(series.len(), all);
            let has = |labels: &&Vec<(String, String)>| labels.iter().any(|l| l.1 == "job_0");
            let share = series.keys().filter(has).count() as f64 / all as f64;
            assert!((share - declared).abs() < 0.04, "{share} {declared}");
        }
    }

    /// Two generators with the same files agree with every option in use,
    /// whatever each made before.
    #[test]
    fn two_generators_of_one_description_agree() {
        let make = || {
            let counter = json!({"metric_type": "counter", "series_count": 300,
                "distinct_values_per_label": {"region": 4, "service": 20},
                "zipf_exponent_per_label": {"region": 0.5}});
            let resets =
                json!({"share_of_series": 0.5, "min_interval_s": 20, "max_interval_s": 60});
            let values = json!({"kind": "pareto", "alpha": 1.5, "scale": 3.0, "seed": 1});
            let description = json!({"parent_labels": {"service": "region"}, "metrics": {
                "requests": {"values": values, "series_skewness": 0.5, "resets": resets}}});
            let sources = json!({"requests": counter});
            with_description(sources, description).unwrap().remove(0)
        };
        let (first, second) = (make(), make());
        let times = (0..100).map(|second| NOW_MS + second * 1000);
        let forward: Vec<Series> = times.clone().map(|time| series(&first, time)).collect();
        let backward = times.rev().map(|time| series(&second, time));
        assert!(forward.iter().rev().eq(backward.collect::<Vec<_>>().iter()));
    }

    /// Labels that contradict the workload are refused with the reason.
    #[test]
    fn labels_that_contradict_the_workload_are_refused() {
        let metric = |set: u64, zipf: Value| {
            json!({"m": {"distinct_values_per_label": {"region": 4, "service": 20, "zone": 6},
                "distinct_values_per_label_set":
                    [{"labels": ["region", "service"], "distinct_values": set}],
                "zipf_exponent_per_label": zipf}})
        };
        let histogram = |of_bucket: Value, of_count: Value| {
            json!({"d": {"metric_type": "histogram", "zipf_exponent_per_label": of_bucket,
                    "distinct_values_per_label": {"job": 10, "le": 4}},
                "d_count": {"zipf_exponent_per_label": of_count}})
        };
        for (sources, parents, reason) in [
            (
                metric(40, json!({})),
                json!({"service": "region"}),
                "says 40",
            ),
            (
                metric(20, json!({})),
                json!({"zone": "region"}),
                "has to be a multiple",
            ),
            (metric(20, json!({})), json!({"pod": "region"}), "no metric"),
            (
                metric(20, json!({})),
                json!({"service": "region", "region": "service"}),
                "its own parent",
            ),
            (
                metric(20, json!({"service": 1.0})),
                json!({"service": "region"}),
                "Remove it from zipf_exponent_per_label in the workload, or from parent_labels",
            ),
            (
                metric(20, json!({"region": 1.0})),
                json!({}),
                "the entry [region, service] of distinct_values_per_label_set. Remove it",
            ),
            (
                metric(20, json!({"pod": 1.0})),
                json!({}),
                "does not have it",
            ),
            (
                metric(20, json!({"zone": -1.0})),
                json!({}),
                "the exponent of zone must be 0 or more",
            ),
            (
                json!({"m": {"distinct_values_per_label": {"region": 4, "service": 20, "job": 200},
                    "distinct_values_per_label_set":
                        [{"labels": ["region", "service"], "distinct_values": 19}]}}),
                json!({"job": "service"}),
                "service, a parent in parent_labels, alone has 20",
            ),
            (
                json!({"m": {"distinct_values_per_label": {"host": 9, "rack": 9},
                    "distinct_values_per_label_set":
                        [{"labels": ["host", "rack"], "distinct_values": 9}],
                    "zipf_exponent_per_label": {"host": 1.0, "rack": 2.0}}}),
                json!({}),
                "host and rack always occur together",
            ),
            (
                json!({"m": {"distinct_values_per_label": {"region": 4, "job": 200}},
                    "n": {"distinct_values_per_label": {"region": 4, "service": 20, "job": 100}}}),
                json!({"service": "region", "job": "service"}),
                "each region has 50 values of job in m and 25 in n",
            ),
            (
                histogram(json!({"job": 1.0}), json!({"job": 2.0})),
                json!({}),
                "the exponent of job in zipf_exponent_per_label: 1 and 2",
            ),
            (
                histogram(json!({"le": 1.0}), json!({})),
                json!({}),
                "has `le`",
            ),
            (
                histogram(json!({"pod": 1.0}), json!({})),
                json!({}),
                "does not have it",
            ),
        ] {
            let description = json!({"parent_labels": parents});
            let error = with_description(sources, description.clone());
            let error = error.err().expect("refused").to_string();
            assert!(error.contains(reason), "{description}: {error}");
        }
    }

    /// A description that the workload contradicts is refused with the reason.
    #[test]
    fn a_description_that_contradicts_the_workload_is_refused() {
        let range = json!({"value": {"min_abs": 1.0, "max_abs": 100.0}});
        let gauge = json!({"m": {"series_count": 10, "column_magnitudes": range}});
        let positive = json!({"m": {"column_signs": {"value": "non_negative"}}});
        let negative = json!({"m": {"column_signs": {"value": "non_positive"}}});
        let counter = json!({"m": {"metric_type": "counter"}});
        let every_10_s = json!({"m": {"metric_type": "counter", "sample_interval": 10_000}});
        let small = json!({"m": {"metric_type": "counter", "column_magnitudes": range}});
        let histogram = json!({"m_bucket": {"metric_type": "histogram"}});
        let zipf = json!({"kind": "zipf", "skewness": 1.1, "population_size": 1000, "seed": 1});
        let normal = json!({"kind": "normal", "mean": 1.0, "standard_deviation": 1.0, "seed": 1});
        let huge = json!({"kind": "pareto", "alpha": 1.0, "scale": 1e9, "seed": 1});
        let resets = |share: f64, min: u64, max: u64| {
            json!({"m": {"resets":
                {"share_of_series": share, "min_interval_s": min, "max_interval_s": max}}})
        };
        for (sources, described, reason) in [
            (&gauge, resets(0.1, 60, 90), "only counters and histograms"),
            (&small, resets(0.1, 60, 90), "allows only 1e0 and more"),
            (&counter, resets(1.1, 60, 90), "from 0 to 1"),
            (&counter, resets(0.1, 90, 60), "at most max_interval_s"),
            (&counter, resets(0.1, 1, 60), "at least two samples"),
            (&every_10_s, resets(0.1, 10, 30), "at least two samples"),
            (&every_10_s, resets(0.1, 61, 69), "none fits between"),
            (
                &gauge,
                json!({"m": {"values": zipf}}),
                "allows only 1 to 100",
            ),
            (
                &gauge,
                json!({"m": {"series_skewness": 1.0}}),
                "allows only 1 to 100",
            ),
            (
                &positive,
                json!({"m": {"values": normal}}),
                "allows only 0 to inf",
            ),
            (
                &negative,
                json!({"m": {"values": {"kind": "uniform", "lower_bound": -5.0,
                    "upper_bound": -1.0, "seed": 1}}}),
                "describe the values without it",
            ),
            (
                &counter,
                json!({"m": {"values": normal}}),
                "allows only 0 to inf",
            ),
            (&counter, json!({"m": {"values": huge}}), "in 20 years"),
            (&small, json!({"m": {"values": zipf}}), "in 20 years"),
            (
                &histogram,
                json!({"m": {"values": zipf}}),
                "not for histograms",
            ),
            (&histogram, json!({"m_bucket": {}}), "without `_bucket`"),
            (&counter, json!({"n": {}}), "does not list"),
            (
                &counter,
                json!({"m": {"series_skewness": -1.0}}),
                "0 or more",
            ),
        ] {
            let description = json!({"metrics": described});
            let error = with_description(sources.clone(), description.clone());
            let error = error.err().expect("refused").to_string();
            assert!(error.contains(reason), "{description}: {error}");
        }
    }
}
