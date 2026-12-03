//! A hand-written VictoriaMetrics deployment: what an experienced user writes
//! by hand for each query of a workload, one stream aggregation or one vmalert
//! recording rule per query (nothing shared between queries), and the
//! dashboard query that reads the recorded series. It is the baseline next to
//! the planner's plan on the same engine.
//!
//! It is written by `scripts/victoriametrics-hand-written.py` as an arm's plan
//! file (the harness treats plan files as opaque), told apart from an
//! ASAPPlanner plan by its top-level key:
//!
//! ```json
//! {"victoriametrics_hand_written": {
//!   "stream_aggregations": [{"query": "q4", "metric": "latency", "selector": "latency",
//!     "interval_ms": 10000, "by": null, "outputs": ["max"]}],
//!   "recording_rules": [{"query": "q5", "group": "joint-q5", "interval_ms": 10000,
//!     "record": "job:requests_total:sum_rate_1m_q5",
//!     "expr": "sum by (job) (rate(requests_total[1m]))",
//!     "reads_counters": true, "longest_range_ms": 60000}],
//!   "queries": [{"id": "q4", "query_text": "max_over_time(latency[1m])",
//!     "precompute": "stream aggregation",
//!     "expr": "max_over_time(latency:10s_max[60s] offset -4500ms)",
//!     "time_step_ms": 10000, "difference": null}, ...]
//! }}
//! ```
//!
//! Query `i` answers workload query `i`. A `difference` is where the
//! hand-written precompute answers otherwise than the query over raw samples;
//! the adapter reports it as a substitution. The adapter in
//! [`super::victoriametrics_server`] loads the stream aggregations like a
//! translated plan's and the rules into vmalert, each recording rule in its
//! own group evaluated every `interval_ms` with `eval_alignment: true` and
//! `eval_delay: 0s`.

use std::collections::BTreeSet;

use aqpbm_core::harness::engine::WorkloadSpec;
use serde::Deserialize;
use serde_json::Value;

use super::victoriametrics::{StreamAggregation, StreamOutput, VictoriaMetricsDeployment};

/// The top-level key of a hand-written file.
pub const KEY: &str = "victoriametrics_hand_written";

const DAY_MS: u64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandWritten {
    pub stream_aggregations: Vec<HandWrittenStream>,
    pub recording_rules: Vec<RecordingRule>,
    pub queries: Vec<DashboardQuery>,
}

/// One stream aggregation, written for one query.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandWrittenStream {
    /// The workload query it is written for, e.g. `q4`.
    pub query: String,
    pub metric: String,
    /// The `match` selector, e.g. `latency{job="a"}`.
    pub selector: String,
    pub interval_ms: u64,
    /// `None`: every input label kept.
    pub by: Option<Vec<String>>,
    /// Output names, e.g. `["max"]`.
    pub outputs: Vec<String>,
}

/// One vmalert recording rule, in a group of its own.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordingRule {
    pub query: String,
    /// The group name, e.g. `joint-q5`; the adapter prefixes each install's name.
    pub group: String,
    pub interval_ms: u64,
    /// The recorded series' name, e.g. `job:requests_total:sum_rate_1m_q5`.
    pub record: String,
    pub expr: String,
    /// Whether `expr` reads counters (`rate`, `increase`, ...), whose sample
    /// before the range MetricsQL looks for up to 10 minutes back.
    pub reads_counters: bool,
    /// The longest range selector in `expr`, e.g. 60,000 for `[1m]`.
    pub longest_range_ms: u64,
}

/// The dashboard query of one workload query.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DashboardQuery {
    pub id: String,
    /// One of the workload query's texts.
    pub query_text: String,
    /// `stream aggregation` or `recording rule`.
    pub precompute: String,
    /// The MetricsQL instant query that reads the recorded series.
    pub expr: String,
    /// The evaluation time must be a multiple of this, in ms.
    pub time_step_ms: u64,
    pub difference: Option<String>,
}

/// Whether `text` is a hand-written file (a JSON object with the key [`KEY`]).
pub fn is_hand_written(text: &str) -> bool {
    serde_json::from_str::<Value>(text)
        .ok()
        .is_some_and(|value| value.get(KEY).is_some())
}

