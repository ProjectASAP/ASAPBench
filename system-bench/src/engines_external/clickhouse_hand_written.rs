//! A hand-written ClickHouse deployment: SQL a person wrote for a workload,
//! installed by the `clickhouse` engine in place of a translated plan file.
//! `scripts/clickhouse_baselines.py` writes one per workload for the
//! ClickHouse baseline variants (`clickhouse.native`, `clickhouse.hand-mv`,
//! the sketch variants); `docs/clickhouse-baselines.md` has their rules.
//!
//! Example (`plans/clickhouse.native/max.plan.json`):
//!
//! ```json
//! {"clickhouse_hand_written": {
//!   "sources": [{"metric": "latency", "table": "src_latency", "label_columns": ["job", "instance"]}],
//!   "statements": ["CREATE TABLE src_latency (ts DateTime64(3, 'UTC'), value Float64, ...) ENGINE = MergeTree ..."],
//!   "stored_tables": [],
//!   "queries": [{"query_text": "max_over_time(latency[1m])", "rule": "max_over_time per series: max",
//!                "sql": "SELECT `job`, `instance`, max(value) AS value FROM src_latency WHERE ... GROUP BY `job`, `instance`",
//!                "step_ms": 1, "approximation": null}],
//!   "notes": ["..."]}}
//! ```
//!
//! Query i answers workload query i. Each query's SQL gives the label
//! columns, then `value`, at the parameter `{t:Int64}` (epoch ms); `t` must
//! be a multiple of its `step_ms` (the width of the buckets it reads; 1 when
//! it reads raw rows). An `approximation` is reported as a substitution.

use serde::Deserialize;

use aqpbm_core::harness::engine::WorkloadSpec;

use super::clickhouse::SourceTable;

/// The file's one top-level key.
const KEY: &str = "clickhouse_hand_written";

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandWrittenFile {
    clickhouse_hand_written: HandWrittenDeployment,
}

/// A hand-written deployment; see the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandWrittenDeployment {
    sources: Vec<HandWrittenSource>,
    /// Run in order at install: source tables, view tables, views.
    statements: Vec<String>,
    /// The tables views write: their bytes are the arm's view bytes.
    stored_tables: Vec<String>,
    queries: Vec<HandWrittenQuery>,
    /// Where the SQL differs from how it could have been written, e.g. "the
    /// raw table is Null". Shown in the plan summary only.
    notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandWrittenSource {
    metric: String,
    table: String,
    label_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct HandWrittenQuery {
    query_text: String,
    /// The generator's rule that wrote `sql`.
    rule: String,
    sql: String,
    step_ms: u64,
    /// How the answer differs from the exact one, e.g. "quantileTDigest(0.99): ...".
    approximation: Option<String>,
}

/// What [`HandWrittenDeployment::check`] found for a workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedQueries {
    /// Per query, the workload query id it answers.
    pub query_ids: Vec<String>,
    /// Per query, the step its evaluation time must be a multiple of.
    pub steps_ms: Vec<u64>,
}

/// The hand-written deployment in `text`; `None` when `text` is another
/// file (an ASAPPlanner plan file).
pub fn read(text: &str) -> Result<Option<HandWrittenDeployment>, String> {
    let value: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    if value.get(KEY).is_none() {
        return Ok(None);
    }
    let file: HandWrittenFile = serde_json::from_value(value).map_err(|e| e.to_string())?;
    Ok(Some(file.clickhouse_hand_written))
}

impl HandWrittenDeployment {
    /// Checks the deployment against `workload`: one query per workload
    /// query, in order, each with one of that query's texts; no label
    /// named like a sample column; every step at least 1 ms.
    pub fn check(&self, workload: &WorkloadSpec) -> Result<CheckedQueries, String> {
        if self.queries.len() != workload.queries.len() {
            return Err(format!(
                "the hand-written deployment has {} queries but workload {} has {}",
                self.queries.len(),
                workload.name,
                workload.queries.len()
            ));
        }
        if let Some(source) = self.sources.iter().find(|source| {
            source
                .label_columns
                .iter()
                .any(|label| label == "ts" || label == "value")
        }) {
            return Err(format!(
                "metric {} has a label named ts or value, the names of its sample columns",
                source.metric
            ));
        }
        let mut checked = CheckedQueries {
            query_ids: Vec::new(),
            steps_ms: Vec::new(),
        };
        for (query, workload_query) in self.queries.iter().zip(&workload.queries) {
            if !workload_query
                .texts
                .iter()
                .any(|text| text.text == query.query_text)
            {
                let texts: Vec<&str> = workload_query
                    .texts
                    .iter()
                    .map(|t| t.text.as_str())
                    .collect();
                return Err(format!(
                    "query {}: the hand-written SQL answers '{}', but the workload's texts are {texts:?}",
                    workload_query.id, query.query_text
                ));
            }
            if query.step_ms == 0 {
                return Err(format!("query {}: step_ms is 0", workload_query.id));
            }
            checked.query_ids.push(workload_query.id.clone());
            checked.steps_ms.push(query.step_ms);
        }
        Ok(checked)
    }

    pub fn sources(&self) -> Vec<SourceTable> {
        self.sources
            .iter()
            .map(|source| SourceTable {
                metric: source.metric.clone(),
                table: source.table.clone(),
                label_columns: source.label_columns.clone(),
            })
            .collect()
    }

    pub fn statements(&self) -> &[String] {
        &self.statements
    }

    pub fn stored_tables(&self) -> &[String] {
        &self.stored_tables
    }

    /// Per query, its SQL.
    pub fn query_sql(&self) -> Vec<String> {
        self.queries.iter().map(|query| query.sql.clone()).collect()
    }

    /// One line per approximating query, e.g. `query 1 (<rule>): quantileTDigest(0.99): ...`.
    pub fn approximations(&self) -> Vec<String> {
        self.queries
            .iter()
            .enumerate()
            .filter_map(|(i, query)| {
                let approximation = query.approximation.as_ref()?;
                Some(format!("query {} ({}): {approximation}", i + 1, query.rule))
            })
            .collect()
    }

    /// The notes as SQL comments, then every statement and query, each
    /// ending with `;`.
    pub fn script(&self) -> String {
        let notes: String = self
            .notes
            .iter()
            .map(|note| format!("-- {note}\n"))
            .collect();
        let queries = self
            .queries
            .iter()
            .map(|query| format!("-- {}\n{}", query.rule, query.sql));
        let statements: String = self
            .statements
            .iter()
            .cloned()
            .chain(queries)
            .map(|statement| format!("{statement};\n\n"))
            .collect();
        format!("{notes}\n{statements}")
    }
}
