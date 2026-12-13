use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::harness::benchmark_external::relative_error;
use crate::harness::data::SeriesLabels;
use crate::harness::engine::Response;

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
    outcome: String,
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    response: Option<Response>,
}

struct Lines {
    path: String,
    input: Box<dyn BufRead>,
    buffer: String,
}

impl Lines {
    fn open(path: &Path) -> Result<Lines> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        Ok(Lines {
            path: path.display().to_string(),
            input: Box::new(BufReader::with_capacity(
                1 << 20,
                zstd::stream::read::Decoder::new(file)?,
            )),
            buffer: String::new(),
        })
    }

    fn next(&mut self) -> Result<Option<RequestLine>> {
        self.buffer.clear();
        if self.input.read_line(&mut self.buffer)? == 0 {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str(&self.buffer).with_context(
            || format!("parsing a line of {}", self.path),
        )?))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Agreement {
    pub requests: u64,
    pub both_answered: u64,
    pub reference_failed: u64,
    pub candidate_failed: u64,
    pub both_failed: u64,
    pub identical_answers: u64,
    pub points: u64,
    pub exact_points: u64,
    pub missing_points: u64,
    pub extra_points: u64,
    pub unbounded_error_points: u64,
    pub relative_error_median: Option<f64>,
    pub relative_error_p90: Option<f64>,
    pub relative_error_p99: Option<f64>,
    pub relative_error_max: Option<f64>,
    pub window_before_data: u64,
}

const ERROR_PERCENTILE_ACCURACY: f64 = 0.001;

#[derive(Default)]
struct ErrorDistribution {
    zeros: u64,
    buckets: BTreeMap<i32, u64>,
    count: u64,
    max: Option<f64>,
}

impl ErrorDistribution {
    fn log_gamma() -> f64 {
        ((1.0 + ERROR_PERCENTILE_ACCURACY) / (1.0 - ERROR_PERCENTILE_ACCURACY)).ln()
    }

    fn add(&mut self, error: f64) {
        self.count += 1;
        self.max = Some(self.max.map_or(error, |max| max.max(error)));
        if error == 0.0 {
            self.zeros += 1;
        } else {
            let index = (error.ln() / Self::log_gamma()).ceil() as i32;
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
        let log_gamma = Self::log_gamma();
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
            "both_answered" => a.both_answered += 1,
            "reference_failed" => a.reference_failed += 1,
            "candidate_failed" => a.candidate_failed += 1,
            _ => a.both_failed += 1,
        }
        a.identical_answers += compared.identical as u64;
        a.points += compared.errors.len() as u64;
        a.exact_points += compared.errors.iter().filter(|e| **e == 0.0).count() as u64;
        a.missing_points += compared.missing;
        a.extra_points += compared.extra;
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
        self.agreement
    }
}

struct Compared {
    status: &'static str,
    identical: bool,
    errors: Vec<f64>,
    missing: u64,
    extra: u64,
}

fn without_name(labels: &SeriesLabels) -> SeriesLabels {
    let mut labels = labels.clone();
    labels.remove("__name__");
    labels
}

fn number(text: &str) -> f64 {
    text.parse::<f64>().unwrap_or(f64::NAN)
}

fn compare_points(
    want: &BTreeMap<(SeriesLabels, i64), f64>,
    got: &BTreeMap<(SeriesLabels, i64), f64>,
) -> (Vec<f64>, u64, u64) {
    let mut errors = Vec::with_capacity(want.len());
    let mut missing = 0;
    for (key, truth) in want {
        match got.get(key) {
            Some(value) => errors.push(relative_error(*value, *truth)),
            None => missing += 1,
        }
    }
    let extra = got.keys().filter(|key| !want.contains_key(*key)).count() as u64;
    (errors, missing, extra)
}

fn points_of(response: &Response) -> Option<BTreeMap<(SeriesLabels, i64), f64>> {
    match response {
        Response::Vector { series } => Some(
            series
                .iter()
                .map(|(labels, value)| ((without_name(labels), 0), number(value)))
                .collect(),
        ),
        Response::Matrix { series } => Some(
            series
                .iter()
                .flat_map(|(labels, points)| {
                    let labels = without_name(labels);
                    points
                        .iter()
                        .map(move |(t, value)| ((labels.clone(), *t), number(value)))
                })
                .collect(),
        ),
        Response::Scalar { value } => {
            Some(BTreeMap::from([((SeriesLabels::new(), 0), number(value))]))
        }
        Response::Strings { .. } => None,
    }
}

fn compare(reference: &RequestLine, candidate: &RequestLine) -> Compared {
    match (&reference.response, &candidate.response) {
        (Some(want), Some(got)) => {
            let (errors, missing, extra) = match (points_of(want), points_of(got)) {
                (Some(want), Some(got)) => compare_points(&want, &got),
                _ => match (want, got) {
                    (Response::Strings { values: want }, Response::Strings { values: got }) => {
                        let want: BTreeSet<&String> = want.iter().collect();
                        let got: BTreeSet<&String> = got.iter().collect();
                        let common = want.intersection(&got).count();
                        (
                            vec![0.0; common],
                            (want.len() - common) as u64,
                            (got.len() - common) as u64,
                        )
                    }
                    _ => (Vec::new(), 1, 1),
                },
            };
            Compared {
                status: "both_answered",
                identical: missing == 0 && extra == 0 && errors.iter().all(|e| *e == 0.0),
                errors,
                missing,
                extra,
            }
        }
        (None, Some(_)) => Compared {
            status: "reference_failed",
            identical: false,
            errors: Vec::new(),
            missing: 0,
            extra: 0,
        },
        (Some(_), None) => Compared {
            status: "candidate_failed",
            identical: false,
            errors: Vec::new(),
            missing: 0,
            extra: 0,
        },
        (None, None) => Compared {
            status: "both_failed",
            identical: false,
            errors: Vec::new(),
            missing: 0,
            extra: 0,
        },
    }
}

