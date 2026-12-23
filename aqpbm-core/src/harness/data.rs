//! Data: samples, their JSONL form, the `data/<metric>.datagen.json` record
//! a run keeps instead of the samples, and the refresh chunks an engine
//! ingests.
//!
//! Every engine reads the same samples: `aqpbm-datagen`'s
//! `TimeSeriesDescription` on the left-open grid `(start, start + duration]`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aqpbm_datagen::{
    sample_offsets_ms, series_stream_seed, splitmix64, DataDistribution, OwnedTimeSeriesSamples,
    Sampler, TimeSeriesDescription,
};
use rand::{Rng, SeedableRng};
use rand_xoshiro::Xoshiro256PlusPlus;
use serde::{Deserialize, Serialize};

use crate::accuracy::declared_truth::Series;
use crate::harness::engine::WorkloadSpec;

/// A series' labels, `__name__` included, such as
/// `{__name__: "m", job: "job_0"}`.
pub type SeriesLabels = BTreeMap<String, String>;

/// One sample.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    /// Shared by every sample of the series: generating a sample clones a
    /// pointer, not the label map.
    pub labels: Arc<SeriesLabels>,
    pub ts_ms: i64,
    pub value: f64,
}

/// Reads one sample per line, `{"labels": {...}, "ts_ms": 1, "value": 2.0}`;
/// blank lines are skipped. A bad line is an error naming its 0-based index.
pub fn read_samples_jsonl(text: &str) -> Result<Vec<Sample>, SampleReadError> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(line, text)| {
            serde_json::from_str(text).map_err(|error| SampleReadError {
                line,
                message: error.to_string(),
            })
        })
        .collect()
}

/// A JSONL line that is not a sample.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("samples line {line}: {message}")]
pub struct SampleReadError {
    /// 0-based line index.
    pub line: usize,
    pub message: String,
}

/// `data/<metric>.datagen.json`: the generator description and seed of one
/// metric, never the samples. Regenerating from it gives bit-identical samples.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataRecord {
    /// Written as the `__name__` label of every series.
    pub metric: String,
    pub description: TimeSeriesDescription,
}

/// The samples of one refresh: every sample in `(end_ms - refresh, end_ms]`,
/// time-major.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SampleChunk {
    pub end_ms: i64,
    pub samples: Vec<Sample>,
}

/// The record's samples cut into refresh chunks `(end - refresh_ms, end]`,
/// with ends `start + refresh_ms`, `start + 2 refresh_ms`, ... A sample on a
/// chunk end belongs to the chunk it ends. A generator error ends the chunks
/// with that error.
/// Example: 2 series every 10 s over 60 s from `start`, refresh 30 s: a chunk
/// ending at `start + 30 s` with the samples at 10, 20 and 30 s, and one
/// ending at `start + 60 s` with those at 40, 50 and 60 s. When the
/// duration is not a multiple of the refresh, the last chunk ends on the
/// next refresh end after it.
pub fn refresh_chunks(
    record: &DataRecord,
    refresh_ms: u64,
) -> Result<impl Iterator<Item = Result<SampleChunk, DataError>>, DataError> {
    if refresh_ms == 0 {
        return Err(DataError::ZeroRefresh);
    }
    let generated = record
        .description
        .generate()
        .map_err(|error| DataError::Generator {
            metric: record.metric.clone(),
            message: error.to_string(),
        })?;
    let labels = generated
        .labels
        .iter()
        .map(|pairs| {
            let mut labels: SeriesLabels = pairs.iter().cloned().collect();
            labels.insert("__name__".into(), record.metric.clone());
            Arc::new(labels)
        })
        .collect();
    let description = &record.description;
    let chunk_count = description.duration_ms.div_ceil(refresh_ms);
    Ok(RefreshChunks {
        metric: record.metric.clone(),
        samples: generated.into_samples(),
        labels,
        start_ms: description.start_ms,
        refresh_ms,
        chunk_count,
        next_chunk: 0,
        pending: None,
        finished: false,
    })
}

