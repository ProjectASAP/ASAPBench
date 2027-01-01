use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};
use std::sync::{mpsc, Mutex};
use std::thread::{Scope, ScopedJoinHandle};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::harness::benchmark_external::relative_error;
use crate::harness::data::SeriesLabels;
use crate::harness::engine::Response;
use crate::harness::series_fidelity::{
    SeriesFidelity, SeriesFidelityTally, SeriesMissingPoints, SeriesValue,
};
use crate::settings::{additional_percentiles, settings, Area, SettingValues};

#[derive(Debug, Clone, Deserialize)]
struct RequestLine {
    index: u64,
    send_ms: i64,
    query: String,
    #[serde(default)]
    class: Option<String>,
    kind: String,
    #[serde(default)]
    window_before_data: bool,
    #[serde(default)]
    answered_before_data_written: bool,
    outcome: String,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    response: Option<Box<RawValue>>,
    #[serde(default)]
    query_data_age_ms: Option<i64>,
}

struct Lines {
    path: String,
    input: Box<dyn BufRead + Send>,
    buffer: String,
}

impl Lines {
    fn open(path: &Path) -> Result<Lines> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        Ok(Lines {
            path: path.display().to_string(),
            input: Box::new(BufReader::with_capacity(
                settings().file_buffer_bytes,
                zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(
                    settings().comparison_read_buffer_bytes,
                    file,
                ))?,
            )),
            buffer: String::new(),
        })
    }

    fn next(&mut self) -> Result<Option<RequestLine>> {
        self.buffer.clear();
        if self.input.read_line(&mut self.buffer)? == 0 {
            return Ok(None);
        }
        Ok(Some(request_line(&self.path, &self.buffer)?))
    }

    fn next_text(&mut self) -> Result<Option<String>> {
        let mut text = String::new();
        if self.input.read_line(&mut text)? == 0 {
            return Ok(None);
        }
        Ok(Some(text))
    }
}

fn request_line(path: &str, text: &str) -> Result<RequestLine> {
    serde_json::from_str(text).with_context(|| format!("parsing a line of {path}"))
}

type TextBatch = Result<Vec<String>>;

fn read_in_batches<'scope>(
    scope: &'scope Scope<'scope, '_>,
    mut lines: Lines,
    stop: &'scope AtomicBool,
) -> Receiver<TextBatch> {
    let (tx, rx) = mpsc::sync_channel::<TextBatch>(settings().comparison_batches_ahead);
    let (most_bytes, most_lines) = (
        settings().comparison_batch_bytes,
        settings().comparison_batch_lines,
    );
    scope.spawn(move || {
        let mut batch = Vec::new();
        let mut bytes = 0;
        while !stop.load(Ordering::SeqCst) {
            match lines.next_text() {
                Ok(Some(text)) => {
                    bytes += text.len();
                    batch.push(text);
                    if bytes >= most_bytes || batch.len() >= most_lines {
                        if tx.send(Ok(std::mem::take(&mut batch))).is_err() {
                            return;
                        }
                        bytes = 0;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = tx.send(Err(error.context(format!("reading {}", lines.path))));
                    return;
                }
            }
        }
        if !batch.is_empty() {
            let _ = tx.send(Ok(batch));
        }
    });
    rx
}

struct Batched {
    rx: Receiver<TextBatch>,
    batch: std::vec::IntoIter<String>,
}

impl Batched {
    fn new(rx: Receiver<TextBatch>) -> Batched {
        Batched {
            rx,
            batch: Vec::new().into_iter(),
        }
    }

    fn next(&mut self) -> Result<Option<String>> {
        loop {
            if let Some(text) = self.batch.next() {
                return Ok(Some(text));
            }
            match self.rx.recv() {
                Ok(batch) => self.batch = batch?.into_iter(),
                Err(_) => return Ok(None),
            }
        }
    }
}

enum Work {
    Text(String, String),
    Read(Box<(RequestLine, RequestLine)>),
}

fn same_request(r: RequestLine, c: RequestLine) -> Result<(RequestLine, RequestLine)> {
    if r.index != c.index || r.query != c.query {
        bail!(
            "the two runs answered different schedules: request {} ({}) against {} ({})",
            r.index,
            r.query,
            c.index,
            c.query
        );
    }
    Ok((r, c))
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agreement {
    pub requests: u64,
    pub both_answered: u64,
    pub reference_failed: u64,
    pub candidate_failed: u64,
    pub both_failed: u64,
    /// Of `both_answered`: the requests behind the points and errors below.
    #[serde(default)]
    pub compared: u64,
    /// Of `both_answered`: the reference answered before all due data of the
    /// window was written. It may lack samples, so it is no truth to compare with.
    #[serde(default)]
    pub reference_before_data_written: u64,
    /// The same for the candidate. Its answer is compared all the same: what it
    /// lacks is its error.
    #[serde(default)]
    pub candidate_before_data_written: u64,
    pub identical_answers: u64,
    pub points: u64,
    pub exact_points: u64,
    pub missing_points: u64,
    pub extra_points: u64,
    #[serde(default)]
    pub duplicate_points: u64,
    pub unbounded_error_points: u64,
    pub relative_error_median: Option<f64>,
    pub relative_error_p90: Option<f64>,
    pub relative_error_p99: Option<f64>,
    pub relative_error_max: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub relative_error_additional: BTreeMap<String, f64>,
    pub window_before_data: u64,
}

struct ErrorDistribution {
    log_gamma: f64,
    zeros: u64,
    buckets: BTreeMap<i32, u64>,
    count: u64,
    max: Option<f64>,
}

impl Default for ErrorDistribution {
    fn default() -> Self {
        let accuracy = settings().error_percentile_accuracy;
        ErrorDistribution {
            log_gamma: ((1.0 + accuracy) / (1.0 - accuracy)).ln(),
            zeros: 0,
            buckets: BTreeMap::new(),
            count: 0,
            max: None,
        }
    }
}

impl ErrorDistribution {
    fn add(&mut self, error: f64) {
        self.count += 1;
        self.max = Some(self.max.map_or(error, |max| max.max(error)));
        if error == 0.0 {
            self.zeros += 1;
        } else {
            let index = (error.ln() / self.log_gamma).ceil() as i32;
            *self.buckets.entry(index).or_default() += 1;
        }
    }

    fn at(&self, fraction: f64) -> Option<f64> {
        let max = self.max?;
        let rank = ((self.count - 1) as f64 * fraction).round() as u64;
        if rank + 1 >= self.count {
            return Some(max);
        }
        if rank < self.zeros {
            return Some(0.0);
        }
        let log_gamma = self.log_gamma;
        let mut seen = self.zeros;
        for (index, count) in &self.buckets {
            seen += count;
            if rank < seen {
                let estimate = 2.0 * (*index as f64 * log_gamma).exp() / (log_gamma.exp() + 1.0);
                return Some(estimate.min(max));
            }
        }
        Some(max)
    }
}

#[derive(Default)]
struct Tally {
    agreement: Agreement,
    errors: ErrorDistribution,
}

impl Tally {
    fn add(&mut self, compared: &Compared, window_before_data: bool) {
        let a = &mut self.agreement;
        a.requests += 1;
        a.window_before_data += window_before_data as u64;
        match compared.status {
            "both_answered" => {
                a.both_answered += 1;
                a.compared += !compared.reference_early as u64;
            }
            "reference_failed" => a.reference_failed += 1,
            "candidate_failed" => a.candidate_failed += 1,
            _ => a.both_failed += 1,
        }
        a.reference_before_data_written += compared.reference_early as u64;
        a.candidate_before_data_written += compared.candidate_early as u64;
        a.identical_answers += compared.identical as u64;
        a.points += compared.errors.len() as u64;
        a.exact_points += compared.errors.iter().filter(|e| **e == 0.0).count() as u64;
        a.missing_points += compared.missing;
        a.extra_points += compared.extra;
        a.duplicate_points += compared.duplicates;
        a.unbounded_error_points +=
            compared.errors.iter().filter(|e| e.is_infinite()).count() as u64;
        for error in compared.errors.iter().copied().filter(|e| e.is_finite()) {
            self.errors.add(error);
        }
    }

    fn finish(mut self) -> Agreement {
        self.agreement.relative_error_median = self.errors.at(0.5);
        self.agreement.relative_error_p90 = self.errors.at(0.9);
        self.agreement.relative_error_p99 = self.errors.at(0.99);
        self.agreement.relative_error_max = self.errors.at(1.0);
        self.agreement.relative_error_additional =
            additional_percentiles(|fraction| self.errors.at(fraction));
        self.agreement
    }
}

#[derive(Default)]
struct Compared {
    status: &'static str,
    /// Both answered, and this side before its data was written: not compared.
    reference_early: bool,
    candidate_early: bool,
    identical: bool,
    errors: Vec<f64>,
    missing: u64,
    extra: u64,
    duplicates: u64,
    series_values: Vec<(String, SeriesValue, SeriesValue)>,
}

static NO_LABELS: SeriesLabels = SeriesLabels::new();

type Points = BTreeMap<(u32, i64), Option<f64>>;

type SeriesIds<'a> = HashMap<Vec<(&'a str, &'a str)>, u32>;

fn number(text: &str) -> Option<f64> {
    text.parse::<f64>().ok()
}

fn compare_points(want: &Points, got: &Points) -> (Vec<f64>, u64, u64) {
    let mut errors = Vec::with_capacity(want.len());
    let mut missing = 0;
    for (key, truth) in want {
        match got.get(key) {
            Some(value) => errors.push(match (value, truth) {
                (Some(value), Some(truth)) => relative_error(*value, *truth),
                _ => f64::INFINITY,
            }),
            None => missing += 1,
        }
    }
    let extra = got.keys().filter(|key| !want.contains_key(*key)).count() as u64;
    (errors, missing, extra)
}

fn series_points(response: &Response) -> Option<Vec<(&SeriesLabels, i64, &str)>> {
    match response {
        Response::Vector { series } => Some(
            series
                .iter()
                .map(|(labels, value)| (labels, 0, value.as_str()))
                .collect(),
        ),
        Response::Matrix { series } => Some(
            series
                .iter()
                .flat_map(|(labels, points)| {
                    points
                        .iter()
                        .map(move |(t, value)| (labels, *t, value.as_str()))
                })
                .collect(),
        ),
        Response::Scalar { value } => Some(vec![(&NO_LABELS, 0, value.as_str())]),
        Response::String { .. } | Response::Strings { .. } => None,
    }
}

fn keyed_points<'a>(
    points: &[(&'a SeriesLabels, i64, &'a str)],
    keep_name: bool,
    ids: &mut SeriesIds<'a>,
) -> (Points, u64) {
    let mut keyed = Points::new();
    let mut duplicates = 0;
    let mut last: Option<(&SeriesLabels, u32)> = None;
    for (labels, time, value) in points {
        let id = match last {
            Some((series, id)) if std::ptr::eq(series, *labels) => id,
            _ => {
                let key: Vec<(&str, &str)> = labels
                    .iter()
                    .filter(|(name, _)| keep_name || name.as_str() != "__name__")
                    .map(|(name, value)| (name.as_str(), value.as_str()))
                    .collect();
                let next = ids.len() as u32;
                let id = *ids.entry(key).or_insert(next);
                last = Some((*labels, id));
                id
            }
        };
        match keyed.entry((id, *time)) {
            std::collections::btree_map::Entry::Occupied(_) => duplicates += 1,
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(number(value));
            }
        }
    }
    (keyed, duplicates)
}

