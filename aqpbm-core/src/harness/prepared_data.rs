use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, sync_channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use anyhow::{bail, Context, Result};
use aqpbm_datagen::JsonLinesReader;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::harness::data::{metric_series, PreparedDataLocation, Sample, SeriesLabels};
use crate::harness::engine::{
    DataFile, DataFileFormat, MetricLabelNames, SeriesRegions, WorkloadSpec,
};
use crate::settings::settings;

pub const PREPARED_FORMAT_VERSION: u32 = 1;
const RECORD_BYTES: usize = 20;
const MANIFEST: &str = "manifest.json";
const SERIES: &str = "series.jsonl.zst";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrepareOptions {
    pub block_samples: usize,
    pub sort_buffer_samples: usize,
    pub parallel_files: usize,
}

impl Default for PrepareOptions {
    fn default() -> Self {
        PrepareOptions {
            block_samples: 4 << 20,
            sort_buffer_samples: 64 << 20,
            parallel_files: 8,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRecord {
    pub path: String,
    pub bytes: u64,
    pub modified_unix_ns: i64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockRecord {
    pub file: String,
    pub first_ms: i64,
    pub last_ms: i64,
    pub samples: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedManifest {
    pub format_version: u32,
    pub source: SourceRecord,
    pub block_samples: usize,
    pub lines: u64,
    pub series: u64,
    pub samples: u64,
    pub null_values: u64,
    pub empty_labels: u64,
    pub first_ms: Option<i64>,
    pub last_ms: Option<i64>,
    pub blocks: Vec<BlockRecord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedSeries {
    pub labels: SeriesLabels,
    pub samples: u64,
    pub first_ms: i64,
    pub last_ms: i64,
    pub min_value: f64,
    pub max_value: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Record {
    ts: i64,
    id: u32,
    value: f64,
}

impl Record {
    fn encode(&self) -> [u8; RECORD_BYTES] {
        let mut out = [0u8; RECORD_BYTES];
        out[..8].copy_from_slice(&self.ts.to_le_bytes());
        out[8..12].copy_from_slice(&self.id.to_le_bytes());
        out[12..].copy_from_slice(&self.value.to_le_bytes());
        out
    }

    fn decode(bytes: &[u8; RECORD_BYTES]) -> Record {
        Record {
            ts: i64::from_le_bytes(bytes[..8].try_into().expect("8 bytes")),
            id: u32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")),
            value: f64::from_le_bytes(bytes[12..].try_into().expect("8 bytes")),
        }
    }
}

struct RecordInput {
    input: BufReader<zstd::stream::read::Decoder<'static, BufReader<File>>>,
    path: PathBuf,
    records: u64,
}

fn open_records(path: &Path) -> Result<RecordInput> {
    let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    Ok(RecordInput {
        input: BufReader::with_capacity(
            settings().file_buffer_bytes,
            zstd::stream::read::Decoder::new(file)
                .with_context(|| format!("reading {}", path.display()))?,
        ),
        path: path.to_path_buf(),
        records: 0,
    })
}

fn read_record(input: &mut RecordInput) -> Result<Option<Record>> {
    let mut bytes = [0u8; RECORD_BYTES];
    let mut filled = 0;
    while filled < RECORD_BYTES {
        match input.input.read(&mut bytes[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "reading {} after {} records",
                        input.path.display(),
                        input.records
                    )
                })
            }
        }
    }
    match filled {
        0 => Ok(None),
        RECORD_BYTES => {
            input.records += 1;
            Ok(Some(Record::decode(&bytes)))
        }
        partial => bail!(
            "{} ends inside a record: {partial} of its {RECORD_BYTES} bytes after {} records",
            input.path.display(),
            input.records
        ),
    }
}

fn check_block_samples(input: &RecordInput, block: &BlockRecord) -> Result<()> {
    if input.records != block.samples {
        bail!(
            "{} holds {} samples, but its manifest says {}",
            input.path.display(),
            input.records,
            block.samples
        );
    }
    Ok(())
}

type RecordOutput = zstd::stream::write::Encoder<'static, BufWriter<File>>;

fn create_records(path: &Path) -> Result<RecordOutput> {
    let file = File::create(path).with_context(|| format!("creating {}", path.display()))?;
    Ok(zstd::stream::write::Encoder::new(
        BufWriter::with_capacity(settings().file_buffer_bytes, file),
        settings().prepared_data_compression_level,
    )?)
}

fn finish_records(output: RecordOutput) -> Result<()> {
    output.finish()?.flush()?;
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn identity(path: &Path) -> Result<(u64, i64)> {
    let metadata = fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    let modified = metadata
        .modified()?
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_nanos() as i64)
        .unwrap_or(0);
    Ok((metadata.len(), modified))
}

fn cache_key(path: &Path, bytes: u64, modified: i64, options: &PrepareOptions) -> Result<String> {
    let absolute =
        fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    let text = format!(
        "{PREPARED_FORMAT_VERSION}\n{}\n{bytes}\n{modified}\n{}",
        absolute.display(),
        options.block_samples
    );
    Ok(hex(&Sha256::digest(text.as_bytes()))[..24].to_string())
}

fn read_manifest(directory: &Path) -> Result<PreparedManifest> {
    let text = fs::read_to_string(directory.join(MANIFEST))?;
    Ok(serde_json::from_str(&text)?)
}

fn check_sha256(logical: &str, actual: &str, expected: Option<&str>) -> Result<()> {
    match expected {
        Some(expected) if !expected.eq_ignore_ascii_case(actual) => {
            bail!("data file {logical} has sha256 {actual}, but the spec expects {expected}")
        }
        _ => Ok(()),
    }
}

pub fn prepare_file(
    source: &Path,
    logical: &str,
    prepared_root: &Path,
    expected_sha256: Option<&str>,
    options: &PrepareOptions,
) -> Result<PathBuf> {
    let (bytes, modified) = identity(source)?;
    let key = cache_key(source, bytes, modified, options)?;
    let target = prepared_root.join(&key);
    if let Ok(manifest) = read_manifest(&target) {
        if manifest.format_version == PREPARED_FORMAT_VERSION
            && manifest.source.bytes == bytes
            && manifest.source.modified_unix_ns == modified
            && manifest.block_samples == options.block_samples
        {
            check_sha256(logical, &manifest.source.sha256, expected_sha256)?;
            return Ok(target);
        }
    }
    let partial = prepared_root.join(format!("{key}.partial-{}", std::process::id()));
    let _ = fs::remove_dir_all(&partial);
    fs::create_dir_all(partial.join("runs"))
        .with_context(|| format!("creating {}", partial.display()))?;
    fs::create_dir_all(partial.join("blocks"))?;
    let built = build(source, logical, bytes, modified, &partial, options).and_then(|manifest| {
        check_sha256(logical, &manifest.source.sha256, expected_sha256)?;
        Ok(manifest)
    });
    if let Err(error) = built {
        let _ = fs::remove_dir_all(&partial);
        return Err(error);
    }
    fs::remove_dir_all(partial.join("runs"))?;
    let _ = fs::remove_dir_all(&target);
    fs::rename(&partial, &target)
        .with_context(|| format!("moving {} to {}", partial.display(), target.display()))?;
    Ok(target)
}

fn write_run(buffer: &mut Vec<Record>, directory: &Path, index: usize) -> Result<PathBuf> {
    buffer.sort_unstable_by_key(|record| (record.ts, record.id));
    let path = directory.join(format!("{index:06}.bin.zst"));
    let mut output = create_records(&path)?;
    for record in buffer.iter() {
        output.write_all(&record.encode())?;
    }
    finish_records(output)?;
    buffer.clear();
    Ok(path)
}

fn check_overlaps(
    logical: &str,
    series: &[PreparedSeries],
    ranges: &mut [Vec<(i64, i64, u64)>],
) -> Result<()> {
    for (id, spans) in ranges.iter_mut().enumerate() {
        if spans.len() < 2 {
            continue;
        }
        spans.sort_unstable();
        for pair in spans.windows(2) {
            if pair[1].0 <= pair[0].1 {
                bail!(
                    "{logical}: lines {} and {} hold the series {:?} over overlapping times ({}..{} and {}..{})",
                    pair[0].2,
                    pair[1].2,
                    series[id].labels,
                    pair[0].0,
                    pair[0].1,
                    pair[1].0,
                    pair[1].1
                );
            }
        }
    }
    Ok(())
}

struct BlockWriter {
    directory: PathBuf,
    block_samples: usize,
    blocks: Vec<BlockRecord>,
    current: Option<(RecordOutput, BlockRecord)>,
}

impl BlockWriter {
    fn push(&mut self, record: &Record) -> Result<()> {
        let full = self
            .current
            .as_ref()
            .is_some_and(|(_, block)| block.samples as usize >= self.block_samples);
        if full {
            self.finish_current()?;
        }
        if self.current.is_none() {
            let file = format!("{:06}.bin.zst", self.blocks.len());
            let output = create_records(&self.directory.join(&file))?;
            self.current = Some((
                output,
                BlockRecord {
                    file,
                    first_ms: record.ts,
                    last_ms: record.ts,
                    samples: 0,
                },
            ));
        }
        let (output, block) = self.current.as_mut().expect("opened above");
        output.write_all(&record.encode())?;
        block.last_ms = record.ts;
        block.samples += 1;
        Ok(())
    }

    fn finish_current(&mut self) -> Result<()> {
        if let Some((output, block)) = self.current.take() {
            finish_records(output)?;
            self.blocks.push(block);
        }
        Ok(())
    }
}

fn merge_runs(runs: &[PathBuf], blocks: &mut BlockWriter, logical: &str) -> Result<()> {
    let mut inputs: Vec<RecordInput> = runs
        .iter()
        .map(|path| open_records(path))
        .collect::<Result<_>>()?;
    let mut pending: Vec<Option<Record>> = Vec::with_capacity(inputs.len());
    let mut heap = BinaryHeap::new();
    for (index, input) in inputs.iter_mut().enumerate() {
        let record = read_record(input)?;
        if let Some(record) = record {
            heap.push(Reverse((record.ts, record.id, index)));
        }
        pending.push(record);
    }
    let mut previous: Option<(i64, u32)> = None;
    while let Some(Reverse((ts, id, index))) = heap.pop() {
        let record = pending[index]
            .take()
            .expect("a pending record per heap entry");
        if previous == Some((ts, id)) {
            bail!("{logical}: two samples of one series at {ts} ms");
        }
        previous = Some((ts, id));
        blocks.push(&record)?;
        let next = read_record(&mut inputs[index])?;
        if let Some(next) = next {
            heap.push(Reverse((next.ts, next.id, index)));
        }
        pending[index] = next;
    }
    blocks.finish_current()
}

fn build(
    source: &Path,
    logical: &str,
    bytes: u64,
    modified: i64,
    directory: &Path,
    options: &PrepareOptions,
) -> Result<PreparedManifest> {
    let hasher = Arc::new(Mutex::new(Sha256::new()));
    let tap = Arc::clone(&hasher);
    let reader = JsonLinesReader::open_observed(
        source,
        settings().data_file_read_buffer_bytes,
        Box::new(move |bytes| tap.lock().expect("hasher lock").update(bytes)),
    )?;
    let runs_directory = directory.join("runs");
    let mut ids: HashMap<SeriesLabels, u32> = HashMap::new();
    let mut series: Vec<PreparedSeries> = Vec::new();
    let mut ranges: Vec<Vec<(i64, i64, u64)>> = Vec::new();
    let mut buffer: Vec<Record> = Vec::with_capacity(options.sort_buffer_samples.min(1 << 22));
    let mut runs = Vec::new();
    let (mut lines, mut null_values, mut empty_labels, mut samples) = (0u64, 0u64, 0u64, 0u64);
    for line in reader {
        let line = line?;
        lines += 1;
        null_values += line.null_values;
        empty_labels += line.empty_labels;
        let (Some(&(first, _)), Some(&(last, _))) = (line.points.first(), line.points.last())
        else {
            continue;
        };
        let next = series.len() as u32;
        let id = *ids.entry(line.labels.clone()).or_insert(next);
        if id == next {
            series.push(PreparedSeries {
                labels: line.labels,
                samples: 0,
                first_ms: i64::MAX,
                last_ms: i64::MIN,
                min_value: f64::INFINITY,
                max_value: f64::NEG_INFINITY,
            });
            ranges.push(Vec::new());
        }
        let entry = &mut series[id as usize];
        ranges[id as usize].push((first, last, line.line));
        entry.samples += line.points.len() as u64;
        entry.first_ms = entry.first_ms.min(first);
        entry.last_ms = entry.last_ms.max(last);
        samples += line.points.len() as u64;
        for (ts, value) in line.points {
            entry.min_value = entry.min_value.min(value);
            entry.max_value = entry.max_value.max(value);
            buffer.push(Record { ts, id, value });
            if buffer.len() >= options.sort_buffer_samples {
                runs.push(write_run(&mut buffer, &runs_directory, runs.len())?);
            }
        }
    }
    if !buffer.is_empty() {
        runs.push(write_run(&mut buffer, &runs_directory, runs.len())?);
    }
    drop(buffer);
    check_overlaps(logical, &series, &mut ranges)?;
    drop(ranges);
    let sha256 = hex(&hasher.lock().expect("hasher lock").clone().finalize());
    let mut blocks = BlockWriter {
        directory: directory.join("blocks"),
        block_samples: options.block_samples.max(1),
        blocks: Vec::new(),
        current: None,
    };
    merge_runs(&runs, &mut blocks, logical)?;
    write_series(directory, &series)?;
    let manifest = PreparedManifest {
        format_version: PREPARED_FORMAT_VERSION,
        source: SourceRecord {
            path: logical.to_string(),
            bytes,
            modified_unix_ns: modified,
            sha256,
        },
        block_samples: options.block_samples,
        lines,
        series: series.len() as u64,
        samples,
        null_values,
        empty_labels,
        first_ms: series.iter().map(|entry| entry.first_ms).min(),
        last_ms: series.iter().map(|entry| entry.last_ms).max(),
        blocks: blocks.blocks,
    };
    write_manifest(directory, &manifest)?;
    Ok(manifest)
}

fn write_series(directory: &Path, series: &[PreparedSeries]) -> Result<()> {
    let mut table = zstd::stream::write::Encoder::new(
        BufWriter::new(File::create(directory.join(SERIES))?),
        3,
    )?;
    for entry in series {
        serde_json::to_writer(&mut table, entry)?;
        table.write_all(b"\n")?;
    }
    table.finish()?.flush()?;
    Ok(())
}

fn write_manifest(directory: &Path, manifest: &PreparedManifest) -> Result<()> {
    fs::write(
        directory.join(MANIFEST),
        serde_json::to_string_pretty(manifest)?,
    )?;
    Ok(())
}

pub fn has_generated_series(workload: &WorkloadSpec) -> bool {
    !workload.data.is_empty() || !workload.metrics.is_empty()
}

fn scheduled_span(workload: &WorkloadSpec) -> Result<(i64, i64)> {
    let (Some(after_ms), Some(duration_ms)) = (workload.start_ms, workload.duration_ms) else {
        bail!(
            "workload {} needs start_ms and duration_ms: the span (start, start + duration] of data to write",
            workload.name
        );
    };
    let through_ms = after_ms.checked_add(duration_ms).with_context(|| {
        format!(
            "workload {}: start_ms + duration_ms is out of range",
            workload.name
        )
    })?;
    Ok((after_ms, through_ms))
}

pub fn check_scheduled_data(workload: &WorkloadSpec) -> Result<()> {
    let (after_ms, through_ms) = scheduled_span(workload)?;
    if workload.data_files.is_empty() && !has_generated_series(workload) {
        bail!(
            "workload {} has a schedule and no data to write: give it data_files, data or metrics",
            workload.name
        );
    }
    for record in &workload.data {
        let description = &record.description;
        let end_ms = i128::from(description.start_ms) + i128::from(description.duration_ms);
        if end_ms < i128::from(through_ms) || description.start_ms >= through_ms {
            bail!(
                "workload {}: the description of metric {} covers ({}, {end_ms}], but the workload writes ({after_ms}, {through_ms}]: start it before the workload's end and give it a duration_ms that reaches that end",
                workload.name,
                record.metric,
                description.start_ms
            );
        }
    }
    Ok(())
}

type GeneratedSamples = Box<dyn Iterator<Item = Result<(i64, usize, f64)>>>;

fn generated_samples(
    workload: &WorkloadSpec,
    data_root: &Path,
) -> Result<(Vec<SeriesLabels>, Vec<GeneratedSamples>)> {
    let mut labels: Vec<SeriesLabels> = Vec::new();
    let mut sources: Vec<GeneratedSamples> = Vec::new();
    for record in &workload.data {
        let metric = record.metric.clone();
        let generated = record
            .description
            .generate()
            .with_context(|| format!("generating metric {metric}"))?;
        let first = labels.len();
        labels.extend(generated.labels.iter().map(|pairs| {
            let mut labels: SeriesLabels = pairs.iter().cloned().collect();
            labels.insert("__name__".into(), metric.clone());
            labels
        }));
        sources.push(Box::new(generated.into_samples().map(move |sample| {
            let (series, ts, value) =
                sample.with_context(|| format!("generating metric {metric}"))?;
            Ok((ts, first + series, value))
        })));
    }
    for series in metric_series(workload, data_root)? {
        let index = labels.len();
        labels.push(series.labels);
        sources.push(Box::new(
            series
                .points
                .into_iter()
                .map(move |(ts, value)| Ok((ts, index, value))),
        ));
    }
    Ok((labels, sources))
}

fn build_generated(
    workload: &WorkloadSpec,
    data_root: &Path,
    source: SourceRecord,
    directory: &Path,
    block_samples: usize,
) -> Result<PreparedManifest> {
    let (after_ms, through_ms) = scheduled_span(workload)?;
    let (labels, mut sources) = generated_samples(workload, data_root)?;
    let mut blocks = BlockWriter {
        directory: directory.join("blocks"),
        block_samples: block_samples.max(1),
        blocks: Vec::new(),
        current: None,
    };
    let mut series: Vec<PreparedSeries> = Vec::new();
    let mut ids: HashMap<&SeriesLabels, u32> = HashMap::new();
    let mut id_of: Vec<Option<u32>> = vec![None; labels.len()];
    let mut pending: Vec<Option<(usize, f64)>> = vec![None; sources.len()];
    let mut heap = BinaryHeap::new();
    let mut refill = |index: usize,
                      heap: &mut BinaryHeap<Reverse<(i64, usize)>>,
                      pending: &mut Vec<Option<(usize, f64)>>|
     -> Result<()> {
        for sample in sources[index].by_ref() {
            let (ts, from, value) = sample?;
            if ts <= after_ms {
                continue;
            }
            if ts <= through_ms {
                heap.push(Reverse((ts, index)));
                pending[index] = Some((from, value));
            }
            break;
        }
        Ok(())
    };
    for index in 0..pending.len() {
        refill(index, &mut heap, &mut pending)?;
    }
    let mut samples = 0u64;
    let mut same_time = 0u64;
    let mut previous_ms = i64::MIN;
    while let Some(Reverse((ts, index))) = heap.pop() {
        let (from, value) = pending[index]
            .take()
            .expect("a pending sample per heap entry");
        if ts < previous_ms {
            bail!(
                "workload {}: the generated samples of {:?} are not in time order: {ts} ms after {previous_ms} ms",
                workload.name,
                labels[from]
            );
        }
        previous_ms = ts;
        let id = *id_of[from].get_or_insert_with(|| {
            *ids.entry(&labels[from]).or_insert_with(|| {
                series.push(PreparedSeries {
                    labels: labels[from].clone(),
                    samples: 0,
                    first_ms: ts,
                    last_ms: i64::MIN,
                    min_value: value,
                    max_value: value,
                });
                (series.len() - 1) as u32
            })
        });
        let entry = &mut series[id as usize];
        same_time += u64::from(entry.last_ms == ts);
        entry.samples += 1;
        entry.last_ms = ts;
        entry.min_value = entry.min_value.min(value);
        entry.max_value = entry.max_value.max(value);
        samples += 1;
        blocks.push(&Record { ts, id, value })?;
        refill(index, &mut heap, &mut pending)?;
    }
    blocks.finish_current()?;
    if samples == 0 {
        bail!(
            "workload {}: its generated series have no sample in ({after_ms}, {through_ms}]",
            workload.name
        );
    }
    if same_time > 0 {
        eprintln!(
            "workload {}: {same_time} of its {samples} generated samples have the series and time of another; all are written, as in periodic queries without a schedule",
            workload.name
        );
    }
    write_series(directory, &series)?;
    let manifest = PreparedManifest {
        format_version: PREPARED_FORMAT_VERSION,
        source,
        block_samples,
        lines: 0,
        series: series.len() as u64,
        samples,
        null_values: 0,
        empty_labels: 0,
        first_ms: series.iter().map(|entry| entry.first_ms).min(),
        last_ms: series.iter().map(|entry| entry.last_ms).max(),
        blocks: blocks.blocks,
    };
    write_manifest(directory, &manifest)?;
    Ok(manifest)
}

#[derive(Debug, Clone)]
pub struct WriterShare {
    pub file: PreparedFile,
    pub sample_fraction: f64,
}

fn writer_of_each_series(set: &PreparedSet, writers: usize) -> HashMap<&SeriesLabels, usize> {
    let mut samples: HashMap<&SeriesLabels, u64> = HashMap::new();
    for entry in set.files.iter().flat_map(|file| &file.series) {
        *samples.entry(&entry.labels).or_default() += entry.samples;
    }
    let mut largest_first: Vec<(&SeriesLabels, u64)> = samples.into_iter().collect();
    largest_first.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let mut loads: BinaryHeap<Reverse<(u64, usize)>> =
        (0..writers).map(|writer| Reverse((0, writer))).collect();
    largest_first
        .into_iter()
        .map(|(labels, samples)| {
            let Reverse((load, writer)) = loads.pop().expect("at least one writer");
            loads.push(Reverse((load + samples, writer)));
            (labels, writer)
        })
        .collect()
}

struct WriterFile {
    directory: PathBuf,
    blocks: BlockWriter,
    series: Vec<PreparedSeries>,
    ids: HashMap<*const SeriesLabels, u32>,
    samples: u64,
}

impl WriterFile {
    fn create(directory: PathBuf, block_samples: usize) -> Result<WriterFile> {
        fs::create_dir_all(directory.join("blocks"))
            .with_context(|| format!("creating {}", directory.display()))?;
        Ok(WriterFile {
            blocks: BlockWriter {
                directory: directory.join("blocks"),
                block_samples: block_samples.max(1),
                blocks: Vec::new(),
                current: None,
            },
            directory,
            series: Vec::new(),
            ids: HashMap::new(),
            samples: 0,
        })
    }

    fn push(&mut self, sample: &Sample) -> Result<()> {
        let id = *self
            .ids
            .entry(Arc::as_ptr(&sample.labels))
            .or_insert_with(|| {
                self.series.push(PreparedSeries {
                    labels: (*sample.labels).clone(),
                    samples: 0,
                    first_ms: sample.ts_ms,
                    last_ms: sample.ts_ms,
                    min_value: sample.value,
                    max_value: sample.value,
                });
                (self.series.len() - 1) as u32
            });
        let entry = &mut self.series[id as usize];
        entry.samples += 1;
        entry.last_ms = sample.ts_ms;
        entry.min_value = entry.min_value.min(sample.value);
        entry.max_value = entry.max_value.max(sample.value);
        self.samples += 1;
        self.blocks.push(&Record {
            ts: sample.ts_ms,
            id,
            value: sample.value,
        })
    }

    fn finish(mut self, source: SourceRecord) -> Result<()> {
        self.blocks.finish_current()?;
        write_series(&self.directory, &self.series)?;
        write_manifest(
            &self.directory,
            &PreparedManifest {
                format_version: PREPARED_FORMAT_VERSION,
                source,
                block_samples: self.blocks.block_samples,
                lines: 0,
                series: self.series.len() as u64,
                samples: self.samples,
                null_values: 0,
                empty_labels: 0,
                first_ms: self.series.iter().map(|entry| entry.first_ms).min(),
                last_ms: self.series.iter().map(|entry| entry.last_ms).max(),
                blocks: self.blocks.blocks,
            },
        )
    }
}

fn write_writer_shares(
    set: &PreparedSet,
    (after_ms, through_ms): (i64, i64),
    writers: usize,
    source: &SourceRecord,
    directory: &Path,
    block_samples: usize,
) -> Result<()> {
    let writer_of = writer_of_each_series(set, writers);
    let mut writer_of_pointer: HashMap<*const SeriesLabels, usize> = HashMap::new();
    let mut files = (0..writers)
        .map(|writer| WriterFile::create(directory.join(format!("writer-{writer}")), block_samples))
        .collect::<Result<Vec<WriterFile>>>()?;
    let mut cursor = set.cursor(after_ms, through_ms)?;
    loop {
        let samples = cursor.take_through(through_ms, 1 << 16)?;
        if samples.is_empty() {
            break;
        }
        for sample in &samples {
            let writer = *writer_of_pointer
                .entry(Arc::as_ptr(&sample.labels))
                .or_insert_with(|| writer_of[&*sample.labels]);
            files[writer].push(sample)?;
        }
    }
    if let Some(empty) = files.iter().position(|file| file.samples == 0) {
        bail!(
            "writer {empty} of {writers} has no sample in ({after_ms}, {through_ms}]: use fewer writers than the {} series that have one",
            files.iter().map(|file| file.series.len()).sum::<usize>()
        );
    }
    for file in files {
        file.finish(source.clone())?;
    }
    Ok(())
}

fn prepare_writer_shares(
    set: &PreparedSet,
    workload: &WorkloadSpec,
    writers: usize,
    root: &Path,
    block_samples: usize,
) -> Result<Vec<WriterShare>> {
    if writers == 0 {
        bail!("writers must be at least 1");
    }
    let span = match (workload.start_ms, workload.duration_ms) {
        (None, None) => {
            let (first, last) = set
                .span_ms()
                .with_context(|| format!("workload {}: its data files are empty", workload.name))?;
            (first - 1, last)
        }
        _ => scheduled_span(workload)?,
    };
    let sources: Vec<(&str, &Option<String>)> = set
        .files
        .iter()
        .map(|file| (file.manifest.source.sha256.as_str(), &file.region))
        .collect();
    let description = serde_json::to_string(&(
        PREPARED_FORMAT_VERSION,
        block_samples,
        span,
        writers,
        &sources,
    ))?;
    let source = SourceRecord {
        path: format!("data files of workload {}, split by writer", workload.name),
        bytes: 0,
        modified_unix_ns: 0,
        sha256: hex(&Sha256::digest(description.as_bytes())),
    };
    let key = format!(
        "{}-{writers}-writers-{}",
        workload.name,
        &source.sha256[..24]
    );
    let target = root.join(&key);
    if !target.is_dir() {
        let partial = root.join(format!("{key}.partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&partial);
        fs::create_dir_all(&partial).with_context(|| format!("creating {}", partial.display()))?;
        if let Err(error) =
            write_writer_shares(set, span, writers, &source, &partial, block_samples)
        {
            let _ = fs::remove_dir_all(&partial);
            return Err(error);
        }
        fs::rename(&partial, &target)
            .with_context(|| format!("moving {} to {}", partial.display(), target.display()))?;
    }
    let files = (0..writers)
        .map(|writer| {
            PreparedFile::open(
                source.path.clone(),
                None,
                &target.join(format!("writer-{writer}")),
            )
        })
        .collect::<Result<Vec<PreparedFile>>>()?;
    let samples: u64 = files.iter().map(|file| file.manifest.samples).sum();
    Ok(files
        .into_iter()
        .map(|file| WriterShare {
            sample_fraction: file.manifest.samples as f64 / samples as f64,
            file,
        })
        .collect())
}

pub fn writer_shares(
    workload: &WorkloadSpec,
    data_root: &Path,
    location: &PreparedDataLocation,
    writers: usize,
    root: &Path,
) -> Result<Vec<WriterShare>> {
    let set = PreparedSet::open_prepared(&workload.data_files, data_root, location)?;
    prepare_writer_shares(
        &set,
        workload,
        writers,
        root,
        location.options().block_samples,
    )
}

pub fn prepare_generated(
    workload: &WorkloadSpec,
    data_root: &Path,
    generated_root: &Path,
    options: &PrepareOptions,
) -> Result<PreparedFile> {
    check_scheduled_data(workload)?;
    let description = serde_json::to_string(&(
        PREPARED_FORMAT_VERSION,
        options.block_samples,
        workload.start_ms,
        workload.duration_ms,
        workload.seed,
        &workload.data,
        &workload.metrics,
    ))?;
    let source = SourceRecord {
        path: format!("generated series of workload {}", workload.name),
        bytes: 0,
        modified_unix_ns: 0,
        sha256: hex(&Sha256::digest(description.as_bytes())),
    };
    let key = format!("{}-generated-{}", workload.name, &source.sha256[..24]);
    let target = generated_root.join(&key);
    let imports_a_table = workload
        .metrics
        .iter()
        .any(|metric| metric.import.is_some());
    let kept = !imports_a_table
        && read_manifest(&target).is_ok_and(|manifest| {
            manifest.format_version == PREPARED_FORMAT_VERSION && manifest.source == source
        });
    if !kept {
        let partial = generated_root.join(format!("{key}.partial-{}", std::process::id()));
        let _ = fs::remove_dir_all(&partial);
        fs::create_dir_all(partial.join("blocks"))
            .with_context(|| format!("creating {}", partial.display()))?;
        if let Err(error) = build_generated(
            workload,
            data_root,
            source.clone(),
            &partial,
            options.block_samples,
        ) {
            let _ = fs::remove_dir_all(&partial);
            return Err(error);
        }
        let _ = fs::remove_dir_all(&target);
        fs::rename(&partial, &target)
            .with_context(|| format!("moving {} to {}", partial.display(), target.display()))?;
    }
    PreparedFile::open(source.path, None, &target)
}

#[derive(Debug, Clone)]
pub struct PreparedFile {
    pub path: String,
    pub region: Option<String>,
    pub directory: PathBuf,
    pub manifest: PreparedManifest,
    pub series: Vec<PreparedSeries>,
}

impl PreparedFile {
    pub fn open(path: String, region: Option<String>, directory: &Path) -> Result<PreparedFile> {
        let manifest = read_manifest(directory)
            .with_context(|| format!("reading the manifest of {}", directory.display()))?;
        let table = zstd::stream::read::Decoder::new(File::open(directory.join(SERIES))?)?;
        let series = BufReader::new(table)
            .lines()
            .map(|line| Ok(serde_json::from_str(&line?)?))
            .collect::<Result<Vec<PreparedSeries>>>()?;
        Ok(PreparedFile {
            path,
            region,
            directory: directory.to_path_buf(),
            manifest,
            series,
        })
    }
}

#[derive(Debug, Clone)]
pub struct PreparedSet {
    pub files: Vec<PreparedFile>,
}

pub fn prepared_root(data_root: &Path) -> PathBuf {
    std::env::var_os("ASAPBENCH_PREPARED_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_root.join(".asapbench-prepared"))
}

impl PreparedDataLocation {
    fn root_for(&self, data_root: &Path) -> PathBuf {
        self.root
            .clone()
            .unwrap_or_else(|| prepared_root(data_root))
    }

    fn options(&self) -> PrepareOptions {
        let mut options = PrepareOptions::default();
        if let Some(block_samples) = self.block_samples {
            options.block_samples = block_samples;
        }
        options
    }
}

impl PreparedSet {
    pub fn prepare(
        data_files: &[DataFile],
        data_root: &Path,
        prepared_root: &Path,
        options: &PrepareOptions,
    ) -> Result<PreparedSet> {
        fs::create_dir_all(prepared_root)
            .with_context(|| format!("creating {}", prepared_root.display()))?;
        let next = Mutex::new(0usize);
        let results: Mutex<Vec<Option<Result<PathBuf>>>> =
            Mutex::new((0..data_files.len()).map(|_| None).collect());
        std::thread::scope(|scope| {
            for _ in 0..options.parallel_files.clamp(1, data_files.len().max(1)) {
                scope.spawn(|| loop {
                    let index = {
                        let mut next = next.lock().expect("index lock");
                        let index = *next;
                        *next += 1;
                        index
                    };
                    let Some(data_file) = data_files.get(index) else {
                        break;
                    };
                    let outcome = match data_file.format {
                        DataFileFormat::VictoriaMetricsJsonLines => prepare_file(
                            &data_root.join(&data_file.path),
                            &data_file.path,
                            prepared_root,
                            data_file.sha256.as_deref(),
                            options,
                        ),
                    };
                    results.lock().expect("results lock")[index] = Some(outcome);
                });
            }
        });
        let mut files = Vec::with_capacity(data_files.len());
        for (data_file, outcome) in data_files
            .iter()
            .zip(results.into_inner().expect("results lock"))
        {
            let directory = outcome.expect("every file prepared")?;
            files.push(PreparedFile::open(
                data_file.path.clone(),
                data_file.region.clone(),
                &directory,
            )?);
        }
        let set = PreparedSet { files };
        set.check_overlaps_across_files()?;
        Ok(set)
    }

    pub fn open_prepared(
        data_files: &[DataFile],
        data_root: &Path,
        location: &PreparedDataLocation,
    ) -> Result<PreparedSet> {
        PreparedSet::prepare(
            data_files,
            data_root,
            &location.root_for(data_root),
            &location.options(),
        )
    }

    pub fn prepare_scheduled(
        workload: &WorkloadSpec,
        data_root: &Path,
        prepared_root: &Path,
        generated_root: &Path,
        options: &PrepareOptions,
    ) -> Result<PreparedSet> {
        check_scheduled_data(workload)?;
        let mut set = if workload.data_files.is_empty() {
            PreparedSet { files: Vec::new() }
        } else {
            PreparedSet::prepare(&workload.data_files, data_root, prepared_root, options)?
        };
        if has_generated_series(workload) {
            set.files.push(prepare_generated(
                workload,
                data_root,
                generated_root,
                options,
            )?);
            set.check_overlaps_across_files()?;
        }
        Ok(set)
    }

    pub fn open_scheduled(
        workload: &WorkloadSpec,
        data_root: &Path,
        location: &PreparedDataLocation,
        generated_root: &Path,
    ) -> Result<PreparedSet> {
        PreparedSet::prepare_scheduled(
            workload,
            data_root,
            &location.root_for(data_root),
            location.generated.as_deref().unwrap_or(generated_root),
            &location.options(),
        )
    }

    fn check_overlaps_across_files(&self) -> Result<()> {
        type Spans<'a> = Vec<(i64, i64, &'a str)>;
        let mut spans: HashMap<(Option<&str>, &SeriesLabels), Spans> = HashMap::new();
        for file in &self.files {
            let region = file.region.as_deref();
            for entry in &file.series {
                spans.entry((region, &entry.labels)).or_default().push((
                    entry.first_ms,
                    entry.last_ms,
                    file.path.as_str(),
                ));
            }
        }
        for ((_, labels), held) in &mut spans {
            if held.len() < 2 {
                continue;
            }
            held.sort_unstable();
            for pair in held.windows(2) {
                if pair[1].0 <= pair[0].1 {
                    bail!(
                        "the series {:?} is in {} ({}..{}) and {} ({}..{}) over overlapping times",
                        labels,
                        pair[0].2,
                        pair[0].0,
                        pair[0].1,
                        pair[1].2,
                        pair[1].0,
                        pair[1].1
                    );
                }
            }
        }
        Ok(())
    }

    pub fn span_ms(&self) -> Option<(i64, i64)> {
        let first = self
            .files
            .iter()
            .filter_map(|file| file.manifest.first_ms)
            .min()?;
        let last = self
            .files
            .iter()
            .filter_map(|file| file.manifest.last_ms)
            .max()?;
        Some((first, last))
    }

    pub fn label_names(&self) -> MetricLabelNames {
        let mut names = MetricLabelNames::new();
        for entry in self.files.iter().flat_map(|file| &file.series) {
            let metric = entry.labels.get("__name__").map_or("", String::as_str);
            if !names.contains_key(metric) {
                names.insert(metric.to_string(), Default::default());
            }
            let held = names.get_mut(metric).expect("inserted above");
            for label in entry.labels.keys().filter(|label| *label != "__name__") {
                if !held.contains(label) {
                    held.insert(label.clone());
                }
            }
        }
        names
    }

    pub fn series_regions(&self) -> std::result::Result<SeriesRegions, String> {
        let mut regions: HashMap<&SeriesLabels, (Option<&str>, &str)> = HashMap::new();
        for file in &self.files {
            let region = file.region.as_deref();
            for entry in &file.series {
                let (held, held_in) = *regions
                    .entry(&entry.labels)
                    .or_insert((region, file.path.as_str()));
                if held != region {
                    return Err(format!(
                        "the series {:?} is in {held_in} (region {}) and in {} (region {}): each series is written to the insert entry point of one region",
                        entry.labels,
                        held.unwrap_or("none"),
                        file.path,
                        region.unwrap_or("none")
                    ));
                }
            }
        }
        Ok(regions
            .into_iter()
            .filter_map(|(labels, (region, _))| Some((labels.clone(), region?.to_string())))
            .collect())
    }

    pub fn samples(&self) -> u64 {
        self.files.iter().map(|file| file.manifest.samples).sum()
    }

    pub fn samples_in(&self, after_ms: i64, through_ms: i64) -> Result<u64> {
        let mut total = 0u64;
        for file in &self.files {
            let directory = file.directory.join("blocks");
            for block in &file.manifest.blocks {
                if block.last_ms <= after_ms || block.first_ms > through_ms {
                    continue;
                }
                if block.first_ms > after_ms && block.last_ms <= through_ms {
                    total += block.samples;
                    continue;
                }
                let mut input = open_records(&directory.join(&block.file))?;
                while let Some(record) = read_record(&mut input)? {
                    total += (record.ts > after_ms && record.ts <= through_ms) as u64;
                }
                check_block_samples(&input, block)?;
            }
        }
        Ok(total)
    }

    pub fn cursor(&self, after_ms: i64, through_ms: i64) -> Result<SampleCursor> {
        let mut shared: HashMap<&SeriesLabels, Arc<SeriesLabels>> = HashMap::new();
        let mut streams = Vec::with_capacity(self.files.len());
        for file in &self.files {
            let labels = file
                .series
                .iter()
                .map(|entry| {
                    Arc::clone(
                        shared
                            .entry(&entry.labels)
                            .or_insert_with(|| Arc::new(entry.labels.clone())),
                    )
                })
                .collect();
            streams.push(FileStream::new(file, labels, after_ms, through_ms));
        }
        let mut cursor = SampleCursor {
            streams,
            heap: BinaryHeap::new(),
        };
        for index in 0..cursor.streams.len() {
            cursor.refill(index)?;
        }
        Ok(cursor)
    }

    pub fn metric_facts(&self, window: Option<(i64, i64)>) -> Result<MetricFactsFile> {
        let (after_ms, through_ms) = match window {
            Some(window) => window,
            None => match self.span_ms() {
                Some((first, last)) => (first - 1, last),
                None => (0, 0),
            },
        };
        let mut per_series: HashMap<&SeriesLabels, (u64, f64, f64)> = HashMap::new();
        if window.is_none() {
            for file in &self.files {
                for entry in &file.series {
                    let slot = per_series.entry(&entry.labels).or_insert((
                        0,
                        f64::INFINITY,
                        f64::NEG_INFINITY,
                    ));
                    slot.0 += entry.samples;
                    slot.1 = slot.1.min(entry.min_value);
                    slot.2 = slot.2.max(entry.max_value);
                }
            }
        } else {
            let mut cursor = self.cursor(after_ms, through_ms)?;
            let mut counted: HashMap<*const SeriesLabels, (u64, f64, f64)> = HashMap::new();
            let mut keep: HashMap<*const SeriesLabels, Arc<SeriesLabels>> = HashMap::new();
            loop {
                let batch = cursor.take_through(through_ms, 1 << 20)?;
                if batch.is_empty() {
                    break;
                }
                for sample in batch {
                    let key = Arc::as_ptr(&sample.labels);
                    let slot = counted
                        .entry(key)
                        .or_insert((0, f64::INFINITY, f64::NEG_INFINITY));
                    slot.0 += 1;
                    slot.1 = slot.1.min(sample.value);
                    slot.2 = slot.2.max(sample.value);
                    keep.entry(key).or_insert(sample.labels);
                }
            }
            let mut owned: Vec<(SeriesLabels, (u64, f64, f64))> = counted
                .into_iter()
                .map(|(key, slot)| ((*keep[&key]).clone(), slot))
                .collect();
            owned.sort_by(|a, b| a.0.cmp(&b.0));
            return Ok(self.facts_file(after_ms, through_ms, owned.iter().map(|(l, s)| (l, *s))));
        }
        let mut entries: Vec<(&SeriesLabels, (u64, f64, f64))> = per_series.into_iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        Ok(self.facts_file(after_ms, through_ms, entries.into_iter()))
    }

    fn facts_file<'a>(
        &self,
        after_ms: i64,
        through_ms: i64,
        entries: impl Iterator<Item = (&'a SeriesLabels, (u64, f64, f64))>,
    ) -> MetricFactsFile {
        let span_ms = (through_ms - after_ms).max(1) as f64;
        let mut metrics: BTreeMap<String, (u64, u64, f64, f64)> = BTreeMap::new();
        for (labels, (samples, min_value, max_value)) in entries {
            if samples == 0 {
                continue;
            }
            let name = labels.get("__name__").cloned().unwrap_or_default();
            let slot = metrics
                .entry(name)
                .or_insert((0, 0, f64::INFINITY, f64::NEG_INFINITY));
            slot.0 += 1;
            slot.1 += samples;
            slot.2 = slot.2.min(min_value);
            slot.3 = slot.3.max(max_value);
        }
        MetricFactsFile {
            format_version: PREPARED_FORMAT_VERSION,
            sources: self
                .files
                .iter()
                .map(|file| FactsSource {
                    path: file.path.clone(),
                    region: file.region.clone(),
                    sha256: file.manifest.source.sha256.clone(),
                    samples: file.manifest.samples,
                    null_values: file.manifest.null_values,
                    empty_labels: file.manifest.empty_labels,
                })
                .collect(),
            after_ms,
            through_ms,
            metrics: metrics
                .into_iter()
                .map(
                    |(name, (series, samples, min_value, max_value))| MetricFacts {
                        name,
                        series,
                        samples,
                        samples_per_second: samples as f64 * 1000.0 / span_ms,
                        mean_sample_interval_ms: span_ms * series as f64 / samples as f64,
                        non_negative: min_value >= 0.0,
                        min_value,
                        max_value,
                    },
                )
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricFacts {
    pub name: String,
    pub series: u64,
    pub samples: u64,
    pub samples_per_second: f64,
    pub mean_sample_interval_ms: f64,
    pub non_negative: bool,
    pub min_value: f64,
    pub max_value: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FactsSource {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    pub sha256: String,
    pub samples: u64,
    pub null_values: u64,
    pub empty_labels: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricFactsFile {
    pub format_version: u32,
    pub sources: Vec<FactsSource>,
    pub after_ms: i64,
    pub through_ms: i64,
    pub metrics: Vec<MetricFacts>,
}

impl MetricFactsFile {
    pub fn read(path: &Path) -> Result<MetricFactsFile> {
        let text =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

struct FileStream {
    directory: PathBuf,
    blocks: Vec<BlockRecord>,
    next_block: usize,
    input: Option<RecordInput>,
    labels: Vec<Arc<SeriesLabels>>,
    after_ms: i64,
    through_ms: i64,
    pending: Option<Record>,
}

impl FileStream {
    fn new(
        file: &PreparedFile,
        labels: Vec<Arc<SeriesLabels>>,
        after_ms: i64,
        through_ms: i64,
    ) -> FileStream {
        let blocks = file.manifest.blocks.clone();
        let next_block = blocks.partition_point(|block| block.last_ms <= after_ms);
        FileStream {
            directory: file.directory.join("blocks"),
            blocks,
            next_block,
            input: None,
            labels,
            after_ms,
            through_ms,
            pending: None,
        }
    }

    fn advance(&mut self) -> Result<Option<Record>> {
        loop {
            if self.input.is_none() {
                let Some(block) = self.blocks.get(self.next_block) else {
                    return Ok(None);
                };
                if block.first_ms > self.through_ms {
                    return Ok(None);
                }
                self.input = Some(open_records(&self.directory.join(&block.file))?);
                self.next_block += 1;
            }
            let input = self.input.as_mut().expect("opened above");
            match read_record(input)? {
                None => {
                    check_block_samples(input, &self.blocks[self.next_block - 1])?;
                    self.input = None;
                }
                Some(record) if record.ts <= self.after_ms => {}
                Some(record) if record.ts > self.through_ms => {
                    self.blocks.truncate(self.next_block);
                    self.input = None;
                    return Ok(None);
                }
                Some(record) => return Ok(Some(record)),
            }
        }
    }
}

pub struct SampleCursor {
    streams: Vec<FileStream>,
    heap: BinaryHeap<Reverse<(i64, usize)>>,
}

impl SampleCursor {
    fn refill(&mut self, index: usize) -> Result<()> {
        let next = self.streams[index].advance()?;
        if let Some(record) = &next {
            self.heap.push(Reverse((record.ts, index)));
        }
        self.streams[index].pending = next;
        Ok(())
    }

    pub fn next_ms(&self) -> Option<i64> {
        self.heap.peek().map(|Reverse((ts, _))| *ts)
    }

    pub fn is_done(&self) -> bool {
        self.heap.is_empty()
    }

    pub fn take_through(&mut self, through_ms: i64, max_samples: usize) -> Result<Vec<Sample>> {
        let mut out = Vec::new();
        while out.len() < max_samples {
            let Some(&Reverse((ts, index))) = self.heap.peek() else {
                break;
            };
            if ts > through_ms {
                break;
            }
            self.heap.pop();
            let record = self.streams[index]
                .pending
                .take()
                .expect("a pending record per heap entry");
            out.push(Sample {
                labels: Arc::clone(&self.streams[index].labels[record.id as usize]),
                ts_ms: record.ts,
                value: record.value,
            });
            self.refill(index)?;
        }
        Ok(out)
    }
}

pub struct ReadAhead {
    receiver: Receiver<Result<Vec<Sample>>>,
    batch: VecDeque<Sample>,
    ended: bool,
    spent: Sender<Vec<Sample>>,
}

impl ReadAhead {
    pub fn new(mut cursor: SampleCursor, ahead_samples: usize) -> ReadAhead {
        let batch_samples = 1 << 16;
        let (sender, receiver) = sync_channel(ahead_samples.div_ceil(batch_samples).max(1));
        std::thread::spawn(move || loop {
            match cursor.take_through(i64::MAX, batch_samples) {
                Ok(batch) if batch.is_empty() => break,
                Ok(batch) => {
                    if sender.send(Ok(batch)).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                    break;
                }
            }
        });
        let (spent, discarded) = channel::<Vec<Sample>>();
        std::thread::spawn(move || {
            for samples in discarded {
                drop(samples);
            }
        });
        ReadAhead {
            receiver,
            batch: VecDeque::new(),
            ended: false,
            spent,
        }
    }

    fn fill(&mut self) -> Result<()> {
        while self.batch.is_empty() && !self.ended {
            match self.receiver.recv() {
                Ok(batch) => self.batch = VecDeque::from(batch?),
                Err(_) => self.ended = true,
            }
        }
        Ok(())
    }

    pub fn next_ms(&mut self) -> Result<Option<i64>> {
        self.fill()?;
        Ok(self.batch.front().map(|sample| sample.ts_ms))
    }

    pub fn ms_at(&mut self, position: usize) -> Result<Option<i64>> {
        self.fill()?;
        while self.batch.len() <= position && !self.ended {
            match self.receiver.recv() {
                Ok(batch) => self.batch.extend(batch?),
                Err(_) => self.ended = true,
            }
        }
        Ok(self.batch.get(position).map(|sample| sample.ts_ms))
    }

    pub fn take_through(&mut self, through_ms: i64, max_samples: usize) -> Result<Vec<Sample>> {
        let mut out: Vec<Sample> = Vec::new();
        while out.len() < max_samples {
            self.fill()?;
            let due = self
                .batch
                .partition_point(|sample| sample.ts_ms <= through_ms);
            let taken = due.min(max_samples - out.len());
            if taken == 0 {
                break;
            }
            if taken < self.batch.len() {
                out.extend(self.batch.drain(..taken));
                break;
            }
            let mut whole = Vec::from(std::mem::take(&mut self.batch));
            if out.is_empty() {
                out = whole;
            } else {
                out.append(&mut whole);
            }
        }
        Ok(out)
    }

    pub fn discard(&self, samples: Vec<Sample>) {
        let _ = self.spent.send(samples);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory =
            std::env::temp_dir().join(format!("prepared-data-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    fn data_file(path: &str, region: Option<&str>) -> DataFile {
        DataFile {
            format: DataFileFormat::VictoriaMetricsJsonLines,
            path: path.to_string(),
            region: region.map(str::to_string),
            sha256: None,
        }
    }

    fn small_options() -> PrepareOptions {
        PrepareOptions {
            block_samples: 3,
            sort_buffer_samples: 4,
            parallel_files: 2,
        }
    }

    const DAY: &str = concat!(
        r#"{"metric":{"__name__":"a","job":"x"},"values":[1,2,3,4],"timestamps":[1000,2000,3000,4000]}"#,
        "\n",
        r#"{"metric":{"__name__":"b","job":"x"},"values":[-5,null,7],"timestamps":[1500,2500,3500]}"#,
        "\n"
    );

    const HISTORY: &str = concat!(
        r#"{"metric":{"__name__":"a","job":"x"},"values":[0.5],"timestamps":[100]}"#,
        "\n",
        r#"{"metric":{"__name__":"a","job":"x"},"values":[0.75],"timestamps":[500]}"#,
        "\n"
    );

    #[test]
    fn a_run_given_the_preparation_root_and_block_size_reuses_that_copy() {
        let root = scratch("reused");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        let files = [data_file("day.jsonl", None)];
        let prepared = root.join("prepared");
        PreparedSet::prepare(&files, &root, &prepared, &small_options()).unwrap();
        let copies = || fs::read_dir(&prepared).unwrap().count();
        let before = copies();
        let location = PreparedDataLocation {
            root: Some(prepared.clone()),
            block_samples: Some(small_options().block_samples),
            generated: None,
        };
        PreparedSet::open_prepared(&files, &root, &location).unwrap();
        assert_eq!(copies(), before);
        assert!(!root.join(".asapbench-prepared").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn writes_time_ordered_blocks_and_reads_them_through_any_time() {
        let root = scratch("ordered");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        fs::write(root.join("history.jsonl"), HISTORY).unwrap();
        let files = [
            data_file("day.jsonl", Some("r")),
            data_file("history.jsonl", Some("r")),
        ];
        let set =
            PreparedSet::prepare(&files, &root, &root.join("prepared"), &small_options()).unwrap();
        assert_eq!(set.samples(), 8);
        assert_eq!(set.span_ms(), Some((100, 4000)));
        assert_eq!(set.files[0].manifest.null_values, 1);
        let mut cursor = set.cursor(i64::MIN, i64::MAX).unwrap();
        let first = cursor.take_through(1500, usize::MAX).unwrap();
        assert_eq!(
            first.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![100, 500, 1000, 1500]
        );
        assert_eq!(cursor.next_ms(), Some(2000));
        let rest = cursor.take_through(i64::MAX, 2).unwrap();
        assert_eq!(
            rest.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![2000, 3000]
        );
        assert!(Arc::ptr_eq(&first[0].labels, &rest[0].labels));
        let windowed = set
            .cursor(1000, 3000)
            .unwrap()
            .take_through(i64::MAX, usize::MAX)
            .unwrap();
        assert_eq!(
            windowed.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![1500, 2000, 3000]
        );
        assert_eq!(set.samples_in(1000, 3000).unwrap(), 3);
        assert_eq!(set.samples_in(i64::MIN, i64::MAX).unwrap(), 8);
    }

    #[test]
    fn reading_ahead_gives_the_same_samples_as_the_cursor() {
        let root = scratch("ahead");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        fs::write(root.join("history.jsonl"), HISTORY).unwrap();
        let files = [
            data_file("day.jsonl", Some("r")),
            data_file("history.jsonl", Some("r")),
        ];
        let set =
            PreparedSet::prepare(&files, &root, &root.join("prepared"), &small_options()).unwrap();
        let mut ahead = ReadAhead::new(set.cursor(i64::MIN, i64::MAX).unwrap(), 1);
        let first = ahead.take_through(1500, usize::MAX).unwrap();
        assert_eq!(
            first.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![100, 500, 1000, 1500]
        );
        assert_eq!(ahead.next_ms().unwrap(), Some(2000));
        assert_eq!(ahead.ms_at(2).unwrap(), Some(3500));
        assert_eq!(ahead.ms_at(4).unwrap(), None);
        let two = ahead.take_through(i64::MAX, 2).unwrap();
        assert_eq!(
            two.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![2000, 3000]
        );
        assert!(Arc::ptr_eq(&first[0].labels, &two[0].labels));
        let rest = ahead.take_through(i64::MAX, usize::MAX).unwrap();
        assert_eq!(
            rest.iter().map(|s| s.ts_ms).collect::<Vec<_>>(),
            vec![3500, 4000]
        );
        assert_eq!(ahead.next_ms().unwrap(), None);
        assert!(ahead.take_through(i64::MAX, usize::MAX).unwrap().is_empty());
    }

    #[test]
    fn a_cut_short_block_is_an_error_naming_its_file() {
        let root = scratch("cut-short");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        let set = PreparedSet::prepare(
            &[data_file("day.jsonl", None)],
            &root,
            &root.join("prepared"),
            &small_options(),
        )
        .unwrap();
        let block = &set.files[0].manifest.blocks[1];
        let samples = block.samples as usize;
        assert!(samples > 1);
        let (after_ms, through_ms) = (block.first_ms, block.last_ms);
        let counted_before = set.samples_in(after_ms, through_ms).unwrap();
        let path = set.files[0].directory.join("blocks").join(&block.file);
        let compressed = fs::read(&path).unwrap();
        let records = zstd::decode_all(compressed.as_slice()).unwrap();
        assert_eq!(records.len(), samples * RECORD_BYTES);
        let short = format!(
            "holds {} samples, but its manifest says {samples}",
            samples - 1
        );
        let variants = [
            (
                compressed[..compressed.len() - 3].to_vec(),
                "incomplete frame",
            ),
            (
                zstd::encode_all(&records[..(samples - 1) * RECORD_BYTES], 1).unwrap(),
                short.as_str(),
            ),
            (
                zstd::encode_all(&records[..(samples - 1) * RECORD_BYTES + 10], 1).unwrap(),
                "ends inside a record",
            ),
        ];
        for (bytes, expected) in variants {
            fs::write(&path, bytes).unwrap();
            let read = set
                .cursor(i64::MIN, i64::MAX)
                .and_then(|mut cursor| cursor.take_through(i64::MAX, usize::MAX));
            let error = format!("{:#}", read.unwrap_err());
            assert!(error.contains(&path.display().to_string()), "{error}");
            assert!(error.contains(expected), "{error}");
            let counted = format!("{:#}", set.samples_in(after_ms, through_ms).unwrap_err());
            assert!(counted.contains(expected), "{counted}");
        }
        fs::write(&path, compressed).unwrap();
        assert_eq!(
            set.samples_in(after_ms, through_ms).unwrap(),
            counted_before
        );
    }

    #[test]
    fn reuses_a_finished_preparation_and_checks_the_expected_checksum() {
        let root = scratch("reuse");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        let options = small_options();
        let first = prepare_file(
            &root.join("day.jsonl"),
            "day.jsonl",
            &root.join("p"),
            None,
            &options,
        )
        .unwrap();
        let sha = read_manifest(&first).unwrap().source.sha256;
        let again = prepare_file(
            &root.join("day.jsonl"),
            "day.jsonl",
            &root.join("p"),
            Some(&sha),
            &options,
        )
        .unwrap();
        assert_eq!(first, again);
        assert!(prepare_file(
            &root.join("day.jsonl"),
            "day.jsonl",
            &root.join("p"),
            Some("00"),
            &options
        )
        .is_err());
    }

    #[test]
    fn each_series_takes_the_region_of_its_files_and_one_series_in_two_regions_is_refused() {
        let root = scratch("series-regions");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        fs::write(root.join("history.jsonl"), HISTORY).unwrap();
        let files = [
            data_file("day.jsonl", Some("east")),
            data_file("history.jsonl", Some("east")),
        ];
        let set =
            PreparedSet::prepare(&files, &root, &root.join("prepared"), &small_options()).unwrap();
        let regions = set.series_regions().unwrap();
        assert_eq!(regions.len(), 2);
        assert!(regions.values().all(|region| region == "east"));
        let untagged = [data_file("day.jsonl", None)];
        let set = PreparedSet::prepare(&untagged, &root, &root.join("prepared"), &small_options())
            .unwrap();
        assert!(set.series_regions().unwrap().is_empty());
        let split = [
            data_file("day.jsonl", Some("east")),
            data_file("history.jsonl", Some("west")),
        ];
        let set =
            PreparedSet::prepare(&split, &root, &root.join("prepared"), &small_options()).unwrap();
        let error = set.series_regions().unwrap_err();
        assert!(
            error.contains("east") && error.contains("west") && error.contains("history.jsonl"),
            "{error}"
        );
    }

    #[test]
    fn refuses_lines_of_one_series_that_overlap() {
        let root = scratch("overlap");
        let text = concat!(
            r#"{"metric":{"__name__":"a"},"values":[1,2],"timestamps":[1000,3000]}"#,
            "\n",
            r#"{"metric":{"__name__":"a"},"values":[1],"timestamps":[2000]}"#,
            "\n"
        );
        fs::write(root.join("d.jsonl"), text).unwrap();
        let error = prepare_file(
            &root.join("d.jsonl"),
            "d.jsonl",
            &root.join("p"),
            None,
            &small_options(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("lines 1 and 2"), "{error:#}");
        let files = [data_file("x.jsonl", None), data_file("y.jsonl", None)];
        fs::write(root.join("x.jsonl"), DAY).unwrap();
        fs::write(root.join("y.jsonl"), DAY).unwrap();
        assert!(PreparedSet::prepare(&files, &root, &root.join("p"), &small_options()).is_err());
    }

    #[test]
    fn refuses_a_series_whose_times_overlap_across_files_that_are_not_next_to_each_other() {
        let root = scratch("overlap-three");
        let line = |times: &str| {
            format!(r#"{{"metric":{{"__name__":"a"}},"values":[1,2],"timestamps":[{times}]}}"#)
                + "\n"
        };
        fs::write(root.join("one.jsonl"), line("100,200")).unwrap();
        fs::write(root.join("two.jsonl"), line("300,400")).unwrap();
        fs::write(root.join("three.jsonl"), line("150,250")).unwrap();
        let files = [
            data_file("one.jsonl", None),
            data_file("two.jsonl", None),
            data_file("three.jsonl", None),
        ];
        let error =
            PreparedSet::prepare(&files, &root, &root.join("p"), &small_options()).unwrap_err();
        assert!(
            format!("{error:#}").contains("one.jsonl (100..200) and three.jsonl (150..250)"),
            "{error:#}"
        );
        let apart = [data_file("one.jsonl", None), data_file("two.jsonl", None)];
        assert!(PreparedSet::prepare(&apart, &root, &root.join("p"), &small_options()).is_ok());
    }

    #[test]
    fn facts_count_each_series_once_over_files_and_windows() {
        let root = scratch("facts");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        fs::write(root.join("history.jsonl"), HISTORY).unwrap();
        let files = [
            data_file("day.jsonl", None),
            data_file("history.jsonl", None),
        ];
        let set = PreparedSet::prepare(&files, &root, &root.join("p"), &small_options()).unwrap();
        let whole = set.metric_facts(None).unwrap();
        assert_eq!((whole.after_ms, whole.through_ms), (99, 4000));
        let a = &whole.metrics[0];
        assert_eq!(
            (a.name.as_str(), a.series, a.samples, a.non_negative),
            ("a", 1, 6, true)
        );
        let b = &whole.metrics[1];
        assert_eq!(
            (b.series, b.samples, b.non_negative, b.min_value),
            (1, 2, false, -5.0)
        );
        let leading = set.metric_facts(Some((999, 2000))).unwrap();
        assert_eq!(
            leading
                .metrics
                .iter()
                .map(|m| m.samples)
                .collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!(leading.metrics[0].samples_per_second, 2.0 * 1000.0 / 1001.0);
    }

    fn generated_workload() -> WorkloadSpec {
        serde_json::from_value(serde_json::json!({
            "name": "g",
            "queries": [],
            "start_ms": 10_000,
            "duration_ms": 20_000,
            "seed": 7,
            "data": [{"metric": "load", "description": {
                "labels": [{"name": "host", "cardinality": 5}],
                "series_num": 5,
                "start_ms": 0,
                "sample_interval_ms": 1000,
                "duration_ms": 40_000,
                "value_distribution": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 9.0, "seed": 3},
                "counter": false,
                "seed": 1
            }}],
            "metrics": [{"name": "cpu", "sample_interval_ms": 700, "series": [
                {"count": 3, "labels": {"pod": "p-{i}"},
                 "baseline": {"kind": "normal", "mean": 1.0, "standard_deviation": 0.1, "seed": 2}}
            ]}]
        }))
        .unwrap()
    }

    fn all_samples(set: &PreparedSet) -> Vec<(i64, SeriesLabels, f64)> {
        set.cursor(i64::MIN, i64::MAX)
            .unwrap()
            .take_through(i64::MAX, usize::MAX)
            .unwrap()
            .into_iter()
            .map(|sample| (sample.ts_ms, (*sample.labels).clone(), sample.value))
            .collect()
    }

    #[test]
    fn generated_series_are_prepared_in_time_order_with_the_values_other_modes_write() {
        let root = scratch("generated");
        let workload = generated_workload();
        let generated = root.join("generated");
        let open = || {
            PreparedSet::prepare_scheduled(
                &workload,
                &root,
                &root.join("prepared"),
                &generated,
                &small_options(),
            )
            .unwrap()
        };
        let set = open();
        let read = all_samples(&set);
        assert!(read.windows(2).all(|pair| pair[0].0 <= pair[1].0));
        let mut expected: Vec<(i64, SeriesLabels, f64)> =
            crate::harness::data::workload_series(&workload, &root, &Default::default())
                .unwrap()
                .into_iter()
                .flat_map(|series| {
                    let labels = series.labels;
                    series
                        .points
                        .into_iter()
                        .map(move |(ts, value)| (ts, labels.clone(), value))
                })
                .filter(|(ts, _, _)| *ts > 10_000 && *ts <= 30_000)
                .collect();
        let mut sorted = read.clone();
        let order = |a: &(i64, SeriesLabels, f64), b: &(i64, SeriesLabels, f64)| {
            (a.0, &a.1).cmp(&(b.0, &b.1))
        };
        sorted.sort_by(order);
        expected.sort_by(order);
        assert_eq!(sorted, expected);
        assert_eq!(set.files[0].manifest.series, 8);
        assert_eq!(set.span_ms().unwrap().1, 30_000);
        let names = set.label_names();
        assert_eq!(names["cpu"], ["pod".to_string()].into());
        assert_eq!(names["load"], ["host".to_string()].into());
        let facts = set.metric_facts(None).unwrap();
        assert_eq!(facts.metrics[1].name, "load");
        assert_eq!(facts.metrics[1].samples, 100);

        let marker = set.files[0].directory.join("marker");
        fs::write(&marker, "").unwrap();
        assert_eq!(all_samples(&open()), read);
        assert!(marker.is_file());
        assert!(!root.join("prepared").exists());
    }

    #[test]
    fn generated_series_and_data_files_are_replayed_together_and_a_shared_series_is_refused() {
        let root = scratch("generated-and-files");
        let mut workload = generated_workload();
        workload.data_files = vec![data_file("day.jsonl", None)];
        let line = |labels: &str| {
            format!(r#"{{"metric":{{{labels}}},"values":[1,2],"timestamps":[11000,12000]}}"#) + "\n"
        };
        let prepare = || {
            PreparedSet::prepare_scheduled(
                &workload,
                &root,
                &root.join("prepared"),
                &root.join("generated"),
                &small_options(),
            )
        };
        fs::write(root.join("day.jsonl"), line(r#""__name__":"recorded""#)).unwrap();
        let set = prepare().unwrap();
        assert_eq!(set.files.len(), 2);
        assert_eq!(
            all_samples(&set)
                .iter()
                .filter(|(_, labels, _)| labels["__name__"] == "recorded")
                .count(),
            2
        );
        let labels = &set.files[1].series[0].labels;
        let shared: Vec<String> = labels
            .iter()
            .map(|(name, value)| format!(r#""{name}":"{value}""#))
            .collect();
        fs::write(root.join("day.jsonl"), line(&shared.join(","))).unwrap();
        let error = format!("{:#}", prepare().unwrap_err());
        assert!(error.contains("over overlapping times"), "{error}");
    }

    #[test]
    fn a_schedule_without_data_or_with_a_description_that_ends_early_is_refused() {
        let mut workload = generated_workload();
        assert!(check_scheduled_data(&workload).is_ok());
        workload.data[0].description.duration_ms = 29_000;
        let error = check_scheduled_data(&workload).unwrap_err().to_string();
        assert!(error.contains("covers (0, 29000]"), "{error}");
        workload.data.clear();
        assert!(check_scheduled_data(&workload).is_ok());
        workload.metrics.clear();
        let error = check_scheduled_data(&workload).unwrap_err().to_string();
        assert!(error.contains("no data to write"), "{error}");
    }

    #[test]
    fn two_generated_samples_of_one_series_at_one_time_are_both_written() {
        let root = scratch("generated-twice");
        let mut workload = generated_workload();
        workload.metrics.clear();
        workload.data.push(workload.data[0].clone());
        let set = PreparedSet::prepare_scheduled(
            &workload,
            &root,
            &root.join("prepared"),
            &root.join("generated"),
            &small_options(),
        )
        .unwrap();
        assert_eq!(set.files[0].manifest.series, 5);
        assert_eq!(all_samples(&set).len(), 2 * 100);
    }

    #[test]
    fn data_files_are_split_so_that_each_series_and_every_sample_has_one_writer() {
        let root = scratch("writer-shares");
        fs::write(root.join("day.jsonl"), DAY).unwrap();
        fs::write(root.join("history.jsonl"), HISTORY).unwrap();
        let files = [
            data_file("day.jsonl", None),
            data_file("history.jsonl", None),
        ];
        let set = PreparedSet::prepare(&files, &root, &root.join("p"), &small_options()).unwrap();
        let mut workload = generated_workload();
        workload.start_ms = None;
        workload.duration_ms = None;
        let split =
            |writers| prepare_writer_shares(&set, &workload, writers, &root.join("shares"), 3);
        let shares = split(2).unwrap();
        let mut held: Vec<(i64, SeriesLabels, f64)> = Vec::new();
        let mut series: Vec<SeriesLabels> = Vec::new();
        for share in shares {
            assert!(share.sample_fraction > 0.0 && share.sample_fraction < 1.0);
            series.extend(share.file.series.iter().map(|entry| entry.labels.clone()));
            let own = all_samples(&PreparedSet {
                files: vec![share.file],
            });
            assert!(own.windows(2).all(|pair| pair[0].0 <= pair[1].0));
            held.extend(own);
        }
        assert_eq!(series.len(), 2);
        assert_ne!(series[0], series[1]);
        let order = |a: &(i64, SeriesLabels, f64), b: &(i64, SeriesLabels, f64)| {
            (a.0, &a.1).cmp(&(b.0, &b.1))
        };
        let mut expected = all_samples(&set);
        held.sort_by(order);
        expected.sort_by(order);
        assert_eq!(held, expected);
        split(2).unwrap();
        assert_eq!(fs::read_dir(root.join("shares")).unwrap().count(), 1);
        let error = split(3).unwrap_err().to_string();
        assert!(error.contains("use fewer writers"), "{error}");
        assert_eq!(fs::read_dir(root.join("shares")).unwrap().count(), 1);
    }
}