/// The iterator of [`refresh_chunks`]; it owns the generated series and
/// draws samples as the chunks are taken.
struct RefreshChunks {
    metric: String,
    samples: OwnedTimeSeriesSamples,
    /// Series `i`'s labels, `__name__` included.
    labels: Vec<Arc<SeriesLabels>>,
    start_ms: i64,
    refresh_ms: u64,
    chunk_count: u64,
    /// 0-based index of the next chunk; it ends at `start + (index + 1) refresh`.
    next_chunk: u64,
    /// A sample drawn past the previous chunk's end.
    pending: Option<Sample>,
    /// After the last chunk or an error.
    finished: bool,
}

impl Iterator for RefreshChunks {
    type Item = Result<SampleChunk, DataError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished || self.next_chunk >= self.chunk_count {
            return None;
        }
        self.next_chunk += 1;
        let end_ms = self.start_ms + (self.next_chunk * self.refresh_ms) as i64;
        let mut samples = Vec::new();
        if let Some(sample) = self.pending.take() {
            if sample.ts_ms > end_ms {
                self.pending = Some(sample);
                return Some(Ok(SampleChunk { end_ms, samples }));
            }
            samples.push(sample);
        }
        for item in self.samples.by_ref() {
            let (series, ts_ms, value) = match item {
                Ok(sample) => sample,
                Err(error) => {
                    self.finished = true;
                    return Some(Err(DataError::Generator {
                        metric: self.metric.clone(),
                        message: error.to_string(),
                    }));
                }
            };
            let sample = Sample {
                labels: Arc::clone(&self.labels[series]),
                ts_ms,
                value,
            };
            if ts_ms > end_ms {
                self.pending = Some(sample);
                break;
            }
            samples.push(sample);
        }
        Some(Ok(SampleChunk { end_ms, samples }))
    }
}