struct KeyedSeries<'a> {
    want: Points,
    got: Points,
    duplicates: u64,
    ids: SeriesIds<'a>,
}

fn keyed_series<'a>(
    want: &[(&'a SeriesLabels, i64, &'a str)],
    got: &[(&'a SeriesLabels, i64, &'a str)],
) -> KeyedSeries<'a> {
    let mut ids = SeriesIds::new();
    let (mut want_points, mut want_duplicates) = keyed_points(want, false, &mut ids);
    let (mut got_points, mut got_duplicates) = keyed_points(got, false, &mut ids);
    if want_duplicates + got_duplicates > 0 {
        let mut named_ids = SeriesIds::new();
        let (want_named, want_named_duplicates) = keyed_points(want, true, &mut named_ids);
        let (got_named, got_named_duplicates) = keyed_points(got, true, &mut named_ids);
        if want_named_duplicates + got_named_duplicates < want_duplicates + got_duplicates {
            (want_points, want_duplicates) = (want_named, want_named_duplicates);
            (got_points, got_duplicates) = (got_named, got_named_duplicates);
            ids = named_ids;
        }
    }
    KeyedSeries {
        want: want_points,
        got: got_points,
        duplicates: want_duplicates + got_duplicates,
        ids,
    }
}

fn series_values(keyed: &KeyedSeries) -> Vec<(String, SeriesValue, SeriesValue)> {
    let mut names = vec![String::new(); keyed.ids.len()];
    for (labels, id) in &keyed.ids {
        names[*id as usize] = labels
            .iter()
            .map(|(name, value)| format!("{name}={value:?}"))
            .collect::<Vec<_>>()
            .join(",");
    }
    let value = |point: Option<&Option<f64>>| match point {
        None => SeriesValue::Absent,
        Some(None) => SeriesValue::WithoutNumber,
        Some(Some(number)) => SeriesValue::Number(*number),
    };
    let mut values: Vec<(String, SeriesValue, SeriesValue)> = keyed
        .want
        .iter()
        .map(|(key, truth)| {
            (
                names[key.0 as usize].clone(),
                value(Some(truth)),
                value(keyed.got.get(key)),
            )
        })
        .collect();
    values.extend(
        keyed
            .got
            .iter()
            .filter(|(key, _)| !keyed.want.contains_key(*key))
            .map(|(key, answer)| {
                (
                    names[key.0 as usize].clone(),
                    SeriesValue::Absent,
                    value(Some(answer)),
                )
            }),
    );
    values
}

