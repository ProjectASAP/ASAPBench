use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::harness::engine::{QueryText, Request};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "through", rename_all = "snake_case", deny_unknown_fields)]
pub enum WrittenThrough {
    SendTime { lag_ms: i64 },
    DataEnd,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledRunSettings {
    pub written_through: WrittenThrough,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speed: Option<f64>,
    pub senders: usize,
    /// Simulated users: each sends every request of the schedule.
    #[serde(default = "default_users")]
    pub users: usize,
    pub idle_check_interval_ms: u64,
    pub samples_per_write: usize,
    #[serde(default = "default_harness_late_limit_ms")]
    pub harness_late_limit_ms: f64,
    #[serde(default = "default_flush_each_write")]
    pub flush_each_write: bool,
    #[serde(default = "default_write_batch_samples")]
    pub write_batch_samples: usize,
    #[serde(default)]
    pub write_flush_interval_ms: u64,
    /// Time between the write of all data due before the first request and
    /// that request.
    #[serde(default)]
    pub pause_after_first_write_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub network_interfaces: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_and_memory_sample_interval_ms: Option<u64>,
    /// Draw a CPU flame graph of each server component while requests are
    /// sent, with this way to find a function's callers. Sampling costs CPU
    /// time, so the run's numbers are not for comparison.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flame_graphs: Option<CallGraph>,
}

/// How a profiler finds the callers of a sampled function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CallGraph {
    /// By the frame pointer, which Go programs keep.
    FramePointers,
    /// By the program's unwind tables: for a program built without frame
    /// pointers, such as a Rust release build.
    UnwindTables,
}

fn default_users() -> usize {
    1
}

fn default_harness_late_limit_ms() -> f64 {
    100.0
}

fn default_flush_each_write() -> bool {
    true
}

fn default_write_batch_samples() -> usize {
    1
}