/// The refresh chunks of several metrics merged by end: one chunk per
/// distinct end, ascending, holding every record's samples of that refresh
/// (record by record, each time-major). The first generator error ends the
/// chunks with that error. Example: metrics `a` and `b` on one grid give one
/// chunk per refresh with the samples of both.
pub fn workload_chunks(
    records: &[DataRecord],
    refresh_ms: u64,
) -> Result<impl Iterator<Item = Result<SampleChunk, DataError>>, DataError> {
    let mut per_record: Vec<ChunkSource> = Vec::with_capacity(records.len());
    for record in records {
        per_record.push(Box::new(refresh_chunks(record, refresh_ms)?));
    }
    Ok(merged_by_end(per_record))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreparedDataLocation {
    pub root: Option<PathBuf>,
    pub block_samples: Option<usize>,
    pub generated: Option<PathBuf>,
}

pub fn workload_sample_chunks(
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
    refresh_ms: u64,
) -> Result<impl Iterator<Item = Result<SampleChunk, DataError>>, DataError> {
    let mut sources: Vec<ChunkSource> = Vec::with_capacity(workload.data.len() + 1);
    for record in &workload.data {
        sources.push(Box::new(refresh_chunks(record, refresh_ms)?));
    }
    if !workload.data_files.is_empty() {
        if refresh_ms == 0 {
            return Err(DataError::ZeroRefresh);
        }
        sources.push(data_file_chunks(workload, data_root, prepared, refresh_ms)?);
    }
    if !workload.metrics.is_empty() {
        if refresh_ms == 0 {
            return Err(DataError::ZeroRefresh);
        }
        let series = metric_series(workload, data_root)?;
        let start_ms = workload.start_ms.unwrap_or(0);
        let duration_ms = workload.duration_ms.unwrap_or(0).max(0) as u64;
        sources.push(Box::new(SeriesChunks::new(
            series,
            start_ms,
            refresh_ms,
            duration_ms.div_ceil(refresh_ms),
        )));
    }
    Ok(merged_by_end(sources))
}

pub fn workload_series(
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
) -> Result<Vec<Series>, DataError> {
    let mut out = Vec::new();
    for record in &workload.data {
        let generator = |error: aqpbm_datagen::DataGenError| DataError::Generator {
            metric: record.metric.clone(),
            message: error.to_string(),
        };
        let generated = record.description.generate().map_err(generator)?;
        let label_pairs = generated.labels.clone();
        let mut points: Vec<Vec<(i64, f64)>> = vec![Vec::new(); label_pairs.len()];
        for sample in generated.into_samples() {
            let (index, ts_ms, value) = sample.map_err(generator)?;
            points[index].push((ts_ms, value));
        }
        for (pairs, points) in label_pairs.iter().zip(points) {
            let mut labels: SeriesLabels = pairs.iter().cloned().collect();
            labels.insert("__name__".into(), record.metric.clone());
            out.push(Series { labels, points });
        }
    }
    out.extend(metric_series(workload, data_root)?);
    out.extend(data_file_series(workload, data_root, prepared)?);
    Ok(out)
}

fn data_files_error(workload: &WorkloadSpec, message: String) -> DataError {
    DataError::Generator {
        metric: workload.name.clone(),
        message,
    }
}

#[cfg(feature = "import")]
fn data_file_cursor(
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
) -> Result<(crate::harness::prepared_data::SampleCursor, i64, i64), DataError> {
    use crate::harness::prepared_data::PreparedSet;
    let set = PreparedSet::open_prepared(&workload.data_files, data_root, prepared)
        .map_err(|error| data_files_error(workload, format!("{error:#}")))?;
    let (start_ms, duration_ms) = match (workload.start_ms, workload.duration_ms) {
        (Some(start_ms), Some(duration_ms)) => (start_ms, duration_ms),
        _ => {
            return Err(data_files_error(
                workload,
                "a workload with data_files needs start_ms and duration_ms: the span (start, start + duration] of data to write".into(),
            ))
        }
    };
    let through_ms = start_ms + duration_ms;
    let cursor = set
        .cursor(start_ms, through_ms)
        .map_err(|error| data_files_error(workload, format!("{error:#}")))?;
    Ok((cursor, start_ms, through_ms))
}

#[cfg(feature = "import")]
fn data_file_chunks(
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
    refresh_ms: u64,
) -> Result<ChunkSource, DataError> {
    let (mut cursor, start_ms, through_ms) = data_file_cursor(workload, data_root, prepared)?;
    let name = workload.name.clone();
    let mut end_ms = start_ms;
    Ok(Box::new(std::iter::from_fn(move || {
        if end_ms >= through_ms {
            return None;
        }
        end_ms += refresh_ms as i64;
        Some(
            cursor
                .take_through(end_ms, usize::MAX)
                .map(|samples| SampleChunk { end_ms, samples })
                .map_err(|error| DataError::Generator {
                    metric: name.clone(),
                    message: format!("{error:#}"),
                }),
        )
    })))
}

#[cfg(feature = "import")]
fn data_file_series(
    workload: &WorkloadSpec,
    data_root: &Path,
    prepared: &PreparedDataLocation,
) -> Result<Vec<Series>, DataError> {
    if workload.data_files.is_empty() {
        return Ok(Vec::new());
    }
    let (mut cursor, _, through_ms) = data_file_cursor(workload, data_root, prepared)?;
    let mut points: BTreeMap<Arc<SeriesLabels>, Vec<(i64, f64)>> = BTreeMap::new();
    loop {
        let samples = cursor
            .take_through(through_ms, 1 << 20)
            .map_err(|error| data_files_error(workload, format!("{error:#}")))?;
        if samples.is_empty() {
            break;
        }
        for sample in samples {
            points
                .entry(sample.labels)
                .or_default()
                .push((sample.ts_ms, sample.value));
        }
    }
    Ok(points
        .into_iter()
        .map(|(labels, points)| Series {
            labels: (*labels).clone(),
            points,
        })
        .collect())
}

#[cfg(not(feature = "import"))]
fn data_file_chunks(
    workload: &WorkloadSpec,
    _data_root: &Path,
    _prepared: &PreparedDataLocation,
    _refresh_ms: u64,
) -> Result<ChunkSource, DataError> {
    Err(data_files_error(
        workload,
        "reading data_files needs aqpbm-core's import feature".into(),
    ))
}

#[cfg(not(feature = "import"))]
fn data_file_series(
    workload: &WorkloadSpec,
    _data_root: &Path,
    _prepared: &PreparedDataLocation,
) -> Result<Vec<Series>, DataError> {
    if workload.data_files.is_empty() {
        return Ok(Vec::new());
    }
    Err(data_files_error(
        workload,
        "reading data_files needs aqpbm-core's import feature".into(),
    ))
}

type ChunkSource = Box<dyn Iterator<Item = Result<SampleChunk, DataError>>>;

struct SeriesChunks {
    labels: Vec<Arc<SeriesLabels>>,
    points: Vec<Vec<(i64, f64)>>,
    next_point: Vec<usize>,
    start_ms: i64,
    refresh_ms: u64,
    chunk_count: u64,
    next_chunk: u64,
}

impl SeriesChunks {
    fn new(series: Vec<Series>, start_ms: i64, refresh_ms: u64, chunk_count: u64) -> SeriesChunks {
        let next_point = vec![0; series.len()];
        let (labels, points) = series
            .into_iter()
            .map(|series| (Arc::new(series.labels), series.points))
            .unzip();
        SeriesChunks {
            labels,
            points,
            next_point,
            start_ms,
            refresh_ms,
            chunk_count,
            next_chunk: 0,
        }
    }
}

impl Iterator for SeriesChunks {
    type Item = Result<SampleChunk, DataError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next_chunk >= self.chunk_count {
            return None;
        }
        self.next_chunk += 1;
        let end_ms = self.start_ms + (self.next_chunk * self.refresh_ms) as i64;
        let mut drawn: Vec<(i64, usize, f64)> = Vec::new();
        for (index, points) in self.points.iter().enumerate() {
            let from = self.next_point[index];
            let to = from + points[from..].partition_point(|&(t, _)| t <= end_ms);
            drawn.extend(points[from..to].iter().map(|&(t, v)| (t, index, v)));
            self.next_point[index] = to;
        }
        drawn.sort_by_key(|&(t, index, _)| (t, index));
        let samples = drawn
            .into_iter()
            .map(|(ts_ms, index, value)| Sample {
                labels: Arc::clone(&self.labels[index]),
                ts_ms,
                value,
            })
            .collect();
        Some(Ok(SampleChunk { end_ms, samples }))
    }
}