const LIMIT_WORDS: [&str; 7] = [
    "-search.max",
    "maxQueryDuration",
    "too many",
    "cannot select more than",
    "exceeds",
    "limit",
    "timeout",
];

fn failure_kind(line: &RequestLine) -> &'static str {
    let error = line.error.as_deref().unwrap_or_default();
    if line.status.is_none() && error.starts_with("not planned:") {
        "not_planned"
    } else if line.status.is_none() && error.starts_with("not sent:") {
        "not_sent"
    } else if LIMIT_WORDS.iter().any(|word| error.contains(word)) {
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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledComparison {
    pub reference: String,
    pub candidate: String,
    pub overall: Agreement,
    pub by_class_and_kind: BTreeMap<String, Agreement>,
    pub without_window_before_data: Agreement,
    pub failures: BTreeMap<String, BTreeMap<String, u64>>,
    pub unpaired_requests: u64,
    pub queries_file: String,
}

#[derive(Serialize)]
struct ComparedLine<'a> {
    index: u64,
    send_ms: i64,
    query: &'a str,
    status: &'static str,
    identical: bool,
    points: usize,
    missing: u64,
    extra: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_relative_error: Option<f64>,
    #[serde(skip_serializing_if = "is_zero")]
    unbounded_errors: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate_error: Option<&'a str>,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

pub fn compare_scheduled(
    reference: &Path,
    candidate: &Path,
    out_directory: &Path,
    name: &str,
) -> Result<ScheduledComparison> {
    let mut want = Lines::open(reference)?;
    let mut got = Lines::open(candidate)?;
    std::fs::create_dir_all(out_directory)?;
    let lines_name = format!("{name}.compared.jsonl.zst");
    let mut lines_out = zstd::stream::write::Encoder::new(
        BufWriter::new(File::create(out_directory.join(&lines_name))?),
        3,
    )?;
    let mut overall = Tally::default();
    let mut clean = Tally::default();
    let mut groups: BTreeMap<String, Tally> = BTreeMap::new();
    let mut queries: HashMap<String, (Tally, BTreeSet<String>, Option<String>)> = HashMap::new();
    let mut failures: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    let mut unpaired = 0u64;
    loop {
        let (r, c) = (want.next()?, got.next()?);
        let (r, c) = match (r, c) {
            (Some(r), Some(c)) => (r, c),
            (None, None) => break,
            (Some(_), None) | (None, Some(_)) => {
                unpaired += 1;
                continue;
            }
        };
        if r.index != c.index || r.query != c.query {
            bail!(
                "the two runs answered different schedules: request {} ({}) against {} ({})",
                r.index,
                r.query,
                c.index,
                c.query
            );
        }
        let compared = compare(&r, &c);
        overall.add(&compared, r.window_before_data);
        if !r.window_before_data {
            clean.add(&compared, false);
        }
        groups
            .entry(format!("{}/{}", r.class.as_deref().unwrap_or(""), r.kind))
            .or_default()
            .add(&compared, r.window_before_data);
        let entry = queries.entry(r.query.clone()).or_default();
        entry.0.add(&compared, r.window_before_data);
        entry.1.insert(r.kind.clone());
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
                identical: compared.identical,
                points: compared.errors.len(),
                missing: compared.missing,
                extra: compared.extra,
                max_relative_error: compared
                    .errors
                    .iter()
                    .copied()
                    .filter(|e| e.is_finite())
                    .max_by(f64::total_cmp),
                unbounded_errors: compared.errors.iter().filter(|e| e.is_infinite()).count(),
                candidate_error: c.error.as_deref(),
            },
        )?;
        lines_out.write_all(b"\n")?;
    }
    lines_out.finish()?.flush()?;
    let mut per_query: Vec<QueryAgreement> = queries
        .into_iter()
        .map(|(query, (tally, kinds, error))| QueryAgreement {
            query,
            kinds: kinds.into_iter().collect(),
            agreement: tally.finish(),
            first_candidate_error: error,
        })
        .collect();
    per_query.sort_by(|a, b| a.query.cmp(&b.query));
    let queries_file = format!("{name}.queries.json");
    std::fs::write(
        out_directory.join(&queries_file),
        serde_json::to_string_pretty(&per_query)?,
    )?;
    let comparison = ScheduledComparison {
        reference: reference.display().to_string(),
        candidate: candidate.display().to_string(),
        overall: overall.finish(),
        by_class_and_kind: groups.into_iter().map(|(k, t)| (k, t.finish())).collect(),
        without_window_before_data: clean.finish(),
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
                (estimate - exact).abs() <= exact * ERROR_PERCENTILE_ACCURACY,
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
        let result = compare_scheduled(&reference, &candidate, &directory, "x").unwrap();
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
}