impl HandWritten {
    /// Reads and checks a hand-written file.
    pub fn from_json(text: &str) -> Result<HandWritten, String> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            victoriametrics_hand_written: HandWritten,
        }
        let file: File = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let spec = file.victoriametrics_hand_written;
        spec.check()?;
        Ok(spec)
    }

    fn check(&self) -> Result<(), String> {
        let ids: BTreeSet<&str> = self.queries.iter().map(|q| q.id.as_str()).collect();
        if ids.len() != self.queries.len() {
            return Err("two queries with one id".into());
        }
        for query in &self.queries {
            if query.time_step_ms == 0 {
                return Err(format!("query {}: time_step_ms 0", query.id));
            }
        }
        let mut names = BTreeSet::new();
        for stream in &self.stream_aggregations {
            if !ids.contains(stream.query.as_str()) {
                return Err(format!(
                    "stream aggregation for unknown query {}",
                    stream.query
                ));
            }
            let width = stream.interval_ms;
            if !width.is_multiple_of(1000) || width < 2000 || !DAY_MS.is_multiple_of(width) {
                return Err(format!(
                    "query {}: stream interval {width} ms is not whole seconds, at least 2 s, \
                     dividing a day",
                    stream.query
                ));
            }
            if stream.outputs.is_empty() {
                return Err(format!(
                    "query {}: a stream aggregation with no output",
                    stream.query
                ));
            }
            if stream.by.as_ref().is_some_and(Vec::is_empty) {
                return Err(format!("query {}: an empty by", stream.query));
            }
            let aggregation = stream_aggregation(stream)?;
            for &output in &aggregation.outputs {
                let name = aggregation.output_metric(output);
                if !names.insert(name.clone()) {
                    return Err(format!("two writers of the series {name}"));
                }
            }
        }
        let mut groups = BTreeSet::new();
        for rule in &self.recording_rules {
            if !ids.contains(rule.query.as_str()) {
                return Err(format!("recording rule for unknown query {}", rule.query));
            }
            if rule.interval_ms == 0 || !rule.interval_ms.is_multiple_of(1000) {
                return Err(format!(
                    "rule {}: interval {} ms is not whole seconds",
                    rule.record, rule.interval_ms
                ));
            }
            if !names.insert(rule.record.clone()) {
                return Err(format!("two writers of the series {}", rule.record));
            }
            if !groups.insert(rule.group.as_str()) {
                return Err(format!("two rules in the group {}", rule.group));
            }
        }
        Ok(())
    }

    /// Query `i` must answer workload query `i`: the same id, and its text one
    /// of that query's texts.
    pub fn check_workload(&self, workload: &WorkloadSpec) -> Result<(), String> {
        if self.queries.len() != workload.queries.len() {
            return Err(format!(
                "the hand-written file has {} queries but workload {} has {}",
                self.queries.len(),
                workload.name,
                workload.queries.len()
            ));
        }
        for (query, asked) in self.queries.iter().zip(&workload.queries) {
            if query.id != asked.id || !asked.texts.iter().any(|t| t.text == query.query_text) {
                return Err(format!(
                    "hand-written query {} ('{}') is not workload query {}",
                    query.id, query.query_text, asked.id
                ));
            }
        }
        Ok(())
    }

    /// The stream aggregations, in file order.
    pub fn stream_aggregations(&self) -> Vec<StreamAggregation> {
        self.stream_aggregations
            .iter()
            .map(|s| stream_aggregation(s).expect("checked when read"))
            .collect()
    }

    /// The `-streamAggr.config` YAML, each entry named `name` when given.
    pub fn stream_aggregation_config(&self, name: Option<&str>) -> String {
        let deployment = VictoriaMetricsDeployment {
            stream_aggregations: self.stream_aggregations(),
            queries: Vec::new(),
            substitutions: Vec::new(),
            sharing_lost: Vec::new(),
        };
        match name {
            Some(name) => deployment.stream_aggregation_config_named(name),
            None => deployment.stream_aggregation_config(),
        }
    }

    /// The vmalert rules file: one group per rule, named `<prefix>-<group>`
    /// when a prefix is given, e.g.
    ///
    /// ```yaml
    /// groups:
    ///   - name: 'joint-q5'
    ///     interval: 10s
    ///     eval_alignment: true
    ///     eval_delay: 0s
    ///     rules:
    ///       - record: 'job:requests_total:sum_rate_1m_q5'
    ///         expr: 'sum by (job) (rate(requests_total[1m]))'
    /// ```
    pub fn rules_yaml(&self, prefix: Option<&str>) -> String {
        if self.recording_rules.is_empty() {
            return "groups: []\n".into();
        }
        let mut yaml = String::from("groups:\n");
        for rule in &self.recording_rules {
            yaml.push_str(&format!(
                "  - name: {}\n    interval: {}s\n    eval_alignment: true\n    eval_delay: 0s\n    \
                 rules:\n      - record: {}\n        expr: {}\n",
                yaml_quoted(&self.group_name(rule, prefix)),
                rule.interval_ms / 1000,
                yaml_quoted(&rule.record),
                yaml_quoted(&rule.expr)
            ));
        }
        yaml
    }

    /// The group name of `rule` as loaded with `prefix`.
    pub fn group_name(&self, rule: &RecordingRule, prefix: Option<&str>) -> String {
        match prefix {
            Some(prefix) => format!("{prefix}-{}", rule.group),
            None => rule.group.clone(),
        }
    }

    /// Whether a rule reads counters, and the longest range of those that do.
    pub fn longest_counter_range_ms(&self) -> Option<u64> {
        self.recording_rules
            .iter()
            .filter(|rule| rule.reads_counters)
            .map(|rule| rule.longest_range_ms)
            .max()
    }

    /// Every recorded series: stream outputs and recording rules.
    pub fn recorded_series(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .stream_aggregations()
            .iter()
            .flat_map(|a| {
                a.outputs
                    .iter()
                    .map(|&o| a.output_metric(o))
                    .collect::<Vec<_>>()
            })
            .collect();
        names.extend(self.recording_rules.iter().map(|r| r.record.clone()));
        names
    }
}