fn one_side_values(
    line: &RequestLine,
    raw: &RawValue,
    side_is_truth: bool,
) -> Vec<(String, SeriesValue, SeriesValue)> {
    let Ok(response) = response_of(line, raw) else {
        return Vec::new();
    };
    let Some(points) = series_points(&response) else {
        return Vec::new();
    };
    let keyed = if side_is_truth {
        keyed_series(&points, &[])
    } else {
        keyed_series(&[], &points)
    };
    series_values(&keyed)
}

fn response_of(line: &RequestLine, raw: &RawValue) -> Result<Response> {
    serde_json::from_str(raw.get())
        .with_context(|| format!("parsing the response to request {}", line.index))
}

fn compare(reference: &RequestLine, candidate: &RequestLine) -> Result<Compared> {
    if reference.answered_before_data_written
        && reference.response.is_some()
        && candidate.response.is_some()
    {
        return Ok(Compared {
            status: "both_answered",
            reference_early: true,
            candidate_early: candidate.answered_before_data_written,
            ..Compared::default()
        });
    }
    Ok(match (&reference.response, &candidate.response) {
        (Some(want), Some(got)) => {
            let (want, got) = (response_of(reference, want)?, response_of(candidate, got)?);
            let (want, got) = (&want, &got);
            let (errors, missing, extra, duplicates, series_values) =
                match (series_points(want), series_points(got)) {
                    (Some(want), Some(got)) => {
                        let keyed = keyed_series(&want, &got);
                        let (errors, missing, extra) = compare_points(&keyed.want, &keyed.got);
                        (
                            errors,
                            missing,
                            extra,
                            keyed.duplicates,
                            series_values(&keyed),
                        )
                    }
                    _ => match (want, got) {
                        (Response::Strings { values: want }, Response::Strings { values: got }) => {
                            let want: BTreeSet<&String> = want.iter().collect();
                            let got: BTreeSet<&String> = got.iter().collect();
                            let common = want.intersection(&got).count();
                            (
                                vec![0.0; common],
                                (want.len() - common) as u64,
                                (got.len() - common) as u64,
                                0,
                                Vec::new(),
                            )
                        }
                        (Response::String { value: want }, Response::String { value: got })
                            if want == got =>
                        {
                            (vec![0.0], 0, 0, 0, Vec::new())
                        }
                        _ => (Vec::new(), 1, 1, 0, Vec::new()),
                    },
                };
            Compared {
                status: "both_answered",
                identical: missing == 0
                    && extra == 0
                    && duplicates == 0
                    && errors.iter().all(|e| *e == 0.0),
                errors,
                missing,
                extra,
                duplicates,
                series_values,
                candidate_early: candidate.answered_before_data_written,
                ..Compared::default()
            }
        }
        (None, Some(got)) => Compared {
            status: "reference_failed",
            series_values: one_side_values(candidate, got, false),
            ..Compared::default()
        },
        (Some(want), None) => Compared {
            status: "candidate_failed",
            series_values: one_side_values(reference, want, true),
            ..Compared::default()
        },
        (None, None) => Compared {
            status: "both_failed",
            ..Compared::default()
        },
    })
}

fn failure_kind(line: &RequestLine) -> &'static str {
    let error = line.error.as_deref().unwrap_or_default();
    if line.status.is_none() && error.starts_with("not planned:") {
        "not_planned"
    } else if line.status.is_none() && error.starts_with("not sent:") {
        "not_sent"
    } else if settings()
        .limit_error_texts
        .iter()
        .any(|text| error.contains(text))
    {
        "limit"
    } else if line
        .status
        .is_some_and(|status| (400..500).contains(&status))
    {
        "refused"
    } else if line.status.is_some() {
        "server_error"
    } else {
        "no_answer"
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryAgreement {
    pub query: String,
    pub kinds: Vec<String>,
    #[serde(flatten)]
    pub agreement: Agreement,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_candidate_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fidelity: Option<SeriesFidelity>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledComparison {
    pub reference: String,
    pub candidate: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidate_parts: Vec<String>,
    pub overall: Agreement,
    pub by_class_and_kind: BTreeMap<String, Agreement>,
    pub without_window_before_data: Agreement,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub by_query_data_age: BTreeMap<String, Agreement>,
    pub failures: BTreeMap<String, BTreeMap<String, u64>>,
    pub unpaired_requests: u64,
    pub queries_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_settings: Option<SettingValues>,
}

#[derive(Serialize)]
struct ComparedLine<'a> {
    index: u64,
    send_ms: i64,
    query: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    reference_before_data_written: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    candidate_before_data_written: bool,
    identical: bool,
    points: usize,
    missing: u64,
    extra: u64,
    #[serde(skip_serializing_if = "is_zero_count")]
    duplicates: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_relative_error: Option<f64>,
    #[serde(skip_serializing_if = "is_zero")]
    unbounded_errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_data_age_ms: Option<i64>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

fn is_zero_count(count: &u64) -> bool {
    *count == 0
}

pub const QUERY_DATA_AGE_BOUNDS_MS: [i64; 4] = [0, 1_000, 5_000, 30_000];

fn age_group(bounds_ms: &[i64], age_ms: i64) -> String {
    let above = bounds_ms.partition_point(|bound| *bound <= age_ms);
    match (
        above.checked_sub(1).map(|i| bounds_ms[i]),
        bounds_ms.get(above),
    ) {
        (None, Some(upper)) => format!("below_{upper}_ms"),
        (Some(lower), Some(upper)) => format!("{lower}_to_{upper}_ms"),
        (Some(lower), None) => format!("{lower}_ms_and_above"),
        (None, None) => "all".to_string(),
    }
}

struct Parts<'a> {
    parts: Vec<(Lines, Option<RequestLine>)>,
    not_answered: &'a BTreeMap<String, String>,
}

impl Parts<'_> {
    fn open<'a>(
        paths: &[PathBuf],
        not_answered: &'a BTreeMap<String, String>,
    ) -> Result<Parts<'a>> {
        let mut parts = Vec::with_capacity(paths.len());
        for path in paths {
            let mut lines = Lines::open(path)?;
            let head = lines.next()?;
            parts.push((lines, head));
        }
        Ok(Parts {
            parts,
            not_answered,
        })
    }

    fn answer_to(&mut self, reference: &RequestLine) -> Result<RequestLine> {
        for (lines, head) in &mut self.parts {
            if head
                .as_ref()
                .is_some_and(|line| line.index == reference.index)
            {
                let next = lines.next()?;
                return Ok(std::mem::replace(head, next).expect("a matching head"));
            }
        }
        Ok(RequestLine {
            index: reference.index,
            send_ms: reference.send_ms,
            query: reference.query.clone(),
            class: reference.class.clone(),
            kind: reference.kind.clone(),
            window_before_data: false,
            answered_before_data_written: false,
            outcome: "failed".to_string(),
            status: None,
            error: Some(
                self.not_answered
                    .get(&reference.query)
                    .cloned()
                    .unwrap_or_else(|| "not planned: in no planned part".to_string()),
            ),
            response: None,
            query_data_age_ms: reference.query_data_age_ms,
        })
    }

    fn check_all_used(&self) -> Result<()> {
        if let Some(line) = self.parts.iter().find_map(|(_, head)| head.as_ref()) {
            bail!(
                "a part answered request {}, which the reference does not have",
                line.index
            );
        }
        Ok(())
    }
}