impl Default for ScheduledRunSettings {
    fn default() -> Self {
        ScheduledRunSettings {
            written_through: WrittenThrough::SendTime { lag_ms: 0 },
            speed: None,
            senders: 1,
            users: default_users(),
            idle_check_interval_ms: 1000,
            samples_per_write: 1 << 20,
            harness_late_limit_ms: default_harness_late_limit_ms(),
            flush_each_write: default_flush_each_write(),
            write_batch_samples: default_write_batch_samples(),
            write_flush_interval_ms: 0,
            pause_after_first_write_ms: 0,
            network_interfaces: Vec::new(),
            cpu_and_memory_sample_interval_ms: None,
            flame_graphs: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Instant,
    Range,
    Labels,
    LabelValues,
}

impl RequestKind {
    pub fn name(&self) -> &'static str {
        match self {
            RequestKind::Instant => "instant",
            RequestKind::Range => "range",
            RequestKind::Labels => "labels",
            RequestKind::LabelValues => "label_values",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<RequestKind>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queries: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub sample_seed: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

impl ScheduleFilter {
    pub fn is_empty(&self) -> bool {
        *self == ScheduleFilter::default()
    }

    fn keeps(&self, index: u64, entry: &ScheduleEntry, kind: RequestKind) -> bool {
        if self.after_ms.is_some_and(|after| entry.send_ms <= after)
            || self
                .through_ms
                .is_some_and(|through| entry.send_ms > through)
            || (!self.classes.is_empty()
                && !entry
                    .class
                    .as_ref()
                    .is_some_and(|class| self.classes.contains(class)))
            || (!self.kinds.is_empty() && !self.kinds.contains(&kind))
            || (!self.queries.is_empty() && !self.queries.contains(&entry.query))
        {
            return false;
        }
        match self.sample_fraction {
            Some(fraction) => {
                let draw =
                    aqpbm_datagen::splitmix64(self.sample_seed ^ aqpbm_datagen::splitmix64(index));
                ((draw >> 11) as f64 / (1u64 << 53) as f64) < fraction
            }
            None => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleFiles {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queries: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_schedule: Option<String>,
    #[serde(default, skip_serializing_if = "ScheduleFilter::is_empty")]
    pub filter: ScheduleFilter,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduledQuery {
    pub id: String,
    pub kind: RequestKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub texts: Vec<QueryText>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matchers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lookback_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleEntry {
    pub send_ms: i64,
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RequestKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScheduledRequest {
    pub index: u64,
    pub send_ms: i64,
    /// After this long the same user sends the query again; `None` for a
    /// request that does not repeat.
    pub period_ms: Option<i64>,
    /// Which simulated user sends it, from 0.
    pub user: usize,
    pub kind: RequestKind,
    pub class: Option<String>,
    pub query: Arc<ScheduledQuery>,
    pub request: Request,
}

impl ScheduledRequest {
    pub fn window_starts_before(&self, data_start_ms: i64) -> bool {
        self.query
            .lookback_ms
            .is_some_and(|lookback| self.request.reads_from_ms(lookback) < data_start_ms)
    }

    pub fn query_data_age_ms(&self) -> i64 {
        self.send_ms - self.request.query_end_ms()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{file} line {line}: {message}")]
pub struct ScheduleReadError {
    pub file: String,
    pub line: u64,
    pub message: String,
}

pub(crate) fn json_lines<T: serde::de::DeserializeOwned>(
    path: &Path,
    mut each: impl FnMut(u64, T) -> Result<(), String>,
) -> Result<(), ScheduleReadError> {
    let failed = |line: u64, message: String| ScheduleReadError {
        file: path.display().to_string(),
        line,
        message,
    };
    let file = std::fs::File::open(path).map_err(|error| failed(0, error.to_string()))?;
    for (index, line) in BufReader::new(file).lines().enumerate() {
        let number = index as u64 + 1;
        let line = line.map_err(|error| failed(number, error.to_string()))?;
        if line.trim().is_empty() {
            continue;
        }
        let value =
            serde_json::from_str(&line).map_err(|error| failed(number, error.to_string()))?;
        each(number, value).map_err(|message| failed(number, message))?;
    }
    Ok(())
}

pub(crate) fn check_query(query: &ScheduledQuery) -> Result<(), String> {
    match query.kind {
        RequestKind::Instant | RequestKind::Range if query.texts.is_empty() => Err(format!(
            "{} query {} has no texts",
            query.kind.name(),
            query.id
        )),
        RequestKind::LabelValues if query.label.is_none() => {
            Err(format!("label_values query {} has no label", query.id))
        }
        _ => Ok(()),
    }
}

pub fn read_queries(
    path: &Path,
) -> Result<HashMap<String, Arc<ScheduledQuery>>, ScheduleReadError> {
    let mut queries = HashMap::new();
    json_lines(path, |_, query: ScheduledQuery| {
        check_query(&query)?;
        let id = query.id.clone();
        if queries.insert(id.clone(), Arc::new(query)).is_some() {
            return Err(format!("query {id} is listed twice"));
        }
        Ok(())
    })?;
    Ok(queries)
}

pub fn read_requests(path: &Path) -> Result<Vec<ScheduleEntry>, ScheduleReadError> {
    let mut entries = Vec::new();
    json_lines(path, |_, entry: ScheduleEntry| {
        entries.push(entry);
        Ok(())
    })?;
    Ok(entries)
}

pub(crate) fn kind_of(
    query: &ScheduledQuery,
    requested: Option<RequestKind>,
) -> Result<RequestKind, String> {
    let kind = requested.unwrap_or(query.kind);
    let text_query = matches!(query.kind, RequestKind::Instant | RequestKind::Range);
    let text_request = matches!(kind, RequestKind::Instant | RequestKind::Range);
    if text_query != text_request || (!text_request && kind != query.kind) {
        return Err(format!(
            "a {} request cannot run the {} query {}",
            kind.name(),
            query.kind.name(),
            query.id
        ));
    }
    Ok(kind)
}

pub(crate) fn check_range(
    query: &ScheduledQuery,
    kind: RequestKind,
    start_ms: i64,
    end_ms: i64,
) -> Result<(), String> {
    if start_ms > end_ms {
        return Err(format!(
            "a {} request of query {} starts at {start_ms}, after its end {end_ms}",
            kind.name(),
            query.id
        ));
    }
    Ok(())
}

pub(crate) fn request_of(
    query: &Arc<ScheduledQuery>,
    entry: &ScheduleEntry,
    kind: RequestKind,
) -> Result<Request, String> {
    let need = |value: Option<i64>, field: &str| {
        value.ok_or_else(|| {
            format!(
                "a {} request of query {} needs {field}",
                kind.name(),
                query.id
            )
        })
    };
    if kind != RequestKind::Instant {
        check_range(
            query,
            kind,
            need(entry.start_ms, "start_ms")?,
            need(entry.end_ms, "end_ms")?,
        )?;
    }
    Ok(match kind {
        RequestKind::Instant => Request::Instant {
            texts: query.texts.clone().into(),
            time_ms: need(entry.time_ms, "time_ms")?,
            step_ms: entry.step_ms,
        },
        RequestKind::Range => Request::Range {
            texts: query.texts.clone().into(),
            start_ms: need(entry.start_ms, "start_ms")?,
            end_ms: need(entry.end_ms, "end_ms")?,
            step_ms: entry.step_ms.filter(|step| *step > 0).ok_or_else(|| {
                format!(
                    "a range request of query {} needs a positive step_ms",
                    query.id
                )
            })?,
        },
        RequestKind::Labels => Request::Labels {
            matchers: query.matchers.clone().into(),
            start_ms: need(entry.start_ms, "start_ms")?,
            end_ms: need(entry.end_ms, "end_ms")?,
        },
        RequestKind::LabelValues => Request::LabelValues {
            label: query.label.as_deref().unwrap_or_default().into(),
            matchers: query.matchers.clone().into(),
            start_ms: need(entry.start_ms, "start_ms")?,
            end_ms: need(entry.end_ms, "end_ms")?,
            limit: query.limit,
        },
    })
}

fn accept(
    queries: &HashMap<String, Arc<ScheduledQuery>>,
    queries_file: &str,
    filter: &ScheduleFilter,
    index: u64,
    entry: &ScheduleEntry,
    period_ms: Option<i64>,
    out: &mut Vec<ScheduledRequest>,
) -> Result<(), String> {
    let query = queries
        .get(&entry.query)
        .ok_or_else(|| format!("query {} is not in {queries_file}", entry.query))?;
    let kind = kind_of(query, entry.kind)?;
    if !filter.keeps(index, entry, kind) {
        return Ok(());
    }
    out.push(ScheduledRequest {
        index,
        send_ms: entry.send_ms,
        period_ms,
        user: 0,
        kind,
        class: entry.class.clone(),
        request: request_of(query, entry, kind)?,
        query: Arc::clone(query),
    });
    Ok(())
}

/// Every request once per user, in send order. User `u` of `users` sends its
/// copy `u / users` of the query's period after user 0, so the users' refreshes
/// are spread over the period; all ask for the same evaluation time.
pub fn requests_of_users(requests: Vec<ScheduledRequest>, users: usize) -> Vec<ScheduledRequest> {
    if users <= 1 {
        return requests;
    }
    let mut out = Vec::with_capacity(requests.len() * users);
    for request in requests {
        for user in 0..users {
            let later_ms = request.period_ms.unwrap_or(0) * user as i64 / users as i64;
            out.push(ScheduledRequest {
                index: (request.index - 1) * users as u64 + user as u64 + 1,
                send_ms: request.send_ms + later_ms,
                user,
                ..request.clone()
            });
        }
    }
    out.sort_by_key(|request| (request.send_ms, request.index));
    out
}

pub fn read_schedule(
    files: &ScheduleFiles,
    root: &Path,
) -> Result<Vec<ScheduledRequest>, ScheduleReadError> {
    let mut out = Vec::new();
    match (&files.queries, &files.requests, &files.query_schedule) {
        (Some(queries_file), Some(requests_file), None) => {
            let queries = read_queries(&root.join(queries_file))?;
            let mut previous = i64::MIN;
            let mut requests_read = 0u64;
            json_lines(&root.join(requests_file), |_, entry: ScheduleEntry| {
                if entry.send_ms < previous {
                    return Err(format!(
                        "send_ms {} is before the previous request's {previous}",
                        entry.send_ms
                    ));
                }
                previous = entry.send_ms;
                requests_read += 1;
                accept(
                    &queries,
                    queries_file,
                    &files.filter,
                    requests_read,
                    &entry,
                    None,
                    &mut out,
                )
            })?;
        }
        (None, None, Some(path)) => {
            let schedule = crate::harness::schedule_yaml::read_query_schedule(&root.join(path))?;
            let expanded = schedule.expand(path, root)?;
            let entries = expanded.entries.iter().zip(&expanded.periods_ms);
            for (position, (entry, period_ms)) in entries.enumerate() {
                let index = position as u64 + 1;
                accept(
                    &expanded.queries,
                    path,
                    &files.filter,
                    index,
                    entry,
                    *period_ms,
                    &mut out,
                )
                .map_err(|message| ScheduleReadError {
                    file: path.clone(),
                    line: 0,
                    message: format!("request {index}: {message}"),
                })?;
            }
        }
        _ => return Err(ScheduleReadError {
            file: String::new(),
            line: 0,
            message:
                "a schedule names either its queries and requests files or one query_schedule file"
                    .into(),
        }),
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::engine::QueryLanguage;

    fn scratch(name: &str, queries: &str, requests: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("schedule-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("q.jsonl"), queries).unwrap();
        std::fs::write(directory.join("r.jsonl"), requests).unwrap();
        directory
    }

    const QUERIES: &str = concat!(
        r#"{"id":"a","kind":"instant","texts":[{"language":"PromQl","text":"up"}],"lookback_ms":300000}"#,
        "\n",
        r#"{"id":"b","kind":"range","texts":[{"language":"PromQl","text":"rate(x[1m])"}]}"#,
        "\n",
        r#"{"id":"c","kind":"label_values","label":"job","matchers":["up"],"limit":10}"#,
        "\n"
    );

    const REQUESTS: &str = concat!(
        r#"{"send_ms":1000,"query":"a","class":"rule","time_ms":1000,"step_ms":300000}"#,
        "\n",
        r#"{"send_ms":2000,"query":"b","class":"dashboard","start_ms":0,"end_ms":2000,"step_ms":1000}"#,
        "\n",
        r#"{"send_ms":3000,"query":"c","class":"adhoc","start_ms":0,"end_ms":3000}"#,
        "\n",
        r#"{"send_ms":4000,"query":"a","class":"rule","time_ms":3900}"#,
        "\n",
        r#"{"send_ms":5000,"query":"b","kind":"instant","class":"programmatic","time_ms":5000}"#,
        "\n"
    );

    fn files(filter: ScheduleFilter) -> ScheduleFiles {
        ScheduleFiles {
            queries: Some("q.jsonl".into()),
            requests: Some("r.jsonl".into()),
            query_schedule: None,
            filter,
        }
    }

    #[test]
    fn joins_requests_to_their_queries() {
        let root = scratch("join", QUERIES, REQUESTS);
        let requests = read_schedule(&files(ScheduleFilter::default()), &root).unwrap();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[4].kind, RequestKind::Instant);
        assert!(matches!(
            requests[4].request,
            Request::Instant { time_ms: 5000, .. }
        ));
        assert_eq!(requests[0].index, 1);
        assert_eq!(
            requests[0].request.texts()[0].language,
            QueryLanguage::PromQl
        );
        assert!(matches!(
            requests[1].request,
            Request::Range { step_ms: 1000, .. }
        ));
        assert!(
            matches!(&requests[2].request, Request::LabelValues { label, limit: Some(10), .. } if &**label == "job")
        );
        assert!(requests[0].window_starts_before(1000));
        assert!(!requests[3].window_starts_before(-1_000_000));
    }

    #[test]
    fn refuses_a_range_that_ends_before_it_starts() {
        let root = scratch(
            "backwards",
            QUERIES,
            r#"{"send_ms":1,"query":"b","start_ms":9,"end_ms":8,"step_ms":1}"#,
        );
        let error = read_schedule(&files(ScheduleFilter::default()), &root).unwrap_err();
        assert_eq!(error.line, 1);
        assert!(error.message.contains("after its end 8"), "{error}");
    }

    #[test]
    fn filters_by_time_class_kind_query_and_sample() {
        let root = scratch("filter", QUERIES, REQUESTS);
        let kept = |filter| {
            read_schedule(&files(filter), &root)
                .unwrap()
                .iter()
                .map(|r| r.index)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            kept(ScheduleFilter {
                after_ms: Some(1000),
                through_ms: Some(3000),
                ..Default::default()
            }),
            vec![2, 3]
        );
        assert_eq!(
            kept(ScheduleFilter {
                classes: vec!["rule".into()],
                ..Default::default()
            }),
            vec![1, 4]
        );
        assert_eq!(
            kept(ScheduleFilter {
                kinds: vec![RequestKind::Range],
                ..Default::default()
            }),
            vec![2]
        );
        assert_eq!(
            kept(ScheduleFilter {
                kinds: vec![RequestKind::Instant],
                ..Default::default()
            }),
            vec![1, 4, 5]
        );
        assert_eq!(
            kept(ScheduleFilter {
                queries: vec!["c".into()],
                ..Default::default()
            }),
            vec![3]
        );
        let half = ScheduleFilter {
            sample_fraction: Some(0.5),
            sample_seed: 9,
            ..Default::default()
        };
        assert_eq!(kept(half.clone()), kept(half));
        assert_eq!(
            kept(ScheduleFilter {
                sample_fraction: Some(1.0),
                ..Default::default()
            })
            .len(),
            5
        );
        assert!(kept(ScheduleFilter {
            sample_fraction: Some(0.0),
            ..Default::default()
        })
        .is_empty());
    }

    #[test]
    fn blank_lines_do_not_count_as_requests() {
        let spaced: String = REQUESTS
            .lines()
            .map(|line| format!("\n{line}\n   \n"))
            .collect();
        let plain = scratch("plain", QUERIES, REQUESTS);
        let blank = scratch("blank", QUERIES, &spaced);
        let half = ScheduleFilter {
            sample_fraction: Some(0.5),
            sample_seed: 3,
            ..Default::default()
        };
        for filter in [ScheduleFilter::default(), half] {
            let expected = read_schedule(&files(filter.clone()), &plain).unwrap();
            let read = read_schedule(&files(filter), &blank).unwrap();
            assert_eq!(read, expected);
        }
        let indexes: Vec<u64> = read_schedule(&files(ScheduleFilter::default()), &blank)
            .unwrap()
            .iter()
            .map(|r| r.index)
            .collect();
        assert_eq!(indexes, vec![1, 2, 3, 4, 5]);
        let unordered = scratch(
            "blank-unordered",
            QUERIES,
            concat!(
                r#"{"send_ms":5,"query":"a","time_ms":5}"#,
                "\n\n",
                r#"{"send_ms":4,"query":"a","time_ms":4}"#
            ),
        );
        let error = read_schedule(&files(ScheduleFilter::default()), &unordered).unwrap_err();
        assert_eq!(error.line, 3);
    }

    #[test]
    fn refuses_unknown_queries_missing_fields_and_unordered_requests() {
        let unknown = scratch(
            "unknown",
            QUERIES,
            r#"{"send_ms":1,"query":"z","time_ms":1}"#,
        );
        assert!(read_schedule(&files(ScheduleFilter::default()), &unknown).is_err());
        let missing = scratch("missing", QUERIES, r#"{"send_ms":1,"query":"a"}"#);
        assert!(read_schedule(&files(ScheduleFilter::default()), &missing).is_err());
        let mismatched = scratch(
            "mismatched",
            QUERIES,
            r#"{"send_ms":1,"query":"c","kind":"instant","time_ms":1}"#,
        );
        assert!(read_schedule(&files(ScheduleFilter::default()), &mismatched).is_err());
        let unordered = scratch(
            "unordered",
            QUERIES,
            concat!(
                r#"{"send_ms":5,"query":"a","time_ms":5}"#,
                "\n",
                r#"{"send_ms":4,"query":"a","time_ms":4}"#
            ),
        );
        assert!(read_schedule(&files(ScheduleFilter::default()), &unordered).is_err());
    }
}

#[cfg(test)]
mod users_tests {
    use super::*;

    #[test]
    fn users_spread_their_refreshes_over_the_period_and_ask_for_the_same_evaluation() {
        let query: ScheduledQuery = serde_json::from_str(
            r#"{"id":"q","kind":"instant","texts":[{"language":"PromQl","text":"up"}]}"#,
        )
        .unwrap();
        let request = |index: u64, send_ms: i64, period_ms: Option<i64>| {
            let entry: ScheduleEntry = serde_json::from_value(
                serde_json::json!({"send_ms": send_ms, "query": "q", "time_ms": send_ms}),
            )
            .unwrap();
            let query = Arc::new(query.clone());
            ScheduledRequest {
                index,
                send_ms,
                period_ms,
                user: 0,
                kind: RequestKind::Instant,
                class: None,
                request: request_of(&query, &entry, RequestKind::Instant).unwrap(),
                query,
            }
        };
        let one = vec![
            request(1, 0, Some(1000)),
            request(2, 250, None),
            request(3, 1000, Some(1000)),
        ];
        assert_eq!(requests_of_users(one.clone(), 1), one);
        let two = requests_of_users(one.clone(), 2);
        assert_eq!(
            two.iter()
                .map(|r| (r.index, r.send_ms, r.user))
                .collect::<Vec<_>>(),
            [
                (1, 0, 0),
                (3, 250, 0),
                (4, 250, 1),
                (2, 500, 1),
                (5, 1000, 0),
                (6, 1500, 1)
            ]
        );
        assert_eq!(two[3].request, one[0].request);
    }
}