fn merged_by_end(
    sources: Vec<ChunkSource>,
) -> impl Iterator<Item = Result<SampleChunk, DataError>> {
    let mut per_record: Vec<std::iter::Peekable<ChunkSource>> =
        sources.into_iter().map(Iterator::peekable).collect();
    let mut finished = false;
    std::iter::from_fn(move || {
        if finished {
            return None;
        }
        let mut end_ms = None;
        for chunks in &mut per_record {
            match chunks.peek() {
                None => {}
                Some(Err(_)) => {
                    finished = true;
                    return chunks.next();
                }
                Some(Ok(chunk)) => {
                    end_ms = Some(end_ms.map_or(chunk.end_ms, |e: i64| e.min(chunk.end_ms)))
                }
            }
        }
        let end_ms = end_ms?;
        let mut samples = Vec::new();
        for chunks in &mut per_record {
            if let Some(Ok(chunk)) =
                chunks.next_if(|item| matches!(item, Ok(c) if c.end_ms == end_ms))
            {
                samples.extend(chunk.samples);
            }
        }
        Some(Ok(SampleChunk { end_ms, samples }))
    })
}

/// Data that cannot be generated or cut.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DataError {
    /// The description is invalid, or a counter passed 2^53 while generating.
    #[error("data of metric {metric}: {message}")]
    Generator { metric: String, message: String },
    /// A refresh interval of 0.
    #[error("refresh_ms must be > 0")]
    ZeroRefresh,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricSpec {
    pub name: String,
    pub sample_interval_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_distinct_per_evaluation: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub floor: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub non_negative: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_from_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_series_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub series: Vec<SeriesGroup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<Import>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub table: serde_json::Value,
    #[serde(default = "unit_scale")]
    pub time_scale: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_ns: Option<i64>,
}