enum Candidate<'a> {
    Whole(Lines),
    Parts(Parts<'a>),
}

fn next_part_pair(
    want: &mut Lines,
    parts: &mut Parts,
) -> Result<Option<(RequestLine, RequestLine)>> {
    match want.next()? {
        Some(r) => {
            let c = parts.answer_to(&r)?;
            same_request(r, c).map(Some)
        }
        None => {
            parts.check_all_used()?;
            Ok(None)
        }
    }
}

fn pair_texts(
    want: Receiver<TextBatch>,
    got: Receiver<TextBatch>,
    work_tx: SyncSender<(u64, Work)>,
    stop: &AtomicBool,
) -> Result<u64> {
    let (mut want, mut got) = (Batched::new(want), Batched::new(got));
    let mut unpaired = 0u64;
    let mut sequence = 0u64;
    while !stop.load(Ordering::SeqCst) {
        match (want.next()?, got.next()?) {
            (Some(r), Some(c)) => {
                if work_tx.send((sequence, Work::Text(r, c))).is_err() {
                    break;
                }
                sequence += 1;
            }
            (None, None) => break,
            (Some(_), None) | (None, Some(_)) => unpaired += 1,
        }
    }
    Ok(unpaired)
}

fn pair_parts(
    mut want: Lines,
    mut parts: Parts,
    work_tx: SyncSender<(u64, Work)>,
    stop: &AtomicBool,
) -> Result<u64> {
    let mut sequence = 0u64;
    while !stop.load(Ordering::SeqCst) {
        let Some((r, c)) = next_part_pair(&mut want, &mut parts)? else {
            break;
        };
        if work_tx
            .send((sequence, Work::Read(Box::new((r, c)))))
            .is_err()
        {
            break;
        }
        sequence += 1;
    }
    Ok(0)
}

fn comparison_threads() -> usize {
    match settings().comparison_threads {
        0 => std::thread::available_parallelism().map_or(1, |threads| threads.get()),
        threads => threads,
    }
}

pub fn compare_scheduled(
    reference: &Path,
    candidate: &Path,
    age_bounds_ms: &[i64],
    series_missing_points: SeriesMissingPoints,
    out_directory: &Path,
    name: &str,
) -> Result<ScheduledComparison> {
    let lines = Lines::open(candidate)?;
    compare_with(
        reference,
        Candidate::Whole(lines),
        candidate.display().to_string(),
        Vec::new(),
        age_bounds_ms,
        series_missing_points,
        out_directory,
        name,
        comparison_threads(),
    )
}

pub fn compare_scheduled_parts(
    reference: &Path,
    parts: &[PathBuf],
    not_answered: &BTreeMap<String, String>,
    age_bounds_ms: &[i64],
    series_missing_points: SeriesMissingPoints,
    out_directory: &Path,
    name: &str,
) -> Result<ScheduledComparison> {
    let paths: Vec<String> = parts.iter().map(|p| p.display().to_string()).collect();
    compare_with(
        reference,
        Candidate::Parts(Parts::open(parts, not_answered)?),
        paths.first().cloned().unwrap_or_default(),
        if paths.len() > 1 { paths } else { Vec::new() },
        age_bounds_ms,
        series_missing_points,
        out_directory,
        name,
        comparison_threads(),
    )
}

type QueryTally = (
    Tally,
    BTreeSet<String>,
    Option<String>,
    SeriesFidelityTally<String>,
);