fn stream_aggregation(stream: &HandWrittenStream) -> Result<StreamAggregation, String> {
    let outputs = stream
        .outputs
        .iter()
        .map(|name| match name.as_str() {
            "sum_samples" => Ok(StreamOutput::SumSamples),
            "count_samples" => Ok(StreamOutput::CountSamples),
            "min" => Ok(StreamOutput::Min),
            "max" => Ok(StreamOutput::Max),
            other => Err(format!(
                "query {}: unknown stream output {other}",
                stream.query
            )),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut by = stream.by.clone();
    if let Some(labels) = &mut by {
        labels.sort();
    }
    Ok(StreamAggregation {
        metric: stream.metric.clone(),
        selector: stream.selector.clone(),
        interval_ms: stream.interval_ms,
        by,
        outputs,
    })
}

/// A YAML single-quoted scalar: a quote is doubled.
fn yaml_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// An RFC 3339 UTC time as vmalert writes it (`2026-12-03T07:24:20Z`, or with
/// a fraction, or `+00:00`), in ms since the Unix epoch.
pub fn rfc3339_utc_ms(text: &str) -> Option<i64> {
    let text = text
        .strip_suffix('Z')
        .or_else(|| text.strip_suffix("+00:00"))?;
    let (date, time) = text.split_once('T')?;
    let mut date = date.split('-').map(|p| p.parse::<i64>().ok());
    let (year, month, day) = (date.next()??, date.next()??, date.next()??);
    let (time, fraction) = match time.split_once('.') {
        Some((time, fraction)) => (time, fraction),
        None => (time, ""),
    };
    let mut time = time.split(':').map(|p| p.parse::<i64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    let fraction_ms = if fraction.is_empty() {
        0
    } else {
        let digits: String = fraction.chars().chain("000".chars()).take(3).collect();
        digits.parse::<i64>().ok()?
    };
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + fraction_ms)
}

/// One recording rule as vmalert runs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedRule {
    pub group_id: String,
    pub rule_id: String,
    pub record: String,
    pub interval_ms: u64,
}

/// The rules of `/api/v1/rules` in the groups named `groups` (name, record,
/// interval), when vmalert runs all of them.
pub fn loaded_rules(
    rules_json: &str,
    groups: &[(String, String, u64)],
) -> Result<Option<Vec<LoadedRule>>, String> {
    let value: Value =
        serde_json::from_str(rules_json).map_err(|e| format!("vmalert rules: {e}"))?;
    let listed = value["data"]["groups"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut loaded = Vec::new();
    for (name, record, interval_ms) in groups {
        let Some(group) = listed.iter().find(|g| g["name"] == name.as_str()) else {
            return Ok(None);
        };
        let Some(rule) = group["rules"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["name"] == record.as_str())
        else {
            return Ok(None);
        };
        let id = |v: &Value| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        loaded.push(LoadedRule {
            group_id: id(&group["id"]).ok_or("vmalert group without id")?,
            rule_id: id(&rule["id"]).ok_or("vmalert rule without id")?,
            record: record.clone(),
            interval_ms: *interval_ms,
        });
    }
    Ok(Some(loaded))
}

/// The latest evaluation of a rule in `/api/v1/rule`: its evaluation time
/// (`at`) in ms and its error, or `None` before the first.
pub fn last_evaluation(rule_json: &str) -> Result<Option<(i64, Option<String>)>, String> {
    let value: Value = serde_json::from_str(rule_json).map_err(|e| format!("vmalert rule: {e}"))?;
    let Some(update) = value["updates"].as_array().and_then(|u| u.first()) else {
        return Ok(None);
    };
    let at = update["at"]
        .as_str()
        .and_then(rfc3339_utc_ms)
        .ok_or_else(|| format!("vmalert rule update without a time: {update}"))?;
    let error = match &update["error"] {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        other => Some(other.to_string()),
    };
    Ok(Some((at, error)))
}

/// What the adapter reads from vmalert's `/metrics`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmalertMetrics {
    /// `vmalert_config_last_reload_total`.
    pub reloads: u64,
    /// `vmalert_config_last_reload_errors_total`.
    pub reload_errors: u64,
    /// `vmalert_remotewrite_total`: rows queued for the server.
    pub rows_queued: u64,
    /// `vmalert_remotewrite_sent_rows_total`.
    pub rows_sent: u64,
    /// `vmalert_remotewrite_dropped_rows_total`.
    pub rows_dropped: u64,
    /// `vmalert_remotewrite_errors_total`.
    pub write_errors: u64,
}

impl VmalertMetrics {
    pub fn parse(text: &str) -> VmalertMetrics {
        let mut metrics = VmalertMetrics::default();
        for line in text.lines().filter(|l| !l.starts_with('#')) {
            let Some((name, value)) = line.rsplit_once(' ') else {
                continue;
            };
            let value = value.parse::<f64>().map(|v| v as u64).unwrap_or(0);
            match name {
                "vmalert_config_last_reload_total" => metrics.reloads = value,
                "vmalert_config_last_reload_errors_total" => metrics.reload_errors = value,
                "vmalert_remotewrite_total" => metrics.rows_queued = value,
                "vmalert_remotewrite_sent_rows_total" => metrics.rows_sent = value,
                "vmalert_remotewrite_dropped_rows_total" => metrics.rows_dropped = value,
                "vmalert_remotewrite_errors_total" => metrics.write_errors = value,
                _ => {}
            }
        }
        metrics
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_times() {
        assert_eq!(rfc3339_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            rfc3339_utc_ms("2026-12-03T07:24:20Z"),
            Some(1_796_282_660_000)
        );
        assert_eq!(
            rfc3339_utc_ms("2026-12-03T07:24:20.5Z"),
            Some(1_796_282_660_500)
        );
        assert_eq!(
            rfc3339_utc_ms("2000-03-01T00:00:01+00:00"),
            Some(951_868_801_000)
        );
        assert_eq!(rfc3339_utc_ms("2026-12-03T07:24:20+01:00"), None);
        assert_eq!(rfc3339_utc_ms("yesterday"), None);
    }
}