fn unit_scale() -> f64 {
    1.0
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeriesGroup {
    #[serde(default = "one")]
    pub count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_interval_ms: Option<i64>,
    pub labels: BTreeMap<String, String>,
    pub baseline: DataDistribution,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<Phase>,
}

fn one() -> usize {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Phase {
    pub start_offset_ms: i64,
    pub end_offset_ms: i64,
    pub ramp_ms: i64,
    #[serde(default)]
    pub stagger_ms: i64,
    pub change: Change,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum Change {
    Mix {
        share: f64,
        distribution: DataDistribution,
    },
    Scale {
        factor: f64,
    },
    /// Multiplies how often the series samples: factor 25 writes 25 samples where the baseline writes one.
    Rate {
        factor: f64,
    },
}

impl MetricSpec {
    pub fn series_count(&self) -> u64 {
        self.planned_series_count
            .unwrap_or_else(|| self.series.iter().map(|g| g.count as u64).sum())
    }

    pub fn planned_sample_interval_ms(&self) -> i64 {
        match self.label_from_value {
            Some(_) => self.sample_interval_ms * self.series_count() as i64,
            None => self.sample_interval_ms,
        }
    }

    pub fn sample_interval_of(&self, group: &SeriesGroup) -> i64 {
        group.sample_interval_ms.unwrap_or(self.sample_interval_ms)
    }

    pub fn rows_per_second(&self) -> f64 {
        if self.import.is_some() {
            let streams = match self.label_from_value {
                Some(_) => 1,
                None => self.series_count(),
            };
            return streams as f64 * 1000.0 / self.sample_interval_ms as f64;
        }
        self.series
            .iter()
            .map(|g| {
                let streams = match self.label_from_value {
                    Some(_) => 1,
                    None => g.count,
                };
                streams as f64 * 1000.0 / self.sample_interval_of(g) as f64
            })
            .sum()
    }

    pub fn check(&self) -> Result<(), String> {
        if self.import.is_some() != self.series.is_empty() {
            return Err(format!(
                "metric {} needs either series to generate or a table to import, not both",
                self.name
            ));
        }
        if self.import.is_some() && self.planned_series_count.is_none() {
            return Err(format!(
                "metric {} is imported, so it needs planned_series_count",
                self.name
            ));
        }
        if self.import.as_ref().is_some_and(|i| i.time_scale <= 0.0) {
            return Err(format!("metric {} needs a positive time_scale", self.name));
        }
        if self.sample_interval_ms <= 0
            || self.series.iter().any(|g| self.sample_interval_of(g) <= 0)
        {
            return Err(format!(
                "metric {} needs a positive sample_interval_ms",
                self.name
            ));
        }
        if self.label_from_value.is_some() && self.planned_series_count.is_none() {
            return Err(format!(
                "metric {} draws its series from values, so it needs planned_series_count",
                self.name
            ));
        }
        for phase in self.series.iter().flat_map(|g| &g.phases) {
            let share = match phase.change {
                Change::Mix { share, .. } => share,
                Change::Scale { .. } => 0.0,
                Change::Rate { factor } if factor > 0.0 => 0.0,
                Change::Rate { .. } => {
                    return Err(format!(
                        "a rate phase of {} needs a positive factor",
                        self.name
                    ))
                }
            };
            if !(0.0..=1.0).contains(&share)
                || phase.start_offset_ms >= phase.end_offset_ms
                || phase.ramp_ms < 0
            {
                return Err(format!(
                    "phase {phase:?} of {} is not a span with a share in [0, 1]",
                    self.name
                ));
            }
        }
        Ok(())
    }
}

pub fn intensity(phase: &Phase, offset_ms: i64, shift_ms: i64) -> f64 {
    let start = phase.start_offset_ms + shift_ms;
    let end = phase.end_offset_ms + shift_ms;
    if offset_ms < start || offset_ms >= end {
        return 0.0;
    }
    if phase.ramp_ms == 0 {
        return 1.0;
    }
    let rise = (offset_ms - start + 1) as f64 / phase.ramp_ms as f64;
    let fall = (end - offset_ms) as f64 / phase.ramp_ms as f64;
    rise.min(fall).min(1.0)
}

const PHASE_CHOICE_TAG: u64 = u64::MAX;

fn tagged_seed(seed: u64, tag: u64) -> u64 {
    match tag {
        0 => seed,
        tag => splitmix64(seed ^ splitmix64(tag)),
    }
}

struct GroupStream<'a> {
    metric: &'a MetricSpec,
    group: &'a SeriesGroup,
    index: i64,
    distributions: Vec<(Sampler, Xoshiro256PlusPlus)>,
    phase_distribution: Vec<Option<usize>>,
    choice: Xoshiro256PlusPlus,
}

impl<'a> GroupStream<'a> {
    fn new(
        seed: u64,
        metric: &'a MetricSpec,
        group: &'a SeriesGroup,
        stream: u64,
        index: i64,
    ) -> Result<GroupStream<'a>, DataError> {
        let mut known: Vec<&DataDistribution> = vec![&group.baseline];
        let mut phase_distribution = Vec::new();
        for phase in &group.phases {
            phase_distribution.push(match &phase.change {
                Change::Mix { distribution, .. } => Some(
                    known
                        .iter()
                        .position(|d| *d == distribution)
                        .unwrap_or_else(|| {
                            known.push(distribution);
                            known.len() - 1
                        }),
                ),
                Change::Scale { .. } | Change::Rate { .. } => None,
            });
        }
        let distributions = known
            .iter()
            .zip(0u64..)
            .map(|(d, tag)| {
                let sampler = d.sampler().map_err(|error| DataError::Generator {
                    metric: metric.name.clone(),
                    message: error.to_string(),
                })?;
                Ok((
                    sampler,
                    Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(
                        tagged_seed(d.seed(), tag),
                        stream,
                    )),
                ))
            })
            .collect::<Result<_, DataError>>()?;
        Ok(GroupStream {
            metric,
            group,
            index,
            distributions,
            phase_distribution,
            choice: Xoshiro256PlusPlus::seed_from_u64(series_stream_seed(
                tagged_seed(seed, PHASE_CHOICE_TAG),
                stream,
            )),
        })
    }

    fn draw(&mut self, offset_ms: i64) -> f64 {
        let u = self.choice.random::<f64>();
        let mut chosen = None;
        let mut cumulative = 0.0;
        let mut scale = 1.0;
        for (phase, distribution) in self.group.phases.iter().zip(&self.phase_distribution) {
            let w = intensity(phase, offset_ms, self.index * phase.stagger_ms);
            if w == 0.0 {
                continue;
            }
            match (&phase.change, distribution) {
                (Change::Mix { share, .. }, Some(index)) => {
                    cumulative += share * w;
                    if chosen.is_none() && u < cumulative {
                        chosen = Some(*index);
                    }
                }
                (Change::Scale { factor }, _) => scale *= 1.0 + w * (factor - 1.0),
                _ => {}
            }
        }
        let (sampler, rng) = &mut self.distributions[chosen.unwrap_or(0)];
        let mut value = sampler.sample(rng) * scale;
        if self.metric.floor {
            value = value.floor();
        }
        if self.metric.non_negative {
            value = value.max(0.0);
        }
        value
    }
}