#[allow(clippy::too_many_arguments)]
fn compare_with(
    reference: &Path,
    candidate: Candidate,
    candidate_name: String,
    candidate_parts: Vec<String>,
    age_bounds_ms: &[i64],
    series_missing_points: SeriesMissingPoints,
    out_directory: &Path,
    name: &str,
    workers: usize,
) -> Result<ScheduledComparison> {
    let workers = workers.max(1);
    if !age_bounds_ms.is_sorted_by(|a, b| a < b) {
        bail!("the query data age bounds must increase: {age_bounds_ms:?}");
    }
    let want = Lines::open(reference)?;
    let want_path = want.path.clone();
    let got_path = candidate_name.clone();
    std::fs::create_dir_all(out_directory)?;
    let lines_name = format!("{name}.compared.jsonl.zst");
    let mut lines_out = zstd::stream::write::Encoder::new(
        BufWriter::new(File::create(out_directory.join(&lines_name))?),
        settings().result_compression_level,
    )?;
    let mut overall = Tally::default();
    let mut clean = Tally::default();
    let mut groups: BTreeMap<String, Tally> = BTreeMap::new();
    let mut ages: BTreeMap<String, Tally> = BTreeMap::new();
    let mut queries: HashMap<String, QueryTally> = HashMap::new();
    let mut failures: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let stop = AtomicBool::new(false);
    let queue = settings().comparison_queue_per_thread * workers;
    let (work_tx, work_rx) = mpsc::sync_channel::<(u64, Work)>(queue);
    let work_rx = Mutex::new(work_rx);
    type Done = (u64, Result<(RequestLine, RequestLine, Compared)>);
    let (done_tx, done_rx) = mpsc::sync_channel::<Done>(queue);
    let unpaired = std::thread::scope(|scope| -> Result<u64> {
        let stop = &stop;
        let reader: ScopedJoinHandle<'_, Result<u64>> = match candidate {
            Candidate::Whole(got) => {
                let want = read_in_batches(scope, want, stop);
                let got = read_in_batches(scope, got, stop);
                scope.spawn(move || pair_texts(want, got, work_tx, stop))
            }
            Candidate::Parts(parts) => scope.spawn(move || pair_parts(want, parts, work_tx, stop)),
        };
        for _ in 0..workers {
            let work_rx = &work_rx;
            let done_tx = done_tx.clone();
            let (want_path, got_path) = (&want_path, &got_path);
            scope.spawn(move || loop {
                let next = work_rx.lock().expect("comparison work lock").recv();
                let Ok((sequence, work)) = next else {
                    break;
                };
                let read = match work {
                    Work::Read(pair) => Ok(*pair),
                    Work::Text(r, c) => request_line(want_path, &r)
                        .and_then(|r| Ok((r, request_line(got_path, &c)?)))
                        .and_then(|(r, c)| same_request(r, c)),
                };
                let compared = read.and_then(|(r, c)| {
                    let compared = compare(&r, &c)?;
                    Ok((r, c, compared))
                });
                if done_tx.send((sequence, compared)).is_err() {
                    break;
                }
            });
        }
        drop(done_tx);
        let mut held = BTreeMap::new();
        let mut next = 0u64;
        let mut failed: Option<anyhow::Error> = None;
        for (sequence, compared) in done_rx {
            if failed.is_some() {
                continue;
            }
            held.insert(sequence, compared);
            while let Some(compared) = held.remove(&next) {
                next += 1;
                let result = compared.and_then(|(r, c, compared)| -> Result<()> {
                    overall.add(&compared, r.window_before_data);
                    if !r.window_before_data {
                        clean.add(&compared, false);
                    }
                    groups
                        .entry(format!("{}/{}", r.class.as_deref().unwrap_or(""), r.kind))
                        .or_default()
                        .add(&compared, r.window_before_data);
                    let query_data_age_ms = r.query_data_age_ms.or(c.query_data_age_ms);
                    if let Some(age_ms) = query_data_age_ms {
                        ages.entry(age_group(age_bounds_ms, age_ms))
                            .or_default()
                            .add(&compared, r.window_before_data);
                    }
                    let entry = queries.entry(r.query.clone()).or_default();
                    entry.0.add(&compared, r.window_before_data);
                    entry.1.insert(r.kind.clone());
                    if !compared.reference_early {
                        entry.3.start_slot();
                    }
                    for (series, truth, answer) in &compared.series_values {
                        entry.3.add(series.clone(), *truth, *answer);
                    }
                    for (side, line) in [("reference", &r), ("candidate", &c)] {
                        if line.outcome == "failed" {
                            *failures
                                .entry(side.to_string())
                                .or_default()
                                .entry(failure_kind(line).to_string())
                                .or_default() += 1;
                        }
                    }
                    if c.outcome == "failed" && entry.2.is_none() {
                        entry.2 = c.error.clone();
                    }
                    serde_json::to_writer(
                        &mut lines_out,
                        &ComparedLine {
                            index: r.index,
                            send_ms: r.send_ms,
                            query: &r.query,
                            status: compared.status,
                            reference_before_data_written: compared.reference_early,
                            candidate_before_data_written: compared.candidate_early,
                            identical: compared.identical,
                            points: compared.errors.len(),
                            missing: compared.missing,
                            extra: compared.extra,
                            duplicates: compared.duplicates,
                            max_relative_error: compared
                                .errors
                                .iter()
                                .copied()
                                .filter(|e| e.is_finite())
                                .max_by(f64::total_cmp),
                            unbounded_errors: compared
                                .errors
                                .iter()
                                .filter(|e| e.is_infinite())
                                .count(),
                            candidate_error: c.error.as_deref(),
                            query_data_age_ms,
                        },
                    )?;
                    lines_out.write_all(b"\n")?;
                    Ok(())
                });
                if let Err(error) = result {
                    stop.store(true, Ordering::SeqCst);
                    failed = Some(error);
                    break;
                }
            }
        }
        let unpaired = reader.join().expect("the comparison reader")?;
        match failed {
            Some(error) => Err(error),
            None => Ok(unpaired),
        }
    })?;
    lines_out.finish()?.flush()?;
    let mut per_query: Vec<QueryAgreement> = queries
        .into_iter()
        .map(|(query, (tally, kinds, error, fidelity))| QueryAgreement {
            query,
            kinds: kinds.into_iter().collect(),
            agreement: tally.finish(),
            first_candidate_error: error,
            fidelity: fidelity.finish(series_missing_points),
        })
        .collect();
    per_query.sort_by(|a, b| a.query.cmp(&b.query));
    let queries_file = format!("{name}.queries.json");
    std::fs::write(
        out_directory.join(&queries_file),
        serde_json::to_string_pretty(&per_query)?,
    )?;
    let comparison = ScheduledComparison {
        benchmark_settings: Some(settings().values(Area::System)),
        reference: reference.display().to_string(),
        candidate: candidate_name,
        candidate_parts,
        overall: overall.finish(),
        by_class_and_kind: groups.into_iter().map(|(k, t)| (k, t.finish())).collect(),
        without_window_before_data: clean.finish(),
        by_query_data_age: ages.into_iter().map(|(k, t)| (k, t.finish())).collect(),
        failures,
        unpaired_requests: unpaired,
        queries_file,
    };
    std::fs::write(
        out_directory.join(format!("{name}.comparison.json")),
        serde_json::to_string_pretty(&comparison)?,
    )?;
    Ok(comparison)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(directory: &Path, name: &str, lines: &[&str]) -> std::path::PathBuf {
        let path = directory.join(name);
        let text = lines.join("\n") + "\n";
        std::fs::write(&path, zstd::encode_all(text.as_bytes(), 1).unwrap()).unwrap();
        path
    }

    #[test]
    fn error_percentiles_stay_within_their_accuracy_of_the_sorted_errors() {
        let mut errors: Vec<f64> = (1..=20_000)
            .map(|i| {
                if i % 5 == 0 {
                    0.0
                } else {
                    (i as f64 * 0.7311).fract() * 10f64.powi(i % 9 - 4)
                }
            })
            .collect();
        let mut distribution = ErrorDistribution::default();
        for error in &errors {
            distribution.add(*error);
        }
        errors.sort_by(f64::total_cmp);
        for fraction in [0.0, 0.1, 0.2, 0.5, 0.9, 0.99, 0.999, 1.0] {
            let exact = errors[((errors.len() - 1) as f64 * fraction).round() as usize];
            let estimate = distribution.at(fraction).unwrap();
            assert!(
                (estimate - exact).abs() <= exact * settings().error_percentile_accuracy,
                "{fraction}: {estimate} against {exact}"
            );
        }
        assert_eq!(distribution.at(1.0), errors.last().copied());
        assert_eq!(ErrorDistribution::default().at(0.5), None);
    }

    #[test]
    fn compares_answers_point_by_point_and_counts_failures() {
        let directory =
            std::env::temp_dir().join(format!("scheduled-compare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        let reference = written(
            &directory,
            "r.zst",
            &[
                r#"{"index":1,"send_ms":1,"query":"a","class":"rule","kind":"instant","outcome":"answered","response":{"type":"vector","series":[[{"__name__":"m","job":"x"},"10"],[{"job":"y"},"NaN"]]}}"#,
                r#"{"index":2,"send_ms":2,"query":"b","kind":"range","outcome":"answered","window_before_data":true,"response":{"type":"matrix","series":[[{"job":"x"},[[1000,"1"],[2000,"2"]]]]}}"#,
                r#"{"index":3,"send_ms":3,"query":"c","kind":"labels","outcome":"answered","response":{"type":"strings","values":["job","instance"]}}"#,
            ],
        );
        let candidate = written(
            &directory,
            "c.zst",
            &[
                r#"{"index":1,"send_ms":1,"query":"a","class":"rule","kind":"instant","outcome":"answered","response":{"type":"vector","series":[[{"job":"x"},"11"],[{"job":"y"},"NaN"]]}}"#,
                r#"{"index":2,"send_ms":2,"query":"b","kind":"range","outcome":"answered","response":{"type":"matrix","series":[[{"job":"x"},[[1000,"1"],[3000,"2"]]]]}}"#,
                r#"{"index":3,"send_ms":3,"query":"c","kind":"labels","outcome":"failed","status":422,"error":"cannot select more than 10 series"}"#,
            ],
        );
        let result = compare_scheduled(
            &reference,
            &candidate,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "x",
        )
        .unwrap();
        let overall = &result.overall;
        assert_eq!(
            (
                overall.requests,
                overall.both_answered,
                overall.candidate_failed
            ),
            (3, 2, 1)
        );
        assert_eq!(
            (
                overall.points,
                overall.exact_points,
                overall.missing_points,
                overall.extra_points
            ),
            (3, 2, 1, 1)
        );
        assert_eq!(overall.relative_error_max, Some(0.1));
        assert_eq!(overall.unbounded_error_points, 0);
        assert_eq!(result.without_window_before_data.requests, 2);
        assert_eq!(result.failures["candidate"]["limit"], 1);
        assert!(directory.join("x.queries.json").exists());
    }

    #[test]
    fn each_query_gets_the_fidelity_of_its_series_over_requests() {
        let directory = scratch("fidelity");
        let line = |index: u32, query: &str, series: &[(&str, &str)]| {
            let series: Vec<String> = series
                .iter()
                .map(|(job, value)| format!(r#"[{{"job":"{job}"}},"{value}"]"#))
                .collect();
            format!(
                r#"{{"index":{index},"send_ms":{index},"query":"{query}","kind":"instant","outcome":"answered","response":{{"type":"vector","series":[{}]}}}}"#,
                series.join(",")
            )
        };
        let failed = |index: u32, query: &str| {
            format!(
                r#"{{"index":{index},"send_ms":{index},"query":"{query}","kind":"instant","outcome":"failed","status":500,"error":"down"}}"#
            )
        };
        let reference = [
            line(1, "q", &[("x", "1"), ("y", "5")]),
            line(2, "q", &[("x", "2"), ("y", "5")]),
            line(3, "q", &[("x", "3"), ("y", "5")]),
            line(4, "f", &[("z", "0")]),
            line(5, "f", &[("z", "2")]),
            line(6, "g", &[("w", "1")]),
        ];
        let candidate = [
            line(1, "q", &[("x", "3"), ("y", "5")]),
            line(2, "q", &[("x", "2"), ("y", "5")]),
            line(3, "q", &[("x", "1")]),
            line(4, "f", &[("z", "1")]),
            line(5, "f", &[("z", "2")]),
            failed(6, "g"),
        ];
        let reference: Vec<&str> = reference.iter().map(String::as_str).collect();
        let candidate: Vec<&str> = candidate.iter().map(String::as_str).collect();
        compare_scheduled(
            &written(&directory, "r.zst", &reference),
            &written(&directory, "c.zst", &candidate),
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "x",
        )
        .unwrap();
        let text = std::fs::read_to_string(directory.join("x.queries.json")).unwrap();
        assert!(text.contains(r#""l1": "inf""#), "{text}");
        let queries: Vec<QueryAgreement> = serde_json::from_str(&text).unwrap();
        let fidelity = |query: &str| {
            queries
                .iter()
                .find(|q| q.query == query)
                .unwrap()
                .fidelity
                .clone()
                .unwrap()
        };
        let close = |got: Option<f64>, want: f64| {
            assert!(
                (got.unwrap() - want).abs() < 1e-12,
                "{got:?} against {want}"
            )
        };
        let q = fidelity("q");
        assert_eq!((q.truth_series, q.scored_series), (2, 1));
        close(q.correlation, -0.5);
        close(q.l1, 8.0 / 3.0 / 2.0);
        close(q.l2, 16.0 / 3.0 / 2.0);
        close(q.mean_absolute_percentage_error, 800.0 / 9.0 / 2.0);
        close(
            q.root_mean_square_percentage_error,
            100.0 * (40.0 / 27.0_f64).sqrt() / 2.0,
        );
        let f = fidelity("f");
        assert_eq!((f.truth_series, f.scored_series), (1, 1));
        close(f.correlation, 1.0);
        assert_eq!(f.l1, Some(f64::INFINITY));
        assert_eq!(f.mean_absolute_percentage_error, Some(0.0));
        let g = fidelity("g");
        assert_eq!((g.truth_series, g.scored_series), (1, 0));
        assert_eq!((g.correlation, g.l1), (None, None));
        assert_eq!((g.truth_points, g.answered_points), (1, 0));

        compare_scheduled(
            &directory.join("r.zst"),
            &directory.join("c.zst"),
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropPoints,
            &directory,
            "answered",
        )
        .unwrap();
        let text = std::fs::read_to_string(directory.join("answered.queries.json")).unwrap();
        assert!(
            text.contains(r#""series_missing_points": "drop-points""#),
            "{text}"
        );
        let queries: Vec<QueryAgreement> = serde_json::from_str(&text).unwrap();
        let of = |query: &str| queries.iter().find(|q| q.query == query).unwrap();
        let q = of("q").fidelity.clone().unwrap();
        assert_eq!((q.truth_series, q.scored_series), (2, 2));
        assert_eq!((q.truth_points, q.answered_points), (6, 5));
        close(q.l1, 8.0 / 3.0 / 2.0);
        let g = of("g").fidelity.clone().unwrap();
        assert_eq!((g.scored_series, g.l1), (0, None));
    }

    #[test]
    fn many_threads_compare_like_one() {
        let directory = scratch("threads");
        let mut reference = Vec::new();
        let mut candidate = Vec::new();
        for index in 0..3000 {
            let query = format!("q{}", index % 7);
            let (want, got) = match index % 5 {
                0 => (
                    format!(r#"{{"type":"vector","series":[[{{"__name__":"m","job":"x{index}"}},"{index}"]]}}"#),
                    format!(r#"{{"type":"vector","series":[[{{"job":"x{index}"}},"{}"]]}}"#, index + index % 3),
                ),
                1 => (
                    format!(r#"{{"type":"matrix","series":[[{{"job":"a"}},[[1000,"1"],[2000,"{index}"]]],[{{"job":"b"}},[[1000,"2"]]]]}}"#),
                    format!(r#"{{"type":"matrix","series":[[{{"job":"a"}},[[1000,"1"],[3000,"{index}"]]],[{{"job":"b"}},[[1000,"2"]]]]}}"#),
                ),
                2 => (
                    r#"{"type":"vector","series":[[{"__name__":"m","job":"x"},"1"],[{"__name__":"n","job":"x"},"2"]]}"#.to_string(),
                    r#"{"type":"vector","series":[[{"__name__":"m","job":"x"},"1"],[{"__name__":"n","job":"x"},"3"]]}"#.to_string(),
                ),
                3 => (
                    r#"{"type":"strings","values":["job","instance"]}"#.to_string(),
                    r#"{"type":"strings","values":["job"]}"#.to_string(),
                ),
                _ => (r#"{"type":"scalar","value":"4"}"#.to_string(), String::new()),
            };
            let line = |response: &str| {
                if response.is_empty() {
                    format!(
                        r#"{{"index":{index},"send_ms":{index},"query":"{query}","kind":"instant","outcome":"failed","status":422,"error":"too many points {index}"}}"#
                    )
                } else {
                    format!(
                        r#"{{"index":{index},"send_ms":{index},"query":"{query}","kind":"instant","outcome":"answered","query_data_age_ms":{},"response":{response}}}"#,
                        index * 37 % 40_000
                    )
                }
            };
            reference.push(line(&want));
            candidate.push(line(&got));
        }
        let reference: Vec<&str> = reference.iter().map(String::as_str).collect();
        let candidate: Vec<&str> = candidate.iter().map(String::as_str).collect();
        let reference = written(&directory, "r.zst", &reference);
        let candidate = written(&directory, "c.zst", &candidate);
        let run = |name: &str, workers: usize| {
            let comparison = compare_with(
                &reference,
                Candidate::Whole(Lines::open(&candidate).unwrap()),
                "c".into(),
                Vec::new(),
                &QUERY_DATA_AGE_BOUNDS_MS,
                SeriesMissingPoints::DropSeries,
                &directory,
                name,
                workers,
            )
            .unwrap();
            let lines = zstd::decode_all(
                File::open(directory.join(format!("{name}.compared.jsonl.zst"))).unwrap(),
            )
            .unwrap();
            let queries = std::fs::read(directory.join(format!("{name}.queries.json"))).unwrap();
            (
                serde_json::to_string(&ScheduledComparison {
                    queries_file: String::new(),
                    ..comparison
                })
                .unwrap(),
                lines,
                queries,
            )
        };
        let one = run("one", 1);
        assert!(one.0.contains("\"requests\":3000"), "{}", one.0);
        assert_eq!(run("many", 8), one);
    }

    #[test]
    fn refuses_two_runs_of_different_schedules() {
        let directory = scratch("schedules");
        let reference = written(&directory, "r.zst", &[ANSWERED_1, ANSWERED_2]);
        let candidate = written(&directory, "c.zst", &[ANSWERED_1, ANSWERED_3]);
        let error = compare_scheduled(
            &reference,
            &candidate,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "x",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("different schedules"),
            "{error:#}"
        );
    }

    #[test]
    fn requests_only_one_run_has_are_counted_unpaired() {
        let directory = scratch("unpaired");
        let reference = written(&directory, "r.zst", &[ANSWERED_1]);
        let candidate = written(&directory, "c.zst", &[ANSWERED_1, ANSWERED_2, ANSWERED_3]);
        let comparison = compare_scheduled(
            &reference,
            &candidate,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "x",
        )
        .unwrap();
        assert_eq!(comparison.overall.requests, 1);
        assert_eq!(comparison.unpaired_requests, 2);
    }

    #[test]
    fn only_a_truth_from_before_its_data_was_written_is_not_compared() {
        let directory = scratch("early");
        let line = |index: u32, early: bool, value: &str| {
            format!(
                r#"{{"index":{index},"send_ms":1,"query":"a","kind":"instant","answered_before_data_written":{early},"outcome":"answered","response":{{"type":"scalar","value":"{value}"}}}}"#
            )
        };
        let side = |name: &str, lines: [String; 3]| {
            written(&directory, name, &lines.each_ref().map(String::as_str))
        };
        let reference = side(
            "r.zst",
            [
                line(0, true, "1"),
                line(1, false, "100"),
                line(2, false, "100"),
            ],
        );
        let candidate = side(
            "c.zst",
            [
                line(0, false, "100"),
                line(1, true, "1"),
                line(2, false, "101"),
            ],
        );
        let agreement = compare_scheduled(
            &reference,
            &candidate,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "early",
        )
        .unwrap()
        .overall;
        assert_eq!(agreement.both_answered, 3);
        assert_eq!(agreement.reference_before_data_written, 1);
        assert_eq!(agreement.candidate_before_data_written, 1);
        assert_eq!(agreement.compared, 2);
        assert_eq!(agreement.points, 2);
        assert!(
            (agreement.relative_error_max.unwrap() - 0.99).abs() < 1e-9,
            "{agreement:?}"
        );
    }

    fn compared_once(reference: &str, candidate: &str) -> Agreement {
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let directory = scratch(&format!("once-{call}"));
        let line = |response: &str| {
            format!(
                r#"{{"index":1,"send_ms":1,"query":"a","kind":"instant","outcome":"answered","response":{response}}}"#
            )
        };
        let reference = written(&directory, "r.zst", &[&line(reference)]);
        let candidate = written(&directory, "c.zst", &[&line(candidate)]);
        compare_scheduled(
            &reference,
            &candidate,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "once",
        )
        .unwrap()
        .overall
    }

    #[test]
    fn series_that_differ_only_in_their_name_are_compared_by_name() {
        let named = r#"{"type":"vector","series":[[{"__name__":"a","job":"x"},"1"],[{"__name__":"b","job":"x"},"2"]]}"#;
        let same = compared_once(named, named);
        assert_eq!(
            (same.points, same.exact_points, same.duplicate_points),
            (2, 2, 0)
        );
        assert_eq!(same.identical_answers, 1);
        let swapped = r#"{"type":"vector","series":[[{"__name__":"a","job":"x"},"2"],[{"__name__":"b","job":"x"},"1"]]}"#;
        let different = compared_once(named, swapped);
        assert_eq!(different.identical_answers, 0);
        assert_eq!(different.exact_points, 0);
        let unnamed = r#"{"type":"vector","series":[[{"job":"x"},"1"],[{"job":"x"},"2"]]}"#;
        let duplicated = compared_once(named, unnamed);
        assert_eq!(duplicated.duplicate_points, 1);
        assert_eq!(duplicated.identical_answers, 0);
    }

    #[test]
    fn a_repeated_point_keeps_names_dropped_when_names_would_not_separate_it() {
        let named = r#"{"type":"vector","series":[[{"__name__":"a","job":"x"},"1"],[{"__name__":"a","job":"y"},"2"],[{"__name__":"a","job":"x"},"1"]]}"#;
        let unnamed =
            r#"{"type":"vector","series":[[{"job":"x"},"1"],[{"job":"y"},"2"],[{"job":"x"},"1"]]}"#;
        let compared = compared_once(named, unnamed);
        assert_eq!(compared.duplicate_points, 2);
        assert_eq!((compared.points, compared.exact_points), (2, 2));
        assert_eq!((compared.missing_points, compared.extra_points), (0, 0));
    }

    #[test]
    fn strings_compare_by_their_text_and_unreadable_numbers_never_match() {
        let string = |text: &str| format!(r#"{{"type":"string","value":"{text}"}}"#);
        assert_eq!(
            compared_once(&string("abc"), &string("abc")).identical_answers,
            1
        );
        let different = compared_once(&string("abc"), &string("abd"));
        assert_eq!(different.identical_answers, 0);
        assert_eq!((different.missing_points, different.extra_points), (1, 1));
        let scalar = |text: &str| format!(r#"{{"type":"scalar","value":"{text}"}}"#);
        assert_eq!(
            compared_once(&scalar("NaN"), &scalar("NaN")).identical_answers,
            1
        );
        let unreadable = compared_once(&scalar("abc"), &scalar("abd"));
        assert_eq!(unreadable.identical_answers, 0);
        assert_eq!(unreadable.unbounded_error_points, 1);
        assert_eq!(
            compared_once(&scalar("abc"), &scalar("abc")).identical_answers,
            0
        );
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("scheduled-compare-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    const ANSWERED_1: &str = r#"{"index":1,"send_ms":1,"query":"a","kind":"instant","outcome":"answered","response":{"type":"scalar","value":"1"}}"#;
    const ANSWERED_2: &str = r#"{"index":2,"send_ms":2,"query":"b","kind":"instant","outcome":"answered","response":{"type":"scalar","value":"2"}}"#;
    const ANSWERED_3: &str = r#"{"index":3,"send_ms":3,"query":"a","kind":"instant","outcome":"answered","response":{"type":"scalar","value":"3"}}"#;
    const ANSWERED_4: &str = r#"{"index":4,"send_ms":4,"query":"c","kind":"instant","outcome":"answered","response":{"type":"scalar","value":"4"}}"#;

    #[test]
    fn parts_compare_like_the_whole_run_they_split() {
        let directory = scratch("parts");
        let all = [ANSWERED_1, ANSWERED_2, ANSWERED_3, ANSWERED_4];
        let reference = written(&directory, "r.zst", &all);
        let whole = written(&directory, "whole.zst", &all);
        let first = written(&directory, "p1.zst", &[ANSWERED_1, ANSWERED_3]);
        let second = written(&directory, "p2.zst", &[ANSWERED_2, ANSWERED_4]);
        let from_whole = compare_scheduled(
            &reference,
            &whole,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "whole",
        )
        .unwrap();
        let from_parts = compare_scheduled_parts(
            &reference,
            &[first, second],
            &BTreeMap::new(),
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "parts",
        )
        .unwrap();
        assert_eq!(from_parts.overall, from_whole.overall);
        assert_eq!(from_parts.overall.identical_answers, 4);
        assert_eq!(from_parts.candidate_parts.len(), 2);
        let read = |name: &str| {
            String::from_utf8(
                zstd::decode_all(std::fs::File::open(directory.join(name)).unwrap()).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            read("parts.compared.jsonl.zst"),
            read("whole.compared.jsonl.zst")
        );
    }

    #[test]
    fn requests_no_part_answered_fail_with_their_query_reason() {
        let directory = scratch("unanswered");
        let reference = written(
            &directory,
            "r.zst",
            &[ANSWERED_1, ANSWERED_2, ANSWERED_3, ANSWERED_4],
        );
        let part = written(&directory, "p1.zst", &[ANSWERED_1, ANSWERED_3]);
        let not_answered = BTreeMap::from([("b".to_string(), "not planned: too wide".to_string())]);
        let result = compare_scheduled_parts(
            &reference,
            &[part],
            &not_answered,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "x",
        )
        .unwrap();
        assert_eq!(
            (
                result.overall.both_answered,
                result.overall.candidate_failed
            ),
            (2, 2)
        );
        assert_eq!(result.failures["candidate"]["not_planned"], 2);
        assert!(result.candidate_parts.is_empty());
        let queries: Vec<QueryAgreement> = serde_json::from_str(
            &std::fs::read_to_string(directory.join("x.queries.json")).unwrap(),
        )
        .unwrap();
        let error_of = |query: &str| {
            queries
                .iter()
                .find(|q| q.query == query)
                .and_then(|q| q.first_candidate_error.clone())
        };
        assert_eq!(error_of("b").as_deref(), Some("not planned: too wide"));
        assert_eq!(
            error_of("c").as_deref(),
            Some("not planned: in no planned part")
        );
    }

    #[test]
    fn refuses_a_part_request_the_reference_does_not_have() {
        let directory = scratch("extra");
        let reference = written(&directory, "r.zst", &[ANSWERED_1, ANSWERED_3]);
        let part = written(&directory, "p1.zst", &[ANSWERED_1, ANSWERED_2, ANSWERED_3]);
        let error = compare_scheduled_parts(
            &reference,
            &[part],
            &BTreeMap::new(),
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "x",
        )
        .unwrap_err();
        assert!(error.to_string().contains("request 2"), "{error:#}");
    }

    #[test]
    fn reads_a_reference_answer_only_when_the_candidate_answered_too() {
        let directory = scratch("lazy");
        let reference = written(
            &directory,
            "r.zst",
            &[
                r#"{"index":1,"send_ms":1,"query":"a","kind":"instant","outcome":"answered","response":{"type":"unknown"}}"#,
            ],
        );
        let failed = written(
            &directory,
            "c.zst",
            &[
                r#"{"index":1,"send_ms":1,"query":"a","kind":"instant","outcome":"failed","status":500,"error":"x"}"#,
            ],
        );
        let result = compare_scheduled(
            &reference,
            &failed,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "failed",
        )
        .unwrap();
        assert_eq!(result.overall.candidate_failed, 1);
        let answered = written(&directory, "a.zst", &[ANSWERED_1]);
        assert!(compare_scheduled(
            &reference,
            &answered,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "answered"
        )
        .is_err());
    }

    #[test]
    fn groups_requests_by_how_far_their_end_is_behind_their_send_time() {
        let directory = scratch("ages");
        let line = |index: u64, age: Option<i64>, value: &str| {
            let age = age.map_or(String::new(), |age| {
                format!(r#","query_data_age_ms":{age}"#)
            });
            format!(
                r#"{{"index":{index},"send_ms":{index},"query":"a","kind":"instant","outcome":"answered"{age},"response":{{"type":"scalar","value":"{value}"}}}}"#
            )
        };
        let reference: Vec<String> = [(1, -5), (2, 0), (3, 999), (4, 4_000), (5, 30_000)]
            .into_iter()
            .map(|(index, age)| line(index, Some(age), "1"))
            .collect();
        let candidate: Vec<String> = [(1, "1"), (2, "2"), (3, "1"), (4, "1"), (5, "1")]
            .into_iter()
            .map(|(index, value)| line(index, None, value))
            .collect();
        let reference = written(
            &directory,
            "r.zst",
            &reference.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let candidate = written(
            &directory,
            "c.zst",
            &candidate.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        let result = compare_scheduled(
            &reference,
            &candidate,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "x",
        )
        .unwrap();
        let groups: Vec<(&str, u64, u64)> = result
            .by_query_data_age
            .iter()
            .map(|(name, a)| (name.as_str(), a.requests, a.identical_answers))
            .collect();
        assert_eq!(
            groups,
            [
                ("0_to_1000_ms", 2, 1),
                ("1000_to_5000_ms", 1, 1),
                ("30000_ms_and_above", 1, 1),
                ("below_0_ms", 1, 1),
            ]
        );
        assert_eq!(age_group(&[], 7), "all");
        assert!(compare_scheduled(
            &reference,
            &candidate,
            &[10, 10],
            SeriesMissingPoints::DropSeries,
            &directory,
            "x"
        )
        .is_err());
        let old = written(&directory, "old.zst", &[ANSWERED_1]);
        let without = compare_scheduled(
            &old,
            &old,
            &QUERY_DATA_AGE_BOUNDS_MS,
            SeriesMissingPoints::DropSeries,
            &directory,
            "o",
        )
        .unwrap();
        assert!(without.by_query_data_age.is_empty());
        assert!(!serde_json::to_string(&without)
            .unwrap()
            .contains("by_query_data_age"));
    }
}