/// Offsets in ms of one stream's samples: one every `interval_ms` on `aqpbm-datagen`'s grid
/// (`sample_offsets_ms`, the first one interval after the start), more often while a rate phase holds.
fn group_offsets(group: &SeriesGroup, interval_ms: i64, duration_ms: i64, index: i64) -> Vec<i64> {
    let rates: Vec<(&Phase, f64)> = group
        .phases
        .iter()
        .filter_map(|phase| match phase.change {
            Change::Rate { factor } => Some((phase, factor)),
            _ => None,
        })
        .collect();
    if rates.is_empty() {
        return sample_offsets_ms(interval_ms as u64, duration_ms as u64)
            .map(|offset| offset as i64)
            .collect();
    }
    let mut out = Vec::new();
    let mut offset = 0.0f64;
    loop {
        let at = offset.round() as i64;
        let rate: f64 = rates
            .iter()
            .map(|(phase, factor)| {
                1.0 + intensity(phase, at, index * phase.stagger_ms) * (factor - 1.0)
            })
            .product();
        offset += interval_ms as f64 / rate;
        if offset > duration_ms as f64 {
            return out;
        }
        out.push(offset.round() as i64);
    }
}

fn group_labels(metric: &MetricSpec, group: &SeriesGroup, index: usize) -> SeriesLabels {
    let mut labels: SeriesLabels = group
        .labels
        .iter()
        .map(|(k, v)| (k.clone(), v.replace("{i}", &index.to_string())))
        .collect();
    labels.insert("__name__".into(), metric.name.clone());
    labels
}

#[cfg(feature = "import")]
fn imported(
    start_ms: i64,
    duration_ms: i64,
    metric: &MetricSpec,
    import: &Import,
    data_root: &Path,
) -> Result<Vec<Series>, DataError> {
    use aqpbm_datagen::{ColumnData, ExternalTableDescription};
    let failed = |message: String| DataError::Generator {
        metric: metric.name.clone(),
        message,
    };
    let description: ExternalTableDescription = serde_json::from_value(import.table.clone())
        .map_err(|error| failed(format!("the table to import: {error}")))?;
    let table = description
        .load(data_root)
        .map_err(|error| failed(format!("loading the table: {error}")))?
        .ok_or_else(|| failed("the table has no records".into()))?;
    let groups = description.group_columns.len();
    let first_group = table.column_num as usize - 1 - groups;
    let times = table
        .column(0)
        .and_then(ColumnData::as_i64)
        .map_err(|error| failed(error.to_string()))?;
    let values = table
        .column(table.column_num as usize - 1)
        .and_then(ColumnData::as_f64)
        .map_err(|error| failed(error.to_string()))?;
    let labels_of: Vec<&[String]> = (first_group..first_group + groups)
        .map(|i| table.column(i).and_then(ColumnData::as_string))
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| failed(error.to_string()))?;
    let first = import
        .origin_ns
        .unwrap_or_else(|| times.iter().copied().min().unwrap_or(0));
    let mut by_labels: BTreeMap<SeriesLabels, Vec<(i64, f64)>> = BTreeMap::new();
    for row in 0..times.len() {
        let offset_ms = 1 + ((times[row] - first) as f64 / 1e6 * import.time_scale) as i64;
        if offset_ms < 1 || offset_ms > duration_ms {
            continue;
        }
        let mut labels = BTreeMap::from([("__name__".to_string(), metric.name.clone())]);
        for (column, values) in description.group_columns.iter().zip(&labels_of) {
            labels.insert(column.clone(), values[row].clone());
        }
        let mut value = values[row];
        if let Some(label) = &metric.label_from_value {
            labels.insert(label.clone(), (value as u64).to_string());
            value = 1.0;
        }
        by_labels
            .entry(labels)
            .or_default()
            .push((start_ms + offset_ms, value));
    }
    Ok(by_labels
        .into_iter()
        .map(|(labels, mut points)| {
            points.sort_by_key(|&(t, _)| t);
            Series { labels, points }
        })
        .collect())
}

#[cfg(not(feature = "import"))]
fn imported(
    _start_ms: i64,
    _duration_ms: i64,
    metric: &MetricSpec,
    _import: &Import,
    _data_root: &Path,
) -> Result<Vec<Series>, DataError> {
    Err(DataError::Generator {
        metric: metric.name.clone(),
        message: "importing a table needs aqpbm-core's import feature".into(),
    })
}

pub fn metric_series(workload: &WorkloadSpec, data_root: &Path) -> Result<Vec<Series>, DataError> {
    if workload.metrics.is_empty() {
        return Ok(Vec::new());
    }
    workload.check().map_err(|message| DataError::Generator {
        metric: workload.name.clone(),
        message,
    })?;
    let start_ms = workload.start_ms.unwrap_or(0);
    let duration_ms = workload.duration_ms.unwrap_or(0);
    let seed = workload.seed.unwrap_or(0);
    let mut out = Vec::new();
    let mut stream = 0u64;
    for metric in &workload.metrics {
        if let Some(import) = &metric.import {
            out.extend(imported(start_ms, duration_ms, metric, import, data_root)?);
            continue;
        }
        for group in &metric.series {
            let interval_ms = metric.sample_interval_of(group);
            if let Some(label) = &metric.label_from_value {
                let mut drawn = GroupStream::new(seed, metric, group, stream, 0)?;
                stream += 1;
                let mut by_value: BTreeMap<u64, Vec<(i64, f64)>> = BTreeMap::new();
                for offset_ms in group_offsets(group, interval_ms, duration_ms, 0) {
                    let value = drawn.draw(offset_ms) as u64;
                    by_value
                        .entry(value)
                        .or_default()
                        .push((start_ms + offset_ms, 1.0));
                }
                for (value, points) in by_value {
                    let mut labels = group_labels(metric, group, 0);
                    labels.insert(label.clone(), value.to_string());
                    out.push(Series { labels, points });
                }
                continue;
            }
            for index in 0..group.count {
                let mut drawn = GroupStream::new(seed, metric, group, stream, index as i64)?;
                stream += 1;
                let points = group_offsets(group, interval_ms, duration_ms, index as i64)
                    .into_iter()
                    .map(|offset_ms| (start_ms + offset_ms, drawn.draw(offset_ms)))
                    .collect();
                out.push(Series {
                    labels: group_labels(metric, group, index),
                    points,
                });
            }
        }
    }
    Ok(out)
}
